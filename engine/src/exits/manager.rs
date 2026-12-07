//! Position Manager & Automated Staged Exit Ladder Engine.

use std::sync::{Arc, RwLock};
use dashmap::DashMap;

use crate::ingest::{PubkeyBytes, Venue};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LadderTrigger {
    PnlMultiple(f64),
    TimeSecs(u64),
}

#[derive(Debug, Clone, Copy)]
pub struct LadderStep {
    pub sell_pct: u64,
    pub trigger: LadderTrigger,
}

#[derive(Debug, Clone)]
pub struct ExitPolicy {
    pub same_slot_take_profit_enabled: bool,
    pub same_slot_take_profit_pct: u64, // default 25%
    pub instant_tp_pct: u64,            // default 25% on +18% pop (1:1 with Paper Mode)
    pub stop_loss_pct: f64,             // default 30% hard SL
    pub trailing_stop_pct: f64,         // default 18% trailing drop from peak (arms at +30%)
    pub curve_floor_enabled: bool,
    pub min_liquidity_floor_lamports: u64,
    pub max_hold_secs: u64,             // default 1560s (26m moonbag hard cap)
    pub ladder: Vec<LadderStep>,
}

impl Default for ExitPolicy {
    fn default() -> Self {
        Self {
            same_slot_take_profit_enabled: true,
            same_slot_take_profit_pct: 25,
            instant_tp_pct: 25,
            stop_loss_pct: 16.0,
            trailing_stop_pct: 0.0,
            curve_floor_enabled: true,
            min_liquidity_floor_lamports: 3_000_000_000, // 3 SOL real reserves
            max_hold_secs: 1560,
            ladder: vec![
                LadderStep { sell_pct: 15, trigger: LadderTrigger::PnlMultiple(1.5) },
                LadderStep { sell_pct: 33, trigger: LadderTrigger::PnlMultiple(2.5) },
                LadderStep { sell_pct: 100, trigger: LadderTrigger::PnlMultiple(5.0) },
            ],
        }
    }
}

#[derive(Debug, Clone)]
pub struct ManagedPosition {
    pub mint: PubkeyBytes,
    pub pool_or_curve: PubkeyBytes,
    pub bot_token_account: PubkeyBytes,
    pub venue: Venue,
    pub is_token_2022: bool,
    pub opened_at_secs: u64,
    pub opened_slot: u64,
    pub entry_price_sol: f64,
    pub token_balance: u64,
    pub initial_tokens: f64,
    pub peak_price_sol: f64,
    pub last_price_sol: f64,
    pub breakeven_armed: bool,
    pub instant_tp_fired: bool,
    pub dex_accounts: Vec<PubkeyBytes>,
    pub same_slot_tp_fired: bool,
    pub fired_steps: Vec<bool>,
    pub creator: Option<PubkeyBytes>,
    pub kol_id: Option<String>,
    pub via_jupiter: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitOrder {
    pub mint: PubkeyBytes,
    pub sell_pct: u64,
    pub close_account: bool,
    pub reason: &'static str,
}

pub struct ExitEngine {
    positions: Arc<DashMap<PubkeyBytes, ManagedPosition>>,
    twap_state: Arc<DashMap<PubkeyBytes, (u64, u8)>>, // (last_drip_secs, drips_fired)
    uncounted_exposure: Arc<dashmap::DashSet<PubkeyBytes>>,
    kol_overrides: Arc<DashMap<String, (Option<f64>, Option<f64>)>>, // kol_id -> (stop_loss_pct, take_profit_pct)
    sell_claims: Arc<DashMap<PubkeyBytes, (u64, u64)>>, // mint -> (locked_until_ms, claimed_pct)
    last_exit_reasons: Arc<DashMap<PubkeyBytes, String>>, // mint -> most recent exit reason for Closed UI parity
    policy: RwLock<ExitPolicy>,
}

impl ExitEngine {
    pub fn new(policy: ExitPolicy) -> Self {
        Self {
            positions: Arc::new(DashMap::new()),
            twap_state: Arc::new(DashMap::new()),
            uncounted_exposure: Arc::new(dashmap::DashSet::new()),
            kol_overrides: Arc::new(DashMap::new()),
            sell_claims: Arc::new(DashMap::new()),
            last_exit_reasons: Arc::new(DashMap::new()),
            policy: RwLock::new(policy),
        }
    }

