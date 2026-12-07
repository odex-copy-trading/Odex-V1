'use client';

import { useCallback, useEffect, useState } from 'react';
import { Bell, Check, Mail, RefreshCw, Send, ShieldAlert, Trash2, TriangleAlert } from '@/components/icons';
import { Button, Card, CardHeader, EmptyState, Field, Input, PageHeader, Select, Toggle, cx } from '@/components/ui';
import { API_URL, useTerminal } from '@/lib/store';
import type { AlertConfig, AlertHistoryItem, AlertProvider, AlertStateResponse } from '@/server/alerts';

const BROWSER_PUSH_KEY = 'odex.browserPush';
const RESEND_DEFAULT_FROM = 'Odex Bot Alerts <onboarding@resend.dev>';

const BLANK_CONFIG: AlertConfig = {
  enabled: false,
  provider: 'resend',
  toEmail: '',
  fromEmail: RESEND_DEFAULT_FROM,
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

function authHeaders(json = false): Record<string, string> {
  let jwt: string | null = null;
  try { jwt = typeof window !== 'undefined' ? sessionStorage.getItem('whal.jwt') : null; } catch { /* ignore */ }
  return {
    ...(jwt ? { Authorization: `Bearer ${jwt}` } : {}),
    ...(json ? { 'Content-Type': 'application/json' } : {}),
  };
}

export function AlertsView() {
  const { state, auth, toast } = useTerminal();
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [testing, setTesting] = useState(false);
  const [cfg, setCfg] = useState<AlertConfig>(BLANK_CONFIG);
  const [dirty, setDirty] = useState(false);
  const [secretSet, setSecretSet] = useState(false);
  const [secretInput, setSecretInput] = useState('');
  const [portInput, setPortInput] = useState('587');
  const [cooldownInput, setCooldownInput] = useState('15');
  const [lowSolInput, setLowSolInput] = useState('0.05');
  const [history, setHistory] = useState<AlertHistoryItem[]>([]);
  const [health, setHealth] = useState<AlertStateResponse['health']>({ lastCheckAt: null, rpcOk: null, rpcStatus: 'Checking…' });
  const [secureCtx, setSecureCtx] = useState(true);
  const [pushSupported, setPushSupported] = useState(false);
  const [pushPerm, setPushPerm] = useState<NotificationPermission>('default');
  const [pushEnabled, setPushEnabled] = useState(true);

  const patchCfg = (next: AlertConfig) => {
    setCfg(next);
    setDirty(true);
  };

  const applyServerState = useCallback((data: AlertStateResponse, overwriteForm = true) => {
    if (overwriteForm) {
      setCfg(data.config);
      setPortInput(String(data.config.smtpPort));
      setCooldownInput(String(data.config.cooldownMin));
      setLowSolInput(String(data.config.lowBalanceSol));
      setDirty(false);
    }
    setSecretSet(data.secretSet);
    setHistory(data.history);
    setHealth(data.health);
  }, []);

  const load = useCallback(async (overwriteForm = true) => {
    try {
      const r = await fetch(`${API_URL}/api/alerts`, { headers: authHeaders() });
      if (r.status === 401) { void auth.logout(); return; }
      if (!r.ok) throw new Error(`HTTP ${r.status}`);
      const data = (await r.json()) as AlertStateResponse;
      applyServerState(data, overwriteForm);
    } catch (e) {
      toast((e as Error).message || 'Could not load alerts settings', 'error');
    } finally {
      setLoading(false);
    }
  }, [applyServerState, auth, toast]);

  useEffect(() => {
    void load(true);
    if (typeof window !== 'undefined') {
      setSecureCtx(Boolean(window.isSecureContext));
      if (window.isSecureContext && 'Notification' in window) {
        setPushSupported(true);
        setPushPerm(Notification.permission);
        try { setPushEnabled(localStorage.getItem(BROWSER_PUSH_KEY) !== '0'); } catch { /* ignore */ }
      }
    }
  }, [load]);

  // Live-update Recent Alerts list whenever an alert_triggered WebSocket event arrives.
  const latestAlert = state.latestAlert;
  useEffect(() => {
    if (!latestAlert) return;
    setHistory((prev) => {
      if (prev.some((x) => x.id === latestAlert.id)) return prev;
      return [latestAlert as AlertHistoryItem, ...prev].slice(0, 50);
    });
  }, [latestAlert]);

  const toggleBrowserPush = async (next: boolean) => {
    if (!secureCtx) {
      toast('Browser Push requires HTTPS. Use Email or Discord/Slack Webhook on plain HTTP.', 'error');
      return;
    }
    if (!pushSupported) {
      toast('Browser push notifications are not supported on this device', 'error');
      return;
    }
    try {
      if (next && Notification.permission !== 'granted') {
        const p = await Notification.requestPermission();
        setPushPerm(p);
        if (p !== 'granted') {
          toast('Browser notification permission was denied', 'error');
          return;
        }
      }
      setPushEnabled(next);
      try { localStorage.setItem(BROWSER_PUSH_KEY, next ? '1' : '0'); } catch { /* ignore */ }
      if (next && Notification.permission === 'granted') {
        try {
          new Notification('Odex Bot Alerts Enabled', { body: 'You will receive instant alerts when something needs attention.', icon: '/logo.png' });
        } catch { /* mobile Chrome requires ServiceWorker; still enabled for toasts */ }
      }
      toast(next ? 'Browser push notifications enabled' : 'Browser push notifications muted', 'ok');
    } catch (e) {
      toast((e as Error).message || 'Could not enable browser push notifications', 'error');
    }
  };

  const buildPayload = (): AlertConfig => {
    const smtpPort = Math.min(65535, Math.max(1, Math.round(Number(portInput)) || 587));
    const cooldownMin = Math.min(1440, Math.max(1, Math.round(Number(cooldownInput)) || 15));
    const lowBalanceSol = Math.min(1000, Math.max(0, Number(lowSolInput) || 0));
    return {
      ...cfg,
      smtpPort,
      smtpSecure: smtpPort === 465,
      cooldownMin,
      lowBalanceSol,
    };
  };

  const persistConfig = async (silent = false): Promise<AlertStateResponse | null> => {
    const normalized = buildPayload();
    const body: Record<string, unknown> = { ...normalized };
    if (secretInput.trim()) body.secret = secretInput.trim();
    const r = await fetch(`${API_URL}/api/alerts`, {
      method: 'PUT',
      headers: authHeaders(true),
      body: JSON.stringify(body),
    });
    if (r.status === 401) { void auth.logout(); return null; }
    const data = await r.json().catch(() => null);
    const fieldErr = data?.fields && typeof data.fields === 'object' ? Object.values(data.fields)[0] : null;
    if (!r.ok) throw new Error(String(fieldErr || data?.error || `Save failed (${r.status})`));
    const res = data as AlertStateResponse;
    applyServerState(res, true);
    setSecretInput('');
    if (!silent) toast('Alert settings saved', 'ok');
    return res;
  };

  const save = async () => {
    setSaving(true);
    try {
      await persistConfig(false);
    } catch (e) {
      toast((e as Error).message || 'Failed to save alert settings', 'error');
    } finally {
      setSaving(false);
    }
  };

  const clearSecret = async () => {
    try {
      const r = await fetch(`${API_URL}/api/alerts`, {
        method: 'PUT',
        headers: authHeaders(true),
        body: JSON.stringify({ clearSecret: true }),
      });
      if (r.status === 401) { void auth.logout(); return; }
      if (!r.ok) throw new Error(`HTTP ${r.status}`);
      const res = (await r.json()) as AlertStateResponse;
      setSecretSet(res.secretSet);
      setSecretInput('');
      toast('Saved email credential cleared', 'info');
    } catch (e) {
      toast((e as Error).message || 'Failed to clear credential', 'error');
    }
  };

  const sendTest = async () => {
    setTesting(true);
    try {
      // Auto-save unsaved edits or a newly entered secret before sending the test alert.
      if (dirty || secretInput.trim()) {
        const saved = await persistConfig(true);
        if (!saved) return;
      }
      const r = await fetch(`${API_URL}/api/alerts/test`, {
        method: 'POST',
        headers: authHeaders(true),
        body: JSON.stringify({}),
      });
      if (r.status === 401) { void auth.logout(); return; }
      const data = (await r.json().catch(() => null)) as { ok?: boolean; error?: string; item?: AlertHistoryItem; toEmail?: string } | null;
      if (!r.ok) throw new Error(data?.error || `HTTP ${r.status}`);
      if (data?.item) {
        setHistory((prev) => [data.item!, ...prev.filter((x) => x.id !== data.item!.id)].slice(0, 50));
      }
      if (data?.ok) {
        toast(`Test email sent to ${data.toEmail || cfg.toEmail}`, 'ok');
      } else {
        toast(data?.error || 'Test alert logged, but email was not sent (check settings)', 'error');
      }
    } catch (e) {
      toast((e as Error).message || 'Test alert failed', 'error');
    } finally {
      setTesting(false);
    }
  };

  const clearHistory = async () => {
    try {
      const r = await fetch(`${API_URL}/api/alerts/history`, { method: 'DELETE', headers: authHeaders() });
      if (r.status === 401) { void auth.logout(); return; }
      if (!r.ok) throw new Error(`HTTP ${r.status}`);
      setHistory([]);
      toast('Alert history cleared', 'ok');
    } catch (e) {
      toast((e as Error).message || 'Could not clear history', 'error');
    }
  };

  const configured = Boolean(!dirty && !secretInput.trim() && cfg.enabled && ((cfg.toEmail.trim() && secretSet) || /^https:\/\//i.test(cfg.webhookUrl.trim())));

  return (
    <div className="mx-auto flex w-full max-w-5xl flex-col gap-5">
      <PageHeader
        title="Email & Push Alerts"
        sub="Automatic email & push notifications when an API token expires, RPC hits 401/403/429, the engine disconnects, or a circuit breaker trips."
        actions={
          <div className="flex flex-wrap items-center gap-2">
            <span className={cx('px-1 text-xs font-medium', configured ? 'text-emerald-400' : 'text-muted')}>
              {configured ? 'Alerts Active' : 'Setup Needed'}
            </span>
            <Button icon={Send} loading={testing} disabled={loading} onClick={() => void sendTest()}>
              Send Test Alert
            </Button>
            <Button variant="primary" icon={Check} loading={saving} disabled={loading} onClick={() => void save()}>
              {dirty || secretInput.trim() ? 'Save Settings*' : 'Save Settings'}
            </Button>
          </div>
        }
      />

      {/* Live Watchdog Health Strip */}
      <Card className="px-4 py-3.5">
        <div className="flex flex-wrap items-center justify-between gap-3 text-sm">
          <div className="flex items-center gap-2.5">
            <span className={cx('size-2.5 rounded-full', health.rpcOk === true ? 'bg-emerald-400' : health.rpcOk === false ? 'bg-rose-400' : 'bg-amber-400')} />
            <span className="font-medium text-fg">Watchdog RPC Status:</span>
            <span className={cx('num text-xs', health.rpcOk === false ? 'text-rose-300' : 'text-fg2')}>{health.rpcStatus}</span>
          </div>
          <div className="flex items-center gap-3 text-xs text-muted">
            {health.lastCheckAt && <span>Last checked {new Date(health.lastCheckAt).toLocaleTimeString('en-GB')}</span>}
            <Button size="sm" variant="ghost" icon={RefreshCw} onClick={() => void load(false)}>Refresh</Button>
          </div>
        </div>
      </Card>

      {/* Email & Push Delivery */}
      <Card>
        <CardHeader
          title="Email & Push Delivery"
          meta={<span className="inline-flex items-center gap-1.5"><Mail className="size-3.5" /> Encrypted credentials · zero plain-text storage</span>}
        />
        <div className="grid gap-5 p-5">
          <div className="grid gap-4 sm:grid-cols-2">
            <div className="flex items-center justify-between gap-3 rounded-xl border border-line bg-card px-4 py-3">
              <div>
                <div className="text-sm font-medium text-fg">Email Alerts</div>
                <div className="text-xs text-muted">Send an email whenever a bot health alert fires.</div>
              </div>
              <Toggle checked={cfg.enabled} onChange={(v) => patchCfg({ ...cfg, enabled: v })} label="Enable email alerts" />
            </div>

            <div className="flex items-center justify-between gap-3 rounded-xl border border-line bg-card px-4 py-3">
              <div>
                <div className="flex items-center gap-2 text-sm font-medium text-fg">
                  <span>Browser Push Notifications</span>
                  <span
                    className={cx(
                      'text-xs font-medium',
                      !secureCtx ? 'text-amber-400' : pushPerm === 'granted' && pushEnabled ? 'text-emerald-400' : pushPerm === 'denied' ? 'text-rose-400' : 'text-muted',
                    )}
                  >
                    {!secureCtx ? 'HTTPS required' : pushPerm === 'granted' && pushEnabled ? 'On' : pushPerm === 'denied' ? 'Blocked' : 'Off'}
                  </span>
                </div>
                <div className="text-xs text-muted">
                  {secureCtx
                    ? 'Instant desktop/mobile notification when an alert triggers.'
                    : 'Browsers block push on plain HTTP. Email & Discord/Slack Webhook work normally.'}
                </div>
              </div>
              <Toggle
                checked={secureCtx && pushSupported && pushPerm === 'granted' && pushEnabled}
                onChange={(v) => void toggleBrowserPush(v)}
                label="Enable browser push notifications"
              />
            </div>
          </div>

          <div className="grid gap-4 sm:grid-cols-2">
            <Field label="Recipient Email (To)" htmlFor="al-to" hint="Comma-separate multiple addresses if needed.">
              <Input
                id="al-to"
                type="email"
                placeholder="you@example.com"
                value={cfg.toEmail}
                onChange={(e) => patchCfg({ ...cfg, toEmail: e.target.value })}
              />
            </Field>
            <Field
              label="Sender Email (From)"
              htmlFor="al-from"
              hint={cfg.provider === 'resend'
                ? 'With Resend free tier, keep onboarding@resend.dev or your verified domain.'
                : 'With Gmail/SMTP, match your SMTP username email address.'}
            >
              <Input
                id="al-from"
                placeholder={cfg.provider === 'resend' ? RESEND_DEFAULT_FROM : 'yourname@gmail.com'}
                value={cfg.fromEmail}
                onChange={(e) => patchCfg({ ...cfg, fromEmail: e.target.value })}
              />
            </Field>
          </div>

          <div className="grid gap-4 sm:grid-cols-2">
            <Field label="Email Provider" htmlFor="al-provider" hint="Resend uses HTTPS (port 443) and works even if your VPS blocks SMTP ports.">
              <Select
                id="al-provider"
                value={cfg.provider}
                onChange={(e) => {
                  const nextProv = e.target.value as AlertProvider;
                  const nextFrom = nextProv === 'smtp' && cfg.fromEmail === RESEND_DEFAULT_FROM && cfg.smtpUser
                    ? cfg.smtpUser
                    : nextProv === 'resend' && !cfg.fromEmail.trim()
                      ? RESEND_DEFAULT_FROM
                      : cfg.fromEmail;
                  patchCfg({ ...cfg, provider: nextProv, fromEmail: nextFrom });
                }}
              >
                <option value="resend">Resend API (Recommended · HTTPS)</option>
                <option value="smtp">SMTP (Gmail App Password / Custom)</option>
              </Select>
            </Field>

            <Field
              label={cfg.provider === 'resend' ? 'Resend API Key' : 'SMTP Password / App Password'}
              htmlFor="al-secret"
              hint={secretSet ? 'Encrypted key is currently saved. Enter a new value to replace it.' : 'Stored encrypted in secrets.enc (never shown again).'}
            >
              <div className="flex gap-2">
                <Input
                  id="al-secret"
                  type="password"
                  autoComplete="new-password"
                  placeholder={secretSet ? '•••••••• (saved — paste to replace)' : cfg.provider === 'resend' ? 're_xxxxxxxxx' : 'App password'}
                  value={secretInput}
                  onChange={(e) => setSecretInput(e.target.value)}
                />
                {secretSet && (
                  <Button variant="ghost" size="sm" onClick={() => void clearSecret()}>Clear</Button>
                )}
              </div>
            </Field>
          </div>

          {cfg.provider === 'smtp' && (
            <div className="grid gap-4 rounded-xl border border-line bg-card p-4 sm:grid-cols-3">
              <Field label="SMTP Host" htmlFor="al-host">
                <Input id="al-host" placeholder="smtp.gmail.com" value={cfg.smtpHost} onChange={(e) => patchCfg({ ...cfg, smtpHost: e.target.value })} />
              </Field>
              <Field label="SMTP Port" htmlFor="al-port" hint="587 (STARTTLS) or 465 (SSL)">
                <Input
                  id="al-port"
                  type="number"
                  value={portInput}
                  onChange={(e) => { setPortInput(e.target.value); setDirty(true); }}
                />
              </Field>
              <Field label="SMTP Username" htmlFor="al-user">
                <Input
                  id="al-user"
                  placeholder="yourname@gmail.com"
                  value={cfg.smtpUser}
                  onChange={(e) => {
                    const user = e.target.value;
                    const nextFrom = cfg.fromEmail === RESEND_DEFAULT_FROM || cfg.fromEmail === cfg.smtpUser ? user : cfg.fromEmail;
                    patchCfg({ ...cfg, smtpUser: user, fromEmail: nextFrom });
                  }}
                />
              </Field>
            </div>
          )}

          <div className="grid gap-4 sm:grid-cols-3">
            <Field label="Optional Webhook URL (HTTPS)" htmlFor="al-hook" hint="Discord / Slack webhook for mobile push alongside email.">
              <Input
                id="al-hook"
                placeholder="https://discord.com/api/webhooks/..."
                value={cfg.webhookUrl}
                onChange={(e) => patchCfg({ ...cfg, webhookUrl: e.target.value })}
              />
            </Field>
            <Field label="Alert Cooldown (minutes)" htmlFor="al-cool" hint="Prevents duplicate emails for the same issue.">
              <Input
                id="al-cool"
                type="number"
                min={1}
                max={1440}
                value={cooldownInput}
                onChange={(e) => { setCooldownInput(e.target.value); setDirty(true); }}
              />
            </Field>
            <Field label="Low SOL Warning (SOL)" htmlFor="al-sol" hint="Email when hot wallet drops below this in Live Mode.">
              <Input
                id="al-sol"
                type="number"
                step="0.01"
                min={0}
                value={lowSolInput}
                onChange={(e) => { setLowSolInput(e.target.value); setDirty(true); }}
              />
            </Field>
          </div>
        </div>
      </Card>

      {/* Alert Triggers */}
      <Card>
        <CardHeader title="What Triggers an Email Alert" meta="Checked automatically every 60s + instant bridge events" />
        <div className="divide-y divide-line">
          {([
            ['rpcAuth', 'API Token Expired / Rate-Limited / Unreachable (401 / 403 / 429)', 'Alerts immediately when your Helius / Alchemy RPC API key expires, is unauthorized, runs out of credits, or goes unreachable and needs a new API account.'],
            ['engineDown', 'Rust Engine Disconnected', 'Alerts if odex-engine drops off the control-plane bridge.'],
            ['circuitBreaker', 'Circuit Breaker / Emergency Kill Switch', 'Alerts when hourly burn cap, hot-wallet ceiling, or Kill Switch pauses trading.'],
            ['lowBalance', 'Low Hot Wallet SOL Balance', 'Alerts in Live Mode when liquid SOL falls below your warning threshold (including 0 SOL).'],
            ['staleFeed', 'Stale Solana Slot Feed (> 90s)', 'Alerts while active (Live/Paper) if no new Solana slot arrives for over 90 seconds.'],
          ] as const).map(([key, title, desc]) => (
            <div key={key} className="flex items-center justify-between gap-4 px-5 py-3.5">
              <div>
                <div className="text-sm font-medium text-fg">{title}</div>
                <div className="text-xs text-muted">{desc}</div>
              </div>
              <Toggle
                checked={cfg.rules[key]}
                onChange={(v) => patchCfg({ ...cfg, rules: { ...cfg.rules, [key]: v } })}
                label={title}
              />
            </div>
          ))}
        </div>
      </Card>

      {/* Alert History */}
      <Card>
        <CardHeader
          title="Recent Alerts"
          meta={`${history.length} recorded`}
          actions={
            history.length > 0 ? (
              <Button size="sm" variant="ghost" icon={Trash2} onClick={() => void clearHistory()}>
                Clear
              </Button>
            ) : null
          }
        />
        {history.length === 0 ? (
          <EmptyState icon={Bell} title="No alerts triggered yet">
            Configure your email above and click <b>Send Test Alert</b> to verify delivery.
          </EmptyState>
        ) : (
          <ul className="divide-y divide-line">
            {history.map((item) => (
              <li key={item.id} className="flex flex-wrap items-start justify-between gap-3 px-5 py-3.5 text-sm">
                <div className="flex items-start gap-3">
                  {item.severity === 'critical' ? (
                    <ShieldAlert className="mt-0.5 size-4 shrink-0 text-rose-400" />
                  ) : item.severity === 'warn' ? (
                    <TriangleAlert className="mt-0.5 size-4 shrink-0 text-amber-400" />
                  ) : (
                    <Bell className="mt-0.5 size-4 shrink-0 text-accent" />
                  )}
                  <div>
                    <div className="font-medium text-fg">{item.title}</div>
                    <div className="mt-0.5 text-xs text-fg2">{item.message}</div>
                    {item.emailError && <div className="mt-1 text-xs text-rose-300">Delivery note: {item.emailError}</div>}
                  </div>
                </div>
                <div className="flex items-center gap-2 text-xs text-muted">
                  <span className={cx('font-medium', item.emailSent ? 'text-emerald-400' : item.emailError ? 'text-rose-400' : 'text-muted')}>
                    {item.emailSent ? 'Email sent' : item.emailError ? 'Email failed' : 'Logged'}
                  </span>
                  <span className="num">{new Date(item.ts).toLocaleString('en-GB', { hour12: false })}</span>
                </div>
              </li>
            ))}
          </ul>
        )}
      </Card>
    </div>
  );
}
