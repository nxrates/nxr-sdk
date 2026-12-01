//! Shared schema for `ticker-params.json` - the file produced by `nxr-weights`
//! and consumed by the aggregator's weights loader. Both sides derive from the
//! same struct so drift is impossible at compile time.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Advisory **cross-process** lock on `ticker-params.json`.
///
/// The file has two independent writers in two separate processes:
/// `nxr-weights` (hourly, owns `generated_at`/`pair_volumes`/`exchanges`) and
/// `nxr-calibrate` (owns `renko_k*`/`calibration_status`/`last_run`). Both do a
/// read-modify-atomic-rename; the atomic rename only rules out torn reads, NOT
/// lost updates — whichever process read first silently reverts the other's
/// fields. An in-process mutex cannot help: the racing writers are different
/// processes. This is an `flock` on a `<path>.lock` sidecar, so it works across
/// processes (and containers sharing the volume).
///
/// Hold it around the short read-modify-rename ONLY, never across a fit.
/// Acquisition failure is an error, never a skipped write.
pub struct ParamsLock(std::fs::File);

impl ParamsLock {
    /// Blocking-with-timeout exclusive lock on `<path>.lock`.
    ///
    /// `flock` is per open-file-description, so a process that already holds this
    /// guard would block itself on a second `acquire`; callers must serialize
    /// their own threads first (see `nxr-calibrate`'s `ParamsStore`) and must not
    /// nest acquisitions. Times out rather than hanging a cron forever.
    pub fn acquire(path: &std::path::Path) -> std::io::Result<Self> {
        let mut lock_path = path.as_os_str().to_owned();
        lock_path.push(".lock");
        Self::acquire_at(
            std::path::Path::new(&lock_path),
            std::time::Duration::from_secs(30),
        )
    }

    /// Same lock on an explicit lock file, waiting up to `timeout`. Lets runs on
    /// different output paths share one lock (e.g. `nxr-weights` fetch lock).
    pub fn acquire_at(
        lock_path: &std::path::Path,
        timeout: std::time::Duration,
    ) -> std::io::Result<Self> {
        use fs2::FileExt;
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let f = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_path)?;
        let start = std::time::Instant::now();
        loop {
            match f.try_lock_exclusive() {
                Ok(()) => return Ok(Self(f)),
                Err(e) if start.elapsed() >= timeout => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        format!("lock {} after {:?}: {}", lock_path.display(), timeout, e),
                    ))
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(50)),
            }
        }
    }
}

