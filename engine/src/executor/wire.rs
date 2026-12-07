//! Pure-Rust Ed25519 Signer & Solana Binary Wire Transaction Serializer.
//!
//! Zero C/OpenSSL dependencies — compiles cleanly on Linux, macOS, Windows, and Railway Docker containers.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use ed25519_dalek::{Signer, SigningKey};

use crate::ingest::PubkeyBytes;
use super::builder::{BuiltTransaction, TxVersion};

/// Hot wallet Ed25519 signer loaded from `WHAL_HOT_WALLET_KEYPAIR` (JSON byte array or base58)
/// or `WHAL_HOT_WALLET_KEYPAIR_PATH` (Solana CLI `id.json` file).
#[derive(Clone)]
pub struct HotWalletSigner {
    signing_key: SigningKey,
    pubkey: PubkeyBytes,
}

impl HotWalletSigner {
    pub fn from_secret_bytes(secret32: [u8; 32]) -> Self {
        let signing_key = SigningKey::from_bytes(&secret32);
        let pubkey = signing_key.verifying_key().to_bytes();
        Self { signing_key, pubkey }
    }

    /// Parses either a 64-byte Solana keypair JSON array (`[1,2,...,64]`), a 32-byte seed JSON array,
    /// or a base58-encoded 64-byte/32-byte secret key.
    pub fn parse_str(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("empty keypair".into());
        }
        let bytes: Vec<u8> = if trimmed.starts_with('[') {
            serde_json::from_str(trimmed).map_err(|e| format!("invalid keypair JSON: {e}"))?
        } else {
            bs58::decode(trimmed)
                .into_vec()
                .map_err(|e| format!("invalid base58 keypair: {e}"))?
        };
        if bytes.len() < 32 {
            return Err(format!("keypair too short: {} bytes", bytes.len()));
        }
        let mut secret = [0u8; 32];
        secret.copy_from_slice(&bytes[..32]);
        Ok(Self::from_secret_bytes(secret))
    }

    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, String> {
        let raw = fs::read_to_string(path.as_ref())
            .map_err(|e| format!("failed to read keypair file: {e}"))?;
        Self::parse_str(&raw)
    }

    /// Loads from `WHAL_HOT_WALLET_KEYPAIR` env var first, falling back to `WHAL_HOT_WALLET_KEYPAIR_PATH`.
    pub fn from_env() -> Result<Option<Self>, String> {
        if let Ok(raw) = std::env::var("WHAL_HOT_WALLET_KEYPAIR") {
            if !raw.trim().is_empty() {
                return Self::parse_str(&raw).map(Some);
            }
        }
        if let Ok(path) = std::env::var("WHAL_HOT_WALLET_KEYPAIR_PATH") {
            if !path.trim().is_empty() {
                return Self::from_file(path).map(Some);
            }
        }
        Ok(None)
    }

    #[inline]
    pub fn pubkey(&self) -> PubkeyBytes {
        self.pubkey
    }

    #[inline]
    pub fn pubkey_bs58(&self) -> String {
        bs58::encode(self.pubkey).into_string()
    }

    #[inline]
    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.signing_key.sign(message).to_bytes()
    }
}

/// Encodes a Solana compact-u16 (`short_vec` length prefix).
pub fn encode_short_u16(mut val: u16, out: &mut Vec<u8>) {
    loop {
        let mut elem = (val & 0x7f) as u8;
        val >>= 7;
        if val == 0 {
            out.push(elem);
            break;
        } else {
            elem |= 0x80;
            out.push(elem);
        }
    }
}

/// Decodes a Solana compact-u16, returning `(value, bytes_consumed)`.
pub fn decode_short_u16(input: &[u8]) -> Result<(u16, usize), String> {
    let mut val: u16 = 0;
    let mut shift = 0u32;
    for (i, &b) in input.iter().take(3).enumerate() {
        val |= ((b & 0x7f) as u16) << shift;
        if (b & 0x80) == 0 {
            return Ok((val, i + 1));
        }
        shift += 7;
    }
    Err("truncated short_u16".into())
}

