//! Protected Sell Transaction Builder combining Lighthouse assertions, Program #4
//! (`whal-sell-router`), and `Token::CloseAccount` rent reclaim on 100% exits.

use crate::executor::{
    derive_associated_token_account, AccountMetaSpec, InstructionSpec, ASSOCIATED_TOKEN_PROGRAM_ID,
    SPL_TOKEN_PROGRAM_ID, SYSTEM_PROGRAM_ID, TOKEN_2022_PROGRAM_ID,
};
use crate::ingest::{PubkeyBytes, Venue, WSOL_MINT};
use super::lighthouse::{
    assert_clock_slot_lte, assert_pumpfun_liquidity_floor, assert_sell_dedupe_balance,
};

pub const VENUE_OP_LAUNCHLAB: u8 = 7;
pub const VENUE_OP_PUMPFUN: u8 = 9;
pub const VENUE_OP_RAYDIUM_CPMM: u8 = 11;

pub const FLAG_CLOSE_ACCOUNT: u64 = 1 << 0;
pub const TOKEN_IX_CLOSE_ACCOUNT: u8 = 9;
pub const DEFAULT_POST_SELL_SLOT_TTL: u64 = 8;

#[derive(Debug, Clone)]
pub struct SellTxParams {
    pub sell_router_program: PubkeyBytes,
    pub target_dex_program: PubkeyBytes,
    pub venue: Venue,
    pub hot_wallet: PubkeyBytes,
    pub bot_token_account: PubkeyBytes,
    pub pool_or_curve: PubkeyBytes,
    pub is_token_2022: bool,
    pub pre_balance: u64,
    pub sell_pct: u64,
    pub min_quote_out: u64,
    pub min_liquidity_floor_lamports: u64,
    pub current_slot: u64,
    pub close_on_full_exit: bool,
    pub cpi_accounts: Vec<AccountMetaSpec>,
}

