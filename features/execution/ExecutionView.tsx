'use client';

import { useMemo, useState, type ReactNode } from 'react';
import Link from 'next/link';
import { ChevronDown, Server, Settings } from '@/components/icons';
import { Badge, Card, CardHeader, EmptyState, PageHeader, Skeleton, TableSkeleton, Td, Th, cx } from '@/components/ui';
import { useTerminal } from '@/lib/store';
import { fmtInt, fmtSol } from '@/lib/format';
import type { LanderStat } from '@/lib/types';

type Key = 'share' | 'wins' | 'delta' | 'fanout';

export function ExecutionView() {
  const { state } = useTerminal();
  const [sort, setSort] = useState<{ key: Key; dir: 1 | -1 }>({ key: 'wins', dir: -1 });
  const loading = state.connection === 'connecting';
  const cfgProviders = state.config?.config.landers.providers;
  const totalWins = state.landers.reduce((a, l) => a + l.wins, 0);
  const enabledCount = state.landers.filter((l) => l.enabled).length;
  const totalSlotDeltaSum = state.landers.reduce((a, l) => a + l.slotDeltaSum, 0);
  const totalSlotDeltaCount = state.landers.reduce((a, l) => a + (l.slotDeltaCount ?? 0), 0);
  const avgSlotDelta = totalSlotDeltaCount > 0 ? totalSlotDeltaSum / totalSlotDeltaCount : null;
  const totalFanout = state.landers.reduce((a, l) => a + (l.enabled ? (cfgProviders?.[l.id]?.fanout ?? 0) : 0), 0);

  const rows = useMemo(() => {
    return state.landers
      .map((l: LanderStat) => {
        const cfg = cfgProviders?.[l.id];
        const cnt = l.slotDeltaCount ?? 0;
        return {
          l,
          d: {
            share: totalWins ? (l.wins / totalWins) * 100 : 0,
            wins: l.wins,
            delta: cnt > 0 ? l.slotDeltaSum / cnt : null,
            fanout: l.enabled ? (cfg?.fanout ?? 0) : 0,
            minTip: cfg?.min_tip_sol ?? 0,
            maxTip: cfg?.max_tip_sol ?? 0,
          },
        };
      })
      .sort((a, b) => {
        const av = a.d[sort.key];
        const bv = b.d[sort.key];
        const na = av == null ? -Infinity : av;
        const nb = bv == null ? -Infinity : bv;
        return (na - nb) * sort.dir;
      });
  }, [state.landers, cfgProviders, totalWins, sort]);

  const SortTh = ({ k, children }: { k: Key; children: ReactNode }) => (
    <Th right>
      <button
        type="button"
        onClick={() => setSort((s) => ({ key: k, dir: s.key === k ? (s.dir === 1 ? -1 : 1) : -1 }))}
        className={cx('inline-flex items-center gap-1 uppercase hover:text-fg', sort.key === k && 'text-fg')}
      >
        {children}
        {sort.key === k && <span className="sr-only">{sort.dir === 1 ? ' (sorted ascending)' : ' (sorted descending)'}</span>}
        {sort.key === k && <ChevronDown className={cx('size-3', sort.dir === 1 && 'rotate-180')} aria-hidden />}
      </button>
    </Th>
  );

  return (
    <>
      <PageHeader
        title="Execution & landers"
        sub="SWQoS landing providers ranked by verified on-chain fills and measured slot lag."
        actions={
          <Link href="/settings#landers" className="inline-flex h-9 items-center gap-1.5 rounded-[0.65rem] border border-line bg-card px-3 text-xs font-medium text-fg2 hover:bg-raised hover:text-fg">
            <Settings className="size-3.5" aria-hidden />Configure landers
          </Link>
        }
      />
      <Card className="mb-4">
        <div className="grid grid-cols-2 lg:grid-cols-4 stat-grid">
          {[
            ['Active landers', `${enabledCount} / ${state.landers.length}`],
            ['Confirmed wins', fmtInt(totalWins)],
            ['Avg slot lag', avgSlotDelta == null ? '—' : `+${avgSlotDelta.toFixed(2)} slot`],
            ['Burst fan-out', `${fmtInt(totalFanout)} tx / buy`],
          ].map(([l, v]) => (
            <div key={l} className="px-5 py-3">
              <div className="text-[0.7rem] font-semibold uppercase tracking-wider text-muted">{l}</div>
              {loading ? <Skeleton className="mt-2 h-6 w-24" /> : <div className="num mt-1.5 text-xl font-semibold">{v}</div>}
            </div>
          ))}
        </div>
      </Card>

      <Card>
        <CardHeader
          title="Lander performance matrix"
          meta={<span>Confirmed on-chain fills matched to live positions. Slot Δ = landed slot minus KOL slot.</span>}
        />
        {loading ? (
          <TableSkeleton rows={7} cols={6} />
        ) : state.landers.length === 0 ? (
          <EmptyState
            icon={Server}
            title="No landers configured"
            action={
              <Link href="/settings#landers" className="inline-flex h-9 items-center gap-1.5 rounded-[0.65rem] bg-accent px-3.5 text-xs font-semibold text-white hover:opacity-90">
                Open Lander Settings
              </Link>
            }
          >
            Enable at least one landing provider in Settings.
          </EmptyState>
        ) : (
          <div className="overflow-x-auto">
            <table className="w-full min-w-[44rem] text-[0.8rem]">
              <thead>
                <tr>
                  <Th>Provider</Th>
                  <SortTh k="share">Win share</SortTh>
                  <SortTh k="wins">Confirmed wins</SortTh>
                  <SortTh k="delta">Avg slot Δ</SortTh>
                  <SortTh k="fanout">Fan-out</SortTh>
                  <Th right>Tip range (SOL)</Th>
                </tr>
              </thead>
              <tbody>
                {rows.map(({ l, d }, i) => (
                  <tr key={l.id} className="hover:bg-card">
                    <Td>
                      <div className="flex items-center gap-2">
                        <span className="num w-4 text-xs text-muted">{i + 1}</span>
                        <Link href="/settings#landers" className="font-semibold hover:text-accent hover:underline">{l.name}</Link>
                        {l.enabled ? <Badge tone="ok">On</Badge> : <Badge>Off</Badge>}
                      </div>
                    </Td>
                    <Td right>
                      <div className="flex items-center justify-end gap-2">
                        <span className="h-1.5 w-24 overflow-hidden rounded-full bg-line2" aria-hidden>
                          <span className="block h-full bg-emerald-400" style={{ width: `${d.share}%` }} />
                        </span>
                        <span className="num w-12 text-right">{d.share.toFixed(1)}%</span>
                      </div>
                    </Td>
                    <Td right mono className="text-fg2">{fmtInt(l.wins)}</Td>
                    <Td right mono className={d.delta == null ? 'text-muted' : d.delta <= 0.5 ? 'text-emerald-300' : d.delta <= 1 ? 'text-amber-300' : 'text-rose-300'}>
                      {d.delta == null ? '—' : `+${d.delta.toFixed(2)}`}
                    </Td>
                    <Td right mono className="text-fg2">{d.fanout > 0 ? `${d.fanout} tx` : '—'}</Td>
                    <Td right mono className="text-fg2">
                      {d.maxTip > 0 ? `${fmtSol(d.minTip, 4)}–${fmtSol(d.maxTip, 4)}` : '—'}
                    </Td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </Card>
    </>
  );
}