/// On-chain Solana Address Lookup Table loaded into memory for v0 wire compression.
#[derive(Debug, Clone)]
pub struct LoadedLookupTable {
    pub key: PubkeyBytes,
    pub addresses: Vec<PubkeyBytes>,
}

/// Parses Solana's on-chain AddressLookupTable account data (56-byte header + N*32-byte pubkeys).
/// Header: `type_index: u32 (0..4 == 1) | deactivation_slot: u64 | last_extended_slot: u64 | ... (56B)`.
pub fn parse_alt_account_data(key: PubkeyBytes, data: &[u8]) -> Option<LoadedLookupTable> {
    if data.len() < 56 {
        return None;
    }
    let ty = u32::from_le_bytes(data[0..4].try_into().ok()?);
    if ty != 1 {
        return None;
    }
    // Reject deactivating or deactivated ALTs (must be u64::MAX when active).
    let deactivation_slot = u64::from_le_bytes(data[4..12].try_into().ok()?);
    if deactivation_slot != u64::MAX {
        return None;
    }
    let body = &data[56..];
    if body.len() % 32 != 0 {
        return None;
    }
    let count = body.len() / 32;
    if count == 0 || count > 256 {
        return None;
    }
    let mut addresses = Vec::with_capacity(count);
    for i in 0..count {
        let mut pk = [0u8; 32];
        pk.copy_from_slice(&body[i * 32..(i + 1) * 32]);
        addresses.push(pk);
    }
    Some(LoadedLookupTable { key, addresses })
}

