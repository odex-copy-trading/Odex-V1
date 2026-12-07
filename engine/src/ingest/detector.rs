//! Sub-millisecond Trigger Detectors:
//! 1. KOL Buy Detector (Pump.fun, PumpSwap, Raydium LaunchLab)
//! 2. 0-Block Launch Detector (Pump.fun CreateV2 & Raydium LaunchLab Initialize)

use std::collections::HashMap;
use std::sync::{Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use tracing::info;

use super::state::{BalanceCache, WatchlistCache};
use super::types::{
    compute_opportunity_key, DecodedInstruction, DecodedTx, LaunchFilterConfig, PubkeyBytes,
    StrategyId, TriggerEvent, TriggerKind, Venue, WSOL_MINT,
};

/// Program IDs (32-byte raw keys).
/// Pump.fun (`6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P`)
pub const PUMPFUN_PROGRAM_ID: PubkeyBytes = [
    0x01, 0x56, 0xe0, 0xf6, 0x93, 0x66, 0x5a, 0xcf,
    0x44, 0xdb, 0x15, 0x68, 0xbf, 0x17, 0x5b, 0xaa,
    0x51, 0x89, 0xcb, 0x97, 0xf5, 0xd2, 0xff, 0x3b,
    0x65, 0x5d, 0x2b, 0xb6, 0xfd, 0x6d, 0x18, 0xb0,
];

/// PumpSwap AMM (`pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA`)
pub const PUMPSWAP_PROGRAM_ID: PubkeyBytes = [
    0x0c, 0x14, 0xde, 0xfc, 0x82, 0x5e, 0xc6, 0x76,
    0x94, 0x25, 0x08, 0x18, 0xbb, 0x65, 0x40, 0x65,
    0xf4, 0x29, 0x8d, 0x31, 0x56, 0xd5, 0x71, 0xb4,
    0xd4, 0xf8, 0x09, 0x0c, 0x18, 0xe9, 0xa8, 0x63,
];

/// Raydium LaunchLab (`LanMV9sAd7wArD4vJFi2qDdfnVhFxYSUg6eADduJ3uj`) — verified mainnet bytes
pub const LAUNCHLAB_PROGRAM_ID: PubkeyBytes = [
    0x05, 0x04, 0x3b, 0x95, 0x4d, 0xca, 0x26, 0xe1,
    0xef, 0x91, 0xb5, 0x2c, 0x4f, 0x8f, 0x89, 0xaf,
    0x8a, 0x6f, 0x5a, 0xc8, 0xc6, 0x21, 0x56, 0xf1,
    0x71, 0xcf, 0x0f, 0x21, 0xac, 0x51, 0xc9, 0x22,
];

/// Raydium CPMM (`CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C`) — verified mainnet bytes
pub const RAYDIUM_CPMM_PROGRAM_ID: PubkeyBytes = [
    0xa9, 0x2a, 0x5a, 0x8b, 0x4f, 0x29, 0x59, 0x52,
    0x84, 0x25, 0x50, 0xaa, 0x93, 0xfd, 0x5b, 0x95,
    0xb5, 0xac, 0xe6, 0xa8, 0xeb, 0x92, 0x0c, 0x93,
    0x94, 0x2e, 0x43, 0x69, 0x0c, 0x20, 0xec, 0x73,
];

/// Raydium LaunchLab authority PDA (`WLHv2UAZm6z4KyaaELi5pjdbJh6RESMva1Rnn8pJVVh`)
const LAUNCHLAB_AUTH: PubkeyBytes = [
    0x07, 0x83, 0xa8, 0x15, 0x26, 0x21, 0x0f, 0x94,
    0xa0, 0xe8, 0xe8, 0x4d, 0x20, 0x87, 0x00, 0x3b,
    0x3a, 0x42, 0x60, 0xd2, 0x9c, 0xe7, 0x9d, 0xac,
    0xfe, 0x21, 0xa4, 0xea, 0x77, 0x1f, 0xa6, 0x28,
];

/// Raydium CPMM authority PDA (`GpMZbSM2GgvTKHJirzeGfMFoaZ8UR2X7F4v8vHTvxFbL`)
const RAYDIUM_CPMM_AUTH: PubkeyBytes = [
    0xeb, 0x00, 0xd9, 0xf5, 0xb2, 0x92, 0xb4, 0x21,
    0x4a, 0xc7, 0xd0, 0x37, 0xb4, 0xd6, 0xf0, 0x64,
    0x50, 0xb9, 0x64, 0x60, 0x0d, 0xf3, 0x73, 0x05,
    0x2b, 0xb5, 0xe8, 0x4f, 0x2f, 0x8e, 0x9a, 0x67,
];

/// FlashX Router (`FLASHX8DrLbgeR8FcfNV1F5krxYcYMUdBkrP1EPBtxB9`)
pub const FLASHX_PROGRAM_ID: PubkeyBytes = [
    0xd4, 0xec, 0x52, 0x54, 0x47, 0xdd, 0xd3, 0x93,
    0x5b, 0x8a, 0xd9, 0xd4, 0x19, 0xbd, 0x76, 0x17,
    0xcb, 0xaf, 0x39, 0xde, 0x62, 0x4a, 0x03, 0x6f,
    0x3b, 0x90, 0x25, 0x82, 0xf3, 0x42, 0xe6, 0xa0,
];

/// 8-byte Anchor discriminators for buy and launch instructions.
pub const DISC_PUMPFUN_BUY: [u8; 8] = [0x66, 0x06, 0x3d, 0x12, 0x01, 0xda, 0xeb, 0xea];
pub const DISC_PUMPFUN_BUY_V2: [u8; 8] = [0xb8, 0x17, 0xee, 0x61, 0x67, 0xc5, 0xd3, 0x3d];
pub const DISC_PUMPFUN_BUY_V3: [u8; 8] = [0x07, 0x05, 0x1d, 0xc4, 0xf5, 0x17, 0x65, 0x50];
pub const DISC_PUMPFUN_BUY_EXACT_QUOTE_V3: [u8; 8] = [0xc6, 0x2e, 0x15, 0x52, 0xb4, 0xd9, 0xe8, 0x70];
pub const DISC_PUMPFUN_BUY_EXACT_QUOTE_IN_V2: [u8; 8] = [0xc2, 0xab, 0x1c, 0x46, 0x68, 0x4d, 0x5b, 0x2f];
pub const DISC_PUMPFUN_BUY_EXACT_QUOTE_IN_V3: [u8; 8] = [0xe1, 0xf7, 0x50, 0x1e, 0xd5, 0xb3, 0x84, 0x88];
pub const DISC_PUMPFUN_BUY_EXACT_SOL_IN: [u8; 8] = [0x38, 0xfc, 0x74, 0x08, 0x9e, 0xdf, 0xcd, 0x5f];
pub const DISC_PUMPFUN_BUY_EXACT_SOL_IN_V2: [u8; 8] = [0x5e, 0x8f, 0xa6, 0x98, 0x98, 0x76, 0x18, 0x2a];
pub const DISC_PUMPFUN_BUY_EXACT_SOL_IN_V3: [u8; 8] = [0x2a, 0x39, 0xbe, 0xb0, 0x4b, 0x3d, 0x9e, 0x7f];
pub const DISC_PUMPFUN_CREATE_V2: [u8; 8] = [0x18, 0x1e, 0xc8, 0x28, 0x05, 0x1c, 0x07, 0x77];
pub const DISC_PUMPFUN_CREATE_V2_TOKEN2022: [u8; 8] = [0xd6, 0x90, 0x4c, 0xec, 0x5f, 0x8b, 0x31, 0xb4];
pub const DISC_PUMPSWAP_BUY: [u8; 8] = [0x66, 0x06, 0x3d, 0x12, 0x01, 0xda, 0xeb, 0xea];
pub const DISC_PUMPSWAP_BUY_EXACT_QUOTE_IN: [u8; 8] = [0xc6, 0x2e, 0x15, 0x52, 0xb4, 0xd9, 0xe8, 0x70];
pub const DISC_LAUNCHLAB_BUY_EXACT_IN: [u8; 8] = [0xfa, 0xea, 0x0d, 0x7b, 0xd5, 0x9c, 0x13, 0xec];
pub const DISC_RAYDIUM_CPMM_SWAP_BASE_IN: [u8; 8] = [0x8f, 0xbe, 0x5a, 0xda, 0xc4, 0x1e, 0x33, 0xde];
pub const DISC_LAUNCHLAB_INITIALIZE: [u8; 8] = [0xaf, 0xaf, 0x6d, 0x1f, 0x0d, 0x98, 0x9b, 0xed];

// Verified 2026 mainnet Pump.fun static accounts for 0.1ms zero-RPC 18-account LocalShred Buy builder.
const PUMP_GLOBAL: PubkeyBytes = [0x3a, 0x86, 0x5e, 0x69, 0xee, 0x0f, 0x54, 0x80, 0xca, 0xbc, 0xf6, 0x63, 0x57, 0xe4, 0xdc, 0x2f, 0x18, 0xd5, 0x8d, 0x45, 0xc1, 0xea, 0x74, 0x89, 0xfb, 0x37, 0x23, 0xd9, 0x79, 0x3c, 0x72, 0xa6];
const PUMP_FEE_STD: PubkeyBytes = [0x17, 0x6c, 0xb2, 0x84, 0xb5, 0xbc, 0x50, 0x95, 0xcc, 0x34, 0x30, 0x16, 0x93, 0xe2, 0xcf, 0x68, 0xe2, 0x22, 0x4b, 0x41, 0x8c, 0x63, 0x9c, 0x45, 0xc8, 0xa6, 0x85, 0x58, 0x68, 0x5a, 0x08, 0x6d];
pub(crate) const PUMP_FEE_MAYHEM: PubkeyBytes = [0xe8, 0x93, 0x14, 0x1f, 0xb1, 0x8e, 0x9f, 0x15, 0x74, 0xd8, 0x10, 0xe1, 0x78, 0xe1, 0x9e, 0x30, 0x60, 0x4e, 0x31, 0x75, 0xaa, 0x2e, 0x4a, 0x32, 0xdf, 0xc8, 0x60, 0x07, 0x27, 0xd1, 0x07, 0x09];
const PUMP_EVENT_AUTH: PubkeyBytes = [0xac, 0xf1, 0x36, 0xeb, 0x01, 0xfc, 0x1c, 0x4e, 0x88, 0x3d, 0x23, 0xc8, 0xb5, 0x84, 0x4a, 0xb5, 0x9a, 0x37, 0xf6, 0x6a, 0xdd, 0x57, 0xc5, 0xe9, 0xac, 0x3b, 0x53, 0xe0, 0x59, 0xd3, 0x5c, 0x64];
const PUMP_GLOBAL_VOL: PubkeyBytes = [0xfa, 0x09, 0x11, 0xa5, 0x48, 0x63, 0x41, 0x2d, 0x63, 0x1f, 0x4e, 0x07, 0x87, 0x03, 0x29, 0x6c, 0x03, 0x5f, 0x0d, 0x13, 0x33, 0xa0, 0xd9, 0xc8, 0x83, 0x8d, 0x73, 0xb7, 0x10, 0xfe, 0x6e, 0x2d];
const PUMP_FEE_CFG: PubkeyBytes = [0x6f, 0x9a, 0xb4, 0xa4, 0xf1, 0x95, 0x8d, 0xc0, 0xa9, 0xc9, 0x4c, 0x3f, 0xb7, 0x2c, 0x07, 0x99, 0x58, 0x43, 0xed, 0xa4, 0x85, 0xe3, 0xa2, 0x4f, 0x10, 0xc6, 0x93, 0x99, 0xf8, 0x19, 0x94, 0x0f];
const PUMP_FEE_PROG: PubkeyBytes = [0x0c, 0x35, 0xff, 0xa9, 0x05, 0x5a, 0x8e, 0x56, 0x8d, 0xa8, 0xf7, 0xbc, 0x07, 0x56, 0x15, 0x27, 0x4c, 0xf1, 0xc9, 0x2c, 0xa4, 0x1f, 0x40, 0x00, 0x9c, 0x51, 0x6a, 0xa4, 0x14, 0xc2, 0x7c, 0x70];
const PUMP_BUYBACK_0: PubkeyBytes = [0x43, 0x9e, 0x65, 0x10, 0xc0, 0x3d, 0x65, 0xfa, 0xd9, 0x31, 0xe8, 0x9d, 0x04, 0xbe, 0x0b, 0xb7, 0x0d, 0x51, 0x97, 0x1f, 0x51, 0xc4, 0x15, 0xfb, 0x34, 0x4c, 0x07, 0xdb, 0x41, 0x9f, 0x21, 0x22];
const ATA_PROGRAM_ID: PubkeyBytes = [0x8c, 0x97, 0x25, 0x8f, 0x4e, 0x24, 0x89, 0xf1, 0xbb, 0x3d, 0x10, 0x29, 0x14, 0x8e, 0x0d, 0x83, 0x0b, 0x5a, 0x13, 0x99, 0xda, 0xff, 0x10, 0x84, 0x04, 0x8e, 0x7b, 0xd8, 0xdb, 0xe9, 0xf8, 0x59];
const SYSTEM_PROGRAM_ID: PubkeyBytes = [0u8; 32];

// Phase 2: Known non-SOL quote mints (USDC, USDT, BONK, USD1) & Meteora DLMM / Orca / Raydium AMM/CLMM program IDs.
pub const USDC_MINT: PubkeyBytes = [0xc6, 0xfa, 0x7a, 0xf3, 0xbe, 0xdb, 0xad, 0x3a, 0x3d, 0x65, 0xf3, 0x6a, 0xab, 0xc9, 0x74, 0x31, 0xb1, 0xbb, 0xe4, 0xc2, 0xd2, 0xf6, 0xe0, 0xe4, 0x7c, 0xa6, 0x02, 0x03, 0x45, 0x2f, 0x5d, 0x61];
pub const USDT_MINT: PubkeyBytes = [0xce, 0x01, 0x0e, 0x60, 0xaf, 0xed, 0xb2, 0x27, 0x17, 0xbd, 0x63, 0x19, 0x2f, 0x54, 0x14, 0x5a, 0x3f, 0x96, 0x5a, 0x33, 0xbb, 0x82, 0xd2, 0xc7, 0x02, 0x9e, 0xb2, 0xce, 0x1e, 0x20, 0x82, 0x64];
pub const BONK_MINT: PubkeyBytes = [0xbc, 0x07, 0xc5, 0x6e, 0x60, 0xad, 0x3d, 0x3f, 0x17, 0x73, 0x82, 0xea, 0xc6, 0x54, 0x8f, 0xba, 0x1f, 0xd3, 0x2c, 0xfd, 0x90, 0xca, 0x02, 0xb3, 0xe7, 0xcf, 0xa1, 0x85, 0xfd, 0xce, 0x73, 0x98];
pub const USD1_MINT: PubkeyBytes = [0x07, 0x07, 0x2f, 0x05, 0x4a, 0xb4, 0x8d, 0x98, 0x7d, 0xa4, 0xe5, 0x96, 0x9e, 0x63, 0x2c, 0xdd, 0xf3, 0x8d, 0xd6, 0x41, 0x41, 0x34, 0x9d, 0xa4, 0x1b, 0x0b, 0x69, 0x5b, 0x91, 0xd1, 0x5c, 0x3a];
pub const METEORA_DLMM_PROGRAM_ID: PubkeyBytes = [0x04, 0xe9, 0xe1, 0x2f, 0xbc, 0x84, 0xe8, 0x26, 0xc9, 0x32, 0xcc, 0xe9, 0xe2, 0x64, 0x0c, 0xce, 0x15, 0x59, 0x0c, 0x1c, 0x62, 0x73, 0xb0, 0x92, 0x57, 0x08, 0xba, 0x3b, 0x85, 0x20, 0xb0, 0xbc];
pub const ORCA_WHIRLPOOL_PROGRAM_ID: PubkeyBytes = [0x0e, 0x03, 0x68, 0x5f, 0x8e, 0x90, 0x90, 0x53, 0xe4, 0x58, 0x12, 0x1c, 0x66, 0xf5, 0xa7, 0x6a, 0xed, 0xc7, 0x70, 0x6a, 0xa1, 0x1c, 0x82, 0xf8, 0xaa, 0x95, 0x2a, 0x8f, 0x2b, 0x78, 0x79, 0xa9];
pub const RAYDIUM_AMM_V4_PROGRAM_ID: PubkeyBytes = [0x4b, 0xd9, 0x49, 0xc4, 0x36, 0x02, 0xc3, 0x3f, 0x20, 0x77, 0x90, 0xed, 0x16, 0xa3, 0x52, 0x4c, 0xa1, 0xb9, 0x97, 0x5c, 0xf1, 0x21, 0xa2, 0xa9, 0x0c, 0xff, 0xec, 0x7d, 0xf8, 0xb6, 0x8a, 0xcd];
pub const RAYDIUM_CLMM_PROGRAM_ID: PubkeyBytes = [0xa5, 0xd5, 0xca, 0x9e, 0x04, 0xcf, 0x5d, 0xb5, 0x90, 0xb7, 0x14, 0xba, 0x2f, 0xe3, 0x2c, 0xb1, 0x59, 0x13, 0x3f, 0xc1, 0xc1, 0x92, 0xb7, 0x22, 0x57, 0xfd, 0x07, 0xd3, 0x9c, 0xb0, 0x40, 0x1e];

#[inline]
fn is_known_quote_mint(pk: &PubkeyBytes) -> bool {
    *pk == WSOL_MINT || *pk == USDC_MINT || *pk == USDT_MINT || *pk == BONK_MINT || *pk == USD1_MINT
}

pub fn find_pda(seeds: &[&[u8]], program_id: &PubkeyBytes) -> PubkeyBytes {
    const PDA_MARKER: &[u8] = b"ProgramDerivedAddress";
    for bump in (0u8..=255).rev() {
        let mut h = Sha256::new();
        for s in seeds {
            h.update(s);
        }
        h.update([bump]);
        h.update(program_id);
        h.update(PDA_MARKER);
        let digest = h.finalize();
        let mut cand = [0u8; 32];
        cand.copy_from_slice(&digest);
        if ed25519_dalek::VerifyingKey::from_bytes(&cand).is_err() {
            return cand;
        }
    }
    [0u8; 32]
}

/// Derives Pump.fun's `creator_vault` PDA (`["creator-vault", creator]`) for live sell refreshes.
pub fn derive_pumpfun_creator_vault(creator: &PubkeyBytes) -> PubkeyBytes {
    find_pda(&[b"creator-vault", creator], &PUMPFUN_PROGRAM_ID)
}

/// 0.1ms zero-RPC, zero-ALT 18-account Pump.fun Buy builder for Slot +0 LocalShred execution.
/// Builds a clean 17-account Pump.fun BuyExactQuoteInV3 slice from verified (mint, bonding_curve,
/// is_token_2022, fee_recipient_or_social_pda) so cold ALTs on trailing static accounts ([14..17])
/// never fall back to classic 18-acc BuyExactSolIn (which hits fee_recipient.rs:20 Custom 6000 on V3/Mayhem coins).
pub(crate) fn build_local_pumpfun_v3_accounts(
    mint: PubkeyBytes,
    bonding_curve: PubkeyBytes,
    is_token_2022: bool,
    fee_recipient_acc: PubkeyBytes,
) -> Vec<PubkeyBytes> {
    let token_prog = if is_token_2022 {
        crate::executor::TOKEN_2022_PROGRAM_ID
    } else {
        crate::executor::SPL_TOKEN_PROGRAM_ID
    };
    let assoc_curve = find_pda(&[&bonding_curve, &token_prog, &mint], &ATA_PROGRAM_ID);
    let bc_quote_ata = find_pda(
        &[&bonding_curve, &crate::executor::SPL_TOKEN_PROGRAM_ID, &WSOL_MINT],
        &ATA_PROGRAM_ID,
    );
    vec![
        PUMP_GLOBAL,                            // [0] global
        mint,                                   // [1] mint
        WSOL_MINT,                              // [2] quote_mint (WSOL)
        token_prog,                             // [3] base_token_prog (SPL or T22)
        crate::executor::SPL_TOKEN_PROGRAM_ID,  // [4] quote_token_prog (SPL)
        bonding_curve,                          // [5] bonding_curve (w)
        assoc_curve,                            // [6] associated_bonding_curve (w)
        bc_quote_ata,                           // [7] bonding_curve_quote_ata (w)
        [0u8; 32],                              // [8] user (sw -> hot_wallet in builder)
        [0u8; 32],                              // [9] user_base_ata (w -> ephemeral_ata in builder)
        [0u8; 32],                              // [10] user_quote_ata (w -> wsol_ata in builder)
        [0u8; 32],                              // [11] user_vol_acc (w -> user_vol_pda in builder)
        PUMP_FEE_CFG,                           // [12] fee_config
        fee_recipient_acc,                      // [13] fee_recipient / social_fee_pda (w)
        SYSTEM_PROGRAM_ID,                      // [14] system_program
        PUMP_EVENT_AUTH,                        // [15] event_authority
        PUMPFUN_PROGRAM_ID,                     // [16] program
    ]
}

pub(crate) fn build_local_pumpfun_buy_accounts(
    mint: PubkeyBytes,
    bonding_curve: PubkeyBytes,
    creator: PubkeyBytes,
    is_token_2022: bool,
    is_mayhem: bool,
    bundled_buy_accounts: &[PubkeyBytes],
) -> Vec<PubkeyBytes> {
    // Only borrow accounts[1, 4, 8, 9, 16] when the dev buy uses the classic layout
    // ([2] == mint && [3] == bonding_curve). New 2026 BuyV2/BuyExactQuoteInV2/V3 shift
    // those indices ([1] == mint, [2] == WSOL), so derive exact PDAs locally instead.
    let is_classic_layout = bundled_buy_accounts.get(2) == Some(&mint)
        && bundled_buy_accounts.get(3) == Some(&bonding_curve);
    let pick = |idx: usize, fallback: PubkeyBytes| -> PubkeyBytes {
        if !is_classic_layout {
            return fallback;
        }
        bundled_buy_accounts
            .get(idx)
            .copied()
            .filter(|k| *k != [0u8; 32])
            .unwrap_or(fallback)
    };
    let token_prog = pick(
        8,
        if is_token_2022 {
            crate::executor::TOKEN_2022_PROGRAM_ID
        } else {
            crate::executor::SPL_TOKEN_PROGRAM_ID
        },
    );
    let fee_recipient = pick(1, if is_mayhem { PUMP_FEE_MAYHEM } else { PUMP_FEE_STD });
    let assoc_curve = pick(4, find_pda(&[&bonding_curve, &token_prog, &mint], &ATA_PROGRAM_ID));
    // On 27-account 2026 BuyV2/BuyExactQuoteInV2 layouts ([1]==mint, [2]==WSOL), Pump.fun puts
    // the exact on-chain creator_vault (including fee-sharing/cashback PDAs!) at index [16].
    let is_v2_wsol_layout = bundled_buy_accounts.get(1) == Some(&mint)
        && bundled_buy_accounts.get(2) == Some(&WSOL_MINT);
    let is_v2_27_layout = is_v2_wsol_layout && bundled_buy_accounts.len() >= 26;
    let v2_creator_vault = if is_v2_27_layout {
        bundled_buy_accounts.get(16).copied().filter(|k| *k != [0u8; 32])
    } else if is_v2_wsol_layout && bundled_buy_accounts.len() >= 16 && bundled_buy_accounts.get(16) != Some(&PUMPFUN_PROGRAM_ID) {
        // 23-acc FlashX / Axiom / Padre V2 slices place creator_vault at index [9]
        bundled_buy_accounts.get(9).copied().filter(|k| *k != [0u8; 32])
    } else {
        None
    };
    let creator_vault = v2_creator_vault
        .unwrap_or_else(|| pick(9, find_pda(&[b"creator-vault", &creator], &PUMPFUN_PROGRAM_ID)));
    let bc_v2 = pick(16, find_pda(&[b"bonding-curve-v2", &mint], &PUMPFUN_PROGRAM_ID));
    vec![
        PUMP_GLOBAL,        // [0] global
        fee_recipient,      // [1] fee_recipient (standard vs mayhem)
        mint,               // [2] mint
        bonding_curve,      // [3] bonding_curve
        assoc_curve,        // [4] associated_bonding_curve
        [0u8; 32],          // [5] assoc_user (substituted with ephemeral_ata in builder)
        [0u8; 32],          // [6] user (substituted with hot_wallet in builder)
        SYSTEM_PROGRAM_ID,  // [7] system_program
        token_prog,         // [8] token_program (SPL vs Token-2022)
        creator_vault,      // [9] creator_vault
        PUMP_EVENT_AUTH,    // [10] event_authority
        PUMPFUN_PROGRAM_ID, // [11] program
        PUMP_GLOBAL_VOL,    // [12] global_volume_accumulator
        [0u8; 32],          // [13] user_volume_accumulator (substituted in builder)
        PUMP_FEE_CFG,       // [14] fee_config
        PUMP_FEE_PROG,      // [15] fee_program
        bc_v2,              // [16] bonding_curve_v2
        PUMP_BUYBACK_0,     // [17] buyback_fee_recipient
    ]
}

#[inline]
fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

#[inline]
fn read_u64(data: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(data.get(off..off + 8)?.try_into().ok()?))
}

