'use client';

import { useEffect, useState } from 'react';
import Link from 'next/link';
import { ArrowUpRight, BarChart3, LoaderCircle } from '@/components/icons';
import { Badge, Button, Modal, cx } from '@/components/ui';
import { fmtSol, fmtUsd, shortKey, tone } from '@/lib/format';
import { API_URL } from '@/lib/store';
import type { Kol } from '@/lib/types';
import type { KolAnalytics, KolBucketStats } from '@/server/db';

const LANDER_LABEL: Record<string, string> = {
  zeroslot: '0slot',
  nozomi: 'Nozomi',
  astralane: 'Astralane',
  jito: 'Jito',
  stellium: 'Stellium',
  landx: 'LandX',
  bloom: 'Bloom',
  glaive: 'Glaive',
  fastlanes: 'FastLanes',
  tpu: 'TPU',
};

function fmtDuration(sec: number | null): string {
  if (sec == null || !Number.isFinite(sec)) return '—';
  if (sec < 60) return `${sec.toFixed(sec < 10 ? 1 : 0)}s`;
  const m = Math.floor(sec / 60);
  const s = Math.round(sec % 60);
  return s > 0 ? `${m}m ${s}s` : `${m}m`;
}

function fmtPct(v: number | null, signed = true): string {
  if (v == null || !Number.isFinite(v)) return '—';
  const sign = signed && v > 0 ? '+' : '';
  return `${sign}${v.toFixed(1)}%`;
}

function StatTile({ label, value, sub, valueClass }: { label: string; value: string; sub?: string; valueClass?: string }) {
  return (
    <div className="rounded-xl border border-line bg-card px-3.5 py-3">
      <div className="text-[0.72rem] font-medium uppercase tracking-wider text-muted">{label}</div>
      <div className={cx('mt-1 text-lg font-semibold tabular-nums', valueClass)}>{value}</div>
      {sub && <div className="mt-0.5 text-[0.75rem] text-muted tabular-nums">{sub}</div>}
    </div>
  );
}

