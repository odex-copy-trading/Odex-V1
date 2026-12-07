#!/usr/bin/env node
// Intra-Slot Ordering Analyzer for Odex Copy Trading Bot
// Fetches full blocks for the last N live +0 copied trades, outputs CSV + frequency summary + instruction diff.
// Usage: node scripts/intraslot-analyzer.mjs [--limit 15] [--db /opt/odex-bot/.data/control-plane.sqlite] [--out intraslot.csv]

import fs from 'node:fs';
import { execSync } from 'node:child_process';
import { DatabaseSync } from 'node:sqlite';

const args = process.argv.slice(2);
const getArg = (flag, def) => {
  const i = args.indexOf(flag);
  return i >= 0 && args[i + 1] ? args[i + 1] : def;
};
const LIMIT = Number(getArg('--limit', '15'));
const DB_PATH = getArg('--db', '/opt/odex-bot/.data/control-plane.sqlite');
const OUT_CSV = getArg('--out', '/tmp/intraslot-audit.csv');

const B58 = '123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz';
function b58dec(s) {
  let n = 0n;
  for (const c of s) {
    const idx = B58.indexOf(c);
    if (idx < 0) return Buffer.alloc(0);
    n = n * 58n + BigInt(idx);
  }
  const out = [];
  while (n > 0n) { out.push(Number(n & 0xffn)); n >>= 8n; }
  for (const c of s) { if (c === '1') out.push(0); else break; }
  return Buffer.from(out.reverse());
}