fn read_borsh_string(data: &[u8], off: &mut usize) -> Option<String> {
    let len = u32::from_le_bytes(data.get(*off..*off + 4)?.try_into().ok()?) as usize;
    *off += 4;
    if len > 256 || *off + len > data.len() {
        return None;
    }
    let s = core::str::from_utf8(&data[*off..*off + len]).ok()?.to_string();
    *off += len;
    Some(s)
}

struct ParsedBuy {
    venue: Venue,
    mint: PubkeyBytes,
    quote_mint: PubkeyBytes,
    pool_pda: PubkeyBytes,
    estimated_spend: u64,
    ix_accounts: Vec<PubkeyBytes>,
}

struct ParsedLaunch {
    venue: Venue,
    strategy_id: StrategyId,
    mint: PubkeyBytes,
    quote_mint: PubkeyBytes,
    pool_pda: PubkeyBytes,
    creator: PubkeyBytes,
    is_token_2022: bool,
    is_mayhem: bool,
    name: String,
    symbol: String,
    uri: String,
    ix_accounts: Vec<PubkeyBytes>,
}

fn parse_buy_ix(ix: &DecodedInstruction) -> Option<ParsedBuy> {
    let disc: [u8; 8] = ix.data.get(0..8)?.try_into().ok()?;
    if ix.program_id == PUMPFUN_PROGRAM_ID {
        let is_exact_in = disc == DISC_PUMPFUN_BUY_EXACT_QUOTE_V3
            || disc == DISC_PUMPFUN_BUY_EXACT_QUOTE_IN_V2
            || disc == DISC_PUMPFUN_BUY_EXACT_QUOTE_IN_V3
            || disc == DISC_PUMPFUN_BUY_EXACT_SOL_IN
            || disc == DISC_PUMPFUN_BUY_EXACT_SOL_IN_V2
            || disc == DISC_PUMPFUN_BUY_EXACT_SOL_IN_V3;
        let is_amount_max_sol = disc == DISC_PUMPFUN_BUY
            || disc == DISC_PUMPFUN_BUY_V2
            || disc == DISC_PUMPFUN_BUY_V3;
        if is_exact_in || is_amount_max_sol {
            // Classic Pump.fun buy: [global(0), fee_recipient(1), mint(2), bonding_curve(3), ...]
            // New 2026 BuyV2 / BuyExactQuoteInV2/V3: [global(0), mint(1), WSOL(2), token_prog(3), ...]
            let is_v2_layout = ix.accounts.get(2) == Some(&WSOL_MINT);
            let (mint, pool_pda) = if is_v2_layout {
                let m = *ix.accounts.get(1)?;
                if m == [0u8; 32] || m == WSOL_MINT {
                    return None;
                }
                let curve = if ix.accounts.get(4) == Some(&crate::executor::SPL_TOKEN_PROGRAM_ID) {
                    ix.accounts
                        .get(5)
                        .copied()
                        .filter(|c| *c != [0u8; 32] && *c != m && *c != WSOL_MINT)
                } else {
                    None
                }
                .unwrap_or_else(|| find_pda(&[b"bonding-curve", &m], &PUMPFUN_PROGRAM_ID));
                (m, curve)
            } else {
                let m = *ix.accounts.get(2)?;
                let c = *ix.accounts.get(3)?;
                if m == [0u8; 32] || m == WSOL_MINT || c == [0u8; 32] {
                    return None;
                }
                (m, c)
            };
            let estimated_spend = if is_exact_in {
                read_u64(&ix.data, 8)?
            } else {
                // buy / buy_v2 / buy_v3(amount, max_sol_cost): compute exact x*y=k Pump.fun launch SOL cost
                // from `amount` [8..16] instead of inflated slippage ceiling `max_sol_cost` [16..24].
                let tok_amt = read_u64(&ix.data, 8)? as u128;
                let max_sol = read_u64(&ix.data, 16).unwrap_or(u64::MAX);
                const V_SOL_INIT: u128 = 30_000_000_000;
                const V_TOK_INIT: u128 = 1_073_000_000_000_000;
                if tok_amt > 0 && tok_amt < V_TOK_INIT {
                    let exact_sol = (V_SOL_INIT * tok_amt) / (V_TOK_INIT - tok_amt);
                    (exact_sol as u64).min(max_sol)
                } else {
                    max_sol
                }
            };
            let is_v3_direct = is_v2_layout
                && ix.accounts.len() >= 14
                && ix.accounts.get(13).copied().unwrap_or([0u8; 32]) != [0u8; 32]
                && (ix.accounts.get(16) == Some(&PUMPFUN_PROGRAM_ID)
                    || ix.accounts.get(12) == Some(&PUMP_FEE_CFG)
                    || disc == DISC_PUMPFUN_BUY_EXACT_QUOTE_IN_V3
                    || disc == DISC_PUMPFUN_BUY_EXACT_SOL_IN_V3
                    || disc == DISC_PUMPFUN_BUY_V3);
            let normalized_accounts = if is_v3_direct {
                let is_t22 = ix.accounts.get(3) == Some(&crate::executor::TOKEN_2022_PROGRAM_ID);
                build_local_pumpfun_v3_accounts(mint, pool_pda, is_t22, ix.accounts[13])
            } else if is_v2_layout {
                let is_t22 = ix.accounts.get(3) == Some(&crate::executor::TOKEN_2022_PROGRAM_ID);
                let is_mayhem = ix.accounts.contains(&PUMP_FEE_MAYHEM);
                build_local_pumpfun_buy_accounts(mint, pool_pda, [0u8; 32], is_t22, is_mayhem, &ix.accounts)
            } else {
                ix.accounts.clone()
            };
            return Some(ParsedBuy {
                venue: Venue::PumpFun,
                mint,
                quote_mint: WSOL_MINT,
                pool_pda,
                estimated_spend,
                ix_accounts: normalized_accounts,
            });
        }
    }

    const DISC_PUMPSWAP_BUY_EXACT_QUOTE_IN_V2: [u8; 8] = [0xc2, 0xab, 0x1c, 0x46, 0x68, 0x4d, 0x5b, 0x2f];
    if ix.program_id == PUMPSWAP_PROGRAM_ID
        && (disc == DISC_PUMPSWAP_BUY || disc == DISC_PUMPSWAP_BUY_EXACT_QUOTE_IN || disc == DISC_PUMPSWAP_BUY_EXACT_QUOTE_IN_V2)
    {
        // PumpSwap buy / buy_exact_quote_in / V2 layout: [pool(0), user(1), global_config(2), base_mint(3), quote_mint(4), ...]
        const DIRECT_USDC: PubkeyBytes = [
            0xc6, 0xfa, 0x7a, 0xf3, 0xbe, 0xdb, 0xad, 0x3a, 0x3d, 0x65, 0xf3, 0x6a, 0xab, 0xc9, 0x74, 0x31,
            0xb1, 0xbb, 0xe4, 0xc2, 0xd2, 0xf6, 0xe0, 0xe4, 0x7c, 0xa6, 0x02, 0x03, 0x45, 0x2f, 0x5d, 0x61,
        ];
        const DIRECT_USDT: PubkeyBytes = [
            0xce, 0x01, 0x0e, 0x60, 0xaf, 0xed, 0xb2, 0x27, 0x17, 0xbd, 0x63, 0x19, 0x2f, 0x54, 0x14, 0x5a,
            0x3f, 0x96, 0x5a, 0x33, 0xbb, 0x82, 0xd2, 0xc7, 0x02, 0x9e, 0xb2, 0xce, 0x1e, 0x20, 0x82, 0x64,
        ];
        let pool_pda = *ix.accounts.get(0)?;
        let mint = *ix.accounts.get(3)?;
        let quote_mint = *ix.accounts.get(4)?;
        if pool_pda == [0u8; 32] || mint == [0u8; 32] || mint == WSOL_MINT || mint == DIRECT_USDC || mint == DIRECT_USDT {
            return None;
        }
        let estimated_spend = if disc == DISC_PUMPSWAP_BUY_EXACT_QUOTE_IN || disc == DISC_PUMPSWAP_BUY_EXACT_QUOTE_IN_V2 {
            read_u64(&ix.data, 8)?
        } else {
            read_u64(&ix.data, 16)?
        };
        return Some(ParsedBuy {
            venue: Venue::PumpSwap,
            mint,
            quote_mint,
            pool_pda,
            estimated_spend,
            ix_accounts: ix.accounts.clone(),
        });
    }

    if ix.program_id == LAUNCHLAB_PROGRAM_ID && disc == DISC_LAUNCHLAB_BUY_EXACT_IN && ix.accounts.len() >= 15 {
        // Raydium LaunchLab BuyExactIn: WSOL -> Phase 1 direct-native; BONK/USD1/USDC/USDT -> Phase 2 Jupiter 2-hop.
        let pool_pda = *ix.accounts.get(4)?;
        let mint = *ix.accounts.get(9)?;
        let quote_mint = *ix.accounts.get(10)?;
        if !is_known_quote_mint(&quote_mint) || mint == [0u8; 32] || is_known_quote_mint(&mint) || pool_pda == [0u8; 32] {
            return None;
        }
        let estimated_spend = if quote_mint == WSOL_MINT { read_u64(&ix.data, 8)? } else { 0 };
        return Some(ParsedBuy {
            venue: Venue::RaydiumLaunchLab,
            mint,
            quote_mint,
            pool_pda,
            estimated_spend,
            ix_accounts: ix.accounts.clone(),
        });
    }

    if ix.program_id == RAYDIUM_CPMM_PROGRAM_ID && disc == DISC_RAYDIUM_CPMM_SWAP_BASE_IN && ix.accounts.len() >= 13 {
        // Raydium CPMM swap_base_input BUY: WSOL -> Phase 1 direct-native; BONK/USD1/USDC/USDT -> Phase 2 Jupiter 2-hop.
        let pool_pda = *ix.accounts.get(3)?;
        let in_mint = *ix.accounts.get(10)?;
        let mint = *ix.accounts.get(11)?;
        if !is_known_quote_mint(&in_mint) || mint == [0u8; 32] || is_known_quote_mint(&mint) || pool_pda == [0u8; 32] {
            return None;
        }
        let estimated_spend = if in_mint == WSOL_MINT { read_u64(&ix.data, 8)? } else { 0 };
        return Some(ParsedBuy {
            venue: Venue::RaydiumCpmm,
            mint,
            quote_mint: in_mint,
            pool_pda,
            estimated_spend,
            ix_accounts: ix.accounts[..13].to_vec(),
        });
    }

    None
}