    pub fn set_last_exit_reason(&self, mint: &PubkeyBytes, reason: &str) {
        self.last_exit_reasons.insert(*mint, reason.to_string());
    }

    pub fn get_last_exit_reason(&self, mint: &PubkeyBytes) -> Option<String> {
        self.last_exit_reasons.get(mint).map(|r| r.value().clone())
    }

    /// Atomic cross-path sell claim guard so 0-block Dev-Dump, ExitEngine Monitor,
    /// Whale Buy-Wave, and Manual Force-Sell never fire duplicate sell bursts on separate nonces.
    /// An urgent 100% exit is allowed to preempt an earlier <100% partial TP claim.
    pub fn try_claim_sell(&self, mint: &PubkeyBytes, sell_pct: u64, now_ms: u64, cooldown_ms: u64) -> bool {
        use dashmap::mapref::entry::Entry;
        match self.sell_claims.entry(*mint) {
            Entry::Occupied(mut occ) => {
                let (locked_until, prev_pct) = *occ.get();
                if now_ms < locked_until && !(sell_pct >= 100 && prev_pct < 100) {
                    return false;
                }
                occ.insert((now_ms.saturating_add(cooldown_ms), sell_pct));
                true
            }
            Entry::Vacant(vac) => {
                vac.insert((now_ms.saturating_add(cooldown_ms), sell_pct));
                true
            }
        }
    }

    /// Unconditionally sets/extends the per-mint sell lock TTL (used by Manual Force-Sell retry loops).
    pub fn force_claim_sell(&self, mint: &PubkeyBytes, sell_pct: u64, now_ms: u64, cooldown_ms: u64) {
        self.sell_claims.insert(*mint, (now_ms.saturating_add(cooldown_ms), sell_pct));
    }

    /// Read-only peek: returns true if a `>= 100%` sell is already locked for `mint` (so automated
    /// exit evaluation won't mutate TP/TWAP/ladder flags while a 100% exit is already in flight).
    pub fn has_full_sell_claim(&self, mint: &PubkeyBytes, now_ms: u64) -> bool {
        self.sell_claims
            .get(mint)
            .map(|e| {
                let (locked_until, prev_pct) = *e.value();
                now_ms < locked_until && prev_pct >= 100
            })
            .unwrap_or(false)
    }

    pub fn mark_exposure_uncounted(&self, mint: &PubkeyBytes) {
        self.uncounted_exposure.insert(*mint);
    }

    /// Returns true if exposure was added to SafetyCircuitBreakers for this mint and clears the flag.
    pub fn take_exposure_counted(&self, mint: &PubkeyBytes) -> bool {
        self.uncounted_exposure.remove(mint).is_none()
    }

    /// Hot-reloads the live exit policy from Control Plane `config.apply` (1:1 parity with Paper Mode).
    /// Sets or clears optional per-KOL stop-loss / take-profit % overrides.
    /// When either value is `None`, positions for that KOL inherit the global Exit Ladder & Risk policy.
    pub fn set_kol_exit_override(&self, kol_id: &str, stop_loss_pct: Option<f64>, take_profit_pct: Option<f64>) {
        let sl = stop_loss_pct.filter(|&v| v > 0.0 && v <= 99.0);
        let tp = take_profit_pct.filter(|&v| v > 0.0 && v <= 10_000.0);
        if sl.is_none() && tp.is_none() {
            self.kol_overrides.remove(kol_id);
        } else {
            self.kol_overrides.insert(kol_id.to_string(), (sl, tp));
        }
    }

    pub fn remove_kol_exit_override(&self, kol_id: &str) {
        self.kol_overrides.remove(kol_id);
    }

