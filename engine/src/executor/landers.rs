//! Multi-Lander Concurrent SWQoS Fan-Out Engine.
//!
//! Spawns parallel async tasks submitting distinct-signature transaction variants
//! (varying durable nonce, tip account, and priority fee/tip) across all enabled
//! SWQoS providers: Jito, Temporal/Nozomi, Stellium, LandX, Bloom/BlockRazor, Astralane, Glaive, Speed/FastLanes, Direct TPU.

use std::sync::Arc;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;
use tracing::{debug, info};

use crate::ingest::{PubkeyBytes, TriggerEvent, TriggerKind, Venue};
use super::builder::{
    BuildVariantParams, BuiltTransaction, TxBuilder, TxVersion, V1TransactionConfig,
    TOKEN_2022_PROGRAM_ID,
};
use super::leader_geo::{effective_region_for_lander, resolve_lander_url, LeaderGeoRouter};
use super::nonce::NoncePool;
use super::wire::{serialize_and_sign_tx_with_alts, HotWalletSigner, LoadedLookupTable};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LanderId {
    Jito,
    Nozomi,
    Zeroslot,
    Stellium,
    Landx,
    Bloom,
    Astralane,
    Glaive,
    Fastlanes,
    Tpu,
}

#[derive(Debug, Clone)]
pub struct LanderConfig {
    pub id: LanderId,
    pub enabled: bool,
    pub endpoint_url: String,
    pub auth_token: Option<String>,
    pub tip_accounts: Vec<PubkeyBytes>,
    pub min_tip_lamports: u64,
    pub max_tip_lamports: u64,
    pub fanout: usize,
}

#[derive(Debug, Clone)]
pub struct VariantDispatch {
    pub lander: LanderId,
    pub variant_idx: usize,
    pub endpoint_url: String,
    pub auth_token: Option<String>,
    pub tip_lamports: u64,
    pub tx: BuiltTransaction,
    pub cu_limit: u32,
    pub is_bucket_b: bool,
}

/// Returns configured 0-tip Direct Staked SWQoS RPC URLs (from `WHAL_DIRECT_SWQOS_URLS`,
/// comma-separated, falling back to `WHAL_RPC_HTTP_URL` unless `WHAL_DIRECT_SWQOS_DISABLE=1`).
pub fn direct_swqos_urls() -> Vec<String> {
    static CACHE: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        if std::env::var("WHAL_DIRECT_SWQOS_DISABLE")
            .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes"))
            .unwrap_or(false)
        {
            return Vec::new();
        }
        if let Ok(raw) = std::env::var("WHAL_DIRECT_SWQOS_URLS") {
            let urls: Vec<String> = raw
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| s.starts_with("http"))
                .collect();
            if !urls.is_empty() {
                return urls;
            }
        }
        if let Ok(rpc) = std::env::var("WHAL_RPC_HTTP_URL") {
            let trimmed = rpc.trim();
            if trimmed.starts_with("http") {
                return vec![trimmed.to_string()];
            }
        }
        Vec::new()
    }).clone()
}

static TIP_ROTATION: [std::sync::atomic::AtomicUsize; 10] = [
    std::sync::atomic::AtomicUsize::new(0), std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0), std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0), std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0), std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0), std::sync::atomic::AtomicUsize::new(0),
];
static TIGHT_PF_CU_TRIPPED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static BUCKET_B_CU_WINDOW: std::sync::OnceLock<std::sync::Mutex<std::collections::VecDeque<bool>>> =
    std::sync::OnceLock::new();

#[derive(Debug, Clone)]
pub struct VariantSubmitResult {
    pub lander: LanderId,
    pub variant_idx: usize,
    pub accepted: bool,
    pub signature: Option<String>,
    pub error: Option<String>,
    pub rtt_ms: u64,
}

#[derive(Debug, Clone)]
pub struct BurstDispatchSummary {
    pub slot: u64,
    pub total_sent: usize,
    pub accepted: usize,
    pub winner: Option<LanderId>,
    pub winning_signature: Option<String>,
    pub results: Vec<VariantSubmitResult>,
}

pub struct LanderFanOut {
    builder: Arc<TxBuilder>,
    nonces: NoncePool,
    http: reqwest::Client,
    signer: Option<Arc<HotWalletSigner>>,
    recent_blockhash: Arc<std::sync::RwLock<[u8; 32]>>,
    loaded_alts: Arc<std::sync::RwLock<Arc<Vec<LoadedLookupTable>>>>,
    leader_geo: Arc<LeaderGeoRouter>,
}

impl LanderFanOut {
    pub fn new(builder: Arc<TxBuilder>, nonces: NoncePool) -> Self {
        Self::with_signer(builder, nonces, None)
    }

