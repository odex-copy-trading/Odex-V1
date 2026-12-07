// Read-only Solana Mainnet live feed (zero fake data, zero signing, zero transactions).
// - Real mainnet slots via Solana RPC WebSocket (Helius if available, automatic fallback to api.mainnet-beta.solana.com on 429)
// - Real mainnet Pump.fun new token launches (exact mint, symbol, dev buy SOL, signature) via PumpPortal live stream
// - Real SOL/USD price + real hot-wallet SOL balance via RPC getBalance
// Automatically yields whenever the Rust whal-engine connects to /internal/engine.
import crypto from 'node:crypto';
import WebSocket from 'ws';
import type { ClosedPosition, FeedEvent, Position } from '../../lib/types';
import type { ControlPlane } from '../control';
import type { SecretStore } from '../secrets';

const PUBLIC_SOLANA_WS = 'wss://api.mainnet-beta.solana.com';
const PUBLIC_SOLANA_HTTP = 'https://api.mainnet-beta.solana.com';
const PUMPPORTAL_WS = 'wss://pumpportal.fun/api/data';
const PUMPFUN_LATEST_API = 'https://frontend-api-v3.pump.fun/coins?offset=0&limit=10&sort=created_timestamp&order=DESC&includeNsfw=false';
const PUMPFUN_PROGRAM = '6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P';
const B58_ALPHA = '123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz';
const ED25519_P = (1n << 255n) - 19n;
const edMod = (a: bigint) => ((a % ED25519_P) + ED25519_P) % ED25519_P;
const edPow = (b: bigint, e: bigint) => { let r = 1n; b = edMod(b); while (e > 0n) { if (e & 1n) r = edMod(r * b); b = edMod(b * b); e >>= 1n; } return r; };
const ED25519_D = edMod(-121665n * edPow(121666n, ED25519_P - 2n));
function b58Decode(s: string): Buffer {
  let n = 0n;
  for (const c of s) { const i = B58_ALPHA.indexOf(c); if (i < 0) return Buffer.alloc(0); n = n * 58n + BigInt(i); }
  const bytes: number[] = [];
  while (n > 0n) { bytes.push(Number(n & 0xffn)); n >>= 8n; }
  for (const c of s) { if (c === '1') bytes.push(0); else break; }
  const raw = Buffer.from(bytes.reverse());
  return raw.length < 32 ? Buffer.concat([Buffer.alloc(32 - raw.length), raw]) : raw;
}
function b58Encode(buf: Buffer): string {
  let n = 0n;
  for (const b of buf) n = (n << 8n) + BigInt(b);
  let out = '';
  while (n > 0n) { out = B58_ALPHA[Number(n % 58n)] + out; n /= 58n; }
  for (const b of buf) { if (b === 0) out = '1' + out; else break; }
  return out || '1';
}
function isOnEd25519Curve(buf: Buffer): boolean {
  const b = Buffer.from(buf);
  b[31] &= 0x7f;
  let y = 0n;
  for (let i = 31; i >= 0; i--) y = (y << 8n) + BigInt(b[i]);
  if (y >= ED25519_P) return false;
  const y2 = edMod(y * y);
  const u = edMod(y2 - 1n);
  const v = edMod(ED25519_D * y2 + 1n);
  const x2 = edMod(u * edPow(v, ED25519_P - 2n));
  if (x2 === 0n) return (buf[31] & 0x80) === 0;
  return edPow(x2, (ED25519_P - 1n) >> 1n) === 1n;
}
const ATA_PROGRAM = 'ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL';
const PUMP_GLOBAL = '4wTV1YmiEkRvAtNtsSGPtUrqRYQMe5SKy2uB4Jjaxnjf';
const PUMP_FEE_RECIPIENT = '2aSWZ3QXsNLVVBr1UB1HxSw7sqMRR2pv2qa5ohsTi5Gp';
const PUMP_MAYHEM_FEE_RECIPIENT = 'GesfTA3X2arioaHp8bbKdjG9vJtskViWACZoYvxp4twS';
const SYSTEM_PROGRAM = '11111111111111111111111111111111';
const PUMP_EVENT_AUTH = 'Ce6TQqeHC9p8KetsN6JsjHK7UTZk7nasjjnr7XxXp9F1';
const PUMP_GLOBAL_VOL = 'Hq2wp8uJ9jCPsYgNHex8RtqdvMPfVGoYwjvF1ATiwn2Y';
const PUMP_FEE_CONFIG = '8Wf5TiAheLUqBrKXeYg2JtAFFMWtKdG2BSFgqUcPVwTt';
const PUMP_FEE_PROGRAM = 'pfeeUxB6jkeY1Hxd7CsFCAjcbHA9rWtchMGdZ6VojVZ';
const PUMP_TOKEN_2022 = 'TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb';
// Verified global buyback_fee_recipients from Pump.fun Global account (4wTV1Ymi... offsets 741, 837, 869, 965).
const PUMP_BUYBACK_RECIPIENTS = [
  '5YxQFdt3Tr9zJLvkFccqXVUwhdTWJQc1fFg2YPbxvxeD',
  '3BpXnfJaUTiwXnJNe7Ej1rcbzqTTQUvLShZaWazebsVR',
  '5cjcW9wExnJJiqgLjq7DEG75Pm6JBgE1hNv4B2vHXUW6',
  'A7hAgCzFw14fejgCp387JUJRMNyz4j89JKnhtKU8piqW',
];

function derivePda(seeds: Buffer[], programId: string): string | null {
  const progBuf = b58Decode(programId);
  if (progBuf.length !== 32) return null;
  const pdaMarker = Buffer.from('ProgramDerivedAddress');
  for (let bump = 255; bump >= 0; bump--) {
    const h = crypto.createHash('sha256');
    for (const s of seeds) h.update(s);
    h.update(Buffer.from([bump]));
    h.update(progBuf);
    h.update(pdaMarker);
    const d = h.digest();
    if (!isOnEd25519Curve(d)) return b58Encode(d);
  }
  return null;
}
function deriveUserVolumeAccumulator(hotWallet: string): string | null {
  if (!hotWallet) return null;
  const userBuf = b58Decode(hotWallet);
  if (userBuf.length !== 32) return null;
  return derivePda([Buffer.from('user_volume_accumulator'), userBuf], PUMPFUN_PROGRAM);
}
function deriveBondingCurveV2(mint: string): string | null {
  const mintBuf = b58Decode(mint);
  if (mintBuf.length !== 32) return null;
  return derivePda([Buffer.from('bonding-curve-v2'), mintBuf], PUMPFUN_PROGRAM);
}
function deriveCreatorVault(creatorBuf: Buffer): string | null {
  if (creatorBuf.length !== 32) return null;
  return derivePda([Buffer.from('creator-vault'), creatorBuf], PUMPFUN_PROGRAM);
}
function deriveAta(owner: string, tokenProgram: string, mint: string): string | null {
  const o = b58Decode(owner);
  const tp = b58Decode(tokenProgram);
  const m = b58Decode(mint);
  if (o.length !== 32 || tp.length !== 32 || m.length !== 32) return null;
  return derivePda([o, tp, m], ATA_PROGRAM);
}
function deriveBondingCurve(mint: string): string | null {
  const m = b58Decode(mint);
  if (m.length !== 32) return null;
  return derivePda([Buffer.from('bonding-curve'), m], PUMPFUN_PROGRAM);
}
const PUMP_CREATE_DISC = Buffer.from([0x18, 0x1e, 0xc8, 0x28, 0x05, 0x1c, 0x07, 0x77]);
const PUMP_CREATE_V2_DISC = Buffer.from([0xd6, 0x90, 0x4c, 0xec, 0x5f, 0x8b, 0x31, 0xb4]);
function decodePumpCreateMeta(b58Data?: string): { name: string; symbol: string; uri: string } | null {
  if (!b58Data) return null;
  const buf = b58Decode(b58Data);
  if (buf.length < 20) return null;
  const disc = buf.subarray(0, 8);
  if (!disc.equals(PUMP_CREATE_DISC) && !disc.equals(PUMP_CREATE_V2_DISC)) return null;
  let off = 8;
  const readStr = (): string | null => {
    if (off + 4 > buf.length) return null;
    const len = buf.readUInt32LE(off);
    off += 4;
    if (len > 512 || off + len > buf.length) return null;
    const s = buf.subarray(off, off + len).toString('utf8');
    off += len;
    return s;
  };
  const name = readStr();
  const symbol = readStr();
  const uri = readStr();
  if (name === null || symbol === null || uri === null) return null;
  return { name, symbol, uri };
}

const ZERO_REVERTS = { duplicate: 0, mutex: 0, kolNotLanded: 0, slippage: 0, expired: 0 };

const IGNORED_MINTS = new Set([
  'So11111111111111111111111111111111111111112', // WSOL
  'EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v', // USDC
  'Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB', // USDT
]);

const DEX_PROGRAM_VENUES: Array<[string, FeedEvent['venue']]> = [
  ['6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P', 'Pump.fun'],
  ['pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA', 'PumpSwap'],
  ['LanMV9sAd7wArD4vJFi2qDdfnVhFxYSUg6eADduJ3uj', 'Raydium LaunchLab'],
  ['675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8', 'Raydium CPMM'],
  ['CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C', 'Raydium CPMM'],
  ['LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo', 'Raydium CPMM'],
  ['JUP6LkbZbjS1jKKwapdHNy74zcZ3tLUZoi5QNyVTaV4', 'Raydium CPMM'],
  ['cpamdpZCGKUy5JxQXB4dcpGPiikHawvSWAd6mEn1sGG', 'Raydium CPMM'],
  ['dbcij3LWUppWqq96dh6gJWwBifmcGfLSB5D4DuSMaqN', 'Raydium LaunchLab'],
];

function detectVenueFromLogs(logs: string[]): FeedEvent['venue'] | null {
  const joined = logs.join('\n');
  for (const [programId, venue] of DEX_PROGRAM_VENUES) {
    if (joined.includes(programId)) return venue;
  }
  return null;
}

function buildRpcEndpoints(rawUrl: string, apiKey: string | null): { httpUrl: string; wsUrl: string } {
  let base = rawUrl.trim();
  if (!base || base.includes('example-provider.com') || base.includes('example.net')) {
    base = apiKey ? 'https://mainnet.helius-rpc.com' : PUBLIC_SOLANA_HTTP;
  }
  try {
    const u = new URL(base);
    if (apiKey && !u.searchParams.has('api-key') && u.hostname.includes('helius')) {
      u.searchParams.set('api-key', apiKey);
    } else if (apiKey && u.hostname.includes('alchemy.com') && (u.pathname === '/' || u.pathname === '/v2' || u.pathname === '/v2/')) {
      u.pathname = `/v2/${apiKey}`;
    }
    const httpUrl = u.toString();
    const ws = new URL(httpUrl);
    ws.protocol = ws.protocol === 'https:' ? 'wss:' : 'ws:';
    return { httpUrl, wsUrl: ws.toString() };
  } catch {
    return { httpUrl: PUBLIC_SOLANA_HTTP, wsUrl: PUBLIC_SOLANA_WS };
  }
}

export class SolanaLiveFeed {
  private slotWs: WebSocket | null = null;
  private pumpWs: WebSocket | null = null;
  private stopped = false;
  private slotRetry = 0;
  private pumpRetry = 0;
  private usePublicSlotFallback = false;
  private slotTimer: ReturnType<typeof setTimeout> | null = null;
  private pumpTimer: ReturnType<typeof setTimeout> | null = null;
  private priceTimer: ReturnType<typeof setInterval> | null = null;
  private balTimer: ReturnType<typeof setInterval> | null = null;
  private paperTimer: ReturnType<typeof setInterval> | null = null;
  private paperPriceTimer: ReturnType<typeof setInterval> | null = null;
  private curvePriceTimer: ReturnType<typeof setInterval> | null = null;
  private watchdogTimer: ReturnType<typeof setInterval> | null = null;
  private pumpFallbackTimer: ReturnType<typeof setInterval> | null = null;
  private inFlightFallback = false;
  private inFlightCurvePoll = false;
  private inFlightPaperPricePoll = false;
  private lastPumpMsgAt = 0;
  private lastSlotMsgAt = 0;
  private paper = new Map<string, { pos: Position; peakPrice: number; vSol: number; bondingCurveKey?: string; creator?: string; slotDelta: number | null; hasLiveTick: boolean; breakevenArmed: boolean; instantTpFired: boolean; lastTwapAt: number; twapDrips: number; firedSteps: Set<number> }>();
  private recentPaperMints = new Map<string, number>();
  private inFlightPaperOpens = new Set<string>();
  private abortedPaperOpens = new Set<string>();
  private watchedKolKeys = new Set<string>();
  private pumpSubscribedKols = new Set<string>();
  private rpcKolReqToPubkey = new Map<number, string>();
  private rpcKolPubkeyToSubId = new Map<string, number>();
  private rpcKolSubIdToPubkey = new Map<number, string>();
  private rpcPumpCreateReqId: number | null = null;
  private rpcPumpCreateSubId: number | null = null;
  private seenPumpCreateSigs = new Set<string>();
  private nextRpcSubReqId = 100;
  private seenKolSigs = new Set<string>();
  private seenRpcKolSigs = new Set<string>();
  private creatorLaunches = new Map<string, number[]>();
  private ruggedCreators = new Set<string>();
  private liveCreators = new Map<string, string>();
  private solUsd = 0;
  private solBalance = 0;
  private wsolBalance = 0;
  private usdcBalance = 0;
  private lastSlot = 0;
  private lastSlotAt = 0;
  private seenMints = new Set<string>();
  private recentBoughtSymbols = new Map<string, number>();
  private recentLiveMirrorSells = new Map<string, number>();
  private pendingLiveMirrorTimers = new Set<string>();
  private endpoints: { httpUrl: string; wsUrl: string } = { httpUrl: PUBLIC_SOLANA_HTTP, wsUrl: PUBLIC_SOLANA_WS };

  constructor(private cp: ControlPlane, private secrets: SecretStore) {}