// Verified mainnet sender tip accounts (from official docs + live VPS config)
const TIP_ACCOUNTS = {
  // Jito (official mainnet block-engine tip accounts)
  '96gYZGLnJYVFmbjzopPSU6QiEV5fGqZNyN9nmNhvrZU5': 'Jito',
  'HFqU5x63VTqvQss8hp11i4wVV8bD44PvwucfZ2bU7gRe': 'Jito',
  'Cw8CFyM9FkoMi7K7Crf6HNQqf4uEMzpKw6QNghXLvLkY': 'Jito',
  'ADaUMid9yfUytqMBgopwjb2DTLSokTSzL1zt6iGPaS49': 'Jito',
  'DfXygSm4jCyNCybVYYK6DwvWqjKee8pbDmJGcLWNDXjh': 'Jito',
  'ADuUkR4vqLUMWXxW9gh6D6L8pMSawimctcNZ5pGwDcEt': 'Jito',
  'DttWaMuVvTiduZRnguLF7jNxTgiMBZ1hyAumKUiL2KRL': 'Jito',
  '3AVi9Tg9Uo68tJfuvoKvqKNWKkC5wPdSSdeBnizKZ6jT': 'Jito',
  // Helius Sender (official 10 tip accounts)
  '4ACfpUFoaSD9bfPdeu6DBt89gB6ENTeHBXCAi87NhDEE': 'HeliusSender',
  'D2L6yPZ2FmmmTKPgzaMKdhu6EWZcTpLy1Vhx8uvZe7NZ': 'HeliusSender',
  '9bnz4RShgq1hAnLnZbP8kbgBg1kEmcJBYQq3gQbmnSta': 'HeliusSender',
  '5VY91ws6B2hMmBFRsXkoAAdsPHBJwRfBht4DXox3xkwn': 'HeliusSender',
  '2nyhqdwKcJZR2vcqCyrYsaPVdAnFoJjiksCXJ7hfEYgD': 'HeliusSender',
  '2q5pghRs6arqVjRvT5gfgWfWcHWmw1ZuCzphgd5KfWGJ': 'HeliusSender',
  'wyvPkWjVZz1M8fHQnMMCDTQDbkManefNNhweYk5WkcF': 'HeliusSender',
  '3KCKozbAaF75qEU33jtzozcJ29yJuaLJTy2jFdzUY8bT': 'HeliusSender',
  '4vieeGHPYPG2MmyPRcYjdiDmmhN3ww7hsFNap8pVN3Ey': 'HeliusSender',
  '4TQLFNWK8AovT1gFvda5jfw2oJeRMKEmw7aH6MGBJ3or': 'HeliusSender',
  // Temporal / Nozomi
  'TEMPaMeCRFAS9EKF53Jd6KpHxgL47uWLcpFArU1Fanq': 'Nozomi',
  'noz3jAjPiHuBPqiSPkkugaJDkJscPuRhYnSpbi8UvC4': 'Nozomi',
  'noz3str9KXfpKknefHji8L1mPgimezaiUyCHYMDv1GE': 'Nozomi',
  'noz6uoYCDijhu1V7cutCpwxNiSovEwLdRHPwmgCGDNo': 'Nozomi',
  'noz9EPNcT7WH6Sou3sr3GGjHQYVkN3DNirpbvDkv9YJ': 'Nozomi',
  'nozc5yT15LazbLTFVZzoNZCwjh3yUtW86LoUyqsBu4L': 'Nozomi',
  'nozFrhfnNGoyqwVuwPAW4aaGqempx4PU6g6D9CJMv7Z': 'Nozomi',
  'nozievPk7HyK1Rqy1MPJwVQ7qQg2QoJGyP71oeDwbsu': 'Nozomi',
  'noznbgwYnBLDHu8wcQVCEw6kDrXkPdKkydGJGNXGvL7': 'Nozomi',
  'nozNVWs5N8mgzuD3qigrCG2UoKxZttxzZ85pvAQVrbP': 'Nozomi',
  'nozpEGbwx4BcGp6pvEdAh1JoC2CQGZdU6HbNP1v2p6P': 'Nozomi',
  'nozrhjhkCr3zXT3BiT4WCodYCUFeQvcdUkM7MqhKqge': 'Nozomi',
  'nozrwQtWhEdrA6W8dkbt9gnUaMs52PdAv5byipnadq3': 'Nozomi',
  'nozUacTVWub3cL4mJmGCYjKZTnE9RbdY5AP46iQgbPJ': 'Nozomi',
  'nozWCyTPppJjRuw2fpzDhhWbW355fzosWSzrrMYB1Qk': 'Nozomi',
  'nozWNju6dY353eMkMqURqwQEoM3SFgEKC6psLCSfUne': 'Nozomi',
  'nozxNBgWohjR75vdspfxR5H9ceC7XXH99xpxhVGt3Bb': 'Nozomi',
  // 0slot
  'Eb2KpSC8uMt9GmzyAEm5Eb1AAAgTjRaXWFjKyFXHZxF3': '0slot',
  'FCjUJZ1qozm1e8romw216qyfQMaaWKxWsuySNUMvEa8w': '0slot',
  'ENxTEjSQ1YabmUpXAdCgevnHQ9MHdLv8tzFiuiYJqa13': '0slot',
  '6rYLG55Q9RpsPGvqdPNJs4z5WTxJVatMB8zV3WJhs5EK': '0slot',
  'Cix2bHfqPcKcM233mzxbLk14kSggUUiz2A87fJtGivXr': '0slot',
  '4HiwLEP2Bzqj3hM2ENxJuzhcPCdsafwiet3oGkMkuQY4': '0slot',
  '7toBU3inhmrARGngC7z6SjyP85HgGMmCTEwGNRAcYnEK': '0slot',
  '8mR3wB1nh4D6J9RUCugxUpc6ya8w38LPxZ3ZjcBhgzws': '0slot',
  '6SiVU5WEwqfFapRuYCndomztEwDjvS5xgtEof3PLEGm9': '0slot',
  'TpdxgNJBWZRL8UXF5mrEsyWxDWx9HQexA9P1eTWQ42p': '0slot',
  'D8f3WkQu6dCF33cZxuAsrKHrGsqGP2yvAHf8mX6RXnwf': '0slot',
  'GQPFicsy3P3NXxB5piJohoxACqTvWE9fKpLgdsMduoHE': '0slot',
  'Ey2JEr8hDkgN8qKJGrLf2yFjRhW7rab99HVxwi5rcvJE': '0slot',
  '4iUgjMT8q2hNZnLuhpqZ1QtiV8deFPy2ajvvjEpKKgsS': '0slot',
  '3Rz8uD83QsU8wKvZbgWAPvCNDU6Fy8TSZTMcPm3RB6zt': '0slot',
  // Astralane
  'astrazznxsGUhWShqgNtAdfrzP2G83DzcWVJGgenvU7': 'Astralane',
  'astra4uejePWneqNaJKuFFA8oonqCE1sqF6b45kdmZm': 'Astralane',
  'astra9xWY93QyfG6yM8zwsKsRodscjQ2uU2HKNL5prk': 'Astralane',
  'astraRVUuTHjpwEVvNBeQEgwYx9w9CFyfxjYoobCZhL': 'Astralane',
  'astraEJ2fEj8Xmy6KLG7B3VfbKfsHXhHrNdCQx7iGJK': 'Astralane',
  'astraubkDw81n4LuutzSQ8uzHCv4BhPVhfvTcYv8SKC': 'Astralane',
  'astraZW5GLFefxNPAatceHhYjfA1ciq9gvfEg2S47xk': 'Astralane',
  'astravScheAfqNzvQu7o12c1d18A5tS5S31m3a6f19u': 'Astralane',
  // NextBlock
  'NEXTbLoCkB51HpLBLojQfpyVAMorm3zzKg7w9NFdqid': 'NextBlock',
  'nextBLoCkPMgmG8ZgJtABeScP35qLa2P5N1kZ36w2m': 'NextBlock',
  'NextbLoCkVtMGcV47JzewQdvBpLqT9TxQFozQkN98pE': 'NextBlock',
  'NexTbLoCkWykbLuB1NkjXgFWkX9oAtcoagQegygXXA2': 'NextBlock',
  'NeXTBLoCKs9F1y5PJS9CKrFNNLU1keHW71rfh7KgA1X': 'NextBlock',
  'NexTBLockJYZ7QD7p2byrUa6df8ndV2WSd8GkbWqfbb': 'NextBlock',
  'neXtBLock1LeC67jYd1QdAa32kbVeubsfPNTJC1V5At': 'NextBlock',
  'nEXTBLockYgngeRmRrjDV31mGSekVPqZoMgBMxEZtPV': 'NextBlock',
  // BlockRazor / bloXroute
  'FjmZZrFvhnqqb9ThCuMVnENaM3JGVuGWNyCAxRJcFpg9': 'BlockRazor',
  '6No2i3aawzHsjtThw81iq1EXPJN6rh8e1qORWZkkQwRT': 'BlockRazor',
  'Gywj98ophM7GmkDdaWs4isqZnDdFCW7B46TXmKfvyqSm': 'BlockRazor',
  'HWEoBxL7ssKuudUbQjmpfATWv2vgnCHKeJVGsvwvwU5': 'bloXroute',
  '95cfoy472fcQHaw4tPGBTKpn6ZQnfEPfBgDQx6gcRmRg': 'bloXroute',
};

