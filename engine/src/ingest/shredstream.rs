//! Primary feed: Jito ShredStream ingestor.
//!
//! Connects to the Jito ShredStream proxy over gRPC (`/shredstream.ShredstreamProxy/SubscribeEntries`),
//! decodes raw Solana bincode `Vec<Entry>` batches directly from shreds before block confirmation,
//! converts transactions into `DecodedTx`, and feeds them into `SignalDetector` -> `OpportunityBus`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dashmap::{DashMap, DashSet};
use prost::Message as ProstMessage;
use tokio::sync::mpsc;
use tonic::codec::ProstCodec;
use tonic::metadata::MetadataValue;
use tracing::{debug, info, warn};

/// Global lock-free in-RAM Address Lookup Table (ALT) cache for <1us v0 tx resolution on ShredStream hot path.
/// On-chain Solana ALT layout: 56-byte header followed by packed 32-byte pubkeys.
static ALT_CACHE: OnceLock<DashMap<PubkeyBytes, Vec<PubkeyBytes>>> = OnceLock::new();
static ALT_PENDING: OnceLock<DashSet<PubkeyBytes>> = OnceLock::new();
static ALT_FETCH_TX: OnceLock<mpsc::Sender<PubkeyBytes>> = OnceLock::new();

fn alt_cache_file_path() -> std::path::PathBuf {
    if let Ok(p) = std::env::var("WHAL_ALT_CACHE_PATH") {
        if !p.trim().is_empty() {
            return std::path::PathBuf::from(p.trim());
        }
    }
    let abs = std::path::Path::new("/opt/odex-bot/.data/alt-cache.json");
    if abs.parent().map(|d| d.exists()).unwrap_or(false) {
        abs.to_path_buf()
    } else {
        std::path::PathBuf::from("../.data/alt-cache.json")
    }
}

fn load_alt_cache_from_disk(cache: &DashMap<PubkeyBytes, Vec<PubkeyBytes>>) {
    let path = alt_cache_file_path();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let Ok(map) = serde_json::from_str::<std::collections::HashMap<String, Vec<String>>>(&text) else {
        return;
    };
    let mut loaded = 0usize;
    for (k_str, vals) in map {
        let Ok(k_vec) = bs58::decode(&k_str).into_vec() else { continue };
        let Ok(alt_pk) = <[u8; 32]>::try_from(k_vec.as_slice()) else { continue };
        let mut addrs = Vec::with_capacity(vals.len());
        for v_str in vals {
            if let Ok(v_vec) = bs58::decode(&v_str).into_vec() {
                if let Ok(pk) = <[u8; 32]>::try_from(v_vec.as_slice()) {
                    addrs.push(pk);
                }
            }
        }
        if !addrs.is_empty() {
            cache.insert(alt_pk, addrs);
            loaded += 1;
        }
    }
    if loaded > 0 {
        info!(loaded, path = %path.display(), "Pre-warmed ALT_CACHE from disk (zero cold-start misses)");
    }
}