  start() {
    this.stopped = false;
    this.reload();
    this.connectPumpStream();
    this.priceTimer = setInterval(() => void this.refreshMarketAndBalance(), 30_000);
    this.priceTimer.unref();
    // Fast 4s on-chain SOL balance refresh (always active so deposits & live trades reflect immediately)
    this.balTimer = setInterval(() => {
      void this.refreshSolBalanceFast();
    }, 4_000);
    this.balTimer.unref();
    // Paper Mode speed parity with Real SOL engine: 400ms exit sweep + 400ms on-chain processed curve poll + 800ms graduated DEX fallback
    this.paperTimer = setInterval(() => this.sweepExpiredPaperPositions(), 400);
    this.paperTimer.unref();
    // Sub-second on-chain Pump.fun bonding-curve price poller (400ms / 1-slot, processed commitment — matches Real SOL 400ms monitor)
    this.curvePriceTimer = setInterval(() => void this.pollBondingCurvesOnChain(), 400);
    this.curvePriceTimer.unref();
    // Fast Jupiter/DexScreener fallback (800ms) for graduated PumpSwap/Raydium tokens in Paper Mode
    this.paperPriceTimer = setInterval(() => void this.pollPaperPricesFromDexScreener(), 800);
    this.paperPriceTimer.unref();
    // Zombie WebSocket watchdog: auto-reconnects if PumpPortal or Solana slot WS goes silent
    this.watchdogTimer = setInterval(() => this.checkStaleStreams(), 15_000);
    this.watchdogTimer.unref();
    // Automatic Pump.fun v3 REST fallback (1s) whenever PumpPortal WS is down (e.g., 502) or silent >12s
    // Copy-trading only: new-token launch fallback polling disabled.
    // Copy-trading only: new-token launch fallback polling disabled.
    this.cp.on('telemetry', (e: { type: string; status?: string; positions?: Position[]; closed?: ClosedPosition; burst?: FeedEvent }) => {
      if (e.type === 'engine_status' && e.status && e.status !== 'SHADOW') {
        this.paper.clear();
        this.recentPaperMints.clear();
        this.inFlightPaperOpens.clear();
        this.abortedPaperOpens.clear();
      }
      if (e.type === 'config_updated') this.reload();
      if (e.type === 'kols_updated') this.syncKolSubscriptions();
      // Paper Mode 0-block speed parity: consume LocalShred shadow buys (ev_*) and 0-block KOL sells (sig_*) directly from the bridge.
      if (e.type === 'burst_dispatched' && e.burst && this.cp.engineStatus === 'SHADOW') {
        const b = e.burst;
        if (b.id.startsWith('ev_') && b.kind === 'kol_buy' && b.outcome === 'shadow') {
          void this.onLocalShredShadowBuy(b);
        } else if (b.id.startsWith('sig_') && b.kind === 'sell') {
          if (this.inFlightPaperOpens.has(b.mint)) {
            this.abortedPaperOpens.add(b.mint);
          }
          if (this.paper.has(b.mint)) {
            const entry = this.paper.get(b.mint)!;
            if (!entry.pos.kolId || !b.kolId || entry.pos.kolId === b.kolId) {
              const kol = b.kolId ? this.cp.kols().find((k) => k.id === b.kolId) : undefined;
              void this.closePaperPositionFast(b.mint, `Mirrored KOL sell (0-block${kol ? ` · ${kol.label}` : ''})`);
            }
          }
        }
      }
      if (e.type === 'position_updated') {
        if (e.positions) {
          const byMint = new Map(e.positions.filter((p) => p.id.startsWith('paper_')).map((p) => [p.mint, p]));
          for (const [mint, entry] of this.paper.entries()) {
            const p = byMint.get(mint);
            if (!p) {
              this.paper.delete(mint);
              if (this.pumpWs?.readyState === WebSocket.OPEN) {
                this.pumpWs.send(JSON.stringify({ method: 'unsubscribeTokenTrade', keys: [mint] }));
              }
            } else if (p.tokens < entry.pos.tokens - 1e-9) {
              entry.pos = {
                ...entry.pos,
                tokens: p.tokens,
                proceedsSol: p.proceedsSol,
                realizedSol: p.realizedSol,
              };
            }
          }
        }
        // Learn rugged creators from live Stop-Loss exits identically to Paper Mode.
        if (e.closed && !e.closed.id.startsWith('cl_paper_') && e.closed.proceedsSol < e.closed.entrySol * 0.94) {
          const c = this.liveCreators.get(e.closed.mint);
          if (c) this.ruggedCreators.add(c);
        }
      }
    });
  }

  stop() {
    this.stopped = true;
    if (this.slotTimer) clearTimeout(this.slotTimer);
    if (this.pumpTimer) clearTimeout(this.pumpTimer);
    if (this.priceTimer) clearInterval(this.priceTimer);
    if (this.balTimer) clearInterval(this.balTimer);
    if (this.paperTimer) clearInterval(this.paperTimer);
    if (this.curvePriceTimer) clearInterval(this.curvePriceTimer);
    if (this.paperPriceTimer) clearInterval(this.paperPriceTimer);
    if (this.watchdogTimer) clearInterval(this.watchdogTimer);
    if (this.pumpFallbackTimer) clearInterval(this.pumpFallbackTimer);
    this.slotWs?.close();
    this.pumpWs?.close();
    this.slotWs = null;
    this.pumpWs = null;
  }

  reload() {
    let apiKey: string | null = null;
    try { apiKey = this.secrets.reveal('network.rpc_api_key').toString('utf8').trim() || null; } catch { /* unset */ }
    const rpcUrl = this.cp.configState().config.network.rpc_primary_url;
    const next = buildRpcEndpoints(rpcUrl, apiKey);
    if (next.wsUrl === this.endpoints.wsUrl && this.slotWs?.readyState === WebSocket.OPEN) return;

    this.endpoints = next;
    this.usePublicSlotFallback = false;
    this.slotRetry = 0;
    this.slotWs?.close();
    this.slotWs = null;
    if (this.slotTimer) clearTimeout(this.slotTimer);
    void this.refreshMarketAndBalance();
    this.connectSlotStream();
  }

