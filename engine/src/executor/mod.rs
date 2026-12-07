//! Transaction Builder, Dedupe Mutex & Multi-Lander SWQoS Fan-Out (`/engine/src/executor`).

pub mod builder;
pub mod landers;
pub mod leader_geo;
pub mod nonce;
pub mod telemetry;
pub mod wire;

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, RwLock,
};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc};
use tracing::{info, warn};

use crate::ingest::{pubkey_to_bs58, PubkeyBytes, TriggerEvent, TriggerKind, Venue};
pub use builder::{
    derive_associated_token_account, derive_ephemeral_seed, derive_seeded_pubkey, AccountMetaSpec,
    BuildVariantParams, BuiltTransaction, InstructionSpec, ProgramIds, TxBuilder, TxVersion,
    V1TransactionConfig, ASSOCIATED_TOKEN_PROGRAM_ID, SPL_TOKEN_PROGRAM_ID, SYSTEM_PROGRAM_ID,
    TOKEN_2022_PROGRAM_ID,
};
pub use landers::{BurstDispatchSummary, LanderConfig, LanderFanOut, LanderId, VariantDispatch};
pub use leader_geo::{LeaderGeoRouter, LeaderRegion};
pub use nonce::{NonceAccount, NoncePool};
pub use telemetry::{BurstFeedPayload, ExecutorTelemetryEvent, RevertBreakdown};
pub use wire::{
    parse_alt_account_data, serialize_and_sign_tx, serialize_and_sign_tx_with_alts,
    sign_serialized_tx_base64, HotWalletSigner, LoadedLookupTable,
};

#[derive(Debug, Clone)]
pub struct ExecutorRuntimeConfig {
    pub hot_wallet: PubkeyBytes,
    pub tx_version: TxVersion,
    pub v1_config: V1TransactionConfig,
    pub lookup_tables: Vec<PubkeyBytes>,
    pub buy_slot_ttl: u64,
    pub slippage_bps: u64,
    pub landers: Vec<LanderConfig>,
}

/// Consumes `TriggerEvent`s from Step 7's `OpportunityBus`, builds distinct-signature
/// v1/v0 transactions, fans out concurrently across all enabled SWQoS landers, and
/// emits `burst_dispatched` and `tx_landed` telemetry to Step 3.
pub struct ExecutorService {
    fanout: Arc<LanderFanOut>,
    signer: Option<Arc<HotWalletSigner>>,
    jupiter: Arc<crate::treasury::JupiterV6Client>,
    rpc_url: String,
    cfg: Arc<RwLock<ExecutorRuntimeConfig>>,
    shadow_mode: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    telemetry_tx: mpsc::Sender<ExecutorTelemetryEvent>,
    exit_engine: Option<Arc<crate::exits::ExitEngine>>,
    breakers: std::sync::RwLock<Option<Arc<crate::safety::SafetyCircuitBreakers>>>,
    recent_buy_mints: dashmap::DashMap<PubkeyBytes, u64>,
}

impl ExecutorService {
    pub fn new(
        programs: ProgramIds,
        nonces: NoncePool,
        cfg: ExecutorRuntimeConfig,
        telemetry_tx: mpsc::Sender<ExecutorTelemetryEvent>,
    ) -> Self {
        Self::with_signer(programs, nonces, cfg, telemetry_tx, None, None)
    }