export function KolAnalyticsModal({ kol, onClose }: { kol: Kol; onClose: () => void }) {
  const [data, setData] = useState<KolAnalytics | null>(null);
  const [err, setErr] = useState<string | null>(null);
  const [mode, setMode] = useState<'live' | 'paper'>('live');

  useEffect(() => {
    let active = true;
    setData(null);
    setErr(null);
    const jwt = typeof window !== 'undefined' ? sessionStorage.getItem('whal.jwt') : null;
    fetch(`${API_URL}/api/kols/${encodeURIComponent(kol.id)}/analytics`, {
      headers: jwt ? { Authorization: `Bearer ${jwt}` } : {},
    })
      .then(async (r) => {
        if (!r.ok) throw new Error(`HTTP ${r.status}`);
        return (await r.json()) as KolAnalytics;
      })
      .then((res) => {
        if (!active) return;
        setData(res);
        setMode(res.live.trades > 0 || res.paper.trades === 0 ? 'live' : 'paper');
      })
      .catch((e: unknown) => {
        if (!active) return;
        setErr(e instanceof Error ? e.message : 'Failed to load analytics');
      });
    return () => { active = false; };
  }, [kol.id]);

  const bucket: KolBucketStats | null = data ? data[mode] : null;
  const ex = data?.execution ?? null;
  const landers = ex ? Object.entries(ex.landerWins).sort((a, b) => b[1] - a[1]) : [];

  return (
    <Modal
      open
      onClose={onClose}
      maxWidth="max-w-3xl"
      title={
        <span className="flex items-center gap-2">
          <BarChart3 className="size-4 text-accent" aria-hidden />
          <span>{kol.label}</span>
          <span className="text-xs font-normal text-muted num">{shortKey(kol.pubkey, 5)}</span>
        </span>
      }
    >
      {!data && !err && (
        <div className="flex items-center justify-center gap-2 py-12 text-sm text-muted">
          <LoaderCircle className="size-4 animate-spin" /> Loading accurate stats…
        </div>
      )}
      {err && (
        <div className="rounded-xl border border-rose-500/40 bg-rose-500/10 p-4 text-sm text-rose-300">
          Could not load analytics: {err}
        </div>
      )}
      {data && bucket && ex && (
        <div className="grid gap-4">
          {/* Header bar: Live vs Paper selector + quick link */}
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="inline-flex rounded-lg border border-line bg-card p-0.5 text-xs">
              <button
                type="button"
                onClick={() => setMode('live')}
                className={cx('rounded-md px-3 py-1 font-medium transition', mode === 'live' ? 'bg-raised text-fg' : 'text-muted hover:text-fg')}
              >
                Live ({data.live.trades})
              </button>
              {data.paper.trades > 0 && (
                <button
                  type="button"
                  onClick={() => setMode('paper')}
                  className={cx('rounded-md px-3 py-1 font-medium transition', mode === 'paper' ? 'bg-raised text-fg' : 'text-muted hover:text-fg')}
                >
                  Paper ({data.paper.trades})
                </button>
              )}
            </div>
            <Link
              href={`/?tab=closed&kol=${encodeURIComponent(kol.id)}`}
              className="inline-flex items-center gap-1 text-xs text-fg2 hover:text-accent hover:underline"
            >
              Open full history <ArrowUpRight className="size-3.5" />
            </Link>
          </div>

          {/* 4 Headline KPI cards */}
          <div className="grid grid-cols-2 gap-2.5 sm:grid-cols-4">
            <StatTile
              label={mode === 'live' ? 'Net Realized PnL' : 'Realized PnL'}
              value={`${fmtSol(bucket.realizedSol, 4, true)} SOL`}
              sub={
                mode === 'live' && bucket.estFeesSol > 0
                  ? `${fmtUsd(bucket.realizedUsd, true)} · incl. ${fmtSol(bucket.estFeesSol, 3)} tips`
                  : `${fmtUsd(bucket.realizedUsd, true)} · ROI ${fmtPct(bucket.roiPct)}`
              }
              valueClass={tone(bucket.realizedSol)}
            />
            <StatTile
              label="Win Rate"
              value={bucket.winRatePct == null ? '—' : `${bucket.winRatePct.toFixed(1)}%`}
              sub={`${bucket.wins}W / ${bucket.losses}L · PF ${bucket.profitFactor == null ? '—' : bucket.profitFactor >= 99 ? '∞' : bucket.profitFactor.toFixed(2)}`}
            />
            <StatTile
              label="Avg Hold Time"
              value={fmtDuration(bucket.avgHoldSec)}
              sub={`Vol ${fmtSol(bucket.totalVolumeSol, 3)} SOL`}
            />
            <StatTile
              label="On-Chain Fill Rate"
              value={ex.fillRatePct == null ? '—' : `${ex.fillRatePct.toFixed(0)}%`}
              sub={`${ex.burstsFilled}/${ex.burstsSent} landed · ${ex.signalsTotal} seen`}
            />
          </div>

          {/* Execution, Fees & Slippage */}
          <div className="rounded-xl border border-line bg-card p-3.5">
            <div className="mb-2.5 text-[0.72rem] font-semibold uppercase tracking-wider text-muted">
              Execution, Fees &amp; Slippage
            </div>
            <div className="grid grid-cols-2 gap-3 text-xs sm:grid-cols-4">
              <div>
                <div className="text-muted">Net ROI / gross</div>
                <div className={cx('mt-0.5 font-mono text-sm font-semibold', tone(bucket.realizedSol))}>
                  {fmtPct(bucket.roiPct)}
                </div>
                <div className="text-[0.72rem] text-muted tabular-nums">
                  {fmtSol(bucket.grossRealizedSol, 4, true)} SOL gross
                </div>
              </div>
              <div>
                <div className="text-muted">Avg slot lag</div>
                <div className="mt-0.5 font-mono text-sm font-semibold text-fg">
                  {bucket.avgSlotDelta != null ? `+${bucket.avgSlotDelta.toFixed(1)} slot` : '—'}
                </div>
                <div className="text-[0.72rem] text-muted tabular-nums">
                  {bucket.avgSlotDelta != null ? `~${(bucket.avgSlotDelta * 0.4).toFixed(2)}s after KOL` : 'No measured fills yet'}
                </div>
              </div>
              <div>
                <div className="text-muted">Slippage cap / missed</div>
                <div className="mt-0.5 font-mono text-sm font-semibold text-fg">
                  {ex.configuredSlippagePct.toFixed(1)}% <span className="text-xs font-normal text-muted">max</span>
                </div>
                <div className="text-[0.72rem] text-muted tabular-nums">
                  {ex.burstsUnconfirmed} unconfirmed / reverted
                </div>
              </div>
              <div>
                <div className="text-muted">Avg trader buy</div>
                <div className="mt-0.5 font-mono text-sm font-semibold text-fg">
                  {ex.avgTraderBuySol != null ? `${ex.avgTraderBuySol.toFixed(2)} SOL` : '—'}
                </div>
                <div className="text-[0.72rem] text-muted tabular-nums">
                  {ex.signalsFiltered} filtered · {ex.sellsSeen} sells
                </div>
              </div>
            </div>
            {landers.length > 0 && (
              <div className="mt-3 flex flex-wrap items-center gap-1.5 border-t border-line/70 pt-2.5 text-xs">
                <span className="text-muted">Winning landers:</span>
                {landers.map(([id, cnt]) => (
                  <Badge key={id} mono>{LANDER_LABEL[id] ?? id}: {cnt}</Badge>
                ))}
              </div>
            )}
          </div>

          {/* Return distribution */}
          <div className="grid grid-cols-2 gap-2.5 sm:grid-cols-4">
            <StatTile label="Avg Win" value={fmtPct(bucket.avgWinPct)} valueClass="text-emerald-400" />
            <StatTile label="Avg Loss" value={fmtPct(bucket.avgLossPct)} valueClass="text-rose-400" />
            <StatTile label="Best Trade" value={fmtPct(bucket.bestTradePct)} valueClass={bucket.bestTradePct != null && bucket.bestTradePct >= 0 ? 'text-emerald-400' : 'text-rose-400'} />
            <StatTile label="Worst Trade" value={fmtPct(bucket.worstTradePct)} valueClass={bucket.worstTradePct != null && bucket.worstTradePct >= 0 ? 'text-emerald-400' : 'text-rose-400'} />
          </div>

          <div className="flex justify-end">
            <Button onClick={onClose}>Close</Button>
          </div>
        </div>
      )}
    </Modal>
  );
}