    /// Zero-clone count of on-chain confirmed open positions (`token_balance > 0`).
    #[inline]
    pub fn confirmed_open_count(&self) -> usize {
        self.positions.iter().filter(|e| e.value().token_balance > 0).count()
    }

    /// Zero-clone check whether `mint` is already tracked.
    #[inline]
    pub fn has_position(&self, mint: &PubkeyBytes) -> bool {
        self.positions.contains_key(mint)
    }

    pub fn has_kol_tp_override(&self, kol_id: Option<&str>) -> bool {
        kol_id
            .and_then(|id| self.kol_overrides.get(id).map(|v| v.1.is_some()))
            .unwrap_or(false)
    }

    pub fn update_policy(&self, policy: ExitPolicy) {
        if let Ok(mut guard) = self.policy.write() {
            *guard = policy;
        }
    }

    /// Updates the live on-chain raw token balance so max-open caps, dev-dump watchers, and manual sells see real holdings.
    pub fn update_token_balance(&self, mint: &PubkeyBytes, raw_balance: u64) {
        if let Some(mut pos) = self.positions.get_mut(mint) {
            pos.token_balance = raw_balance;
        }
    }

    /// Marks an open position as Jupiter-routed (e.g. after a Raydium LaunchLab curve graduates)
    /// so Manual Force-Sell, 0-Block Mirror-Sell, and automated exits all route via Jupiter.
    /// Returns true only on a false -> true transition (prevents log spam).
    pub fn set_via_jupiter(&self, mint: &PubkeyBytes, via_jupiter: bool) -> bool {
        if let Some(mut pos) = self.positions.get_mut(mint) {
            if pos.via_jupiter != via_jupiter {
                pos.via_jupiter = via_jupiter;
                return true;
            }
        }
        false
    }

    /// Registers a newly opened position and optionally returns an immediate same-slot 25%
    /// take-profit `ExitOrder` for high-conviction entries.
    pub fn register_position(
        &self,
        mut pos: ManagedPosition,
        high_conviction: bool,
    ) -> Option<ExitOrder> {
        let policy = self.policy.read().map(|g| g.clone()).unwrap_or_default();
        pos.fired_steps = vec![false; policy.ladder.len()];
        let mint = pos.mint;
        let same_slot_order = if high_conviction && policy.same_slot_take_profit_enabled && !self.has_kol_tp_override(pos.kol_id.as_deref()) {
            pos.same_slot_tp_fired = true;
            Some(ExitOrder {
                mint,
                sell_pct: policy.same_slot_take_profit_pct,
                close_account: policy.same_slot_take_profit_pct >= 100,
                reason: "Same-slot take-profit",
            })
        } else {
            None
        };
        self.uncounted_exposure.remove(&mint);
        self.positions.insert(mint, pos);
        same_slot_order
    }