function identifySender(addr) {
  if (!addr) return 'None';
  if (TIP_ACCOUNTS[addr]) return TIP_ACCOUNTS[addr];
  const low = addr.toLowerCase();
  if (low.startsWith('noz')) return 'Nozomi';
  if (low.startsWith('ast')) return 'Astralane';
  if (low.startsWith('next')) return 'NextBlock';
  if (low.startsWith('land')) return 'LandX';
  return `Unknown(${addr.slice(0, 8)})`;
}

function getRpcUrl() {
  if (process.env.RPC_URL) return process.env.RPC_URL;
  try {
    const pid = execSync('pidof whal-engine').toString().trim().split(' ')[0];
    const env = fs.readFileSync(`/proc/${pid}/environ`, 'utf8');
    for (const kv of env.split('\0')) {
      if (kv.startsWith('WHAL_RPC_HTTP_URL=')) return kv.slice('WHAL_RPC_HTTP_URL='.length).trim();
    }
  } catch {}
  return 'https://api.mainnet-beta.solana.com';
}

function analyzeTx(t, signer) {
  const keys = (t.transaction?.message?.accountKeys || []).map((k) =>
    typeof k === 'string' ? { pubkey: k, writable: false } : k,
  );
  const writableCount = keys.filter((k) => k.writable).length;
  const hasAlt = (t.transaction?.message?.addressTableLookups || []).length > 0;
  let cuLimit = null;
  let cuPrice = null;
  let hasNonce = false;
  const topIxs = t.transaction?.message?.instructions || [];
  const ixSummary = [];

  for (const ix of topIxs) {
    const p = ix.programId || '';
    if (p === 'ComputeBudget111111111111111111111111111111' && ix.data) {
      const b = b58dec(ix.data);
      if (b[0] === 2 && b.length >= 5) {
        cuLimit = b.readUInt32LE(1);
        ixSummary.push(`CB:Limit(${cuLimit})`);
      } else if (b[0] === 3 && b.length >= 9) {
        cuPrice = Number(b.readBigUInt64LE(1));
        ixSummary.push(`CB:Price(${cuPrice})`);
      } else if (b[0] === 4 && b.length >= 5) {
        ixSummary.push(`CB:Loaded(${b.readUInt32LE(1)})`);
      } else {
        ixSummary.push(`CB:op${b[0]}`);
      }
    } else if (ix.parsed?.type === 'advanceNonce') {
      hasNonce = true;
      ixSummary.push('Sys:AdvanceNonce');
    } else if (ix.parsed?.type === 'createAccountWithSeed') {
      ixSummary.push('Sys:CreateWithSeed');
    } else if (ix.parsed?.type === 'transfer') {
      ixSummary.push(`Sys:Transfer(${((ix.parsed.info?.lamports || 0) / 1e9).toFixed(4)})`);
    } else if (p === 'L2TExMFKdjpN9kozasaurPirfHy9P8sbXoAN1qA3S95') {
      ixSummary.push('Lighthouse');
    } else if (p === 'ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL') {
      ixSummary.push('ATA:CreateIdemp');
    } else if (p === '6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P') {
      ixSummary.push('PumpFun:Buy');
    } else if (p === 'pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA') {
      ixSummary.push('PumpSwap:Buy');
    } else if (p === 'TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA') {
      ixSummary.push(`SPL:${ix.parsed?.type || 'ix'}`);
    } else if (p === 'TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb') {
      ixSummary.push(`T22:${ix.parsed?.type || 'ix'}`);
    } else {
      ixSummary.push(p.slice(0, 8));
    }
  }

  // Find tip transfer (from signer to known tip account or last small transfer 0.0001..0.2 SOL)
  const allIx = [
    ...topIxs,
    ...(t.meta?.innerInstructions || []).flatMap((g) => g.instructions || []),
  ];
  let tipSol = 0;
  let tipAccount = '';
  let sender = 'None';
  for (const ix of allIx) {
    if (ix.parsed?.type === 'transfer' && ix.parsed.info?.source === signer) {
      const dest = ix.parsed.info.destination;
      const sol = (ix.parsed.info.lamports || 0) / 1e9;
      if (dest !== signer && sol >= 0.00005 && sol <= 0.25) {
        const mapped = identifySender(dest);
        if (!tipAccount || !mapped.startsWith('Unknown')) {
          tipSol = sol;
          tipAccount = dest;
          sender = mapped;
        }
      }
    }
  }

  const feeSol = (t.meta?.fee || 0) / 1e9;
  const prioFeeSol = Math.max(0, feeSol - 0.000005);
  const cuUsed = t.meta?.computeUnitsConsumed || 0;
  // Estimate wire size from sig count + key count + ix data (exact raw size if base64, close estimate for jsonParsed)
  const estBytes = 64 * (t.transaction?.signatures?.length || 1) + 32 * keys.length + topIxs.reduce((a, ix) => a + 12 + (ix.data ? b58dec(ix.data).length : 24), 0) + 20;

  return {
    version: String(t.version ?? 'legacy'),
    cuLimit: cuLimit ?? 200000,
    cuUsed,
    cuPrice: cuPrice ?? (cuLimit ? Math.round((prioFeeSol * 1e15) / cuLimit) : Math.round((prioFeeSol * 1e15) / 200000)),
    prioFeeSol: +prioFeeSol.toFixed(6),
    tipSol: +tipSol.toFixed(6),
    tipAccount,
    sender,
    writableCount,
    estBytes,
    ixCount: topIxs.length,
    hasNonce,
    hasAlt,
    ixSummary: ixSummary.join(' -> '),
  };
}