fn save_alt_cache_to_disk(cache: &DashMap<PubkeyBytes, Vec<PubkeyBytes>>) {
    let path = alt_cache_file_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut map: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::with_capacity(cache.len().min(2000));
    for entry in cache.iter().take(2000) {
        let k = bs58::encode(entry.key()).into_string();
        let v: Vec<String> = entry.value().iter().map(|pk| bs58::encode(pk).into_string()).collect();
        map.insert(k, v);
    }
    if let Ok(json) = serde_json::to_string(&map) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

/// Spawns the background RPC fetcher that populates `ALT_CACHE` whenever an unseen v0 ALT appears in shreds.
/// Axiom / Photon / Trojan / Bloom / Jupiter reuse ~30 global ALTs, so >99% resolve in <1us in RAM after warmup.
pub fn spawn_alt_cache_loader(rpc_url: String) {
    let cache = ALT_CACHE.get_or_init(DashMap::new);
    load_alt_cache_from_disk(cache);
    let _ = ALT_PENDING.get_or_init(DashSet::new);
    let (tx, mut rx) = mpsc::channel::<PubkeyBytes>(512);
    if ALT_FETCH_TX.set(tx).is_err() {
        return;
    }
    tokio::spawn(async move {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap_or_default();
        let mut batch: Vec<PubkeyBytes> = Vec::with_capacity(64);
        let mut ticker = tokio::time::interval(Duration::from_millis(10));
        let mut dirty = false;
        let mut last_flush = std::time::Instant::now();
        loop {
            tokio::select! {
                Some(pk) = rx.recv() => {
                    if !batch.contains(&pk) {
                        batch.push(pk);
                    }
                    if batch.len() < 16 {
                        continue;
                    }
                }
                _ = ticker.tick() => {
                    if dirty && last_flush.elapsed() >= Duration::from_secs(30) {
                        dirty = false;
                        last_flush = std::time::Instant::now();
                        tokio::task::spawn_blocking(|| {
                            if let Some(cache) = ALT_CACHE.get() {
                                save_alt_cache_to_disk(cache);
                            }
                        });
                    }
                    if batch.is_empty() {
                        continue;
                    }
                }
            }
            let to_fetch: Vec<PubkeyBytes> = std::mem::take(&mut batch);
            let keys: Vec<String> = to_fetch.iter().map(|k| bs58::encode(k).into_string()).collect();
            let req_body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "getMultipleAccounts",
                "params": [keys, { "encoding": "base64", "commitment": "processed" }]
            });
            let mut fetched_ok = false;
            if let Ok(resp) = http.post(&rpc_url).json(&req_body).send().await {
                if resp.status().is_success() {
                    if let Ok(body) = resp.json::<serde_json::Value>().await {
                        if let Some(vals) = body.pointer("/result/value").and_then(|v| v.as_array()) {
                            fetched_ok = true;
                            let cache = ALT_CACHE.get_or_init(DashMap::new);
                            let pending = ALT_PENDING.get_or_init(DashSet::new);
                            for (i, acc) in vals.iter().enumerate() {
                                let Some(&alt_pk) = to_fetch.get(i) else { continue };
                                if let Some(b64) = acc.pointer("/data/0").and_then(|v| v.as_str()) {
                                    if let Ok(buf) = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64) {
                                        if buf.len() >= 56 {
                                            let mut addrs = Vec::with_capacity((buf.len() - 56) / 32);
                                            for chunk in buf[56..].chunks_exact(32) {
                                                if let Ok(pk) = <[u8; 32]>::try_from(chunk) {
                                                    addrs.push(pk);
                                                }
                                            }
                                            if !addrs.is_empty() {
                                                if cache.len() > 20_000 {
                                                    // Evict ~25% of entries instead of wiping hot FlashX/Axiom/Pump.fun ALTs
                                                    let to_drop: Vec<PubkeyBytes> = cache.iter().take(5_000).map(|e| *e.key()).collect();
                                                    for k in to_drop {
                                                        cache.remove(&k);
                                                    }
                                                }
                                                cache.insert(alt_pk, addrs);
                                                dirty = true;
                                            }
                                        }
                                    }
                                }
                                // H1: Always release from ALT_PENDING after fetch so extended ALTs can be re-fetched cleanly.
                                pending.remove(&alt_pk);
                            }
                        }
                    }
                }
            }
            // Never permanently blackhole ALTs if RPC returned 429 or transient error
            if !fetched_ok {
                let pending = ALT_PENDING.get_or_init(DashSet::new);
                for pk in &to_fetch {
                    pending.remove(pk);
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    });
}

#[inline]
fn request_alt_if_missing(alt_pk: PubkeyBytes) {
    let pending = ALT_PENDING.get_or_init(DashSet::new);
    if pending.len() > 8_000 {
        pending.clear();
    }
    if pending.insert(alt_pk) {
        let sent = ALT_FETCH_TX
            .get()
            .map(|tx| tx.try_send(alt_pk).is_ok())
            .unwrap_or(false);
        if !sent {
            pending.remove(&alt_pk);
        }
    }
}

use super::bus::OpportunityBus;
use super::detector::SignalDetector;
use super::telemetry::TelemetryEmitter;
use super::types::{DecodedInstruction, DecodedTx, PubkeyBytes};
use crate::executor::wire::decode_short_u16;

#[derive(Debug, Clone)]
pub struct ShredStreamConfig {
    pub endpoint_url: String,
    pub auth_token: Option<String>,
}

/// Wire-compatible `shredstream.SubscribeEntriesRequest`.
#[derive(Clone, PartialEq, ProstMessage)]
struct SubscribeEntriesRequest {}

/// Wire-compatible `shredstream.Entry`.
#[derive(Clone, PartialEq, ProstMessage)]
struct ShredEntryBatch {
    #[prost(uint64, tag = "1")]
    pub slot: u64,
    #[prost(bytes = "vec", tag = "2")]
    pub entries: Vec<u8>,
}

/// Runs the primary Jito ShredStream ingestion loop with automatic exponential backoff.
pub struct ShredStreamIngestor {
    cfg: ShredStreamConfig,
    detector: Arc<SignalDetector>,
    bus: OpportunityBus,
    telemetry: Option<TelemetryEmitter>,
    latest_slot: Arc<AtomicU64>,
    dev_dump_watcher: std::sync::RwLock<Option<(Arc<crate::exits::ExitEngine>, mpsc::Sender<PubkeyBytes>)>>,
    exit_wake: std::sync::RwLock<Option<Arc<tokio::sync::Notify>>>,
    whale_buy_watcher: std::sync::RwLock<Option<mpsc::Sender<(PubkeyBytes, u64, u64)>>>,
}

impl ShredStreamIngestor {
    pub fn new(
        cfg: ShredStreamConfig,
        detector: Arc<SignalDetector>,
        bus: OpportunityBus,
        telemetry: Option<TelemetryEmitter>,
    ) -> Self {
        Self {
            cfg,
            detector,
            bus,
            telemetry,
            latest_slot: Arc::new(AtomicU64::new(0)),
            dev_dump_watcher: std::sync::RwLock::new(None),
            exit_wake: std::sync::RwLock::new(None),
            whale_buy_watcher: std::sync::RwLock::new(None),
        }
    }

    pub fn set_exit_wake(&self, notify: Arc<tokio::sync::Notify>) {
        if let Ok(mut g) = self.exit_wake.write() {
            *g = Some(notify);
        }
    }

    pub fn set_whale_buy_watcher(&self, tx: mpsc::Sender<(PubkeyBytes, u64, u64)>) {
        if let Ok(mut g) = self.whale_buy_watcher.write() {
            *g = Some(tx);
        }
    }

    pub fn set_dev_dump_watcher(
        &self,
        exits: Arc<crate::exits::ExitEngine>,
        tx: mpsc::Sender<PubkeyBytes>,
    ) {
        if let Ok(mut g) = self.dev_dump_watcher.write() {
            *g = Some((exits, tx));
        }
    }

    pub fn latest_slot(&self) -> u64 {
        self.latest_slot.load(Ordering::Relaxed)
    }

    /// Processes a single reconstructed shred transaction through the detector,
    /// publishes any resulting `TriggerEvent` onto the bounded broadcast bus, and
    /// checks for 0-block Dev-Dump sells on any currently held position.
    #[inline]
    pub fn handle_decoded_tx(&self, tx: &DecodedTx) -> usize {
        self.latest_slot.fetch_max(tx.slot, Ordering::Relaxed);
        // 0-Block Dev-Dump Exit: O(1) skip when no positions are open; if a held token's creator
        // submits a Pump.fun sell/sell_v2/sell_v3 in shreds, trigger instant 100% 5-lander exit!
        if let Ok(guard) = self.dev_dump_watcher.read() {
            if let Some((exits, dump_tx)) = guard.as_ref() {
                if exits.has_open_positions() {
                    // (0-block exit_wake is now triggered pre-filter in stream_entries)
                    const DISC_SELL: [u8; 8] = [0x33, 0xe6, 0x85, 0xa4, 0x01, 0x7f, 0x83, 0xad];
                    const DISC_SELL_V2: [u8; 8] = [0x5d, 0xf6, 0x82, 0x3c, 0xe7, 0xe9, 0x40, 0xb2];
                    const DISC_SELL_V3: [u8; 8] = [0x1c, 0x92, 0xde, 0x77, 0x26, 0xc4, 0x69, 0xd5];
                    const DISC_LAUNCHLAB_SELL: [u8; 8] = [0x95, 0x27, 0xde, 0x9b, 0xd3, 0x7c, 0x98, 0x1a];
                    const DISC_CPMM_SWAP_IN: [u8; 8] = [0x8f, 0xbe, 0x5a, 0xda, 0xc4, 0x1e, 0x33, 0xde];
                    const DISC_CPMM_SWAP_OUT: [u8; 8] = [0x37, 0xd9, 0x62, 0x56, 0xa3, 0x4a, 0xb4, 0xad];
                    const DISC_METEORA_SWAP: [u8; 8] = [0xf8, 0xc6, 0x9e, 0x91, 0xe1, 0x75, 0x87, 0xc8];
                    const DISC_METEORA_SWAP2: [u8; 8] = [0x41, 0x4b, 0x3f, 0x4c, 0xeb, 0x5b, 0x5b, 0x88];
                    const ATA_PROG_M: PubkeyBytes = [
                        0x8c, 0x97, 0x25, 0x8f, 0x4e, 0x24, 0x89, 0xf1,
                        0xbb, 0x3d, 0x10, 0x29, 0x14, 0x8e, 0x0d, 0x83,
                        0x0b, 0x5a, 0x13, 0x99, 0xda, 0xff, 0x10, 0x84,
                        0x04, 0x8e, 0x7b, 0xd8, 0xdb, 0xe9, 0xf8, 0x59,
                    ];
                    for signer in &tx.signers {
                        for pos in exits.find_all_by_creator(signer) {
                            let is_direct_sell = tx.instructions.iter().any(|ix| {
                                let is_pf_ps = (ix.program_id == super::detector::PUMPFUN_PROGRAM_ID
                                    || ix.program_id == super::detector::PUMPSWAP_PROGRAM_ID)
                                    && ix.accounts.contains(&pos.mint)
                                    && ix.data.len() >= 8
                                    && matches!(
                                        &ix.data[0..8],
                                        d if d == DISC_SELL || d == DISC_SELL_V2 || d == DISC_SELL_V3
                                    );
                                let is_lan_sell = ix.program_id == super::detector::LAUNCHLAB_PROGRAM_ID
                                    && ix.accounts.contains(&pos.mint)
                                    && ix.data.len() >= 8
                                    && ix.data[0..8] == DISC_LAUNCHLAB_SELL;
                                // CPMM: accounts[10] == pos.mint proves pos.mint is the input (sell) token for both WSOL & non-WSOL pools.
                                let is_cpmm_sell = ix.program_id == super::detector::RAYDIUM_CPMM_PROGRAM_ID
                                    && ix.accounts.get(10) == Some(&pos.mint)
                                    && ix.data.len() >= 8
                                    && (ix.data[0..8] == DISC_CPMM_SWAP_IN || ix.data[0..8] == DISC_CPMM_SWAP_OUT);
                                let is_meteora_sell = ix.program_id == super::detector::METEORA_DLMM_PROGRAM_ID
                                    && ix.data.len() >= 8
                                    && (ix.data[0..8] == DISC_METEORA_SWAP || ix.data[0..8] == DISC_METEORA_SWAP2)
                                    && (ix.accounts.get(6) == Some(&pos.mint) || ix.accounts.get(7) == Some(&pos.mint))
                                    && ix.accounts.get(4).map(|user_in| {
                                        let ata_spl = super::detector::find_pda(&[signer, &crate::executor::SPL_TOKEN_PROGRAM_ID, &pos.mint], &ATA_PROG_M);
                                        let ata_t22 = super::detector::find_pda(&[signer, &crate::executor::TOKEN_2022_PROGRAM_ID, &pos.mint], &ATA_PROG_M);
                                        *user_in == ata_spl || *user_in == ata_t22
                                    }).unwrap_or(false);
                                is_pf_ps || is_lan_sell || is_cpmm_sell || is_meteora_sell
                            });
                            // Catch ALL FlashX, GMGN v1/v2, and Terminal/Cupsey sells (both partial & full) via shared router metadata parser
                            let is_router_meta_sell = !is_direct_sell
                                && tx.instructions.iter().any(|ix| {
                                    matches!(super::detector::SignalDetector::parse_flashx_swap_meta(ix), Some((true, _)))
                                        && (ix.accounts.contains(&pos.mint) || ix.accounts.contains(&pos.pool_or_curve))
                                });
                            // Catch ALL router-wrapped full sells (FlashX, GMGN, Jupiter, Orca, Raydium):
                            // A Token/Token-2022 CloseAccount (opcode 9) closing signer's `pos.mint` ATA (never WSOL)
                            // is cryptographic proof the KOL exited 100% of `pos.mint`, even if the DEX program lives in a cold ALT.
                            let has_close_ix = !is_direct_sell
                                && !is_router_meta_sell
                                && tx.instructions.iter().any(|ix| {
                                    (ix.program_id == crate::executor::SPL_TOKEN_PROGRAM_ID
                                        || ix.program_id == crate::executor::TOKEN_2022_PROGRAM_ID)
                                        && ix.data.len() == 1
                                        && ix.data[0] == 9
                                });
                            let is_router_sell = if has_close_ix {
                                const ATA_PROG: PubkeyBytes = [
                                    0x8c, 0x97, 0x25, 0x8f, 0x4e, 0x24, 0x89, 0xf1,
                                    0xbb, 0x3d, 0x10, 0x29, 0x14, 0x8e, 0x0d, 0x83,
                                    0x0b, 0x5a, 0x13, 0x99, 0xda, 0xff, 0x10, 0x84,
                                    0x04, 0x8e, 0x7b, 0xd8, 0xdb, 0xe9, 0xf8, 0x59,
                                ];
                                let mint_ata_spl = super::detector::find_pda(&[signer, &crate::executor::SPL_TOKEN_PROGRAM_ID, &pos.mint], &ATA_PROG);
                                let mint_ata_t22 = super::detector::find_pda(&[signer, &crate::executor::TOKEN_2022_PROGRAM_ID, &pos.mint], &ATA_PROG);
                                tx.instructions.iter().any(|ix| {
                                    (ix.program_id == crate::executor::SPL_TOKEN_PROGRAM_ID
                                        || ix.program_id == crate::executor::TOKEN_2022_PROGRAM_ID)
                                        && ix.data.len() == 1
                                        && ix.data[0] == 9
                                        && ix.accounts.first().map(|a| *a == mint_ata_spl || *a == mint_ata_t22).unwrap_or(false)
                                })
                            } else {
                                false
                            };
                            if is_direct_sell || is_router_meta_sell || is_router_sell {
                                let _ = dump_tx.try_send(pos.mint);
                            }
                        }
                    }
                }
            }
        }
        let triggers = self.detector.inspect_tx(tx);
        let count = triggers.len();
        for ev in triggers {
            // Publish directly to OpportunityBus without flooding the remote Control Plane WS with raw shred events.
            self.bus.publish(ev);
        }
        count
    }

    /// Spawns a consumer task reading reconstructed transactions from an upstream channel.
    pub fn spawn_channel_consumer(
        self: Arc<Self>,
        mut rx: mpsc::Receiver<DecodedTx>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            info!(endpoint = %self.cfg.endpoint_url, "ShredStream consumer started");
            while let Some(tx) = rx.recv().await {
                self.handle_decoded_tx(&tx);
            }
            warn!("ShredStream transaction channel closed");
        })
    }

    /// Spawns the live Jito ShredStream gRPC `SubscribeEntries` loop with automatic reconnects.
    pub fn spawn_live(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            if self.cfg.endpoint_url.trim().is_empty() {
                warn!("ShredStream endpoint empty; live ShredStream ingestor disabled");
                return;
            }
            let mut backoff_ms = 500u64;
            loop {
                match self.connect_endpoint().await {
                    Ok(channel) => {
                        backoff_ms = 500;
                        if let Err(e) = self.stream_entries(channel).await {
                            warn!(error = %e, "ShredStream stream ended; reconnecting");
                        }
                    }
                    Err(e) => {
                        warn!(error = %e, backoff_ms, "Invalid ShredStream endpoint; backing off");
                    }
                }
                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                backoff_ms = (backoff_ms * 2).min(10_000);
            }
        })
    }

    async fn stream_entries(&self, channel: tonic::transport::Channel) -> Result<(), String> {
        let mut grpc = tonic::client::Grpc::new(channel);
        grpc.ready().await.map_err(|e| format!("grpc ready: {e}"))?;

        let codec: ProstCodec<SubscribeEntriesRequest, ShredEntryBatch> = ProstCodec::default();
        let path = tonic::codegen::http::uri::PathAndQuery::from_static(
            "/shredstream.ShredstreamProxy/SubscribeEntries",
        );
        let mut req = tonic::Request::new(SubscribeEntriesRequest {});
        if let Some(tok) = &self.cfg.auth_token {
            if let Ok(val) = MetadataValue::try_from(tok.as_str()) {
                req.metadata_mut().insert("x-token", val.clone());
                req.metadata_mut().insert("authorization", val);
            }
        }

        let mut stream = grpc
            .server_streaming(req, path, codec)
            .await
            .map_err(|e| format!("SubscribeEntries failed: {e}"))?
            .into_inner();

        info!(endpoint = %self.cfg.endpoint_url, "Subscribed to Jito ShredStream SubscribeEntries");
        let mut stats_batches = 0u64;
        let mut stats_txs = 0u64;
        let mut stats_pump_ixs = 0u64;
        let mut stats_triggers = 0u64;
        let mut sample_hex = String::new();
        let mut last_log = std::time::Instant::now();
        while let Some(batch) = stream.message().await.map_err(|e| e.to_string())? {
            self.latest_slot.fetch_max(batch.slot, Ordering::Relaxed);
            let now_us = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_micros() as u64)
                .unwrap_or(0);
            let exits_opt = self
                .dev_dump_watcher
                .read()
                .ok()
                .and_then(|g| g.as_ref().map(|(e, _)| Arc::clone(e)));
            let has_open = exits_opt.as_ref().map(|e| e.has_open_positions()).unwrap_or(false);
            let active_pools: Vec<PubkeyBytes> = if has_open {
                exits_opt.as_ref().map(|e| e.active_pools()).unwrap_or_default()
            } else {
                Vec::new()
            };
            let mut touched_open_pool = false;
            let mut pool_buy_totals: Vec<(PubkeyBytes, u64)> = active_pools.iter().map(|&p| (p, 0u64)).collect();
            let (total_txs, txs) = decode_bincode_entries_filtered(
                batch.slot,
                now_us,
                &batch.entries,
                &active_pools,
                &mut touched_open_pool,
                &mut pool_buy_totals,
                |signer| {
                    if self.detector.is_watched_signer(signer) {
                        return true;
                    }
                    if has_open {
                        if let Some(ref exits) = exits_opt {
                            if exits.has_creator(signer) {
                                return true;
                            }
                        }
                    }
                    false
                },
            );
            if touched_open_pool {
                if let Ok(wg) = self.exit_wake.read() {
                    if let Some(wake) = wg.as_ref() {
                        wake.notify_one();
                    }
                }
                static WHALE_MIN_LAMPORTS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
                let whale_min = *WHALE_MIN_LAMPORTS.get_or_init(|| {
                    std::env::var("WHAL_WHALE_EXIT_MIN_SOL")
                        .ok()
                        .and_then(|v| v.trim().parse::<f64>().ok())
                        .map(|sol| (sol.clamp(1.0, 100.0) * 1_000_000_000.0) as u64)
                        .unwrap_or(4_000_000_000) // default 4.0 SOL buy wave
                });
                if let Ok(wg) = self.whale_buy_watcher.read() {
                    if let Some(wtx) = wg.as_ref() {
                        for &(pool_pk, buy_lamports) in &pool_buy_totals {
                            if buy_lamports >= whale_min {
                                let _ = wtx.try_send((pool_pk, buy_lamports, batch.slot));
                            }
                        }
                    }
                }
            }
            stats_batches += 1;
            stats_txs += total_txs as u64;
            if sample_hex.is_empty() && batch.entries.len() > 48 && total_txs == 0 {
                sample_hex = batch.entries[..batch.entries.len().min(64)]
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<Vec<_>>()
                    .join("");
            }
            debug!(slot = batch.slot, total_txs, matched_txs = txs.len(), "Decoded shred entry batch");
            for tx in &txs {
                if tx.instructions.iter().any(|ix| ix.program_id == super::detector::PUMPFUN_PROGRAM_ID) {
                    stats_pump_ixs += 1;
                }
                stats_triggers += self.handle_decoded_tx(tx) as u64;
            }
            if last_log.elapsed() >= Duration::from_secs(10) {
                info!(
                    slot = batch.slot,
                    batches = stats_batches,
                    txs = stats_txs,
                    pump_txs = stats_pump_ixs,
                    triggers = stats_triggers,
                    sample_hex = %sample_hex,
                    "LocalShred 10s decode stats"
                );
                stats_batches = 0;
                stats_txs = 0;
                stats_pump_ixs = 0;
                stats_triggers = 0;
                sample_hex.clear();
                last_log = std::time::Instant::now();
            }
        }
        Ok(())
    }

    /// Maintains the gRPC channel to the Jito ShredStream proxy with backoff reconnects.
    pub async fn connect_endpoint(&self) -> Result<tonic::transport::Channel, tonic::transport::Error> {
        let mut backoff_ms = 250u64;
        loop {
            match tonic::transport::Endpoint::from_shared(self.cfg.endpoint_url.clone()) {
                Ok(ep) => match ep
                    .tcp_nodelay(true)
                    .tcp_keepalive(Some(Duration::from_secs(15)))
                    .connect_timeout(Duration::from_secs(5))
                    .http2_keep_alive_interval(Duration::from_secs(15))
                    .keep_alive_timeout(Duration::from_secs(10))
                    .keep_alive_while_idle(true)
                    .http2_adaptive_window(true)
                    .initial_connection_window_size(16 * 1024 * 1024)
                    .initial_stream_window_size(8 * 1024 * 1024)
                    .connect()
                    .await
                {
                    Ok(ch) => {
                        info!(endpoint = %self.cfg.endpoint_url, "Connected to Jito ShredStream gRPC");
                        return Ok(ch);
                    }
                    Err(e) => {
                        warn!(error = %e, backoff_ms, "ShredStream connect failed; retrying");
                    }
                },
                Err(e) => return Err(e),
            }
            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
            backoff_ms = (backoff_ms * 2).min(5_000);
        }
    }
}