/// Compiles a `BuiltTransaction` into Solana Versioned Transaction **v0** with Address Lookup Table (ALT)
/// compression whenever `alts` contains at least 1 non-signer, non-program account in `tx`.
/// Falls back seamlessly to `serialize_and_sign_tx` if `alts` is empty or 0 accounts match.
/// Returns `(wire_bytes, base58_signature)`.
pub fn serialize_and_sign_tx_with_alts(
    tx: &BuiltTransaction,
    signer: &HotWalletSigner,
    alts: &[LoadedLookupTable],
) -> (Vec<u8>, String) {
    if alts.is_empty() {
        return serialize_and_sign_tx(tx, signer);
    }

    // 1. Collect static-only accounts that Solana runtime / SWQoS ingress forbid placing in an ALT:
    //    - all program IDs (Solana runtime forbids resolving program_id_index from an ALT)
    //    - durable nonce account in ix[0] SystemProgram::AdvanceNonceAccount (data prefix [4,0,0,0])
    //    - SWQoS lander tip account (label == "lander_tip_transfer", accounts[1])
    let mut static_only: BTreeSet<PubkeyBytes> = BTreeSet::new();
    if let Some(ix0) = tx.instructions.first() {
        if ix0.program_id == [0u8; 32] && ix0.data.starts_with(&[4, 0, 0, 0]) {
            if let Some(nonce_acc) = ix0.accounts.first() {
                static_only.insert(nonce_acc.pubkey);
            }
        }
    }
    let mut meta: BTreeMap<PubkeyBytes, (bool, bool)> = BTreeMap::new();
    meta.insert(tx.fee_payer, (true, true));
    for ix in &tx.instructions {
        static_only.insert(ix.program_id);
        if ix.label == "lander_tip_transfer" {
            if let Some(tip_acc) = ix.accounts.get(1) {
                static_only.insert(tip_acc.pubkey);
            }
        }
        meta.entry(ix.program_id).or_insert((false, false));
        for a in &ix.accounts {
            let entry = meta.entry(a.pubkey).or_insert((false, false));
            entry.0 |= a.is_signer;
            entry.1 |= a.is_writable;
        }
    }
    if meta.len() > 256 {
        return serialize_and_sign_tx(tx, signer);
    }

    // 2. Partition into static accounts vs ALT lookups (only non-signer, non-static_only accounts may use ALT).
    let mut writable_signers = Vec::new();
    let mut readonly_signers = Vec::new();
    let mut static_writable_non_signers = Vec::new();
    let mut static_readonly_non_signers = Vec::new();

    let mut table_writable: Vec<Vec<(PubkeyBytes, u8)>> = vec![Vec::new(); alts.len()];
    let mut table_readonly: Vec<Vec<(PubkeyBytes, u8)>> = vec![Vec::new(); alts.len()];

    writable_signers.push(tx.fee_payer);
    for (pk, (is_signer, is_writable)) in meta {
        if pk == tx.fee_payer {
            continue;
        }
        if is_signer {
            if is_writable {
                writable_signers.push(pk);
            } else {
                readonly_signers.push(pk);
            }
            continue;
        }
        if !static_only.contains(&pk) {
            let mut found = None;
            'alt_search: for (ti, alt) in alts.iter().enumerate() {
                for (ei, addr) in alt.addresses.iter().enumerate() {
                    if ei < 256 && *addr == pk {
                        found = Some((ti, ei as u8));
                        break 'alt_search;
                    }
                }
            }
            if let Some((ti, ei)) = found {
                if is_writable {
                    table_writable[ti].push((pk, ei));
                } else {
                    table_readonly[ti].push((pk, ei));
                }
                continue;
            }
        }
        if is_writable {
            static_writable_non_signers.push(pk);
        } else {
            static_readonly_non_signers.push(pk);
        }
    }

    // Only activate an ALT table when >= 2 accounts match it (1 account costs +35B vs 32B static).
    for ti in 0..alts.len() {
        if table_writable[ti].len() + table_readonly[ti].len() == 1 {
            for (pk, _) in table_writable[ti].drain(..) {
                static_writable_non_signers.push(pk);
            }
            for (pk, _) in table_readonly[ti].drain(..) {
                static_readonly_non_signers.push(pk);
            }
        }
    }

    let has_alt_lookups = table_writable.iter().any(|v| !v.is_empty())
        || table_readonly.iter().any(|v| !v.is_empty());
    if !has_alt_lookups {
        return serialize_and_sign_tx(tx, signer);
    }

    let num_required_signatures = (writable_signers.len() + readonly_signers.len()) as u8;
    let num_readonly_signed = readonly_signers.len() as u8;
    let num_readonly_unsigned = static_readonly_non_signers.len() as u8;

    let mut static_keys = Vec::with_capacity(
        writable_signers.len()
            + readonly_signers.len()
            + static_writable_non_signers.len()
            + static_readonly_non_signers.len(),
    );
    static_keys.extend_from_slice(&writable_signers);
    static_keys.extend_from_slice(&readonly_signers);
    static_keys.extend_from_slice(&static_writable_non_signers);
    static_keys.extend_from_slice(&static_readonly_non_signers);

    // Solana v0 compiled account index order:
    //   [static_keys..., all_alt_writable_in_table_order..., all_alt_readonly_in_table_order...]
    let mut full_keys = static_keys.clone();
    let mut active_tables: Vec<(PubkeyBytes, Vec<u8>, Vec<u8>)> = Vec::new();
    for ti in 0..alts.len() {
        if table_writable[ti].is_empty() && table_readonly[ti].is_empty() {
            continue;
        }
        let w_idxs: Vec<u8> = table_writable[ti].iter().map(|(_, i)| *i).collect();
        let r_idxs: Vec<u8> = table_readonly[ti].iter().map(|(_, i)| *i).collect();
        for (pk, _) in &table_writable[ti] {
            full_keys.push(*pk);
        }
        active_tables.push((alts[ti].key, w_idxs, r_idxs));
    }
    for ti in 0..alts.len() {
        if table_writable[ti].is_empty() && table_readonly[ti].is_empty() {
            continue;
        }
        for (pk, _) in &table_readonly[ti] {
            full_keys.push(*pk);
        }
    }

    let index_of = |pk: &PubkeyBytes| -> u8 {
        full_keys
            .iter()
            .position(|k| k == pk)
            .expect("v0 account key must exist") as u8
    };

    // 3. Serialize Solana VersionedMessage::V0
    let mut message = Vec::with_capacity(512);
    message.push(0x80); // VersionedMessage::V0 prefix
    message.push(num_required_signatures);
    message.push(num_readonly_signed);
    message.push(num_readonly_unsigned);

    encode_short_u16(static_keys.len() as u16, &mut message);
    for pk in &static_keys {
        message.extend_from_slice(pk);
    }
    message.extend_from_slice(&tx.recent_blockhash);

    encode_short_u16(tx.instructions.len() as u16, &mut message);
    for ix in &tx.instructions {
        message.push(index_of(&ix.program_id));
        encode_short_u16(ix.accounts.len() as u16, &mut message);
        for a in &ix.accounts {
            message.push(index_of(&a.pubkey));
        }
        encode_short_u16(ix.data.len() as u16, &mut message);
        message.extend_from_slice(&ix.data);
    }

    encode_short_u16(active_tables.len() as u16, &mut message);
    for (alt_key, w_idxs, r_idxs) in &active_tables {
        message.extend_from_slice(alt_key);
        encode_short_u16(w_idxs.len() as u16, &mut message);
        message.extend_from_slice(w_idxs);
        encode_short_u16(r_idxs.len() as u16, &mut message);
        message.extend_from_slice(r_idxs);
    }

    // 4. Sign v0 message bytes and prepend compact-u16 signature array.
    let sig = signer.sign(&message);
    let sig_bs58 = bs58::encode(sig).into_string();

    let mut wire = Vec::with_capacity(1 + (num_required_signatures as usize) * 64 + message.len());
    encode_short_u16(num_required_signatures as u16, &mut wire);
    wire.extend_from_slice(&sig);
    for _ in 1..num_required_signatures {
        wire.extend_from_slice(&[0u8; 64]);
    }
    wire.extend_from_slice(&message);

    (wire, sig_bs58)
}