    pub fn with_signer(
        programs: ProgramIds,
        nonces: NoncePool,
        cfg: ExecutorRuntimeConfig,
        telemetry_tx: mpsc::Sender<ExecutorTelemetryEvent>,
        signer: Option<Arc<HotWalletSigner>>,
        exit_engine: Option<Arc<crate::exits::ExitEngine>>,
    ) -> Self {
        let builder = Arc::new(TxBuilder::new(programs));
        let fanout = Arc::new(LanderFanOut::with_signer(builder, nonces, signer.clone()));
        let jup_url = std::env::var("WHAL_JUPITER_URL")
            .unwrap_or_else(|_| crate::treasury::DEFAULT_JUPITER_V6_URL.to_string());
        let jupiter = Arc::new(crate::treasury::JupiterV6Client::new(jup_url, Vec::new()));
        let rpc_url = std::env::var("WHAL_RPC_HTTP_URL")
            .unwrap_or_else(|_| "https://api.mainnet-beta.solana.com".to_string());
        Self {
            fanout,
            signer,
            jupiter,
            rpc_url,
            cfg: Arc::new(RwLock::new(cfg)),
            shadow_mode: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(true)),
            telemetry_tx,
            exit_engine,
            breakers: std::sync::RwLock::new(None),
            recent_buy_mints: dashmap::DashMap::new(),
        }
    }

    pub fn set_breakers(&self, breakers: Arc<crate::safety::SafetyCircuitBreakers>) {
        if let Ok(mut g) = self.breakers.write() {
            *g = Some(breakers);
        }
    }

    pub fn nonce_pool(&self) -> NoncePool {
        self.fanout.nonce_pool()
    }

    pub fn http_client(&self) -> reqwest::Client {
        self.fanout.http_client()
    }

    pub fn jupiter(&self) -> &crate::treasury::JupiterV6Client {
        &self.jupiter
    }

    async fn dispatch_signed_jupiter_tx(
        &self,
        signed_b64: String,
        sig_bs58: String,
        slot: u64,
        cfg: &ExecutorRuntimeConfig,
    ) -> BurstDispatchSummary {
        let http = self.fanout.http_client();
        let jito_target = cfg
            .landers
            .iter()
            .find(|l| l.enabled && l.id == LanderId::Jito && !l.endpoint_url.trim().is_empty())
            .map(|l| (l.endpoint_url.clone(), l.auth_token.clone()));
        let rpc_url = self.rpc_url.clone();

        let sent_count = usize::from(jito_target.is_some()) + 1;
        let jito_fut = {
            let http = http.clone();
            let b64 = signed_b64.clone();
            async move {
                let (url, auth_tok) = jito_target?;
                let body = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "sendTransaction",
                    "params": [b64, { "encoding": "base64" }]
                });
                let mut req = http.post(&url).json(&body);
                if let Some(ref tok) = auth_tok {
                    if !tok.trim().is_empty() {
                        req = req.header("x-jito-auth", tok.trim());
                    }
                }
                let resp = req.send().await.ok()?;
                if resp.status().is_success() {
                    let val: serde_json::Value = resp.json().await.ok()?;
                    if val.get("result").is_some() {
                        return Some(LanderId::Jito);
                    }
                }
                None
            }
        };

        let rpc_fut = {
            let http = http.clone();
            let b64 = signed_b64.clone();
            async move {
                let body = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "sendTransaction",
                    "params": [b64, { "encoding": "base64", "skipPreflight": true, "maxRetries": 2 }]
                });
                let resp = http.post(&rpc_url).json(&body).send().await.ok()?;
                if resp.status().is_success() {
                    let val: serde_json::Value = resp.json().await.ok()?;
                    if val.get("result").is_some() {
                        return Some(LanderId::Tpu);
                    }
                }
                None
            }
        };

        let (jito_ok, rpc_ok) = tokio::join!(jito_fut, rpc_fut);
        let winner = jito_ok.or(rpc_ok);
        let accepted = usize::from(jito_ok.is_some()) + usize::from(rpc_ok.is_some());
        BurstDispatchSummary {
            slot,
            total_sent: sent_count,
            accepted,
            winner,
            winning_signature: winner.map(|_| sig_bs58),
            results: Vec::new(),
        }
    }

    /// Phase 2 Jupiter Swap v1 buy execution (2-hop BONK/USD1 LaunchLab, non-WSOL CPMM, Meteora DLMM).
    pub async fn execute_jupiter_buy(
        &self,
        trigger: &TriggerEvent,
        req_buy_lamports: u64,
        cfg: &ExecutorRuntimeConfig,
        shadow: bool,
    ) -> BurstDispatchSummary {
        if shadow {
            return BurstDispatchSummary {
                slot: trigger.trigger_slot,
                total_sent: 0,
                accepted: 0,
                winner: None,
                winning_signature: None,
                results: Vec::new(),
            };
        }
        let Some(ref signer) = self.signer else {
            warn!("Jupiter buy skipped: no HotWalletSigner loaded");
            return BurstDispatchSummary {
                slot: trigger.trigger_slot,
                total_sent: 0,
                accepted: 0,
                winner: None,
                winning_signature: None,
                results: Vec::new(),
            };
        };
        let mint_str = pubkey_to_bs58(&trigger.mint);
        let hot_str = pubkey_to_bs58(&cfg.hot_wallet);
        let slippage_bps = cfg.slippage_bps.clamp(100, 3_500) as u16;
        let jito_tip = cfg
            .landers
            .iter()
            .find(|l| l.enabled && l.id == LanderId::Jito && !l.endpoint_url.trim().is_empty())
            .map(|l| l.max_tip_lamports.max(l.min_tip_lamports).max(1_500_000))
            .unwrap_or(0);
        let t0 = std::time::Instant::now();
        let quote = match self
            .jupiter
            .quote_swap(crate::treasury::WSOL_MINT_STR, &mint_str, req_buy_lamports, slippage_bps)
            .await
        {
            Ok(q) => q,
            Err(e) => {
                warn!(mint = %mint_str, err = %e, "Phase 2 Jupiter buy quote failed");
                return BurstDispatchSummary {
                    slot: trigger.trigger_slot,
                    total_sent: 0,
                    accepted: 0,
                    winner: None,
                    winning_signature: None,
                    results: Vec::new(),
                };
            }
        };
        let swap = match self
            .jupiter
            .build_swap_tx_for_trade(&quote, &hot_str, cfg.v1_config.priority_fee_lamports, jito_tip)
            .await
        {
            Ok(s) => s,
            Err(e) => {
                warn!(mint = %mint_str, err = %e, "Phase 2 Jupiter buy /swap build failed");
                return BurstDispatchSummary {
                    slot: trigger.trigger_slot,
                    total_sent: 0,
                    accepted: 0,
                    winner: None,
                    winning_signature: None,
                    results: Vec::new(),
                };
            }
        };
        let (signed_b64, sig_bs58) = match sign_serialized_tx_base64(&swap.swap_transaction, signer) {
            Ok(pair) => pair,
            Err(e) => {
                warn!(mint = %mint_str, err = %e, "Phase 2 Jupiter buy signing failed");
                return BurstDispatchSummary {
                    slot: trigger.trigger_slot,
                    total_sent: 0,
                    accepted: 0,
                    winner: None,
                    winning_signature: None,
                    results: Vec::new(),
                };
            }
        };
        let summary = self
            .dispatch_signed_jupiter_tx(signed_b64, sig_bs58.clone(), trigger.trigger_slot, cfg)
            .await;
        info!(
            mint = %mint_str,
            venue = ?trigger.venue,
            elapsed_ms = t0.elapsed().as_millis() as u64,
            winner = ?summary.winner,
            sig = %sig_bs58,
            "Phase 2 Jupiter buy dispatched (Jito AMS + RPC)"
        );
        summary
    }

    /// Phase 2 Jupiter Swap v1 sell execution (TP / SL / 0-block KOL mirror sell / Manual force-sell).
    pub async fn execute_jupiter_sell(
        &self,
        mint: PubkeyBytes,
        raw_amount: u64,
        sell_pct: u64,
        current_slot: u64,
    ) -> BurstDispatchSummary {
        let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone();
        let shadow = self.shadow_mode.load(Ordering::Relaxed);
        if shadow || raw_amount == 0 || sell_pct == 0 {
            return BurstDispatchSummary {
                slot: current_slot,
                total_sent: 0,
                accepted: 0,
                winner: None,
                winning_signature: None,
                results: Vec::new(),
            };
        }
        let Some(ref signer) = self.signer else {
            return BurstDispatchSummary {
                slot: current_slot,
                total_sent: 0,
                accepted: 0,
                winner: None,
                winning_signature: None,
                results: Vec::new(),
            };
        };
        let sell_raw = if sell_pct >= 100 {
            raw_amount
        } else {
            ((raw_amount as u128 * sell_pct as u128) / 100).max(1) as u64
        };
        let mint_str = pubkey_to_bs58(&mint);
        let hot_str = pubkey_to_bs58(&cfg.hot_wallet);
        let slippage_bps = cfg.slippage_bps.max(1_800).min(4_500) as u16;
        let jito_tip = cfg
            .landers
            .iter()
            .find(|l| l.enabled && l.id == LanderId::Jito && !l.endpoint_url.trim().is_empty())
            .map(|l| l.max_tip_lamports.max(l.min_tip_lamports).max(1_500_000))
            .unwrap_or(0);
        let t0 = std::time::Instant::now();
        let quote = match self
            .jupiter
            .quote_swap(&mint_str, crate::treasury::WSOL_MINT_STR, sell_raw, slippage_bps)
            .await
        {
            Ok(q) => q,
            Err(e) => {
                warn!(mint = %mint_str, sell_raw, err = %e, "Phase 2 Jupiter sell quote failed");
                return BurstDispatchSummary {
                    slot: current_slot,
                    total_sent: 0,
                    accepted: 0,
                    winner: None,
                    winning_signature: None,
                    results: Vec::new(),
                };
            }
        };
        let swap = match self
            .jupiter
            .build_swap_tx_for_trade(&quote, &hot_str, cfg.v1_config.priority_fee_lamports, jito_tip)
            .await
        {
            Ok(s) => s,
            Err(e) => {
                warn!(mint = %mint_str, err = %e, "Phase 2 Jupiter sell /swap build failed");
                return BurstDispatchSummary {
                    slot: current_slot,
                    total_sent: 0,
                    accepted: 0,
                    winner: None,
                    winning_signature: None,
                    results: Vec::new(),
                };
            }
        };
        let (signed_b64, sig_bs58) = match sign_serialized_tx_base64(&swap.swap_transaction, signer) {
            Ok(pair) => pair,
            Err(e) => {
                warn!(mint = %mint_str, err = %e, "Phase 2 Jupiter sell signing failed");
                return BurstDispatchSummary {
                    slot: current_slot,
                    total_sent: 0,
                    accepted: 0,
                    winner: None,
                    winning_signature: None,
                    results: Vec::new(),
                };
            }
        };
        let summary = self
            .dispatch_signed_jupiter_tx(signed_b64, sig_bs58.clone(), current_slot, &cfg)
            .await;
        info!(
            mint = %mint_str,
            sell_pct,
            sell_raw,
            elapsed_ms = t0.elapsed().as_millis() as u64,
            winner = ?summary.winner,
            sig = %sig_bs58,
            "Phase 2 Jupiter sell dispatched (Jito AMS + RPC)"
        );
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let outcome = if summary.winner.is_some() { "filled" } else { "missed" };
        let _ = self.telemetry_tx.try_send(ExecutorTelemetryEvent::TxLanded {
            ts,
            burst_id: format!("jsell_{:x}_{}", current_slot, ts & 0xFFFF),
            slot: current_slot,
            outcome,
            lander: summary.winner,
            signature: summary.winning_signature.clone(),
        });
        summary
    }

    pub fn set_recent_blockhash(&self, hash: [u8; 32]) {
        self.fanout.set_recent_blockhash(hash);
    }

    pub fn set_loaded_alts(&self, alts: Vec<LoadedLookupTable>) {
        self.fanout.set_loaded_alts(alts);
    }

    pub fn programs(&self) -> &ProgramIds {
        self.fanout.programs()
    }

    pub fn leader_geo(&self) -> Arc<LeaderGeoRouter> {
        self.fanout.leader_geo()
    }

    pub fn hot_wallet(&self) -> PubkeyBytes {
        self.cfg.read().map(|c| c.hot_wallet).unwrap_or([0u8; 32])
    }

    /// Pre-warms HTTP/TCP/TLS connections to all enabled SWQoS landers every 5s
    /// so Slot-0 bursts incur 0ms handshake latency.
    pub fn spawn_keepalive(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let client = self.fanout.http_client();
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(5));
            let mut tick_count: u64 = 0;
            loop {
                ticker.tick().await;
                tick_count = tick_count.wrapping_add(1);
                let upcoming = self.fanout.leader_geo().upcoming_regions(75);
                let mut seen_urls = std::collections::HashSet::new();
                let targets: Vec<(String, Option<String>, usize)> = self
                    .cfg
                    .read()
                    .map(|c| {
                        let mut out = Vec::new();
                        for l in c.landers.iter().filter(|l| l.enabled && !l.endpoint_url.trim().is_empty()) {
                            for &region in &upcoming {
                                let eff = leader_geo::effective_region_for_lander(l.id, region);
                                let u = leader_geo::resolve_lander_url(l.id, &l.endpoint_url, eff);
                                if seen_urls.insert(u.clone()) {
                                    out.push((u, l.auth_token.clone(), l.fanout.max(1)));
                                }
                            }
                        }
                        if tick_count % 3 == 1 {
                            for du in landers::direct_swqos_urls() {
                                if seen_urls.insert(du.clone()) {
                                    out.push((du, None, 1));
                                }
                            }
                        }
                        out
                    })
                    .unwrap_or_default();
                let mut jito_idx: u64 = 0;
                for (url, auth_tok, _fanout) in targets {
                    // Jito enforces 1 req/s per IP across /api/v1/*; stagger regional probes (1 region per 5s tick,
                    // each region probed every 20s) so we never burst >1 req/s across regions.
                    if url.contains("jito.wtf") {
                        let my_slot = jito_idx % 4;
                        jito_idx = jito_idx.wrapping_add(1);
                        if (tick_count.wrapping_sub(1) % 4) != my_slot {
                            continue;
                        }
                    }
                    // One lightweight keepalive probe per enabled lander host (keeps HTTP/2 + TLS hot without exhausting rate limits).
                    let c = client.clone();
                    let url = url.clone();
                    let auth_tok = auth_tok.clone();
                    tokio::spawn(async move {
                        // CRITICAL: Always drain response body (.bytes().await) so hyper/reqwest returns
                        // the HTTP/1.1 or HTTP/2 socket to the idle keep-alive pool instead of closing it!
                        let resp = if url.contains("0slot.trade") {
                            let tok = auth_tok
                                .filter(|s| !s.is_empty())
                                .or_else(|| std::env::var("WHAL_ZEROSLOT_API_KEY").ok().filter(|s| !s.is_empty()));
                            let target = if let Some(ref t) = tok {
                                if url.contains("api-key=") { url } else { format!("{url}?api-key={t}") }
                            } else {
                                url
                            };
                            c.post(&target)
                                .json(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"getHealth"}))
                                .send()
                                .await
                        } else if url.contains("nozomi.temporal.xyz") {
                            let ping_url = url
                                .split("/api/")
                                .next()
                                .map(|base| format!("{base}/ping"))
                                .unwrap_or(url);
                            c.get(&ping_url).send().await
                        } else if url.contains("astralane.io") {
                            let tok = auth_tok
                                .filter(|s| !s.is_empty())
                                .or_else(|| std::env::var("WHAL_ASTRALANE_API_KEY").ok().filter(|s| !s.is_empty()));
                            let ping_url = url.replace("/iris", "/gethealth");
                            let mut req = c.get(&ping_url);
                            if let Some(ref t) = tok {
                                req = req.header("x-api-key", t.as_str());
                            }
                            req.send().await
                        } else if url.contains("landx.dev") {
                            let tok = auth_tok
                                .filter(|s| !s.is_empty())
                                .or_else(|| std::env::var("WHAL_LANDX_API_KEY").ok().filter(|s| !s.is_empty()));
                            let target = if let Some(ref t) = tok {
                                if url.contains(t.as_str()) {
                                    url
                                } else {
                                    format!("{}/{}", url.trim_end_matches('/'), t)
                                }
                            } else {
                                url
                            };
                            c.post(&target)
                                .json(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"getHealth"}))
                                .send()
                                .await
                        } else if url.contains("helius-rpc.com") && url.contains("/fast") {
                            let ping_url = url
                                .split('?')
                                .next()
                                .unwrap_or(&url)
                                .replace("/fast", "/ping");
                            c.get(&ping_url).send().await
                        } else if url.contains("jito.wtf") {
                            let bundles_url = url.replace("/api/v1/transactions", "/api/v1/bundles");
                            c.post(&bundles_url)
                                .json(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"getTipAccounts","params":[]}))
                                .send()
                                .await
                        } else if url.contains("blockrazor.xyz") {
                            c.get(&url.replace("/sendTransaction", "/health")).send().await
                        } else if url.contains("helius-rpc.com") {
                            let target = if let Some(ref t) = auth_tok.as_deref().filter(|s| !s.is_empty()) {
                                if url.contains("api-key=") {
                                    url
                                } else if url.contains('?') {
                                    format!("{url}&api-key={t}")
                                } else {
                                    format!("{url}?api-key={t}")
                                }
                            } else {
                                url
                            };
                            c.post(&target)
                                .json(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"getHealth"}))
                                .send()
                                .await
                        } else if url.contains("everstake.com") || url.contains("alchemy.com") || url.contains("quiknode") || url.contains("triton") || url.contains("helius") {
                            c.post(&url)
                                .json(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"getHealth"}))
                                .send()
                                .await
                        } else {
                            c.get(&url).send().await
                        };
                        if let Ok(r) = resp {
                            let _ = r.bytes().await;
                        }
                    });
                }
            }
        })
    }

    /// Executes a Lighthouse-protected percentage sell (`whal-sell-router` + optional `CloseAccount`)
    /// across all enabled SWQoS landers.
    pub async fn execute_sell(&self, params: crate::exits::SellTxParams) -> BurstDispatchSummary {
        let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone();
        let shadow = self.shadow_mode.load(Ordering::Relaxed);
        let sell_ixs = crate::exits::build_protected_sell_instructions(&params);
        let variants = self.fanout.build_sell_variants(
            &sell_ixs,
            &cfg.landers,
            cfg.hot_wallet,
            params.bot_token_account,
            cfg.tx_version,
            cfg.v1_config,
            &cfg.lookup_tables,
            params.sell_pct >= 100,
            params.current_slot,
            shadow,
        );
        let summary = self.fanout.fan_out(params.current_slot, variants, shadow).await;
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let outcome = if shadow {
            "shadow"
        } else if summary.winner.is_some() {
            "filled"
        } else {
            "missed"
        };
        let _ = self.telemetry_tx.try_send(ExecutorTelemetryEvent::TxLanded {
            ts,
            burst_id: format!("sell_{:x}_{}", params.current_slot, ts & 0xFFFF),
            slot: params.current_slot,
            outcome,
            lander: summary.winner,
            signature: summary.winning_signature.clone(),
        });
        summary
    }

    pub fn set_shadow_mode(&self, enabled: bool) {
        self.shadow_mode.store(enabled, Ordering::Relaxed);
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }

    pub fn hot_reload(&self, next: ExecutorRuntimeConfig) {
        if let Ok(mut g) = self.cfg.write() {
            *g = next;
        }
    }

    /// Runs the consumer loop reading `TriggerEvent`s from the Step 7 `OpportunityBus`.
    pub fn spawn(
        self: Arc<Self>,
        mut rx: broadcast::Receiver<TriggerEvent>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            info!("ExecutorService subscribed to OpportunityBus");
            loop {
                match rx.recv().await {
                    Ok(trigger) => {
                        let svc = self.clone();
                        tokio::spawn(async move { svc.execute_trigger(trigger).await });
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(skipped, "ExecutorService lagged behind OpportunityBus");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        })
    }

    pub async fn execute_trigger(&self, trigger: TriggerEvent) -> BurstDispatchSummary {
        let now_ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        // Read-only 0-block KOL signals (filtered buys & sells): stream straight to Live Signals, never execute.
        if let TriggerKind::KolObservedSignal {
            ref kol_id,
            is_sell,
            trader_sol_lamports,
            ref note,
        } = trigger.kind
        {
            let mint_str = pubkey_to_bs58(&trigger.mint);
            let sym = mint_str[..mint_str.len().min(5)].to_string();
            let _ = self.telemetry_tx.try_send(ExecutorTelemetryEvent::BurstDispatched {
                ts: now_ts,
                burst: BurstFeedPayload {
                    id: format!("sig_{:x}_{}", trigger.trigger_slot, now_ts & 0xFFFF),
                    ts: now_ts,
                    slot: trigger.trigger_slot,
                    kind: if is_sell { "sell" } else { "kol_buy" },
                    kol_id: Some(kol_id.clone()),
                    mint: mint_str,
                    symbol: sym,
                    venue: trigger.venue,
                    size_sol: trader_sol_lamports as f64 / 1_000_000_000.0,
                    fanout: 0,
                    winner: None,
                    signature: None,
                    cu_used: 0,
                    reverts: RevertBreakdown::default(),
                    outcome: if is_sell { "sold" } else { "missed" },
                    note: note.clone(),
                },
            });
            return BurstDispatchSummary {
                slot: trigger.trigger_slot,
                total_sent: 0,
                accepted: 0,
                winner: None,
                winning_signature: None,
                results: Vec::new(),
            };
        }
        if self.paused.load(Ordering::Relaxed) {
            if let TriggerKind::KolBuy {
                ref kol_id,
                estimated_kol_spend,
                buy_size_lamports,
                ..
            } = trigger.kind
            {
                let mint_str = pubkey_to_bs58(&trigger.mint);
                let sym = mint_str[..mint_str.len().min(5)].to_string();
                let display_sol = if estimated_kol_spend > 0 {
                    estimated_kol_spend
                } else {
                    buy_size_lamports
                } as f64
                    / 1_000_000_000.0;
                let _ = self.telemetry_tx.try_send(ExecutorTelemetryEvent::BurstDispatched {
                    ts: now_ts,
                    burst: BurstFeedPayload {
                        id: format!("sig_{:x}_{}", trigger.trigger_slot, now_ts & 0xFFFF),
                        ts: now_ts,
                        slot: trigger.trigger_slot,
                        kind: "kol_buy",
                        kol_id: Some(kol_id.clone()),
                        mint: mint_str,
                        symbol: sym,
                        venue: trigger.venue,
                        size_sol: display_sol,
                        fanout: 0,
                        winner: None,
                        signature: None,
                        cu_used: 0,
                        reverts: RevertBreakdown::default(),
                        outcome: "missed",
                        note: Some("Paused".to_string()),
                    },
                });
            }
            return BurstDispatchSummary {
                slot: trigger.trigger_slot,
                total_sent: 0,
                accepted: 0,
                winner: None,
                winning_signature: None,
                results: Vec::new(),
            };
        }
        if let Some(exits) = &self.exit_engine {
            // Only count on-chain confirmed positions (`token_balance > 0`) toward the max-5 cap
            // so strict Slot-0 Custom(6001) reverts never lock out subsequent launches.
            if exits.confirmed_open_count() >= 5 || exits.has_position(&trigger.mint) {
                return BurstDispatchSummary {
                    slot: trigger.trigger_slot,
                    total_sent: 0,
                    accepted: 0,
                    winner: None,
                    winning_signature: None,
                    results: Vec::new(),
                };
            }
        }
        let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone();
        let shadow = self.shadow_mode.load(Ordering::Relaxed);
        let req_buy_lamports = match &trigger.kind {
            TriggerKind::KolBuy { buy_size_lamports, .. } => *buy_size_lamports,
            TriggerKind::ZeroBlockLaunch { dev_buy_lamports, .. } => *dev_buy_lamports,
            TriggerKind::KolObservedSignal { .. } => return BurstDispatchSummary {
                slot: trigger.trigger_slot,
                total_sent: 0,
                accepted: 0,
                winner: None,
                winning_signature: None,
                results: Vec::new(),
            },
        };
        if !shadow {
            if let Some(ref b) = self.breakers.read().ok().and_then(|g| g.clone()) {
                if b.is_tripped() || b.check_pre_buy(req_buy_lamports).is_err() {
                    warn!(buy_lamports = req_buy_lamports, "SafetyCircuitBreakers blocked live buy");
                    return BurstDispatchSummary {
                        slot: trigger.trigger_slot,
                        total_sent: 0,
                        accepted: 0,
                        winner: None,
                        winning_signature: None,
                        results: Vec::new(),
                    };
                }
            }
        }
        // Atomic in-flight + 8s mint dedupe (dedupes Slot 0 LocalShred vs Slot +1 bridge without blocking re-entries).
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        {
            use dashmap::mapref::entry::Entry;
            match self.recent_buy_mints.entry(trigger.mint) {
                Entry::Occupied(mut occ) => {
                    if now_ms.saturating_sub(*occ.get()) < 8_000 {
                        return BurstDispatchSummary {
                            slot: trigger.trigger_slot,
                            total_sent: 0,
                            accepted: 0,
                            winner: None,
                            winning_signature: None,
                            results: Vec::new(),
                        };
                    }
                    occ.insert(now_ms);
                }
                Entry::Vacant(vac) => {
                    vac.insert(now_ms);
                }
            }
        }
        if self.recent_buy_mints.len() > 500 {
            self.recent_buy_mints.retain(|_, &mut t| now_ms.saturating_sub(t) < 8_000);
        }
        let via_jupiter = crate::ingest::uses_jupiter_routing(trigger.venue, &trigger.quote_mint);
        let variants = if via_jupiter {
            Vec::new()
        } else {
            self.fanout.build_variants(
                &trigger,
                &cfg.landers,
                cfg.hot_wallet,
                cfg.tx_version,
                cfg.v1_config,
                &cfg.lookup_tables,
                cfg.buy_slot_ttl,
                cfg.slippage_bps,
                shadow,
            )
        };

        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let burst_id = format!("ev_{:x}_{}", trigger.trigger_slot, ts & 0xFFFF);
        let (kind_str, kol_id, size_sol, trigger_symbol, burst_note) = match &trigger.kind {
            TriggerKind::KolBuy { kol_id, estimated_kol_spend, buy_size_lamports, .. } => {
                let display_lamports = if *estimated_kol_spend > 0 { *estimated_kol_spend } else { *buy_size_lamports };
                (
                    "kol_buy",
                    Some(kol_id.clone()),
                    display_lamports as f64 / 1_000_000_000.0,
                    String::new(),
                    Some(format!("Copied {:.2} SOL", *buy_size_lamports as f64 / 1_000_000_000.0)),
                )
            }
            TriggerKind::ZeroBlockLaunch { dev_buy_lamports, symbol, .. } => (
                "launch",
                None,
                *dev_buy_lamports as f64 / 1_000_000_000.0,
                symbol.clone(),
                None,
            ),
            TriggerKind::KolObservedSignal { kol_id, is_sell, trader_sol_lamports, note } => (
                if *is_sell { "sell" } else { "kol_buy" },
                Some(kol_id.clone()),
                *trader_sol_lamports as f64 / 1_000_000_000.0,
                String::new(),
                note.clone(),
            ),
        };

        let is_token_2022 = builder::detect_base_token_2022(trigger.venue, &trigger.mint, &trigger.dex_accounts);
        let token_program = if is_token_2022 {
            TOKEN_2022_PROGRAM_ID
        } else {
            SPL_TOKEN_PROGRAM_ID
        };
        let ephemeral_ata = if via_jupiter {
            derive_associated_token_account(&cfg.hot_wallet, &trigger.mint, &token_program)
        } else {
            variants
                .first()
                .map(|v| v.tx.ephemeral_token_account)
                .unwrap_or([0u8; 32])
        };
        let high_conviction = matches!(trigger.kind, TriggerKind::KolBuy { .. });
        let (summary, pre_tp_order) = if via_jupiter {
            // Register via_jupiter position AFTER /quote+/swap dispatches so canonical ATA dust never races
            // ahead of the swap and opened_at_secs reflects post-dispatch time.
            let sum = self.execute_jupiter_buy(&trigger, req_buy_lamports, &cfg, shadow).await;
            if !shadow && sum.total_sent > 0 {
                if let Some(exits) = self.exit_engine.as_ref() {
                    let post_ts_secs = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(ts / 1_000);
                    let _ = exits.register_position(
                        crate::exits::ManagedPosition {
                            mint: trigger.mint,
                            pool_or_curve: trigger.pool_pda,
                            bot_token_account: ephemeral_ata,
                            venue: trigger.venue,
                            is_token_2022,
                            opened_at_secs: post_ts_secs,
                            opened_slot: trigger.trigger_slot,
                            entry_price_sol: req_buy_lamports as f64 / 1_000_000_000.0,
                            token_balance: 0,
                            initial_tokens: 0.0,
                            peak_price_sol: 0.0,
                            last_price_sol: 0.0,
                            breakeven_armed: false,
                            instant_tp_fired: false,
                            dex_accounts: trigger.dex_accounts.clone(),
                            same_slot_tp_fired: false,
                            fired_steps: vec![],
                            creator: match &trigger.kind {
                                TriggerKind::ZeroBlockLaunch { creator, .. } => Some(*creator),
                                TriggerKind::KolBuy { kol_wallet, .. } => Some(*kol_wallet),
                                TriggerKind::KolObservedSignal { .. } => None,
                            },
                            kol_id: kol_id.clone(),
                            via_jupiter: true,
                        },
                        false,
                    );
                }
            }
            (sum, None)
        } else {
            // Fire fan_out FIRST and derive exit PDAs + register position concurrently so 0 microseconds
            // of PDA computation ever sit before packets hit the NIC.
            tokio::join!(
                self.fanout.fan_out(trigger.trigger_slot, variants, shadow),
                async {
                    if shadow {
                        return None;
                    }
                    let exits = self.exit_engine.as_ref()?;
                    let exit_dex_accounts = if trigger.venue == Venue::PumpFun
                        && trigger.dex_accounts.len() == 17
                        && trigger.dex_accounts.get(2) == Some(&crate::ingest::WSOL_MINT)
                    {
                        let is_mayhem = trigger.dex_accounts.contains(&crate::ingest::detector::PUMP_FEE_MAYHEM);
                        let mut classic = crate::ingest::detector::build_local_pumpfun_buy_accounts(
                            trigger.mint,
                            trigger.pool_pda,
                            [0u8; 32],
                            is_token_2022,
                            is_mayhem,
                            &[],
                        );
                        if let Some(&assoc) = trigger.dex_accounts.get(6) {
                            if assoc != [0u8; 32] {
                                classic[4] = assoc;
                            }
                        }
                        classic
                    } else {
                        trigger.dex_accounts.clone()
                    };
                    exits.register_position(
                        crate::exits::ManagedPosition {
                            mint: trigger.mint,
                            pool_or_curve: trigger.pool_pda,
                            bot_token_account: ephemeral_ata,
                            venue: trigger.venue,
                            is_token_2022,
                            opened_at_secs: ts / 1_000,
                            opened_slot: trigger.trigger_slot,
                            entry_price_sol: req_buy_lamports as f64 / 1_000_000_000.0,
                            token_balance: 0,
                            initial_tokens: 0.0,
                            peak_price_sol: 0.0,
                            last_price_sol: 0.0,
                            breakeven_armed: false,
                            instant_tp_fired: false,
                            dex_accounts: exit_dex_accounts,
                            same_slot_tp_fired: false,
                            fired_steps: vec![],
                            creator: match &trigger.kind {
                                TriggerKind::ZeroBlockLaunch { creator, .. } => Some(*creator),
                                TriggerKind::KolBuy { kol_wallet, .. } => Some(*kol_wallet),
                                TriggerKind::KolObservedSignal { .. } => None,
                            },
                            kol_id: kol_id.clone(),
                            via_jupiter: false,
                        },
                        high_conviction,
                    )
                }
            )
        };
        if summary.winner.is_none() {
            self.recent_buy_mints.remove(&trigger.mint);
            // M6: Only immediately remove position if 0 txs were actually sent; if txs went on the wire
            // and HTTP ACKs timed out, let the 8s on-chain pruner check raw_tok_bal so a real fill is never orphaned.
            if !shadow {
                if let Some(exits) = &self.exit_engine {
                    if summary.total_sent == 0 {
                        exits.remove_position(&trigger.mint);
                    } else {
                        exits.mark_exposure_uncounted(&trigger.mint);
                    }
                }
            }
        }
        if !shadow {
            if let Some(ref b) = self.breakers.read().ok().and_then(|g| g.clone()) {
                if let Err(trip) = b.record_buy_outcome(summary.winner.is_some(), req_buy_lamports) {
                    warn!(?trip, "SafetyCircuitBreakers tripped ? auto-pausing ExecutorService");
                    self.set_paused(true);
                    let _ = self.telemetry_tx.try_send(ExecutorTelemetryEvent::EngineStatus {
                        ts,
                        status: "PAUSED",
                        reason: format!("Safety circuit breaker tripped: {:?}", trip),
                        source: "bridge",
                    });
                }
            }
        }
        let outcome = if shadow {
            "shadow"
        } else if summary.winner.is_some() {
            "filled"
        } else {
            "missed"
        };

        if summary.winner.is_some() && !shadow {
            if let Some(_exits) = &self.exit_engine {
                let tp_order = pre_tp_order;
                // Note: live UI `position_updated` is emitted by the 1s on-chain ExitEngine monitor
                // ONLY once `raw_tok_bal > 0` is confirmed on-chain (prevents ghost positions when a Jito TX reverts).

                // Fhbh1D same-slot 25% opening TP1 via Program #4 percentage sell router (skipped in direct native mode until token balance is read)
                let direct_native = std::env::var("WHAL_DIRECT_NATIVE_DEX")
                    .ok()
                    .map(|v| matches!(v.trim(), "1" | "true" | "TRUE"))
                    .unwrap_or(false);
                if !direct_native && !via_jupiter {
                    if let Some(order) = tp_order {
                        let progs = self.fanout.programs();
                        let target_dex = match trigger.venue {
                            Venue::PumpFun => progs.pumpfun_program,
                            Venue::PumpSwap => progs.pumpswap_program,
                            Venue::RaydiumLaunchLab => crate::ingest::detector::LAUNCHLAB_PROGRAM_ID,
                            Venue::RaydiumCpmm => crate::ingest::detector::RAYDIUM_CPMM_PROGRAM_ID,
                            Venue::MeteoraDlmm | Venue::Jupiter => crate::ingest::detector::RAYDIUM_CPMM_PROGRAM_ID,
                        };
                        let cpi_accounts = builder::build_venue_cpi_accounts(
                            trigger.venue,
                            &trigger.dex_accounts,
                            cfg.hot_wallet,
                            ephemeral_ata,
                            None,
                            token_program,
                        );
                        let sell_params = crate::exits::SellTxParams {
                            sell_router_program: progs.sell_router_program,
                            target_dex_program: target_dex,
                            venue: trigger.venue,
                            hot_wallet: cfg.hot_wallet,
                            bot_token_account: ephemeral_ata,
                            pool_or_curve: trigger.pool_pda,
                            is_token_2022,
                            pre_balance: 0,
                            sell_pct: order.sell_pct,
                            min_quote_out: 1,
                            min_liquidity_floor_lamports: 5_000_000_000,
                            current_slot: trigger.trigger_slot,
                            close_on_full_exit: order.close_account,
                            cpi_accounts,
                        };
                        let _ = self.execute_sell(sell_params).await;
                    }
                }
            }
        }

        let _ = self.telemetry_tx.try_send(ExecutorTelemetryEvent::BurstDispatched {
            ts,
            burst: BurstFeedPayload {
                id: burst_id.clone(),
                ts,
                slot: trigger.trigger_slot,
                kind: kind_str,
                kol_id,
                mint: pubkey_to_bs58(&trigger.mint),
                symbol: if trigger_symbol.is_empty() {
                    let m = pubkey_to_bs58(&trigger.mint);
                    m[..m.len().min(5)].to_string()
                } else {
                    trigger_symbol.clone()
                },
                venue: trigger.venue,
                size_sol,
                fanout: summary.total_sent,
                winner: summary.winner,
                signature: summary.winning_signature.clone(),
                cu_used: if summary.winner.is_some() { 48_000 } else { 2_500 },
                reverts: RevertBreakdown::default(),
                outcome,
                note: if shadow { Some("Shadow mode: simulated, nothing sent".into()) } else { burst_note },
            },
        });

        let _ = self.telemetry_tx.try_send(ExecutorTelemetryEvent::TxLanded {
            ts,
            burst_id,
            slot: trigger.trigger_slot,
            outcome,
            lander: summary.winner,
            signature: summary.winning_signature.clone(),
        });

        summary
    }
}