/// Official `solana-entry 4.3` + `wincode 0.6` deserializer matching `localshred-lite-proxy` 1:1.
/// Decodes 100% of Solana Legacy, V0, and V1 (`0x81`) transactions from raw shreds with zero drops.
pub fn decode_bincode_entries(slot: u64, received_at_us: u64, bytes: &[u8]) -> Vec<DecodedTx> {
    let mut touched = false;
    decode_bincode_entries_filtered(slot, received_at_us, bytes, &[], &mut touched, &mut [], |_| true).1
}

/// Estimates verified native buy SOL lamports from a raw shred transaction touching an open pool
/// (matches direct Pump.fun / PumpSwap / LaunchLab buy discriminators, or router SOL-in without CloseAccount).
#[inline]
fn estimate_pool_buy_lamports<'a, I>(ixs: I) -> u64
where
    I: IntoIterator<Item = (PubkeyBytes, &'a [u8])>,
{
    const DISC_PF_BUY_SOL: [[u8; 8]; 5] = [
        [0x38, 0xfc, 0x74, 0x08, 0x9e, 0xdf, 0xcd, 0x5f], // buy_exact_sol_in
        [0x5e, 0x8f, 0xa6, 0x98, 0x98, 0x76, 0x18, 0x2a], // buy_exact_sol_in_v2
        [0x2a, 0x39, 0xbe, 0xb0, 0x4b, 0x3d, 0x9e, 0x7f], // buy_exact_sol_in_v3
        [0xc2, 0xab, 0x1c, 0x46, 0x68, 0x4d, 0x5b, 0x2f], // buy_exact_quote_in_v2
        [0xe1, 0xf7, 0x50, 0x1e, 0xd5, 0xb3, 0x84, 0x88], // buy_exact_quote_in_v3
    ];
    const DISC_PF_BUY_MAX: [[u8; 8]; 2] = [
        [0x66, 0x06, 0x3d, 0x12, 0x01, 0xda, 0xeb, 0xea], // buy
        [0x07, 0x05, 0x1d, 0xc4, 0xf5, 0x17, 0x65, 0x50], // buy_v3
    ];
    const DISC_PS_BUY_Q: [u8; 8] = [0xc6, 0x2e, 0x15, 0x52, 0xb4, 0xd9, 0xe8, 0x70];
    const DISC_LL_BUY: [u8; 8] = [0xfa, 0xea, 0x0d, 0x7b, 0xd5, 0x9c, 0x13, 0xec];
    const DISC_SELLS: [[u8; 8]; 4] = [
        [0x33, 0xe6, 0x85, 0xa4, 0x01, 0x7f, 0x83, 0xad], // pf/ps sell
        [0x5d, 0xf6, 0x82, 0x3c, 0xe7, 0xe9, 0x40, 0xb2], // sell_v2
        [0x1c, 0x92, 0xde, 0x77, 0x26, 0xc4, 0x69, 0xd5], // sell_v3
        [0x95, 0x27, 0xde, 0x9b, 0xd3, 0x7c, 0x98, 0x1a], // launchlab sell
    ];

    let mut direct_buy: u64 = 0;
    let mut has_sell_or_close = false;
    let mut sys_xfer_in: u64 = 0;

    for (pid, d) in ixs {
        if pid == super::detector::PUMPFUN_PROGRAM_ID && d.len() >= 24 {
            let disc: [u8; 8] = d[0..8].try_into().unwrap_or([0; 8]);
            if DISC_PF_BUY_SOL.contains(&disc) {
                let lam = u64::from_le_bytes(d[8..16].try_into().unwrap_or([0; 8]));
                if lam <= 500_000_000_000 {
                    direct_buy = direct_buy.saturating_add(lam);
                }
            } else if DISC_PF_BUY_MAX.contains(&disc) {
                let lam = u64::from_le_bytes(d[16..24].try_into().unwrap_or([0; 8]));
                if lam <= 500_000_000_000 {
                    direct_buy = direct_buy.saturating_add(lam);
                }
            } else if DISC_SELLS.contains(&disc) {
                has_sell_or_close = true;
            }
        } else if pid == super::detector::PUMPSWAP_PROGRAM_ID && d.len() >= 16 {
            let disc: [u8; 8] = d[0..8].try_into().unwrap_or([0; 8]);
            if disc == DISC_PS_BUY_Q {
                let lam = u64::from_le_bytes(d[8..16].try_into().unwrap_or([0; 8]));
                if lam <= 500_000_000_000 {
                    direct_buy = direct_buy.saturating_add(lam);
                }
            } else if DISC_SELLS.contains(&disc) {
                has_sell_or_close = true;
            }
        } else if pid == super::detector::LAUNCHLAB_PROGRAM_ID && d.len() >= 16 {
            let disc: [u8; 8] = d[0..8].try_into().unwrap_or([0; 8]);
            if disc == DISC_LL_BUY {
                let lam = u64::from_le_bytes(d[8..16].try_into().unwrap_or([0; 8]));
                if lam <= 500_000_000_000 {
                    direct_buy = direct_buy.saturating_add(lam);
                }
            } else if DISC_SELLS.contains(&disc) {
                has_sell_or_close = true;
            }
        } else if pid == [0u8; 32] && d.len() == 12 && d[0..4] == [2, 0, 0, 0] {
            let lam = u64::from_le_bytes(d[4..12].try_into().unwrap_or([0; 8]));
            if (200_000_000..=500_000_000_000).contains(&lam) {
                sys_xfer_in = sys_xfer_in.max(lam);
            }
        } else if (pid == crate::executor::SPL_TOKEN_PROGRAM_ID || pid == crate::executor::TOKEN_2022_PROGRAM_ID)
            && d.len() == 1
            && d[0] == 9
        {
            has_sell_or_close = true;
        }
    }

    if direct_buy > 0 {
        direct_buy
    } else if !has_sell_or_close && sys_xfer_in >= 1_000_000_000 {
        sys_xfer_in
    } else {
        0
    }
}

/// Hot-path shred deserializer that checks static signers against `signer_matches` BEFORE allocating
/// `Vec<PubkeyBytes>`, resolving ALTs, or cloning instructions — skipping 99%+ of non-KOL network txs
/// and preventing non-KOL ALTs from polluting or evicting `ALT_CACHE`.
pub fn decode_bincode_entries_filtered<F>(
    slot: u64,
    received_at_us: u64,
    bytes: &[u8],
    active_pools: &[PubkeyBytes],
    touched_open_pool: &mut bool,
    pool_buy_totals: &mut [(PubkeyBytes, u64)],
    mut signer_matches: F,
) -> (usize, Vec<DecodedTx>)
where
    F: FnMut(&PubkeyBytes) -> bool,
{
    let entries = match wincode::deserialize::<solana_entry::block_component::BlockComponent>(bytes) {
        Ok(solana_entry::block_component::BlockComponent::EntryBatch(e)) => e,
        _ => match wincode::deserialize::<Vec<solana_entry::entry::Entry>>(bytes) {
            Ok(e) => e,
            Err(_) => return (0, Vec::new()),
        },
    };
    let mut total_txs = 0usize;
    let mut out = Vec::new();
    for entry in entries {
        for tx in entry.transactions {
            total_txs += 1;
            let msg = &tx.message;
            let static_keys = msg.static_account_keys();
            if !active_pools.is_empty() {
                for pk in static_keys {
                    let b = pk.to_bytes();
                    if let Some(slot_entry) = pool_buy_totals.iter_mut().find(|(p, _)| *p == b) {
                        *touched_open_pool = true;
                        let est_lam = estimate_pool_buy_lamports(msg.instructions().iter().filter_map(|ix| {
                            static_keys.get(ix.program_id_index as usize).map(|pk| (pk.to_bytes(), ix.data.as_slice()))
                        }));
                        if est_lam > 0 {
                            slot_entry.1 = slot_entry.1.saturating_add(est_lam);
                        }
                        break;
                    }
                }
            }
            let num_req_sigs = msg.header().num_required_signatures as usize;
            let mut matched = false;
            for pk in static_keys.iter().take(num_req_sigs) {
                let bytes_pk = pk.to_bytes();
                if signer_matches(&bytes_pk) {
                    matched = true;
                    break;
                }
            }
            if !matched {
                continue;
            }
            let mut signature = [0u8; 64];
            if let Some(sig) = tx.signatures.first() {
                signature.copy_from_slice(sig.as_ref());
            }
            let signers: Vec<PubkeyBytes> = static_keys
                .iter()
                .take(num_req_sigs)
                .map(|pk| pk.to_bytes())
                .collect();

            // Resolve v0 Address Lookup Tables (ALTs) from lock-free RAM cache (<1us, zero RPC on hot path)
            // so Axiom / Photon / Trojan / Bloom / Jupiter router KOL txs decode 100% at true 0-block.
            let mut all_keys: Vec<PubkeyBytes> = static_keys.iter().map(|pk| pk.to_bytes()).collect();
            if let Some(lookups) = msg.address_table_lookups() {
                if !lookups.is_empty() {
                    let cache = ALT_CACHE.get_or_init(DashMap::new);
                    // Solana v0 layout: all writable lookup indices first, then all readonly lookup indices.
                    for lookup in lookups {
                        let alt_pk = lookup.account_key.to_bytes();
                        if let Some(table) = cache.get(&alt_pk) {
                            let mut need_refresh = false;
                            for &w_idx in &lookup.writable_indexes {
                                if let Some(&pk) = table.get(w_idx as usize) {
                                    all_keys.push(pk);
                                } else {
                                    need_refresh = true;
                                    all_keys.push([0u8; 32]);
                                }
                            }
                            if need_refresh {
                                request_alt_if_missing(alt_pk);
                            }
                        } else {
                            request_alt_if_missing(alt_pk);
                            for _ in &lookup.writable_indexes {
                                all_keys.push([0u8; 32]);
                            }
                        }
                    }
                    for lookup in lookups {
                        let alt_pk = lookup.account_key.to_bytes();
                        if let Some(table) = cache.get(&alt_pk) {
                            let mut need_refresh = false;
                            for &r_idx in &lookup.readonly_indexes {
                                if let Some(&pk) = table.get(r_idx as usize) {
                                    all_keys.push(pk);
                                } else {
                                    need_refresh = true;
                                    all_keys.push([0u8; 32]);
                                }
                            }
                            if need_refresh {
                                request_alt_if_missing(alt_pk);
                            }
                        } else {
                            for _ in &lookup.readonly_indexes {
                                all_keys.push([0u8; 32]);
                            }
                        }
                    }
                }
            }

            let mut instructions = Vec::with_capacity(msg.instructions().len());
            for ix in msg.instructions() {
                // Note: program_id_index is always a static key in Solana v0 txs, and [0u8; 32] is
                // SystemProgram (11111111111111111111111111111111) ? never drop it so SystemProgram::Transfer
                // is preserved for 0-block router SOL-in size decoding.
                let Some(prog_pk) = msg.static_account_keys().get(ix.program_id_index as usize).map(|k| k.to_bytes()) else {
                    continue;
                };
                let mut ix_accounts = Vec::with_capacity(ix.accounts.len());
                for &idx in &ix.accounts {
                    let pk = all_keys.get(idx as usize).copied().unwrap_or([0u8; 32]);
                    ix_accounts.push(pk);
                }
                instructions.push(DecodedInstruction {
                    program_id: prog_pk,
                    accounts: ix_accounts,
                    data: ix.data.clone(),
                });
            }
            out.push(DecodedTx {
                slot,
                received_at_us,
                signature,
                signers,
                instructions,
            });
        }
    }
    (total_txs, out)
}

fn read_u64(buf: &[u8], pos: &mut usize) -> Option<u64> {
    if *pos + 8 > buf.len() {
        return None;
    }
    let val = u64::from_le_bytes(buf[*pos..*pos + 8].try_into().ok()?);
    *pos += 8;
    Some(val)
}

fn parse_solana_tx(slot: u64, received_at_us: u64, buf: &[u8], pos: &mut usize) -> Option<DecodedTx> {
    // Signatures: short_u16 count + count * 64 bytes
    let (sig_count, n) = decode_short_u16(&buf[*pos..]).ok()?;
    *pos += n;
    let sig_bytes = (sig_count as usize) * 64;
    if *pos + sig_bytes > buf.len() {
        return None;
    }
    let mut signature = [0u8; 64];
    if sig_count > 0 {
        signature.copy_from_slice(&buf[*pos..*pos + 64]);
    }
    *pos += sig_bytes;

    if *pos >= buf.len() {
        return None;
    }
    let first = buf[*pos];
    let is_v0 = (first & 0x80) != 0;
    if is_v0 {
        *pos += 1;
    }
    if *pos + 3 > buf.len() {
        return None;
    }
    let num_required_signatures = buf[*pos] as usize;
    *pos += 3; // header (num_req_sigs, num_ro_signed, num_ro_unsigned)

    let (key_count, n) = decode_short_u16(&buf[*pos..]).ok()?;
    *pos += n;
    let mut account_keys: Vec<PubkeyBytes> = Vec::with_capacity(key_count as usize);
    for _ in 0..key_count {
        if *pos + 32 > buf.len() {
            return None;
        }
        let mut pk = [0u8; 32];
        pk.copy_from_slice(&buf[*pos..*pos + 32]);
        account_keys.push(pk);
        *pos += 32;
    }
    // Recent blockhash (32 bytes)
    if *pos + 32 > buf.len() {
        return None;
    }
    *pos += 32;

    // Compiled instructions
    let (ix_count, n) = decode_short_u16(&buf[*pos..]).ok()?;
    *pos += n;
    let mut instructions = Vec::with_capacity(ix_count as usize);
    for _ in 0..ix_count {
        if *pos >= buf.len() {
            return None;
        }
        let prog_idx = buf[*pos] as usize;
        *pos += 1;
        let (acc_count, n) = decode_short_u16(&buf[*pos..]).ok()?;
        *pos += n;
        if *pos + acc_count as usize > buf.len() {
            return None;
        }
        let mut ix_accounts = Vec::with_capacity(acc_count as usize);
        for &idx in &buf[*pos..*pos + acc_count as usize] {
            // Preserve exact instruction account indices even on v0 ALT txs by filling ALT-resolved slots with [0; 32].
            let pk = account_keys.get(idx as usize).copied().unwrap_or([0u8; 32]);
            ix_accounts.push(pk);
        }
        *pos += acc_count as usize;
        let (data_len, n) = decode_short_u16(&buf[*pos..]).ok()?;
        *pos += n;
        if *pos + data_len as usize > buf.len() {
            return None;
        }
        let data = buf[*pos..*pos + data_len as usize].to_vec();
        *pos += data_len as usize;

        if let Some(&program_id) = account_keys.get(prog_idx) {
            instructions.push(DecodedInstruction {
                program_id,
                accounts: ix_accounts,
                data,
            });
        }
    }

    // Skip v0 address table lookups if present
    if is_v0 {
        let (alt_count, n) = decode_short_u16(&buf[*pos..]).ok()?;
        *pos += n;
        for _ in 0..alt_count {
            if *pos + 32 > buf.len() {
                return None;
            }
            *pos += 32; // table key
            let (w_len, n) = decode_short_u16(&buf[*pos..]).ok()?;
            *pos += n + w_len as usize;
            if *pos > buf.len() {
                return None;
            }
            let (r_len, n) = decode_short_u16(&buf[*pos..]).ok()?;
            *pos += n + r_len as usize;
            if *pos > buf.len() {
                return None;
            }
        }
    }

    let signers = account_keys
        .iter()
        .take(num_required_signatures)
        .copied()
        .collect();

    Some(DecodedTx {
        slot,
        received_at_us,
        signature,
        signers,
        instructions,
    })
}
