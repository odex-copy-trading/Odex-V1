// Automated Bot Health Watchdog & Email / Webhook / Push Alert Engine (zero external npm dependencies).
// Monitors RPC/API token expiry (401/403/429 & unreachable), engine disconnects, circuit breakers, kill switch,
// low hot-wallet SOL balance, and stale chain feed; delivers via Resend HTTPS API or native Node SMTP (TLS/STARTTLS).
import dns from 'node:dns/promises';
import net from 'node:net';
import tls from 'node:tls';
import { z } from 'zod';
import type { CloudSync } from './cloud-sync';
import type { ControlPlane } from './control';
import type { Db } from './db';
import type { SecretStore } from './secrets';

export type AlertProvider = 'resend' | 'smtp';
export type AlertKind = 'rpc_auth' | 'engine_down' | 'circuit_breaker' | 'low_balance' | 'stale_feed' | 'test';
export type AlertSeverity = 'critical' | 'warn' | 'info';

export interface AlertConfig {
  enabled: boolean;
  provider: AlertProvider;
  toEmail: string;
  fromEmail: string;
  smtpHost: string;
  smtpPort: number;
  smtpUser: string;
  smtpSecure: boolean;
  webhookUrl: string;
  cooldownMin: number;
  lowBalanceSol: number;
  rules: {
    rpcAuth: boolean;
    engineDown: boolean;
    circuitBreaker: boolean;
    lowBalance: boolean;
    staleFeed: boolean;
  };
}

export interface AlertHistoryItem {
  id: string;
  ts: number;
  kind: AlertKind;
  severity: AlertSeverity;
  title: string;
  message: string;
  emailSent: boolean;
  emailError?: string;
}

export interface AlertStateResponse {
  config: AlertConfig;
  secretSet: boolean;
  history: AlertHistoryItem[];
  health: {
    lastCheckAt: number | null;
    rpcOk: boolean | null;
    rpcStatus: string;
  };
}

const DEFAULT_ALERT_CONFIG: AlertConfig = {
  enabled: false,
  provider: 'resend',
  toEmail: '',
  fromEmail: 'Odex Bot Alerts <onboarding@resend.dev>',
  smtpHost: 'smtp.gmail.com',
  smtpPort: 587,
  smtpUser: '',
  smtpSecure: false,
  webhookUrl: '',
  cooldownMin: 15,
  lowBalanceSol: 0.05,
  rules: {
    rpcAuth: true,
    engineDown: true,
    circuitBreaker: true,
    lowBalance: true,
    staleFeed: true,
  },
};

const noCrLf = (s: string) => !/[\r\n]/.test(s);
const safeStr = (max: number) => z.string().trim().max(max).refine(noCrLf, 'Line breaks are not allowed');