    /// Evaluates a live on-chain per-token price + remaining UI tokens + curve liquidity against
    /// the exact 1:1 Paper Mode exit rules (curve floor, 2-3s fail-fast SL, hard SL, breakeven shield,
    /// trailing stop, 45s dead-pos time-stop, 5m/26m caps, instant +18% TP, TWAP drip, exit ladder).
    pub fn on_price_update(
        &self,
        mint: &PubkeyBytes,
        current_unit_price_sol: f64,
        current_ui_tokens: f64,
        curve_reserve_lamports: u64,
        now_secs: u64,
    ) -> Option<ExitOrder> {
        let policy = self.policy.read().map(|g| g.clone()).unwrap_or_default();
        let mut entry = self.positions.get_mut(mint)?;
        let pos = entry.value_mut();

        // Capture initial confirmed on-chain token balance once so partial TP sells never distort `mult`.
        if pos.initial_tokens <= 0.0 && current_ui_tokens > 0.0 {
            pos.initial_tokens = current_ui_tokens;
        }
        let entry_unit_price = if pos.initial_tokens > 0.0 {
            pos.entry_price_sol / pos.initial_tokens
        } else {
            pos.entry_price_sol
        };
        if current_unit_price_sol > 0.0 {
            pos.last_price_sol = current_unit_price_sol;
        }
        if current_unit_price_sol > pos.peak_price_sol {
            pos.peak_price_sol = current_unit_price_sol;
        }

        // 1. Emergency liquidity floor protection -> 100% exit + rent reclaim
        if policy.curve_floor_enabled && curve_reserve_lamports < policy.min_liquidity_floor_lamports {
            return Some(ExitOrder {
                mint: *mint,
                sell_pct: 100,
                close_account: true,
                reason: "Liquidity floor",
            });
        }

        // 1a. Pre-graduation 100% take-profit (~94% Pump.fun curve = 108 vSOL) so winning runners
        // lock in full profit cleanly before migration locks the bonding curve (Custom: 6005).
        if pos.venue == Venue::PumpFun && curve_reserve_lamports >= 74_000_000_000 {
            return Some(ExitOrder {
                mint: *mint,
                sell_pct: 100,
                close_account: true,
                reason: "Pre-graduation TP (87% curve)",
            });
        }

        let held_secs = now_secs.saturating_sub(pos.opened_at_secs);
        let mult = if entry_unit_price > 0.0 {
            current_unit_price_sol / entry_unit_price
        } else {
            1.0
        };
        // Arm Breakeven shield at +25% (1:1 parity with Paper Mode) so pops lock in entry + fee buffer.
        if mult >= 1.25 {
            pos.breakeven_armed = true;
        }

        let (kol_sl, kol_tp) = pos
            .kol_id
            .as_deref()
            .and_then(|id| self.kol_overrides.get(id).map(|v| *v))
            .unwrap_or((None, None));
        let eff_sl_pct = kol_sl.unwrap_or(policy.stop_loss_pct);

        // 2. Hard Stop-Loss (per-wallet override if set, otherwise Exit Ladder & Risk)
        // Require a 3s hold grace window before normal SL arms so Pump.fun fee + own buy curve-impact
        // spread on the very next slot never wicks out winners in 200ms. Catastrophic rugs (<= -40%)
        // bypass the grace window immediately (and Liquidity Floor / KOL-sell mirror always fire at 0ms).
        let sl_grace_passed = held_secs >= 3 || mult <= 0.60;
        if eff_sl_pct > 0.0 && sl_grace_passed && mult > 0.0 && mult <= 1.0 - eff_sl_pct / 100.0 {
            return Some(ExitOrder {
                mint: *mint,
                sell_pct: 100,
                close_account: true,
                reason: if kol_sl.is_some() { "KOL stop-loss" } else { "Hard stop-loss" },
            });
        }

        // 2b. Breakeven Shield: only active when Trailing Stop is disabled (0%); when Trailing Stop > 0, let runners trail cleanly.
        if kol_tp.is_none() && policy.trailing_stop_pct <= 0.0 && pos.breakeven_armed && mult > 0.0 && mult <= 1.03 {
            return Some(ExitOrder {
                mint: *mint,
                sell_pct: 100,
                close_account: true,
                reason: "Breakeven shield",
            });
        }

        // 3. Trailing Stop-Loss (arms once peak >= +25%)
        if kol_tp.is_none() && policy.trailing_stop_pct > 0.0
            && pos.peak_price_sol >= entry_unit_price * 1.25
            && pos.peak_price_sol > 0.0
        {
            let drop_from_peak = (pos.peak_price_sol - current_unit_price_sol) / pos.peak_price_sol;
            if drop_from_peak >= policy.trailing_stop_pct / 100.0 {
                return Some(ExitOrder {
                    mint: *mint,
                    sell_pct: 100,
                    close_account: true,
                    reason: "Trailing stop",
                });
            }
        }

        // Hardcoded 45s/5m time-stops removed so user Hard Stop-Loss, TP ladder, and 0-block KOL sell mirror control exits.
        if policy.max_hold_secs > 0 && held_secs >= policy.max_hold_secs {
            return Some(ExitOrder {
                mint: *mint,
                sell_pct: 100,
                close_account: true,
                reason: "Moonbag max hold",
            });
        }

        // 3b. Per-wallet custom 100% Take-Profit override (when set on KOL; blank = fallback to Exit Ladder & Risk)
        if let Some(tp_pct) = kol_tp {
            if mult >= 1.0 + tp_pct / 100.0 {
                return Some(ExitOrder {
                    mint: *mint,
                    sell_pct: 100,
                    close_account: true,
                    reason: "KOL take-profit",
                });
            }
            return None;
        }

        // 4. Instant Opening Take-Profit (+18% pop -> sell instant_tp_pct, e.g. 25%)
        if !pos.instant_tp_fired && policy.instant_tp_pct > 0 && mult >= 1.18 {
            pos.instant_tp_fired = true;
            self.twap_state.insert(*mint, (now_secs, 0));
            return Some(ExitOrder {
                mint: *mint,
                sell_pct: policy.instant_tp_pct,
                close_account: policy.instant_tp_pct >= 100,
                reason: "Instant TP1",
            });
        }

        // 4b. Fhbh1D 15%-every-2s Exponential TWAP Drip while >= +18%, leaving a ~30% moonbag to trail
        let rem_ratio = if pos.initial_tokens > 0.0 {
            current_ui_tokens / pos.initial_tokens
        } else {
            1.0
        };
        if pos.entry_price_sol >= 0.50 && pos.instant_tp_fired && mult >= 1.18 && rem_ratio > 0.32 {
            let mut twap = self.twap_state.entry(*mint).or_insert((pos.opened_at_secs, 0));
            let (last_drip, drips) = *twap;
            if drips < 6 && now_secs.saturating_sub(last_drip) >= 2 {
                *twap = (now_secs, drips + 1);
                return Some(ExitOrder {
                    mint: *mint,
                    sell_pct: 15,
                    close_account: false,
                    reason: "TWAP drip (15%/2s)",
                });
            }
        }

        // 5. Staged exit ladder steps (synced from Settings UI)
        if pos.fired_steps.len() < policy.ladder.len() {
            pos.fired_steps.resize(policy.ladder.len(), false);
        }
        for (idx, step) in policy.ladder.iter().enumerate() {
            if pos.fired_steps.get(idx).copied().unwrap_or(true) {
                continue;
            }
            let hit = match step.trigger {
                LadderTrigger::PnlMultiple(target) => mult >= target,
                LadderTrigger::TimeSecs(secs) => held_secs >= secs,
            };
            if hit {
                pos.fired_steps[idx] = true;
                return Some(ExitOrder {
                    mint: *mint,
                    sell_pct: step.sell_pct,
                    close_account: step.sell_pct >= 100,
                    reason: "Auto exit ladder",
                });
            }
        }

        None
    }