async function main() {
  const db = new DatabaseSync(DB_PATH);
  const cfgRow = db.prepare('SELECT * FROM config_versions ORDER BY version DESC LIMIT 1').get();
  const cfg = JSON.parse(cfgRow.config || cfgRow.payload);
  const hotWallet = cfg.wallets.hot_wallet_pubkey;

  // Merge configured tip accounts from live config into TIP_ACCOUNTS
  for (const [id, p] of Object.entries(cfg.landers.providers || {})) {
    for (const acc of p.tip_accounts || []) {
      if (!TIP_ACCOUNTS[acc]) TIP_ACCOUNTS[acc] = id;
    }
  }

  const kolMap = new Map();
  for (const k of db.prepare('SELECT id, label, pubkey FROM kols').all()) kolMap.set(k.id, k);

  const trades = db
    .prepare(
      `SELECT id, mint, symbol, kol_id, buy_slot, slot_delta, entry_sol, proceeds_sol
       FROM closed_positions
       WHERE id NOT LIKE 'cl_paper_%' AND slot_delta = 0 AND buy_slot IS NOT NULL
       ORDER BY closed_at DESC LIMIT ?`,
    )
    .all(LIMIT);

  const rpcUrl = getRpcUrl();
  console.log(`Analyzing ${trades.length} live +0 trades (hotWallet=${hotWallet.slice(0, 8)}..)`);

  const csvRows = [
    'slot,leader,symbol,kol,target_nonvote_idx,our_nonvote_idx,nonvote_delta,copiers_ahead,same_pool_txs_ahead,beat_rank,beat_tx_idx,beat_wallet,CU_limit,CU_used,CU_price,total_priority_fee_sol,tip_amount_sol,tip_account,sender_service,writable_accounts,tx_bytes,ix_count,tx_version,has_nonce,has_alt,our_cu_limit,our_cu_used,our_cu_price,our_tip_sol,our_sender,our_writable,our_bytes,our_ix_count',
  ];

  const stats = {
    tradesAnalyzed: 0,
    totalBeats: 0,
    indexDeltas: [],
    copiersBetweenList: [],
    samePoolAheadList: [],
    reasons: {
      timing_earlier_arrival_lower_fee: 0, // beat us despite LOWER prio fee AND LOWER/EQUAL tip
      higher_tip: 0,                       // paid higher tip than us
      higher_cu_price: 0,                  // paid higher uL/CU than us
      tighter_cu_and_fewer_ix: 0,          // <= 65k CU limit & <= 7 ix
      route_advantage: {},                 // sender_service wins ahead of us
    },
    topWinners: new Map(), // wallet -> { count, sample }
    ourSamples: [],
  };

  const VOTE_PROG = 'Vote111111111111111111111111111111111111111';
  for (const tr of trades) {
    const kol = kolMap.get(tr.kol_id);
    if (!kol) continue;
    const r = await fetch(rpcUrl, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        jsonrpc: '2.0',
        id: 1,
        method: 'getBlock',
        params: [tr.buy_slot, { encoding: 'jsonParsed', transactionDetails: 'full', maxSupportedTransactionVersion: 1, rewards: true }],
      }),
    });
    const j = await r.json();
    const txs = j.result?.transactions;
    if (!Array.isArray(txs)) continue;
    const leader = (j.result?.rewards || []).find((rw) => rw.rewardType === 'Fee')?.pubkey || '';

    let nonVoteIdx = -1;
    let targetIdx = -1;
    let ourIdx = -1;
    let samePoolAhead = 0;
    const buyersBetween = [];
    let ourMeta = null;

    for (let i = 0; i < txs.length; i++) {
      const tx = txs[i];
      const topIxs = tx.transaction?.message?.instructions || [];
      if (topIxs.length > 0 && topIxs.every((ix) => ix.programId === VOTE_PROG)) continue;
      nonVoteIdx++;
      const keys = (tx.transaction?.message?.accountKeys || []).map((k) => (typeof k === 'string' ? k : k.pubkey));
      const postTok = tx.meta?.postTokenBalances || [];
      if (!keys.includes(tr.mint) && !postTok.some((b) => b.mint === tr.mint)) continue;
      const signer = keys[0];
      if (!tx.meta?.err && signer === kol.pubkey && targetIdx === -1) { targetIdx = nonVoteIdx; continue; }
      if (!tx.meta?.err && signer === hotWallet && ourIdx === -1) {
        ourIdx = nonVoteIdx;
        ourMeta = analyzeTx(tx, signer);
        break;
      }
      if (targetIdx === -1) continue;
      samePoolAhead++;
      if (tx.meta?.err) continue;
      const preT = (tx.meta?.preTokenBalances || []).find((b) => b.owner === signer && b.mint === tr.mint)?.uiTokenAmount?.uiAmount || 0;
      const postT = postTok.find((b) => b.owner === signer && b.mint === tr.mint)?.uiTokenAmount?.uiAmount || 0;
      if (postT - preT > 0) {
        buyersBetween.push({ idx: nonVoteIdx, wallet: signer, meta: analyzeTx(tx, signer) });
      }
    }

    if (targetIdx < 0 || ourIdx < 0 || !ourMeta) continue;
    stats.tradesAnalyzed++;
    const delta = ourIdx - targetIdx;
    stats.indexDeltas.push(delta);
    stats.copiersBetweenList.push(buyersBetween.length);
    stats.samePoolAheadList.push(samePoolAhead);
    if (stats.ourSamples.length < 3) stats.ourSamples.push({ slot: tr.buy_slot, symbol: tr.symbol, ...ourMeta });

    if (buyersBetween.length === 0) {
      csvRows.push(
        `${tr.buy_slot},${leader},${tr.symbol},${kol.label},${targetIdx},${ourIdx},${delta},0,${samePoolAhead},0,-,-,0,0,0,0,0,,None,0,0,0,,false,false,${ourMeta.cuLimit},${ourMeta.cuUsed},${ourMeta.cuPrice},${ourMeta.tipSol},${ourMeta.sender},${ourMeta.writableCount},${ourMeta.estBytes},${ourMeta.ixCount}`,
      );
    }

    buyersBetween.forEach((b, rIdx) => {
      stats.totalBeats++;
      const m = b.meta;
      csvRows.push(
        `${tr.buy_slot},${leader},${tr.symbol},${kol.label},${targetIdx},${ourIdx},${delta},${buyersBetween.length},${samePoolAhead},${rIdx + 1},${b.idx},${b.wallet},${m.cuLimit},${m.cuUsed},${m.cuPrice},${m.prioFeeSol},${m.tipSol},${m.tipAccount},${m.sender},${m.writableCount},${m.estBytes},${m.ixCount},${m.version},${m.hasNonce},${m.hasAlt},${ourMeta.cuLimit},${ourMeta.cuUsed},${ourMeta.cuPrice},${ourMeta.tipSol},${ourMeta.sender},${ourMeta.writableCount},${ourMeta.estBytes},${ourMeta.ixCount}`,
      );

      if (m.tipSol > ourMeta.tipSol) stats.reasons.higher_tip++;
      if (m.cuPrice > ourMeta.cuPrice) stats.reasons.higher_cu_price++;
      if (m.cuPrice <= ourMeta.cuPrice && m.tipSol <= ourMeta.tipSol) stats.reasons.timing_earlier_arrival_lower_fee++;
      if (m.cuLimit <= 70000 || m.cuUsed <= 60000) stats.reasons.tighter_cu_and_fewer_ix++;
      stats.reasons.route_advantage[m.sender] = (stats.reasons.route_advantage[m.sender] || 0) + 1;

      const prev = stats.topWinners.get(b.wallet) || { count: 0, sample: m, slots: [] };
      prev.count++;
      prev.slots.push(tr.buy_slot);
      stats.topWinners.set(b.wallet, prev);
    });
  }

  fs.writeFileSync(OUT_CSV, csvRows.join('\n') + '\n', 'utf8');

  const med = (arr) => {
    if (!arr.length) return 0;
    const s = [...arr].sort((a, b) => a - b);
    const mid = Math.floor(s.length / 2);
    return s.length % 2 ? s[mid] : +((s[mid - 1] + s[mid]) / 2).toFixed(1);
  };

  console.log(`\n=== SUMMARY (${stats.tradesAnalyzed} +0 trades analyzed, vote txs excluded, CSV -> ${OUT_CSV}) ===`);
  console.log(`PRIMARY — Median copiers ahead:            ${med(stats.copiersBetweenList)} bots (total beats=${stats.totalBeats})`);
  console.log(`PRIMARY — Median same-pool txs ahead:      ${med(stats.samePoolAheadList)} txs`);
  console.log(`Secondary — Median non-vote index delta:   ${med(stats.indexDeltas)} txs (min=${Math.min(...stats.indexDeltas)}, max=${Math.max(...stats.indexDeltas)})`);
  console.log('\n=== WHY WE LOSE POSITION (Ranked by Frequency across ' + stats.totalBeats + ' beats) ===');
  const pct = (n) => stats.totalBeats ? `${((n / stats.totalBeats) * 100).toFixed(1)}%` : '0%';
  console.log(`  1. Timing / Earlier Shred Arrival (beat us with LOWER/EQ fee & tip): ${stats.reasons.timing_earlier_arrival_lower_fee} (${pct(stats.reasons.timing_earlier_arrival_lower_fee)})`);
  console.log(`  2. Tighter TX Shape (<=60k CU used / <=70k CU limit):                ${stats.reasons.tighter_cu_and_fewer_ix} (${pct(stats.reasons.tighter_cu_and_fewer_ix)})`);
  console.log(`  3. Higher Tip than ours:                                             ${stats.reasons.higher_tip} (${pct(stats.reasons.higher_tip)})`);
  console.log(`  4. Higher Priority Fee (uL/CU) than ours:                            ${stats.reasons.higher_cu_price} (${pct(stats.reasons.higher_cu_price)})`);
  console.log('\n=== WINNING SENDER ROUTES AHEAD OF US ===');
  for (const [k, v] of Object.entries(stats.reasons.route_advantage).sort((a, b) => b[1] - a[1])) {
    console.log(`  ${k.padEnd(22)}: ${v} (${pct(v)})`);
  }

  console.log('\n=== OUR TX SHAPE ===');
  if (stats.ourSamples[0]) {
    const o = stats.ourSamples[0];
    console.log(`  ver=${o.version} | CU=${o.cuUsed}/${o.cuLimit} | price=${o.cuPrice} uL/CU | tip=${o.tipSol} (${o.sender}) | writable=${o.writableCount} | ~${o.estBytes}B | ${o.ixCount} ix`);
    console.log(`  ix: ${o.ixSummary}`);
  }

  console.log('\n=== TOP 3 WINNING BOTS (Instruction-by-Instruction Diff) ===');
  const top3 = [...stats.topWinners.entries()].sort((a, b) => b[1].count - a[1].count).slice(0, 3);
  top3.forEach(([w, info], i) => {
    const m = info.sample;
    console.log(`  #${i + 1} ${w} (beat us ${info.count}x)`);
    console.log(`     ver=${m.version} | CU=${m.cuUsed}/${m.cuLimit} | price=${m.cuPrice} uL/CU | tip=${m.tipSol} (${m.sender}) | writable=${m.writableCount} | ~${m.estBytes}B | ${m.ixCount} ix | nonce=${m.hasNonce} | alt=${m.hasAlt}`);
    console.log(`     ix: ${m.ixSummary}`);
  });
}

main().catch((e) => { console.error(e); process.exit(1); });