/// Builds the complete Lighthouse-protected exit instruction sequence:
/// 1. Pre-sell Lighthouse `AssertAccountData` on `bot_token_account` (`offset 0x40 >= dedupe_floor`)
/// 2. *(Pump.fun)* Pre-sell Lighthouse `AssertAccountData` on `bonding_curve` (`offset 0x20 > min_liquidity_floor`)
/// 3. Program #4 (`whal-sell-router`) 25-byte percentage sell instruction
/// 4. *(100% exit)* `Token::CloseAccount` to reclaim `0.00203928 SOL` rent to `hot_wallet`
/// 5. Post-sell Lighthouse `AssertClockSysvar(slot <= current_slot + 8)`
pub fn build_protected_sell_instructions(p: &SellTxParams) -> Vec<InstructionSpec> {
    let mut ixs = Vec::with_capacity(5);
    let token_program = if p.is_token_2022 {
        TOKEN_2022_PROGRAM_ID
    } else {
        SPL_TOKEN_PROGRAM_ID
    };

    let direct_native = p.sell_router_program == [0u8; 32]
        || std::env::var("WHAL_DIRECT_NATIVE_DEX")
            .ok()
            .map(|v| matches!(v.trim(), "1" | "true" | "TRUE"))
            .unwrap_or(false);

    if direct_native {
        // Pre-sell Lighthouse balance dedupe on partial sells (Fhbh1D dual-Lighthouse sandwich):
        // guarantees at most 1 racing partial sell lands; duplicates abort in ~664 CU with 0 SOL tip paid.
        if p.sell_pct < 100 && p.pre_balance > 0 {
            ixs.push(assert_sell_dedupe_balance(
                p.bot_token_account,
                p.pre_balance,
                p.sell_pct,
            ));
        }
        // Direct native Pump.fun sell(amount, min_sol_output)
        let sell_amount = if p.pre_balance > 0 {
            ((p.pre_balance as u128 * p.sell_pct.min(100) as u128) / 100).max(1) as u64
        } else {
            1
        };
        // Pump.fun / classic PumpSwap `sell` vs PumpSwap V2 `sell_v2` vs Raydium LaunchLab / CPMM
        const DISC_PUMPFUN_SELL: [u8; 8] = [0x33, 0xe6, 0x85, 0xa4, 0x01, 0x7f, 0x83, 0xad];
        const DISC_PUMPSWAP_SELL_V2: [u8; 8] = [0x5d, 0xf6, 0x82, 0x3c, 0xe7, 0xe9, 0x40, 0xb2];
        const DISC_LAUNCHLAB_SELL: [u8; 8] = [0x95, 0x27, 0xde, 0x9b, 0xd3, 0x7c, 0x98, 0x1a];
        const DISC_CPMM_SWAP_BASE_IN: [u8; 8] = [0x8f, 0xbe, 0x5a, 0xda, 0xc4, 0x1e, 0x33, 0xde];
        let is_pumpswap_v2 = p.venue == Venue::PumpSwap
            && p.cpi_accounts.len() >= 17
            && (p.cpi_accounts[9].pubkey == SPL_TOKEN_PROGRAM_ID
                || p.cpi_accounts[9].pubkey == TOKEN_2022_PROGRAM_ID)
            && p.cpi_accounts[10].pubkey == SPL_TOKEN_PROGRAM_ID
            && p.cpi_accounts[16].pubkey == crate::ingest::detector::PUMPSWAP_PROGRAM_ID;
        let mut native_data = Vec::with_capacity(32);
        match p.venue {
            Venue::RaydiumLaunchLab => {
                native_data.extend_from_slice(&DISC_LAUNCHLAB_SELL);
                native_data.extend_from_slice(&sell_amount.to_le_bytes());
                native_data.extend_from_slice(&p.min_quote_out.to_le_bytes());
                native_data.extend_from_slice(&0u64.to_le_bytes());
            }
            Venue::RaydiumCpmm => {
                native_data.extend_from_slice(&DISC_CPMM_SWAP_BASE_IN);
                native_data.extend_from_slice(&sell_amount.to_le_bytes());
                native_data.extend_from_slice(&p.min_quote_out.to_le_bytes());
            }
            _ => {
                native_data.extend_from_slice(if is_pumpswap_v2 {
                    &DISC_PUMPSWAP_SELL_V2
                } else {
                    &DISC_PUMPFUN_SELL
                });
                native_data.extend_from_slice(&sell_amount.to_le_bytes());
                native_data.extend_from_slice(&p.min_quote_out.to_le_bytes());
            }
        }
        // Pump.fun 2026 sell account layout: swap creator_vault(8) & token_program(9),
        // and strip buy-only global/user volume accumulators [12..14] so fee_config & fee_program sit at [12..14].
        let mut native_accs = p.cpi_accounts.clone();
        let needs_wsol_sell = matches!(
            p.venue,
            Venue::PumpSwap | Venue::RaydiumLaunchLab | Venue::RaydiumCpmm
        );
        let wsol_ata = if needs_wsol_sell {
            let ata = crate::executor::builder::derive_wsol_ata_cached(&p.hot_wallet);
            ixs.push(InstructionSpec {
                label: "create_wsol_ata_for_sell",
                program_id: ASSOCIATED_TOKEN_PROGRAM_ID,
                accounts: vec![
                    AccountMetaSpec { pubkey: p.hot_wallet, is_signer: true, is_writable: true },
                    AccountMetaSpec { pubkey: ata, is_signer: false, is_writable: true },
                    AccountMetaSpec { pubkey: p.hot_wallet, is_signer: false, is_writable: false },
                    AccountMetaSpec { pubkey: WSOL_MINT, is_signer: false, is_writable: false },
                    AccountMetaSpec { pubkey: SYSTEM_PROGRAM_ID, is_signer: false, is_writable: false },
                    AccountMetaSpec { pubkey: SPL_TOKEN_PROGRAM_ID, is_signer: false, is_writable: false },
                ],
                data: vec![1u8],
            });
            if p.venue == Venue::RaydiumCpmm && native_accs.len() >= 13 {
                // Reverse CPMM BUY (WSOL->Token) into SELL (Token->WSOL): swap [4]<->[5], [6]<->[7], [8]<->[9], [10]<->[11]
                native_accs[4] = AccountMetaSpec { pubkey: ata, is_signer: false, is_writable: true };
                native_accs.swap(4, 5);
                native_accs.swap(6, 7);
                native_accs.swap(8, 9);
                native_accs.swap(10, 11);
            } else if native_accs.len() > 6 {
                native_accs[6] = AccountMetaSpec { pubkey: ata, is_signer: false, is_writable: true };
            }
            Some(ata)
        } else {
            None
        };
        if p.venue == Venue::PumpFun && native_accs.len() >= 10 {
            native_accs.swap(8, 9);
            if native_accs.len() >= 16 {
                native_accs.drain(12..14);
            }
        } else if p.venue == Venue::PumpSwap && !is_pumpswap_v2 && native_accs.len() >= 21 {
            native_accs.drain(19..21);
        }
        ixs.push(InstructionSpec {
            label: "direct_native_dex_sell",
            program_id: p.target_dex_program,
            accounts: native_accs,
            data: native_data,
        });
        if let Some(ata) = wsol_ata {
            // Unwrap WSOL proceeds back into native SOL in the hot wallet atomically
            ixs.push(InstructionSpec {
                label: "close_wsol_ata_unwrap_sell",
                program_id: SPL_TOKEN_PROGRAM_ID,
                accounts: vec![
                    AccountMetaSpec { pubkey: ata, is_signer: false, is_writable: true },
                    AccountMetaSpec { pubkey: p.hot_wallet, is_signer: false, is_writable: true },
                    AccountMetaSpec { pubkey: p.hot_wallet, is_signer: true, is_writable: false },
                ],
                data: vec![TOKEN_IX_CLOSE_ACCOUNT],
            });
        }
        if p.sell_pct >= 100 && p.close_on_full_exit {
            ixs.push(InstructionSpec {
                label: "token_close_account_rent_reclaim",
                program_id: token_program,
                accounts: vec![
                    AccountMetaSpec { pubkey: p.bot_token_account, is_signer: false, is_writable: true },
                    AccountMetaSpec { pubkey: p.hot_wallet, is_signer: false, is_writable: true },
                    AccountMetaSpec { pubkey: p.hot_wallet, is_signer: true, is_writable: false },
                ],
                data: vec![TOKEN_IX_CLOSE_ACCOUNT],
            });
        } else if p.sell_pct < 100 && p.current_slot > 0 {
            // Partial TP1 / TWAP drip sells: enforce Lighthouse AssertSysvarClock (slot <= send_slot + 8)
            // so delayed partial sells never fill late into a dip. 100% SL/panic exits remain unrestricted.
            ixs.push(assert_clock_slot_lte(
                p.current_slot.saturating_add(DEFAULT_POST_SELL_SLOT_TTL),
            ));
        }
        return ixs;
    }

    // 1. Pre-sell atomic sell deduplication via Lighthouse (reverts duplicates with Custom(6011)).
    if p.pre_balance > 0 {
        ixs.push(assert_sell_dedupe_balance(
            p.bot_token_account,
            p.pre_balance,
            p.sell_pct,
        ));
    }

    // 2. Pre-sell Pump.fun bonding-curve liquidity floor assertion (offset 0x20).
    if p.venue == Venue::PumpFun && p.min_liquidity_floor_lamports > 0 {
        ixs.push(assert_pumpfun_liquidity_floor(
            p.pool_or_curve,
            p.min_liquidity_floor_lamports,
        ));
    }

    // 3. Program #4 (Percentage Sell Router — exact 25 bytes).
    let venue_op = match p.venue {
        Venue::RaydiumLaunchLab => VENUE_OP_LAUNCHLAB,
        Venue::PumpFun | Venue::PumpSwap => VENUE_OP_PUMPFUN,
        Venue::RaydiumCpmm | Venue::MeteoraDlmm | Venue::Jupiter => VENUE_OP_RAYDIUM_CPMM,
    };
    let flags = if p.sell_pct >= 100 && p.close_on_full_exit {
        FLAG_CLOSE_ACCOUNT
    } else {
        0
    };
    let mut sell_data = Vec::with_capacity(25);
    sell_data.push(venue_op);
    sell_data.extend_from_slice(&p.sell_pct.min(100).to_le_bytes());
    sell_data.extend_from_slice(&flags.to_le_bytes());
    sell_data.extend_from_slice(&p.min_quote_out.to_le_bytes());

    let mut sell_accounts = Vec::with_capacity(4 + p.cpi_accounts.len());
    sell_accounts.push(AccountMetaSpec { pubkey: p.target_dex_program, is_signer: false, is_writable: false });
    sell_accounts.push(AccountMetaSpec { pubkey: p.bot_token_account, is_signer: false, is_writable: true });
    sell_accounts.push(AccountMetaSpec { pubkey: p.hot_wallet, is_signer: true, is_writable: true });
    sell_accounts.push(AccountMetaSpec { pubkey: token_program, is_signer: false, is_writable: false });
    sell_accounts.extend(p.cpi_accounts.iter().cloned());

    ixs.push(InstructionSpec {
        label: "program4_percentage_sell",
        program_id: p.sell_router_program,
        accounts: sell_accounts,
        data: sell_data,
    });

    // 4. On 100% exit, append Token::CloseAccount to reclaim 0.00203928 SOL rent.
    if p.sell_pct >= 100 && p.close_on_full_exit {
        ixs.push(InstructionSpec {
            label: "token_close_account_rent_reclaim",
            program_id: token_program,
            accounts: vec![
                AccountMetaSpec { pubkey: p.bot_token_account, is_signer: false, is_writable: true },
                AccountMetaSpec { pubkey: p.hot_wallet, is_signer: false, is_writable: true },
                AccountMetaSpec { pubkey: p.hot_wallet, is_signer: true, is_writable: false },
            ],
            data: vec![TOKEN_IX_CLOSE_ACCOUNT],
        });
    }

    // 5. Post-sell Lighthouse Clock Sysvar assertion (slot <= current_slot + 8).
    ixs.push(assert_clock_slot_lte(
        p.current_slot.saturating_add(DEFAULT_POST_SELL_SLOT_TTL),
    ));

    ixs
}