    pub fn get_position(&self, mint: &PubkeyBytes) -> Option<ManagedPosition> {
        self.positions.get(mint).map(|p| p.clone())
    }

    /// Refreshes a Pump.fun position's `creator_vault` (`dex_accounts[9]`) from the live on-chain
    /// bonding curve (`buf[49..81]`) so mid-trade Fee-Sharing / CTO creator changes never cause Custom(2006) on sells.
    pub fn sync_creator_vault(&self, mint: &PubkeyBytes, live_vault: PubkeyBytes) {
        if live_vault == [0u8; 32] {
            return;
        }
        if let Some(mut entry) = self.positions.get_mut(mint) {
            if entry.dex_accounts.len() > 9 && entry.dex_accounts[9] != live_vault {
                entry.dex_accounts[9] = live_vault;
            }
        }
    }

    /// Fast snapshot of active pool/curve pubkeys for 0-block LocalShred exit wakeups.
    pub fn active_pools(&self) -> Vec<PubkeyBytes> {
        self.positions.iter().map(|e| e.value().pool_or_curve).collect()
    }

    /// Finds an open position by its pool/curve PDA (used by 0-block Whale Buy-Wave exit).
    pub fn find_by_pool(&self, pool: &PubkeyBytes) -> Option<ManagedPosition> {
        self.positions
            .iter()
            .find(|e| e.value().pool_or_curve == *pool)
            .map(|e| e.value().clone())
    }