    pub fn with_signer(
        builder: Arc<TxBuilder>,
        nonces: NoncePool,
        signer: Option<Arc<HotWalletSigner>>,
    ) -> Self {
        let http = reqwest::Client::builder()
            .tcp_nodelay(true)
            .tcp_keepalive(std::time::Duration::from_secs(10))
            .http2_keep_alive_interval(Some(std::time::Duration::from_secs(10)))
            .http2_keep_alive_while_idle(true)
            .http2_adaptive_window(true)
            .pool_idle_timeout(std::time::Duration::from_secs(120))
            .pool_max_idle_per_host(32)
            .timeout(std::time::Duration::from_secs(4))
            .build()
            .unwrap_or_default();
        Self {
            builder,
            nonces,
            http,
            signer,
            recent_blockhash: Arc::new(std::sync::RwLock::new([0u8; 32])),
            loaded_alts: Arc::new(std::sync::RwLock::new(Arc::new(Vec::new()))),
            leader_geo: Arc::new(LeaderGeoRouter::new()),
        }
    }

    pub fn set_loaded_alts(&self, alts: Vec<LoadedLookupTable>) {
        if let Ok(mut g) = self.loaded_alts.write() {
            *g = Arc::new(alts);
        }
    }

    pub fn set_recent_blockhash(&self, hash: [u8; 32]) {
        if let Ok(mut g) = self.recent_blockhash.write() {
            *g = hash;
        }
    }

    fn resolve_nonce_or_blockhash(&self, shadow: bool) -> Option<(PubkeyBytes, [u8; 32])> {
        let picked = if shadow {
            self.nonces.next_ready()
        } else {
            self.nonces.take_ready()
        };
        if let Some(n) = picked {
            return Some((n.pubkey, n.nonce_hash));
        }
        // Distinct priority_fee_lamports per variant guarantees unique Solana signatures even on shared blockhash.
        let bh = self.recent_blockhash.read().map(|g| *g).unwrap_or([0u8; 32]);
        if bh != [0u8; 32] {
            Some(([0u8; 32], bh))
        } else {
            None
        }
    }

    pub fn leader_geo(&self) -> Arc<LeaderGeoRouter> {
        Arc::clone(&self.leader_geo)
    }

    pub fn nonce_pool(&self) -> NoncePool {
        self.nonces.clone()
    }

    pub fn programs(&self) -> &super::builder::ProgramIds {
        self.builder.programs()
    }

    pub fn http_client(&self) -> reqwest::Client {
        self.http.clone()
    }