fn parse_launch_ix(ix: &DecodedInstruction) -> Option<ParsedLaunch> {
    let disc: [u8; 8] = ix.data.get(0..8)?.try_into().ok()?;
    if ix.program_id == PUMPFUN_PROGRAM_ID
        && (disc == DISC_PUMPFUN_CREATE_V2 || disc == DISC_PUMPFUN_CREATE_V2_TOKEN2022)
    {
        // Legacy create: [mint(0), mint_auth(1), bonding_curve(2), ..., user(7)].
        // Token-2022 create_v2: mpl_token_metadata & metadata removed -> user/creator is at index 5.
        let mint = *ix.accounts.get(0)?;
        if mint == [0u8; 32] {
            return None;
        }
        let raw_curve = ix.accounts.get(2).copied().unwrap_or([0u8; 32]);
        let pool_pda = if raw_curve != [0u8; 32] {
            raw_curve
        } else {
            find_pda(&[b"bonding-curve", &mint], &PUMPFUN_PROGRAM_ID)
        };
        let is_token_2022 = disc == DISC_PUMPFUN_CREATE_V2_TOKEN2022;
        let mut off = 8;
        let name = read_borsh_string(&ix.data, &mut off).unwrap_or_default();
        let symbol = read_borsh_string(&ix.data, &mut off).unwrap_or_default();
        let uri = read_borsh_string(&ix.data, &mut off).unwrap_or_default();
        // Borsh creator pubkey (32B) immediately follows uri in Pump.fun create/create_v2 -> exact on-chain bonding_curve.creator!
        let data_creator: Option<PubkeyBytes> = ix.data.get(off..off + 32).and_then(|s| s.try_into().ok());
        if data_creator.is_some() {
            off += 32;
        }
        let is_mayhem = is_token_2022 && ix.data.get(off).copied().unwrap_or(0) != 0;
        let creator_idx = if is_token_2022 { 5 } else { 7 };
        let creator = data_creator
            .filter(|c| *c != [0u8; 32])
            .or_else(|| ix.accounts.get(creator_idx).copied().filter(|c| *c != [0u8; 32]))
            .unwrap_or([0u8; 32]);
        if creator == [0u8; 32] {
            return None;
        }
        return Some(ParsedLaunch {
            venue: Venue::PumpFun,
            strategy_id: StrategyId::PumpFunCreateV2Snipe,
            mint,
            quote_mint: WSOL_MINT,
            pool_pda,
            creator,
            is_token_2022,
            is_mayhem,
            name,
            symbol,
            uri,
            ix_accounts: ix.accounts.clone(),
        });
    }

    if ix.program_id == LAUNCHLAB_PROGRAM_ID && disc == DISC_LAUNCHLAB_INITIALIZE {
        // Raydium LaunchLab Initialize: [payer/creator(0), ..., pool_state(4), base_mint(6), quote_mint(7)]
        let creator = *ix.accounts.get(0)?;
        let pool_pda = *ix.accounts.get(4)?;
        let mint = *ix.accounts.get(6)?;
        let quote_mint = *ix.accounts.get(7)?;
        let mut off = 8;
        let name = read_borsh_string(&ix.data, &mut off).unwrap_or_default();
        let symbol = read_borsh_string(&ix.data, &mut off).unwrap_or_default();
        let uri = read_borsh_string(&ix.data, &mut off).unwrap_or_default();
        return Some(ParsedLaunch {
            venue: Venue::RaydiumLaunchLab,
            strategy_id: StrategyId::LaunchLabInitSnipe,
            mint,
            quote_mint,
            pool_pda,
            creator,
            is_token_2022: false,
            is_mayhem: false,
            name,
            symbol,
            uri,
            ix_accounts: ix.accounts.clone(),
        });
    }

    None
}

/// High-speed signal detector operating directly on decoded ShredStream transactions.
pub struct SignalDetector {
    watchlist: WatchlistCache,
    balances: BalanceCache,
    launch_filter: RwLock<LaunchFilterConfig>,
    kol_backrun_enabled: std::sync::atomic::AtomicBool,
    min_buy_lamports: std::sync::atomic::AtomicU64,
    max_buy_lamports: std::sync::atomic::AtomicU64,
    recent_symbols: Mutex<HashMap<String, u64>>,
    creator_launches: Mutex<HashMap<PubkeyBytes, Vec<u64>>>,
    rugged_creators: dashmap::DashSet<PubkeyBytes>,
}

impl SignalDetector {
    pub fn new(
        watchlist: WatchlistCache,
        balances: BalanceCache,
        launch_filter: LaunchFilterConfig,
    ) -> Self {
        Self {
            watchlist,
            balances,
            launch_filter: RwLock::new(launch_filter),
            kol_backrun_enabled: std::sync::atomic::AtomicBool::new(true),
            min_buy_lamports: std::sync::atomic::AtomicU64::new(10_000_000),
            max_buy_lamports: std::sync::atomic::AtomicU64::new(100_000_000_000),
            recent_symbols: Mutex::new(HashMap::new()),
            creator_launches: Mutex::new(HashMap::new()),
            rugged_creators: dashmap::DashSet::new(),
        }
    }

    fn is_serial_deployer(&self, creator: PubkeyBytes, now_us: u64) -> bool {
        const ONE_HOUR_US: u64 = 3_600_000_000;
        let Ok(mut map) = self.creator_launches.lock() else {
            return false;
        };
        let entry = map.entry(creator).or_default();
        entry.retain(|&t| now_us.saturating_sub(t) < ONE_HOUR_US);
        entry.push(now_us);
        let is_repeat = entry.len() >= 2;
        if map.len() > 1_000 {
            map.retain(|_, v| {
                v.retain(|&t| now_us.saturating_sub(t) < ONE_HOUR_US);
                !v.is_empty()
            });
        }
        is_repeat
    }

    fn is_duplicate_symbol_clone(&self, symbol: &str, now_us: u64) -> bool {
        const COOLDOWN_US: u64 = 900_000_000; // 15 minutes (1:1 with Paper Mode)
        let norm: String = symbol
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_uppercase();
        if norm.is_empty() {
            return false;
        }
        let Ok(mut map) = self.recent_symbols.lock() else {
            return false;
        };
        if let Some(&prev) = map.get(&norm) {
            if now_us.saturating_sub(prev) < COOLDOWN_US {
                return true;
            }
        }
        map.insert(norm, now_us);
        if map.len() > 500 {
            map.retain(|_, &mut t| now_us.saturating_sub(t) < COOLDOWN_US);
        }
        false
    }

    /// Permanently blocks a creator pubkey in RAM after a 0-block dev-dump or fail-fast rug.
    pub fn block_rugged_creator(&self, creator: PubkeyBytes) {
        if self.rugged_creators.len() > 10_000 {
            self.rugged_creators.clear();
        }
        self.rugged_creators.insert(creator);
    }

    pub fn update_launch_filter(&self, next: LaunchFilterConfig) {
        if let Ok(mut guard) = self.launch_filter.write() {
            *guard = next;
        }
    }

