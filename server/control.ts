// Control-plane domain logic: owns config versions, KOL rules, history and audit; relays to the engine.
import { EventEmitter } from 'node:events';
import { z } from 'zod';
import { DEFAULT_CONFIG, LANDER_LABEL, diffConfig, validateConfig, type BotConfig, type FieldErrors } from '../lib/config/schema';
import { DEFAULT_KOLS } from '../lib/config/seed-kols';
import { isPubkey } from '../lib/pubkey';
import { SELL_PCTS, type EngineSource, type SellPct, type StateSnapshot, type TelemetryEvent } from '../lib/telemetry';
import type { ClosedPosition, ConfigState, Kol, LanderId, LanderStat, NonceHealth, Position } from '../lib/types';
import type { CloudSync } from './cloud-sync';
import type { Db } from './db';
import { HttpError } from './http';
import type { SecretStore } from './secrets';
import { EngineError, type AdapterEvent, type BridgeTriggerPayload, type EngineAdapter, type EngineRuntime } from './engine/types';

export interface Actor { actor: string; ip: string | null }

export const KolInput = z.object({
  label: z.string().trim().min(1, 'Give this wallet a label').max(32, '32 characters max'),
  pubkey: z.string().trim().refine(isPubkey, 'Not a valid Solana public key'),
  quote: z.enum(['SOL', 'WSOL', 'USDC', 'BONK']),
  triggerMargin: z.number().gt(0, 'Must be greater than 0'),
  buySizeSol: z.number().min(0.01).max(100),
  maxCurveReserveSol: z.number().gt(0),
  minKolBuySol: z.number().min(0).max(10_000).optional(),
  maxKolBuySol: z.number().gt(0).max(10_000).nullable().optional(),
  copyMode: z.enum(['fixed', 'proportional']).optional(),
  copyPct: z.number().min(1).max(500).optional(),
  stopLossPct: z.number().min(0.5).max(99).nullable().optional(),
  takeProfitPct: z.number().min(1).max(10_000).nullable().optional(),
  enabled: z.boolean(),
}).strict();
export const KolPatch = KolInput.partial().strict();
export const ControlInput = z.object({
  action: z.enum(['start', 'pause', 'shadow_mode', 'emergency_kill_switch']),
  reason: z.string().trim().max(200).optional(),
}).strict();
export const SellInput = z.object({ pct: z.number().refine((v): v is SellPct => (SELL_PCTS as readonly number[]).includes(v), 'pct must be one of 15, 25, 33, 50, 100') }).strict();
export const PaperBalanceInput = z.object({
  balanceSol: z.number().min(0).max(1_000_000),
  resetAt: z.number().int().min(0).optional(),
}).strict();
export const NonceInput = z.object({
  action: z.enum(['create', 'topup', 'advance', 'check']),
  count: z.number().int().min(1).max(32).optional(),
  pubkey: z.string().refine(isPubkey, 'Not a valid public key').optional(),
}).strict().refine((n) => n.action !== 'advance' || !!n.pubkey, { message: 'pubkey is required to advance a nonce', path: ['pubkey'] });
export const ConfigPut = z.object({ baseVersion: z.number().int().min(1), config: z.unknown() }).strict();

export function zodFields(e: z.ZodError): FieldErrors {
  const out: FieldErrors = {};
  for (const i of e.issues) out[i.path.join('.') || '_'] ??= i.message;
  return out;
}
export function parse<T>(schema: z.ZodType<T>, body: unknown): T {
  const r = schema.safeParse(body ?? {});
  if (!r.success) throw new HttpError(400, 'Validation failed', { fields: zodFields(r.error) });
  return r.data;
}

type Breaker = 'hourly_burn' | 'hot_wallet_ceiling' | 'engine_disconnected';

const NON_MEMECOIN_MINTS = new Set([
  'EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v', // USDC
  'Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB', // USDT
  'So11111111111111111111111111111111111111112',  // WSOL
]);

export class ControlPlane extends EventEmitter {
  private rt: EngineRuntime | null = null;
  private liveChain = { slot: 0, shredLatencyMs: 0, nonces: { ready: 0, total: 0 }, ring: { used: 0, size: 64 } };
  private liveBalances: { sol: number; wsol: number; usdc: number; solUsd: number; dayStartSol?: number; paperSol?: number; paperResetAt?: number } = { sol: 0, wsol: 0, usdc: 0, solUsd: 0 };
  private cfg: { version: number; config: BotConfig; updatedAt: number };
  private burnSamples: [number, number][] = [];
  private tripped = new Set<Breaker>();
  private lastEngineSlotAt = 0;
  private lastLiveSolSeen = 0;
  private lastLivePosChangeAt = 0;
  private recentEngineBursts = new Map<string, number>();
  private launchSigs = new Map<string, string>();
  readonly startedAt = Date.now();

  constructor(private db: Db, private secrets: SecretStore, private engine: EngineAdapter, seed?: { config: BotConfig; kols: Kol[] }, private cloud?: CloudSync) {
    super();
    this.setMaxListeners(0);
    let latest = db.latestConfig();
    if (!latest) {
      db.insertConfig(1, seed?.config ?? structuredClone(DEFAULT_CONFIG), 'bootstrap', []);
      latest = db.latestConfig()!;
    }
    const normalizedConfig: BotConfig = {
      ...latest.config,
      strategy: {
        ...latest.config.strategy,
        modes: {
          ...latest.config.strategy.modes,
          pumpfun_create_snipe: false,
          generic_quote_snipe: false,
        },
      },
    };
    this.cfg = { version: latest.version, config: normalizedConfig, updatedAt: latest.createdAt };
    db.clearPendingRestart();
    if (db.listKols().length === 0) {
      const initialKols = seed?.kols.length ? seed.kols : DEFAULT_KOLS;
      for (const k of initialKols) db.upsertKol(k);
    }
    engine.onEvent((e) => this.onEngine(e));
  }

  get engineSource(): EngineSource { return this.rt ? this.engine.source : 'disconnected'; }
  get engineStatus(): EngineRuntime['engine']['status'] { return this.rt?.engine.status ?? 'PAUSED'; }
  currentBalances() { return this.rt?.balances ?? this.liveBalances; }
  currentSlot(): number { return Math.max(this.rt?.chain.slot ?? 0, this.liveChain.slot ?? 0); }

  /** Tracks today's UTC starting hot-wallet SOL equity (auto-adjusting for external deposits/withdrawals). */
  private trackDailyStartSol(bal: { sol: number; wsol: number }): number | undefined {
    const dayKey = new Date().toISOString().slice(0, 10);
    const metaKey = `day_start_sol_${dayKey}`;
    const rawSaved = this.db.getMeta(metaKey);
    const saved = rawSaved != null ? Number(rawSaved) : NaN;
    const liquidSol = (bal.sol || 0) + (bal.wsol || 0);
    if (liquidSol <= 0) return Number.isFinite(saved) && saved > 0 ? saved : undefined;

    const liveOpen = (this.rt?.positions ?? []).filter((p) => !p.id.startsWith('paper_'));
    const openSol = liveOpen.reduce((a, p) => a + p.tokens * p.price, 0);
    const equitySol = +(liquidSol + openSol).toFixed(6);

    if (!Number.isFinite(saved) || saved <= 0) {
      this.db.setMeta(metaKey, String(equitySol));
      this.lastLiveSolSeen = liquidSol;
      return equitySol;
    }

    // If an external SOL deposit (>0.05 SOL) or withdrawal (>0.15 SOL) happens while flat and idle (>15s),
    // shift the day's starting baseline so deposits/withdrawals never distort Today's PnL.
    let baseline = saved;
    if (this.lastLiveSolSeen > 0 && liveOpen.length === 0 && Date.now() - this.lastLivePosChangeAt > 15_000) {
      const delta = liquidSol - this.lastLiveSolSeen;
      if (delta > 0.05 || delta < -0.15) {
        baseline = Math.max(0.0001, +(saved + delta).toFixed(6));
        this.db.setMeta(metaKey, String(baseline));
      }
    }
    this.lastLiveSolSeen = liquidSol;
    return baseline;
  }
  recordLaunchSig(mint: string, sig?: string) {
    if (!mint || !sig) return;
    this.launchSigs.set(mint, sig);
    if (this.launchSigs.size > 1000) {
      const first = this.launchSigs.keys().next().value;
      if (first) this.launchSigs.delete(first);
    }
  }