export const AlertConfigPatch = z.object({
  enabled: z.boolean().optional(),
  provider: z.enum(['resend', 'smtp']).optional(),
  toEmail: safeStr(320).optional(),
  fromEmail: safeStr(320).optional(),
  smtpHost: safeStr(255).optional(),
  smtpPort: z.number().int().min(1).max(65535).optional(),
  smtpUser: safeStr(320).optional(),
  smtpSecure: z.boolean().optional(),
  webhookUrl: safeStr(1024).refine((u) => !u || /^https:\/\//i.test(u), 'Webhook URL must use https://').optional(),
  cooldownMin: z.number().int().min(1).max(1440).optional(),
  lowBalanceSol: z.number().min(0).max(1000).optional(),
  secret: z.string().max(4096).optional(),
  clearSecret: z.boolean().optional(),
  rules: z.object({
    rpcAuth: z.boolean(),
    engineDown: z.boolean(),
    circuitBreaker: z.boolean(),
    lowBalance: z.boolean(),
    staleFeed: z.boolean(),
  }).partial().optional(),
}).strict();

const META_CFG_KEY = 'alerts_config_v1';
const META_HIST_KEY = 'alerts_history_v1';
const SECRET_ID = 'alerts.email_secret';

function isPrivateOrLoopbackIp(ip: string): boolean {
  const raw = ip.trim().toLowerCase();
  let lower = raw;
  if (net.isIPv6(raw)) {
    try {
      // WHATWG URL normalizes expanded IPv6 (e.g. 0:0:0:0:0:0:0:1 -> ::1, 0:0:0:0:0:ffff:127.0.0.1 -> ::ffff:7f00:1)
      lower = new URL(`http://[${raw}]`).hostname.slice(1, -1).toLowerCase();
    } catch {
      return true;
    }
  }
  if (lower.startsWith('::ffff:')) {
    const tail = lower.slice(7);
    if (net.isIPv4(tail)) return isPrivateOrLoopbackIp(tail);
    // Hex form from WHATWG URL canonicalizer (e.g. 7f00:1 -> 127.0.0.1)
    const parts = tail.split(':');
    if (parts.length === 2) {
      const hi = parseInt(parts[0], 16);
      const lo = parseInt(parts[1], 16);
      if (Number.isFinite(hi) && Number.isFinite(lo)) {
        const v4 = `${(hi >> 8) & 0xff}.${hi & 0xff}.${(lo >> 8) & 0xff}.${lo & 0xff}`;
        return isPrivateOrLoopbackIp(v4);
      }
    }
    return true;
  }
  if (net.isIPv4(lower)) {
    const [a, b] = lower.split('.').map(Number);
    if (a === 0 || a === 10 || a === 127) return true;
    if (a === 169 && b === 254) return true;
    if (a === 172 && b >= 16 && b <= 31) return true;
    if (a === 192 && b === 168) return true;
    if (a === 100 && b >= 64 && b <= 127) return true;
    return false;
  }
  if (net.isIPv6(lower)) {
    if (lower === '::1' || lower === '::') return true;
    if (/^(fc|fd|fe8|fe9|fea|feb)/i.test(lower)) return true;
    return false;
  }
  return true;
}

/** SSRF protection: ensures target hostname resolves exclusively to public IPs. */
async function assertPublicHost(hostname: string): Promise<void> {
  const clean = hostname.replace(/^\[|\]$/g, '').trim();
  if (!clean) throw new Error('Host is empty');
  if (net.isIP(clean)) {
    if (isPrivateOrLoopbackIp(clean)) throw new Error(`Blocked private/loopback host: ${clean}`);
    return;
  }
  if (clean.toLowerCase() === 'localhost' || clean.toLowerCase().endsWith('.local')) {
    throw new Error(`Blocked local hostname: ${clean}`);
  }
  const addrs = await dns.lookup(clean, { all: true });
  if (!addrs.length) throw new Error(`Could not resolve host: ${clean}`);
  for (const a of addrs) {
    if (isPrivateOrLoopbackIp(a.address)) {
      throw new Error(`Blocked private IP resolution for ${clean}`);
    }
  }
}

function extractBareEmail(addr: string): string {
  const m = addr.match(/<([^>]+)>/);
  const bare = (m ? m[1] : addr).replace(/[\r\n]/g, '').trim();
  return /^[^\s@<>]+@[^\s@<>]+\.[^\s@<>]+$/.test(bare) ? bare : '';
}

function parseRecipients(raw: string): string[] {
  return raw
    .split(',')
    .map((s) => extractBareEmail(s))
    .filter(Boolean);
}

function encodeRfc2047Subject(subject: string): string {
  const clean = subject.replace(/[\r\n]+/g, ' ').trim();
  if (/^[\x20-\x7E]*$/.test(clean)) return clean;
  return `=?UTF-8?B?${Buffer.from(clean, 'utf8').toString('base64')}?=`;
}

/** Minimal native Node SMTP client supporting SMTPS (465) and mandatory STARTTLS (587) with AUTH LOGIN. */
async function sendViaSmtp(opts: {
  host: string;
  port: number;
  secure: boolean;
  user: string;
  pass: string;
  from: string;
  to: string;
  subject: string;
  text: string;
}): Promise<void> {
  await assertPublicHost(opts.host);

  const connectRaw = (): Promise<net.Socket | tls.TLSSocket> =>
    new Promise((resolve, reject) => {
      const sock = opts.secure
        ? tls.connect({ host: opts.host, port: opts.port, servername: opts.host, timeout: 12_000 })
        : net.connect({ host: opts.host, port: opts.port, timeout: 12_000 });
      const onErr = (e: Error) => { cleanup(); sock.destroy(); reject(e); };
      const onTimeout = () => { cleanup(); sock.destroy(); reject(new Error('SMTP connection timed out')); };
      const onClose = () => { cleanup(); reject(new Error('SMTP socket closed before connect')); };
      const cleanup = () => {
        sock.off('error', onErr);
        sock.off('timeout', onTimeout);
        sock.off('close', onClose);
      };
      sock.once('error', onErr);
      sock.once('timeout', onTimeout);
      sock.once('close', onClose);
      sock.once(opts.secure ? 'secureConnect' : 'connect', () => {
        cleanup();
        sock.setTimeout(0);
        resolve(sock);
      });
    });

  let sock = await connectRaw();
  let encrypted = opts.secure;
  let buf = '';

  const tryParseResp = (): { code: number; text: string } | null => {
    const lines = buf.split(/\r?\n/);
    for (let i = 0; i < lines.length - 1; i++) {
      const line = lines[i];
      if (/^\d{3}(?: |$)/.test(line)) {
        const consumed = lines.slice(0, i + 1).join('\n');
        buf = lines.slice(i + 1).join('\n');
        return { code: Number(line.slice(0, 3)), text: consumed };
      }
    }
    return null;
  };

  const readResp = (): Promise<{ code: number; text: string }> => {
    const immediate = tryParseResp();
    if (immediate) return Promise.resolve(immediate);
    return new Promise((resolve, reject) => {
      const onData = (chunk: Buffer) => {
        buf += chunk.toString('utf8');
        const parsed = tryParseResp();
        if (parsed) {
          cleanup();
          resolve(parsed);
        }
      };
      const onErr = (e: Error) => { cleanup(); reject(e); };
      const onClose = () => { cleanup(); reject(new Error('SMTP socket closed unexpectedly')); };
      const timer = setTimeout(() => { cleanup(); reject(new Error('SMTP response timed out')); }, 12_000);
      const cleanup = () => {
        clearTimeout(timer);
        sock.off('data', onData);
        sock.off('error', onErr);
        sock.off('close', onClose);
      };
      sock.on('data', onData);
      sock.once('error', onErr);
      sock.once('close', onClose);
    });
  };

  const cmd = async (line: string, expected: number[]) => {
    sock.write(line + '\r\n');
    const r = await readResp();
    if (!expected.includes(r.code)) {
      throw new Error(`SMTP ${r.code}: ${r.text.split(/\r?\n/).pop() || 'error'}`);
    }
    return r;
  };

  try {
    const greet = await readResp();
    if (greet.code !== 220) throw new Error(`SMTP greeting ${greet.code}`);
    const ehlo = await cmd('EHLO odex-bot.local', [250]);

    if (!opts.secure && /STARTTLS/i.test(ehlo.text)) {
      await cmd('STARTTLS', [220]);
      sock = await new Promise<tls.TLSSocket>((resolve, reject) => {
        const tlsSock = tls.connect({ socket: sock, servername: opts.host });
        const timer = setTimeout(() => { cleanup(); tlsSock.destroy(); reject(new Error('SMTP STARTTLS handshake timed out')); }, 12_000);
        const onErr = (e: Error) => { cleanup(); tlsSock.destroy(); reject(e); };
        const onClose = () => { cleanup(); reject(new Error('SMTP socket closed during STARTTLS')); };
        const cleanup = () => {
          clearTimeout(timer);
          tlsSock.off('error', onErr);
          tlsSock.off('close', onClose);
        };
        tlsSock.once('error', onErr);
        tlsSock.once('close', onClose);
        tlsSock.once('secureConnect', () => {
          cleanup();
          resolve(tlsSock);
        });
      });
      encrypted = true;
      buf = '';
      await cmd('EHLO odex-bot.local', [250]);
    }

    if (opts.user && opts.pass) {
      if (!encrypted) {
        throw new Error('Refusing to send SMTP credentials over an unencrypted connection (STARTTLS not offered)');
      }
      await cmd('AUTH LOGIN', [334]);
      await cmd(Buffer.from(opts.user, 'utf8').toString('base64'), [334]);
      await cmd(Buffer.from(opts.pass, 'utf8').toString('base64'), [235]);
    }

    const fromAddr = extractBareEmail(opts.from);
    const recipients = parseRecipients(opts.to);
    if (!fromAddr) throw new Error('Invalid sender (From) email address');
    if (!recipients.length) throw new Error('No valid recipient email configured');

    await cmd(`MAIL FROM:<${fromAddr}>`, [250]);
    for (const rcpt of recipients) {
      await cmd(`RCPT TO:<${rcpt}>`, [250, 251]);
    }
    await cmd('DATA', [354]);

    const cleanFrom = opts.from.replace(/[\r\n]+/g, ' ').trim();
    const cleanTo = recipients.join(', ');
    const crlfBody = opts.text.replace(/\r\n|\r|\n/g, '\r\n').replace(/(^|\r\n)\./g, '$1..');

    const body = [
      `From: ${cleanFrom}`,
      `To: ${cleanTo}`,
      `Subject: ${encodeRfc2047Subject(opts.subject)}`,
      `Date: ${new Date().toUTCString()}`,
      'MIME-Version: 1.0',
      'Content-Type: text/plain; charset=utf-8',
      '',
      crlfBody,
      '.',
    ].join('\r\n');
    await cmd(body, [250]);
    await cmd('QUIT', [221]).catch(() => {});
  } finally {
    sock.destroy();
  }
}

export class AlertService {
  private cfg: AlertConfig;
  private history: AlertHistoryItem[] = [];
  private lastSentByKind = new Map<string, number>();
  private timer: ReturnType<typeof setInterval> | null = null;
  private bootCheckTimer: ReturnType<typeof setTimeout> | null = null;
  private inFlightCheck = false;
  private consecutiveRpcFailures = 0;
  private startedAt = Date.now();
  private lastSlotSeenAt = Date.now();
  private lastSlotValue = 0;
  private hasSeenBalance = false;
  private health = { lastCheckAt: null as number | null, rpcOk: null as boolean | null, rpcStatus: 'Not checked yet' };
  private telemetryListener: ((e: { type: string; breaker?: string; reason?: string; status?: string; chain?: { slot?: number }; balances?: { sol?: number; solUsd?: number } }) => void) | null = null;

  constructor(
    private db: Db,
    private secrets: SecretStore,
    private cp: ControlPlane,
    private cloud?: CloudSync,
  ) {
    this.cfg = this.loadConfig();
    this.history = this.loadHistory();
  }

  private loadConfig(): AlertConfig {
    const raw = this.db.getMeta(META_CFG_KEY);
    if (!raw) return structuredClone(DEFAULT_ALERT_CONFIG);
    try {
      const parsed = JSON.parse(raw) as Partial<AlertConfig>;
      return {
        ...DEFAULT_ALERT_CONFIG,
        ...parsed,
        rules: { ...DEFAULT_ALERT_CONFIG.rules, ...(parsed.rules ?? {}) },
      };
    } catch {
      return structuredClone(DEFAULT_ALERT_CONFIG);
    }
  }

  private loadHistory(): AlertHistoryItem[] {
    const raw = this.db.getMeta(META_HIST_KEY);
    if (!raw) return [];
    try {
      const parsed = JSON.parse(raw);
      return Array.isArray(parsed) ? (parsed as AlertHistoryItem[]).slice(0, 50) : [];
    } catch {
      return [];
    }
  }

  private saveConfig() {
    const str = JSON.stringify(this.cfg);
    this.db.setMeta(META_CFG_KEY, str);
    // Strip webhookUrl (which may embed Discord/Slack bearer tokens) when mirroring to Supabase.
    const cloudSafe = JSON.stringify({ ...this.cfg, webhookUrl: '' });
    this.cloud?.syncMeta(META_CFG_KEY, cloudSafe);
  }

  private saveHistory() {
    const str = JSON.stringify(this.history.slice(0, 50));
    this.db.setMeta(META_HIST_KEY, str);
    this.cloud?.syncMeta(META_HIST_KEY, str);
  }

  state(): AlertStateResponse {
    return {
      config: structuredClone(this.cfg),
      secretSet: this.secrets.has(SECRET_ID),
      history: this.history.slice(0, 50),
      health: { ...this.health },
    };
  }

  updateConfig(patch: z.infer<typeof AlertConfigPatch>): AlertStateResponse {
    const { secret, clearSecret, rules, ...rest } = patch;
    this.cfg = {
      ...this.cfg,
      ...rest,
      rules: rules ? { ...this.cfg.rules, ...rules } : this.cfg.rules,
    };
    if (clearSecret) {
      this.secrets.clearInternal(SECRET_ID);
    } else if (typeof secret === 'string' && secret.trim().length > 0) {
      this.secrets.setInternal(SECRET_ID, secret.trim());
    }
    this.saveConfig();
    return this.state();
  }

  clearHistory() {
    this.history = [];
    this.saveHistory();
    return { ok: true };
  }

  start() {
    this.startedAt = Date.now();
    this.telemetryListener = (e) => {
      if (e.type === 'slot_tick') {
        const s = e.chain?.slot ?? 0;
        if (s > this.lastSlotValue) {
          this.lastSlotValue = s;
          this.lastSlotSeenAt = Date.now();
        }
        if (e.balances && ((e.balances.solUsd ?? 0) > 0 || (e.balances.sol ?? 0) > 0)) {
          this.hasSeenBalance = true;
        }
        return;
      }
      if (e.type === 'circuit_breaker_tripped') {
        if (e.breaker === 'engine_disconnected') {
          if (this.cfg.rules.engineDown) {
            void this.trigger({
              kind: 'engine_down',
              severity: 'critical',
              title: 'Rust Engine Disconnected',
              message: e.reason || 'The trading engine disconnected from the control plane bridge. Check odex-engine.service on your VPS.',
            }).catch(() => {});
          }
        } else if (this.cfg.rules.circuitBreaker) {
          void this.trigger({
            kind: 'circuit_breaker',
            severity: 'critical',
            title: `Circuit Breaker Tripped (${e.breaker ?? 'safety'})`,
            message: e.reason || 'Safety circuit breaker tripped and auto-paused trading.',
          }).catch(() => {});
        }
        return;
      }
      if (e.type === 'engine_status' && e.status === 'KILLED' && this.cfg.rules.circuitBreaker) {
        void this.trigger({
          kind: 'circuit_breaker',
          severity: 'critical',
          title: 'Emergency Kill Switch Engaged',
          message: e.reason || 'Trading engine entered KILLED state and requires manual re-arm.',
        }).catch(() => {});
      }
    };
    this.cp.on('telemetry', this.telemetryListener);

    // 60s automated watchdog: checks RPC API token validity (401/403/429 & unreachable), low SOL balance, and stale chain feed.
    this.timer = setInterval(() => void this.runHealthCheck().catch(() => {}), 60_000);
    this.timer.unref();
    this.bootCheckTimer = setTimeout(() => void this.runHealthCheck().catch(() => {}), 15_000);
    this.bootCheckTimer.unref();
  }

  stop() {
    if (this.timer) clearInterval(this.timer);
    if (this.bootCheckTimer) clearTimeout(this.bootCheckTimer);
    if (this.telemetryListener) this.cp.off('telemetry', this.telemetryListener);
    this.timer = null;
    this.bootCheckTimer = null;
    this.telemetryListener = null;
  }

  private resolvePrimaryRpcUrl(): string {
    let apiKey: string | null = null;
    try { apiKey = this.secrets.reveal('network.rpc_api_key').toString('utf8').trim() || null; } catch { /* unset */ }
    let base = (this.cp.configState().config.network.rpc_primary_url || '').trim();
    if (!base || base.includes('example-provider.com') || base.includes('example.net')) {
      base = apiKey ? 'https://mainnet.helius-rpc.com' : 'https://api.mainnet-beta.solana.com';
    }
    if (apiKey) {
      try {
        const u = new URL(base);
        if (u.hostname.includes('alchemy.com') && (u.pathname === '/' || u.pathname === '/v2' || u.pathname === '/v2/')) {
          u.pathname = `/v2/${apiKey}`;
        } else if (!u.searchParams.has('api-key') && !u.href.includes(apiKey)) {
          u.searchParams.set('api-key', apiKey);
        }
        return u.toString();
      } catch { /* keep base */ }
    }
    return base;
  }

  async runHealthCheck() {
    if (this.inFlightCheck) return;
    this.inFlightCheck = true;
    try {
      const now = Date.now();
      this.health.lastCheckAt = now;

      // 1. Probe primary RPC endpoint for expired/invalid API token (401/403), rate-limit/quota (429), or unreachable host
      const rpcUrl = this.resolvePrimaryRpcUrl();
      const ctrl = new AbortController();
      const t = setTimeout(() => ctrl.abort(), 5_000);
      try {
        const r = await fetch(rpcUrl, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          signal: ctrl.signal,
          body: JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'getSlot', params: [{ commitment: 'processed' }] }),
        });

        if (r.status === 401 || r.status === 403 || r.status === 429) {
          this.consecutiveRpcFailures += 1;
          const label = r.status === 429 ? 'rate-limited / quota exhausted (HTTP 429)' : `API token expired or unauthorized (HTTP ${r.status})`;
          this.health.rpcOk = false;
          this.health.rpcStatus = `Error: ${label}`;
          if (this.cfg.rules.rpcAuth) {
            await this.trigger({
              kind: 'rpc_auth',
              severity: 'critical',
              title: `RPC API Token Issue (HTTP ${r.status})`,
              message: `Primary Solana RPC returned ${label}. Please replace your RPC API key or switch to a new API account in Settings -> Network & Ingestion.`,
            });
          }
        } else if (!r.ok) {
          this.consecutiveRpcFailures += 1;
          this.health.rpcOk = false;
          this.health.rpcStatus = `HTTP ${r.status}`;
          if (this.cfg.rules.rpcAuth && this.consecutiveRpcFailures >= 2) {
            await this.trigger({
              kind: 'rpc_auth',
              severity: 'warn',
              title: `Primary RPC Error (HTTP ${r.status})`,
              message: `Primary Solana RPC failed with HTTP ${r.status}. Check your RPC provider account and endpoint in Settings.`,
            });
          }
        } else {
          const j = (await r.json().catch(() => ({}))) as { error?: { code?: number; message?: string }; result?: number };
          if (j.error) {
            this.consecutiveRpcFailures += 1;
            const msg = j.error.message || `RPC error ${j.error.code ?? ''}`;
            this.health.rpcOk = false;
            this.health.rpcStatus = msg;
            if (this.cfg.rules.rpcAuth && /auth|key|limit|quota|credit|unauthoriz|forbid|expired/i.test(msg)) {
              await this.trigger({
                kind: 'rpc_auth',
                severity: 'critical',
                title: 'RPC API Key / Quota Error',
                message: `Primary Solana RPC rejected requests: "${msg}". Please rotate your API key or top up your RPC provider account.`,
              });
            }
          } else {
            this.consecutiveRpcFailures = 0;
            this.health.rpcOk = true;
            this.health.rpcStatus = `Healthy (slot ${j.result ?? 'ok'})`;
          }
        }
      } catch (e) {
        this.consecutiveRpcFailures += 1;
        this.health.rpcOk = false;
        this.health.rpcStatus = `Unreachable (${(e as Error).message})`;
        if (this.cfg.rules.rpcAuth && this.consecutiveRpcFailures >= 2) {
          await this.trigger({
            kind: 'rpc_auth',
            severity: 'critical',
            title: 'Primary Solana RPC Unreachable',
            message: `Primary Solana RPC failed ${this.consecutiveRpcFailures} consecutive health checks (${(e as Error).message}). Verify your RPC endpoint & API key in Settings.`,
          });
        }
      } finally {
        clearTimeout(t);
      }

      // 2. Low hot-wallet SOL balance check (only in RUNNING mode, including 0 SOL after balance snapshot seen)
      const status = this.cp.engineStatus;
      const bal = this.cp.currentBalances();
      const activeMode = status === 'RUNNING' || status === 'SHADOW';
      if (this.cfg.rules.lowBalance && status === 'RUNNING' && this.cfg.lowBalanceSol > 0 && (this.hasSeenBalance || (bal.solUsd ?? 0) > 0)) {
        const liquidSol = (bal.sol ?? 0) + (bal.wsol ?? 0);
        if (liquidSol < this.cfg.lowBalanceSol) {
          await this.trigger({
            kind: 'low_balance',
            severity: 'warn',
            title: `Low Bot Wallet Balance (${liquidSol.toFixed(4)} SOL)`,
            message: `Hot wallet liquid balance (${liquidSol.toFixed(4)} SOL) dropped below your ${this.cfg.lowBalanceSol} SOL alert threshold while Live Mode is RUNNING.`,
          });
        }
      }

      // 3. Stale chain feed check (only when RUNNING or SHADOW; catches both boot failure >120s and mid-run stalls >90s)
      if (this.cfg.rules.staleFeed && activeMode) {
        if (this.lastSlotValue > 0 && now - this.lastSlotSeenAt > 90_000) {
          const silentSec = Math.round((now - this.lastSlotSeenAt) / 1000);
          await this.trigger({
            kind: 'stale_feed',
            severity: 'critical',
            title: `Solana Slot Feed Stale (${silentSec}s)`,
            message: `No new Solana slot has been received for ${silentSec} seconds (stuck at #${this.lastSlotValue}). Check your RPC WebSocket, LocalShred proxy, and API token.`,
          });
        } else if (this.lastSlotValue === 0 && now - this.startedAt > 120_000) {
          await this.trigger({
            kind: 'stale_feed',
            severity: 'critical',
            title: 'Solana Slot Feed Never Connected',
            message: 'No Solana slots have been received since startup (>120s). Check your RPC API key and WebSocket endpoint in Settings.',
          });
        }
      }
    } finally {
      this.inFlightCheck = false;
    }
  }

  async sendTest(): Promise<{ ok: boolean; item: AlertHistoryItem; error?: string; toEmail: string }> {
    const item = await this.trigger(
      {
        kind: 'test',
        severity: 'info',
        title: 'Odex Bot Test Alert',
        message: `Test notification triggered from Odex Bot Alerts at ${new Date().toISOString()}. If you received this email, your bot health alerts (API token expiry, engine disconnect, low balance, circuit breakers) are working.`,
      },
      true,
    );
    return { ok: item.emailSent, item, error: item.emailError, toEmail: this.cfg.toEmail };
  }

  async trigger(
    input: { kind: AlertKind; severity: AlertSeverity; title: string; message: string },
    bypassCooldown = false,
  ): Promise<AlertHistoryItem> {
    const now = Date.now();
    const cooldownMs = Math.max(1, this.cfg.cooldownMin) * 60_000;
    const prev = this.lastSentByKind.get(input.kind) ?? 0;
    if (!bypassCooldown && now - prev < cooldownMs) {
      return {
        id: `al_skip_${now.toString(36)}`,
        ts: now,
        ...input,
        emailSent: false,
        emailError: 'Cooldown active',
      };
    }
    // Stamp cooldown optimistically before async I/O to prevent concurrent duplicates & spam when email is disabled.
    if (!bypassCooldown) {
      this.lastSentByKind.set(input.kind, now);
    }

    let emailSent = false;
    let webhookSent = false;
    let emailError: string | undefined;

    if (this.cfg.enabled || bypassCooldown) {
      const recipients = parseRecipients(this.cfg.toEmail);
      const from = this.cfg.fromEmail.trim() || 'Odex Bot Alerts <onboarding@resend.dev>';
      const hook = this.cfg.webhookUrl.trim();
      const hasWebhook = Boolean(hook && /^https:\/\//i.test(hook));
      let secret = '';
      try { secret = this.secrets.reveal(SECRET_ID).toString('utf8').trim(); } catch { /* unset */ }

      if (!recipients.length) {
        if (!hasWebhook) emailError = 'Recipient email is missing or invalid';
      } else if (!secret) {
        if (!hasWebhook) emailError = this.cfg.provider === 'resend' ? 'Resend API key is not set' : 'SMTP password / app password is not set';
      } else {
        const subject = `[Odex Bot · ${input.severity.toUpperCase()}] ${input.title}`;
        const text = `${input.title}\n\n${input.message}\n\nTime (UTC): ${new Date(now).toISOString()}\nEngine Status: ${this.cp.engineStatus}\nRPC Health: ${this.health.rpcStatus}`;
        try {
          if (this.cfg.provider === 'resend') {
            const ctrl = new AbortController();
            const t = setTimeout(() => ctrl.abort(), 10_000);
            try {
              const r = await fetch('https://api.resend.com/emails', {
                method: 'POST',
                headers: {
                  Authorization: `Bearer ${secret}`,
                  'Content-Type': 'application/json',
                },
                signal: ctrl.signal,
                body: JSON.stringify({ from, to: recipients, subject, text }),
              });
              if (!r.ok) {
                const errText = await r.text().catch(() => `HTTP ${r.status}`);
                throw new Error(`Resend HTTP ${r.status}: ${errText.slice(0, 180)}`);
              }
              emailSent = true;
            } finally {
              clearTimeout(t);
            }
          } else {
            if (!this.cfg.smtpHost.trim() || !this.cfg.smtpUser.trim()) {
              throw new Error('SMTP host and username are required');
            }
            await sendViaSmtp({
              host: this.cfg.smtpHost.trim(),
              port: this.cfg.smtpPort || 587,
              secure: this.cfg.smtpSecure,
              user: this.cfg.smtpUser.trim(),
              pass: secret,
              from,
              to: recipients.join(', '),
              subject,
              text,
            });
            emailSent = true;
          }
        } catch (e) {
          emailError = (e as Error).message || 'Email delivery failed';
          console.warn(`[alerts] Email delivery failed (${input.kind}):`, emailError);
        }
      }

      // Optional Discord / Slack / custom webhook push notification (HTTPS + SSRF-checked + timeout)
      if (hasWebhook) {
        const ctrl = new AbortController();
        const t = setTimeout(() => ctrl.abort(), 6_000);
        try {
          const u = new URL(hook);
          await assertPublicHost(u.hostname);
          const r = await fetch(hook, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            redirect: 'error',
            signal: ctrl.signal,
            body: JSON.stringify({
              content: `**[Odex Bot · ${input.severity.toUpperCase()}] ${input.title}**\n${input.message}`,
              text: `[Odex Bot · ${input.severity.toUpperCase()}] ${input.title}\n${input.message}`,
            }),
          });
          if (r.ok) webhookSent = true;
          else if (!emailError) emailError = `Webhook HTTP ${r.status}`;
        } catch (e) {
          if (!emailError) emailError = `Webhook failed: ${(e as Error).message}`;
        } finally {
          clearTimeout(t);
        }
      }

      const delivered = emailSent || webhookSent;
      if (webhookSent && !emailSent) emailSent = true;
      // On transient delivery failure, downgrade to a short 60s retry backoff instead of waiting the full cooldown.
      if (this.cfg.enabled && !bypassCooldown && !delivered) {
        this.lastSentByKind.set(input.kind, now - cooldownMs + 60_000);
      }
    }

    const item: AlertHistoryItem = {
      id: `al_${now.toString(36)}_${Math.random().toString(36).slice(2, 6)}`,
      ts: now,
      kind: input.kind,
      severity: input.severity,
      title: input.title,
      message: input.message,
      emailSent,
      ...(emailError ? { emailError } : {}),
    };
    this.history = [item, ...this.history].slice(0, 50);
    this.saveHistory();

    // Broadcast live alert over /ws/telemetry so open browser tabs pop a native Push Notification + toast + live history update!
    this.cp.publishAlert(item);
    return item;
  }
}
