'use client';

import { useEffect, useMemo, useState } from 'react';
import { Search, Upload, X } from '@/components/icons';
import { Skeleton, cx } from '@/components/ui';
import { kolLabel, useTerminal } from '@/lib/store';
import { fmtSol, fmtUsd, tone } from '@/lib/format';
import { DateRangePicker, PnlCalendarButton, rangeForPreset, type DateRangeValue } from '@/features/overview/DateAndPnlCalendar';
import { ClosedTab, TableSkeleton } from '@/features/overview/tables';

type OutcomeFilter = 'all' | 'wins' | 'losses';

function fmtHold(ms: number): string {
  if (!Number.isFinite(ms) || ms <= 0) return '—';
  const s = Math.round(ms / 1000);
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m}m ${s % 60}s`;
  const h = Math.floor(m / 60);
  return `${h}h ${m % 60}m`;
}

export function AnalyticsView() {
  const { state } = useTerminal();
  const [dateRange, setDateRange] = useState<DateRangeValue>(() => rangeForPreset('today'));

  useEffect(() => {
    if (dateRange.preset !== 'today') return;
    const id = window.setInterval(() => {
      if (Date.now() > dateRange.end) setDateRange(rangeForPreset('today'));
    }, 30_000);
    return () => window.clearInterval(id);
  }, [dateRange.preset, dateRange.end]);
  const [unit, setUnit] = useState<'USD' | 'SOL'>('USD');
  const [outcome, setOutcome] = useState<OutcomeFilter>('all');
  const [kolFilter, setKolFilter] = useState<string | null>(null);
  const [venueFilter, setVenueFilter] = useState<string | null>(null);
  const [query, setQuery] = useState('');
  const [limit, setLimit] = useState(50);

  const loading = state.connection === 'connecting';
  const isShadow = state.engine.status === 'SHADOW';
  const px = state.balances.solUsd;

  // All closed positions in the active mode (Paper vs Real SOL) and selected date range
  const closedInRange = useMemo(
    () =>
      state.closed.filter(
        (c) =>
          (isShadow ? c.id.startsWith('cl_paper_') : !c.id.startsWith('cl_paper_')) &&
          c.closedAt >= dateRange.start &&
          c.closedAt <= dateRange.end,
      ),
    [state.closed, isShadow, dateRange],
  );

  // Filtered rows for KPIs & table
  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase().replace(/^\$/, '');
    return closedInRange.filter((c) => {
      if (kolFilter && c.kolId !== kolFilter) return false;
      if (venueFilter && c.venue !== venueFilter) return false;
      const net = c.proceedsSol - c.entrySol;
      if (outcome === 'wins' && net <= 0) return false;
      if (outcome === 'losses' && net > 0) return false;
      if (q) {
        const hay = `${c.symbol} ${c.mint} ${c.exitReason} ${c.venue} ${kolLabel(state, c.kolId)}`.toLowerCase();
        if (!hay.includes(q)) return false;
      }
      return true;
    });
  }, [closedInRange, kolFilter, venueFilter, outcome, query, state]);

  // Core analytics metrics over `filtered`
  const stats = useMemo(() => {
    let realizedSol = 0;
    let realizedUsd = 0;
    let entryVolSol = 0;
    let grossWinSol = 0;
    let grossLossSol = 0;
    let grossWinUsd = 0;
    let grossLossUsd = 0;
    let won = 0;
    let lost = 0;
    let bestUsd = -Infinity;
    let bestSol = -Infinity;
    let bestSym = '';
    let worstUsd = Infinity;
    let worstSol = Infinity;
    let worstSym = '';
    let holdSum = 0;
    let holdCount = 0;
    let slotDeltaSum = 0;
    let slotDeltaCount = 0;

    for (const c of filtered) {
      const rate = c.solUsd || px;
      const netSol = c.proceedsSol - c.entrySol;
      const netUsd = netSol * rate;
      realizedSol += netSol;
      realizedUsd += netUsd;
      entryVolSol += c.entrySol;
      if (netSol > 0) {
        won += 1;
        grossWinSol += netSol;
        grossWinUsd += netUsd;
      } else {
        lost += 1;
        grossLossSol += Math.abs(netSol);
        grossLossUsd += Math.abs(netUsd);
      }
      if (netUsd > bestUsd) {
        bestUsd = netUsd;
        bestSym = c.symbol;
      }
      if (netSol > bestSol) {
        bestSol = netSol;
      }
      if (netUsd < worstUsd) {
        worstUsd = netUsd;
        worstSym = c.symbol;
      }
      if (netSol < worstSol) {
        worstSol = netSol;
      }
      if (c.openedAt > 0 && c.closedAt >= c.openedAt) {
        holdSum += c.closedAt - c.openedAt;
        holdCount += 1;
      }
      if (typeof c.slotDelta === 'number' && Number.isFinite(c.slotDelta) && c.slotDelta >= 0) {
        slotDeltaSum += c.slotDelta;
        slotDeltaCount += 1;
      }
    }

    const total = filtered.length;
    const winRate = total > 0 ? (won / total) * 100 : null;
    const roiPct = entryVolSol > 0 ? (realizedSol / entryVolSol) * 100 : 0;
    const profitFactor = grossLossSol > 0 ? grossWinSol / grossLossSol : grossWinSol > 0 ? Infinity : null;
    const avgWinSol = won > 0 ? grossWinSol / won : 0;
    const avgWinUsd = won > 0 ? grossWinUsd / won : 0;
    const avgLossSol = lost > 0 ? -(grossLossSol / lost) : 0;
    const avgLossUsd = lost > 0 ? -(grossLossUsd / lost) : 0;
    const avgHoldMs = holdCount > 0 ? holdSum / holdCount : 0;
    const avgSlotDelta = slotDeltaCount > 0 ? slotDeltaSum / slotDeltaCount : null;

    return {
      total,
      won,
      lost,
      winRate,
      realizedSol,
      realizedUsd,
      entryVolSol,
      roiPct,
      profitFactor,
      avgWinSol,
      avgWinUsd,
      avgLossSol,
      avgLossUsd,
      bestUsd: total > 0 ? bestUsd : null,
      bestSol: total > 0 ? bestSol : null,
      bestSym,
      worstUsd: total > 0 ? worstUsd : null,
      worstSol: total > 0 ? worstSol : null,
      worstSym,
      avgHoldMs,
      avgSlotDelta,
    };
  }, [filtered, px]);

  // Per-KOL breakdown (computed over closedInRange so you can click between KOLs easily)
  const kolBreakdown = useMemo(() => {
    const map = new Map<string, { kolId: string; label: string; trades: number; won: number; entrySol: number; pnlSol: number; pnlUsd: number }>();
    for (const c of closedInRange) {
      const id = c.kolId || '__unassigned__';
      const cur = map.get(id) ?? {
        kolId: id,
        label: c.kolId ? kolLabel(state, c.kolId) : 'Other',
        trades: 0,
        won: 0,
        entrySol: 0,
        pnlSol: 0,
        pnlUsd: 0,
      };
      const net = c.proceedsSol - c.entrySol;
      cur.trades += 1;
      if (net > 0) cur.won += 1;
      cur.entrySol += c.entrySol;
      cur.pnlSol += net;
      cur.pnlUsd += net * (c.solUsd || px);
      map.set(id, cur);
    }
    return [...map.values()].sort((a, b) => b.pnlSol - a.pnlSol);
  }, [closedInRange, state, px]);

  // Per-Venue breakdown
  const venueBreakdown = useMemo(() => {
    const map = new Map<string, { venue: string; trades: number; won: number; entrySol: number; pnlSol: number; pnlUsd: number }>();
    for (const c of closedInRange) {
      const v = c.venue || 'Unknown';
      const cur = map.get(v) ?? { venue: v, trades: 0, won: 0, entrySol: 0, pnlSol: 0, pnlUsd: 0 };
      const net = c.proceedsSol - c.entrySol;
      cur.trades += 1;
      if (net > 0) cur.won += 1;
      cur.entrySol += c.entrySol;
      cur.pnlSol += net;
      cur.pnlUsd += net * (c.solUsd || px);
      map.set(v, cur);
    }
    return [...map.values()].sort((a, b) => b.trades - a.trades);
  }, [closedInRange, px]);

  const exportCsv = () => {
    const csvCell = (v: string) => (/[",\n\r]/.test(v) ? `"${v.replace(/"/g, '""')}"` : v);
    const rows = [['closed_at', 'symbol', 'mint', 'kol', 'venue', 'entry_sol', 'proceeds_sol', 'pnl_sol', 'pnl_usd', 'exit']];
    for (const c of filtered) {
      const net = c.proceedsSol - c.entrySol;
      rows.push([
        new Date(c.closedAt).toISOString(),
        c.symbol,
        c.mint,
        state.kols.find((k) => k.id === c.kolId)?.label ?? 'tracked',
        c.venue,
        c.entrySol.toFixed(4),
        c.proceedsSol.toFixed(4),
        net.toFixed(4),
        (net * (c.solUsd || px)).toFixed(2),
        c.exitReason,
      ]);
    }
    const url = URL.createObjectURL(new Blob([rows.map((r) => r.map(csvCell).join(',')).join('\n')], { type: 'text/csv' }));
    const a = Object.assign(document.createElement('a'), { href: url, download: `odex-analytics-${new Date().toISOString().slice(0, 10)}.csv` });
    a.click();
    URL.revokeObjectURL(url);
  };

  const filledSegments = stats.winRate == null ? 0 : Math.round((stats.winRate / 100) * 20);
  const heroBtn = 'inline-flex h-8.5 items-center gap-1.5 rounded-[0.6rem] border border-line bg-raised px-3 text-[0.82rem] font-semibold text-fg transition-colors hover:border-accent/50 hover:text-accent';

  return (
    <div className="flex flex-1 flex-col gap-4">
      {/* Header Bar */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <div className="flex items-center gap-2.5">
            <h1 className="text-[1.4rem] font-bold tracking-tight text-fg">Analytics</h1>
            {isShadow && (
              <span className="rounded-md border border-sky-400/35 bg-sky-400/10 px-2 py-0.5 text-[0.72rem] font-semibold text-sky-300">
                Paper Mode
              </span>
            )}
          </div>
          <p className="mt-0.5 text-[0.84rem] text-muted">
            Full closed-position history, KOL &amp; venue performance breakdown ({dateRange.label}).
          </p>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          <PnlCalendarButton
            closed={state.closed}
            positions={state.positions}
            solUsd={px}
            defaultPaper={isShadow}
            triggerClassName={heroBtn}
          />
          <DateRangePicker
            value={dateRange}
            onChange={(next) => { setDateRange(next); setLimit(50); }}
            triggerClassName={heroBtn}
          />
          <span role="group" aria-label="Units" className="inline-flex h-8.5 items-center rounded-[0.6rem] border border-line bg-bg p-0.5">
            {(['USD', 'SOL'] as const).map((u) => (
              <button
                key={u}
                type="button"
                aria-pressed={unit === u}
                onClick={() => setUnit(u)}
                className={cx('h-full rounded-[0.42rem] px-2.5 text-[0.75rem] font-semibold transition-colors', unit === u ? 'bg-fg text-bg' : 'text-muted hover:text-fg')}
              >
                {u}
              </button>
            ))}
          </span>
          <button
            type="button"
            onClick={exportCsv}
            disabled={!filtered.length}
            className="inline-flex h-8.5 items-center gap-1.5 rounded-[0.6rem] border border-line bg-card px-3 text-[0.82rem] font-medium text-fg hover:bg-raised disabled:opacity-45"
          >
            <Upload className="size-3.5" aria-hidden />
            Export CSV
          </button>
        </div>
      </div>

      {/* Top 4 KPI Cards */}
      <section aria-label="Summary metrics" className="grid grid-cols-1 divide-y divide-line rounded-[1.4rem] border border-line2 bg-panel sm:grid-cols-2 sm:divide-y-0 sm:[&>*]:border-line sm:[&>*:nth-child(even)]:border-l sm:[&>*:nth-child(n+3)]:border-t lg:grid-cols-4 lg:divide-x lg:[&>*:nth-child(even)]:border-l-0 lg:[&>*:nth-child(n+3)]:border-t-0">
        {loading ? (
          Array.from({ length: 4 }).map((_, i) => (
            <div key={i} className="space-y-3 p-5 sm:p-6">
              <Skeleton className="h-3.5 w-24" />
              <Skeleton className="h-8 w-28" />
              <Skeleton className="h-3 w-36" />
            </div>
          ))
        ) : (
          <>
            <div className="flex flex-col justify-between p-5 sm:p-6">
              <div className="text-[0.84rem] text-fg2">Realized PnL</div>
              <div className={cx('my-2 truncate text-[1.95rem] font-bold leading-none tracking-tight tabular-nums', tone(stats.realizedSol))}>
                {unit === 'USD' ? fmtUsd(stats.realizedUsd, true) : `${fmtSol(stats.realizedSol, 3, true)} SOL`}
              </div>
              <div className="text-[0.8rem] tabular-nums text-muted">
                {stats.roiPct >= 0 ? '+' : ''}{stats.roiPct.toFixed(1)}% gross ROI · {fmtSol(stats.entryVolSol, 2)} SOL vol
              </div>
            </div>

            <div className="flex flex-col justify-between p-5 sm:p-6">
              <div className="text-[0.84rem] text-fg2">Win rate</div>
              <div className="my-2 text-[1.95rem] font-bold leading-none tracking-tight tabular-nums text-fg">
                {stats.winRate == null ? '—' : `${stats.winRate.toFixed(1)}%`}
              </div>
              <div>
                <div className="mb-2 grid grid-cols-20 gap-1" aria-hidden>
                  {Array.from({ length: 20 }).map((_, i) => (
                    <span key={i} className={cx('h-1.5 rounded-[2px]', i < filledSegments ? 'bg-accent' : 'bg-line2')} />
                  ))}
                </div>
                <div className="text-[0.8rem] tabular-nums text-muted">
                  {stats.won} won · {stats.lost} lost · {stats.total} closed
                </div>
              </div>
            </div>

            <div className="flex flex-col justify-between p-5 sm:p-6">
              <div className="text-[0.84rem] text-fg2">Profit factor</div>
              <div className="my-2 text-[1.95rem] font-bold leading-none tracking-tight tabular-nums text-fg">
                {stats.profitFactor == null ? '—' : Number.isFinite(stats.profitFactor) ? stats.profitFactor.toFixed(2) : '∞'}
              </div>
              <div className="text-[0.8rem] tabular-nums text-muted">
                Avg win <span className="text-emerald-400">{unit === 'USD' ? fmtUsd(stats.avgWinUsd, true) : `${fmtSol(stats.avgWinSol, 3, true)} SOL`}</span>
                {' · '}Avg loss <span className="text-rose-400">{unit === 'USD' ? fmtUsd(stats.avgLossUsd, true) : `${fmtSol(stats.avgLossSol, 3, true)} SOL`}</span>
              </div>
            </div>

            <div className="flex flex-col justify-between p-5 sm:p-6">
              <div className="text-[0.84rem] text-fg2">Best / Worst &amp; hold</div>
              <div className="my-2 flex items-baseline gap-2.5 text-[1.25rem] font-bold leading-none tracking-tight tabular-nums">
                <span className="text-emerald-400">
                  {stats.bestUsd == null ? '—' : unit === 'USD' ? fmtUsd(stats.bestUsd, true) : `${fmtSol(stats.bestSol ?? 0, 3, true)} SOL`}
                </span>
                <span className="text-muted">/</span>
                <span className="text-rose-400">
                  {stats.worstUsd == null ? '—' : unit === 'USD' ? fmtUsd(stats.worstUsd, true) : `${fmtSol(stats.worstSol ?? 0, 3, true)} SOL`}
                </span>
              </div>
              <div className="text-[0.8rem] tabular-nums text-muted">
                Avg hold {fmtHold(stats.avgHoldMs)}{stats.avgSlotDelta != null ? ` · +${stats.avgSlotDelta.toFixed(1)} slots` : ''}
              </div>
            </div>
          </>
        )}
      </section>

      {/* Breakdown Row: By KOL & By Venue */}
      <div className="grid gap-4 lg:grid-cols-2">
        <section aria-label="Performance by KOL" className="rounded-[1.4rem] border border-line2 bg-panel p-5">
          <div className="mb-3 flex items-center justify-between gap-2">
            <h2 className="text-[0.95rem] font-semibold tracking-tight text-fg">By KOL</h2>
            {kolFilter && (
              <button type="button" onClick={() => setKolFilter(null)} className="inline-flex items-center gap-1 text-xs font-medium text-accent hover:underline">
                Clear filter <X className="size-3" />
              </button>
            )}
          </div>
          {kolBreakdown.length === 0 ? (
            <p className="py-6 text-center text-sm text-muted">No closed trades in this range.</p>
          ) : (
            <div className="space-y-1.5">
              {kolBreakdown.map((k) => {
                const wr = k.trades > 0 ? (k.won / k.trades) * 100 : 0;
                const roi = k.entrySol > 0 ? (k.pnlSol / k.entrySol) * 100 : 0;
                const active = kolFilter === k.kolId;
                return (
                  <button
                    key={k.kolId}
                    type="button"
                    onClick={() => {
                      if (k.kolId === '__unassigned__') return;
                      setKolFilter(active ? null : k.kolId);
                      setLimit(50);
                    }}
                    className={cx(
                      'flex w-full items-center justify-between gap-3 rounded-xl border px-3.5 py-2.5 text-left text-[0.84rem] transition-colors',
                      active ? 'border-accent/50 bg-accent/10' : 'border-line bg-card hover:bg-raised',
                    )}
                  >
                    <div className="min-w-0">
                      <div className="truncate font-semibold text-fg">@{k.label}</div>
                      <div className="text-[0.75rem] tabular-nums text-muted">
                        {k.trades} trades · {wr.toFixed(0)}% WR ({k.won}W / {k.trades - k.won}L)
                      </div>
                    </div>
                    <div className="shrink-0 text-right tabular-nums">
                      <div className={cx('font-semibold', tone(k.pnlSol))}>
                        {unit === 'USD' ? fmtUsd(k.pnlUsd, true) : `${fmtSol(k.pnlSol, 3, true)} SOL`}
                      </div>
                      <div className="text-[0.74rem] text-muted">{roi >= 0 ? '+' : ''}{roi.toFixed(1)}% ROI</div>
                    </div>
                  </button>
                );
              })}
            </div>
          )}
        </section>

        <section aria-label="Performance by venue" className="rounded-[1.4rem] border border-line2 bg-panel p-5">
          <div className="mb-3 flex items-center justify-between gap-2">
            <h2 className="text-[0.95rem] font-semibold tracking-tight text-fg">By Venue</h2>
            {venueFilter && (
              <button type="button" onClick={() => setVenueFilter(null)} className="inline-flex items-center gap-1 text-xs font-medium text-accent hover:underline">
                Clear filter <X className="size-3" />
              </button>
            )}
          </div>
          {venueBreakdown.length === 0 ? (
            <p className="py-6 text-center text-sm text-muted">No closed trades in this range.</p>
          ) : (
            <div className="space-y-1.5">
              {venueBreakdown.map((v) => {
                const wr = v.trades > 0 ? (v.won / v.trades) * 100 : 0;
                const roi = v.entrySol > 0 ? (v.pnlSol / v.entrySol) * 100 : 0;
                const active = venueFilter === v.venue;
                return (
                  <button
                    key={v.venue}
                    type="button"
                    onClick={() => {
                      setVenueFilter(active ? null : v.venue);
                      setLimit(50);
                    }}
                    className={cx(
                      'flex w-full items-center justify-between gap-3 rounded-xl border px-3.5 py-2.5 text-left text-[0.84rem] transition-colors',
                      active ? 'border-accent/50 bg-accent/10' : 'border-line bg-card hover:bg-raised',
                    )}
                  >
                    <div className="min-w-0">
                      <div className="truncate font-semibold text-fg">{v.venue}</div>
                      <div className="text-[0.75rem] tabular-nums text-muted">
                        {v.trades} trades · {wr.toFixed(0)}% WR ({v.won}W / {v.trades - v.won}L)
                      </div>
                    </div>
                    <div className="shrink-0 text-right tabular-nums">
                      <div className={cx('font-semibold', tone(v.pnlSol))}>
                        {unit === 'USD' ? fmtUsd(v.pnlUsd, true) : `${fmtSol(v.pnlSol, 3, true)} SOL`}
                      </div>
                      <div className="text-[0.74rem] text-muted">{roi >= 0 ? '+' : ''}{roi.toFixed(1)}% ROI</div>
                    </div>
                  </button>
                );
              })}
            </div>
          )}
        </section>
      </div>

      {/* All Closed Positions Table */}
      <section aria-label="All closed positions" className="flex min-h-[24rem] flex-col overflow-hidden rounded-[1.4rem] border border-line2 bg-panel">
        <header className="flex flex-wrap items-center justify-between gap-3 border-b border-line px-4 py-3.5 sm:px-5">
          <div className="flex flex-wrap items-center gap-2.5">
            <h2 className="text-[0.95rem] font-semibold tracking-tight text-fg">
              All closed positions <span className="ml-1 text-[0.82rem] font-medium tabular-nums text-muted">{filtered.length}</span>
            </h2>
            <div role="group" aria-label="Outcome filter" className="inline-flex gap-1 rounded-[0.65rem] bg-bg/80 p-0.5">
              {([['all', 'All'], ['wins', 'Wins'], ['losses', 'Losses']] as const).map(([k, l]) => (
                <button
                  key={k}
                  type="button"
                  aria-pressed={outcome === k}
                  onClick={() => { setOutcome(k); setLimit(50); }}
                  className={cx(
                    'rounded-[0.45rem] px-2.5 py-1 text-[0.78rem] font-medium transition-colors',
                    outcome === k ? 'bg-fg text-bg' : 'text-fg2 hover:text-fg',
                  )}
                >
                  {l}
                </button>
              ))}
            </div>
            {kolFilter && (
              <span className="inline-flex items-center gap-1 rounded-md border border-accent/40 bg-accent/10 px-2 py-0.5 text-xs font-medium text-accent">
                @{kolLabel(state, kolFilter)}
                <button type="button" onClick={() => setKolFilter(null)} aria-label="Clear KOL filter"><X className="size-3" /></button>
              </span>
            )}
            {venueFilter && (
              <span className="inline-flex items-center gap-1 rounded-md border border-accent/40 bg-accent/10 px-2 py-0.5 text-xs font-medium text-accent">
                {venueFilter}
                <button type="button" onClick={() => setVenueFilter(null)} aria-label="Clear venue filter"><X className="size-3" /></button>
              </span>
            )}
          </div>

          <label className="flex h-8.5 w-full items-center gap-2 rounded-[0.6rem] border border-line bg-card px-2.5 text-muted focus-within:border-line2 sm:w-64">
            <Search className="size-3.5 shrink-0" aria-hidden />
            <input
              value={query}
              onChange={(e) => { setQuery(e.target.value); setLimit(50); }}
              placeholder="Filter symbol, mint, exit…"
              aria-label="Filter closed positions"
              autoComplete="off"
              spellCheck={false}
              className="min-w-0 flex-1 bg-transparent text-[0.82rem] text-fg outline-none placeholder:text-muted"
            />
            {query && (
              <button type="button" onClick={() => setQuery('')} aria-label="Clear search" className="text-muted hover:text-fg">
                <X className="size-3.5" />
              </button>
            )}
          </label>
        </header>

        <div className="flex flex-1 flex-col overflow-x-auto">
          {loading ? (
            <TableSkeleton rows={8} cols={6} />
          ) : (
            <ClosedTab rows={filtered.slice(0, limit)} unit={unit} />
          )}
        </div>

        {filtered.length > limit && (
          <div className="flex items-center justify-center gap-2.5 border-t border-line px-4 py-3">
            <button
              type="button"
              onClick={() => setLimit((n) => n + 50)}
              className="inline-flex h-8 items-center rounded-[0.6rem] border border-line bg-card px-3.5 text-[0.82rem] font-medium text-fg hover:bg-raised"
            >
              Show 50 more ({filtered.length - limit} remaining)
            </button>
            <button
              type="button"
              onClick={() => setLimit(filtered.length)}
              className="inline-flex h-8 items-center rounded-[0.6rem] border border-line bg-raised px-3.5 text-[0.82rem] font-medium text-fg2 hover:text-fg"
            >
              Show all {filtered.length}
            </button>
          </div>
        )}
      </section>
    </div>
  );
}