  /** Estimates real Solana tx + priority + SWQoS lander tip + duplicate-revert fee in SOL from current Settings. */
  estimateExecutionFeeSol(): number {
    const l = this.cfg.config.landers;
    const enabled = Object.entries(l.providers).filter(([, p]) => p.enabled && p.fanout > 0);
    const totalFanout = enabled.reduce((a, [, p]) => a + p.fanout, 0);
    const tipped = enabled.filter(([id]) => id !== 'tpu').map(([, p]) => (p.min_tip_sol + p.max_tip_sol) / 2);
    // Use average configured SWQoS tip across enabled landers (matches real multi-lander racing), or 0.002 SOL baseline.
    const landerTip = tipped.length ? tipped.reduce((a, b) => a + b, 0) / tipped.length : 0.002;
    const prioritySol = (l.tx.priority_fee_lamports || 0) / 1e9;
    const baseFeeSol = 0.000_005;
    const dupRevertsSol = Math.max(0, totalFanout - 1) * 0.000_006;
    return +(baseFeeSol + prioritySol + landerTip + dupRevertsSol).toFixed(6);
  }

  /** Auto-pauses a KOL wallet if it hits 5 consecutive live losses totaling >= 0.10 SOL (copy-trap / bait guard). */
  private checkKolBaitGuard(closed: ClosedPosition) {
    if (!closed.kolId || closed.id.startsWith('cl_paper_')) return;
    if (closed.proceedsSol - closed.entrySol >= 0) return;
    const kol = this.db.getKol(closed.kolId);
    if (!kol || !kol.enabled) return;
    const recentLive = this.db.listClosed(200).filter((c) => !c.id.startsWith('cl_paper_') && c.kolId === kol.id).slice(0, 5);
    if (recentLive.length < 5) return;
    const allLosses = recentLive.every((c) => c.proceedsSol - c.entrySol < 0);
    const totalNet = recentLive.reduce((acc, c) => acc + (c.proceedsSol - c.entrySol), 0);
    if (!allLosses || totalNet > -0.10) return;
    const paused: Kol = { ...kol, enabled: false };
    this.db.upsertKol(paused);
    this.cloud?.syncKol(paused);
    this.db.audit({
      actor: 'bait-guard',
      ip: '127.0.0.1',
      action: 'kol.auto_pause',
      target: kol.id,
      detail: { label: kol.label, consecutiveLosses: 5, netSol: +totalNet.toFixed(4) },
    });
    console.warn(`[control] Auto-paused KOL ${kol.label} after 5 consecutive live losses (${totalNet.toFixed(4)} SOL)`);
    void this.engine.command({ type: 'kol.upsert', kol: paused }).catch(() => {});
    this.publish({ type: 'kols_updated', ts: Date.now(), kols: this.db.listKols() });
  }

  /** Updates persisted KOL win/loss/PnL stats when a Paper Mode KOL position closes. */
  private recordPaperKolOutcome(closed: ClosedPosition) {
    if (!closed.kolId) return;
    const kol = this.db.getKol(closed.kolId);
    if (!kol) return;
    const net = closed.proceedsSol - closed.entrySol;
    const updated: Kol = {
      ...kol,
      stats: {
        wins: kol.stats.wins + (net > 0 ? 1 : 0),
        losses: kol.stats.losses + (net <= 0 ? 1 : 0),
        realizedSol: +(kol.stats.realizedSol + net).toFixed(6),
        lastSeenSlot: this.rt?.chain.slot || this.liveChain.slot || kol.stats.lastSeenSlot,
      },
    };
    this.db.updateKolStats(updated);
    this.cloud?.syncKol(updated);
    this.publish({ type: 'kols_updated', ts: Date.now(), kols: this.db.listKols() });
  }

  /** Forwards a live mainnet KOL or launch trigger over the bridge to the Rust engine when RUNNING. */
  dispatchLiveTrigger(trigger: BridgeTriggerPayload) {
    if (this.engineStatus !== 'RUNNING' || this.engineSource !== 'bridge') return;
    void this.engine.command({ type: 'trigger.dispatch', trigger }).catch((e) => {
      console.warn(`[control] trigger.dispatch rejected for $${trigger.symbol ?? trigger.mint.slice(0, 6)}: ${(e as Error).message}`);
    });
  }

  /** Forwards a live 100% forced mirror-exit sell over the bridge when a watched KOL dumps a held token. */
  dispatchLiveMirrorSell(mint: string, kolLabel: string) {
    if (this.engineStatus !== 'RUNNING' || this.engineSource !== 'bridge') return;
    console.log(`[control] Mirroring KOL sell (${kolLabel}) -> forcing 100% live exit for ${mint.slice(0, 8)}...`);
    void this.engine.command({ type: 'sell', mint, pct: 100 }).catch((e) => {
      console.warn(`[control] mirror sell failed for ${mint.slice(0, 8)}: ${(e as Error).message}`);
    });
  }

  /** Reads persisted Paper Wallet starting balance + reset timestamp from SQLite meta. */
  private paperBalanceMeta(): { paperSol?: number; paperResetAt?: number } {
    const rawSol = this.db.getMeta('paper_balance_sol');
    const rawReset = this.db.getMeta('paper_balance_reset_at');
    const paperSol = rawSol != null ? Number(rawSol) : NaN;
    const paperResetAt = rawReset != null ? Number(rawReset) : NaN;
    return {
      ...(Number.isFinite(paperSol) && paperSol >= 0 ? { paperSol } : {}),
      ...(Number.isFinite(paperResetAt) && paperResetAt >= 0 ? { paperResetAt } : {}),
    };
  }

  /** Persists Paper Wallet balance + reset timestamp (server clock) to SQLite + Supabase and broadcasts to all clients. */
  setPaperBalance(balanceSol: number, _resetAt: number | undefined, a: Actor) {
    const ts = Date.now();
    const cleanSol = +balanceSol.toFixed(6);
    this.db.setMeta('paper_balance_sol', String(cleanSol));
    this.db.setMeta('paper_balance_reset_at', String(ts));
    this.cloud?.syncMeta('paper_balance_sol', String(cleanSol));
    this.cloud?.syncMeta('paper_balance_reset_at', String(ts));
    this.db.audit({ ...a, action: 'paper.balance', target: null, detail: { balanceSol: cleanSol, resetAt: ts } });
    const r = this.rt ?? this.emptyRuntime();
    r.balances = { ...r.balances, paperSol: cleanSol, paperResetAt: ts };
    this.liveBalances = { ...this.liveBalances, paperSol: cleanSol, paperResetAt: ts };
    this.publish({ type: 'slot_tick', ts: Date.now(), chain: r.chain, balances: r.balances });
    return { paperSol: cleanSol, paperResetAt: ts };
  }

  /** Updates Paper-mode positions & optional closed trade using real mainnet prices. */
  updatePaperState(positions: Position[], closed?: ClosedPosition, openedNew = false) {
    if (!this.rt || this.rt.engine.status !== 'SHADOW') return;
    const realPositions = this.rt.positions.filter((p) => !p.id.startsWith('paper_'));
    this.rt.positions = [...positions, ...realPositions];
    if (openedNew) {
      this.rt.session = { ...this.rt.session, fills: this.rt.session.fills + 1, bursts: this.rt.session.bursts + 1 };
    }
    if (closed) {
      this.rt.closed = [closed, ...this.rt.closed.filter((c) => c.id !== closed.id)].slice(0, 5000);
      this.db.insertClosed(closed);
      if (closed.slotDelta == null) {
        void this.resolveClosedLandingSlot(closed.id, closed.mint, closed.buySlot ?? null);
      }
      this.cloud?.syncClosed(closed);
      const net = closed.proceedsSol - closed.entrySol;
      this.rt.session = { ...this.rt.session, realizedSol: +(this.rt.session.realizedSol + net).toFixed(6) };
      this.recordPaperKolOutcome(closed);
    }
    this.publish({ type: 'position_updated', ts: Date.now(), positions: this.rt.positions, closed });
    if (openedNew || closed) this.publish({ type: 'session_updated', ts: Date.now(), session: this.rt.session });
  }