/// Compiles a `BuiltTransaction` into canonical Solana binary wire format and signs it with `signer`.
/// Returns `(wire_bytes, base58_signature)`.
pub fn serialize_and_sign_tx(
    tx: &BuiltTransaction,
    signer: &HotWalletSigner,
) -> (Vec<u8>, String) {
    // 1. Collect unique account keys with merged (is_signer, is_writable) privileges.
    let mut meta: BTreeMap<PubkeyBytes, (bool, bool)> = BTreeMap::new();
    // Fee payer is always writable signer at index 0.
    meta.insert(tx.fee_payer, (true, true));
    for ix in &tx.instructions {
        meta.entry(ix.program_id).or_insert((false, false));
        for a in &ix.accounts {
            let entry = meta.entry(a.pubkey).or_insert((false, false));
            entry.0 |= a.is_signer;
            entry.1 |= a.is_writable;
        }
    }

    // 2. Partition into Solana's canonical 4 buckets:
    //    [writable signers (fee_payer first), readonly signers, writable non-signers, readonly non-signers]
    let mut writable_signers = Vec::new();
    let mut readonly_signers = Vec::new();
    let mut writable_non_signers = Vec::new();
    let mut readonly_non_signers = Vec::new();

    writable_signers.push(tx.fee_payer);
    for (pk, (is_signer, is_writable)) in meta {
        if pk == tx.fee_payer {
            continue;
        }
        match (is_signer, is_writable) {
            (true, true) => writable_signers.push(pk),
            (true, false) => readonly_signers.push(pk),
            (false, true) => writable_non_signers.push(pk),
            (false, false) => readonly_non_signers.push(pk),
        }
    }

    let num_required_signatures = (writable_signers.len() + readonly_signers.len()) as u8;
    let num_readonly_signed = readonly_signers.len() as u8;
    let num_readonly_unsigned = readonly_non_signers.len() as u8;

    let mut account_keys = Vec::with_capacity(
        writable_signers.len()
            + readonly_signers.len()
            + writable_non_signers.len()
            + readonly_non_signers.len(),
    );
    account_keys.extend_from_slice(&writable_signers);
    account_keys.extend_from_slice(&readonly_signers);
    account_keys.extend_from_slice(&writable_non_signers);
    account_keys.extend_from_slice(&readonly_non_signers);

    let index_of = |pk: &PubkeyBytes| -> u8 {
        account_keys
            .iter()
            .position(|k| k == pk)
            .expect("account key must exist") as u8
    };

    // 3. Serialize Solana Message (v0 if TxVersion::V0, legacy otherwise).
    let mut message = Vec::with_capacity(512);
    if tx.version == TxVersion::V0 {
        message.push(0x80); // VersionedMessage::V0 prefix
    }
    message.push(num_required_signatures);
    message.push(num_readonly_signed);
    message.push(num_readonly_unsigned);

    encode_short_u16(account_keys.len() as u16, &mut message);
    for pk in &account_keys {
        message.extend_from_slice(pk);
    }
    message.extend_from_slice(&tx.recent_blockhash);

    encode_short_u16(tx.instructions.len() as u16, &mut message);
    for ix in &tx.instructions {
        message.push(index_of(&ix.program_id));
        encode_short_u16(ix.accounts.len() as u16, &mut message);
        for a in &ix.accounts {
            message.push(index_of(&a.pubkey));
        }
        encode_short_u16(ix.data.len() as u16, &mut message);
        message.extend_from_slice(&ix.data);
    }

    if tx.version == TxVersion::V0 {
        // Static accounts already resolved; empty address_table_lookups vec.
        encode_short_u16(0, &mut message);
    }

    // 4. Sign message bytes and prepend compact-u16 signature array.
    let sig = signer.sign(&message);
    let sig_bs58 = bs58::encode(sig).into_string();

    let mut wire = Vec::with_capacity(1 + (num_required_signatures as usize) * 64 + message.len());
    encode_short_u16(num_required_signatures as u16, &mut wire);
    wire.extend_from_slice(&sig);
    for _ in 1..num_required_signatures {
        wire.extend_from_slice(&[0u8; 64]);
    }
    wire.extend_from_slice(&message);

    (wire, sig_bs58)
}