    pub fn list_positions(&self) -> Vec<ManagedPosition> {
        self.positions.iter().map(|e| e.value().clone()).collect()
    }

    #[inline]
    pub fn has_open_positions(&self) -> bool {
        !self.positions.is_empty()
    }

    /// O(N<=5) lookup of an open confirmed position whose token creator matches `signer` (0-block Dev-Dump Exit).
    #[inline]
    pub fn find_by_creator(&self, signer: &PubkeyBytes) -> Option<ManagedPosition> {
        if self.positions.is_empty() {
            return None;
        }
        for entry in self.positions.iter() {
            let p = entry.value();
            if p.token_balance > 0 && p.creator.as_ref() == Some(signer) {
                return Some(p.clone());
            }
        }
        None
    }

    /// Zero-allocation check used on the ShredStream hot-path pre-filter.
    #[inline]
    pub fn has_creator(&self, signer: &PubkeyBytes) -> bool {
        if self.positions.is_empty() {
            return false;
        }
        self.positions.iter().any(|e| e.value().creator.as_ref() == Some(signer))
    }

    /// Returns ALL open positions whose watched creator/KOL matches `signer` (fixes multi-position KOL blindspot).
    #[inline]
    pub fn find_all_by_creator(&self, signer: &PubkeyBytes) -> Vec<ManagedPosition> {
        if self.positions.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for entry in self.positions.iter() {
            let p = entry.value();
            if p.creator.as_ref() == Some(signer) {
                out.push(p.clone());
            }
        }
        out
    }