  /** Injects write-only lander auth_token secrets into an ephemeral config clone for the local engine bridge only (never persisted or sent to UI). */
  private configWithLanderSecrets(cfg: BotConfig): BotConfig {
    const out = structuredClone(cfg);
    for (const [id, p] of Object.entries(out.landers.providers) as [LanderId, BotConfig['landers']['providers'][LanderId] & { auth_token?: string }][]) {
      try {
        const tok = this.secrets.reveal(`landers.${id}.auth_token`).toString('utf8').trim();
        if (tok) p.auth_token = tok;
      } catch { /* secret unset */ }
    }
    return out;
  }

  /** Push persisted config and KOL rules to a (re)connected engine. */
  async syncEngine() {
    await this.engine.command({ type: 'config.apply', version: this.cfg.version, config: this.configWithLanderSecrets(this.cfg.config) }).catch((e) => console.warn('[control] config sync failed:', e.message));
    this.db.clearPendingRestart();
    this.publish({ type: 'config_updated', ts: Date.now(), config: this.configState() });
    const rt = this.engine.runtime();
    const want = this.db.listKols();
    for (const k of rt?.kols ?? []) if (!want.some((w) => w.id === k.id)) await this.engine.command({ type: 'kol.remove', id: k.id }).catch(() => {});
    for (const k of want) await this.engine.command({ type: 'kol.upsert', kol: k }).catch(() => {});
    // Auto-restore persisted engine mode (SHADOW or RUNNING) across restarts/redeploys so deploys never leave the bot stuck PAUSED.
    const savedMode = this.db.getMeta('engine_mode');
    if (!this.rt) this.rt = rt;
    if ((savedMode === 'SHADOW' || savedMode === 'RUNNING') && rt?.engine.status === 'PAUSED') {
      await this.engine.command({ type: 'control', status: savedMode }).catch(() => {});
    }
    // Persist the engine's recent history (first run: simulator backfill).
    if (this.rt) {
      this.db.tx(() => {
        for (const e of this.rt!.feed) this.db.insertBurst(e, null);
        for (const c of this.rt!.closed) this.db.insertClosed(c);
        for (const s of this.rt!.sweeps) this.db.upsertSweep(s);
      });
    }
  }

  // ---------- engine events ----------
  private onEngine(e: AdapterEvent) {
    const rt = this.rt;
    if (e.type === 'connected') {
      const rtNext = this.engine.runtime();
      if (rtNext) rtNext.balances = { ...rtNext.balances, ...this.paperBalanceMeta() };
      this.rt = rtNext;
      this.tripped.delete('engine_disconnected');
      return;
    }
    if (e.type === 'disconnected') {
      this.rt = null;
      this.trip('engine_disconnected', `Engine connection lost: ${e.reason}`);
      this.publish({ type: 'engine_status', ts: Date.now(), status: 'PAUSED', reason: 'Engine disconnected', source: 'disconnected' });
      return;
    }
    if (!rt) { if (e.type !== 'nonces') this.rt = this.engine.runtime(); if (!this.rt) return; }
    const r = this.rt!;
    switch (e.type) {
      case 'nonces': r.nonces = e.nonces; this.publishConfig(); return;
      case 'slot_tick': {
        const raw = e as unknown as { chain?: EngineRuntime['chain']; balances?: EngineRuntime['balances']; slot?: number; shredLatencyMs?: number };
        const nextSlot = raw.chain?.slot ?? (typeof raw.slot === 'number' ? raw.slot : 0);
        if (nextSlot > 0) this.lastEngineSlotAt = Date.now();
        if (raw.chain) {
          r.chain = { ...r.chain, ...raw.chain };
        } else if (nextSlot > 0) {
          r.chain = { ...r.chain, slot: nextSlot, shredLatencyMs: raw.shredLatencyMs ?? r.chain.shredLatencyMs };
        }
        if (raw.balances && (raw.balances.sol > 0 || raw.balances.solUsd > 0)) {
          const dayStartSol = this.trackDailyStartSol(raw.balances);
          r.balances = { ...raw.balances, ...this.paperBalanceMeta(), ...(dayStartSol !== undefined ? { dayStartSol } : {}) };
          if (raw.balances.sol > this.cfg.config.wallets.max_hot_wallet_sol) {
            this.trip('hot_wallet_ceiling', `Hot wallet holds ${raw.balances.sol.toFixed(3)} SOL, above the ${this.cfg.config.wallets.max_hot_wallet_sol} SOL ceiling`);
          }
        }
        // Normalize outgoing UI telemetry so consumers always see valid chain + balances (including paper balance meta)
        r.balances = { ...r.balances, ...this.paperBalanceMeta() };
        this.publish({ type: 'slot_tick', ts: e.ts, chain: r.chain, balances: r.balances });
        return;
      }
      case 'burst_dispatched':
        if (NON_MEMECOIN_MINTS.has(e.burst.mint)) return;
        // Dedupe multi-variant / same-slot 0-block KOL sell notifications (prevents duplicate 0.0000 SOL sell rows).
        if (
          e.burst.id.startsWith('sig_') &&
          r.feed.some(
            (x) =>
              x.id.startsWith('sig_') &&
              x.kind === e.burst.kind &&
              x.mint === e.burst.mint &&
              x.kolId === e.burst.kolId &&
              (x.slot === e.burst.slot || Math.abs(x.ts - e.burst.ts) < 3_000),
          )
        ) {
          return;
        }
        this.recentEngineBursts.set(`${e.burst.mint}:${e.burst.kind}`, Date.now());
        if (this.recentEngineBursts.size > 200) {
          const cutoff = Date.now() - 30_000;
          for (const [k, ts] of this.recentEngineBursts) if (ts < cutoff) this.recentEngineBursts.delete(k);
        }
        r.feed = [e.burst, ...r.feed.filter((x) => x.id !== e.burst.id)].slice(0, 200);
        this.db.insertBurst(e.burst, null);
        if (e.burst.fanout > 0) {
          this.publish({ type: 'landers_updated', ts: e.ts, landers: this.landersSnapshot(r) });
        }
        break;
      case 'tx_landed':
        if (e.signature) this.db.raw.prepare('UPDATE bursts SET winning_sig = ? WHERE id = ?').run(e.signature, e.burstId);
        break;
      case 'position_updated': {
        this.lastLivePosChangeAt = Date.now();
        const prevLive = r.positions.filter((p) => !p.id.startsWith('paper_'));
        const paperPositions = r.positions.filter((p) => p.id.startsWith('paper_'));
        const enriched = e.positions.map((p) => {
          const match = r.feed.find((f) => f.mint === p.mint && f.symbol && f.symbol !== 'TOKEN' && !p.mint.startsWith(f.symbol));
          const prev = prevLive.find((x) => x.mint === p.mint);
          // Accumulate realized SOL from on-chain partial sells (Instant TP1 + TWAP drips) so final closed PnL includes ALL sells!
          let proceedsSol = prev?.proceedsSol ?? p.proceedsSol ?? 0;
          if (prev && prev.tokens > p.tokens + 1e-3 && p.price > 0) {
            const soldTokens = prev.tokens - p.tokens;
            const partialProceeds = soldTokens * p.price * 0.99;
            proceedsSol = +(proceedsSol + partialProceeds).toFixed(6);
          }
          return {
            ...p,
            symbol: match?.symbol ?? prev?.symbol ?? p.symbol,
            image: p.image ?? prev?.image ?? match?.image,
            proceedsSol,
            realizedSol: proceedsSol,
            lastExitReason: p.lastExitReason ?? prev?.lastExitReason ?? null,
          };
        });
        // Detect real live positions that just closed on-chain so Closed, Win Rate, Realized PnL & PnL Calendar update!
        const newlyClosed: ClosedPosition[] = [];
        if (!e.closed) {
          const nextMints = new Set(enriched.map((p) => p.mint));
          for (const prev of prevLive) {
            if (!nextMints.has(prev.mint)) {
              // Guard against duplicate close records for the same mint within 10s.
              if (r.closed.some((c) => !c.id.startsWith('cl_paper_') && c.mint === prev.mint && Date.now() - c.closedAt < 10_000)) {
                continue;
              }
              const proceedsSol = +(prev.tokens * prev.price * 0.99 + (prev.proceedsSol ?? 0)).toFixed(6);
              const cl: ClosedPosition = {
                id: `cl_live_${prev.mint.slice(0, 10)}_${Date.now().toString(36)}`,
                mint: prev.mint,
                symbol: prev.symbol,
                image: prev.image,
                venue: prev.venue,
                kolId: prev.kolId,
                openedAt: prev.openedAt,
                closedAt: Date.now(),
                entrySol: prev.entrySol,
                proceedsSol,
                solUsd: r.balances.solUsd || this.liveBalances.solUsd || 0,
                exitReason: prev.lastExitReason || 'Live exit',
              };
              r.closed = [cl, ...r.closed].slice(0, 5000);
              r.session = { ...r.session, realizedSol: +(r.session.realizedSol + (cl.proceedsSol - cl.entrySol)).toFixed(6) };
              this.db.insertClosed(cl);
              void this.resolveClosedLandingSlot(cl.id, cl.mint, null, cl.openedAt);
              this.cloud?.syncClosed(cl);
              this.recordPaperKolOutcome(cl);
              this.checkKolBaitGuard(cl);
              newlyClosed.push(cl);
            }
          }
        } else {
          r.closed = [e.closed, ...r.closed].slice(0, 5000);
          this.db.insertClosed(e.closed);
          newlyClosed.push(e.closed);
        }
        r.positions = [...enriched, ...paperPositions];
        if (newlyClosed.length === 0) {
          this.publish({ ...e, positions: r.positions, closed: undefined });
        } else {
          for (const cl of newlyClosed) {
            this.publish({ ...e, positions: r.positions, closed: cl });
          }
          this.publish({ type: 'landers_updated', ts: e.ts, landers: this.landersSnapshot(r) });
          this.publish({ type: 'session_updated', ts: e.ts, session: r.session });
        }
        return;
      }
      case 'sweep_executed': this.lastLivePosChangeAt = Date.now(); this.db.upsertSweep(e.sweep); break;
      case 'treasury_updated':
        r.sweeps = e.sweeps; r.inventory = e.inventory; r.rent = e.rent;
        for (const s of e.sweeps.slice(0, 5)) this.db.upsertSweep(s);
        break;
      case 'engine_status':
        r.engine = { status: e.status, changedAt: e.ts, reason: e.reason };
        if (e.status !== 'SHADOW' && r.positions.some((p) => p.id.startsWith('paper_'))) {
          r.positions = r.positions.filter((p) => !p.id.startsWith('paper_'));
          this.publish({ type: 'position_updated', ts: Date.now(), positions: r.positions });
        }
        break;
      case 'kols_updated': {
        r.kols = e.kols;
        for (const k of e.kols) if (this.db.getKol(k.id)) this.db.updateKolStats(k);
        this.publish({ type: 'kols_updated', ts: e.ts, kols: this.db.listKols() });
        return;
      }
      case 'landers_updated': {
        r.landers = e.landers;
        const burn = e.landers.reduce((a, l) => a + l.tipPaidSol + l.revertCostSol, 0);
        const now = Date.now();
        this.burnSamples.push([now, burn]);
        this.burnSamples = this.burnSamples.filter(([t]) => t >= now - 3_600_000);
        const hour = burn - this.burnSamples[0][1];
        const cap = this.cfg.config.landers.max_hourly_burn_sol;
        if (hour > cap) this.trip('hourly_burn', `Gas + tip burn ${hour.toFixed(4)} SOL in the last hour exceeds the ${cap} SOL cap`);
        break;
      }
      case 'session_updated': r.session = e.session; break;
    }
    this.publish(e as TelemetryEvent);
  }