    pub fn set_kol_backrun_enabled(&self, enabled: bool) {
        self.kol_backrun_enabled
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn set_buy_bounds_lamports(&self, min_lamports: u64, max_lamports: u64) {
        let lo = min_lamports.max(10_000_000);
        let hi = max_lamports.max(lo);
        self.min_buy_lamports.store(lo, std::sync::atomic::Ordering::Relaxed);
        self.max_buy_lamports.store(hi, std::sync::atomic::Ordering::Relaxed);
    }

    #[inline]
    pub fn is_watched_signer(&self, pk: &PubkeyBytes) -> bool {
        self.watchlist.contains_enabled(pk)
    }

    /// Parses outer router swap metadata (FlashX, GMGN v1/v2, Cupsey/Terminal) -> `Some((is_sell, sol_lamports))`:
    /// - FlashX (`FLASHX8Dr...`): `data[0] == 0x00`, `data[17] == 0x01` SELL (`[9..17]`), `0x00` BUY (`[1..9]`).
    /// - GMGN v1 (`GMGNreQc...`): disc `f8c69e91e17587c8`; `accs[1]==WSOL` BUY (`[8..16]`), `accs[3]==WSOL` SELL (`[16..24]`).
    /// - GMGN v2 (`GMgnVFR8...`): disc `1c92de7726c469d5`; SELL (`[16..24]` min SOL out).
    /// - Terminal/Padre (`term9YPb9...`): disc `e517cb977ae3ad2a`; `u64@14 > 0` BUY (`[14..22]`), `u64@14 == 0` SELL.
    /// - Cupsey router (`6Vo3245...`): disc `e034828d490a71c5`; BUY (`[8..16]`).
    #[inline]
    pub(crate) fn parse_flashx_swap_meta(ix: &DecodedInstruction) -> Option<(bool, u64)> {
        const GMGN_PROGRAM_ID: PubkeyBytes = [
            0xe4, 0x10, 0x4e, 0x84, 0x8e, 0x4e, 0x15, 0x1b, 0xff, 0x6f, 0x63, 0xef, 0x0c, 0xd3, 0x32, 0xd4,
            0x97, 0xc6, 0xe1, 0x22, 0xb6, 0x09, 0x2b, 0x2b, 0xc1, 0x72, 0x1a, 0x48, 0xfd, 0x7b, 0xc4, 0x0e,
        ];
        // GMGN v3 router (DGmgn8AJHwVK1hN6nB361MrZGuGimE9jhR41FRppZRau) — identical disc f8c69e91e17587c8 & offsets.
        const GMGN_V3_PROGRAM_ID: PubkeyBytes = [
            0xb6, 0x56, 0x7b, 0x4f, 0x48, 0x4a, 0x00, 0xf5, 0x2f, 0xac, 0xd5, 0x5f, 0xb4, 0x92, 0x9f, 0x9e,
            0x68, 0x9d, 0xbb, 0x47, 0x07, 0xc4, 0x5e, 0xdf, 0xc3, 0x89, 0x3b, 0x55, 0x2f, 0xee, 0xfd, 0x5e,
        ];
        const GMGN_V2_PROGRAM_ID: PubkeyBytes = [
            0xe4, 0x2b, 0xe7, 0x7f, 0x0b, 0x1b, 0xd0, 0x46, 0x25, 0x82, 0x93, 0x3b, 0x36, 0xfa, 0x49, 0x7c,
            0x07, 0x38, 0xd0, 0x7b, 0x18, 0xf1, 0xfd, 0x6b, 0x17, 0xfb, 0xd7, 0x9e, 0xcc, 0x40, 0x53, 0x66,
        ];
        const TERMINAL_ROUTER_PROGRAM_ID: PubkeyBytes = [
            0x0d, 0x3b, 0x6d, 0x69, 0x12, 0x78, 0xe9, 0xcf, 0xe6, 0x2e, 0x22, 0x13, 0x28, 0x7c, 0x44, 0x0f,
            0x22, 0xad, 0x9c, 0xb8, 0xf6, 0xae, 0xce, 0x52, 0x5b, 0x5e, 0xf4, 0x90, 0xe7, 0xe7, 0x41, 0x88,
        ];
        const CUPSEY_ROUTER_PROGRAM_ID: PubkeyBytes = [
            0x51, 0xaa, 0xbf, 0xbe, 0x2a, 0x1b, 0xd7, 0x83, 0xd1, 0x92, 0x1f, 0xe6, 0xb7, 0xad, 0x60, 0x81,
            0xdf, 0x17, 0x90, 0xdb, 0xd8, 0x1d, 0xa0, 0xc9, 0x1d, 0x63, 0x4f, 0x10, 0x99, 0x09, 0x37, 0xac,
        ];
        const DISC_GMGN_SWAP: [u8; 8] = [0xf8, 0xc6, 0x9e, 0x91, 0xe1, 0x75, 0x87, 0xc8];
        const DISC_GMGN_V2_BUY: [u8; 8] = [0x07, 0x05, 0x1d, 0xc4, 0xf5, 0x17, 0x65, 0x50];
        const DISC_GMGN_V2_SELL: [u8; 8] = [0x1c, 0x92, 0xde, 0x77, 0x26, 0xc4, 0x69, 0xd5];
        const DISC_TERMINAL_ROUTE: [u8; 8] = [0xe5, 0x17, 0xcb, 0x97, 0x7a, 0xe3, 0xad, 0x2a];
        const DISC_CUPSEY_BUY: [u8; 8] = [0xe0, 0x34, 0x82, 0x8d, 0x49, 0x0a, 0x71, 0xc5];
        if ix.program_id == FLASHX_PROGRAM_ID && ix.data.len() >= 18 && ix.data[0] == 0x00 {
            let is_sell = ix.data[17] == 0x01;
            let amt = if is_sell {
                read_u64(&ix.data, 9).unwrap_or(0)
            } else {
                read_u64(&ix.data, 1).unwrap_or(0)
            };
            Some((is_sell, amt))
        } else if (ix.program_id == GMGN_PROGRAM_ID || ix.program_id == GMGN_V3_PROGRAM_ID)
            && ix.data.len() >= 24
            && ix.data[0..8] == DISC_GMGN_SWAP
        {
            if ix.accounts.get(1) == Some(&WSOL_MINT) {
                Some((false, read_u64(&ix.data, 8).unwrap_or(0)))
            } else if ix.accounts.get(3) == Some(&WSOL_MINT) {
                Some((true, read_u64(&ix.data, 16).unwrap_or(0)))
            } else {
                None
            }
        } else if ix.program_id == GMGN_V2_PROGRAM_ID && ix.data.len() >= 24 {
            if ix.data[0..8] == DISC_GMGN_V2_BUY {
                Some((false, read_u64(&ix.data, 8).unwrap_or(0)))
            } else if ix.data[0..8] == DISC_GMGN_V2_SELL {
                Some((true, read_u64(&ix.data, 16).unwrap_or(0)))
            } else {
                None
            }
        } else if ix.program_id == TERMINAL_ROUTER_PROGRAM_ID
            && ix.data.len() >= 22
            && ix.data[0..8] == DISC_TERMINAL_ROUTE
        {
            let amt = read_u64(&ix.data, 14).unwrap_or(0);
            if amt > 0 {
                Some((false, amt))
            } else {
                Some((true, 0))
            }
        } else if ix.program_id == CUPSEY_ROUTER_PROGRAM_ID
            && ix.data.len() >= 16
            && ix.data[0..8] == DISC_CUPSEY_BUY
        {
            Some((false, read_u64(&ix.data, 8).unwrap_or(0)))
        } else {
            None
        }
    }

    #[inline]
    fn tx_flashx_swap_meta(tx: &DecodedTx) -> Option<(bool, u64)> {
        tx.instructions.iter().find_map(Self::parse_flashx_swap_meta)
    }

    /// Decodes the KOL SOL buy size from an outer SystemProgram::Transfer (opcode 2u32 LE)
    /// used by GMGN / Axiom / Photon / Trojan / Bloom routers to wrap SOL before swapping.
    #[inline]
    fn tx_kol_sol_transfer_in(tx: &DecodedTx, kol_wallet: &PubkeyBytes) -> Option<u64> {
        // Only count SystemProgram::Transfer whose destination is synced via Token::SyncNative (opcode 17)
        // in the same tx ? prevents mistaking a >=0.01 SOL Jito/SWQoS tip on a partial sell for a buy.
        let mut max_lamports = 0u64;
        for ix in &tx.instructions {
            if ix.program_id == [0u8; 32]
                && ix.data.len() == 12
                && ix.data[0..4] == [2, 0, 0, 0]
                && ix.accounts.first() == Some(kol_wallet)
            {
                let Some(dest) = ix.accounts.get(1) else { continue };
                if *dest == [0u8; 32] {
                    continue;
                }
                let is_wsol_wrap = tx.instructions.iter().any(|s| {
                    s.program_id == crate::executor::SPL_TOKEN_PROGRAM_ID
                        && s.data.len() == 1
                        && s.data[0] == 17
                        && s.accounts.first() == Some(dest)
                });
                if !is_wsol_wrap {
                    continue;
                }
                let amt = read_u64(&ix.data, 4).unwrap_or(0);
                if amt >= 10_000_000 && amt > max_lamports {
                    max_lamports = amt;
                }
            }
        }
        if max_lamports > 0 { Some(max_lamports) } else { None }
    }

    /// Evaluates per-KOL min/max buy size rules deterministically (fail-closed when spend is unknown
    /// and a min/max rule is configured) and resolves proportional vs fixed copy size.
    #[inline]
    fn eval_kol_size_filter(
        &self,
        kol: &super::types::KolRule,
        estimated_spend: u64,
        spend_known: bool,
    ) -> Result<u64, String> {
        if !spend_known && kol.min_kol_buy_lamports == 0 && kol.max_kol_buy_lamports == 0 {
            return Err("Filtered (unverified router direction)".to_string());
        }
        if kol.min_kol_buy_lamports > 0 {
            if !spend_known {
                return Err(format!(
                    "Filtered (unknown size < {:.2} SOL min)",
                    kol.min_kol_buy_lamports as f64 / 1e9
                ));
            }
            if estimated_spend < kol.min_kol_buy_lamports {
                return Err(format!(
                    "Filtered ({:.3} < {:.2} SOL min)",
                    estimated_spend as f64 / 1e9,
                    kol.min_kol_buy_lamports as f64 / 1e9
                ));
            }
        }
        if kol.max_kol_buy_lamports > 0 {
            if !spend_known {
                return Err(format!(
                    "Filtered (unknown size > {:.2} SOL max)",
                    kol.max_kol_buy_lamports as f64 / 1e9
                ));
            }
            if estimated_spend > kol.max_kol_buy_lamports {
                return Err(format!(
                    "Filtered ({:.3} > {:.2} SOL max)",
                    estimated_spend as f64 / 1e9,
                    kol.max_kol_buy_lamports as f64 / 1e9
                ));
            }
        }
        let resolved = if kol.copy_proportional && spend_known && estimated_spend > 0 {
            let lo = self.min_buy_lamports.load(std::sync::atomic::Ordering::Relaxed).max(10_000_000) as f64;
            let hi = (self.max_buy_lamports.load(std::sync::atomic::Ordering::Relaxed) as f64).max(lo);
            ((estimated_spend as f64) * (kol.copy_pct / 100.0)).clamp(lo, hi) as u64
        } else {
            kol.buy_size_lamports
        };
        Ok(resolved)
    }

    /// Computes Shield 2 (`AssertAccountInfo(kol.lamports <= threshold)`) using a tight margin
    /// (`5m..50m` lamports) instead of `min_kol_buy_lamports`, since min/max size is enforced
    /// deterministically from decoded instruction bytes above.
    #[inline]
    fn shield2_threshold(pre_balance: u64, kol: &super::types::KolRule) -> u64 {
        let margin = kol.margin_lamports.max(1_000_000).min(20_000_000);
        pre_balance.saturating_sub(margin)
    }

    /// Inspects a decoded ShredStream transaction and returns all matching `TriggerEvent`s.
    pub fn inspect_tx(&self, tx: &DecodedTx) -> Vec<TriggerEvent> {
        let mut out = Vec::new();
        let detected_at_us = now_us();

        // 1. KOL Buy Detector: check if any tx signer is on the active KOL watchlist.
        let matched_kol = if self
            .kol_backrun_enabled
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            tx.signers.iter().find_map(|s| self.watchlist.match_signer(s))
        } else {
            None
        };
        if let Some(kol) = matched_kol {
            const DISC_DIRECT_SELL: [u8; 8] = [0x33, 0xe6, 0x85, 0xa4, 0x01, 0x7f, 0x83, 0xad];
            const DISC_DIRECT_SELL_V2: [u8; 8] = [0x5d, 0xf6, 0x82, 0x3c, 0xe7, 0xe9, 0x40, 0xb2];
            const DISC_DIRECT_SELL_V3: [u8; 8] = [0x1c, 0x92, 0xde, 0x77, 0x26, 0xc4, 0x69, 0xd5];
            let mut found_direct = false;
            for ix in &tx.instructions {
                if ix.data.len() >= 8
                    && (ix.program_id == PUMPFUN_PROGRAM_ID || ix.program_id == PUMPSWAP_PROGRAM_ID)
                    && matches!(&ix.data[0..8], d if d == DISC_DIRECT_SELL || d == DISC_DIRECT_SELL_V2 || d == DISC_DIRECT_SELL_V3)
                {
                    let (venue, mint_idx, pool_idx) = if ix.program_id == PUMPSWAP_PROGRAM_ID {
                        (Venue::PumpSwap, 3usize, 0usize)
                    } else if ix.accounts.get(2) == Some(&WSOL_MINT) {
                        (Venue::PumpFun, 1usize, 5usize)
                    } else {
                        (Venue::PumpFun, 2usize, 3usize)
                    };
                    if let (Some(&mint), Some(&pool_pda)) = (ix.accounts.get(mint_idx), ix.accounts.get(pool_idx)) {
                        if mint != [0u8; 32] && mint != WSOL_MINT {
                            found_direct = true;
                            let opportunity_key = compute_opportunity_key(&mint, tx.slot, StrategyId::KolBackrun);
                            out.push(TriggerEvent {
                                opportunity_key,
                                strategy_id: StrategyId::KolBackrun,
                                trigger_slot: tx.slot,
                                detected_at_us,
                                venue,
                                mint,
                                quote_mint: WSOL_MINT,
                                pool_pda,
                                dex_accounts: Vec::new(),
                                kind: TriggerKind::KolObservedSignal {
                                    kol_id: kol.id.clone(),
                                    is_sell: true,
                                    trader_sol_lamports: 0,
                                    note: Some("Trader sell".to_string()),
                                },
                            });
                            continue;
                        }
                    }
                }
                if let Some(buy) = parse_buy_ix(ix) {
                    found_direct = true;
                    let strategy_id = StrategyId::KolBackrun;
                    let opportunity_key = compute_opportunity_key(&buy.mint, tx.slot, strategy_id);
                    let (direct_spend, direct_spend_known) = if buy.estimated_spend > 0 {
                        (buy.estimated_spend, true)
                    } else if buy.quote_mint != WSOL_MINT {
                        match Self::tx_flashx_swap_meta(tx) {
                            Some((false, amt)) if amt > 0 => (amt, true),
                            _ => match Self::tx_kol_sol_transfer_in(tx, &kol.pubkey) {
                                Some(amt) if amt > 0 => (amt, true),
                                _ => (0, false),
                            },
                        }
                    } else {
                        (buy.estimated_spend, true)
                    };
                    // For cryptographically proven direct SPL-quote buys (BONK/USD1/USDC) where SOL spend isn't
                    // visible in the tx, use kol.buy_size_lamports directly rather than rejecting on 0 < min_sol.
                    let filter_res = if buy.quote_mint != WSOL_MINT && !direct_spend_known {
                        Ok(kol.buy_size_lamports)
                    } else {
                        self.eval_kol_size_filter(&kol, direct_spend, direct_spend_known)
                    };
                    let resolved_buy_lamports = match filter_res {
                        Ok(sz) => sz,
                        Err(reason) => {
                            out.push(TriggerEvent {
                                opportunity_key,
                                strategy_id,
                                trigger_slot: tx.slot,
                                detected_at_us,
                                venue: buy.venue,
                                mint: buy.mint,
                                quote_mint: buy.quote_mint,
                                pool_pda: buy.pool_pda,
                                dex_accounts: Vec::new(),
                                kind: TriggerKind::KolObservedSignal {
                                    kol_id: kol.id.clone(),
                                    is_sell: false,
                                    trader_sol_lamports: direct_spend,
                                    note: Some(reason),
                                },
                            });
                            continue;
                        }
                    };
                    let watched_account = kol.quote_token_account.unwrap_or(kol.pubkey);
                    let pre_balance = self.balances.get(&watched_account).unwrap_or(0);
                    let balance_threshold = Self::shield2_threshold(pre_balance, &kol);
                    info!(
                        slot = tx.slot,
                        kol = %kol.label,
                        venue = ?buy.venue,
                        buy_size_lamports = resolved_buy_lamports,
                        "LocalShred 0-block KOL buy detected (direct)"
                    );
                    out.push(TriggerEvent {
                        opportunity_key,
                        strategy_id,
                        trigger_slot: tx.slot,
                        detected_at_us,
                        venue: buy.venue,
                        mint: buy.mint,
                        quote_mint: buy.quote_mint,
                        pool_pda: buy.pool_pda,
                        dex_accounts: buy.ix_accounts,
                        kind: TriggerKind::KolBuy {
                            kol_id: kol.id.clone(),
                            kol_wallet: kol.pubkey,
                            watched_balance_account: watched_account,
                            is_spl_quote: kol.is_spl_quote,
                            pre_balance,
                            balance_threshold,
                            estimated_kol_spend: direct_spend,
                            buy_size_lamports: resolved_buy_lamports,
                            max_curve_reserve_lamports: kol.max_curve_reserve_lamports,
                        },
                    });
                }
            }

            // Helper: returns true if the tx contains a Tokenkeg/Token-2022 CloseAccount (opcode 9)
            // targeting the KOL's ATA for cand_mint ? cryptographic proof of a full SELL, never a BUY.
            let has_close_ix = tx.instructions.iter().any(|ix| {
                (ix.program_id == crate::executor::SPL_TOKEN_PROGRAM_ID
                    || ix.program_id == crate::executor::TOKEN_2022_PROGRAM_ID)
                    && ix.data.len() == 1
                    && ix.data[0] == 9
            });
            let is_kol_closing_mint_ata = |cand_mint: &PubkeyBytes| -> bool {
                if !has_close_ix {
                    return false;
                }
                const ATA_PROG: PubkeyBytes = [
                    0x8c, 0x97, 0x25, 0x8f, 0x4e, 0x24, 0x89, 0xf1,
                    0xbb, 0x3d, 0x10, 0x29, 0x14, 0x8e, 0x0d, 0x83,
                    0x0b, 0x5a, 0x13, 0x99, 0xda, 0xff, 0x10, 0x84,
                    0x04, 0x8e, 0x7b, 0xd8, 0xdb, 0xe9, 0xf8, 0x59,
                ];
                let ata_spl = find_pda(&[&kol.pubkey, &crate::executor::SPL_TOKEN_PROGRAM_ID, cand_mint], &ATA_PROG);
                let ata_t22 = find_pda(&[&kol.pubkey, &crate::executor::TOKEN_2022_PROGRAM_ID, cand_mint], &ATA_PROG);
                tx.instructions.iter().any(|ix| {
                    (ix.program_id == crate::executor::SPL_TOKEN_PROGRAM_ID
                        || ix.program_id == crate::executor::TOKEN_2022_PROGRAM_ID)
                        && ix.data.len() == 1
                        && ix.data[0] == 9
                        && ix.accounts.first().map(|a| *a == ata_spl || *a == ata_t22).unwrap_or(false)
                })
            };

            // Router-wrapped KOL buys & sells (FlashX / Axiom / Photon / Bloom / Trojan / Jupiter):
            // Scan outer router accounts for contiguous Pump.fun or PumpSwap CPI account slices at 0-block.
            let tx_flashx = Self::tx_flashx_swap_meta(tx);
            let tx_sol_in = Self::tx_kol_sol_transfer_in(tx, &kol.pubkey);
            // Catch partial router sells that unwrap WSOL proceeds back to SOL without closing the token ATA.
            let is_kol_unwrapping_wsol = has_close_ix && tx_sol_in.is_none() && !matches!(tx_flashx, Some((false, _))) && {
                const ATA_PROG_W: PubkeyBytes = [
                    0x8c, 0x97, 0x25, 0x8f, 0x4e, 0x24, 0x89, 0xf1,
                    0xbb, 0x3d, 0x10, 0x29, 0x14, 0x8e, 0x0d, 0x83,
                    0x0b, 0x5a, 0x13, 0x99, 0xda, 0xff, 0x10, 0x84,
                    0x04, 0x8e, 0x7b, 0xd8, 0xdb, 0xe9, 0xf8, 0x59,
                ];
                let wsol_ata = find_pda(&[&kol.pubkey, &crate::executor::SPL_TOKEN_PROGRAM_ID, &WSOL_MINT], &ATA_PROG_W);
                tx.instructions.iter().any(|ix| {
                    ix.program_id == crate::executor::SPL_TOKEN_PROGRAM_ID
                        && ix.data.len() == 1
                        && ix.data[0] == 9
                        && ix.accounts.first() == Some(&wsol_ata)
                })
            };
            let before_router = out.len();
            if !found_direct {
                'router_scan: for ix in &tx.instructions {
                    let ix_flashx = Self::parse_flashx_swap_meta(ix).or(tx_flashx);
                    let accs = &ix.accounts;
                    if accs.len() >= 16 && accs.contains(&PUMPFUN_PROGRAM_ID) {
                        for start in 0..=accs.len().saturating_sub(16) {
                            if accs[start] == PUMP_GLOBAL {
                                // Layout B (2026 Pump.fun V2 / FlashX / Axiom / Padre routers):
                                // [0]=Global, [1]=Mint, [2]=WSOL, [3]=TokenProg, [5]=Curve, [6]=AssocCurve, [9]=CreatorVault (23-acc FlashX) / [16] (27-acc V2)
                                if accs[start + 2] == WSOL_MINT && accs[start + 1] != [0u8; 32] && accs[start + 1] != WSOL_MINT {
                                    let cand_mint = accs[start + 1];
                                    let cand_curve = accs[start + 5];
                                    if find_pda(&[b"bonding-curve", &cand_mint], &PUMPFUN_PROGRAM_ID) == cand_curve {
                                        let opportunity_key =
                                            compute_opportunity_key(&cand_mint, tx.slot, StrategyId::KolBackrun);
                                        let is_sell = ix_flashx.map(|(s, _)| s).unwrap_or(false)
                                            || is_kol_closing_mint_ata(&cand_mint) || is_kol_unwrapping_wsol;
                                        if is_sell {
                                            out.push(TriggerEvent {
                                                opportunity_key,
                                                strategy_id: StrategyId::KolBackrun,
                                                trigger_slot: tx.slot,
                                                detected_at_us,
                                                venue: Venue::PumpFun,
                                                mint: cand_mint,
                                                quote_mint: WSOL_MINT,
                                                pool_pda: cand_curve,
                                                dex_accounts: Vec::new(),
                                                kind: TriggerKind::KolObservedSignal {
                                                    kol_id: kol.id.clone(),
                                                    is_sell: true,
                                                    trader_sol_lamports: ix_flashx.map(|(_, a)| a).unwrap_or(0),
                                                    note: Some("Trader sell".to_string()),
                                                },
                                            });
                                            break 'router_scan;
                                        }
                                        let (estimated_spend, spend_known) = match ix_flashx {
                                            Some((false, amt)) if amt > 0 => (amt, true),
                                            _ => match tx_sol_in {
                                                Some(amt) => (amt, true),
                                                None => (0, false),
                                            },
                                        };
                                        let resolved_buy_lamports = match self.eval_kol_size_filter(&kol, estimated_spend, spend_known) {
                                            Ok(sz) => sz,
                                            Err(reason) => {
                                                info!(
                                                    slot = tx.slot,
                                                    kol = %kol.label,
                                                    trader_sol = estimated_spend as f64 / 1e9,
                                                    reason = %reason,
                                                    "LocalShred 0-block KOL buy observed (filtered by size)"
                                                );
                                                out.push(TriggerEvent {
                                                    opportunity_key,
                                                    strategy_id: StrategyId::KolBackrun,
                                                    trigger_slot: tx.slot,
                                                    detected_at_us,
                                                    venue: Venue::PumpFun,
                                                    mint: cand_mint,
                                                    quote_mint: WSOL_MINT,
                                                    pool_pda: cand_curve,
                                                    dex_accounts: Vec::new(),
                                                    kind: TriggerKind::KolObservedSignal {
                                                        kol_id: kol.id.clone(),
                                                        is_sell: false,
                                                        trader_sol_lamports: estimated_spend,
                                                        note: Some(reason),
                                                    },
                                                });
                                                break 'router_scan;
                                            }
                                        };
                                        let is_t22 = accs[start + 3] == crate::executor::TOKEN_2022_PROGRAM_ID;
                                        let is_mayhem = accs.contains(&PUMP_FEE_MAYHEM);
                                        let slice = &accs[start..];
                                        // Mainnet-verified 17-account Pump.fun BuyExactQuoteInV3 (FlashX / Axiom V2):
                                        // pass slice[0..17] directly so the builder invokes BuyExactQuoteInV3 with zero creator_vault dependency.
                                        let dex_slice = if slice.len() >= 14
                                            && slice[13] != [0u8; 32]
                                            && (slice.get(16) == Some(&PUMPFUN_PROGRAM_ID)
                                                || slice.get(12) == Some(&PUMP_FEE_CFG))
                                        {
                                            build_local_pumpfun_v3_accounts(cand_mint, cand_curve, is_t22, slice[13])
                                        } else {
                                            build_local_pumpfun_buy_accounts(
                                                cand_mint,
                                                cand_curve,
                                                kol.pubkey,
                                                is_t22,
                                                is_mayhem,
                                                slice,
                                            )
                                        };
                                        let watched_account = kol.quote_token_account.unwrap_or(kol.pubkey);
                                        let pre_balance = self.balances.get(&watched_account).unwrap_or(0);
                                        let balance_threshold = Self::shield2_threshold(pre_balance, &kol);
                                        info!(
                                            slot = tx.slot,
                                            kol = %kol.label,
                                            trader_sol = estimated_spend as f64 / 1e9,
                                            is_token_2022 = is_t22,
                                            "LocalShred 0-block KOL buy detected (router-wrapped Pump.fun V2 / FlashX)"
                                        );
                                        out.push(TriggerEvent {
                                            opportunity_key,
                                            strategy_id: StrategyId::KolBackrun,
                                            trigger_slot: tx.slot,
                                            detected_at_us,
                                            venue: Venue::PumpFun,
                                            mint: cand_mint,
                                            quote_mint: WSOL_MINT,
                                            pool_pda: cand_curve,
                                            dex_accounts: dex_slice,
                                            kind: TriggerKind::KolBuy {
                                                kol_id: kol.id.clone(),
                                                kol_wallet: kol.pubkey,
                                                watched_balance_account: watched_account,
                                                is_spl_quote: kol.is_spl_quote,
                                                pre_balance,
                                                balance_threshold,
                                                estimated_kol_spend: estimated_spend,
                                                buy_size_lamports: resolved_buy_lamports,
                                                max_curve_reserve_lamports: kol.max_curve_reserve_lamports,
                                            },
                                        });
                                        break 'router_scan;
                                    }
                                }
                                // Layout A (Classic Pump.fun router): [0]=Global, [1]=Fee, [2]=Mint, [3]=Curve
                                let cand_mint = accs[start + 2];
                                let cand_curve = accs[start + 3];
                                if cand_mint != [0u8; 32]
                                    && cand_mint != WSOL_MINT
                                    && find_pda(&[b"bonding-curve", &cand_mint], &PUMPFUN_PROGRAM_ID) == cand_curve
                                {
                                    let opportunity_key =
                                        compute_opportunity_key(&cand_mint, tx.slot, StrategyId::KolBackrun);
                                    let is_sell = ix_flashx.map(|(s, _)| s).unwrap_or(false)
                                        || is_kol_closing_mint_ata(&cand_mint) || is_kol_unwrapping_wsol;
                                    if is_sell {
                                        out.push(TriggerEvent {
                                            opportunity_key,
                                            strategy_id: StrategyId::KolBackrun,
                                            trigger_slot: tx.slot,
                                            detected_at_us,
                                            venue: Venue::PumpFun,
                                            mint: cand_mint,
                                            quote_mint: WSOL_MINT,
                                            pool_pda: cand_curve,
                                            dex_accounts: Vec::new(),
                                            kind: TriggerKind::KolObservedSignal {
                                                kol_id: kol.id.clone(),
                                                is_sell: true,
                                                trader_sol_lamports: ix_flashx.map(|(_, a)| a).unwrap_or(0),
                                                note: Some("Trader sell".to_string()),
                                            },
                                        });
                                        break 'router_scan;
                                    }
                                    let (estimated_spend, spend_known) = match ix_flashx {
                                        Some((false, amt)) if amt > 0 => (amt, true),
                                        _ => match tx_sol_in {
                                            Some(amt) => (amt, true),
                                            None => (0, false),
                                        },
                                    };
                                    let resolved_buy_lamports = match self.eval_kol_size_filter(&kol, estimated_spend, spend_known) {
                                        Ok(sz) => sz,
                                        Err(reason) => {
                                            out.push(TriggerEvent {
                                                opportunity_key,
                                                strategy_id: StrategyId::KolBackrun,
                                                trigger_slot: tx.slot,
                                                detected_at_us,
                                                venue: Venue::PumpFun,
                                                mint: cand_mint,
                                                quote_mint: WSOL_MINT,
                                                pool_pda: cand_curve,
                                                dex_accounts: Vec::new(),
                                                kind: TriggerKind::KolObservedSignal {
                                                    kol_id: kol.id.clone(),
                                                    is_sell: false,
                                                    trader_sol_lamports: estimated_spend,
                                                    note: Some(reason),
                                                },
                                            });
                                            break 'router_scan;
                                        }
                                    };
                                    let slice_end = (start + 18).min(accs.len());
                                    let mut dex_slice = accs[start..slice_end].to_vec();
                                    let is_t22 = dex_slice.get(8) == Some(&crate::executor::TOKEN_2022_PROGRAM_ID);
                                    let is_mayhem = dex_slice.get(1) == Some(&PUMP_FEE_MAYHEM);
                                    if dex_slice.len() < 18 {
                                        dex_slice = build_local_pumpfun_buy_accounts(
                                            cand_mint,
                                            cand_curve,
                                            kol.pubkey,
                                            is_t22,
                                            is_mayhem,
                                            &dex_slice,
                                        );
                                    }
                                    let watched_account = kol.quote_token_account.unwrap_or(kol.pubkey);
                                    let pre_balance = self.balances.get(&watched_account).unwrap_or(0);
                                    let balance_threshold = Self::shield2_threshold(pre_balance, &kol);
                                    info!(
                                        slot = tx.slot,
                                        kol = %kol.label,
                                        is_token_2022 = is_t22,
                                        "LocalShred 0-block KOL buy detected (router-wrapped Pump.fun)"
                                    );
                                    out.push(TriggerEvent {
                                        opportunity_key,
                                        strategy_id: StrategyId::KolBackrun,
                                        trigger_slot: tx.slot,
                                        detected_at_us,
                                        venue: Venue::PumpFun,
                                        mint: cand_mint,
                                        quote_mint: WSOL_MINT,
                                        pool_pda: cand_curve,
                                        dex_accounts: dex_slice,
                                        kind: TriggerKind::KolBuy {
                                            kol_id: kol.id.clone(),
                                            kol_wallet: kol.pubkey,
                                            watched_balance_account: watched_account,
                                            is_spl_quote: kol.is_spl_quote,
                                            pre_balance,
                                            balance_threshold,
                                            estimated_kol_spend: estimated_spend,
                                            buy_size_lamports: resolved_buy_lamports,
                                            max_curve_reserve_lamports: kol.max_curve_reserve_lamports,
                                        },
                                    });
                                    break 'router_scan;
                                }
                            }
                        }
                    }
                    if accs.len() >= 17 && accs.contains(&PUMPSWAP_PROGRAM_ID) {
                        const USDC_MINT_BYTES: PubkeyBytes = [
                            0xc6, 0xfa, 0x7a, 0xf3, 0xbe, 0xdb, 0xad, 0x3a, 0x3d, 0x65, 0xf3, 0x6a, 0xab, 0xc9, 0x74, 0x31,
                            0xb1, 0xbb, 0xe4, 0xc2, 0xd2, 0xf6, 0xe0, 0xe4, 0x7c, 0xa6, 0x02, 0x03, 0x45, 0x2f, 0x5d, 0x61,
                        ];
                        const USDT_MINT_BYTES: PubkeyBytes = [
                            0xce, 0x01, 0x0e, 0x60, 0xaf, 0xed, 0xb2, 0x27, 0x17, 0xbd, 0x63, 0x19, 0x2f, 0x54, 0x14, 0x5a,
                            0x3f, 0x96, 0x5a, 0x33, 0xbb, 0x82, 0xd2, 0xc7, 0x02, 0x9e, 0xb2, 0xce, 0x1e, 0x20, 0x82, 0x64,
                        ];
                        for start in 0..=accs.len().saturating_sub(17) {
                            let is_ps_v2 = accs[start] != [0u8; 32]
                                && accs[start + 7] != [0u8; 32]
                                && accs[start + 8] != [0u8; 32]
                                && (accs[start + 9] == crate::executor::SPL_TOKEN_PROGRAM_ID
                                    || accs[start + 9] == crate::executor::TOKEN_2022_PROGRAM_ID)
                                && accs[start + 10] == crate::executor::SPL_TOKEN_PROGRAM_ID
                                && accs[start + 16] == PUMPSWAP_PROGRAM_ID;
                            let is_ps_classic = accs.len() >= start + 19
                                && accs[start] != [0u8; 32]
                                && accs[start + 7] != [0u8; 32]
                                && accs[start + 8] != [0u8; 32]
                                && (accs[start + 12] == crate::executor::SPL_TOKEN_PROGRAM_ID
                                    || accs[start + 12] == crate::executor::TOKEN_2022_PROGRAM_ID)
                                && accs[start + 16] == PUMPSWAP_PROGRAM_ID;
                            if accs[start + 4] == WSOL_MINT
                                && accs[start + 3] != WSOL_MINT
                                && accs[start + 3] != [0u8; 32]
                                && accs[start + 3] != USDC_MINT_BYTES
                                && accs[start + 3] != USDT_MINT_BYTES
                                && (is_ps_v2 || is_ps_classic)
                            {
                                let pool_pda = accs[start];
                                let cand_mint = accs[start + 3];
                                let opportunity_key =
                                    compute_opportunity_key(&cand_mint, tx.slot, StrategyId::KolBackrun);
                                let is_sell = ix_flashx.map(|(s, _)| s).unwrap_or(false)
                                    || is_kol_closing_mint_ata(&cand_mint) || is_kol_unwrapping_wsol;
                                if is_sell {
                                    out.push(TriggerEvent {
                                        opportunity_key,
                                        strategy_id: StrategyId::KolBackrun,
                                        trigger_slot: tx.slot,
                                        detected_at_us,
                                        venue: Venue::PumpSwap,
                                        mint: cand_mint,
                                        quote_mint: WSOL_MINT,
                                        pool_pda,
                                        dex_accounts: Vec::new(),
                                        kind: TriggerKind::KolObservedSignal {
                                            kol_id: kol.id.clone(),
                                            is_sell: true,
                                            trader_sol_lamports: ix_flashx.map(|(_, a)| a).unwrap_or(0),
                                            note: Some("Trader sell".to_string()),
                                        },
                                    });
                                    break 'router_scan;
                                }
                                let (estimated_spend, spend_known) = match ix_flashx {
                                    Some((false, amt)) if amt > 0 => (amt, true),
                                    _ => match tx_sol_in {
                                        Some(amt) => (amt, true),
                                        None => (0, false),
                                    },
                                };
                                let resolved_buy_lamports = match self.eval_kol_size_filter(&kol, estimated_spend, spend_known) {
                                    Ok(sz) => sz,
                                    Err(reason) => {
                                        out.push(TriggerEvent {
                                            opportunity_key,
                                            strategy_id: StrategyId::KolBackrun,
                                            trigger_slot: tx.slot,
                                            detected_at_us,
                                            venue: Venue::PumpSwap,
                                            mint: cand_mint,
                                            quote_mint: WSOL_MINT,
                                            pool_pda,
                                            dex_accounts: Vec::new(),
                                            kind: TriggerKind::KolObservedSignal {
                                                kol_id: kol.id.clone(),
                                                is_sell: false,
                                                trader_sol_lamports: estimated_spend,
                                                note: Some(reason),
                                            },
                                        });
                                        break 'router_scan;
                                    }
                                };
                                let slice_end = if is_ps_v2 { start + 17 } else { (start + 23).min(accs.len()) };
                                let dex_slice = accs[start..slice_end].to_vec();
                                let watched_account = kol.quote_token_account.unwrap_or(kol.pubkey);
                                let pre_balance = self.balances.get(&watched_account).unwrap_or(0);
                                let balance_threshold = Self::shield2_threshold(pre_balance, &kol);
                                info!(
                                    slot = tx.slot,
                                    kol = %kol.label,
                                    trader_sol = estimated_spend as f64 / 1e9,
                                    "LocalShred 0-block KOL buy detected (router-wrapped PumpSwap)"
                                );
                                out.push(TriggerEvent {
                                    opportunity_key,
                                    strategy_id: StrategyId::KolBackrun,
                                    trigger_slot: tx.slot,
                                    detected_at_us,
                                    venue: Venue::PumpSwap,
                                    mint: cand_mint,
                                    quote_mint: WSOL_MINT,
                                    pool_pda,
                                    dex_accounts: dex_slice,
                                    kind: TriggerKind::KolBuy {
                                        kol_id: kol.id.clone(),
                                        kol_wallet: kol.pubkey,
                                        watched_balance_account: watched_account,
                                        is_spl_quote: kol.is_spl_quote,
                                        pre_balance,
                                        balance_threshold,
                                        estimated_kol_spend: estimated_spend,
                                        buy_size_lamports: resolved_buy_lamports,
                                        max_curve_reserve_lamports: kol.max_curve_reserve_lamports,
                                    },
                                });
                                break 'router_scan;
                            }
                        }
                    }
                }
                // Universal router fallback (GMGN / Padre-Terminal / FlashX / Axiom / Photon / Trojan / Jupiter):
                // Any KOL tx whose accounts contain a (mint, bonding_curve PDA) pair is cryptographically
                // guaranteed to be a Pump.fun trade regardless of the router's custom account ordering.
                if out.len() == before_router {
                    let mut all_accs: Vec<PubkeyBytes> = Vec::with_capacity(48);
                    for ix in &tx.instructions {
                        for &a in &ix.accounts {
                            if a != [0u8; 32] && !all_accs.contains(&a) {
                                all_accs.push(a);
                            }
                        }
                    }
                    let is_t22 = all_accs.contains(&crate::executor::TOKEN_2022_PROGRAM_ID);
                    let is_mayhem = all_accs.contains(&PUMP_FEE_MAYHEM);
                    if all_accs.contains(&PUMPFUN_PROGRAM_ID) || all_accs.contains(&PUMP_GLOBAL) {
                        for &cand_mint in &all_accs {
                            if cand_mint == WSOL_MINT
                                || cand_mint == kol.pubkey
                                || cand_mint == PUMPFUN_PROGRAM_ID
                                || cand_mint == PUMPSWAP_PROGRAM_ID
                                || cand_mint == PUMP_GLOBAL
                                || cand_mint == PUMP_FEE_STD
                                || cand_mint == PUMP_FEE_MAYHEM
                                || cand_mint == PUMP_EVENT_AUTH
                                || cand_mint == PUMP_GLOBAL_VOL
                                || cand_mint == crate::executor::SPL_TOKEN_PROGRAM_ID
                                || cand_mint == crate::executor::TOKEN_2022_PROGRAM_ID
                            {
                                continue;
                            }
                            let cand_curve = find_pda(&[b"bonding-curve", &cand_mint], &PUMPFUN_PROGRAM_ID);
                            if all_accs.contains(&cand_curve) {
                                let opportunity_key =
                                    compute_opportunity_key(&cand_mint, tx.slot, StrategyId::KolBackrun);
                                let is_sell = tx_flashx.map(|(s, _)| s).unwrap_or(false)
                                    || is_kol_closing_mint_ata(&cand_mint) || is_kol_unwrapping_wsol;
                                if is_sell {
                                    out.push(TriggerEvent {
                                        opportunity_key,
                                        strategy_id: StrategyId::KolBackrun,
                                        trigger_slot: tx.slot,
                                        detected_at_us,
                                        venue: Venue::PumpFun,
                                        mint: cand_mint,
                                        quote_mint: WSOL_MINT,
                                        pool_pda: cand_curve,
                                        dex_accounts: Vec::new(),
                                        kind: TriggerKind::KolObservedSignal {
                                            kol_id: kol.id.clone(),
                                            is_sell: true,
                                            trader_sol_lamports: tx_flashx.map(|(_, a)| a).unwrap_or(0),
                                            note: Some("Trader sell".to_string()),
                                        },
                                    });
                                    break;
                                }
                                let (estimated_spend, spend_known) = match tx_flashx {
                                    Some((false, amt)) if amt > 0 => (amt, true),
                                    _ => match tx_sol_in {
                                        Some(amt) => (amt, true),
                                        None => (0, false),
                                    },
                                };
                                let resolved_buy_lamports = match self.eval_kol_size_filter(&kol, estimated_spend, spend_known) {
                                    Ok(sz) => sz,
                                    Err(reason) => {
                                        out.push(TriggerEvent {
                                            opportunity_key,
                                            strategy_id: StrategyId::KolBackrun,
                                            trigger_slot: tx.slot,
                                            detected_at_us,
                                            venue: Venue::PumpFun,
                                            mint: cand_mint,
                                            quote_mint: WSOL_MINT,
                                            pool_pda: cand_curve,
                                            dex_accounts: Vec::new(),
                                            kind: TriggerKind::KolObservedSignal {
                                                kol_id: kol.id.clone(),
                                                is_sell: false,
                                                trader_sol_lamports: estimated_spend,
                                                note: Some(reason),
                                            },
                                        });
                                        break;
                                    }
                                };
                                // Only fire 0-block universal fallback if we can prove the real creator_vault PDA in all_accs;
                                // otherwise let Slot +1 RPC backup fetch bonding_curve.creator instead of reverting Custom(2006) + 60s lockout.
                                let real_creator_vault = all_accs.iter().find_map(|cand_creator| {
                                    let cv = find_pda(&[b"creator-vault", cand_creator], &PUMPFUN_PROGRAM_ID);
                                    if all_accs.contains(&cv) { Some(cv) } else { None }
                                });
                                let Some(cv) = real_creator_vault else { continue; };
                                let mut dex_slice = build_local_pumpfun_buy_accounts(
                                    cand_mint,
                                    cand_curve,
                                    kol.pubkey,
                                    is_t22,
                                    is_mayhem,
                                    &[],
                                );
                                dex_slice[9] = cv;
                                let watched_account = kol.quote_token_account.unwrap_or(kol.pubkey);
                                let pre_balance = self.balances.get(&watched_account).unwrap_or(0);
                                let balance_threshold = Self::shield2_threshold(pre_balance, &kol);
                                info!(
                                    slot = tx.slot,
                                    kol = %kol.label,
                                    mint = %bs58::encode(&cand_mint).into_string(),
                                    trader_sol = estimated_spend as f64 / 1e9,
                                    is_token_2022 = is_t22,
                                    "LocalShred 0-block KOL buy detected (universal router Pump.fun PDA)"
                                );
                                out.push(TriggerEvent {
                                    opportunity_key,
                                    strategy_id: StrategyId::KolBackrun,
                                    trigger_slot: tx.slot,
                                    detected_at_us,
                                    venue: Venue::PumpFun,
                                    mint: cand_mint,
                                    quote_mint: WSOL_MINT,
                                    pool_pda: cand_curve,
                                    dex_accounts: dex_slice,
                                    kind: TriggerKind::KolBuy {
                                        kol_id: kol.id.clone(),
                                        kol_wallet: kol.pubkey,
                                        watched_balance_account: watched_account,
                                        is_spl_quote: kol.is_spl_quote,
                                        pre_balance,
                                        balance_threshold,
                                        estimated_kol_spend: estimated_spend,
                                        buy_size_lamports: resolved_buy_lamports,
                                        max_curve_reserve_lamports: kol.max_curve_reserve_lamports,
                                    },
                                });
                                break;
                            }
                        }
                    }
                    // Universal PumpSwap router fallback (GMGN / Padre / FlashX with non-standard offsets):
                    // Cryptographically verify (pool_pda, cand_mint) by proving BOTH pool_quote_ata(pool, WSOL)
                    // AND pool_base_ata(pool, cand_mint) exist in the transaction's accounts (0% false mints).
                    const PS_UNIV_GLOBAL_CONFIG: PubkeyBytes = [
                        0x89, 0x0b, 0xa6, 0x44, 0xfe, 0x1f, 0x55, 0xaa, 0x19, 0xf1, 0x1c, 0xd2, 0xd2, 0xec, 0x14, 0xd3,
                        0x23, 0x3b, 0x6e, 0x0a, 0x4b, 0xea, 0xee, 0xf7, 0x2b, 0x69, 0x85, 0x8e, 0x21, 0xe1, 0x70, 0xd6,
                    ];
                    if out.len() == before_router
                        && all_accs.contains(&PUMPSWAP_PROGRAM_ID)
                        && all_accs.contains(&WSOL_MINT)
                        && all_accs.contains(&PS_UNIV_GLOBAL_CONFIG)
                    {
                        const ATA_PROG: PubkeyBytes = [
                            0x8c, 0x97, 0x25, 0x8f, 0x4e, 0x24, 0x89, 0xf1,
                            0xbb, 0x3d, 0x10, 0x29, 0x14, 0x8e, 0x0d, 0x83,
                            0x0b, 0x5a, 0x13, 0x99, 0xda, 0xff, 0x10, 0x84,
                            0x04, 0x8e, 0x7b, 0xd8, 0xdb, 0xe9, 0xf8, 0x59,
                        ];
                        'ps_univ: for &pool_pda in &all_accs {
                            if pool_pda == WSOL_MINT
                                || pool_pda == kol.pubkey
                                || pool_pda == PUMPSWAP_PROGRAM_ID
                                || pool_pda == PUMPFUN_PROGRAM_ID
                                || pool_pda == crate::executor::SPL_TOKEN_PROGRAM_ID
                                || pool_pda == crate::executor::TOKEN_2022_PROGRAM_ID
                                || pool_pda == ATA_PROG
                            {
                                continue;
                            }
                            let quote_ata = find_pda(
                                &[&pool_pda, &crate::executor::SPL_TOKEN_PROGRAM_ID, &WSOL_MINT],
                                &ATA_PROG,
                            );
                            if !all_accs.contains(&quote_ata) {
                                continue;
                            }
                            for &cand_mint in &all_accs {
                                if cand_mint == pool_pda
                                    || cand_mint == WSOL_MINT
                                    || cand_mint == kol.pubkey
                                    || cand_mint == PUMPSWAP_PROGRAM_ID
                                    || cand_mint == PUMPFUN_PROGRAM_ID
                                    || cand_mint == crate::executor::SPL_TOKEN_PROGRAM_ID
                                    || cand_mint == crate::executor::TOKEN_2022_PROGRAM_ID
                                    || cand_mint == ATA_PROG
                                    || cand_mint == quote_ata
                                {
                                    continue;
                                }
                                const PS_UNIV_USDC: PubkeyBytes = [
                                    0xc6, 0xfa, 0x7a, 0xf3, 0xbe, 0xdb, 0xad, 0x3a, 0x3d, 0x65, 0xf3, 0x6a, 0xab, 0xc9, 0x74, 0x31,
                                    0xb1, 0xbb, 0xe4, 0xc2, 0xd2, 0xf6, 0xe0, 0xe4, 0x7c, 0xa6, 0x02, 0x03, 0x45, 0x2f, 0x5d, 0x61,
                                ];
                                const PS_UNIV_USDT: PubkeyBytes = [
                                    0xce, 0x01, 0x0e, 0x60, 0xaf, 0xed, 0xb2, 0x27, 0x17, 0xbd, 0x63, 0x19, 0x2f, 0x54, 0x14, 0x5a,
                                    0x3f, 0x96, 0x5a, 0x33, 0xbb, 0x82, 0xd2, 0xc7, 0x02, 0x9e, 0xb2, 0xce, 0x1e, 0x20, 0x82, 0x64,
                                ];
                                if cand_mint == PS_UNIV_USDC || cand_mint == PS_UNIV_USDT {
                                    continue;
                                }
                                let base_ata_spl = find_pda(
                                    &[&pool_pda, &crate::executor::SPL_TOKEN_PROGRAM_ID, &cand_mint],
                                    &ATA_PROG,
                                );
                                let base_ata_t22 = find_pda(
                                    &[&pool_pda, &crate::executor::TOKEN_2022_PROGRAM_ID, &cand_mint],
                                    &ATA_PROG,
                                );
                                let has_spl = all_accs.contains(&base_ata_spl);
                                let has_t22 = !has_spl && all_accs.contains(&base_ata_t22);
                                if has_spl || has_t22 {
                                    let (pool_base_vault, base_token_prog) = if has_spl {
                                        (base_ata_spl, crate::executor::SPL_TOKEN_PROGRAM_ID)
                                    } else {
                                        (base_ata_t22, crate::executor::TOKEN_2022_PROGRAM_ID)
                                    };
                                    let opportunity_key =
                                        compute_opportunity_key(&cand_mint, tx.slot, StrategyId::KolBackrun);
                                    let is_sell = tx_flashx.map(|(s, _)| s).unwrap_or(false)
                                        || is_kol_closing_mint_ata(&cand_mint) || is_kol_unwrapping_wsol;
                                    if is_sell {
                                        out.push(TriggerEvent {
                                            opportunity_key,
                                            strategy_id: StrategyId::KolBackrun,
                                            trigger_slot: tx.slot,
                                            detected_at_us,
                                            venue: Venue::PumpSwap,
                                            mint: cand_mint,
                                            quote_mint: WSOL_MINT,
                                            pool_pda,
                                            dex_accounts: Vec::new(),
                                            kind: TriggerKind::KolObservedSignal {
                                                kol_id: kol.id.clone(),
                                                is_sell: true,
                                                trader_sol_lamports: tx_flashx.map(|(_, a)| a).unwrap_or(0),
                                                note: Some("Trader sell".to_string()),
                                            },
                                        });
                                        break 'ps_univ;
                                    }
                                    let (estimated_spend, spend_known) = match tx_flashx {
                                        Some((false, amt)) if amt > 0 => (amt, true),
                                        _ => match tx_sol_in {
                                            Some(amt) => (amt, true),
                                            None => (0, false),
                                        },
                                    };
                                    let resolved_buy_lamports = match self.eval_kol_size_filter(&kol, estimated_spend, spend_known) {
                                        Ok(sz) => sz,
                                        Err(reason) => {
                                            out.push(TriggerEvent {
                                                opportunity_key,
                                                strategy_id: StrategyId::KolBackrun,
                                                trigger_slot: tx.slot,
                                                detected_at_us,
                                                venue: Venue::PumpSwap,
                                                mint: cand_mint,
                                                quote_mint: WSOL_MINT,
                                                pool_pda,
                                                dex_accounts: Vec::new(),
                                                kind: TriggerKind::KolObservedSignal {
                                                    kol_id: kol.id.clone(),
                                                    is_sell: false,
                                                    trader_sol_lamports: estimated_spend,
                                                    note: Some(reason),
                                                },
                                            });
                                            break 'ps_univ;
                                        }
                                    };
                                    // Synthesize the mainnet-verified 17-account PumpSwap V2 slice directly at 0-block
                                    // so non-contiguous routers (Cupsey 6Vo3245, GMGN, Photon, Jupiter, etc.) execute in ~2.5ms
                                    // instead of deferring to the >2-slot-late RPC bridge.
                                    const PS_V2_GLOBAL_CONFIG: PubkeyBytes = [
                                        0x89, 0x0b, 0xa6, 0x44, 0xfe, 0x1f, 0x55, 0xaa, 0x19, 0xf1, 0x1c, 0xd2, 0xd2, 0xec, 0x14, 0xd3,
                                        0x23, 0x3b, 0x6e, 0x0a, 0x4b, 0xea, 0xee, 0xf7, 0x2b, 0x69, 0x85, 0x8e, 0x21, 0xe1, 0x70, 0xd6,
                                    ];
                                    const PS_V2_FEE_CONFIG: PubkeyBytes = [
                                        0x41, 0x24, 0x6e, 0xcc, 0x7d, 0x78, 0xfe, 0x81, 0xe4, 0x17, 0x73, 0xa4, 0x69, 0x65, 0x41, 0x99,
                                        0x37, 0x92, 0x3a, 0x07, 0x64, 0x47, 0x97, 0xdf, 0x6f, 0x3e, 0xb5, 0x14, 0x42, 0x60, 0x10, 0xcb,
                                    ];
                                    const PS_V2_FEE_RECIPIENT_ATA: PubkeyBytes = [
                                        0xe1, 0x3e, 0x63, 0x70, 0x8a, 0xee, 0x64, 0x58, 0xe3, 0x91, 0x81, 0xb8, 0xeb, 0x82, 0x24, 0xc0,
                                        0x0c, 0xaa, 0xda, 0xc7, 0x5d, 0xc4, 0x40, 0xc8, 0xb9, 0xc1, 0xcf, 0x87, 0xc2, 0xe1, 0x44, 0x2b,
                                    ];
                                    const PS_V2_FEE_RECIPIENT_ATA_ALT: PubkeyBytes = [
                                        0xa5, 0xc6, 0x9a, 0x7f, 0x29, 0x90, 0x51, 0xb8, 0x02, 0xe8, 0x11, 0x48, 0x16, 0x29, 0x17, 0x41,
                                        0x7f, 0x59, 0x73, 0xe6, 0xe8, 0x12, 0x9b, 0x59, 0xb9, 0x40, 0xfc, 0x66, 0x9c, 0x9c, 0xf4, 0x41,
                                    ];
                                    const PS_V2_EVENT_AUTH: PubkeyBytes = [
                                        0xe5, 0x4a, 0x70, 0x95, 0x28, 0x83, 0x9f, 0x61, 0xc0, 0xb9, 0xb8, 0x60, 0x79, 0x89, 0x1c, 0x13,
                                        0x92, 0x16, 0xe4, 0x7a, 0x71, 0xb6, 0x2f, 0xb7, 0x3b, 0xec, 0x72, 0x16, 0x94, 0x58, 0x74, 0x5e,
                                    ];
                                    let fee_recip_ata = if all_accs.contains(&PS_V2_FEE_RECIPIENT_ATA_ALT) {
                                        PS_V2_FEE_RECIPIENT_ATA_ALT
                                    } else {
                                        PS_V2_FEE_RECIPIENT_ATA
                                    };
                                    let dex_slice = vec![
                                        pool_pda,
                                        kol.pubkey,
                                        PS_V2_GLOBAL_CONFIG,
                                        cand_mint,
                                        WSOL_MINT,
                                        kol.pubkey,
                                        kol.pubkey,
                                        pool_base_vault,
                                        quote_ata,
                                        base_token_prog,
                                        crate::executor::SPL_TOKEN_PROGRAM_ID,
                                        [0u8; 32],
                                        [0u8; 32],
                                        PS_V2_FEE_CONFIG,
                                        fee_recip_ata,
                                        PS_V2_EVENT_AUTH,
                                        PUMPSWAP_PROGRAM_ID,
                                    ];
                                    let watched_account = kol.quote_token_account.unwrap_or(kol.pubkey);
                                    let pre_balance = self.balances.get(&watched_account).unwrap_or(0);
                                    let balance_threshold = Self::shield2_threshold(pre_balance, &kol);
                                    info!(
                                        slot = tx.slot,
                                        kol = %kol.label,
                                        mint = %bs58::encode(&cand_mint).into_string(),
                                        pool = %bs58::encode(&pool_pda).into_string(),
                                        trader_sol = estimated_spend as f64 / 1e9,
                                        is_token_2022 = has_t22,
                                        "LocalShred 0-block KOL PumpSwap buy detected (universal router PumpSwap V2)"
                                    );
                                    out.push(TriggerEvent {
                                        opportunity_key,
                                        strategy_id: StrategyId::KolBackrun,
                                        trigger_slot: tx.slot,
                                        detected_at_us,
                                        venue: Venue::PumpSwap,
                                        mint: cand_mint,
                                        quote_mint: WSOL_MINT,
                                        pool_pda,
                                        dex_accounts: dex_slice,
                                        kind: TriggerKind::KolBuy {
                                            kol_id: kol.id.clone(),
                                            kol_wallet: kol.pubkey,
                                            watched_balance_account: watched_account,
                                            is_spl_quote: kol.is_spl_quote,
                                            pre_balance,
                                            balance_threshold,
                                            estimated_kol_spend: estimated_spend,
                                            buy_size_lamports: resolved_buy_lamports,
                                            max_curve_reserve_lamports: kol.max_curve_reserve_lamports,
                                        },
                                    });
                                    break 'ps_univ;
                                }
                            }
                        }
                    }
                }
                // Router-wrapped 1-hop WSOL Raydium LaunchLab (15-18 acc) & Raydium CPMM (13 acc) contiguous-slice detector.
                if out.len() == before_router {
                    'ray_router: for ix in &tx.instructions {
                        let accs = &ix.accounts;
                        let ix_flashx = Self::parse_flashx_swap_meta(ix).or(tx_flashx);
                        // 1. Raydium LaunchLab slice (WSOL -> Phase 1 native; BONK/USD1/USDC/USDT -> Phase 2 Jupiter 2-hop)
                        if accs.len() >= 15 && accs.contains(&LAUNCHLAB_PROGRAM_ID) {
                            for start in 0..=accs.len().saturating_sub(15) {
                                let q_mint = accs[start + 10];
                                if accs[start + 1] == LAUNCHLAB_AUTH
                                    && is_known_quote_mint(&q_mint)
                                    && accs[start + 14] == LAUNCHLAB_PROGRAM_ID
                                {
                                    let cand_mint = accs[start + 9];
                                    let pool_pda = accs[start + 4];
                                    if cand_mint == [0u8; 32] || is_known_quote_mint(&cand_mint) || pool_pda == [0u8; 32] {
                                        continue;
                                    }
                                    let opportunity_key = compute_opportunity_key(&cand_mint, tx.slot, StrategyId::KolBackrun);
                                    let is_sell = ix_flashx.map(|(s, _)| s).unwrap_or(false)
                                        || is_kol_closing_mint_ata(&cand_mint)
                                        || is_kol_unwrapping_wsol;
                                    if is_sell {
                                        out.push(TriggerEvent {
                                            opportunity_key,
                                            strategy_id: StrategyId::KolBackrun,
                                            trigger_slot: tx.slot,
                                            detected_at_us,
                                            venue: Venue::RaydiumLaunchLab,
                                            mint: cand_mint,
                                            quote_mint: q_mint,
                                            pool_pda,
                                            dex_accounts: Vec::new(),
                                            kind: TriggerKind::KolObservedSignal {
                                                kol_id: kol.id.clone(),
                                                is_sell: true,
                                                trader_sol_lamports: ix_flashx.map(|(_, a)| a).unwrap_or(0),
                                                note: Some("Trader sell".to_string()),
                                            },
                                        });
                                        break 'ray_router;
                                    }
                                    let (estimated_spend, spend_known) = match ix_flashx {
                                        Some((false, amt)) if amt > 0 => (amt, true),
                                        _ => match tx_sol_in {
                                            Some(amt) => (amt, true),
                                            None => (0, false),
                                        },
                                    };
                                    if q_mint != WSOL_MINT && !spend_known {
                                        continue;
                                    }
                                    let resolved_buy_lamports = match self.eval_kol_size_filter(&kol, estimated_spend, spend_known) {
                                        Ok(sz) => sz,
                                        Err(reason) => {
                                            out.push(TriggerEvent {
                                                opportunity_key,
                                                strategy_id: StrategyId::KolBackrun,
                                                trigger_slot: tx.slot,
                                                detected_at_us,
                                                venue: Venue::RaydiumLaunchLab,
                                                mint: cand_mint,
                                                quote_mint: q_mint,
                                                pool_pda,
                                                dex_accounts: Vec::new(),
                                                kind: TriggerKind::KolObservedSignal {
                                                    kol_id: kol.id.clone(),
                                                    is_sell: false,
                                                    trader_sol_lamports: estimated_spend,
                                                    note: Some(reason),
                                                },
                                            });
                                            break 'ray_router;
                                        }
                                    };
                                    let slice_len = if start + 18 <= accs.len() && accs[start + 15] == SYSTEM_PROGRAM_ID { 18 } else { 15 };
                                    let dex_slice = accs[start..start + slice_len].to_vec();
                                    let watched_account = kol.quote_token_account.unwrap_or(kol.pubkey);
                                    let pre_balance = self.balances.get(&watched_account).unwrap_or(0);
                                    let balance_threshold = Self::shield2_threshold(pre_balance, &kol);
                                    info!(
                                        slot = tx.slot,
                                        kol = %kol.label,
                                        mint = %bs58::encode(&cand_mint).into_string(),
                                        quote = %bs58::encode(&q_mint).into_string(),
                                        pool = %bs58::encode(&pool_pda).into_string(),
                                        trader_sol = estimated_spend as f64 / 1e9,
                                        via_jupiter = q_mint != WSOL_MINT,
                                        accs = slice_len,
                                        "LocalShred KOL Raydium LaunchLab buy detected"
                                    );
                                    out.push(TriggerEvent {
                                        opportunity_key,
                                        strategy_id: StrategyId::KolBackrun,
                                        trigger_slot: tx.slot,
                                        detected_at_us,
                                        venue: Venue::RaydiumLaunchLab,
                                        mint: cand_mint,
                                        quote_mint: q_mint,
                                        pool_pda,
                                        dex_accounts: dex_slice,
                                        kind: TriggerKind::KolBuy {
                                            kol_id: kol.id.clone(),
                                            kol_wallet: kol.pubkey,
                                            watched_balance_account: watched_account,
                                            is_spl_quote: kol.is_spl_quote,
                                            pre_balance,
                                            balance_threshold,
                                            estimated_kol_spend: estimated_spend,
                                            buy_size_lamports: resolved_buy_lamports,
                                            max_curve_reserve_lamports: kol.max_curve_reserve_lamports,
                                        },
                                    });
                                    break 'ray_router;
                                }
                            }
                        }
                        // 2. Raydium CPMM slice (WSOL -> Phase 1 native; BONK/USD1/USDC/USDT -> Phase 2 Jupiter 2-hop)
                        if accs.len() >= 13 && accs.contains(&RAYDIUM_CPMM_PROGRAM_ID) {
                            for start in 0..=accs.len().saturating_sub(13) {
                                let in_mint = accs[start + 10];
                                if accs[start + 1] == RAYDIUM_CPMM_AUTH
                                    && (accs[start + 8] == crate::executor::SPL_TOKEN_PROGRAM_ID || accs[start + 8] == crate::executor::TOKEN_2022_PROGRAM_ID)
                                    && is_known_quote_mint(&in_mint)
                                {
                                    let cand_mint = accs[start + 11];
                                    let pool_pda = accs[start + 3];
                                    if cand_mint == [0u8; 32] || is_known_quote_mint(&cand_mint) || pool_pda == [0u8; 32] {
                                        continue;
                                    }
                                    let opportunity_key = compute_opportunity_key(&cand_mint, tx.slot, StrategyId::KolBackrun);
                                    let is_sell = ix_flashx.map(|(s, _)| s).unwrap_or(false)
                                        || is_kol_closing_mint_ata(&cand_mint)
                                        || is_kol_unwrapping_wsol;
                                    if is_sell {
                                        out.push(TriggerEvent {
                                            opportunity_key,
                                            strategy_id: StrategyId::KolBackrun,
                                            trigger_slot: tx.slot,
                                            detected_at_us,
                                            venue: Venue::RaydiumCpmm,
                                            mint: cand_mint,
                                            quote_mint: in_mint,
                                            pool_pda,
                                            dex_accounts: Vec::new(),
                                            kind: TriggerKind::KolObservedSignal {
                                                kol_id: kol.id.clone(),
                                                is_sell: true,
                                                trader_sol_lamports: ix_flashx.map(|(_, a)| a).unwrap_or(0),
                                                note: Some("Trader sell".to_string()),
                                            },
                                        });
                                        break 'ray_router;
                                    }
                                    let (estimated_spend, spend_known) = match ix_flashx {
                                        Some((false, amt)) if amt > 0 => (amt, true),
                                        _ => match tx_sol_in {
                                            Some(amt) => (amt, true),
                                            None => (0, false),
                                        },
                                    };
                                    if in_mint != WSOL_MINT && !spend_known {
                                        continue;
                                    }
                                    let resolved_buy_lamports = match self.eval_kol_size_filter(&kol, estimated_spend, spend_known) {
                                        Ok(sz) => sz,
                                        Err(reason) => {
                                            out.push(TriggerEvent {
                                                opportunity_key,
                                                strategy_id: StrategyId::KolBackrun,
                                                trigger_slot: tx.slot,
                                                detected_at_us,
                                                venue: Venue::RaydiumCpmm,
                                                mint: cand_mint,
                                                quote_mint: in_mint,
                                                pool_pda,
                                                dex_accounts: Vec::new(),
                                                kind: TriggerKind::KolObservedSignal {
                                                    kol_id: kol.id.clone(),
                                                    is_sell: false,
                                                    trader_sol_lamports: estimated_spend,
                                                    note: Some(reason),
                                                },
                                            });
                                            break 'ray_router;
                                        }
                                    };
                                    let dex_slice = accs[start..start + 13].to_vec();
                                    let watched_account = kol.quote_token_account.unwrap_or(kol.pubkey);
                                    let pre_balance = self.balances.get(&watched_account).unwrap_or(0);
                                    let balance_threshold = Self::shield2_threshold(pre_balance, &kol);
                                    info!(
                                        slot = tx.slot,
                                        kol = %kol.label,
                                        mint = %bs58::encode(&cand_mint).into_string(),
                                        quote = %bs58::encode(&in_mint).into_string(),
                                        pool = %bs58::encode(&pool_pda).into_string(),
                                        trader_sol = estimated_spend as f64 / 1e9,
                                        via_jupiter = in_mint != WSOL_MINT,
                                        "LocalShred KOL Raydium CPMM buy detected"
                                    );
                                    out.push(TriggerEvent {
                                        opportunity_key,
                                        strategy_id: StrategyId::KolBackrun,
                                        trigger_slot: tx.slot,
                                        detected_at_us,
                                        venue: Venue::RaydiumCpmm,
                                        mint: cand_mint,
                                        quote_mint: in_mint,
                                        pool_pda,
                                        dex_accounts: dex_slice,
                                        kind: TriggerKind::KolBuy {
                                            kol_id: kol.id.clone(),
                                            kol_wallet: kol.pubkey,
                                            watched_balance_account: watched_account,
                                            is_spl_quote: kol.is_spl_quote,
                                            pre_balance,
                                            balance_threshold,
                                            estimated_kol_spend: estimated_spend,
                                            buy_size_lamports: resolved_buy_lamports,
                                            max_curve_reserve_lamports: kol.max_curve_reserve_lamports,
                                        },
                                    });
                                    break 'ray_router;
                                }
                            }
                        }
                        // 3. Phase 2 Meteora DLMM slice (router-wrapped or direct):
                        // [lb_pair(0), bitmap(1), res_x(2), res_y(3), user_in(4), user_out(5), mint_x(6), mint_y(7), oracle(8), host_fee(9), user(10), tok_x_prog(11), tok_y_prog(12), ..., program(14|15)]
                        if accs.len() >= 13 && (ix.program_id == METEORA_DLMM_PROGRAM_ID || accs.contains(&METEORA_DLMM_PROGRAM_ID)) {
                            let is_tok_prog = |pk: &PubkeyBytes| {
                                *pk == crate::executor::SPL_TOKEN_PROGRAM_ID || *pk == crate::executor::TOKEN_2022_PROGRAM_ID
                            };
                            for start in 0..=accs.len().saturating_sub(13) {
                                let has_meteora_anchor = ix.program_id == METEORA_DLMM_PROGRAM_ID
                                    || accs.get(start + 14) == Some(&METEORA_DLMM_PROGRAM_ID)
                                    || accs.get(start + 15) == Some(&METEORA_DLMM_PROGRAM_ID);
                                if has_meteora_anchor && is_tok_prog(&accs[start + 11]) && is_tok_prog(&accs[start + 12]) {
                                    let mx = accs[start + 6];
                                    let my = accs[start + 7];
                                    let (cand_mint, q_mint) = if is_known_quote_mint(&my) && !is_known_quote_mint(&mx) {
                                        (mx, my)
                                    } else if is_known_quote_mint(&mx) && !is_known_quote_mint(&my) {
                                        (my, mx)
                                    } else {
                                        continue;
                                    };
                                    let pool_pda = accs[start];
                                    if cand_mint == [0u8; 32] || pool_pda == [0u8; 32] {
                                        continue;
                                    }
                                    let opportunity_key = compute_opportunity_key(&cand_mint, tx.slot, StrategyId::KolBackrun);
                                    let is_sell = ix_flashx.map(|(s, _)| s).unwrap_or(false)
                                        || is_kol_closing_mint_ata(&cand_mint)
                                        || is_kol_unwrapping_wsol;
                                    if is_sell {
                                        out.push(TriggerEvent {
                                            opportunity_key,
                                            strategy_id: StrategyId::KolBackrun,
                                            trigger_slot: tx.slot,
                                            detected_at_us,
                                            venue: Venue::MeteoraDlmm,
                                            mint: cand_mint,
                                            quote_mint: q_mint,
                                            pool_pda,
                                            dex_accounts: Vec::new(),
                                            kind: TriggerKind::KolObservedSignal {
                                                kol_id: kol.id.clone(),
                                                is_sell: true,
                                                trader_sol_lamports: ix_flashx.map(|(_, a)| a).unwrap_or(0),
                                                note: Some("Trader sell".to_string()),
                                            },
                                        });
                                        break 'ray_router;
                                    }
                                    let (estimated_spend, spend_known) = match ix_flashx {
                                        Some((false, amt)) if amt > 0 => (amt, true),
                                        _ => match tx_sol_in {
                                            Some(amt) => (amt, true),
                                            None => (0, false),
                                        },
                                    };
                                    // Strict buy guard: require positive SOL/FlashX buy evidence so Meteora sells are never bought.
                                    if !spend_known || estimated_spend == 0 {
                                        continue;
                                    }
                                    let resolved_buy_lamports = match self.eval_kol_size_filter(&kol, estimated_spend, spend_known) {
                                        Ok(sz) => sz,
                                        Err(reason) => {
                                            out.push(TriggerEvent {
                                                opportunity_key,
                                                strategy_id: StrategyId::KolBackrun,
                                                trigger_slot: tx.slot,
                                                detected_at_us,
                                                venue: Venue::MeteoraDlmm,
                                                mint: cand_mint,
                                                quote_mint: q_mint,
                                                pool_pda,
                                                dex_accounts: Vec::new(),
                                                kind: TriggerKind::KolObservedSignal {
                                                    kol_id: kol.id.clone(),
                                                    is_sell: false,
                                                    trader_sol_lamports: estimated_spend,
                                                    note: Some(reason),
                                                },
                                            });
                                            break 'ray_router;
                                        }
                                    };
                                    let dex_slice = accs[start..start + 13].to_vec();
                                    let watched_account = kol.quote_token_account.unwrap_or(kol.pubkey);
                                    let pre_balance = self.balances.get(&watched_account).unwrap_or(0);
                                    let balance_threshold = Self::shield2_threshold(pre_balance, &kol);
                                    info!(
                                        slot = tx.slot,
                                        kol = %kol.label,
                                        mint = %bs58::encode(&cand_mint).into_string(),
                                        quote = %bs58::encode(&q_mint).into_string(),
                                        pool = %bs58::encode(&pool_pda).into_string(),
                                        trader_sol = estimated_spend as f64 / 1e9,
                                        "LocalShred KOL Meteora DLMM buy detected (Phase 2 Jupiter routing)"
                                    );
                                    out.push(TriggerEvent {
                                        opportunity_key,
                                        strategy_id: StrategyId::KolBackrun,
                                        trigger_slot: tx.slot,
                                        detected_at_us,
                                        venue: Venue::MeteoraDlmm,
                                        mint: cand_mint,
                                        quote_mint: q_mint,
                                        pool_pda,
                                        dex_accounts: dex_slice,
                                        kind: TriggerKind::KolBuy {
                                            kol_id: kol.id.clone(),
                                            kol_wallet: kol.pubkey,
                                            watched_balance_account: watched_account,
                                            is_spl_quote: kol.is_spl_quote,
                                            pre_balance,
                                            balance_threshold,
                                            estimated_kol_spend: estimated_spend,
                                            buy_size_lamports: resolved_buy_lamports,
                                            max_curve_reserve_lamports: kol.max_curve_reserve_lamports,
                                        },
                                    });
                                    break 'ray_router;
                                }
                            }
                        }
                    }
                }
                if out.len() == before_router {
                    let progs: Vec<String> = tx
                        .instructions
                        .iter()
                        .map(|ix| bs58::encode(&ix.program_id).into_string())
                        .collect();
                    info!(
                        slot = tx.slot,
                        kol = %kol.label,
                        progs = ?progs,
                        "LocalShred saw watched KOL tx (not matched by direct/router Pump.fun/PumpSwap)"
                    );
                }
            }
        }

        // 2. 0-Block Launch Detector (Pump.fun CreateV2 / Raydium LaunchLab Initialize).
        let filter = self
            .launch_filter
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        if filter.enabled {
            // Check if a bundled dev buy accompanies the launch instruction in the same tx.
            let bundled_buys: Vec<ParsedBuy> = tx
                .instructions
                .iter()
                .filter_map(parse_buy_ix)
                .collect();
            let bundled_dev_buy: u64 = bundled_buys.iter().map(|b| b.estimated_spend).sum();
            let bundled_buy_accounts = bundled_buys
                .first()
                .map(|b| b.ix_accounts.clone())
                .unwrap_or_default();

            for ix in &tx.instructions {
                if let Some(launch) = parse_launch_ix(ix) {
                    // Block known ruggers permanently + serial deployers (>=2/hr).
                    if self.rugged_creators.contains(&launch.creator)
                        || self.is_serial_deployer(launch.creator, detected_at_us)
                    {
                        continue;
                    }
                    if !self.matches_launch_filter(&launch, bundled_dev_buy, &filter) {
                        continue;
                    }
                    if self.is_duplicate_symbol_clone(&launch.symbol, detected_at_us) {
                        continue;
                    }
                    let opportunity_key =
                        compute_opportunity_key(&launch.mint, tx.slot, launch.strategy_id);
                    // For Pump.fun, build all 18 mainnet Buy accounts locally in 0.1ms (works even on v0 ALT shreds!).
                    let dex_accounts = if launch.venue == Venue::PumpFun {
                        info!(
                            slot = tx.slot,
                            symbol = %launch.symbol,
                            dev_buy_lamports = bundled_dev_buy,
                            is_token_2022 = launch.is_token_2022,
                            is_mayhem = launch.is_mayhem,
                            "LocalShred 0-block Pump.fun launch detected -> firing 18-acc local buy"
                        );
                        build_local_pumpfun_buy_accounts(
                            launch.mint,
                            launch.pool_pda,
                            launch.creator,
                            launch.is_token_2022,
                            launch.is_mayhem,
                            &bundled_buy_accounts,
                        )
                    } else if !bundled_buy_accounts.is_empty() {
                        bundled_buy_accounts.clone()
                    } else {
                        launch.ix_accounts
                    };
                    out.push(TriggerEvent {
                        opportunity_key,
                        strategy_id: launch.strategy_id,
                        trigger_slot: tx.slot,
                        detected_at_us,
                        venue: launch.venue,
                        mint: launch.mint,
                        quote_mint: launch.quote_mint,
                        pool_pda: launch.pool_pda,
                        dex_accounts,
                        kind: TriggerKind::ZeroBlockLaunch {
                            creator: launch.creator,
                            dev_buy_lamports: filter.default_buy_lamports,
                            initial_dev_buy_lamports: bundled_dev_buy,
                            name: launch.name,
                            symbol: launch.symbol,
                            uri: launch.uri,
                        },
                    });
                }
            }
        }

        out
    }

    fn matches_launch_filter(
        &self,
        launch: &ParsedLaunch,
        dev_buy: u64,
        filter: &LaunchFilterConfig,
    ) -> bool {
        // Filter 3 (Fhbh1D CreateV2 parity): allow low-to-moderate dev buys (0.20–2.50 SOL),
        // reject heavy dev-bundled traps (> 2.50 SOL), and skip automated 0.99–1.02 SOL farm-bot templates.
        if launch.is_mayhem {
            return false;
        }
        let effective_min = 500_000_000u64;
        let effective_max = filter.max_dev_buy_lamports;
        if dev_buy < effective_min || dev_buy > effective_max {
            return false;
        }
        if (990_000_000..=1_020_000_000).contains(&dev_buy) {
            return false;
        }
        if !filter.allowed_quote_mints.is_empty()
            && !filter.allowed_quote_mints.contains(&launch.quote_mint)
        {
            return false;
        }
        if filter.require_metadata_uri
            && (launch.uri.trim().is_empty() || launch.name.trim().is_empty() || launch.symbol.trim().is_empty())
        {
            return false;
        }
        let hay = format!("{} {}", launch.name, launch.symbol).to_ascii_lowercase();
        for kw in &filter.blocked_keywords {
            if !kw.is_empty() && hay.contains(&kw.to_ascii_lowercase()) {
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::bus::OpportunityBus;
    use crate::ingest::types::KolRule;
    use std::time::Instant;

    fn encode_borsh_str(out: &mut Vec<u8>, s: &str) {
        out.extend_from_slice(&(s.len() as u32).to_le_bytes());
        out.extend_from_slice(s.as_bytes());
    }

    #[test]
    fn detects_kol_pumpfun_buy_and_computes_threshold_and_key() {
        let watchlist = WatchlistCache::new();
        let balances = BalanceCache::new();
        let kol_pk = [0x11; 32];
        let mint = [0x22; 32];
        let curve = [0x33; 32];

        watchlist.upsert(KolRule {
            id: "kol_1".into(),
            label: "Harpoon".into(),
            pubkey: kol_pk,
            quote_token_account: None,
            is_spl_quote: false,
            margin_lamports: 20_000_000, // 0.02 SOL
            buy_size_lamports: 3_000_000_000,
            max_curve_reserve_lamports: 85_000_000_000,
            min_kol_buy_lamports: 0,
            max_kol_buy_lamports: 0,
            copy_proportional: false,
            copy_pct: 100.0,
            enabled: true,
        });
        balances.set(kol_pk, 10_000_000_000); // 10 SOL pre-slot balance

        let mut ix_data = Vec::new();
        ix_data.extend_from_slice(&DISC_PUMPFUN_BUY_EXACT_QUOTE_V3);
        ix_data.extend_from_slice(&3_000_000_000u64.to_le_bytes()); // 3 SOL spend
        ix_data.extend_from_slice(&1_000u64.to_le_bytes());

        let tx = DecodedTx {
            slot: 383_000_500,
            received_at_us: 0,
            signature: [0u8; 64],
            signers: vec![kol_pk],
            instructions: vec![DecodedInstruction {
                program_id: PUMPFUN_PROGRAM_ID,
                accounts: vec![[0; 32], [0; 32], mint, curve],
                data: ix_data,
            }],
        };

        let detector = SignalDetector::new(watchlist, balances, LaunchFilterConfig::default());
        let bus = OpportunityBus::new(64);
        let mut rx = bus.subscribe();

        let start = Instant::now();
        let events = detector.inspect_tx(&tx);
        assert_eq!(events.len(), 1);
        bus.publish(events[0].clone());
        let received = rx.try_recv().unwrap();
        let elapsed_us = start.elapsed().as_micros();

        assert!(elapsed_us < 2_000, "Detection + publish took {}us (>= 2ms)", elapsed_us);
        assert_eq!(
            received.opportunity_key,
            compute_opportunity_key(&mint, 383_000_500, StrategyId::KolBackrun)
        );
        match received.kind {
            TriggerKind::KolBuy {
                pre_balance,
                balance_threshold,
                estimated_kol_spend,
                ..
            } => {
                assert_eq!(pre_balance, 10_000_000_000);
                assert_eq!(balance_threshold, 9_980_000_000);
                assert_eq!(estimated_kol_spend, 3_000_000_000);
            }
            _ => panic!("expected KolBuy"),
        }
    }

    #[test]
    fn detects_zero_block_pumpfun_create_v2_with_dev_buy_filter() {
        let watchlist = WatchlistCache::new();
        let balances = BalanceCache::new();
        let mut filter = LaunchFilterConfig::default();
        assert!(!filter.enabled, "copy-trading only: launch sniping must be disabled by default");
        filter.enabled = true;
        filter.min_dev_buy_lamports = 500_000_000;
        filter.blocked_keywords = vec!["rug".into()];
        let detector = SignalDetector::new(watchlist, balances, filter);

        let mint = [0x44; 32];
        let curve = [0x55; 32];
        let creator = [0x66; 32];

        let mut create_data = Vec::new();
        create_data.extend_from_slice(&DISC_PUMPFUN_CREATE_V2);
        encode_borsh_str(&mut create_data, "Orca Fin");
        encode_borsh_str(&mut create_data, "ORCA");
        encode_borsh_str(&mut create_data, "https://meta.example/orca.json");

        let mut dev_buy_data = Vec::new();
        dev_buy_data.extend_from_slice(&DISC_PUMPFUN_BUY_EXACT_QUOTE_V3);
        dev_buy_data.extend_from_slice(&1_500_000_000u64.to_le_bytes());
        dev_buy_data.extend_from_slice(&1u64.to_le_bytes());

        let tx = DecodedTx {
            slot: 383_000_999,
            received_at_us: 0,
            signature: [0u8; 64],
            signers: vec![creator],
            instructions: vec![
                DecodedInstruction {
                    program_id: PUMPFUN_PROGRAM_ID,
                    accounts: vec![mint, [0; 32], curve, [0; 32], [0; 32], [0; 32], [0; 32], creator],
                    data: create_data,
                },
                DecodedInstruction {
                    program_id: PUMPFUN_PROGRAM_ID,
                    accounts: vec![[0; 32], [0; 32], mint, curve, [0; 32], [0; 32], [0; 32], [0; 32], [0; 32], [0; 32], [0; 32], [0; 32], [0; 32], [0; 32], [0; 32], [0; 32]],
                    data: dev_buy_data,
                },
            ],
        };

        let events = detector.inspect_tx(&tx);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].strategy_id, StrategyId::PumpFunCreateV2Snipe);
        match &events[0].kind {
            TriggerKind::ZeroBlockLaunch { symbol, dev_buy_lamports, .. } => {
                assert_eq!(symbol, "ORCA");
                assert_eq!(*dev_buy_lamports, 50_000_000);
            }
            _ => panic!("expected ZeroBlockLaunch"),
        }

        // Duplicate symbol clone from a different creator within 15 min must be blocked.
        let mut tx_clone = tx.clone();
        tx_clone.signers = vec![[0x77; 32]];
        tx_clone.instructions[0].accounts[7] = [0x77; 32];
        assert!(detector.inspect_tx(&tx_clone).is_empty(), "duplicate symbol clone should be blocked");

        // Serial deployer launching a different symbol within 60 min must be blocked.
        let mut create_data2 = Vec::new();
        create_data2.extend_from_slice(&DISC_PUMPFUN_CREATE_V2);
        encode_borsh_str(&mut create_data2, "Second Coin");
        encode_borsh_str(&mut create_data2, "SEC");
        encode_borsh_str(&mut create_data2, "https://meta.example/sec.json");
        let mut tx_serial = tx.clone();
        tx_serial.instructions[0].data = create_data2;
        assert!(detector.inspect_tx(&tx_serial).is_empty(), "serial deployer should be blocked");
    }
}
