//! Leader-Aware Multi-Region Lander Routing (`/engine/src/executor/leader_geo.rs`).
//!
//! Periodically fetches Solana `getLeaderSchedule` + `getClusterNodes` off the hot path,
//! resolves validator TPU IPs to the nearest regional lander PoP (`AMS`, `FRA`, `NY`, `TYO`)
//! with a disk-backed cache (`/opt/odex-bot/.data/leader-geo.json`), and serves `O(1)`
//! sub-microsecond slot -> region lookups on the execution hot path.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use super::landers::LanderId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LeaderRegion {
    Ams,
    Fra,
    Ny,
    Tyo,
}

impl LeaderRegion {
    #[inline]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ams => "AMS",
            Self::Fra => "FRA",
            Self::Ny => "NY",
            Self::Tyo => "TYO",
        }
    }
}

/// Hybrid hedge rule:
/// - `AMS` / `FRA` leaders: route all 6 landers to the leader's EU region (`AMS` 1-4ms, `FRA` ~9ms).
/// - `NY` / `TYO` leaders: route top 4 (`Jito`, `Astralane`, `Fastlanes`/Helius, `Nozomi`) directly
///   to the leader's regional ingress, while hedging `Zeroslot` + `Landx` via `AMS` in case the
///   validator's gossip IP differs from its active relay PoP.
#[inline]
pub fn effective_region_for_lander(lander: LanderId, leader_region: LeaderRegion) -> LeaderRegion {
    match leader_region {
        LeaderRegion::Ams => LeaderRegion::Ams,
        LeaderRegion::Fra => LeaderRegion::Fra,
        LeaderRegion::Ny | LeaderRegion::Tyo => match lander {
            LanderId::Jito | LanderId::Astralane | LanderId::Nozomi | LanderId::Stellium => {
                leader_region
            }
            _ => LeaderRegion::Ams,
        },
    }
}

/// Rewrites a verified AMS/default lander URL to the target regional ingress while preserving
/// path, query parameters, and auth segments. Falls back to `configured_url` unchanged if
/// the URL does not match a known regional template.
pub fn resolve_lander_url(lander: LanderId, configured_url: &str, region: LeaderRegion) -> String {
    if region == LeaderRegion::Ams {
        return configured_url.to_string();
    }
    match lander {
        LanderId::Jito => {
            let target = match region {
                LeaderRegion::Ams => "amsterdam.mainnet.block-engine.jito.wtf",
                LeaderRegion::Fra => "frankfurt.mainnet.block-engine.jito.wtf",
                LeaderRegion::Ny => "ny.mainnet.block-engine.jito.wtf",
                LeaderRegion::Tyo => "tokyo.mainnet.block-engine.jito.wtf",
            };
            replace_any_host(
                configured_url,
                &[
                    "amsterdam.mainnet.block-engine.jito.wtf",
                    "frankfurt.mainnet.block-engine.jito.wtf",
                    "ny.mainnet.block-engine.jito.wtf",
                    "tokyo.mainnet.block-engine.jito.wtf",
                    "mainnet.block-engine.jito.wtf",
                ],
                target,
            )
        }
        LanderId::Fastlanes => configured_url.to_string(),
        LanderId::Astralane => {
            let target = match region {
                LeaderRegion::Ams => "ams.gateway.astralane.io",
                LeaderRegion::Fra => "fr.gateway.astralane.io",
                LeaderRegion::Ny => "ny.gateway.astralane.io",
                LeaderRegion::Tyo => "jp.gateway.astralane.io",
            };
            replace_any_host(
                configured_url,
                &[
                    "ams.gateway.astralane.io",
                    "fr.gateway.astralane.io",
                    "ny.gateway.astralane.io",
                    "jp.gateway.astralane.io",
                ],
                target,
            )
        }
        LanderId::Nozomi => {
            let target = match region {
                LeaderRegion::Ams => "ams1.nozomi.temporal.xyz",
                LeaderRegion::Fra => "fra2.nozomi.temporal.xyz",
                LeaderRegion::Ny => "ewr1.nozomi.temporal.xyz",
                LeaderRegion::Tyo => "tyo1.nozomi.temporal.xyz",
            };
            replace_any_host(
                configured_url,
                &[
                    "ams1.nozomi.temporal.xyz",
                    "fra2.nozomi.temporal.xyz",
                    "ewr1.nozomi.temporal.xyz",
                    "tyo1.nozomi.temporal.xyz",
                ],
                target,
            )
        }
        // 0slot API keys are region-scoped (AMS key returns HTTP 403 on de1.0slot.trade); keep configured AMS URL.
        LanderId::Zeroslot => configured_url.to_string(),
        LanderId::Landx => {
            let target = match region {
                LeaderRegion::Ams => "ams1.landx.dev",
                LeaderRegion::Fra => "fra1.landx.dev",
                LeaderRegion::Ny => "ny1.landx.dev",
                LeaderRegion::Tyo => "tyo1.landx.dev",
            };
            replace_any_host(
                configured_url,
                &[
                    "ams1.landx.dev",
                    "fra1.landx.dev",
                    "ny1.landx.dev",
                    "tyo1.landx.dev",
                ],
                target,
            )
        }
        LanderId::Stellium => {
            let target = match region {
                LeaderRegion::Ams => "ams-swqos.everstake.com",
                LeaderRegion::Fra => "fra-swqos.everstake.com",
                LeaderRegion::Ny => "ny-swqos.everstake.com",
                LeaderRegion::Tyo => "tyo-swqos.everstake.com",
            };
            replace_any_host(
                configured_url,
                &[
                    "ams-swqos.everstake.com",
                    "fra-swqos.everstake.com",
                    "ny-swqos.everstake.com",
                    "tyo-swqos.everstake.com",
                    "main-swqos.everstake.com",
                ],
                target,
            )
        }
        _ => configured_url.to_string(),
    }
}