/// Signs an unsigned base64-encoded Solana transaction (e.g. from Jupiter V6 `/swap`)
/// by writing the Ed25519 signature of the message into signature slot 0.
/// Returns `(signed_base64, base58_signature)`.
pub fn sign_serialized_tx_base64(
    unsigned_b64: &str,
    signer: &HotWalletSigner,
) -> Result<(String, String), String> {
    let mut raw = BASE64
        .decode(unsigned_b64.trim())
        .map_err(|e| format!("invalid base64 tx: {e}"))?;
    let (sig_count, prefix_len) = decode_short_u16(&raw)?;
    if sig_count == 0 {
        return Err("transaction has 0 signature slots".into());
    }
    let msg_offset = prefix_len + (sig_count as usize) * 64;
    if raw.len() <= msg_offset {
        return Err("truncated serialized transaction".into());
    }
    let sig = signer.sign(&raw[msg_offset..]);
    raw[prefix_len..prefix_len + 64].copy_from_slice(&sig);
    let sig_bs58 = bs58::encode(sig).into_string();
    Ok((BASE64.encode(&raw), sig_bs58))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signature, Verifier};

    #[test]
    fn short_u16_roundtrip() {
        for v in [0u16, 1, 127, 128, 255, 16383, 16384] {
            let mut buf = Vec::new();
            encode_short_u16(v, &mut buf);
            let (decoded, len) = decode_short_u16(&buf).unwrap();
            assert_eq!(decoded, v);
            assert_eq!(len, buf.len());
        }
    }

    #[test]
    fn signs_jupiter_base64_transaction() {
        let signer = HotWalletSigner::from_secret_bytes([7u8; 32]);
        let mut unsigned = vec![1u8]; // 1 signature slot
        unsigned.extend_from_slice(&[0u8; 64]); // empty signature
        unsigned.extend_from_slice(b"mock-solana-v0-message-bytes");
        let b64 = BASE64.encode(&unsigned);

        let (signed_b64, sig_bs58) = sign_serialized_tx_base64(&b64, &signer).unwrap();
        let signed = BASE64.decode(signed_b64).unwrap();
        let sig_bytes: [u8; 64] = signed[1..65].try_into().unwrap();
        assert_eq!(bs58::encode(sig_bytes).into_string(), sig_bs58);
        let sig = Signature::from_bytes(&sig_bytes);
        signer
            .signing_key
            .verifying_key()
            .verify(b"mock-solana-v0-message-bytes", &sig)
            .expect("Ed25519 signature must verify");
    }
}
