'use client';

import { useCallback, useEffect, useState } from 'react';
import { API_URL, useTerminal } from '@/lib/store';
import type { TerminalState } from '@/lib/types';

export const PAPER_BAL_KEY = 'whal.paperBalanceSol';
export const PAPER_RESET_KEY = 'whal.paperResetAt';
const PAPER_EVENT = 'whal:paper-balance';
const DEFAULT_PAPER_SOL = 10;

function readPaperBalance(): { sol: number; resetAt: number } {
  if (typeof window === 'undefined') return { sol: DEFAULT_PAPER_SOL, resetAt: 0 };
  try {
    const raw = localStorage.getItem(PAPER_BAL_KEY);
    const rawReset = localStorage.getItem(PAPER_RESET_KEY);
    const n = raw != null ? Number(raw) : NaN;
    const r = rawReset != null ? Number(rawReset) : NaN;
    return {
      sol: Number.isFinite(n) && n >= 0 ? n : DEFAULT_PAPER_SOL,
      resetAt: Number.isFinite(r) && r >= 0 ? r : 0,
    };
  } catch {
    return { sol: DEFAULT_PAPER_SOL, resetAt: 0 };
  }
}

function writeLocalPaper(sol: number, resetAt: number) {
  try {
    localStorage.setItem(PAPER_BAL_KEY, String(sol));
    localStorage.setItem(PAPER_RESET_KEY, String(resetAt));
    window.dispatchEvent(new Event(PAPER_EVENT));
  } catch { /* ignore */ }
}

export function usePaperBalance(): [number, (next: number) => Promise<boolean>, number] {
  const { state } = useTerminal();
  const [paper, setPaper] = useState<{ sol: number; resetAt: number }>({ sol: DEFAULT_PAPER_SOL, resetAt: 0 });

  useEffect(() => {
    setPaper(readPaperBalance());
    const sync = () => setPaper(readPaperBalance());
    window.addEventListener(PAPER_EVENT, sync);
    window.addEventListener('storage', sync);
    return () => {
      window.removeEventListener(PAPER_EVENT, sync);
      window.removeEventListener('storage', sync);
    };
  }, []);

  // Hydrate from server-persisted Paper Wallet balance whenever the control plane reports a saved value.
  const srvSol = state.balances.paperSol;
  const srvResetAt = state.balances.paperResetAt;
  useEffect(() => {
    if (typeof srvSol === 'number' && Number.isFinite(srvSol) && srvSol >= 0) {
      const nextReset = typeof srvResetAt === 'number' && Number.isFinite(srvResetAt) && srvResetAt >= 0 ? srvResetAt : 0;
      setPaper((prev) => {
        if (prev.sol === srvSol && prev.resetAt === nextReset) return prev;
        return { sol: srvSol, resetAt: nextReset };
      });
      try {
        localStorage.setItem(PAPER_BAL_KEY, String(srvSol));
        localStorage.setItem(PAPER_RESET_KEY, String(nextReset));
      } catch { /* ignore */ }
    }
  }, [srvSol, srvResetAt]);

  const update = useCallback(async (next: number): Promise<boolean> => {
    try {
      const jwt = typeof window !== 'undefined' ? sessionStorage.getItem('whal.jwt') : null;
      const res = await fetch(`${API_URL}/api/paper/balance`, {
        method: 'PUT',
        headers: {
          'Content-Type': 'application/json',
          ...(jwt ? { Authorization: `Bearer ${jwt}` } : {}),
        },
        body: JSON.stringify({ balanceSol: next }),
      });
      if (!res.ok) return false;
      const d = (await res.json().catch(() => null)) as { paperSol?: number; paperResetAt?: number } | null;
      const savedSol = typeof d?.paperSol === 'number' ? d.paperSol : next;
      const savedReset = typeof d?.paperResetAt === 'number' ? d.paperResetAt : Date.now();
      setPaper({ sol: savedSol, resetAt: savedReset });
      writeLocalPaper(savedSol, savedReset);
      return true;
    } catch {
      return false;
    }
  }, []);

  return [paper.sol, update, paper.resetAt];
}

/** Computes live Shadow Paper Wallet equity in SOL from starting bankroll + open paper positions + closed paper PnL since resetAt. */
export function computePaperEquitySol(state: TerminalState, startingSol: number, resetAt = 0): number {
  const paperOpen = state.positions.filter((p) => p.id.startsWith('paper_'));
  const openCost = paperOpen.reduce((a, p) => a + p.entrySol, 0);
  const openVal = paperOpen.reduce((a, p) => a + p.tokens * p.price + (p.proceedsSol ?? 0), 0);
  const paperClosed = state.closed.filter((c) => c.id.startsWith('cl_paper_') && c.closedAt >= resetAt);
  const realizedSol = paperClosed.reduce((a, c) => a + (c.proceedsSol - c.entrySol), 0);
  return Math.max(0, startingSol - openCost + openVal + realizedSol);
}