impl Drop for ParamsLock {
    fn drop(&mut self) {
        // Released on close anyway; explicit so the window is exactly the guard's.
        let _ = self.0.unlock();
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WeightsFile {
    #[serde(default)]
    pub generated_at: String,
    /// cmc_slug -> { "BTC/USDT": volume_usd, ... }
    #[serde(default)]
    pub pair_volumes: BTreeMap<String, BTreeMap<String, f64>>,
    /// cmc_slug -> { mitch_id, name, weight }
    #[serde(default)]
    pub exchanges: BTreeMap<String, ExchangeMeta>,
    /// DEX pools: `chain:dex:pool` -> { "USDE/USDC": volume_usd }. Kept apart from
    /// `pair_volumes`/`asset_markets` (CEX only) until a pool has its own provider id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pool_volumes: BTreeMap<String, BTreeMap<String, f64>>,
    /// Per-CR-asset market ranking derived from `pair_volumes`. FACTS only: the
    /// conversion belongs to core, which has the bridges and the liveness view.
    #[serde(default)]
    pub asset_markets: BTreeMap<String, Vec<AssetMarket>>,
    /// Calibrated Renko `multiplier` per ticker (output of `nxr-calibrate`).
    /// Key = ticker_id as a decimal string (JSON object keys must be strings).
    /// Consumed by the aggregator's renko bar emitter at hot-reload time.
    /// Missing entries fall back to the per-ticker prior or the `config.yml`
    /// default multiplier — never panic.
    #[serde(default)]
    pub renko_k_per_ticker: BTreeMap<String, f64>,
    /// Unix-seconds timestamp of the last successful `nxr-calibrate` run.
    /// Optional so legacy weights files (pre-calibration era) still parse.
    #[serde(default)]
    pub calibrated_at: Option<u64>,
    /// IN-PROGRESS calibration results for the run identified by `staged_run_id`.
    /// Written incrementally, one entry per ticker as it finishes, so a run killed
    /// by `activeDeadlineSeconds` keeps its partial work and the next run resumes
    /// instead of restarting from zero.
    ///
    /// NEVER read by the renko engine. Promoted into `renko_k_per_ticker` as a
    /// WHOLE-SET REPLACE only when a pass completes — because the live map's
    /// contract is "only this run's Ok outcomes"; merging staged entries into it
    /// per-ticker would leave unreached/failed tickers on prior-run k, which is
    /// exactly the stale-k corruption the `no k fallback` policy forbids (see
    /// `nxr_calibrate.rs`, renko_k cohort 2026-06-01: 91% of base tickers were
    /// running on prior-run k).
    #[serde(default)]
    pub renko_k_staged: BTreeMap<String, f64>,
    /// Run that owns `renko_k_staged`. A run whose id differs discards the staged
    /// map rather than resuming into it (roster or window may have changed).
    #[serde(default)]
    pub staged_run_id: Option<String>,
    /// Per-ticker calibration health. Diagnostics only — never an input to the
    /// renko engine, so unlike `renko_k_*` these are safe to write incrementally.
    /// `consecutive_failures >= 3` is the hard-alert condition: 56 of 184 tickers
    /// silently carrying no k is the failure class this exists to make loud.
    #[serde(default)]
    pub calibration_status: BTreeMap<String, TickerCalStatus>,
    /// Outcome of the most recent `nxr-calibrate` invocation. Survives the
    /// `ttlSecondsAfterFinished` Job reaper, which is why a job that had not
    /// completed for cycles was invisible.
    #[serde(default)]
    pub last_run: Option<CalibrateRun>,
    /// Perp listing pass (`nxr-weights`, `cexs.storage.perp_legs` venues): base asset -> one row per
    /// listed USDT-margined perpetual. FACTS only; eligibility and the legs are core's
    /// (`PerpLegsYml::eligible`). Optional: absent = no perp pass ran, older cores ignore it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub perp_markets: BTreeMap<String, Vec<PerpMarket>>,
    /// Robust per-pool in-band depth, USD, keyed like `pool_volumes`
    /// (`chain:dex:locator`). Published by `nxr-weights` from the 1 h median of the
    /// poller/obs reads; omitted when empty so blend 0 stays byte-identical.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pool_depth_usd: BTreeMap<String, f64>,
    /// Depth-split blend in `[0,1]`: 0 = main's volume-capped pool weights.
    /// Omitted at 0 so the signed payload is byte-identical to pre-v2.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub pool_depth_blend: f64,
}

/// `skip_serializing_if` helper: the field is absent at blend 0.
fn is_zero(v: &f64) -> bool {
    *v == 0.0
}

/// One perpetual a perp venue lists, as the listing pass read it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PerpMarket {
    /// Venue name (`cexs.exchanges` key, e.g. the perp venue's own entry).
    pub provider: String,
    /// Canonical spot spelling `BASE/QUOTE`; the leg's id is `<pair>:PERP`.
    pub pair: String,
    /// 24 h quote turnover, USD.
    pub vol_usd: f64,
    /// Open interest, USD. `None` = not read (never eligible).
    #[serde(default)]
    pub oi_usd: Option<f64>,
    /// Listing time, unix seconds. `None` = unknown (never eligible).
    #[serde(default)]
    pub listed_at: Option<u64>,
    /// Top-of-book spread at the read, bps.
    #[serde(default)]
    pub spread_bps: Option<f64>,
    /// Funding period, hours. `None` = unknown (the learner freezes around every hour).
    #[serde(default)]
    pub funding_interval_h: Option<f64>,
    /// Next funding print, unix ms (the phase of the period).
    #[serde(default)]
    pub next_funding_ms: Option<i64>,
}

impl PerpMarket {
    /// The state-only id's symbol: `<pair>:PERP`.
    pub fn leg_symbol(&self) -> String {
        format!("{}:PERP", self.pair)
    }

    /// The base asset of `pair`.
    pub fn base(&self) -> &str {
        self.pair.split_once('/').map_or(self.pair.as_str(), |(b, _)| b)
    }
}

impl WeightsFile {
    /// Median surveyed 24 h volume of `asset`'s spot markets (the unit of a perp's base weight).
    pub fn spot_median_usd(&self, asset: &str) -> Option<f64> {
        let v: Vec<f64> = self
            .asset_markets
            .iter()
            .filter(|(a, _)| a.eq_ignore_ascii_case(asset))
            .flat_map(|(_, m)| m.iter().map(|m| m.volume_usd))
            .filter(|v| v.is_finite() && *v > 0.0)
            .collect();
        (!v.is_empty()).then(|| crate::stats::median(&v))
    }