#[inline]
fn replace_any_host(url: &str, candidates: &[&str], target: &str) -> String {
    for c in candidates {
        if url.contains(c) {
            return url.replacen(c, target, 1);
        }
    }
    url.to_string()
}

pub struct LeaderGeoRouter {
    slot_regions: RwLock<HashMap<u64, LeaderRegion>>,
    ip_cache: RwLock<HashMap<String, LeaderRegion>>,
    latest_slot: std::sync::atomic::AtomicU64,
    cache_path: PathBuf,
}

impl LeaderGeoRouter {
    pub fn new() -> Self {
        let cache_path = std::env::var("WHAL_LEADER_GEO_CACHE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/opt/odex-bot/.data/leader-geo.json"));
        let mut initial_cache = HashMap::new();
        if let Ok(raw) = std::fs::read_to_string(&cache_path) {
            if let Ok(parsed) = serde_json::from_str::<HashMap<String, LeaderRegion>>(&raw) {
                initial_cache = parsed;
            }
        }
        Self {
            slot_regions: RwLock::new(HashMap::new()),
            ip_cache: RwLock::new(initial_cache),
            latest_slot: std::sync::atomic::AtomicU64::new(0),
            cache_path,
        }
    }

    /// Records the latest observed slot from LocalShred / slot ticks for look-ahead pre-warming.
    #[inline]
    pub fn observe_slot(&self, slot: u64) {
        let prev = self.latest_slot.load(std::sync::atomic::Ordering::Relaxed);
        if slot > prev {
            self.latest_slot.store(slot, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// O(1) hot-path lookup returning the current slot leader's nearest lander region.
    #[inline]
    pub fn region_for_slot(&self, slot: u64) -> LeaderRegion {
        self.observe_slot(slot);
        self.slot_regions
            .read()
            .ok()
            .and_then(|m| m.get(&slot).copied())
            .unwrap_or(LeaderRegion::Ams)
    }

    /// Returns the leader region for the most recently observed slot.
    #[inline]
    pub fn latest_region(&self) -> LeaderRegion {
        let s = self.latest_slot.load(std::sync::atomic::Ordering::Relaxed);
        if s == 0 {
            return LeaderRegion::Ams;
        }
        self.slot_regions
            .read()
            .ok()
            .and_then(|m| m.get(&s).copied())
            .unwrap_or(LeaderRegion::Ams)
    }

    /// Returns deduplicated regions with scheduled leaders over the next `lookahead_slots`
    /// (always includes `LeaderRegion::Ams`) so keepalive can pre-warm sockets ahead of time.
    pub fn upcoming_regions(&self, lookahead_slots: u64) -> Vec<LeaderRegion> {
        let mut out = vec![LeaderRegion::Ams];
        let base = self.latest_slot.load(std::sync::atomic::Ordering::Relaxed);
        if base == 0 {
            return out;
        }
        if let Ok(m) = self.slot_regions.read() {
            for s in base..=base.saturating_add(lookahead_slots) {
                if let Some(&r) = m.get(&s) {
                    if !out.contains(&r) {
                        out.push(r);
                    }
                }
            }
        }
        out
    }

    /// Spawns background task refreshing leader schedule + validator geo map every 5 minutes.
    pub fn spawn_sync(self: Arc<Self>, rpc_url: String) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let http = reqwest::Client::builder()
                .timeout(Duration::from_secs(12))
                .build()
                .unwrap_or_default();
            let mut cached_epoch: Option<u64> = None;
            let mut cached_epoch_start: u64 = 0;
            let mut cached_schedule: HashMap<String, Vec<u64>> = HashMap::new();

            loop {
                if let Err(err) = self
                    .refresh_once(
                        &http,
                        &rpc_url,
                        &mut cached_epoch,
                        &mut cached_epoch_start,
                        &mut cached_schedule,
                    )
                    .await
                {
                    warn!(error = %err, "LeaderGeoRouter sync tick failed; retaining previous schedule");
                }
                tokio::time::sleep(Duration::from_secs(300)).await;
            }
        })
    }

    async fn refresh_once(
        &self,
        http: &reqwest::Client,
        rpc_url: &str,
        cached_epoch: &mut Option<u64>,
        cached_epoch_start: &mut u64,
        cached_schedule: &mut HashMap<String, Vec<u64>>,
    ) -> Result<(), String> {
        // 1. Fetch epoch info to get current slot & epoch boundary
        let ei_resp: serde_json::Value = http
            .post(rpc_url)
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "getEpochInfo",
                "params": [{"commitment": "processed"}]
            }))
            .send()
            .await
            .map_err(|e| format!("getEpochInfo send: {e}"))?
            .json()
            .await
            .map_err(|e| format!("getEpochInfo parse: {e}"))?;

        let epoch = ei_resp
            .pointer("/result/epoch")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| "missing epoch".to_string())?;
        let abs_slot = ei_resp
            .pointer("/result/absoluteSlot")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| "missing absoluteSlot".to_string())?;
        let slot_index = ei_resp
            .pointer("/result/slotIndex")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| "missing slotIndex".to_string())?;
        let epoch_start = abs_slot.saturating_sub(slot_index);
        self.observe_slot(abs_slot);

        // 2. Refresh leader schedule on startup or epoch rollover
        if *cached_epoch != Some(epoch) || cached_schedule.is_empty() {
            let ls_resp: serde_json::Value = http
                .post(rpc_url)
                .json(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "getLeaderSchedule",
                    "params": [abs_slot, {"commitment": "processed"}]
                }))
                .send()
                .await
                .map_err(|e| format!("getLeaderSchedule send: {e}"))?
                .json()
                .await
                .map_err(|e| format!("getLeaderSchedule parse: {e}"))?;

            if let Some(obj) = ls_resp.pointer("/result").and_then(|v| v.as_object()) {
                let mut next_sched = HashMap::with_capacity(obj.len());
                for (pk, slots_val) in obj {
                    if let Some(arr) = slots_val.as_array() {
                        let mut rels = Vec::with_capacity(arr.len());
                        for s in arr {
                            if let Some(u) = s.as_u64() {
                                rels.push(u);
                            }
                        }
                        next_sched.insert(pk.clone(), rels);
                    }
                }
                *cached_schedule = next_sched;
                *cached_epoch = Some(epoch);
                *cached_epoch_start = epoch_start;
            }
        }

        // 3. Fetch cluster nodes to map validator identity -> TPU/gossip IP
        let cn_resp: serde_json::Value = http
            .post(rpc_url)
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "getClusterNodes",
                "params": []
            }))
            .send()
            .await
            .map_err(|e| format!("getClusterNodes send: {e}"))?
            .json()
            .await
            .map_err(|e| format!("getClusterNodes parse: {e}"))?;

        let mut pk_to_ip: HashMap<String, String> = HashMap::new();
        if let Some(arr) = cn_resp.pointer("/result").and_then(|v| v.as_array()) {
            for node in arr {
                let Some(pk) = node.get("pubkey").and_then(|v| v.as_str()) else {
                    continue;
                };
                let addr = node
                    .get("tpu")
                    .and_then(|v| v.as_str())
                    .or_else(|| node.get("gossip").and_then(|v| v.as_str()));
                if let Some(a) = addr {
                    if let Some(ip) = a.split(':').next() {
                        if !ip.is_empty() {
                            pk_to_ip.insert(pk.to_string(), ip.to_string());
                        }
                    }
                }
            }
        }

        // 4. Identify upcoming window [abs_slot - 20 .. abs_slot + 4000] and uncached IPs
        let win_start = abs_slot.saturating_sub(20);
        let win_end = abs_slot.saturating_add(4_000);
        let mut window_pairs: Vec<(u64, String)> = Vec::new();
        let mut unknown_ips: HashSet<String> = HashSet::new();

        {
            let cache_guard = self.ip_cache.read().ok();
            for (pk, rel_slots) in cached_schedule.iter() {
                let ip = pk_to_ip.get(pk);
                for &rel in rel_slots {
                    let s = cached_epoch_start.saturating_add(rel);
                    if s >= win_start && s <= win_end {
                        if let Some(ip_str) = ip {
                            window_pairs.push((s, ip_str.clone()));
                            let known = cache_guard
                                .as_ref()
                                .map(|g| g.contains_key(ip_str))
                                .unwrap_or(false);
                            if !known {
                                unknown_ips.insert(ip_str.clone());
                            }
                        }
                    }
                }
            }
        }

        // 5. Batch-resolve any unknown validator TPU IPs via ip-api.com (up to 100 per batch)
        if !unknown_ips.is_empty() {
            let ips_vec: Vec<String> = unknown_ips.into_iter().collect();
            let mut newly_resolved = 0usize;
            for chunk in ips_vec.chunks(90) {
                let body: Vec<serde_json::Value> = chunk
                    .iter()
                    .map(|ip| serde_json::json!({ "query": ip }))
                    .collect();
                if let Ok(resp) = http
                    .post("http://ip-api.com/batch?fields=query,status,continentCode,countryCode,lon")
                    .json(&body)
                    .send()
                    .await
                {
                    if let Ok(entries) = resp.json::<Vec<serde_json::Value>>().await {
                        if let Ok(mut guard) = self.ip_cache.write() {
                            for e in entries {
                                if e.get("status").and_then(|v| v.as_str()) != Some("success") {
                                    continue;
                                }
                                let Some(q) = e.get("query").and_then(|v| v.as_str()) else {
                                    continue;
                                };
                                let cont = e.get("continentCode").and_then(|v| v.as_str()).unwrap_or("");
                                let cc = e.get("countryCode").and_then(|v| v.as_str()).unwrap_or("");
                                let lon = e.get("lon").and_then(|v| v.as_f64()).unwrap_or(4.9);
                                let region = classify_geo(cont, cc, lon);
                                guard.insert(q.to_string(), region);
                                newly_resolved += 1;
                            }
                        }
                    }
                }
            }
            if newly_resolved > 0 {
                if let Ok(guard) = self.ip_cache.read() {
                    if let Ok(json_str) = serde_json::to_string(&*guard) {
                        if let Some(parent) = self.cache_path.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        let _ = std::fs::write(&self.cache_path, json_str);
                    }
                }
            }
        }

        // 6. Populate hot-path slot -> region lookup table
        let mut next_map: HashMap<u64, LeaderRegion> = HashMap::with_capacity(window_pairs.len());
        let (mut c_ams, mut c_fra, mut c_ny, mut c_tyo) = (0usize, 0usize, 0usize, 0usize);
        if let Ok(guard) = self.ip_cache.read() {
            for (s, ip) in window_pairs {
                let r = guard.get(&ip).copied().unwrap_or(LeaderRegion::Ams);
                match r {
                    LeaderRegion::Ams => c_ams += 1,
                    LeaderRegion::Fra => c_fra += 1,
                    LeaderRegion::Ny => c_ny += 1,
                    LeaderRegion::Tyo => c_tyo += 1,
                }
                next_map.insert(s, r);
            }
        }
        let total = next_map.len();
        if let Ok(mut w) = self.slot_regions.write() {
            *w = next_map;
        }
        info!(
            epoch,
            abs_slot,
            mapped_slots = total,
            ams = c_ams,
            fra = c_fra,
            ny = c_ny,
            tyo = c_tyo,
            "Synced LeaderGeoRouter multi-region schedule"
        );
        Ok(())
    }
}

impl Default for LeaderGeoRouter {
    fn default() -> Self {
        Self::new()
    }
}

#[inline]
fn classify_geo(continent: &str, country: &str, lon: f64) -> LeaderRegion {
    if matches!(continent, "AS" | "OC") || lon > 60.0 {
        return LeaderRegion::Tyo;
    }
    if matches!(continent, "NA" | "SA") || lon < -30.0 {
        return LeaderRegion::Ny;
    }
    if matches!(
        country,
        "DE" | "CH" | "AT" | "CZ" | "PL" | "IT" | "FI" | "SE" | "LT" | "LV" | "EE" | "HU" | "RO" | "BG" | "SK" | "SI" | "HR"
    ) || lon >= 7.0
    {
        return LeaderRegion::Fra;
    }
    LeaderRegion::Ams
}