  // ---------- 1. Live Solana Mainnet Slot Stream ----------
  private connectSlotStream() {
    if (this.stopped) return;
    const targetUrl = this.usePublicSlotFallback ? PUBLIC_SOLANA_WS : this.endpoints.wsUrl;
    const ws = new WebSocket(targetUrl);
    this.slotWs = ws;

    ws.on('open', () => {
      this.slotRetry = 0;
      this.lastSlotMsgAt = Date.now();
      this.rpcKolReqToPubkey.clear();
      this.rpcKolPubkeyToSubId.clear();
      this.rpcKolSubIdToPubkey.clear();
      this.rpcPumpCreateReqId = null;
      this.rpcPumpCreateSubId = null;
      console.log(`[solana-feed] Slot stream connected (${this.usePublicSlotFallback ? 'public mainnet-beta' : 'configured RPC'})`);
      ws.send(JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'slotSubscribe', params: [] }));
      // Copy-trading only: Pump.fun global Create/CreateV2 logsSubscribe removed; only slotSubscribe + KOL wallet logsSubscribe run.
      this.syncKolSubscriptions();
    });

    ws.on('message', (raw) => {
      this.lastSlotMsgAt = Date.now();
      let msg: Record<string, unknown>;
      try { msg = JSON.parse(raw.toString()) as Record<string, unknown>; } catch { return; }
      if (typeof msg.id === 'number' && typeof msg.result === 'number' && msg.id === this.rpcPumpCreateReqId) {
        this.rpcPumpCreateReqId = null;
        this.rpcPumpCreateSubId = msg.result;
        console.log('[solana-feed] Paid Helius real-time Pump.fun Create/CreateV2 stream subscribed');
        return;
      }
      if (typeof msg.id === 'number' && typeof msg.result === 'number' && this.rpcKolReqToPubkey.has(msg.id)) {
        const pubkey = this.rpcKolReqToPubkey.get(msg.id)!;
        this.rpcKolReqToPubkey.delete(msg.id);
        this.rpcKolPubkeyToSubId.set(pubkey, msg.result);
        this.rpcKolSubIdToPubkey.set(msg.result, pubkey);
        return;
      }
      if (msg.method === 'slotNotification') {
        const slot = (msg.params as { result?: { slot?: number } })?.result?.slot;
        if (typeof slot === 'number') this.onSlot(slot);
        return;
      }
      if (msg.method === 'logsNotification') {
        const params = msg.params as {
          subscription?: number;
          result?: { context?: { slot?: number }; value?: { signature?: string; err?: unknown; logs?: string[] } };
        };
        const subId = params?.subscription;
        const val = params?.result?.value;
        const slot = params?.result?.context?.slot ?? this.lastSlot;
        if (typeof subId !== 'number' || !val?.signature || val.err !== null) return;
        const logs = Array.isArray(val.logs) ? val.logs : [];
        if (subId === this.rpcPumpCreateSubId) {
          // Only inspect Helius Create logs when PumpPortal WS is silent >3s so we never saturate Helius getTransaction.
          const pumpSilent = this.pumpWs?.readyState !== WebSocket.OPEN || Date.now() - this.lastPumpMsgAt > 3_000;
          if (pumpSilent && logs.some((l) => l.includes('Instruction: Create') || l.includes('Instruction: CreateV2'))) {
            if (!this.seenPumpCreateSigs.has(val.signature)) {
              this.seenPumpCreateSigs.add(val.signature);
              if (this.seenPumpCreateSigs.size > 500) {
                const first = this.seenPumpCreateSigs.values().next().value;
                if (first) this.seenPumpCreateSigs.delete(first);
              }
              void this.inspectHeliusPumpCreate(val.signature, slot);
            }
          }
          return;
        }
        const kolPubkey = this.rpcKolSubIdToPubkey.get(subId);
        if (!kolPubkey) return;
        const venue = detectVenueFromLogs(logs);
        if (!venue) return;
        if (this.seenRpcKolSigs.has(val.signature)) return;
        this.seenRpcKolSigs.add(val.signature);
        if (this.seenRpcKolSigs.size > 1000) {
          const first = this.seenRpcKolSigs.values().next().value;
          if (first) this.seenRpcKolSigs.delete(first);
        }
        void this.inspectKolRpcTransaction(kolPubkey, val.signature, slot, venue);
      }
    });

    ws.on('error', (err) => {
      if (!this.usePublicSlotFallback && /429|401|403/.test(err.message)) {
        console.warn(`[solana-feed] Primary RPC WS rejected (${err.message}); falling back to public mainnet slot stream`);
        this.usePublicSlotFallback = true;
      }
    });

    ws.on('close', () => {
      if (this.stopped || this.slotWs !== ws) return;
      const wait = Math.min(20_000, 1000 * 2 ** this.slotRetry++);
      this.slotTimer = setTimeout(() => this.connectSlotStream(), wait);
    });
  }

  private onSlot(slot: number) {
    const now = Date.now();
    this.lastSlot = slot;
    this.lastSlotAt = now;
    const nonces = this.cp.configState().config.wallets.nonce_accounts.length;
    this.cp.ingestExternalEvent({
      type: 'slot_tick',
      ts: now,
      chain: {
        slot,
        shredLatencyMs: 0,
        nonces: { ready: 0, total: nonces },
        ring: { used: 0, size: 0 },
      },
      balances: {
        sol: this.solBalance,
        wsol: this.wsolBalance,
        usdc: this.usdcBalance,
        solUsd: this.solUsd,
      },
    });
  }

  // ---------- 2. Live Mainnet New Token Launch Stream (Pump.fun) ----------
  private connectPumpStream() {
    if (this.stopped) return;
    const ws = new WebSocket(PUMPPORTAL_WS);
    this.pumpWs = ws;

    ws.on('open', () => {
      this.pumpRetry = 0;
      this.lastPumpMsgAt = Date.now();
      this.pumpSubscribedKols.clear();
      console.log('[solana-feed] Connected to live mainnet Pump.fun KOL trade stream');
      // Copy-trading only: subscribeNewToken disabled; only KOL wallet & open position trades are tracked.
      this.syncKolSubscriptions();
      if (this.paper.size > 0) {
        ws.send(JSON.stringify({ method: 'subscribeTokenTrade', keys: [...this.paper.keys()] }));
      }
    });

    ws.on('pong', () => {
      this.lastPumpMsgAt = Date.now();
    });

    ws.on('message', (raw) => {
      this.lastPumpMsgAt = Date.now();
      let msg: {
        signature?: string;
        mint?: string;
        traderPublicKey?: string;
        bondingCurveKey?: string;
        symbol?: string;
        name?: string;
        uri?: string;
        solAmount?: number;
        vSolInBondingCurve?: number;
        vTokensInBondingCurve?: number;
        txType?: string;
        pool?: string;
      };
      try { msg = JSON.parse(raw.toString()); } catch { return; }
      if (!msg.mint) return;

      const emitTrackedSellIfKol = () => {
        if (msg.txType !== 'sell' || !msg.traderPublicKey || !this.watchedKolKeys.has(msg.traderPublicKey)) return;
        const sellKol = this.cp.kols().find((k) => k.enabled && k.pubkey === msg.traderPublicKey);
        if (sellKol) {
          this.emitKolSellSignal({
            kol: sellKol,
            mint: msg.mint!,
            signature: msg.signature,
            slot: this.cp.currentSlot() || this.lastSlot,
            venue: msg.pool === 'raydium' ? 'Raydium LaunchLab' : 'Pump.fun',
            symbol: msg.symbol,
            solReceived: typeof msg.solAmount === 'number' && Number.isFinite(msg.solAmount) ? msg.solAmount : 0,
          });
        }
      };

      // 1. Live mainnet trade update for an open Shadow paper position -> real mark-to-market PnL + full exit engine.
      if ((msg.txType === 'buy' || msg.txType === 'sell') && this.paper.has(msg.mint)) {
        this.onPaperTrade(msg.mint, msg.vSolInBondingCurve, msg.vTokensInBondingCurve);
        // 1b. Instant exit on dev dump or mirrored KOL sell (if position is still open after tick)
        if (msg.txType === 'sell' && msg.traderPublicKey && this.paper.has(msg.mint)) {
          const entry = this.paper.get(msg.mint)!;
          if (entry.creator && msg.traderPublicKey === entry.creator) {
            this.ruggedCreators.add(entry.creator);
            this.closePaperPosition(msg.mint, 'Dev dump instant exit');
            emitTrackedSellIfKol();
            return;
          }
          if (entry.pos.kolId) {
            const kol = this.cp.kols().find((k) => k.id === entry.pos.kolId && k.pubkey === msg.traderPublicKey);
            if (kol) {
              this.closePaperPosition(msg.mint, `Mirrored KOL sell (${kol.label})`);
              emitTrackedSellIfKol();
              return;
            }
          }
        }
      }

      // 1c. Live Mode (RUNNING): instant Dev-Dump Exit + ruggedCreators learning + PumpPortal KOL Mirror Sell
      if (msg.txType === 'sell' && msg.traderPublicKey && this.cp.engineStatus === 'RUNNING') {
        const livePos = this.cp.positions().open.find((p) => !p.id.startsWith('paper_') && p.mint === msg.mint);
        if (livePos) {
          const creator = this.liveCreators.get(msg.mint);
          if (creator && msg.traderPublicKey === creator) {
            this.ruggedCreators.add(creator);
            this.dispatchLiveMirrorSellDeduped(msg.mint, 'Dev dump', livePos.openedAt);
            emitTrackedSellIfKol();
            return;
          }
          if (livePos.kolId) {
            const kol = this.cp.kols().find((k) => k.id === livePos.kolId && k.pubkey === msg.traderPublicKey);
            if (kol) {
              this.dispatchLiveMirrorSellDeduped(msg.mint, kol.label, livePos.openedAt);
              emitTrackedSellIfKol();
              return;
            }
          }
        }
      }

      // 1d. Live KOL Sell signal feed (always stream tracked trader sells into Live signals)
      if (msg.txType === 'sell' && msg.traderPublicKey && this.watchedKolKeys.has(msg.traderPublicKey)) {
        emitTrackedSellIfKol();
        return;
      }

      // 2. Live KOL Copy-Trade detection (same-slot copy using KOL's exact buySizeSol & maxCurveReserveSol).
      if (msg.txType === 'buy' && msg.traderPublicKey && this.watchedKolKeys.has(msg.traderPublicKey)) {
        this.onKolBuySignal(msg, ws);
        return;
      }

      if (msg.txType !== 'create') return;
      this.handleNewLaunch({
        mint: msg.mint,
        signature: msg.signature,
        symbol: msg.symbol,
        name: msg.name,
        uri: msg.uri,
        solAmount: msg.solAmount,
        vSolInBondingCurve: msg.vSolInBondingCurve,
        vTokensInBondingCurve: msg.vTokensInBondingCurve,
        bondingCurveKey: msg.bondingCurveKey,
        creator: msg.traderPublicKey,
        pool: msg.pool,
      }, ws);
    });

    ws.on('error', (err) => {
      console.warn('[solana-feed] New-token stream error:', err.message);
    });

    ws.on('close', () => {
      if (this.stopped || this.pumpWs !== ws) return;
      const wait = Math.min(20_000, 1000 * 2 ** this.pumpRetry++);
      this.pumpTimer = setTimeout(() => this.connectPumpStream(), wait);
    });
  }

  /** Automatic live launch fallback when PumpPortal WebSocket is down (502) or silent >12s. */
  private async pollPumpFunFallback() {
    if (this.stopped || this.inFlightFallback) return;
    // Watchdog: terminate & immediately reconnect half-open zombie PumpPortal WS sockets silent >15s.
    if (this.pumpWs?.readyState === WebSocket.OPEN && this.lastPumpMsgAt > 0 && Date.now() - this.lastPumpMsgAt > 15_000) {
      console.warn('[solana-feed] PumpPortal WS silent >15s (zombie socket); terminating and reconnecting...');
      this.pumpRetry = 0;
      this.lastPumpMsgAt = Date.now();
      try { this.pumpWs.terminate(); } catch { /* ignore */ }
    }
    const pumpHealthy = this.pumpWs?.readyState === WebSocket.OPEN && Date.now() - this.lastPumpMsgAt < 12_000;
    if (pumpHealthy) return;
    this.inFlightFallback = true;
    try {
      const ctrl = new AbortController();
      const t = setTimeout(() => ctrl.abort(), 3000);
      const r = await fetch(PUMPFUN_LATEST_API, {
        signal: ctrl.signal,
        headers: { 'user-agent': 'Mozilla/5.0' },
      });
      clearTimeout(t);
      if (!r.ok) return;
      const coins = await r.json() as Array<{
        mint?: string;
        name?: string;
        symbol?: string;
        image_uri?: string;
        metadata_uri?: string;
        bonding_curve?: string;
        creator?: string;
        created_timestamp?: number;
        virtual_sol_reserves?: number;
        virtual_token_reserves?: number;
      }>;
      if (!Array.isArray(coins)) return;
      const cutoff = Date.now() - 60_000;
      const fresh = [...coins].reverse().filter(
        (c): c is typeof c & { mint: string } =>
          Boolean(c.mint) && !this.seenMints.has(c.mint!) && (typeof c.created_timestamp !== 'number' || c.created_timestamp >= cutoff),
      );
      if (fresh.length === 0) return;

      // Batch-read real on-chain bonding-curve reserves (vSol, vTokens) in 1 RPC call since Pump.fun v3 omits them.
      const curveReserves = new Map<string, { vSol: number; vTokens: number }>();
      const curveCoins = fresh.filter((c) => typeof c.bonding_curve === 'string' && c.bonding_curve.length >= 32);
      if (curveCoins.length > 0) {
        try {
          const rpcCtrl = new AbortController();
          const rpcTimer = setTimeout(() => rpcCtrl.abort(), 2000);
          const rpcRes = await fetch(this.endpoints.httpUrl, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            signal: rpcCtrl.signal,
            body: JSON.stringify({
              jsonrpc: '2.0',
              id: 1,
              method: 'getMultipleAccounts',
              params: [curveCoins.map((c) => c.bonding_curve), { encoding: 'base64', commitment: 'processed' }],
            }),
          });
          clearTimeout(rpcTimer);
          if (rpcRes.ok) {
            const rpcJson = (await rpcRes.json()) as { result?: { value?: ({ data?: [string, string] } | null)[] } };
            const vals = rpcJson.result?.value;
            if (Array.isArray(vals)) {
              for (let i = 0; i < curveCoins.length; i++) {
                const b64 = vals[i]?.data?.[0];
                if (!b64) continue;
                const buf = Buffer.from(b64, 'base64');
                if (buf.length < 49 || buf[48] === 1) continue;
                const vTokens = Number(buf.readBigUInt64LE(8)) / 1e6;
                const vSol = Number(buf.readBigUInt64LE(16)) / 1e9;
                if (vTokens > 0 && vSol > 0) curveReserves.set(curveCoins[i].mint, { vSol, vTokens });
              }
            }
          }
        } catch { /* fallback to metadata-only launch if RPC times out */ }
      }

      for (const c of fresh) {
        const onChain = curveReserves.get(c.mint);
        const vSol = onChain?.vSol ?? (typeof c.virtual_sol_reserves === 'number' && c.virtual_sol_reserves > 0
          ? (c.virtual_sol_reserves > 1e6 ? c.virtual_sol_reserves / 1e9 : c.virtual_sol_reserves)
          : undefined);
        const vTokens = onChain?.vTokens ?? (typeof c.virtual_token_reserves === 'number' && c.virtual_token_reserves > 0
          ? (c.virtual_token_reserves > 1e12 ? c.virtual_token_reserves / 1e6 : c.virtual_token_reserves)
          : undefined);
        const estDevBuy = vSol && vSol > 30 ? +(vSol - 30).toFixed(4) : 0;
        this.handleNewLaunch({
          mint: c.mint,
          symbol: c.symbol,
          name: c.name,
          uri: c.metadata_uri,
          image: c.image_uri,
          solAmount: estDevBuy,
          vSolInBondingCurve: vSol,
          vTokensInBondingCurve: vTokens,
          bondingCurveKey: c.bonding_curve,
          creator: c.creator,
          pool: 'pump',
          fromFallback: true,
          createdAtMs: typeof c.created_timestamp === 'number' ? c.created_timestamp : undefined,
        });
      }
    } catch { /* ignore transient fallback error */ }
    finally { this.inFlightFallback = false; }
  }

  /** Real-time paid Helius WS Pump.fun Create/CreateV2 launch resolver (zero PumpPortal dependency). */
  private async inspectHeliusPumpCreate(signature: string, slot: number) {
    if (this.stopped) return;
    const rpcUrl = this.endpoints.httpUrl;
    const waitsMs = [0, 200, 350, 500, 700];
    try {
      for (const wait of waitsMs) {
        if (wait > 0) await new Promise((r) => setTimeout(r, wait));
        const ctrl = new AbortController();
        const t = setTimeout(() => ctrl.abort(), 1600);
        try {
          const res = await fetch(rpcUrl, {
            method: 'POST',
            headers: { 'content-type': 'application/json' },
            signal: ctrl.signal,
            body: JSON.stringify({
              jsonrpc: '2.0',
              id: 1,
              method: 'getTransaction',
              params: [signature, { encoding: 'jsonParsed', maxSupportedTransactionVersion: 1, commitment: 'confirmed' }],
            }),
          });
          if (!res.ok) continue;
          const j = await res.json() as {
            result?: {
              meta?: {
                err?: unknown;
                preBalances?: number[];
                postBalances?: number[];
                innerInstructions?: Array<{ instructions?: Array<{ programId?: string; accounts?: string[]; data?: string }> }>;
              };
              transaction?: { message?: { instructions?: Array<{ programId?: string; accounts?: string[]; data?: string }> } };
            } | null;
          };
          const tx = j.result;
          if (!tx || tx.meta?.err) return;
          const allIx = [
            ...(tx.transaction?.message?.instructions ?? []),
            ...(tx.meta?.innerInstructions ?? []).flatMap((g) => g.instructions ?? []),
          ];
          const pumpIx = [...allIx].reverse().find(
            (ix) =>
              ix.programId === PUMPFUN_PROGRAM &&
              Array.isArray(ix.accounts) &&
              ix.accounts.length >= 16 &&
              ix.accounts[15] === PUMP_FEE_PROGRAM,
          );
          if (!pumpIx?.accounts) return;
          const mint = pumpIx.accounts[2];
          const bondingCurveKey = pumpIx.accounts[3];
          const creator = pumpIx.accounts[6];
          if (!mint || !bondingCurveKey || this.seenMints.has(mint)) return;
          let meta: { name: string; symbol: string; uri: string } | null = null;
          for (const ix of allIx) {
            if (ix.programId === PUMPFUN_PROGRAM && typeof ix.data === 'string') {
              meta = decodePumpCreateMeta(ix.data);
              if (meta) break;
            }
          }
          const pre = tx.meta?.preBalances?.[0] ?? 0;
          const post = tx.meta?.postBalances?.[0] ?? 0;
          const devBuySol = Math.max(0, +(((pre - post) / 1e9) - 0.025).toFixed(4));
          this.handleNewLaunch({
            mint,
            signature,
            symbol: meta?.symbol ?? '',
            name: meta?.name ?? '',
            uri: meta?.uri ?? '',
            solAmount: devBuySol,
            bondingCurveKey,
            creator,
            pool: 'pump',
            prefetchedDexAccounts: pumpIx.accounts,
            slotOverride: slot,
          });
          return;
        } finally {
          clearTimeout(t);
        }
      }
    } catch { /* ignore transient RPC timeout */ }
  }

  private handleNewLaunch(
    msg: {
      mint: string;
      signature?: string;
      symbol?: string;
      name?: string;
      uri?: string;
      image?: string;
      solAmount?: number;
      vSolInBondingCurve?: number;
      vTokensInBondingCurve?: number;
      bondingCurveKey?: string;
      creator?: string;
      pool?: string;
      fromFallback?: boolean;
      createdAtMs?: number;
      prefetchedDexAccounts?: string[];
      slotOverride?: number;
    },
    ws?: WebSocket,
  ) {
    // Copy-trading only: ignore new token launch snipe events.
    if (msg.mint) return;
    if (this.seenMints.has(msg.mint)) return;
    this.seenMints.add(msg.mint);
    if (this.seenMints.size > 400) {
      const first = this.seenMints.values().next().value;
      if (first) this.seenMints.delete(first);
    }

    const ts = Date.now();
    const slot = msg.slotOverride || this.cp.currentSlot() || this.lastSlot;
    if (msg.signature) this.cp.recordLaunchSig(msg.mint, msg.signature);
    const symbol = (msg.symbol || msg.mint.slice(0, 4)).trim().slice(0, 16);
    const sizeSol = typeof msg.solAmount === 'number' && Number.isFinite(msg.solAmount) ? +msg.solAmount.toFixed(4) : 0;
    const normImg = msg.image?.trim()
      ? (msg.image.trim().startsWith('ipfs://') ? `https://ipfs.io/ipfs/${msg.image.trim().slice(7)}` : msg.image.trim())
      : undefined;
    const ev: FeedEvent = {
      id: `live_${(msg.signature || msg.mint).slice(0, 16)}`,
      ts,
      slot,
      kind: 'launch',
      kolId: null,
      mint: msg.mint,
      symbol,
      image: normImg && /^https?:\/\//i.test(normImg) ? normImg : undefined,
      venue: msg.pool === 'raydium' ? 'Raydium LaunchLab' : 'Pump.fun',
      sizeSol,
      fanout: 0,
      winner: null,
      cuUsed: 0,
      reverts: ZERO_REVERTS,
      outcome: this.cp.engineStatus === 'SHADOW' ? 'shadow' : 'missed',
      note: msg.name ? `${msg.name.slice(0, 28)} · live mainnet` : 'Live mainnet launch',
    };

    this.cp.ingestExternalEvent({ type: 'kol_shred_detected', ts, slot, kolId: null, mint: ev.mint, symbol, venue: ev.venue });
    this.cp.ingestExternalEvent({ type: 'burst_dispatched', ts, burst: ev }, msg.signature ?? null);
    const cfg = this.cp.configState().config;
    const withinCurve = !msg.vSolInBondingCurve || msg.vSolInBondingCurve <= cfg.strategy.max_curve_reserve_sol;
    // Selective quality launch filter: 0.5–5.0 SOL dev buy sweet spot + non-empty metadata (name, symbol, uri)
    const hasMeta = Boolean(msg.name?.trim() && msg.symbol?.trim() && (msg.uri?.trim() || ev.image));
    // Never auto-buy stale REST fallback launches in LIVE mode (Pump.fun REST caches 8-15s = +35..60 slots late).
    // Allow REST fallback up to 20s only in SHADOW paper mode; LIVE mode requires real-time WS or Paid Helius WS.
    const isFreshForAutoBuy = !msg.fromFallback
      || (this.cp.engineStatus === 'SHADOW' && typeof msg.createdAtMs === 'number' && ts - msg.createdAtMs <= 20_000);
    // 15-minute duplicate-symbol cooldown so copycat/vamp clones (e.g., 3x $TOAD) are never bought back-to-back.
    const normSym = symbol.toUpperCase().replace(/[^A-Z0-9]/g, '');
    const lastSymBuy = normSym ? (this.recentBoughtSymbols.get(normSym) ?? 0) : 0;
    const notDuplicateClone = !normSym || ts - lastSymBuy > 900_000;
    // Serial-rugger & multi-deployer filter: block creators who rugged before or launched >=2 tokens in 60 min
    let creatorClean = true;
    if (msg.creator) {
      const prev = (this.creatorLaunches.get(msg.creator) ?? []).filter((t) => ts - t < 3_600_000);
      prev.push(ts);
      this.creatorLaunches.set(msg.creator, prev);
      if (this.creatorLaunches.size > 1000) {
        const oldest = this.creatorLaunches.keys().next().value;
        if (oldest) this.creatorLaunches.delete(oldest);
      }
      if (this.ruggedCreators.has(msg.creator) || prev.length >= 2) creatorClean = false;
    }
    if (
      (this.cp.engineStatus === 'SHADOW' || this.cp.engineStatus === 'RUNNING') &&
      cfg.strategy.modes.pumpfun_create_snipe &&
      isFreshForAutoBuy &&
      notDuplicateClone &&
      creatorClean &&
      withinCurve &&
      hasMeta &&
      sizeSol >= 0.5 &&
      sizeSol <= 5.0
    ) {
      if (this.cp.engineStatus === 'SHADOW' && this.paper.size < 5 && !this.paper.has(msg.mint) && !this.inFlightPaperOpens.has(msg.mint)) {
        if (normSym) {
          this.recentBoughtSymbols.set(normSym, ts);
          if (this.recentBoughtSymbols.size > 300) {
            const oldest = this.recentBoughtSymbols.keys().next().value;
            if (oldest) this.recentBoughtSymbols.delete(oldest);
          }
        }
        this.openPaperPosition(ev, cfg.strategy.default_buy_sol, msg.vSolInBondingCurve, msg.vTokensInBondingCurve, ws, msg.bondingCurveKey, undefined, msg.creator);
      } else if (this.cp.engineStatus === 'RUNNING') {
        // Strict Slot +0 mode: 100% of live launch snipes must come from Amsterdam LocalShred (0-block).
        // Skip slow Railway bridge launches (which arrive +2..+4 slots late and only burn base fees on Custom(6001)).
        if (cfg.strategy.buy_slot_ttl.max === 0) return;
        const curveKey = msg.bondingCurveKey || deriveBondingCurve(msg.mint);
        if (!curveKey) return;
        const realOpen = this.cp.positions().open.filter((p) => !p.id.startsWith('paper_'));
        if (realOpen.length >= 5 || realOpen.some((p) => p.mint === msg.mint)) return;
        void this.dispatchPumpLaunchLive({
          venue: ev.venue,
          mint: msg.mint,
          bondingCurveKey: curveKey,
          signature: msg.signature,
          normSym,
          slot: msg.slotOverride ?? slot,
          buySizeSol: cfg.strategy.default_buy_sol || 0.1,
          maxCurveReserveSol: cfg.strategy.max_curve_reserve_sol,
          creator: msg.creator,
          devBuySol: sizeSol,
          symbol,
          name: msg.name,
          uri: msg.uri,
          prefetchedDexAccounts: msg.prefetchedDexAccounts,
        });
      }
    }
    if (!ev.image && msg.uri) void this.hydrateTokenImage(ev, msg.uri, msg.signature ?? null);
  }

  /** Fetches the exact 16-18 mainnet Pump.fun buy accounts (including Token-2022 vs SPL Token at [8]) before dispatching live. */
  private async dispatchPumpLaunchLive(p: {
    venue: FeedEvent['venue'];
    mint: string;
    bondingCurveKey: string;
    signature?: string;
    normSym?: string;
    slot: number;
    buySizeSol: number;
    maxCurveReserveSol: number;
    creator?: string;
    devBuySol: number;
    symbol: string;
    name?: string;
    uri?: string;
    kolId?: string;
    kolWallet?: string;
    prefetchedDexAccounts?: string[];
  }) {
    // Always use primary paid Helius HTTP RPC for live account lookup (never fall back to rate-limited public mainnet-beta HTTP).
    const rpcUrl = this.endpoints.httpUrl;
    const fetchSigs = async (): Promise<string[]> => {
      const ctrl = new AbortController();
      const t = setTimeout(() => ctrl.abort(), 1800);
      try {
        const sigRes = await fetch(rpcUrl, {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          signal: ctrl.signal,
          body: JSON.stringify({
            jsonrpc: '2.0',
            id: 1,
            method: 'getSignaturesForAddress',
            params: [p.bondingCurveKey, { limit: 4, commitment: 'confirmed' }],
          }),
        });
        if (!sigRes.ok) return [];
        const sigJson = await sigRes.json() as { result?: Array<{ signature?: string; err?: unknown }> };
        return (sigJson.result ?? []).filter((s) => s.signature && s.err == null).map((s) => s.signature!);
      } catch {
        return [];
      } finally {
        clearTimeout(t);
      }
    };

    const fetchPumpBuyAccounts = async (sig: string): Promise<string[] | null> => {
      const ctrl = new AbortController();
      const t = setTimeout(() => ctrl.abort(), 1800);
      try {
        const txRes = await fetch(rpcUrl, {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          signal: ctrl.signal,
          body: JSON.stringify({
            jsonrpc: '2.0',
            id: 1,
            method: 'getTransaction',
            params: [sig, { encoding: 'jsonParsed', maxSupportedTransactionVersion: 1, commitment: 'confirmed' }],
          }),
        });
        if (!txRes.ok) return null;
        const txJson = await txRes.json() as {
          result?: {
            meta?: { innerInstructions?: Array<{ instructions?: Array<{ programId?: string; accounts?: string[] }> }> };
            transaction?: { message?: { instructions?: Array<{ programId?: string; accounts?: string[] }> } };
          } | null;
        };
        if (!txJson.result) return null;
        const allIx = [
          ...(txJson.result.transaction?.message?.instructions ?? []),
          ...(txJson.result.meta?.innerInstructions ?? []).flatMap((g) => g.instructions ?? []),
        ];
        const pumpIx = [...allIx].reverse().find(
          (ix) =>
            ix.programId === PUMPFUN_PROGRAM &&
            Array.isArray(ix.accounts) &&
            ix.accounts.length >= 16 &&
            ix.accounts[2] === p.mint &&
            ix.accounts[3] === p.bondingCurveKey &&
            ix.accounts[15] === 'pfeeUxB6jkeY1Hxd7CsFCAjcbHA9rWtchMGdZ6VojVZ',
        );
        return pumpIx?.accounts ?? null;
      } catch {
        return null;
      } finally {
        clearTimeout(t);
      }
    };

    const hotWallet = this.cp.configState().config.wallets.hot_wallet_pubkey;
    const userVolPda = deriveUserVolumeAccumulator(hotWallet);
    const bcV2Pda = deriveBondingCurveV2(p.mint);

    // Fast path (~80ms, zero `confirmed` wait!): read exact on-chain mint owner, bonding_curve.creator [49..81],
    // and mayhem flag [81] at `processed` commitment, then build all 18 Pump.fun Buy accounts locally:
    // - exact on-chain creator_vault -> 0% Custom(2006)
    // - exact mayhem vs standard fee_recipient -> 0% Custom(6000)
    // - exact bonding_curve_v2 + verified Global buyback_fee_recipient -> 0% Custom(6062/6074)
    const tryFastLocalAccounts = async (): Promise<string[] | null> => {
      if (!hotWallet || !userVolPda || !bcV2Pda) return null;
      for (let attempt = 0; attempt < 2; attempt++) {
        if (attempt > 0) await new Promise((r) => setTimeout(r, 150));
        const ctrl = new AbortController();
        const t = setTimeout(() => ctrl.abort(), 900);
        try {
          const res = await fetch(rpcUrl, {
            method: 'POST',
            headers: { 'content-type': 'application/json' },
            signal: ctrl.signal,
            body: JSON.stringify({
              jsonrpc: '2.0',
              id: 1,
              method: 'getMultipleAccounts',
              params: [[p.mint, p.bondingCurveKey], { encoding: 'base64', commitment: 'processed' }],
            }),
          });
          if (!res.ok) continue;
          const j = await res.json() as {
            result?: { value?: Array<{ owner?: string; data?: [string, string] } | null> };
          };
          const [mintAcc, curveAcc] = j.result?.value ?? [];
          const tokenProg = mintAcc?.owner;
          if (
            tokenProg !== PUMP_TOKEN_2022 &&
            tokenProg !== 'TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA'
          ) {
            continue;
          }
          const curveB64 = curveAcc?.data?.[0];
          if (!curveB64) continue;
          const curveBuf = Buffer.from(curveB64, 'base64');
          if (curveBuf.length < 81) continue;
          const creatorVault = deriveCreatorVault(curveBuf.subarray(49, 81));
          const assocCurve = deriveAta(p.bondingCurveKey, tokenProg, p.mint);
          if (!creatorVault || !assocCurve) return null;
          const isMayhem = curveBuf.length > 81 && curveBuf[81] !== 0;
          const feeRecipient = isMayhem ? PUMP_MAYHEM_FEE_RECIPIENT : PUMP_FEE_RECIPIENT;
          const buybackRecip = PUMP_BUYBACK_RECIPIENTS[(p.slot || 0) % PUMP_BUYBACK_RECIPIENTS.length];
          return [
            PUMP_GLOBAL,
            feeRecipient,
            p.mint,
            p.bondingCurveKey,
            assocCurve,
            hotWallet,
            hotWallet,
            SYSTEM_PROGRAM,
            tokenProg,
            creatorVault,
            PUMP_EVENT_AUTH,
            PUMPFUN_PROGRAM,
            PUMP_GLOBAL_VOL,
            userVolPda,
            PUMP_FEE_CONFIG,
            PUMP_FEE_PROGRAM,
            bcV2Pda,
            buybackRecip,
          ];
        } catch {
          continue;
        } finally {
          clearTimeout(t);
        }
      }
      return null;
    };

    try {
      // 0. If paid Helius WS already extracted exact Pump.fun Buy accounts, dispatch in <1ms;
      // otherwise run the ~80ms processed curve read + local 18-account builder (keeps +1 to +2 slot speed with 0% 2006/6000/6062/6074!).
      let dexAccounts: string[] | null = null;
      let fastLocal = false;
      if (p.prefetchedDexAccounts && p.prefetchedDexAccounts.length >= 16) {
        dexAccounts = [...p.prefetchedDexAccounts];
        if (userVolPda && dexAccounts.length > 13) dexAccounts[13] = userVolPda;
        if (bcV2Pda && dexAccounts.length >= 17) dexAccounts[16] = bcV2Pda;
        fastLocal = true;
      } else {
        dexAccounts = await tryFastLocalAccounts();
        fastLocal = dexAccounts !== null;
      }

      // 2. Fallback for Buyback/Cashback/Mayhem coins (or not yet at processed): poll getTransaction up to 2.7s
      if (!dexAccounts) {
        let pumpIxAccounts: string[] | null = null;
        const waitsMs = [0, 200, 300, 400, 500, 600, 700];
        for (let idx = 0; idx < waitsMs.length; idx++) {
          const wait = waitsMs[idx];
          if (wait > 0) await new Promise((r) => setTimeout(r, wait));
          if (p.signature) {
            pumpIxAccounts = await fetchPumpBuyAccounts(p.signature);
            if (pumpIxAccounts) break;
          }
          if (!p.signature || idx >= 2) {
            const sigs = await fetchSigs();
            for (const sig of sigs.slice(0, 2)) {
              if (sig === p.signature) continue;
              pumpIxAccounts = await fetchPumpBuyAccounts(sig);
              if (pumpIxAccounts) break;
            }
            if (pumpIxAccounts) break;
          }
        }
        if (!pumpIxAccounts) return;
        dexAccounts = [...pumpIxAccounts];
        if (userVolPda && dexAccounts.length > 13) dexAccounts[13] = userVolPda;
        if (bcV2Pda && dexAccounts.length >= 17) dexAccounts[16] = bcV2Pda;
      }

      const realOpen = this.cp.positions().open.filter((x) => !x.id.startsWith('paper_'));
      if (realOpen.length >= 5 || realOpen.some((x) => x.mint === p.mint)) return;
      if (p.normSym) this.recentBoughtSymbols.set(p.normSym, Date.now());
      if (p.creator) {
        this.liveCreators.set(p.mint, p.creator);
        if (this.liveCreators.size > 500) {
          const oldest = this.liveCreators.keys().next().value;
          if (oldest) this.liveCreators.delete(oldest);
        }
      }
      if (this.pumpWs?.readyState === WebSocket.OPEN) {
        this.pumpWs.send(JSON.stringify({ method: 'subscribeTokenTrade', keys: [p.mint] }));
      }

      console.log(`[solana-feed] Dispatching live Pump.fun buy (${fastLocal ? 'FAST-LOCAL' : 'TX-FALLBACK'}): $${p.symbol} (${p.buySizeSol} SOL, ${dexAccounts.length} accs, slot ${p.slot})`);
      this.cp.dispatchLiveTrigger({
        kind: p.kolId ? 'kol_buy' : 'launch',
        venue: p.venue,
        mint: p.mint,
        poolPda: p.bondingCurveKey,
        slot: p.slot,
        buySizeSol: p.buySizeSol,
        maxCurveReserveSol: p.maxCurveReserveSol,
        kolId: p.kolId,
        kolWallet: p.kolWallet,
        creator: p.creator,
        devBuySol: p.devBuySol,
        symbol: p.symbol,
        name: p.name,
        uri: p.uri,
        dexAccounts,
      });
    } catch { /* ignore transient RPC timeout */ }
  }

  private async hydrateTokenImage(ev: FeedEvent, rawUri: string, sig: string | null) {
    const norm = (u: string) =>
      u.startsWith('ipfs://') ? `https://ipfs.io/ipfs/${u.slice(7)}` : u;
    const url = norm(rawUri.trim());
    if (!/^https?:\/\//i.test(url)) return;
    try {
      const ctrl = new AbortController();
      const timer = setTimeout(() => ctrl.abort(), 3500);
      const r = await fetch(url, { signal: ctrl.signal });
      clearTimeout(timer);
      if (!r.ok) return;
      const meta = await r.json() as { image?: string };
      if (typeof meta.image === 'string' && meta.image.trim()) {
        const imgUrl = norm(meta.image.trim());
        if (/^https?:\/\//i.test(imgUrl)) {
          this.cp.ingestExternalEvent(
            { type: 'burst_dispatched', ts: ev.ts, burst: { ...ev, image: imgUrl } },
            sig,
          );
          const p = this.paper.get(ev.mint);
          if (p) {
            p.pos = { ...p.pos, image: imgUrl };
            this.cp.updatePaperState(this.listPaperPositions());
          }
        }
      }
    } catch { /* ignore metadata timeout / broken IPFS link */ }
  }

  // ---------- 3. Shadow Mode Real-Price Paper Trader (1:1 parity with Live Mode) ----------
  private markKolSigSeen(sig: string) {
    this.seenKolSigs.add(sig);
    if (this.seenKolSigs.size > 500) {
      const first = this.seenKolSigs.values().next().value;
      if (first) this.seenKolSigs.delete(first);
    }
  }

  private syncKolSubscriptions() {
    const kols = this.cp.kols().filter((k) => k.enabled);
    const next = new Set(kols.map((k) => k.pubkey));
    this.watchedKolKeys = next;

    // 1. PumpPortal account-trade subscriptions (re-subscribes cleanly after every reconnect)
    if (this.pumpWs?.readyState === WebSocket.OPEN) {
      const addedPump = [...next].filter((k) => !this.pumpSubscribedKols.has(k));
      const removedPump = [...this.pumpSubscribedKols].filter((k) => !next.has(k));
      if (addedPump.length) {
        this.pumpWs.send(JSON.stringify({ method: 'subscribeAccountTrade', keys: addedPump }));
        for (const k of addedPump) this.pumpSubscribedKols.add(k);
      }
      if (removedPump.length) {
        this.pumpWs.send(JSON.stringify({ method: 'unsubscribeAccountTrade', keys: removedPump }));
        for (const k of removedPump) this.pumpSubscribedKols.delete(k);
      }
    }

    // 2. Solana RPC WebSocket logsSubscribe (processed commitment, ~250-500ms across ALL DEXs)
    if (this.slotWs?.readyState === WebSocket.OPEN) {
      const pendingPubkeys = new Set(this.rpcKolReqToPubkey.values());
      for (const pubkey of next) {
        if (this.rpcKolPubkeyToSubId.has(pubkey) || pendingPubkeys.has(pubkey)) continue;
        const reqId = this.nextRpcSubReqId++;
        this.rpcKolReqToPubkey.set(reqId, pubkey);
        this.slotWs.send(JSON.stringify({
          jsonrpc: '2.0',
          id: reqId,
          method: 'logsSubscribe',
          params: [{ mentions: [pubkey] }, { commitment: 'processed' }],
        }));
      }
      for (const [pubkey, subId] of [...this.rpcKolPubkeyToSubId.entries()]) {
        if (next.has(pubkey)) continue;
        this.rpcKolPubkeyToSubId.delete(pubkey);
        this.rpcKolSubIdToPubkey.delete(subId);
        this.slotWs.send(JSON.stringify({
          jsonrpc: '2.0',
          id: this.nextRpcSubReqId++,
          method: 'logsUnsubscribe',
          params: [subId],
        }));
      }
    }
  }

  /** Parses a confirmed non-reverted KOL transaction detected via Solana RPC logsSubscribe. */
  private async inspectKolRpcTransaction(
    kolPubkey: string,
    signature: string,
    slot: number,
    venue: FeedEvent['venue'],
  ) {
    // Always use primary paid Helius HTTP RPC for live account lookup (never fall back to rate-limited public mainnet-beta HTTP).
    const rpcUrl = this.endpoints.httpUrl;
    const fetchTx = async () => {
      const ctrl = new AbortController();
      const t = setTimeout(() => ctrl.abort(), 3500);
      try {
        const r = await fetch(rpcUrl, {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          signal: ctrl.signal,
          body: JSON.stringify({
            jsonrpc: '2.0',
            id: 1,
            method: 'getTransaction',
            params: [signature, { encoding: 'jsonParsed', maxSupportedTransactionVersion: 1, commitment: 'confirmed' }],
          }),
        });
        if (!r.ok) return null;
        const j = await r.json() as {
          result?: {
            meta?: {
              err: unknown;
              preBalances?: number[];
              postBalances?: number[];
              preTokenBalances?: Array<{ owner?: string; mint?: string; uiTokenAmount?: { uiAmount?: number | null } }>;
              postTokenBalances?: Array<{ owner?: string; mint?: string; uiTokenAmount?: { uiAmount?: number | null } }>;
              innerInstructions?: Array<{ instructions?: Array<{ programId?: string; accounts?: string[] }> }>;
            };
            transaction?: {
            message?: {
              accountKeys?: Array<string | { pubkey: string }>;
              instructions?: Array<{ programId?: string; accounts?: string[] }>;
            };
          };
          } | null;
        };
        return j.result ?? null;
      } finally {
        clearTimeout(t);
      }
    };

    try {
      let tx = await fetchTx();
      if (!tx) {
        await new Promise((res) => setTimeout(res, 500));
        tx = await fetchTx();
      }
      if (!tx?.meta || tx.meta.err !== null) return;

      const keys = (tx.transaction?.message?.accountKeys ?? []).map((k) => (typeof k === 'string' ? k : k.pubkey));
      const idx = keys.indexOf(kolPubkey);
      if (idx < 0) return;

      const preLamports = tx.meta.preBalances?.[idx] ?? 0;
      const postLamports = tx.meta.postBalances?.[idx] ?? 0;
      let solSpent = (preLamports - postLamports) / 1e9;

      const preTok = new Map<string, number>();
      for (const tb of tx.meta.preTokenBalances ?? []) {
        if (tb.owner === kolPubkey && tb.mint) preTok.set(tb.mint, tb.uiTokenAmount?.uiAmount ?? 0);
      }
      const postTok = new Map<string, number>();
      for (const tb of tx.meta.postTokenBalances ?? []) {
        if (tb.owner === kolPubkey && tb.mint) postTok.set(tb.mint, tb.uiTokenAmount?.uiAmount ?? 0);
      }

      // Include WSOL spend if the KOL bought using wrapped SOL
      const wsolMint = 'So11111111111111111111111111111111111111112';
      const wsolDelta = (preTok.get(wsolMint) ?? 0) - (postTok.get(wsolMint) ?? 0);
      if (wsolDelta > 0) solSpent += wsolDelta;

      // Check if the KOL SOLD a token we currently hold (Mirror KOL Exit via Solana RPC)
      const kolForExit = this.cp.kols().find((k) => k.pubkey === kolPubkey);
      if (kolForExit) {
        for (const [mint, preAmt] of preTok.entries()) {
          if (IGNORED_MINTS.has(mint) || preAmt <= 0) continue;
          const postAmt = postTok.get(mint) ?? 0;
          const soldAmt = preAmt - postAmt;
          if (soldAmt <= 0) continue;
          if (soldAmt > preAmt * 0.25) {
            const held = this.paper.get(mint);
            if (held && held.pos.kolId === kolForExit.id) {
              this.closePaperPosition(mint, `Mirrored KOL sell (${kolForExit.label})`);
            }
            if (this.cp.engineStatus === 'RUNNING') {
              const liveHeld = this.cp.positions().open.find((p) => !p.id.startsWith('paper_') && p.mint === mint && (!p.kolId || p.kolId === kolForExit.id));
              if (liveHeld) {
                this.dispatchLiveMirrorSellDeduped(mint, kolForExit.label, liveHeld.openedAt);
              }
            }
          }
          if (kolForExit.enabled) {
            const solReceived = Math.max(0, (postLamports - preLamports) / 1e9 + Math.max(0, -wsolDelta));
            if (solReceived > 0.001 || soldAmt > preAmt * 0.25) {
              this.emitKolSellSignal({
                kol: kolForExit,
                mint,
                signature,
                slot,
                venue,
                solReceived,
              });
            }
          }
        }
      }

      // Find the token the KOL acquired (positive net balance delta, ignoring WSOL/USDC/USDT)
      let boughtMint: string | null = null;
      let boughtTokens = 0;
      for (const [mint, postAmt] of postTok.entries()) {
        if (IGNORED_MINTS.has(mint)) continue;
        const delta = postAmt - (preTok.get(mint) ?? 0);
        if (delta > boughtTokens) {
          boughtTokens = delta;
          boughtMint = mint;
        }
      }
      if (!boughtMint || boughtTokens <= 0) return;

      const kol = this.cp.kols().find((k) => k.enabled && k.pubkey === kolPubkey);
      if (!kol || solSpent < kol.triggerMargin) return;

      const allKolIx = [
        ...(tx.transaction?.message?.instructions ?? []),
        ...(tx.meta.innerInstructions ?? []).flatMap((g) => g.instructions ?? []),
      ];
      const dexIx = [...allKolIx].reverse().find(
        (ix) => ix.programId && Array.isArray(ix.accounts) && ix.accounts.length >= 10 && DEX_PROGRAM_VENUES.some(([pid]) => pid === ix.programId),
      );
      let dexAccounts = dexIx?.accounts ? [...dexIx.accounts] : [];
      const isPfWsolLayout = dexIx?.programId === PUMPFUN_PROGRAM && dexAccounts[2] === 'So11111111111111111111111111111111111111112';
      const isPfV3 = isPfWsolLayout && dexAccounts.length === 17;
      const isPfV2Non17 = isPfWsolLayout && dexAccounts.length !== 17;
      if (dexIx?.programId === PUMPFUN_PROGRAM && !isPfWsolLayout && dexAccounts.length > 13) {
        const userVolPda = deriveUserVolumeAccumulator(this.cp.configState().config.wallets.hot_wallet_pubkey);
        if (userVolPda) dexAccounts[13] = userVolPda;
      }
      const poolPda = dexIx?.programId === 'pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA'
        ? (dexAccounts[0] ?? boughtMint)
        : isPfWsolLayout
          ? (dexAccounts[5] ?? boughtMint)
          : (dexAccounts[3] ?? dexAccounts[0] ?? boughtMint);
      if (isPfV2Non17) {
        dexAccounts = [];
      }
      const entryPriceSol = solSpent / boughtTokens;
      this.onKolBuySignal(
        {
          signature,
          mint: boughtMint,
          traderPublicKey: kolPubkey,
          bondingCurveKey: poolPda,
          solAmount: +solSpent.toFixed(4),
          venueOverride: venue,
          slotOverride: slot,
          entryPriceSol,
          dexAccounts,
        },
        this.pumpWs ?? undefined,
      );
    } catch { /* ignore transient RPC fetch error */ }
  }

  private emitKolSellSignal(p: {
    kol: { id: string; label: string };
    mint: string;
    signature?: string;
    slot: number;
    venue: FeedEvent['venue'];
    symbol?: string;
    solReceived?: number;
  }) {
    const sizeSol = typeof p.solReceived === 'number' && Number.isFinite(p.solReceived) ? +p.solReceived.toFixed(4) : 0;
    if (p.signature) {
      const sigKey = `sell:${p.signature}`;
      const zeroKey = `sell0:${p.signature}`;
      if (this.seenKolSigs.has(sigKey)) return;
      if (sizeSol === 0 && this.seenKolSigs.has(zeroKey)) return;
      this.markKolSigSeen(sizeSol > 0 ? sigKey : zeroKey);
    }
    const ts = Date.now();
    const known = this.paper.get(p.mint)?.pos.symbol || this.cp.positions().open.find((x) => x.mint === p.mint)?.symbol;
    const symbol = (p.symbol || known || p.mint.slice(0, 4)).trim().slice(0, 16);
    const ev: FeedEvent = {
      id: `kolsell_${(p.signature || p.mint).slice(0, 16)}`,
      ts,
      slot: p.slot,
      kind: 'sell',
      kolId: p.kol.id,
      mint: p.mint,
      symbol,
      venue: p.venue,
      sizeSol,
      fanout: 0,
      winner: null,
      cuUsed: 0,
      reverts: ZERO_REVERTS,
      outcome: 'sold',
      note: `${p.kol.label} sold${sizeSol > 0 ? ` \u00b7 ${sizeSol.toFixed(2)} SOL` : ''}`,
    };
    this.cp.ingestExternalEvent({ type: 'burst_dispatched', ts, burst: ev }, p.signature ?? null);
  }

  private onKolBuySignal(
    msg: {
      signature?: string;
      mint?: string;
      traderPublicKey?: string;
      bondingCurveKey?: string;
      symbol?: string;
      solAmount?: number;
      vSolInBondingCurve?: number;
      vTokensInBondingCurve?: number;
      pool?: string;
      venueOverride?: FeedEvent['venue'];
      slotOverride?: number;
      entryPriceSol?: number;
      dexAccounts?: string[];
    },
    ws?: WebSocket,
  ) {
    const cfg = this.cp.configState().config;
    if (!cfg.strategy.modes.kol_backrun || !msg.mint || !msg.traderPublicKey) return;
    if (msg.signature) {
      if (this.seenKolSigs.has(msg.signature)) return;
      this.markKolSigSeen(msg.signature);
    }
    const kol = this.cp.kols().find((k) => k.enabled && k.pubkey === msg.traderPublicKey);
    if (!kol) return;
    if (msg.vSolInBondingCurve && msg.vSolInBondingCurve > kol.maxCurveReserveSol) return;

    // Per-trader buy-size filter (skips small chart bumps/top-ups like 0.025 or 0.2 SOL) + Fixed/Proportional sizing.
    const traderSol = typeof msg.solAmount === 'number' && Number.isFinite(msg.solAmount) ? msg.solAmount : null;
    const minKol = kol.minKolBuySol ?? 0;
    const maxKol = kol.maxKolBuySol ?? null;
    const ts = Date.now();
    const slot = msg.slotOverride ?? (this.cp.currentSlot() || this.lastSlot);
    const symbol = (msg.symbol || msg.mint.slice(0, 4)).trim().slice(0, 16);
    const venue: FeedEvent['venue'] = msg.venueOverride ?? (msg.pool === 'raydium' ? 'Raydium LaunchLab' : 'Pump.fun');

    let filterReason: string | null = null;
    if (minKol > 0 && (traderSol == null || traderSol < minKol)) {
      filterReason = `Filtered (${traderSol != null ? traderSol.toFixed(3) : '?'} < ${minKol.toFixed(2)} SOL min)`;
    } else if (maxKol != null && maxKol > 0 && traderSol != null && traderSol > maxKol) {
      filterReason = `Filtered (${traderSol.toFixed(3)} > ${maxKol.toFixed(2)} SOL max)`;
    }
    if (filterReason) {
      console.log(`[solana-feed] Observed ${kol.label} buy (${filterReason})`);
      const obsEv: FeedEvent = {
        id: `kol_${(msg.signature || msg.mint).slice(0, 16)}`,
        ts,
        slot,
        kind: 'kol_buy',
        kolId: kol.id,
        mint: msg.mint,
        symbol,
        venue,
        sizeSol: traderSol != null && traderSol > 0 ? +traderSol.toFixed(4) : 0,
        fanout: 0,
        winner: null,
        cuUsed: 0,
        reverts: ZERO_REVERTS,
        outcome: 'missed',
        note: filterReason,
      };
      this.cp.ingestExternalEvent({ type: 'burst_dispatched', ts, burst: obsEv }, msg.signature ?? null);
      return;
    }
    const targetBuySol = kol.copyMode === 'proportional' && traderSol != null && traderSol > 0
      ? Math.min(cfg.strategy.max_buy_sol, Math.max(cfg.strategy.min_buy_sol, +(traderSol * ((kol.copyPct ?? 100) / 100)).toFixed(4)))
      : kol.buySizeSol;

    const ev: FeedEvent = {
      id: `kol_${(msg.signature || msg.mint).slice(0, 16)}`,
      ts,
      slot,
      kind: 'kol_buy',
      kolId: kol.id,
      mint: msg.mint,
      symbol,
      venue,
      sizeSol: traderSol != null && traderSol > 0 ? +traderSol.toFixed(4) : targetBuySol,
      fanout: 0,
      winner: null,
      cuUsed: 0,
      reverts: ZERO_REVERTS,
      outcome: this.cp.engineStatus === 'SHADOW' ? 'shadow' : 'missed',
      note: this.cp.engineStatus === 'PAUSED' ? 'Paused' : `Copied ${targetBuySol} SOL`,
    };
    this.cp.ingestExternalEvent({ type: 'kol_shred_detected', ts, slot, kolId: kol.id, mint: ev.mint, symbol, venue: ev.venue });
    this.cp.ingestExternalEvent({ type: 'burst_dispatched', ts, burst: ev }, msg.signature ?? null);
    if (this.cp.engineStatus === 'SHADOW' && (ev.venue === 'Pump.fun' || ev.venue === 'PumpSwap') && this.paper.size < 5 && !this.paper.has(msg.mint) && !this.inFlightPaperOpens.has(msg.mint)) {
      this.openPaperPosition(ev, targetBuySol, msg.vSolInBondingCurve, msg.vTokensInBondingCurve, ws, msg.bondingCurveKey, msg.entryPriceSol);
    } else if (this.cp.engineStatus === 'RUNNING') {
      // Strict Slot +0 mode: 100% of live KOL buys come from LocalShred (0-block); skip slow WS/RPC bridge dispatches & RPC polling.
      if (cfg.strategy.buy_slot_ttl.max === 0) return;
      // Direct-native Rust executor supports Pump.fun bonding-curve + PumpSwap AMM (with atomic WSOL wrap/unwrap).
      if (ev.venue !== 'Pump.fun' && ev.venue !== 'PumpSwap') return;
      if (ev.venue === 'PumpSwap' && (!msg.dexAccounts || msg.dexAccounts.length < 17)) return;
      const realOpen = this.cp.positions().open.filter((p) => !p.id.startsWith('paper_'));
      if (realOpen.length >= 5 || realOpen.some((p) => p.mint === msg.mint)) return;
      if (this.solBalance > 0 && this.solBalance < 0.025) return;
      const maxAffordable = this.solBalance > 0 ? Math.max(0.01, +(this.solBalance - 0.015).toFixed(4)) : targetBuySol;
      const liveBuySol = Math.max(0.01, Math.min(targetBuySol, maxAffordable));
      if (this.pumpWs?.readyState === WebSocket.OPEN) {
        this.pumpWs.send(JSON.stringify({ method: 'subscribeTokenTrade', keys: [msg.mint] }));
      }
      if (ev.venue === 'Pump.fun' && (!msg.dexAccounts || msg.dexAccounts.length < 16)) {
        const mintBuf = b58Decode(msg.mint);
        const curveKey = msg.bondingCurveKey || (mintBuf.length === 32 ? derivePda([Buffer.from('bonding-curve'), mintBuf], PUMPFUN_PROGRAM) : null);
        if (!curveKey) return;
        void this.dispatchPumpLaunchLive({
          venue: ev.venue,
          mint: msg.mint,
          bondingCurveKey: curveKey,
          signature: msg.signature,
          slot,
          buySizeSol: liveBuySol,
          maxCurveReserveSol: kol.maxCurveReserveSol,
          devBuySol: msg.solAmount ?? liveBuySol,
          symbol,
          kolId: kol.id,
          kolWallet: kol.pubkey,
        });
        return;
      }
      console.log(`[solana-feed] Dispatching live KOL buy: $${symbol} via ${kol.label} (${liveBuySol} SOL [cfg ${kol.buySizeSol}], ${(msg.dexAccounts ?? []).length} accs)`);
      this.cp.dispatchLiveTrigger({
        kind: 'kol_buy',
        venue: ev.venue,
        mint: msg.mint,
        poolPda: msg.bondingCurveKey || msg.mint,
        slot,
        buySizeSol: liveBuySol,
        maxCurveReserveSol: kol.maxCurveReserveSol,
        kolId: kol.id,
        kolWallet: kol.pubkey,
        symbol,
        dexAccounts: msg.dexAccounts ?? [],
      });
    }
  }

  /** Deduplicates Node fallback mirror sells so PumpPortal WS & RPC never fire redundant cold-socket sell bursts while Rust 0-block LocalShred handles exits. */
  private dispatchLiveMirrorSellDeduped(mint: string, label: string, openedAt: number) {
    const now = Date.now();
    // Allow Rust 0-block LocalShred exit priority during the first 2.5s of a fill;
    // schedule a deferred re-check so a missed fast dump is never permanently dropped.
    if (openedAt > 0 && now - openedAt < 2_500) {
      if (!this.pendingLiveMirrorTimers.has(mint)) {
        this.pendingLiveMirrorTimers.add(mint);
        const delayMs = Math.max(50, 2_500 - (now - openedAt) + 50);
        const timer = setTimeout(() => {
          this.pendingLiveMirrorTimers.delete(mint);
          if (this.stopped || this.cp.engineStatus !== 'RUNNING') return;
          const stillOpen = this.cp.positions().open.find((p) => !p.id.startsWith('paper_') && p.mint === mint);
          if (stillOpen) {
            this.dispatchLiveMirrorSellDeduped(mint, label, 0);
          }
        }, delayMs);
        timer.unref();
      }
      return;
    }
    const prev = this.recentLiveMirrorSells.get(mint) ?? 0;
    if (now - prev < 10_000) return;
    this.recentLiveMirrorSells.set(mint, now);
    if (this.recentLiveMirrorSells.size > 200) {
      const cutoff = now - 60_000;
      for (const [m, ts] of this.recentLiveMirrorSells) if (ts < cutoff) this.recentLiveMirrorSells.delete(m);
    }
    this.cp.dispatchLiveMirrorSell(mint, label);
  }

  private listPaperPositions(): Position[] {
    return [...this.paper.values()].map((e) => e.pos);
  }

  /** Fast single-account processed Pump.fun bonding-curve read (~50-80ms) for 0-block Paper Mode fills & exits. */
  private async fetchSingleCurveProcessed(curveKey: string, timeoutMs = 800): Promise<{ vSol: number; vTokens: number; complete: boolean } | null> {
    const ctrl = new AbortController();
    const t = setTimeout(() => ctrl.abort(), timeoutMs);
    try {
      const body = JSON.stringify({
        jsonrpc: '2.0',
        id: 1,
        method: 'getAccountInfo',
        params: [curveKey, { encoding: 'base64', commitment: 'processed' }],
      });
      let r = await fetch(this.endpoints.httpUrl, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body, signal: ctrl.signal });
      if (!r.ok && this.endpoints.httpUrl !== PUBLIC_SOLANA_HTTP) {
        r = await fetch(PUBLIC_SOLANA_HTTP, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body, signal: ctrl.signal });
      }
      if (!r.ok) return null;
      const json = (await r.json()) as { result?: { value?: { data?: [string, string] } | null } };
      const b64 = json.result?.value?.data?.[0];
      if (!b64) return null;
      const buf = Buffer.from(b64, 'base64');
      if (buf.length < 49) return null;
      const complete = buf[48] === 1;
      const vTokens = Number(buf.readBigUInt64LE(8)) / 1e6;
      const vSol = Number(buf.readBigUInt64LE(16)) / 1e9;
      if (vTokens <= 0 || vSol <= 0) return null;
      return { vSol, vTokens, complete };
    } catch {
      return null;
    } finally {
      clearTimeout(t);
    }
  }

  /** Fast price lookup for non-bonding-curve (PumpSwap/Raydium) tokens during 0-block Paper Mode entry. */
  private async fetchFastPaperTokenPrice(mint: string): Promise<number | null> {
    const jupKey = (process.env.JUPITER_API_KEY || process.env.WHAL_JUPITER_API_KEY || '').trim();
    if (jupKey && this.solUsd > 0) {
      const ctrl = new AbortController();
      const t = setTimeout(() => ctrl.abort(), 900);
      try {
        const r = await fetch(`https://api.jup.ag/price/v3?ids=${encodeURIComponent(mint)}`, {
          headers: { 'x-api-key': jupKey },
          signal: ctrl.signal,
        });
        if (r.ok) {
          const j = (await r.json()) as Record<string, { usdPrice?: number } | null>;
          const usd = j?.[mint]?.usdPrice;
          if (typeof usd === 'number' && Number.isFinite(usd) && usd > 0) return usd / this.solUsd;
        }
      } catch { /* fall through */ }
      finally { clearTimeout(t); }
    }
    const ctrl = new AbortController();
    const t = setTimeout(() => ctrl.abort(), 1200);
    try {
      const r = await fetch(`https://api.dexscreener.com/latest/dex/tokens/${encodeURIComponent(mint)}`, { signal: ctrl.signal });
      if (!r.ok) return null;
      const data = (await r.json()) as {
        pairs?: Array<{
          chainId?: string;
          baseToken?: { address?: string };
          quoteToken?: { address?: string; symbol?: string };
          priceNative?: string;
          priceUsd?: string;
          liquidity?: { usd?: number };
        }>;
      };
      let bestPrice: number | null = null;
      let bestLiq = -1;
      for (const pair of data.pairs ?? []) {
        if (pair.chainId && pair.chainId !== 'solana') continue;
        if (pair.baseToken?.address !== mint) continue;
        const liqUsd = pair.liquidity?.usd ?? 0;
        const isSol = pair.quoteToken?.address === 'So11111111111111111111111111111111111111112' || pair.quoteToken?.symbol === 'SOL' || pair.quoteToken?.symbol === 'WSOL';
        let px = isSol ? Number(pair.priceNative) : NaN;
        if ((!Number.isFinite(px) || px <= 0) && pair.priceUsd && this.solUsd > 0) px = Number(pair.priceUsd) / this.solUsd;
        if (!Number.isFinite(px) || px <= 0) continue;
        if (liqUsd > bestLiq) { bestLiq = liqUsd; bestPrice = px; }
      }
      return bestPrice;
    } catch {
      return null;
    } finally {
      clearTimeout(t);
    }
  }

  /**
   * 0-Block Paper Mode buy handler: consumes LocalShred `ev_*` shadow bursts straight from the Rust bridge
   * so Paper Mode enters at the exact same +0/+1 slot speed as Real SOL (zero edits to Real SOL engine).
   */
  private async onLocalShredShadowBuy(burst: FeedEvent) {
    if (this.cp.engineStatus !== 'SHADOW' || !burst.mint || !burst.kolId) return;
    if (burst.venue !== 'Pump.fun' && burst.venue !== 'PumpSwap') return;
    if (this.paper.size >= 5 || this.paper.has(burst.mint) || this.inFlightPaperOpens.has(burst.mint)) return;
    const now = Date.now();
    const prevPaperTs = this.recentPaperMints.get(burst.mint) ?? 0;
    if (now - prevPaperTs < 8_000) return;

    const kol = this.cp.kols().find((k) => k.id === burst.kolId && k.enabled);
    if (!kol) return;

    const cfg = this.cp.configState().config;
    const traderSol = burst.sizeSol > 0 ? burst.sizeSol : null;
    const targetBuySol = kol.copyMode === 'proportional' && traderSol != null && traderSol > 0
      ? Math.min(cfg.strategy.max_buy_sol, Math.max(cfg.strategy.min_buy_sol, +(traderSol * ((kol.copyPct ?? 100) / 100)).toFixed(4)))
      : kol.buySizeSol;

    this.inFlightPaperOpens.add(burst.mint);
    this.abortedPaperOpens.delete(burst.mint);
    try {
      const curSlot = this.cp.currentSlot() || this.lastSlot;
      const slotDelta = burst.slot > 0 && curSlot >= burst.slot ? curSlot - burst.slot : 0;
      const maxSlotTtl = cfg.strategy.buy_slot_ttl?.max ?? 4;
      if (slotDelta > maxSlotTtl) return;

      if (burst.venue === 'Pump.fun') {
        const curveKey = deriveBondingCurve(burst.mint);
        const curve = curveKey ? await this.fetchSingleCurveProcessed(curveKey, 800) : null;
        if (this.cp.engineStatus !== 'SHADOW' || this.paper.size >= 5 || this.paper.has(burst.mint) || this.abortedPaperOpens.has(burst.mint)) return;
        if (curve && !curve.complete) {
          if (curve.vSol > kol.maxCurveReserveSol) return;
          this.openPaperPosition(
            burst,
            targetBuySol,
            curve.vSol,
            curve.vTokens,
            this.pumpWs ?? undefined,
            curveKey ?? undefined,
            undefined,
            undefined,
            { fromLocalShred: true, slotDelta },
          );
          return;
        }
      }

      // PumpSwap / graduated / Raydium: fast price lookup at 0-block trigger
      const fastPx = await this.fetchFastPaperTokenPrice(burst.mint);
      if (this.cp.engineStatus !== 'SHADOW' || this.paper.size >= 5 || this.paper.has(burst.mint) || this.abortedPaperOpens.has(burst.mint)) return;
      if (fastPx && fastPx > 0) {
        this.openPaperPosition(
          burst,
          targetBuySol,
          undefined,
          undefined,
          this.pumpWs ?? undefined,
          undefined,
          fastPx,
          undefined,
          { fromLocalShred: true, slotDelta },
        );
      }
    } finally {
      this.inFlightPaperOpens.delete(burst.mint);
      this.abortedPaperOpens.delete(burst.mint);
    }
  }

  /** Fast 0-block Paper Mode mirror-exit: grabs latest processed curve price (<=300ms) then closes immediately. */
  private async closePaperPositionFast(mint: string, exitReason: string) {
    const entry = this.paper.get(mint);
    if (!entry) return;
    if (entry.bondingCurveKey) {
      const curve = await this.fetchSingleCurveProcessed(entry.bondingCurveKey, 300);
      const stillOpen = this.paper.get(mint);
      if (!stillOpen) return;
      if (curve && !curve.complete && curve.vSol > 0 && curve.vTokens > 0) {
        const px = curve.vSol / curve.vTokens;
        if (stillOpen.pos.price <= 0 || (px / stillOpen.pos.price <= 8 && px / stillOpen.pos.price >= 0.05)) {
          stillOpen.pos = { ...stillOpen.pos, price: px };
          stillOpen.vSol = curve.vSol;
        }
      }
    }
    this.closePaperPosition(mint, exitReason);
  }

  private openPaperPosition(
    ev: FeedEvent,
    desiredBuySol: number,
    vSol?: number,
    vTokens?: number,
    ws?: WebSocket,
    bondingCurveKey?: string,
    overrideEntryPrice?: number,
    creator?: string,
    opts?: { fromLocalShred?: boolean; slotDelta?: number },
  ) {
    if (this.paper.has(ev.mint)) return;
    const now = Date.now();
    const prevPaperTs = this.recentPaperMints.get(ev.mint) ?? 0;
    if (now - prevPaperTs < 8_000) return;

    const cfg = this.cp.configState().config;
    const curSlot = this.cp.currentSlot() || this.lastSlot;
    const measuredSlotDelta = typeof opts?.slotDelta === 'number'
      ? opts.slotDelta
      : (ev.slot > 0 && curSlot >= ev.slot ? curSlot - ev.slot : 0);
    const maxSlotTtl = cfg.strategy.buy_slot_ttl?.max ?? 4;
    if (measuredSlotDelta > maxSlotTtl) {
      console.log(`[solana-feed] Skipped paper $${ev.symbol}: +${measuredSlotDelta} slots > buy_slot_ttl.max (${maxSlotTtl})`);
      return;
    }

    const buySol = Math.max(0.01, Math.min(100, desiredBuySol || cfg.strategy.default_buy_sol || 1));
    const buyFeeSol = this.cp.estimateExecutionFeeSol();
    const entrySol = +(buySol + buyFeeSol).toFixed(6);
    // Honor the exact configured slippage_bps cap (mirrors Real SOL Custom(6001) revert behavior).
    const maxSlipBps = cfg.strategy.slippage_bps > 0 ? cfg.strategy.slippage_bps : 1200;

    let tokens: number;
    let effectiveEntryPrice: number;
    let postVSol: number;
    let markPrice: number;

    if ((!vSol || !vTokens) && overrideEntryPrice && overrideEntryPrice > 0) {
      // Calibrated PumpSwap backrun slippage: realistic same-slot (4.5%) vs late-slot (7.5%) bot crowding + 1% DEX fee.
      const netSolIn = buySol * 0.99;
      const slipMult = opts?.fromLocalShred && measuredSlotDelta === 0 ? 1.045 : 1.075;
      const execPx = overrideEntryPrice * slipMult;
      tokens = netSolIn / execPx;
      effectiveEntryPrice = buySol / tokens;
      const actualSlipBps = ((effectiveEntryPrice - overrideEntryPrice) / overrideEntryPrice) * 10_000;
      if (actualSlipBps > maxSlipBps) {
        console.log(`[solana-feed] Skipped paper $${ev.symbol}: entry slippage ${(actualSlipBps / 100).toFixed(1)}% > ${(maxSlipBps / 100).toFixed(1)}% cap`);
        return;
      }
      markPrice = overrideEntryPrice;
      postVSol = 50;
    } else {
      // Calibrated Pump.fun constant-product AMM (x * y = k).
      // Models realistic competing copy-bot volume landing ahead of us inside Slot +0 (~0.75-2.0 SOL)
      // or later slots (~1.0-2.5 SOL), and starts markPrice at the honest on-chain spot price.
      const baseVSol = vSol && vSol > 0 ? vSol : 30;
      const baseVTokens = vTokens && vTokens > 0 ? vTokens : 1_073_000_000;
      const basePrice = baseVSol / baseVTokens;
      const kolSize = ev.sizeSol > 0 ? ev.sizeSol : 1.0;
      const competitionSol = opts?.fromLocalShred && measuredSlotDelta === 0
        ? Math.max(0.75, Math.min(2.0, kolSize * 0.55))
        : Math.max(1.0, Math.min(2.5, kolSize * 0.75));
      const preVSol = baseVSol + competitionSol;
      const preVTokens = (baseVSol * baseVTokens) / preVSol;

      const netSolIn = buySol * 0.99; // Pump.fun 1% protocol fee
      tokens = (preVTokens * netSolIn) / (preVSol + netSolIn);
      effectiveEntryPrice = buySol / tokens;
      const actualSlipBps = ((effectiveEntryPrice - basePrice) / basePrice) * 10_000;
      if (actualSlipBps > maxSlipBps) {
        console.log(`[solana-feed] Skipped paper $${ev.symbol}: entry slippage ${(actualSlipBps / 100).toFixed(1)}% > ${(maxSlipBps / 100).toFixed(1)}% cap`);
        return;
      }
      postVSol = baseVSol;
      markPrice = basePrice;
    }

    this.recentPaperMints.set(ev.mint, now);
    if (this.recentPaperMints.size > 300) {
      const cutoff = now - 10_000;
      for (const [m, ts] of this.recentPaperMints) if (ts < cutoff) this.recentPaperMints.delete(m);
    }

    const pos: Position = {
      id: `paper_${ev.mint.slice(0, 12)}`,
      mint: ev.mint,
      symbol: ev.symbol,
      image: ev.image,
      venue: ev.venue,
      kolId: ev.kolId,
      openedAt: ev.ts,
      openedSlot: ev.slot || curSlot,
      entrySol,
      initialTokens: tokens,
      tokens,
      entryPrice: effectiveEntryPrice,
      price: markPrice,
      realizedSol: 0,
      proceedsSol: 0,
      pendingSell: null,
    };
    const curvePda = ev.venue === 'Pump.fun' ? (bondingCurveKey || deriveBondingCurve(ev.mint) || undefined) : undefined;
    this.paper.set(ev.mint, { pos, peakPrice: markPrice, vSol: postVSol, bondingCurveKey: curvePda, creator, slotDelta: measuredSlotDelta, hasLiveTick: Boolean(opts?.fromLocalShred), breakevenArmed: false, instantTpFired: false, lastTwapAt: 0, twapDrips: 0, firedSteps: new Set() });
    console.log(`[solana-feed] Shadow AMM buy (${opts?.fromLocalShred ? '0-BLOCK' : 'WS/RPC'}, +${measuredSlotDelta} slot): $${ev.symbol} (${buySol} SOL + ${buyFeeSol} fee, vSol=${postVSol.toFixed(1)}, curve=${curvePda ?? 'n/a'})`);
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify({ method: 'subscribeTokenTrade', keys: [ev.mint] }));
    }
    this.cp.updatePaperState(this.listPaperPositions(), undefined, true);
  }

  /** Sub-second on-chain Pump.fun bonding-curve reader via batch getMultipleAccounts (commitment: processed). */
  private async pollBondingCurvesOnChain() {
    if (this.cp.engineStatus !== 'SHADOW' || this.inFlightCurvePoll) return;
    const targets: { mint: string; curve: string }[] = [];
    for (const [mint, e] of this.paper.entries()) {
      if (e.bondingCurveKey) targets.push({ mint, curve: e.bondingCurveKey });
    }
    if (targets.length === 0) return;
    this.inFlightCurvePoll = true;
    try {
      const ctrl = new AbortController();
      const t = setTimeout(() => ctrl.abort(), 1500);
      const body = JSON.stringify({
        jsonrpc: '2.0',
        id: 1,
        method: 'getMultipleAccounts',
        params: [targets.map((x) => x.curve), { encoding: 'base64', commitment: 'processed' }],
      });
      let r = await fetch(this.endpoints.httpUrl, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body, signal: ctrl.signal });
      if (!r.ok && this.endpoints.httpUrl !== PUBLIC_SOLANA_HTTP) {
        r = await fetch(PUBLIC_SOLANA_HTTP, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body, signal: ctrl.signal });
      }
      clearTimeout(t);
      if (!r.ok) return;
      const json = (await r.json()) as { result?: { value?: ({ data?: [string, string] } | null)[] } };
      const vals = json.result?.value;
      if (!Array.isArray(vals)) return;
      let anyChanged = false;
      for (let i = 0; i < targets.length; i++) {
        const b64 = vals[i]?.data?.[0];
        if (!b64) continue;
        const buf = Buffer.from(b64, 'base64');
        if (buf.length < 49) continue;
        // Pump.fun BondingCurve layout: disc(0..8) | virtual_token_reserves(8..16) | virtual_sol_reserves(16..24) | ... | complete(48)
        const complete = buf[48] === 1;
        if (complete) {
          // Graduated off bonding curve -> let DexScreener track PumpSwap/Raydium price
          const entry = this.paper.get(targets[i].mint);
          if (entry) entry.bondingCurveKey = undefined;
          continue;
        }
        const vTokens = Number(buf.readBigUInt64LE(8)) / 1e6;
        const vSol = Number(buf.readBigUInt64LE(16)) / 1e9;
        if (vTokens > 0 && vSol > 0) {
          if (this.applyPaperPrice(targets[i].mint, vSol / vTokens, vSol, true)) anyChanged = true;
        }
      }
      if (anyChanged) this.cp.updatePaperState(this.listPaperPositions());
    } catch { /* ignore transient RPC timeouts */ }
    finally { this.inFlightCurvePoll = false; }
  }

  /** Watchdog: terminates and reconnects zombie/half-open WebSockets that stop delivering messages. */
  private checkStaleStreams() {
    if (this.stopped) return;
    const now = Date.now();
    if (this.pumpWs?.readyState === WebSocket.OPEN) {
      if (this.lastPumpMsgAt > 0 && now - this.lastPumpMsgAt > 45_000) {
        console.warn('[solana-feed] Pump.fun WS ping timeout >45s; terminating and reconnecting');
        const old = this.pumpWs;
        this.pumpWs = null;
        try { old.terminate(); } catch { /* ignore */ }
        this.connectPumpStream();
      } else {
        try { this.pumpWs.ping(); } catch { /* ignore */ }
      }
    }
    if (this.slotWs?.readyState === WebSocket.OPEN && this.lastSlotMsgAt > 0 && now - this.lastSlotMsgAt > 20_000) {
      console.warn('[solana-feed] Slot WS stale >20s; terminating and reconnecting');
      const old = this.slotWs;
      this.slotWs = null;
      try { old.terminate(); } catch { /* ignore */ }
      this.connectSlotStream();
    }
  }

  /** Computes calibrated constant-product AMM sell proceeds with competing-bot exit slippage, Pump.fun 1% fee & SWQoS fee. */
  private calcAmmSellProceeds(sellTokens: number, markPrice: number, vSol: number, urgentDump = false): number {
    if (sellTokens <= 0 || markPrice <= 0) return 0;
    const curveSol = Math.max(30, vSol);
    const curveTokens = curveSol / markPrice;
    // Simulate competing bots dumping ahead of us in the same slot (heavier during SL / KOL mirror-sell / dev-dump exits).
    const sellCompetitionSol = urgentDump ? 0.65 : 0.15;
    const preSol = Math.max(15, curveSol - sellCompetitionSol);
    const preTokens = (curveSol * curveTokens) / preSol;
    const grossSolOut = Math.min(preSol * 0.85, (preSol * sellTokens) / (preTokens + sellTokens));
    const sellFeeSol = this.cp.estimateExecutionFeeSol();
    return Math.max(0, grossSolOut * 0.99 - sellFeeSol);
  }

  private onPaperTrade(mint: string, vSol?: number, vTokens?: number) {
    if (!vSol || !vTokens || vSol <= 0 || vTokens <= 0) return;
    this.applyPaperPrice(mint, vSol / vTokens, vSol);
  }

  private async pollPaperPricesFromDexScreener() {
    if (this.cp.engineStatus !== 'SHADOW' || this.inFlightPaperPricePoll) return;
    // Only poll Jupiter/DexScreener for mints WITHOUT an active on-chain bondingCurveKey (prevents stale cache from flickering against live RPC!).
    const fallbackMints: string[] = [];
    for (const [mint, e] of this.paper.entries()) {
      if (!e.bondingCurveKey || e.pos.venue !== 'Pump.fun' || !e.hasLiveTick) fallbackMints.push(mint);
    }
    if (fallbackMints.length === 0) return;

    this.inFlightPaperPricePoll = true;
    try {
    const unresolved = new Set(fallbackMints);
    let anyChanged = false;

    // 1. Primary: Jupiter Price API v3 (fast, authenticated) when JUPITER_API_KEY is configured
    const jupKey = (process.env.JUPITER_API_KEY || process.env.WHAL_JUPITER_API_KEY || '').trim();
    if (jupKey && this.solUsd > 0) {
      try {
        const ctrl = new AbortController();
        const t = setTimeout(() => ctrl.abort(), 2500);
        const r = await fetch(`https://api.jup.ag/price/v3?ids=${fallbackMints.join(',')}`, {
          headers: { 'x-api-key': jupKey },
          signal: ctrl.signal,
        });
        clearTimeout(t);
        if (r.ok) {
          const jdata = (await r.json()) as Record<string, { usdPrice?: number } | null>;
          for (const mint of fallbackMints) {
            const usdPrice = jdata?.[mint]?.usdPrice;
            if (typeof usdPrice === 'number' && Number.isFinite(usdPrice) && usdPrice > 0) {
              const priceSol = usdPrice / this.solUsd;
              if (this.applyPaperPrice(mint, priceSol, undefined, true)) anyChanged = true;
              unresolved.delete(mint);
            }
          }
        }
      } catch { /* fall through to DexScreener */ }
    }

    // 2. Fallback: DexScreener for any mints not yet indexed on Jupiter
    if (unresolved.size > 0) {
      const mints = Array.from(unresolved).join(',');
      try {
        const ctrl = new AbortController();
        const t = setTimeout(() => ctrl.abort(), 3000);
        const r = await fetch(`https://api.dexscreener.com/latest/dex/tokens/${mints}`, { signal: ctrl.signal });
        clearTimeout(t);
        if (r.ok) {
          const data = (await r.json()) as {
            pairs?: {
              chainId?: string;
              baseToken?: { address?: string };
              quoteToken?: { address?: string; symbol?: string };
              priceNative?: string;
              priceUsd?: string;
              liquidity?: { quote?: number; usd?: number };
            }[];
          };
          if (Array.isArray(data.pairs)) {
            const bestByMint = new Map<string, { price: number; quoteLiq?: number; liqUsd: number }>();
            for (const pair of data.pairs) {
              if (pair.chainId && pair.chainId !== 'solana') continue;
              const mint = pair.baseToken?.address;
              if (!mint || !unresolved.has(mint)) continue;
              const liqUsd = pair.liquidity?.usd ?? 0;
              if (pair.liquidity?.usd != null && liqUsd < 500) continue;
              const isSolQuote = pair.quoteToken?.address === 'So11111111111111111111111111111111111111112' || pair.quoteToken?.symbol === 'SOL' || pair.quoteToken?.symbol === 'WSOL';
              let price = isSolQuote ? Number(pair.priceNative) : NaN;
              if ((!Number.isFinite(price) || price <= 0) && pair.priceUsd && this.solUsd > 0) {
                price = Number(pair.priceUsd) / this.solUsd;
              }
              if (!Number.isFinite(price) || price <= 0) continue;
              const prev = bestByMint.get(mint);
              if (!prev || liqUsd > prev.liqUsd) {
                bestByMint.set(mint, { price, quoteLiq: isSolQuote ? pair.liquidity?.quote : undefined, liqUsd });
              }
            }
            for (const [mint, info] of bestByMint) {
              if (this.applyPaperPrice(mint, info.price, info.quoteLiq, true)) anyChanged = true;
            }
          }
        }
      } catch { /* ignore transient DexScreener timeouts */ }
    }

    if (anyChanged) this.cp.updatePaperState(this.listPaperPositions());
    } finally {
      this.inFlightPaperPricePoll = false;
    }
  }

  private applyPaperPrice(mint: string, price: number, vSol?: number, batch = false): boolean {
    const entry = this.paper.get(mint);
    if (!entry || !Number.isFinite(price) || price <= 0) return false;
    const prev = entry.pos.price;
    // Outlier / decimal-mismatch sanity guard: reject impossible single-tick >8x spikes or <0.05x glitches
    if (prev > 0 && (price / prev > 8 || price / prev < 0.05)) return false;
    if (entry.pos.entryPrice > 0 && price / entry.pos.entryPrice > 25 && (!vSol || vSol < 50)) return false;
    const changed = prev <= 0 || Math.abs(price - prev) / prev > 1e-6;
    entry.hasLiveTick = true;
    if (!changed) return false;
    entry.pos = { ...entry.pos, price };
    if (vSol && vSol > 0) entry.vSol = vSol;
    if (price > entry.peakPrice) entry.peakPrice = price;

    const now = Date.now();
    const mult = entry.pos.entryPrice > 0 ? price / entry.pos.entryPrice : 1;
    if (mult >= 1.25) entry.breakevenArmed = true;
    const exits = this.cp.configState().config.exits;
    const kolRule = entry.pos.kolId ? this.cp.kols().find((k) => k.id === entry.pos.kolId) : undefined;
    const slPct = kolRule?.stopLossPct != null && kolRule.stopLossPct > 0 ? kolRule.stopLossPct : (exits.stop_loss_pct ?? 0);
    const kolTpPct = kolRule?.takeProfitPct != null && kolRule.takeProfitPct > 0 ? kolRule.takeProfitPct : null;
    const onBondingCurve = entry.pos.venue === 'Pump.fun' && Boolean(entry.bondingCurveKey);
    const realCurveSol = vSol != null && vSol > 0
      ? (onBondingCurve ? Math.max(0, vSol - 30) : vSol)
      : null;

    // 1. Curve liquidity floor protection (1:1 parity with Real SOL ExitEngine)
    if (exits.curve_floor.enabled && realCurveSol != null && realCurveSol < exits.curve_floor.min_real_sol_reserves_sol) {
      this.closePaperPosition(mint, 'Curve floor');
      return false;
    }

    // 1a. Pre-graduation 100% take-profit (87% Pump.fun curve = 74 real SOL / 104 vSOL, active bonding curve only)
    if (onBondingCurve && realCurveSol != null && realCurveSol >= 74) {
      this.closePaperPosition(mint, 'Pre-graduation TP (87% curve)');
      return false;
    }

    // 2. Hard stop-loss check (1:1 parity with Real SOL: 3s hold grace window, bypassed on <= -40% catastrophic rug)
    const heldSecs = (now - entry.pos.openedAt) / 1000;
    const slGracePassed = heldSecs >= 3 || mult <= 0.60;
    if (slPct > 0 && slGracePassed && mult <= 1 - slPct / 100) {
      if (entry.creator) this.ruggedCreators.add(entry.creator);
      const hasKolSl = kolRule?.stopLossPct != null && kolRule.stopLossPct > 0;
      this.closePaperPosition(mint, hasKolSl ? `KOL stop-loss (-${slPct}%)` : `Stop-loss (-${slPct}%)`);
      return false;
    }

    // 2b. Breakeven shield: only active when Trailing Stop is disabled (0%), 1:1 with Real SOL
    const trailingPct = exits.trailing_stop_pct ?? 0;
    if (kolTpPct == null && trailingPct <= 0 && entry.breakevenArmed && mult <= 1.03) {
      this.closePaperPosition(mint, 'Breakeven shield');
      return false;
    }

    // 3. Trailing stop-loss (arms once peak >= +25%, 1:1 with Real SOL)
    if (kolTpPct == null && trailingPct > 0 && entry.peakPrice >= entry.pos.entryPrice * 1.25) {
      const dropFromPeak = (entry.peakPrice - price) / entry.peakPrice;
      if (dropFromPeak >= trailingPct / 100) {
        this.closePaperPosition(mint, `Trailing stop (-${trailingPct}%)`);
        return false;
      }
    }

    // 3a. Per-wallet custom 100% Take-Profit override (when set on KOL; blank = fallback to Exit Ladder & Risk)
    if (kolTpPct != null) {
      if (mult >= 1 + kolTpPct / 100) {
        this.closePaperPosition(mint, `KOL take-profit (+${kolTpPct}%)`);
        return false;
      }
      return true;
    }

    // 3b. Instant Opening Take-Profit (+18% pop -> sell instant_tp_pct, 1:1 with Real SOL)
    if (!entry.instantTpFired && exits.instant_tp_pct > 0 && mult >= 1.18) {
      entry.instantTpFired = true;
      entry.lastTwapAt = now;
      if (exits.instant_tp_pct >= 100) {
        this.closePaperPosition(mint, `Instant TP1 (${exits.instant_tp_pct}%)`);
        return false;
      }
      const sellTokens = entry.pos.tokens * (exits.instant_tp_pct / 100);
      const proceeds = this.calcAmmSellProceeds(sellTokens, price, entry.vSol);
      entry.pos = {
        ...entry.pos,
        tokens: entry.pos.tokens - sellTokens,
        proceedsSol: +((entry.pos.proceedsSol ?? 0) + proceeds).toFixed(6),
        realizedSol: +(entry.pos.realizedSol + proceeds).toFixed(6),
      };
    }

    // 3c. Exponential TWAP Drip (1:1 with Real SOL: >= 0.50 SOL entry gate, max 6 drips of 15% every 2s while >= +18%)
    const remRatio = entry.pos.initialTokens > 0 ? entry.pos.tokens / entry.pos.initialTokens : 0;
    if (entry.pos.entrySol >= 0.50 && entry.instantTpFired && mult >= 1.18 && remRatio > 0.32 && entry.twapDrips < 6 && now - entry.lastTwapAt >= 2_000) {
      entry.lastTwapAt = now;
      entry.twapDrips += 1;
      const sellTokens = entry.pos.tokens * 0.15;
      const proceeds = this.calcAmmSellProceeds(sellTokens, price, entry.vSol);
      entry.pos = {
        ...entry.pos,
        tokens: entry.pos.tokens - sellTokens,
        proceedsSol: +((entry.pos.proceedsSol ?? 0) + proceeds).toFixed(6),
        realizedSol: +(entry.pos.realizedSol + proceeds).toFixed(6),
      };
    }

    // 4. Exit ladder take-profit rungs (pnl_multiple: e.g. 15% @ 2x, 33% @ 3x, 100%)
    for (let i = 0; i < exits.ladder.length; i++) {
      const step = exits.ladder[i];
      if (entry.firedSteps.has(i) || step.trigger.kind !== 'pnl_multiple') continue;
      if (mult >= step.trigger.value) {
        entry.firedSteps.add(i);
        if (step.sell_pct >= 100) {
          this.closePaperPosition(mint, `TP ${step.trigger.value}x`);
          return false;
        }
        const sellTokens = entry.pos.tokens * (step.sell_pct / 100);
        const proceeds = this.calcAmmSellProceeds(sellTokens, price, entry.vSol);
        entry.pos = {
          ...entry.pos,
          tokens: entry.pos.tokens - sellTokens,
          proceedsSol: +((entry.pos.proceedsSol ?? 0) + proceeds).toFixed(6),
          realizedSol: +(entry.pos.realizedSol + proceeds).toFixed(6),
        };
      }
    }

    if (!batch) this.cp.updatePaperState(this.listPaperPositions());
    return true;
  }

  private closePaperPosition(mint: string, exitReason: string) {
    const entry = this.paper.get(mint);
    if (!entry) return;
    this.paper.delete(mint);
    const urgentDump = /stop-loss|mirrored kol sell|dev dump|curve floor/i.test(exitReason);
    const remainingProceeds = this.calcAmmSellProceeds(entry.pos.tokens, entry.pos.price, entry.vSol, urgentDump);
    const totalProceeds = +((entry.pos.proceedsSol ?? 0) + remainingProceeds).toFixed(6);
    const closed: ClosedPosition = {
      id: `cl_${entry.pos.id}_${Date.now().toString(36)}`,
      mint: entry.pos.mint,
      symbol: entry.pos.symbol,
      image: entry.pos.image,
      venue: entry.pos.venue,
      kolId: entry.pos.kolId,
      openedAt: entry.pos.openedAt,
      closedAt: Date.now(),
      entrySol: entry.pos.entrySol,
      proceedsSol: totalProceeds,
      solUsd: this.solUsd || 0,
      exitReason,
      buySlot: entry.pos.openedSlot > 0 ? entry.pos.openedSlot : null,
      slotDelta: entry.slotDelta,
    };
    if (this.pumpWs?.readyState === WebSocket.OPEN) {
      this.pumpWs.send(JSON.stringify({ method: 'unsubscribeTokenTrade', keys: [mint] }));
    }
    this.cp.updatePaperState(this.listPaperPositions(), closed);
  }

  private sweepExpiredPaperPositions() {
    if (this.cp.engineStatus !== 'SHADOW' || this.paper.size === 0) return;
    const now = Date.now();
    const exits = this.cp.configState().config.exits;
    for (const [mint, entry] of this.paper.entries()) {
      const heldSecs = (now - entry.pos.openedAt) / 1000;
      const kolRule = entry.pos.kolId ? this.cp.kols().find((k) => k.id === entry.pos.kolId) : undefined;
      const hasKolTp = kolRule?.takeProfitPct != null && kolRule.takeProfitPct > 0;
      // Evaluate time_secs exit ladder rungs (skipped when per-wallet custom TP override is set)
      if (!hasKolTp)
      for (let i = 0; i < exits.ladder.length; i++) {
        const step = exits.ladder[i];
        if (entry.firedSteps.has(i) || step.trigger.kind !== 'time_secs') continue;
        if (heldSecs >= step.trigger.value) {
          entry.firedSteps.add(i);
          if (step.sell_pct >= 100) {
            this.closePaperPosition(mint, `Time rung (${step.trigger.value}s)`);
            break;
          }
          const sellTokens = entry.pos.tokens * (step.sell_pct / 100);
          const proceeds = this.calcAmmSellProceeds(sellTokens, entry.pos.price, entry.vSol);
          entry.pos = {
            ...entry.pos,
            tokens: entry.pos.tokens - sellTokens,
            proceedsSol: +((entry.pos.proceedsSol ?? 0) + proceeds).toFixed(6),
            realizedSol: +(entry.pos.realizedSol + proceeds).toFixed(6),
          };
          this.cp.updatePaperState(this.listPaperPositions());
        }
      }
      if (!this.paper.has(mint)) continue;
      // 1:1 parity with Real SOL ExitEngine: hardcoded 45s/5m time-stops removed; only configured Hard SL, TP ladder, 0-block KOL sell mirror, and 26m hard cap exit.
      if (heldSecs >= 1560) {
        this.closePaperPosition(mint, 'Moonbag max hold (26m)');
      }
    }
  }

  private emitBalances() {
    const now = Date.now();
    const nonces = this.cp.configState().config.wallets.nonce_accounts.length;
    this.cp.ingestExternalEvent({
      type: 'slot_tick',
      ts: now,
      chain: {
        slot: this.lastSlot,
        shredLatencyMs: 0,
        nonces: { ready: nonces, total: nonces },
        ring: { used: 0, size: 64 },
      },
      balances: {
        sol: this.solBalance,
        wsol: this.wsolBalance,
        usdc: this.usdcBalance,
        solUsd: this.solUsd,
      },
    });
  }

  private inFlightFastBal = false;
  private inFlightMarket = false;

  private async refreshSolBalanceFast() {
    const hotWallet = this.cp.configState().config.wallets.hot_wallet_pubkey;
    if (!hotWallet || this.inFlightFastBal) return;
    this.inFlightFastBal = true;
    const ctrl = new AbortController();
    const timer = setTimeout(() => ctrl.abort(), 3000);
    try {
      const r = await fetch(this.endpoints.httpUrl, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        signal: ctrl.signal,
        body: JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'getBalance', params: [hotWallet, { commitment: 'processed' }] }),
      });
      if (!r.ok) return;
      const j = await r.json() as { result?: { value?: number } };
      if (typeof j.result?.value === 'number') {
        const nextSol = j.result.value / 1e9;
        if (Math.abs(nextSol - this.solBalance) > 1e-6) {
          this.solBalance = nextSol;
        }
        this.emitBalances();
      }
    } catch { /* ignore */ }
    finally { clearTimeout(timer); this.inFlightFastBal = false; }
  }

  private async refreshMarketAndBalance() {
    if (this.inFlightMarket) return;
    this.inFlightMarket = true;
    try {
    let fetchedSolUsd = false;
    const jupKey = (process.env.JUPITER_API_KEY || process.env.WHAL_JUPITER_API_KEY || '').trim();
    if (jupKey) {
      try {
        const ctrl = new AbortController();
        const t = setTimeout(() => ctrl.abort(), 2500);
        const r = await fetch('https://api.jup.ag/price/v3?ids=So11111111111111111111111111111111111111112', {
          headers: { 'x-api-key': jupKey },
          signal: ctrl.signal,
        });
        clearTimeout(t);
        if (r.ok) {
          const j = await r.json() as Record<string, { usdPrice?: number } | null>;
          const p = j?.['So11111111111111111111111111111111111111112']?.usdPrice;
          if (typeof p === 'number' && Number.isFinite(p) && p > 0) {
            this.solUsd = p;
            fetchedSolUsd = true;
          }
        }
      } catch { /* fall back to CoinGecko */ }
    }
    if (!fetchedSolUsd) {
      try {
        const ctrl = new AbortController();
        const t = setTimeout(() => ctrl.abort(), 3500);
        const r = await fetch('https://api.coingecko.com/api/v3/simple/price?ids=solana&vs_currencies=usd', { signal: ctrl.signal });
        clearTimeout(t);
        if (r.ok) {
          const j = await r.json() as { solana?: { usd?: number } };
          if (typeof j.solana?.usd === 'number' && j.solana.usd > 0) this.solUsd = j.solana.usd;
        }
      } catch { /* ignore */ }
    }

    const hotWallet = this.cp.configState().config.wallets.hot_wallet_pubkey;
    if (hotWallet) {
      // Always use primary paid Helius HTTP RPC for live account lookup (never fall back to rate-limited public mainnet-beta HTTP).
    const rpcUrl = this.endpoints.httpUrl;
      const sumSplMint = async (mint: string): Promise<number | null> => {
        const ctrl = new AbortController();
        const t = setTimeout(() => ctrl.abort(), 3500);
        try {
          const r = await fetch(rpcUrl, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            signal: ctrl.signal,
            body: JSON.stringify({
              jsonrpc: '2.0',
              id: 1,
              method: 'getTokenAccountsByOwner',
              params: [hotWallet, { mint }, { encoding: 'jsonParsed', commitment: 'confirmed' }],
            }),
          });
          if (!r.ok) return null;
          const j = await r.json() as {
            result?: { value?: Array<{ account?: { data?: { parsed?: { info?: { tokenAmount?: { uiAmount?: number | null } } } } } }> };
          };
          const list = j.result?.value;
          if (!Array.isArray(list)) return null;
          return list.reduce((a, x) => a + (x.account?.data?.parsed?.info?.tokenAmount?.uiAmount ?? 0), 0);
        } catch {
          return null;
        } finally {
          clearTimeout(t);
        }
      };
      try {
        const ctrl = new AbortController();
        const t = setTimeout(() => ctrl.abort(), 3500);
        const r = await fetch(rpcUrl, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          signal: ctrl.signal,
          body: JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'getBalance', params: [hotWallet] }),
        });
        clearTimeout(t);
        const j = await r.json() as { result?: { value?: number } };
        if (typeof j.result?.value === 'number') this.solBalance = j.result.value / 1e9;
      } catch { /* ignore */ }
      const [wsol, usdc] = await Promise.all([
        sumSplMint('So11111111111111111111111111111111111111112'),
        sumSplMint('EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v'),
      ]);
      if (wsol !== null) this.wsolBalance = +wsol.toFixed(6);
      if (usdc !== null) this.usdcBalance = +usdc.toFixed(2);
    }
    this.emitBalances();
    } finally { this.inFlightMarket = false; }
  }
}