    /// Generates distinct-signature Lighthouse-protected instant sell variants across ALL enabled EU landers:
    /// - Fans out to every enabled lander (`0slot` 2, `Nozomi` 2, `BlockRazor` 2, `Astralane` 2, `Jito` 1 to avoid 429)
    /// - Uses each lander's verified `max_tip_lamports` (guaranteed above dynamic min tip) + `100k` lamport priority fee
    ///   so auto-exits, 100% manual sells, and panic exits land in 1 slot (~400ms).
    #[allow(clippy::too_many_arguments)]
    pub fn build_sell_variants(
        &self,
        sell_ixs: &[super::builder::InstructionSpec],
        landers: &[LanderConfig],
        hot_wallet: PubkeyBytes,
        bot_token_account: PubkeyBytes,
        version: TxVersion,
        base_v1_cfg: V1TransactionConfig,
        lookup_tables: &[PubkeyBytes],
        urgent: bool,
        slot: u64,
        shadow: bool,
    ) -> Vec<VariantDispatch> {
        const SELL_PRIORITY_FEE_FLOOR: u64 = 100_000; // 0.0001 SOL instant sell priority fee

        let mut variants = Vec::new();
        let Some((burst_nonce_pubkey, burst_nonce_hash)) = self.resolve_nonce_or_blockhash(shadow) else {
            return variants;
        };
        // Routine partial TP exits (!urgent) use only the top 2 fastest landers (Astralane + Jito,
        // fallback to first 2 enabled) to cut exit fee drag while urgent 100% SL/mirror-sells fan out to all.
        let active_landers: Vec<&LanderConfig> = if urgent {
            landers.iter().filter(|l| l.enabled && l.fanout > 0).collect()
        } else {
            let mut preferred: Vec<&LanderConfig> = landers
                .iter()
                .filter(|l| l.enabled && l.fanout > 0 && matches!(l.id, LanderId::Astralane | LanderId::Jito))
                .collect();
            if preferred.len() < 2 {
                for l in landers.iter().filter(|l| l.enabled && l.fanout > 0) {
                    if !preferred.iter().any(|p| p.id == l.id) {
                        preferred.push(l);
                        if preferred.len() >= 2 {
                            break;
                        }
                    }
                }
            }
            preferred
        };
        for lander in active_landers {
            // With shared durable nonce, cap sell_fanout to 1 per lander (each lander has a distinct tip_account -> distinct sig,
            // and the first lander to land invalidates all others at the leader with 0 reverted priority fees!).
            let sell_fanout = if burst_nonce_pubkey != [0u8; 32] || lander.id == LanderId::Jito {
                1
            } else {
                lander.fanout.min(2)
            };
            for idx in 0..sell_fanout {
                let (nonce_pubkey, nonce_hash) = (burst_nonce_pubkey, burst_nonce_hash);
                let tip_account = if lander.tip_accounts.is_empty() {
                    hot_wallet
                } else {
                    lander.tip_accounts[(TIP_ROTATION[(lander.id as usize) % 10].fetch_add(1, std::sync::atomic::Ordering::Relaxed) + idx) % lander.tip_accounts.len()]
                };
                // Keep sells cheap at each lander's verified `min_tip_lamports` (0.00105 SOL; Jito 0.0005 SOL)
                // so bumping `max_tip_sol` (e.g. 0.0035 SOL) for Slot-0 buy priority never overpays on exits.
                let tip_lamports = if lander.id == LanderId::Tpu {
                    0
                } else if urgent {
                    lander.max_tip_lamports.max(lander.min_tip_lamports).max(100_000)
                } else {
                    lander.min_tip_lamports.max(100_000)
                };

                let mut v1_cfg = base_v1_cfg;
                v1_cfg.priority_fee_lamports = v1_cfg
                    .priority_fee_lamports
                    .max(SELL_PRIORITY_FEE_FLOOR)
                    .saturating_add((idx as u64) * 100);

                let tx = self.builder.build_sell_tx(
                    sell_ixs.to_vec(),
                    hot_wallet,
                    bot_token_account,
                    nonce_pubkey,
                    nonce_hash,
                    tip_account,
                    tip_lamports,
                    version,
                    v1_cfg,
                    lookup_tables,
                );
                let sell_region = effective_region_for_lander(lander.id, self.leader_geo.region_for_slot(slot));
                let sell_url = resolve_lander_url(lander.id, &lander.endpoint_url, sell_region);
                variants.push(VariantDispatch {
                    lander: lander.id,
                    variant_idx: idx,
                    endpoint_url: sell_url,
                    auth_token: lander.auth_token.clone(),
                    tip_lamports,
                    tx,
                    cu_limit: v1_cfg.compute_unit_limit,
                    is_bucket_b: false,
                });
            }
        }
        variants
    }