    pub fn remove_position(&self, mint: &PubkeyBytes) -> bool {
        let removed = self.positions.remove(mint).is_some();
        self.twap_state.remove(mint);
        self.sell_claims.remove(mint);
        self.last_exit_reasons.remove(mint);
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exits::builder::{build_protected_sell_instructions, SellTxParams};
    use crate::exits::lighthouse::sell_dedupe_min_balance;

    #[test]
    fn lighthouse_sell_dedupe_and_close_account_on_100_pct() {
        // 1,000,000 tokens, 25% sell -> post-sell balance = 750,000 -> min_balance = 750,001
        assert_eq!(sell_dedupe_min_balance(1_000_000, 25), 750_001);
        assert_eq!(sell_dedupe_min_balance(1_000_000, 100), 1);

        let ixs = build_protected_sell_instructions(&SellTxParams {
            sell_router_program: [0xCC; 32],
            target_dex_program: [0x40; 32],
            venue: Venue::PumpFun,
            hot_wallet: [0x01; 32],
            bot_token_account: [0x02; 32],
            pool_or_curve: [0x03; 32],
            is_token_2022: false,
            pre_balance: 1_000_000,
            sell_pct: 100,
            min_quote_out: 100,
            min_liquidity_floor_lamports: 10_000_000_000,
            current_slot: 500_000,
            close_on_full_exit: true,
            cpi_accounts: vec![],
        });
        let labels: Vec<&str> = ixs.iter().map(|i| i.label).collect();
        assert_eq!(
            labels,
            vec![
                "lighthouse_assert_token_balance",
                "lighthouse_assert_pumpfun_liquidity",
                "program4_percentage_sell",
                "token_close_account_rent_reclaim",
                "lighthouse_assert_clock_slot",
            ]
        );
    }

    #[test]
    fn staged_exit_ladder_and_same_slot_tp() {
        let engine = ExitEngine::new(ExitPolicy::default());
        let mint = [0xAA; 32];
        let tp = engine.register_position(
            ManagedPosition {
                mint,
                pool_or_curve: [0xBB; 32],
                bot_token_account: [0xCC; 32],
                venue: Venue::PumpFun,
                is_token_2022: false,
                opened_at_secs: 1_000,
                opened_slot: 500,
                entry_price_sol: 1.0,
                token_balance: 1_000_000,
                initial_tokens: 1_000_000.0,
                peak_price_sol: 1e-6,
                last_price_sol: 1e-6,
                breakeven_armed: false,
                instant_tp_fired: true,
                dex_accounts: vec![],
                same_slot_tp_fired: false,
                fired_steps: vec![],
                creator: None,
                kol_id: None,
                via_jupiter: false,
            },
            true,
        );
        assert_eq!(tp.unwrap().sell_pct, 25);

        // 1.6x hits rung 0 (15%)
        let r0 = engine.on_price_update(&mint, 1.6e-6, 1_000_000.0, 30_000_000_000, 1_010).unwrap();
        assert_eq!(r0.sell_pct, 15);

        // 2.6x hits rung 1 (33%)
        let r1 = engine.on_price_update(&mint, 2.6e-6, 850_000.0, 30_000_000_000, 1_020).unwrap();
        assert_eq!(r1.sell_pct, 33);

        // Curve liquidity drop below 10 SOL triggers immediate 100% exit + close
        let floor = engine.on_price_update(&mint, 2.0e-6, 569_500.0, 2_000_000_000, 1_025).unwrap();
        assert_eq!(floor.sell_pct, 100);
        assert!(floor.close_account);
    }

    #[test]
    fn stop_loss_grace_window_and_catastrophic_bypass() {
        let engine = ExitEngine::new(ExitPolicy::default());
        engine.set_kol_exit_override("GR", Some(8.0), None);
        let mint = [0xDD; 32];
        engine.register_position(
            ManagedPosition {
                mint,
                pool_or_curve: [0xBB; 32],
                bot_token_account: [0xCC; 32],
                venue: Venue::PumpFun,
                is_token_2022: false,
                opened_at_secs: 1_000,
                opened_slot: 500,
                entry_price_sol: 1.0,
                token_balance: 1_000_000,
                initial_tokens: 1_000_000.0,
                peak_price_sol: 1e-6,
                last_price_sol: 1e-6,
                breakeven_armed: false,
                instant_tp_fired: true,
                dex_accounts: vec![],
                same_slot_tp_fired: false,
                fired_steps: vec![],
                creator: None,
                kol_id: Some("GR".to_string()),
                via_jupiter: false,
            },
            false,
        );

        // Within first 2s, a -10% spread wick must NOT trigger the 8% KOL stop-loss.
        assert!(engine.on_price_update(&mint, 0.90e-6, 1_000_000.0, 30_000_000_000, 1_000).is_none());
        assert!(engine.on_price_update(&mint, 0.90e-6, 1_000_000.0, 30_000_000_000, 1_002).is_none());

        // At held_secs == 3, the 8% KOL stop-loss arms and fires cleanly.
        let sl = engine.on_price_update(&mint, 0.90e-6, 1_000_000.0, 30_000_000_000, 1_003).unwrap();
        assert_eq!(sl.reason, "KOL stop-loss");
        assert_eq!(sl.sell_pct, 100);

        // Catastrophic rug (-45%, mult 0.55 <= 0.60) MUST bypass the 3s grace window immediately at held_secs == 0.
        let mint2 = [0xEE; 32];
        engine.register_position(
            ManagedPosition {
                mint: mint2,
                pool_or_curve: [0xBB; 32],
                bot_token_account: [0xCC; 32],
                venue: Venue::PumpFun,
                is_token_2022: false,
                opened_at_secs: 2_000,
                opened_slot: 600,
                entry_price_sol: 1.0,
                token_balance: 1_000_000,
                initial_tokens: 1_000_000.0,
                peak_price_sol: 1e-6,
                last_price_sol: 1e-6,
                breakeven_armed: false,
                instant_tp_fired: true,
                dex_accounts: vec![],
                same_slot_tp_fired: false,
                fired_steps: vec![],
                creator: None,
                kol_id: Some("GR".to_string()),
                via_jupiter: false,
            },
            false,
        );
        let rug = engine.on_price_update(&mint2, 0.55e-6, 1_000_000.0, 30_000_000_000, 2_000).unwrap();
        assert_eq!(rug.reason, "KOL stop-loss");
        assert_eq!(rug.sell_pct, 100);
    }
}
