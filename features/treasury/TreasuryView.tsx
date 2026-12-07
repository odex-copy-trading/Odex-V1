'use client';

import Link from 'next/link';
import { ArrowRightLeft, Settings, Wallet } from '@/components/icons';
import { Badge, Card, CardHeader, EmptyState, PageHeader, Skeleton, TableSkeleton, Td, Th } from '@/components/ui';
import { portfolioUsd, useTerminal } from '@/lib/store';
import { fmtAgo, fmtClock, fmtSlot, fmtSol, fmtUsd } from '@/lib/format';

export function TreasuryView() {
  const { state } = useTerminal();
  const loading = state.connection === 'connecting';
  const b = state.balances;
  const swept = state.sweeps.filter((s) => s.status === 'confirmed');
  const sweptUsd = swept.reduce((a, s) => a + s.usdcOut, 0);

  const cards: [string, string, string][] = [
    ['Native SOL', `${fmtSol(b.sol, 4)}`, fmtUsd(b.sol * b.solUsd)],
    ['WSOL vault', `${fmtSol(b.wsol, 4)}`, fmtUsd(b.wsol * b.solUsd)],
    ['USDC treasury', fmtUsd(b.usdc), 'auto-sweep target'],
    ['Portfolio', fmtUsd(portfolioUsd(state)), b.solUsd > 0 ? `SOL @ ${fmtUsd(b.solUsd)}` : '—'],
  ];

  const sweepCfg = state.config?.config.treasury;
  const sweepClip = sweepCfg?.clip_wsol ?? 20;
  const sweepThresh = sweepCfg?.trigger_wsol_threshold ?? 50;

  return (
    <>
      <PageHeader
        title="Treasury"
        sub="Live hot-wallet SOL, WSOL vault, USDC treasury balances, and WSOL → USDC auto-sweeps."
        actions={
          <div className="flex flex-wrap items-center gap-2">
            <Link href="/wallets" className="inline-flex h-9 items-center gap-1.5 rounded-[0.65rem] border border-line bg-card px-3 text-xs font-medium text-fg2 hover:bg-raised hover:text-fg">
              <Wallet className="size-3.5" aria-hidden />Manage wallets
            </Link>
            <Link href="/settings#treasury" className="inline-flex h-9 items-center gap-1.5 rounded-[0.65rem] border border-line bg-card px-3 text-xs font-medium text-fg2 hover:bg-raised hover:text-fg">
              <Settings className="size-3.5" aria-hidden />Auto-sweep settings
            </Link>
          </div>
        }
      />
      <Card className="mb-4">
        <div className="grid grid-cols-2 lg:grid-cols-4 stat-grid">
          {cards.map(([l, v, s]) => (
            <div key={l} className="min-w-0 px-5 py-3">
              <div className="text-[0.7rem] font-semibold uppercase tracking-wider text-muted">{l}</div>
              {loading ? (
                <>
                  <Skeleton className="mt-2 h-6 w-28" />
                  <Skeleton className="mt-1.5 h-3 w-16" />
                </>
              ) : (
                <>
                  <div className="num mt-1.5 truncate text-xl font-semibold">{v}</div>
                  <div className="num mt-0.5 truncate text-xs text-muted">{s}</div>
                </>
              )}
            </div>
          ))}
        </div>
      </Card>

      <Card>
        <CardHeader
          title="Auto-sweep history"
          meta={
            <>
              <span>WSOL → USDC in {sweepClip} SOL clips above {sweepThresh} SOL</span>
              <span>{swept.length} confirmed · <span className="num text-fg">{fmtUsd(sweptUsd)}</span></span>
            </>
          }
        />
        {loading ? (
          <TableSkeleton rows={6} cols={5} />
        ) : state.sweeps.length === 0 ? (
          <EmptyState icon={ArrowRightLeft} title="No sweeps yet">
            Sweeps run automatically when the WSOL vault exceeds {sweepThresh} SOL.
          </EmptyState>
        ) : (
          <div className="max-h-[28rem] overflow-auto">
            <table className="w-full min-w-[36rem] text-[0.8rem]">
              <thead className="sticky top-0 bg-panel">
                <tr>
                  <Th>Time</Th><Th right>Slot</Th><Th right>WSOL in</Th><Th right>USDC out</Th><Th right>Price</Th><Th>Route</Th><Th>Status</Th>
                </tr>
              </thead>
              <tbody>
                {state.sweeps.map((s) => (
                  <tr key={s.id} className="hover:bg-card">
                    <Td mono className="text-fg2">
                      <span title={new Date(s.ts).toISOString()}>{fmtClock(s.ts)}</span>{' '}
                      <span className="text-[0.72rem] text-muted">{fmtAgo(s.ts)} ago</span>
                    </Td>
                    <Td right mono className="text-fg2">#{fmtSlot(s.slot)}</Td>
                    <Td right mono>{s.wsolIn.toFixed(2)}</Td>
                    <Td right mono>{fmtUsd(s.usdcOut)}</Td>
                    <Td right mono className="text-fg2">{s.wsolIn > 0 ? fmtUsd(s.usdcOut / s.wsolIn) : '—'}</Td>
                    <Td className="text-fg2">{s.route}</Td>
                    <Td><Badge tone={s.status === 'confirmed' ? 'ok' : s.status === 'pending' ? 'warn' : 'bad'}>{s.status.toUpperCase()}</Badge></Td>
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