  private trip(b: Breaker, reason: string) {
    if (this.tripped.has(b)) return;
    const st = this.rt?.engine.status;
    if (b !== 'engine_disconnected' && st !== 'RUNNING' && st !== 'SHADOW') return;
    this.tripped.add(b);
    this.db.audit({ actor: 'circuit-breaker', ip: null, action: 'breaker.trip', target: b, detail: { reason } });
    this.publish({ type: 'circuit_breaker_tripped', ts: Date.now(), breaker: b, reason });
    if (b !== 'engine_disconnected') this.engine.command({ type: 'control', status: 'PAUSED' }).catch((e) => console.error('[breaker] pause failed', e));
  }

  private publish(e: TelemetryEvent) { this.emit('telemetry', e); }
  private publishConfig() { this.publish({ type: 'config_updated', ts: Date.now(), config: this.configState() }); }
  publishAlert(alert: { id: string; ts: number; kind: string; severity: 'critical' | 'warn' | 'info'; title: string; message: string; emailSent: boolean; emailError?: string }) {
    this.publish({ type: 'alert_triggered', ts: alert.ts, alert });
  }

  /** Background non-blocking resolver: records exact real on-chain buySlot + slotDelta on closed live & paper trades. */
  private async resolveClosedLandingSlot(closedId: string, mint: string, knownBuySlot?: number | null, openedAt?: number) {
    const wallet = this.cfg.config.wallets.hot_wallet_pubkey;
    let rpcUrl = this.cfg.config.network.rpc_primary_url || 'https://api.mainnet-beta.solana.com';
    try {
      const apiKey = this.secrets.reveal('network.rpc_api_key').toString('utf8').trim();
      if (apiKey && !rpcUrl.includes(apiKey)) {
        if (rpcUrl.includes('alchemy.com')) rpcUrl = `${rpcUrl.replace(/\/+$/, '')}/${encodeURIComponent(apiKey)}`;
        else if (!/[?&]api-key=/i.test(rpcUrl)) rpcUrl = `${rpcUrl}${rpcUrl.includes('?') ? '&' : '?'}api-key=${encodeURIComponent(apiKey)}`;
      }
    } catch { /* no secret configured */ }
    if (!mint) return;
    const isPaper = closedId.startsWith('cl_paper_');
    if (isPaper) return;
    if (!wallet) return;
    const rpc = async <T>(method: string, params: unknown[]): Promise<T | null> => {
      const ctrl = new AbortController();
      const t = setTimeout(() => ctrl.abort(), 8_000);
      try {
        const res = await fetch(rpcUrl, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          signal: ctrl.signal,
          body: JSON.stringify({ jsonrpc: '2.0', id: 1, method, params }),
        });
        if (!res.ok) return null;
        const j = (await res.json()) as { result?: T };
        return j.result ?? null;
      } catch {
        return null;
      } finally {
        clearTimeout(t);
      }
    };
    try {
      let buySlot: number | null = isPaper ? knownBuySlot! : null;
      if (buySlot === null) {
        // 1. Live copy-trading fast path: look up the triggering burst at/before openedAt
        // and resolve our exact winning_sig landing slot via getSignatureStatuses to compute true (buySlot - kolSlot).
        const burstRow = (openedAt && openedAt > 0
          ? this.db.raw
              .prepare("SELECT slot, winning_sig FROM bursts WHERE mint = ? AND kind = 'kol_buy' AND fanout > 0 AND ts <= ? ORDER BY ts DESC LIMIT 1")
              .get(mint, openedAt + 15_000)
          : this.db.raw
              .prepare("SELECT slot, winning_sig FROM bursts WHERE mint = ? AND kind = 'kol_buy' AND fanout > 0 ORDER BY ts DESC LIMIT 1")
              .get(mint)) as { slot?: number; winning_sig?: string | null } | undefined;
        const kolSlot = typeof burstRow?.slot === 'number' && burstRow.slot > 0 ? burstRow.slot : null;
        if (burstRow?.winning_sig) {
          const st = await rpc<{ value?: Array<{ slot?: number; err?: unknown } | null> }>('getSignatureStatuses', [
            [burstRow.winning_sig],
            { searchTransactionHistory: true },
          ]);
          const s0 = st?.value?.[0];
          if (s0 && typeof s0.slot === 'number' && s0.slot > 0 && s0.err == null) {
            buySlot = s0.slot;
          }
        }
        let wsigs: Array<{ signature: string; slot: number; err: unknown; blockTime?: number | null }> | null = null;
        if (buySlot === null && kolSlot !== null) {
          // Fallback: scan up to 100 wallet sigs oldest-first (getSignaturesForAddress returns newest-first)
          // so we match the earliest confirmed BUY tx in [kolSlot, kolSlot+2] rather than a later SELL tx.
          wsigs = await rpc<Array<{ signature: string; slot: number; err: unknown; blockTime?: number | null }>>('getSignaturesForAddress', [wallet, { limit: 100, commitment: 'confirmed' }]);
          const hit = [...(wsigs ?? [])].reverse().find((s) => s.err === null && s.slot >= kolSlot && s.slot <= kolSlot + 2);
          if (hit) buySlot = hit.slot;
        }
        const finalBuySlot = buySlot;
        const slotDelta = finalBuySlot !== null && kolSlot !== null && finalBuySlot >= kolSlot ? finalBuySlot - kolSlot : null;
        if (finalBuySlot !== null) {
          this.db.updateClosedSlot(closedId, finalBuySlot, slotDelta);
        }

        // Reconcile exact on-chain gross SOL proceeds from confirmed sell tx(s) for this mint so
        // Sold, P&L, Realized, Win Rate, and Fees & tips match Solscan 100% (even on partial TPs, v0 ALT Jupiter sells, or 0-SOL rugs).
        let exactProceedsSol: number | null = null;
        try {
          const closedRecRow = this.rt?.closed.find((c) => c.id === closedId);
          const closedAtMs = closedRecRow?.closedAt ?? Date.now();
          const minTs = openedAt && openedAt > 0 ? openedAt - 30_000 : closedAtMs - 3_600_000;
          // Pick EARLIEST subsequent trade on the same mint (r.closed is newest-first).
          const laterSameMint = (this.rt?.closed ?? []).filter(
            (c) => c.id !== closedId && !c.id.startsWith('cl_paper_') && c.mint === mint && c.openedAt > (openedAt ?? 0),
          );
          const earliestNextOpenedAt = laterSameMint.length > 0
            ? Math.min(...laterSameMint.map((c) => c.openedAt))
            : Number.MAX_SAFE_INTEGER;
          const maxTs = Math.min(closedAtMs + 30_000, earliestNextOpenedAt - 1);
          const minSlot = finalBuySlot ?? 0;
          const laterSlots = laterSameMint
            .map((c) => c.buySlot)
            .filter((s): s is number => typeof s === 'number' && s > minSlot);
          const maxSlotCap = laterSlots.length > 0 ? Math.min(...laterSlots) : Number.MAX_SAFE_INTEGER;

          const parsedSells = new Map<string, { gross: number; isFinalZero: boolean }>();
          const inspectedNonSell = new Set<string>();
          const backoffsMs = [1_500, 3_000, 5_000, 8_000, 12_000];
          const wsolMint = 'So11111111111111111111111111111111111111112';

          for (let attempt = 0; attempt < backoffsMs.length; attempt++) {
            const hasFinalZero = Array.from(parsedSells.values()).some((v) => v.isFinalZero);
            if (parsedSells.size > 0 && hasFinalZero) break;
            await new Promise((res) => setTimeout(res, backoffsMs[attempt]));
            // Always fetch fresh confirmed signatures (never reuse stale wsigs snapshot).
            const sigList = await rpc<Array<{ signature: string; slot: number; err: unknown; blockTime?: number | null }>>(
              'getSignaturesForAddress',
              [wallet, { limit: 100, commitment: 'confirmed' }],
            );
            if (!sigList) {
              console.warn(`[control] proceeds reconcile attempt ${attempt + 1} failed getSignaturesForAddress for ${mint.slice(0, 6)}`);
              continue;
            }
            const candSigs = sigList
              .filter((s) => s.err === null && s.slot >= minSlot && s.slot < maxSlotCap && (s.blockTime == null || (s.blockTime * 1000 >= minTs && s.blockTime * 1000 <= maxTs)))
              .slice(0, 40);
            for (const s of candSigs) {
              if (parsedSells.has(s.signature) || inspectedNonSell.has(s.signature)) continue;
              const tx = await rpc<{
                transaction?: { message?: { accountKeys?: Array<string | { pubkey: string }>; instructions?: Array<{ program?: string; programId?: string; parsed?: { type?: string; info?: Record<string, unknown> } }> } };
                meta?: {
                  err?: unknown;
                  fee?: number;
                  preBalances?: number[];
                  postBalances?: number[];
                  loadedAddresses?: { writable?: string[]; readonly?: string[] };
                  innerInstructions?: Array<{ instructions?: Array<{ program?: string; programId?: string; parsed?: { type?: string; info?: Record<string, unknown> } }> }>;
                  preTokenBalances?: Array<{ accountIndex?: number; mint?: string; owner?: string; uiTokenAmount?: { amount?: string } }>;
                  postTokenBalances?: Array<{ accountIndex?: number; mint?: string; owner?: string; uiTokenAmount?: { amount?: string } }>;
                };
              }>('getTransaction', [s.signature, { encoding: 'jsonParsed', maxSupportedTransactionVersion: 0, commitment: 'confirmed' }]);
              if (!tx?.meta) {
                // Transient RPC miss / not indexed yet — leave uncached so next retry re-checks it.
                continue;
              }
              if (tx.meta.err != null) {
                inspectedNonSell.add(s.signature);
                continue;
              }
              const preTok = (tx.meta.preTokenBalances ?? []).filter((b) => b.mint === mint && b.owner === wallet).reduce((acc, b) => acc + BigInt(b.uiTokenAmount?.amount ?? '0'), 0n);
              const postTok = (tx.meta.postTokenBalances ?? []).filter((b) => b.mint === mint && b.owner === wallet).reduce((acc, b) => acc + BigInt(b.uiTokenAmount?.amount ?? '0'), 0n);
              if (preTok <= postTok) {
                inspectedNonSell.add(s.signature);
                continue;
              }
              // Concatenate static + v0 ALT loadedAddresses so accountIndex lookups work on Jupiter v0 txs.
              const staticKeys = (tx.transaction?.message?.accountKeys ?? []).map((k) => (typeof k === 'string' ? k : k.pubkey));
              const keys = [
                ...staticKeys,
                ...(tx.meta.loadedAddresses?.writable ?? []),
                ...(tx.meta.loadedAddresses?.readonly ?? []),
              ];
              const hotIdx = keys.indexOf(wallet);
              if (hotIdx < 0) {
                inspectedNonSell.add(s.signature);
                continue;
              }
              const deltaSol = ((tx.meta.postBalances?.[hotIdx] ?? 0) - (tx.meta.preBalances?.[hotIdx] ?? 0)) / 1e9;
              // Include unwrapped WSOL balance delta if a sell left proceeds in the wallet's WSOL ATA.
              const preWsol = (tx.meta.preTokenBalances ?? []).filter((b) => b.mint === wsolMint && b.owner === wallet).reduce((acc, b) => acc + BigInt(b.uiTokenAmount?.amount ?? '0'), 0n);
              const postWsol = (tx.meta.postTokenBalances ?? []).filter((b) => b.mint === wsolMint && b.owner === wallet).reduce((acc, b) => acc + BigInt(b.uiTokenAmount?.amount ?? '0'), 0n);
              const deltaWsol = Number(postWsol - preWsol) / 1e9;
              const feeSol = (tx.meta.fee ?? 0) / 1e9;

              // Exact rent reclaimed from any closed mint ATA or pre-existing WSOL ATA owned by wallet.
              const wsolPreIndices = new Set(
                (tx.meta.preTokenBalances ?? [])
                  .filter((b) => b.mint === wsolMint && b.owner === wallet && typeof b.accountIndex === 'number')
                  .map((b) => b.accountIndex!),
              );
              const wsolAccounts = new Set(Array.from(wsolPreIndices).map((i) => keys[i]).filter(Boolean));
              let closedRentSol = 0;
              for (const b of tx.meta.preTokenBalances ?? []) {
                if (b.owner !== wallet || typeof b.accountIndex !== 'number') continue;
                if (b.mint !== mint && b.mint !== wsolMint) continue;
                const preL = tx.meta.preBalances?.[b.accountIndex] ?? 0;
                const postL = tx.meta.postBalances?.[b.accountIndex] ?? 0;
                if (preL > 0 && postL === 0) {
                  // For WSOL ATA, only subtract rent (not the wrapped SOL lamports already counted in deltaWsol).
                  if (b.mint === wsolMint) {
                    const preWsolLamports = Number(BigInt(b.uiTokenAmount?.amount ?? '0'));
                    closedRentSol += Math.max(0, preL - preWsolLamports) / 1e9;
                  } else {
                    closedRentSol += preL / 1e9;
                  }
                }
              }

              // Scan both outer and inner instructions for lander tips (excluding SOL -> WSOL wraps).
              const allIxs = [
                ...(tx.transaction?.message?.instructions ?? []),
                ...(tx.meta.innerInstructions ?? []).flatMap((inIx) => inIx.instructions ?? []),
              ];
              let tipSol = 0;
              for (const ix of allIxs) {
                const ptype = ix.parsed?.type;
                const info = ix.parsed?.info;
                if (ptype === 'transfer' && info?.source === wallet && typeof info?.lamports === 'number') {
                  const dest = typeof info.destination === 'string' ? info.destination : '';
                  if (!wsolAccounts.has(dest) && info.lamports > 0 && info.lamports <= 100_000_000) {
                    tipSol += info.lamports / 1e9;
                  }
                }
              }
              const gross = Math.max(0, deltaSol + deltaWsol + feeSol + tipSol - closedRentSol);
              parsedSells.set(s.signature, { gross, isFinalZero: postTok === 0n });
              if (candSigs.length > 1) await new Promise((res) => setTimeout(res, 150));
            }
          }
          const matchedSells = parsedSells.size;
          const sawFinalZero = Array.from(parsedSells.values()).some((v) => v.isFinalZero);
          const totalProceeds = Array.from(parsedSells.values()).reduce((acc, v) => acc + v.gross, 0);
          if (matchedSells > 0 && (totalProceeds > 0 || sawFinalZero)) {
            exactProceedsSol = +totalProceeds.toFixed(6);
            this.db.updateClosedProceeds(closedId, exactProceedsSol);
          }
        } catch (err) {
          console.warn(`[control] proceeds reconcile error for ${mint.slice(0, 6)}:`, err instanceof Error ? err.message : String(err));
        }

        if (this.rt) {
          const idx = this.rt.closed.findIndex((c) => c.id === closedId);
          if (idx >= 0) {
            const prevRec = this.rt.closed[idx];
            const updated = {
              ...prevRec,
              ...(finalBuySlot !== null ? { buySlot: finalBuySlot, slotDelta } : {}),
              ...(exactProceedsSol !== null ? { proceedsSol: exactProceedsSol } : {}),
            };
            this.rt.closed[idx] = updated;
            this.cloud?.syncClosed(updated);
            if (exactProceedsSol !== null && Math.abs(exactProceedsSol - prevRec.proceedsSol) > 1e-6) {
              const delta = exactProceedsSol - prevRec.proceedsSol;
              this.rt.session = {
                ...this.rt.session,
                realizedSol: +(this.rt.session.realizedSol + delta).toFixed(6),
              };
              this.publish({ type: 'session_updated', ts: Date.now(), session: this.rt.session });
              const prevWin = prevRec.proceedsSol - prevRec.entrySol > 0;
              const nextWin = exactProceedsSol - prevRec.entrySol > 0;
              if (prevRec.kolId) {
                const kol = this.db.getKol(prevRec.kolId);
                if (kol) {
                  const nextKol = {
                    ...kol,
                    stats: {
                      ...kol.stats,
                      wins: Math.max(0, kol.stats.wins + (nextWin ? 1 : 0) - (prevWin ? 1 : 0)),
                      losses: Math.max(0, kol.stats.losses + (nextWin ? 0 : 1) - (prevWin ? 0 : 1)),
                      realizedSol: +(kol.stats.realizedSol + delta).toFixed(6),
                    },
                  };
                  this.db.updateKolStats(nextKol);
                  this.cloud?.syncKol(nextKol);
                  this.publish({ type: 'kols_updated', ts: Date.now(), kols: this.db.listKols() });
                }
              }
              if (prevWin && !nextWin) {
                this.checkKolBaitGuard(updated);
              }
            }
            this.publish({ type: 'position_updated', ts: Date.now(), positions: this.rt.positions, closed: updated });
            this.publish({ type: 'landers_updated', ts: Date.now(), landers: this.landersSnapshot(this.rt) });
          }
        }
        return;
      }
      if (buySlot === null) return;
      const finalBuySlot = buySlot;
      const slotDelta: number | null = null;
      this.db.updateClosedSlot(closedId, finalBuySlot, slotDelta);
      if (this.rt) {
        const idx = this.rt.closed.findIndex((c) => c.id === closedId);
        if (idx >= 0) {
          const updated = { ...this.rt.closed[idx], buySlot: finalBuySlot, slotDelta };
          this.rt.closed[idx] = updated;
          this.publish({ type: 'position_updated', ts: Date.now(), positions: this.rt.positions, closed: updated });
        }
      }
    } catch { /* non-fatal background telemetry */ }
  }

  // ---------- reads ----------
  private needRt(): EngineRuntime {
    if (!this.rt) throw new HttpError(503, 'Engine not connected');
    return this.rt;
  }
  /** Accepts real read-only mainnet telemetry whenever the Rust engine is offline or has no active ShredStream/Geyser feed yet. */
  ingestExternalEvent(e: TelemetryEvent, winningSig: string | null = null) {
    const now = Date.now();
    if (e.type === 'slot_tick') {
      const dayStartSol = this.trackDailyStartSol(e.balances);
      const paperMeta = this.paperBalanceMeta();
      const enrichedBalances = { ...e.balances, ...paperMeta, ...(dayStartSol !== undefined ? { dayStartSol } : {}) };
      this.liveBalances = enrichedBalances;
      if (this.rt) {
        this.rt.balances = {
          ...this.rt.balances,
          sol: enrichedBalances.sol,
          wsol: enrichedBalances.wsol,
          usdc: enrichedBalances.usdc,
          solUsd: enrichedBalances.solUsd,
          ...paperMeta,
          ...(dayStartSol !== undefined ? { dayStartSol } : {}),
        };
      }
      if (this.rt && now - this.lastEngineSlotAt < 5_000) return;
      this.liveChain = e.chain;
      if (this.rt) {
        this.rt.chain = { ...this.rt.chain, slot: e.chain.slot, shredLatencyMs: e.chain.shredLatencyMs };
      }
      this.publish({ ...e, balances: enrichedBalances });
      return;
    } else if (e.type === 'burst_dispatched') {
      if (NON_MEMECOIN_MINTS.has(e.burst.mint)) return;
      const prevEngineTs = this.recentEngineBursts.get(`${e.burst.mint}:${e.burst.kind}`) ?? 0;
      if (this.rt && now - prevEngineTs < 20_000) {
        if (e.burst.sizeSol > 0) {
          const idx = this.rt.feed.findIndex(
            (b) => b.mint === e.burst.mint && b.kind === e.burst.kind && b.sizeSol === 0 && now - b.ts < 20_000,
          );
          if (idx >= 0) {
            const updated = { ...this.rt.feed[idx], sizeSol: e.burst.sizeSol };
            this.rt.feed[idx] = updated;
            this.db.insertBurst(updated, winningSig);
            this.publish({ type: 'burst_dispatched', ts: now, burst: updated });
          }
        }
        return;
      }
      this.db.insertBurst(e.burst, winningSig);
    }
    this.publish(e);
  }

  private emptyRuntime(): EngineRuntime {
    return {
      engine: { status: 'PAUSED', changedAt: this.startedAt, reason: 'Waiting for engine connection' },
      chain: this.liveChain.slot > 0 ? this.liveChain : { slot: 0, shredLatencyMs: 0, nonces: { ready: 0, total: this.cfg.config.wallets.nonce_accounts.length }, ring: { used: 0, size: 64 } },
      balances: this.liveBalances,
      feed: [],
      positions: [],
      closed: [],
      kols: [],
      landers: [],
      sweeps: [],
      inventory: [],
      rent: { accountsClosed: 0, reclaimedSol: 0, openSeededAccounts: 0, rentPerAccountSol: 0.00203928 },
      session: { startedAt: this.startedAt, bursts: 0, fills: 0, txSent: 0, realizedSol: 0 },
      nonces: [],
    };
  }
  configState(): ConfigState {
    return {
      version: this.cfg.version, config: this.cfg.config, secrets: this.secrets.status(), pendingRestart: this.db.pendingRestart(),
      updatedAt: this.cfg.updatedAt, nonces: this.rt?.nonces ?? ([] as NonceHealth[]),
    };
  }
  kols() { return this.db.listKols(); }
  positions() { const r = this.rt ?? this.emptyRuntime(); return { open: r.positions, closed: this.db.listClosed(200) }; }
  treasury() {
    const r = this.rt ?? this.emptyRuntime();
    return { balances: r.balances, inventory: r.inventory, rent: r.rent, sweeps: this.db.listSweeps(200) };
  }
  nonces() { return { pool: this.rt?.nonces ?? [], target: this.cfg.config.wallets.nonce_target_pool_size, accounts: this.cfg.config.wallets.nonce_accounts }; }
  private landersSnapshot(_r: EngineRuntime): LanderStat[] {
    const summary = this.db.landerSummary();
    return (Object.entries(this.cfg.config.landers.providers) as [LanderId, { enabled: boolean }][]).map(([id, p]) => {
      const s = summary[id];
      return {
        id,
        name: LANDER_LABEL[id],
        enabled: p.enabled,
        sent: 0,
        wins: s?.wins ?? 0,
        slotDeltaSum: s?.slotDeltaSum ?? 0,
        slotDeltaCount: s?.slotDeltaCount ?? 0,
        tipPaidSol: 0,
        revertCostSol: 0,
      };
    });
  }
  snapshot(): StateSnapshot {
    const r = this.rt ?? this.emptyRuntime();
    const feed = this.db.listBursts({ limit: 200, kinds: ['kol_buy', 'sell'] }).items.map(({ winningSig: _w, ...f }) => f);
    const dayStartSol = this.trackDailyStartSol(r.balances);
    const balances = { ...r.balances, ...this.paperBalanceMeta(), ...(dayStartSol !== undefined ? { dayStartSol } : {}) };
    return {
      source: 'live', engineSource: this.engineSource, engine: r.engine, chain: r.chain, balances, feed, positions: r.positions,
      closed: this.db.listClosed(5000), kols: this.db.listKols(), landers: this.landersSnapshot(r), sweeps: this.db.listSweeps(60), inventory: r.inventory,
      rent: r.rent, session: r.session, config: this.configState(),
    };
  }

  // ---------- writes (all audited) ----------
  async putConfig(baseVersion: number, input: unknown, a: Actor) {
    if (baseVersion !== this.cfg.version) throw new HttpError(409, `The config changed since you opened it (now v${this.cfg.version}). Reload to get the latest.`, { currentVersion: this.cfg.version });
    const v = validateConfig(input);
    if (!v.ok) throw new HttpError(400, 'Validation failed', { fields: v.errors });
    v.config.strategy.modes.pumpfun_create_snipe = false;
    v.config.strategy.modes.generic_quote_snipe = false;
    const changes = diffConfig(this.cfg.config, v.config);
    if (changes.length === 0) return { version: this.cfg.version, appliedLive: [], pendingRestart: this.db.pendingRestart() };
    const version = this.cfg.version + 1;
    if (this.rt) {
      try { await this.engine.command({ type: 'config.apply', version, config: this.configWithLanderSecrets(v.config) }); }
      catch (e) {
        const err = e as EngineError & { fields?: FieldErrors };
        throw new HttpError(err.fields ? 400 : 502, `Engine rejected the config: ${err.message}`, err.fields ? { fields: err.fields } : {});
      }
    }
    this.db.tx(() => {
      this.db.insertConfig(version, v.config, a.actor, changes);
      this.db.addPendingRestart(changes.filter((c) => c.restart).map((c) => c.path));
      this.db.audit({ ...a, action: 'config.update', target: `v${version}`, detail: { baseVersion, changes } });
    });
    this.cfg = { version, config: v.config, updatedAt: Date.now() };
    this.cloud?.syncConfig(version, v.config, a.actor);
    this.publishConfig();
    return { version, appliedLive: changes.filter((c) => !c.restart).map((c) => c.path), pendingRestart: this.db.pendingRestart() };
  }

  setSecret(id: string, value: string, a: Actor) {
    this.secrets.setFromApi(id, value);
    this.db.audit({ ...a, action: 'secret.set', target: id, detail: null }); // never the value
    if (this.rt && id.startsWith('landers.')) {
      void this.engine.command({ type: 'config.apply', version: this.cfg.version, config: this.configWithLanderSecrets(this.cfg.config) }).catch(() => {});
    }
    this.publishConfig();
  }
  clearSecret(id: string, a: Actor) {
    this.secrets.clearFromApi(id);
    this.db.audit({ ...a, action: 'secret.clear', target: id, detail: null });
    if (this.rt && id.startsWith('landers.')) {
      void this.engine.command({ type: 'config.apply', version: this.cfg.version, config: this.configWithLanderSecrets(this.cfg.config) }).catch(() => {});
    }
    this.publishConfig();
  }

  async createKol(input: z.infer<typeof KolInput>, a: Actor) {
    if (this.db.listKols().some((k) => k.pubkey === input.pubkey)) throw new HttpError(409, 'That wallet is already on the watchlist');
    const kol: Kol = { id: `kol_${Date.now().toString(36)}${Math.random().toString(36).slice(2, 6)}`, ...input, stats: { wins: 0, losses: 0, realizedSol: 0, lastSeenSlot: null } };
    this.db.upsertKol(kol);
    this.cloud?.syncKol(kol);
    this.db.audit({ ...a, action: 'kol.create', target: kol.id, detail: input });
    await this.engine.command({ type: 'kol.upsert', kol }).catch((e) => console.warn('[control] engine kol sync:', e.message));
    this.publish({ type: 'kols_updated', ts: Date.now(), kols: this.db.listKols() });
    return kol;
  }
  async patchKol(id: string, patch: z.infer<typeof KolPatch>, a: Actor) {
    const cur = this.db.getKol(id);
    if (!cur) throw new HttpError(404, 'Unknown KOL');
    if (patch.pubkey && this.db.listKols().some((k) => k.pubkey === patch.pubkey && k.id !== id)) throw new HttpError(409, 'That wallet is already on the watchlist');
    const next: Kol = { ...cur, ...patch };
    this.db.upsertKol(next);
    this.cloud?.syncKol(next);
    this.db.audit({ ...a, action: 'kol.update', target: id, detail: patch });
    await this.engine.command({ type: 'kol.upsert', kol: next }).catch((e) => console.warn('[control] engine kol sync:', e.message));
    this.publish({ type: 'kols_updated', ts: Date.now(), kols: this.db.listKols() });
    return next;
  }
  async deleteKol(id: string, a: Actor) {
    if (!this.db.deleteKol(id)) throw new HttpError(404, 'Unknown KOL');
    this.cloud?.deleteKol(id);
    this.db.audit({ ...a, action: 'kol.delete', target: id, detail: null });
    await this.engine.command({ type: 'kol.remove', id }).catch((e) => console.warn('[control] engine kol sync:', e.message));
    this.publish({ type: 'kols_updated', ts: Date.now(), kols: this.db.listKols() });
  }

  async control(input: z.infer<typeof ControlInput>, a: Actor) {
    const st = this.needRt().engine.status;
    if (input.action === 'emergency_kill_switch') {
      const reason = input.reason || 'Manual kill from terminal';
      await this.engine.command({ type: 'kill', reason });
      this.db.setMeta('engine_mode', 'KILLED');
      this.cloud?.syncMeta('engine_mode', 'KILLED');
      this.db.audit({ ...a, action: 'engine.kill', target: null, detail: { reason } });
      return { status: 'KILLED' as const };
    }
    const status = ({ start: 'RUNNING', pause: 'PAUSED', shadow_mode: 'SHADOW' } as const)[input.action];
    if (st === 'KILLED' && status !== 'PAUSED') throw new HttpError(409, 'Kill switch engaged: re-arm to PAUSED first');
    if (status !== 'PAUSED' && this.tripped.size && !this.tripped.has('engine_disconnected')) {
      // Operator explicitly resumes after a breaker trip: clear the latch, keep an audit trail.
      this.db.audit({ ...a, action: 'breaker.reset', target: [...this.tripped].join(','), detail: null });
      this.tripped.clear();
    }
    await this.engine.command({ type: 'control', status });
    this.db.setMeta('engine_mode', status);
    this.cloud?.syncMeta('engine_mode', status);
    this.db.audit({ ...a, action: `engine.${input.action}`, target: null, detail: { from: st, to: status, reason: input.reason ?? null } });
    return { status };
  }

  async sell(mint: string, pct: SellPct, a: Actor) {
    const r = this.needRt();
    const pos = r.engine.status === 'SHADOW'
      ? (r.positions.find((p) => p.mint === mint && p.id.startsWith('paper_')) ?? r.positions.find((p) => p.mint === mint))
      : r.positions.find((p) => p.mint === mint && !p.id.startsWith('paper_'));
    if (!pos) throw new HttpError(404, 'No open position for that mint');
    if (pos.id.startsWith('paper_')) {
      const sellTokens = pos.tokens * (pct / 100);
      const sellFeeSol = this.estimateExecutionFeeSol();
      // Exact constant-product AMM sell impact (with 0.15 SOL competing sell slippage) + Pump.fun 1% protocol fee + SWQoS/priority fees
      const markPrice = pos.price > 0 ? pos.price : 0;
      const estCurveSol = Math.max(30, sellTokens * markPrice * 12);
      const estCurveTokens = markPrice > 0 ? estCurveSol / markPrice : 0;
      const preSol = Math.max(15, estCurveSol - 0.15);
      const preTokens = estCurveTokens > 0 ? (estCurveSol * estCurveTokens) / preSol : 0;
      const grossSolOut = preTokens > 0 ? Math.min(preSol * 0.85, (preSol * sellTokens) / (preTokens + sellTokens)) : 0;
      const proceeds = Math.max(0, grossSolOut * 0.99 - sellFeeSol);
      const totalProceeds = (pos.proceedsSol ?? 0) + proceeds;
      let closed: ClosedPosition | undefined;
      if (pct >= 100 || pos.tokens - sellTokens <= 1e-6) {
        r.positions = r.positions.filter((p) => p.id !== pos.id);
        closed = {
          id: `cl_${pos.id}_${Date.now().toString(36)}`,
          mint: pos.mint,
          symbol: pos.symbol,
          image: pos.image,
          venue: pos.venue,
          kolId: pos.kolId,
          openedAt: pos.openedAt,
          closedAt: Date.now(),
          entrySol: pos.entrySol,
          proceedsSol: +totalProceeds.toFixed(6),
          solUsd: r.balances.solUsd || this.liveBalances.solUsd || 0,
          exitReason: 'Manual paper sell (100%)',
          buySlot: pos.openedSlot > 0 ? pos.openedSlot : null,
        };
        r.closed = [closed, ...r.closed].slice(0, 5000);
        this.db.insertClosed(closed);
        this.cloud?.syncClosed(closed);
        const net = closed.proceedsSol - closed.entrySol;
        r.session = { ...r.session, realizedSol: +(r.session.realizedSol + net).toFixed(6) };
        this.recordPaperKolOutcome(closed);
      } else {
        const updated: Position = {
          ...pos,
          tokens: pos.tokens - sellTokens,
          proceedsSol: +totalProceeds.toFixed(6),
          realizedSol: +(pos.realizedSol + proceeds).toFixed(6),
        };
        r.positions = r.positions.map((p) => (p.id === pos.id ? updated : p));
      }
      this.publish({ type: 'position_updated', ts: Date.now(), positions: r.positions, closed });
      if (closed) this.publish({ type: 'session_updated', ts: Date.now(), session: r.session });
      this.db.audit({ ...a, action: 'position.sell', target: mint, detail: { pct, paper: true } });
      return { accepted: true, mint, pct };
    }
    try { await this.engine.command({ type: 'sell', mint, pct }); }
    catch (e) { throw new HttpError((e as EngineError).status ?? 502, (e as Error).message); }
    this.db.audit({ ...a, action: 'position.sell', target: mint, detail: { pct } });
    return { accepted: true, mint, pct };
  }

  async nonce(input: z.infer<typeof NonceInput>, a: Actor) {
    const result = await this.engine.command({ type: 'nonce', action: input.action, count: input.count, pubkey: input.pubkey })
      .catch((e: Error) => { throw new HttpError(422, e.message); });
    if (input.action === 'create' && this.rt) {
      // The engine created accounts: record them in the config as a new version.
      const accounts = this.rt.nonces.map((n) => n.pubkey);
      const next = structuredClone(this.cfg.config);
      next.wallets.nonce_accounts = accounts;
      if (diffConfig(this.cfg.config, next).length) await this.putConfig(this.cfg.version, next, { ...a, actor: `${a.actor} (nonce.create)` });
    }
    this.db.audit({ ...a, action: `nonce.${input.action}`, target: input.pubkey ?? null, detail: { count: input.count ?? null, result } });
    return result ?? { ok: true };
  }

  /** Fetches live on-chain SOL and SPL USDC balances for a list of Solana public addresses. */
  async fetchWalletBalances(addresses: string[]): Promise<{ balances: Record<string, { sol: number; usdc: number }> }> {
    const unique = [...new Set(addresses.filter((a) => isPubkey(a)))].slice(0, 20);
    const out: Record<string, { sol: number; usdc: number }> = {};
    for (const a of unique) out[a] = { sol: 0, usdc: 0 };
    if (unique.length === 0) return { balances: out };

    let primaryUrl = this.cfg.config.network.rpc_primary_url?.trim() || '';
    try {
      const apiKey = this.secrets.reveal('network.rpc_api_key').toString('utf8').trim();
      if (primaryUrl && apiKey && !primaryUrl.includes(apiKey)) {
        if (primaryUrl.includes('alchemy.com')) primaryUrl = `${primaryUrl.replace(/\/+$/, '')}/${encodeURIComponent(apiKey)}`;
        else if (!/[?&]api-key=/i.test(primaryUrl)) primaryUrl += (primaryUrl.includes('?') ? '&' : '?') + `api-key=${encodeURIComponent(apiKey)}`;
      }
    } catch { /* no secret set */ }

    const urls = [primaryUrl, 'https://api.mainnet-beta.solana.com'].filter((u, i, arr) => u && arr.indexOf(u) === i);
    const rpcCall = async (method: string, params: unknown[]) => {
      for (const url of urls) {
        const ctrl = new AbortController();
        const t = setTimeout(() => ctrl.abort(), 4000);
        try {
          const r = await fetch(url, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ jsonrpc: '2.0', id: 1, method, params }),
            signal: ctrl.signal,
          });
          if (!r.ok) continue;
          const j = (await r.json()) as { result?: unknown; error?: unknown };
          if (j.error || j.result === undefined) continue;
          return j.result;
        } catch { /* try fallback */ }
        finally { clearTimeout(t); }
      }
      return null;
    };

    const USDC_MINT = 'EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v';
    const [multi, ...usdcResults] = await Promise.all([
      rpcCall('getMultipleAccounts', [unique, { encoding: 'base64', commitment: 'confirmed' }]),
      ...unique.map((addr) => rpcCall('getTokenAccountsByOwner', [addr, { mint: USDC_MINT }, { encoding: 'jsonParsed', commitment: 'confirmed' }])),
    ]);

    const vals = (multi as { value?: ({ lamports?: number } | null)[] } | null)?.value;
    if (Array.isArray(vals)) {
      vals.forEach((acc, idx) => {
        const lamports = acc?.lamports ?? 0;
        out[unique[idx]].sol = +(lamports / 1e9).toFixed(6);
      });
    }
    usdcResults.forEach((res, idx) => {
      const list = (res as { value?: { account?: { data?: { parsed?: { info?: { tokenAmount?: { uiAmount?: number } } } } } }[] } | null)?.value;
      if (Array.isArray(list)) {
        const sum = list.reduce((acc, item) => acc + (item.account?.data?.parsed?.info?.tokenAmount?.uiAmount ?? 0), 0);
        out[unique[idx]].usdc = +sum.toFixed(4);
      }
    });

    return { balances: out };
  }
}