    /// `<pair>:PERP` of every row `cfg` admits at `now_s`, deduplicated and sorted: the forwarder's
    /// generated perp entries. Empty with the flag off.
    pub fn perp_leg_symbols(&self, cfg: &crate::pipeline_config::PerpLegsYml, now_s: u64) -> Vec<String> {
        if !cfg.active() {
            return Vec::new();
        }
        let mut out: Vec<String> = self
            .perp_markets
            .iter()
            .flat_map(|(a, rows)| {
                let med = self.spot_median_usd(a);
                rows.iter().filter(move |r| cfg.eligible(r, med, now_s)).map(PerpMarket::leg_symbol)
            })
            .collect();
        out.sort();
        out.dedup();
        out
    }
}

/// Per-ticker calibration health (unix seconds).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TickerCalStatus {
    #[serde(default)]
    pub last_attempt: Option<u64>,
    #[serde(default)]
    pub last_success: Option<u64>,
    /// Consecutive FAILED outcomes. Reset to 0 on success. Deliberately excludes
    /// `Skipped`: a pegged stable that cannot reach its target bars/day even at
    /// K_FLOOR is skipped *structurally* and forever, so counting skips here would
    /// leave the `>= 3` alert permanently red on assets for which renko is simply
    /// not offered — alert fatigue instead of signal. Skips are recorded in
    /// `last_skip_reason` and surfaced as coverage, not as failure.
    #[serde(default)]
    pub consecutive_failures: u32,
    /// Reason string from the last FAILED outcome. `None` after a success.
    #[serde(default)]
    pub last_error: Option<String>,
    /// Reason from the last `Skipped` outcome (structural: no shards, window too
    /// short, target unreachable at K_FLOOR). Not an error.
    #[serde(default)]
    pub last_skip_reason: Option<String>,
}

/// One `nxr-calibrate` invocation's outcome.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CalibrateRun {
    pub run_id: String,
    pub started_at: u64,
    /// `None` while running — a `None` here on a stamp older than one cycle is
    /// itself the signal that the run was killed before it could finish.
    #[serde(default)]
    pub finished_at: Option<u64>,
    #[serde(default)]
    pub tickers_total: usize,
    #[serde(default)]
    pub tickers_attempted: usize,
    #[serde(default)]
    pub tickers_succeeded: usize,
    /// `completed` | `partial` (killed/aborted). Drives
    /// `nxr_calibrate_coverage_ratio` and the promote decision.
    #[serde(default)]
    pub exit_reason: String,
    /// Trailing window actually used (`--window-days` override or the YAML
    /// `calibration.rolling_window_days`). Recorded because k is only
    /// comparable across runs at equal window.
    #[serde(default)]
    pub window_days: Option<u32>,
    /// Synth ids dropped before the synth pass (no `.s10` shards). Exported as
    /// `nxr_calibrate_synth_prefiltered`.
    #[serde(default)]
    pub synth_prefiltered: usize,
}

/// One market an asset trades in, ranked by 24h USD volume.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AssetMarket {
    /// cmc_slug: joins the `exchanges` map to a mitch_id.
    pub exchange: String,
    pub pair: String,
    /// The OTHER asset of `pair`.
    pub counter: String,
    /// True when the asset is the QUOTE side of `pair`.
    pub inverted: bool,
    pub volume_usd: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExchangeMeta {
    pub mitch_id: u16,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub weight: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The v2 keys parse on an image without them (no `deny_unknown_fields`) and are
    /// omitted when empty/zero, so blend 0 is byte-identical to pre-v2.
    #[test]
    fn parses_new_keys_and_omits_them_at_zero() {
        let body = r#"{
            "generated_at": "2026-12-01T00:00:00Z",
            "pool_depth_usd": {"monad:uniswap-v4:0xabc": 1760000.0},
            "pool_depth_blend": 0.25,
            "some_future_key": 1
        }"#;
        let w: WeightsFile = serde_json::from_str(body).expect("new + unknown keys must parse");
        assert_eq!(w.pool_depth_usd.get("monad:uniswap-v4:0xabc"), Some(&1_760_000.0));
        assert_eq!(w.pool_depth_blend, 0.25);
        let out = serde_json::to_string(&w).unwrap();
        assert!(out.contains("pool_depth_usd") && out.contains("pool_depth_blend"));
        let zero = WeightsFile::default();
        let out = serde_json::to_string(&zero).unwrap();
        assert!(!out.contains("pool_depth_usd"), "empty map omitted: {out}");
        assert!(!out.contains("pool_depth_blend"), "zero blend omitted: {out}");
    }
}