    /// Generates distinct-signature variants across all enabled SWQoS providers.
    #[allow(clippy::too_many_arguments)]
    pub fn build_variants(
        &self,
        trigger: &TriggerEvent,
        landers: &[LanderConfig],
        hot_wallet: PubkeyBytes,
        version: TxVersion,
        base_v1_cfg: V1TransactionConfig,
        lookup_tables: &[PubkeyBytes],
        buy_slot_ttl: u64,
        slippage_bps: u64,
        shadow: bool,
    ) -> Vec<VariantDispatch> {
        let mut variants = Vec::new();
        // Shared durable nonce across all landers in this buy burst: distinct tip_accounts give distinct signatures,
        // and once the 1st lander lands, all other landers' txs become invalid before execution (0 wasted priority fees!).
        let Some((burst_nonce_pubkey, burst_nonce_hash)) = self.resolve_nonce_or_blockhash(shadow) else {
            return variants;
        };
        let leader_region = self.leader_geo.region_for_slot(trigger.trigger_slot);
        let mut effective_landers: Vec<LanderConfig> = landers.to_vec();
        if !effective_landers.iter().any(|l| l.enabled && l.id == LanderId::Tpu) {
            for url in direct_swqos_urls() {
                effective_landers.push(LanderConfig {
                    id: LanderId::Tpu,
                    enabled: true,
                    endpoint_url: url,
                    auth_token: None,
                    tip_accounts: Vec::new(),
                    min_tip_lamports: 0,
                    max_tip_lamports: 0,
                    fanout: 1,
                });
            }
        }
        let mut tpu_seq: u64 = 0;
        for lander in &effective_landers {
            if !lander.enabled || lander.fanout == 0 {
                continue;
            }
            for idx in 0..lander.fanout {
                let (nonce_pubkey, nonce_hash) = (burst_nonce_pubkey, burst_nonce_hash);
                let tip_account = if lander.tip_accounts.is_empty() {
                    hot_wallet
                } else {
                    lander.tip_accounts[(TIP_ROTATION[(lander.id as usize) % 10].fetch_add(1, std::sync::atomic::Ordering::Relaxed) + idx) % lander.tip_accounts.len()]
                };
                // Fhbh1D-style Slot-0 spray + optional Tier-B safety net:
                // - When buy_slot_ttl == 0: 100% of variants are strict Slot +0 ONLY (max_tip_lamports).
                // - When lander.fanout == 1: ALWAYS pay max_tip_lamports so single-shot landers compete for Slot +0
                //   while respecting the configured buy_slot_ttl.
                // - When buy_slot_ttl > 0 & fanout >= 2: ALL 0..(fanout-1) variants are Tier A (Slot +0, max_tip_lamports)
                //   and only the final variant (idx == fanout - 1) is Tier B (Slot +1..+ttl, min_tip_lamports).
                let is_tier_a = buy_slot_ttl == 0 || lander.fanout == 1 || (lander.fanout >= 2 && idx + 1 < lander.fanout);
                let variant_ttl = if buy_slot_ttl == 0 || (lander.fanout >= 2 && idx + 1 < lander.fanout) {
                    0
                } else {
                    buy_slot_ttl.clamp(1, 4)
                };
                let tip_lamports = if lander.id == LanderId::Tpu {
                    0
                } else if is_tier_a {
                    lander.max_tip_lamports
                } else {
                    lander.min_tip_lamports
                };

                // Tiny 100-lamport priority fee jitter per variant (Fhbh1D pattern: ~0.000007 SOL failed tx cost)
                // so every signature is guaranteed distinct while 99.9% of the bribe stays in the conditional tip.
                // Feature flag WHAL_FF_TIGHT_PUMPFUN_CU=1 (with optional 50/50 per-trade A/B via WHAL_FF_AB_TEST=1):
                // sets Pump.fun CU limit from measured p99 + 5% (91.1k with WSOL churn, 74k without V3 WSOL churn)
                // while keeping total priority_fee_lamports identical (raises microLamports/CU proportionally).
                static FF_TIGHT_PF_CU: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                static FF_SKIP_V3_WSOL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                static FF_AB_TEST: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                let ab_test = *FF_AB_TEST.get_or_init(|| {
                    std::env::var("WHAL_FF_AB_TEST")
                        .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes"))
                        .unwrap_or(false)
                });
                let ab_treatment = !ab_test || (trigger.opportunity_key[0] & 1) == 1;
                let tight_pf_cu = ab_treatment
                    && !TIGHT_PF_CU_TRIPPED.load(std::sync::atomic::Ordering::Relaxed)
                    && *FF_TIGHT_PF_CU.get_or_init(|| {
                        std::env::var("WHAL_FF_TIGHT_PUMPFUN_CU")
                            .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes"))
                            .unwrap_or(false)
                    });
                let skip_v3_wsol = ab_treatment && *FF_SKIP_V3_WSOL.get_or_init(|| {
                    std::env::var("WHAL_FF_SKIP_V3_WSOL_CHURN")
                        .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes"))
                        .unwrap_or(false)
                });
                let mut v1_cfg = base_v1_cfg;
                if tight_pf_cu && trigger.venue == Venue::PumpFun {
                    let cap = if skip_v3_wsol { 96_000 } else { 102_000 };
                    v1_cfg.compute_unit_limit = v1_cfg.compute_unit_limit.min(cap);
                }
                if idx == 0 && variants.is_empty() && trigger.detected_at_us > 0 {
                    let now_us = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_micros() as u64)
                        .unwrap_or(0);
                    let shred_to_send_us = now_us.saturating_sub(trigger.detected_at_us);
                    let ab_bucket = if !ab_test { "OFF" } else if ab_treatment { "B_FLAGS_ON" } else { "A_CONTROL" };
                    info!(
                        slot = trigger.trigger_slot,
                        ab_bucket,
                        shred_to_send_us,
                        cu_limit = v1_cfg.compute_unit_limit,
                        skip_v3_wsol,
                        leader_region = leader_region.as_str(),
                        "Pre-dispatch telemetry (shred->send us & A/B bucket)"
                    );
                }
                if lander.id == LanderId::Tpu {
                    static DIRECT_FLOOR: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
                    let direct_floor = *DIRECT_FLOOR.get_or_init(|| {
                        std::env::var("WHAL_DIRECT_SWQOS_FEE_LAMPORTS")
                            .ok()
                            .and_then(|v| v.parse::<u64>().ok())
                            .unwrap_or(1_200_000)
                    });
                    v1_cfg.priority_fee_lamports = v1_cfg
                        .priority_fee_lamports
                        .max(direct_floor)
                        .saturating_add((tpu_seq + idx as u64) * 100);
                    tpu_seq = tpu_seq.wrapping_add(1);
                } else {
                    v1_cfg.priority_fee_lamports = v1_cfg
                        .priority_fee_lamports
                        .saturating_add((idx as u64) * 100);
                }

                let is_token_2022_mint = super::builder::detect_base_token_2022(trigger.venue, &trigger.mint, &trigger.dex_accounts);
                let use_standalone_guard_for_pumpswap = trigger.venue == Venue::PumpSwap;
                // Compute on-chain Pump.fun slippage cap (`min_tokens_out`) from Slot-0 x*y=k reserves
                // so pre-pumped sniper tops (>slippage_bps above post-dev-buy price) revert with 0 SOL tip paid.
                let min_tokens_out: u64 = match &trigger.kind {
                    TriggerKind::ZeroBlockLaunch {
                        dev_buy_lamports,
                        initial_dev_buy_lamports,
                        ..
                    } if trigger.venue == Venue::PumpFun => {
                        const V_SOL_INIT: u128 = 30_000_000_000;
                        const V_TOK_INIT: u128 = 1_073_000_000_000_000;
                        const K: u128 = V_SOL_INIT * V_TOK_INIT;
                        let dev_in = if *initial_dev_buy_lamports > 0 {
                            (*initial_dev_buy_lamports as u128 * 99) / 100
                        } else {
                            // Conservative fallback if bridge didn't supply dev buy size
                            2_000_000_000u128
                        };
                        let v_sol = V_SOL_INIT + dev_in;
                        let v_tok = K / v_sol;
                        let net_in = ((*dev_buy_lamports).clamp(10_000_000, 50_000_000_000) as u128 * 99) / 100;
                        let expected = (v_tok * net_in) / (v_sol + net_in);
                        let slip = slippage_bps.clamp(800, 3500) as u128;
                        let floored = (expected * (10_000 - slip)) / 10_000;
                        (floored as u64).max(1)
                    }
                    _ => 1,
                };

                let params = BuildVariantParams {
                    version,
                    v1_config: v1_cfg,
                    lookup_tables: lookup_tables.to_vec(),
                    hot_wallet,
                    nonce_account: nonce_pubkey,
                    nonce_hash,
                    tip_account,
                    tip_lamports,
                    buy_slot_ttl: variant_ttl,
                    is_token_2022_mint,
                    use_standalone_guard_for_pumpswap,
                    min_tokens_out,
                };
                let tx = self.builder.build_buy_tx(trigger, &params);
                let eff_region = effective_region_for_lander(lander.id, leader_region);
                let regional_url = resolve_lander_url(lander.id, &lander.endpoint_url, eff_region);
                variants.push(VariantDispatch {
                    lander: lander.id,
                    variant_idx: idx,
                    endpoint_url: regional_url,
                    auth_token: lander.auth_token.clone(),
                    tip_lamports,
                    tx,
                    cu_limit: v1_cfg.compute_unit_limit,
                    is_bucket_b: tight_pf_cu && trigger.venue == Venue::PumpFun,
                });
            }
        }
        variants
    }

    /// Concurrently fans out all prepared transaction variants across every enabled SWQoS provider.
    pub async fn fan_out(&self, slot: u64, variants: Vec<VariantDispatch>, shadow_mode: bool) -> BurstDispatchSummary {
        let total_sent = variants.len();
        if shadow_mode {
            info!(slot, total_sent, "Shadow mode: burst simulated, nothing transmitted");
            return BurstDispatchSummary {
                slot,
                total_sent,
                accepted: 0,
                winner: None,
                winning_signature: None,
                results: Vec::new(),
            };
        }

        let burst_cu_limit = variants.first().map(|v| v.cu_limit).unwrap_or(0);
        let burst_is_bucket_b = variants.first().map(|v| v.is_bucket_b).unwrap_or(false);
        if let Some(nonce_pk) = variants
            .first()
            .and_then(|v| v.tx.instructions.first())
            .filter(|ix| ix.label == "advance_nonce")
            .and_then(|ix| ix.accounts.first())
            .map(|a| a.pubkey)
        {
            self.nonces.mark_consumed(&nonce_pk);
        }

        let alts_snap = self.loaded_alts.read().map(|g| Arc::clone(&g)).unwrap_or_else(|_| Arc::new(Vec::new()));
        let mut set = JoinSet::new();
        for v in variants {
            let client = self.http.clone();
            let signer = self.signer.clone();
            let alts = alts_snap.clone();
            set.spawn(async move { submit_variant(client, signer, alts, v).await });
        }

        let mut results = Vec::with_capacity(total_sent);
        let mut winner = None;
        let mut winning_signature = None;
        let mut accepted = 0usize;

        // Return as soon as the 1st accepted HTTP ACK arrives (typically 1-7ms) so UI/telemetry
        // and immediate post-buy actions (e.g. same-slot TP) never block on slower landers (72-298ms).
        // All remaining in-flight landers finish in a detached background task for full breakdown + CU telemetry.
        while let Some(joined) = set.join_next().await {
            if let Ok(res) = joined {
                let is_acc = res.accepted;
                if is_acc {
                    accepted += 1;
                    if winner.is_none() {
                        winner = Some(res.lander);
                        winning_signature = res.signature.clone();
                    }
                }
                results.push(res);
                if is_acc {
                    break;
                }
            }
        }

        let summary_results = results.clone();
        let http = self.http.clone();
        let leader_region = self.leader_geo.region_for_slot(slot).as_str();
        let bg_winner = winner;
        tokio::spawn(async move {
            let mut bg_accepted = accepted;
            while let Some(joined) = set.join_next().await {
                if let Ok(res) = joined {
                    if res.accepted {
                        bg_accepted += 1;
                    }
                    results.push(res);
                }
            }

            // Zero-latency-impact post-burst per-lander breakdown (with per-route ack ms) so 429 / 400 / tip-too-low errors are never invisible.
            let mut by_lander: std::collections::BTreeMap<String, (usize, usize, u64, Option<String>)> =
                std::collections::BTreeMap::new();
            for r in &results {
                let e = by_lander.entry(format!("{:?}", r.lander)).or_insert((0, 0, u64::MAX, None));
                if r.rtt_ms < e.2 {
                    e.2 = r.rtt_ms;
                }
                if r.accepted {
                    e.0 += 1;
                } else {
                    e.1 += 1;
                    if e.3.is_none() {
                        e.3 = r.error.clone();
                    }
                }
            }
            let breakdown: Vec<String> = by_lander
                .into_iter()
                .map(|(k, (ok, err, min_ms, sample))| {
                    let ms_tag = if min_ms == u64::MAX { 0 } else { min_ms };
                    match sample {
                        Some(s) if err > 0 => format!("{k}={ok}ok/{err}err/{ms_tag}ms({s})"),
                        _ => format!("{k}={ok}ok/{err}err/{ms_tag}ms"),
                    }
                })
                .collect();
            info!(
                slot,
                total_sent,
                accepted = bg_accepted,
                winner = ?bg_winner,
                leader_region,
                landers = %breakdown.join(", "),
                "Burst fan-out lander breakdown"
            );

            // Zero-hot-path post-trade CU logger + Bucket B ComputeBudgetExceeded (>1% rolling 50 tx) auto-fallback.
            // All variants in a durable-nonce burst share a nonce, so the first HTTP 200 ACK is often NOT the tx
            // that landed on-chain. Batch-check all accepted signatures with `getSignatureStatuses` first to find
            // the actual on-chain landed signature + lander, then fetch `getTransaction` on that signature.
            let accepted_sigs: Vec<(LanderId, String)> = results
                .iter()
                .filter_map(|r| {
                    if r.accepted {
                        r.signature.as_ref().map(|s| (r.lander, s.clone()))
                    } else {
                        None
                    }
                })
                .collect();
            if !accepted_sigs.is_empty() {
                if let Ok(rpc_url) = std::env::var("WHAL_RPC_HTTP_URL") {
                    if !rpc_url.trim().is_empty() {
                        let sig_list: Vec<&str> = accepted_sigs.iter().map(|(_, s)| s.as_str()).collect();
                        let status_body = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "method": "getSignatureStatuses",
                            "params": [sig_list, { "searchTransactionHistory": false }]
                        });
                        let mut landed: Option<(LanderId, String)> = None;
                        for wait_ms in [2_500u64, 2_500u64] {
                            tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
                            if let Ok(resp) = http.post(&rpc_url).json(&status_body).send().await {
                                if let Ok(val) = resp.json::<serde_json::Value>().await {
                                    if let Some(arr) = val.pointer("/result/value").and_then(|v| v.as_array()) {
                                        // Prefer the first confirmed/finalized landed tx with err == null; otherwise record the first confirmed non-null landed tx (e.g. CU exceeded revert).
                                        let mut first_non_null: Option<(LanderId, String)> = None;
                                        for (i, st) in arr.iter().enumerate() {
                                            if !st.is_null() {
                                                let is_confirmed = st
                                                    .get("confirmationStatus")
                                                    .and_then(|c| c.as_str())
                                                    .map(|c| c == "confirmed" || c == "finalized")
                                                    .unwrap_or(false);
                                                if !is_confirmed {
                                                    continue;
                                                }
                                                if let Some((lid, s)) = accepted_sigs.get(i) {
                                                    if st.get("err").map(|e| e.is_null()).unwrap_or(false) {
                                                        landed = Some((*lid, s.clone()));
                                                        break;
                                                    } else if first_non_null.is_none() {
                                                        first_non_null = Some((*lid, s.clone()));
                                                    }
                                                }
                                            }
                                        }
                                        if landed.is_none() {
                                            landed = first_non_null;
                                        }
                                    }
                                }
                            }
                            if landed.is_some() {
                                break;
                            }
                        }
                        let Some((on_chain_lander, sig_c)) = landed else {
                            return;
                        };
                        let body = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "method": "getTransaction",
                            "params": [sig_c, { "encoding": "json", "maxSupportedTransactionVersion": 1, "commitment": "confirmed" }]
                        });
                        if let Ok(resp) = http.post(&rpc_url).json(&body).send().await {
                            if let Ok(val) = resp.json::<serde_json::Value>().await {
                                if let Some(meta) = val.pointer("/result/meta") {
                                    let cu_used = meta.get("computeUnitsConsumed").and_then(|v| v.as_u64()).unwrap_or(0);
                                    let err_str = meta.get("err").map(|e| e.to_string()).unwrap_or_default();
                                    let logs_str = meta.get("logMessages").map(|l| l.to_string()).unwrap_or_default();
                                    let cu_exceeded = err_str.contains("ComputationalBudgetExceeded")
                                        || err_str.contains("ExceededCUsMeter")
                                        || logs_str.contains("exceeded CUs meter");
                                    let ab_bucket = if burst_is_bucket_b { "B_FLAGS_ON" } else { "A_CONTROL" };
                                    info!(
                                        slot,
                                        on_chain_lander = ?on_chain_lander,
                                        sig = %sig_c,
                                        ab_bucket,
                                        cu_used,
                                        cu_limit = burst_cu_limit,
                                        cu_exceeded,
                                        "Post-trade CU telemetry"
                                    );
                                    if burst_is_bucket_b {
                                        let lock = BUCKET_B_CU_WINDOW.get_or_init(|| {
                                            std::sync::Mutex::new(std::collections::VecDeque::with_capacity(50))
                                        });
                                        if let Ok(mut q) = lock.lock() {
                                            if q.len() >= 50 {
                                                q.pop_front();
                                            }
                                            q.push_back(cu_exceeded);
                                            let fails = q.iter().filter(|&&f| f).count();
                                            if q.len() >= 10 && fails * 100 > q.len() && !TIGHT_PF_CU_TRIPPED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                                                tracing::error!(
                                                    slot,
                                                    fails,
                                                    window = q.len(),
                                                    "AUTO-FALLBACK ALERT: Disabled WHAL_FF_TIGHT_PUMPFUN_CU after ComputeBudgetExceeded exceeded 1% in Bucket B"
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });

        BurstDispatchSummary {
            slot,
            total_sent,
            accepted,
            winner,
            winning_signature,
            results: summary_results,
        }
    }
}

async fn submit_variant(
    client: reqwest::Client,
    signer: Option<Arc<HotWalletSigner>>,
    alts: Arc<Vec<LoadedLookupTable>>,
    v: VariantDispatch,
) -> VariantSubmitResult {
    let Some(signer) = signer else {
        return VariantSubmitResult {
            lander: v.lander,
            variant_idx: v.variant_idx,
            accepted: false,
            signature: None,
            error: Some("HotWalletSigner not configured (set WHAL_HOT_WALLET_KEYPAIR)".into()),
            rtt_ms: 0,
        };
    };

    let (wire_bytes, computed_sig) = serialize_and_sign_tx_with_alts(&v.tx, &signer, &alts);
    let encoded_tx = BASE64.encode(&wire_bytes);

    debug!(
        lander = ?v.lander,
        variant = v.variant_idx,
        tip = v.tip_lamports,
        sig = %computed_sig,
        bytes = wire_bytes.len(),
        endpoint = %v.endpoint_url,
        "Submitting signed SWQoS variant"
    );

    let mut target_url = v.endpoint_url.clone();
    let is_blockrazor = target_url.contains("blockrazor.xyz");

    let mut payload_body = String::with_capacity(encoded_tx.len() + 140);
    if is_blockrazor {
        payload_body.push_str("{\"transaction\":\"");
        payload_body.push_str(&encoded_tx);
        payload_body.push_str("\",\"mode\":\"fast\",\"revertProtection\":false}");
    } else {
        use std::fmt::Write;
        let _ = write!(
            payload_body,
            "{{\"jsonrpc\":\"2.0\",\"id\":{},\"method\":\"sendTransaction\",\"params\":[\"{}\",{{\"encoding\":\"base64\",\"skipPreflight\":true,\"maxRetries\":0}}]}}",
            v.variant_idx + 1,
            encoded_tx
        );
    }

    static ENV_ZEROSLOT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    static ENV_ASTRALANE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    static ENV_NOZOMI: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    static ENV_LANDX: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    static ENV_BLOCKRAZOR: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

    let effective_tok = v
        .auth_token
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            if target_url.contains("0slot.trade") {
                ENV_ZEROSLOT.get_or_init(|| std::env::var("WHAL_ZEROSLOT_API_KEY").ok().filter(|s| !s.is_empty())).clone()
            } else if target_url.contains("astralane.io") {
                ENV_ASTRALANE.get_or_init(|| std::env::var("WHAL_ASTRALANE_API_KEY").ok().filter(|s| !s.is_empty())).clone()
            } else if target_url.contains("nozomi.temporal.xyz") {
                ENV_NOZOMI.get_or_init(|| std::env::var("WHAL_NOZOMI_API_KEY").ok().filter(|s| !s.is_empty())).clone()
            } else if target_url.contains("landx.dev") {
                ENV_LANDX.get_or_init(|| std::env::var("WHAL_LANDX_API_KEY").ok().filter(|s| !s.is_empty())).clone()
            } else if is_blockrazor {
                ENV_BLOCKRAZOR.get_or_init(|| std::env::var("WHAL_BLOCKRAZOR_API_KEY").ok().filter(|s| !s.is_empty())).clone()
            } else {
                None
            }
        });
    if (target_url.contains("0slot.trade") || target_url.contains("helius-rpc.com")) && !target_url.contains("api-key=") {
        if let Some(ref tok) = effective_tok {
            let sep = if target_url.contains('?') { '&' } else { '?' };
            target_url = format!("{target_url}{sep}api-key={tok}");
        }
    } else if target_url.contains("nozomi.temporal.xyz") && !target_url.contains("c=") {
        if let Some(ref tok) = effective_tok {
            let sep = if target_url.contains('?') { '&' } else { '?' };
            target_url = format!("{target_url}{sep}c={tok}");
        }
    } else if target_url.contains("landx.dev") {
        if let Some(ref tok) = effective_tok {
            if !target_url.contains(tok.as_str()) {
                target_url = format!("{}/{}", target_url.trim_end_matches('/'), tok);
            }
        }
    }

    let mut req = client.post(&target_url).header("content-type", "application/json").body(payload_body);
    if let Some(tok) = &effective_tok {
        if is_blockrazor {
            req = req.header("apikey", tok.as_str());
        } else {
            req = req
                .header("Authorization", format!("Bearer {tok}"))
                .header("x-api-key", tok.as_str());
        }
    }

    let t0 = std::time::Instant::now();
    match req.send().await {
        Ok(resp) if resp.status().is_success() => {
            let rtt_ms = t0.elapsed().as_millis() as u64;
            let body = resp.json::<serde_json::Value>().await.ok();
            let rpc_err = body
                .as_ref()
                .and_then(|j| j.get("error"))
                .filter(|e| !e.is_null() && e.as_str() != Some(""))
                .map(|e| e.to_string());
            if let Some(err) = rpc_err {
                return VariantSubmitResult {
                    lander: v.lander,
                    variant_idx: v.variant_idx,
                    accepted: false,
                    signature: Some(computed_sig),
                    error: Some(err),
                    rtt_ms,
                };
            }
            let sig = body
                .as_ref()
                .and_then(|j| {
                    j.get("result")
                        .or_else(|| j.get("signature"))
                        .and_then(|r| r.as_str())
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                })
                .or(Some(computed_sig));
            VariantSubmitResult {
                lander: v.lander,
                variant_idx: v.variant_idx,
                accepted: true,
                signature: sig,
                error: None,
                rtt_ms,
            }
        }
        Ok(resp) => {
            let rtt_ms = t0.elapsed().as_millis() as u64;
            let status = resp.status();
            let txt = resp.text().await.unwrap_or_default();
            let snippet: String = txt.chars().take(120).collect();
            let err_msg = if snippet.is_empty() {
                format!("HTTP {status}")
            } else {
                format!("HTTP {status}: {snippet}")
            };
            VariantSubmitResult {
                lander: v.lander,
                variant_idx: v.variant_idx,
                accepted: false,
                signature: Some(computed_sig),
                error: Some(err_msg),
                rtt_ms,
            }
        }
        Err(e) => VariantSubmitResult {
            lander: v.lander,
            variant_idx: v.variant_idx,
            accepted: false,
            signature: Some(computed_sig),
            error: Some(e.without_url().to_string()),
            rtt_ms: t0.elapsed().as_millis() as u64,
        },
    }
}
