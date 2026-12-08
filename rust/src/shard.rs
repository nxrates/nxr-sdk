//! Unified daily-shard storage layer (single source of truth).
//!
//! Replaces the duplicated shard I/O that previously lived in
//! `series-factory/src/sharding.rs`, the inline flat writer in
//! `core/src/aggregator.rs`, and the ad-hoc readers in the API and the
//! `*_from_idx` tools. Both live (aggregator) and historical (series-factory)
//! data now use the *same* on-disk format:
//!
//! ```text
//! <data>/indexes/<MITCH_ID>/<YYYY-MM-DD>.idx     56B IndexRecord, ts-ascending
//! <data>/indexes/<MITCH_ID>/manifest.json
//! <data>/bars/<MITCH_ID>/<YYYY-MM-DD>.s10         96B Bar (Kline)
//! <data>/bars/<MITCH_ID>/<YYYY-MM-DD>.renko       96B Bar (Renko)
//! <data>/bars/<MITCH_ID>/manifest.json
//! ```
//!
//! `<MITCH_ID>` is the decimal `u64` ticker id. Keying by id (not `BASE-QUOTE`)
//! removes the reverse-lookup ambiguity (spot vs futures vs options share a
//! plaintext pair but differ in `ticker_id`).
//!
//! ## Delta-only append
//!
//! [`IdxShardWriter`] only appends a record when the composite quote actually
//! moved (`bid != last.bid || ask != last.ask`), with two exceptions:
//! - the first record of each UTC day is always written (so every shard is
//!   self-contained and the day boundary is unambiguous), and
//! - a liveness *sentinel* is written every [`SENTINEL_INTERVAL_MS`] while the
//!   quote is unchanged, flagged via [`FLAG_HEARTBEAT_SENTINEL`] in
//!   `Index.flags`. This lets a gap-detection audit distinguish a *quiet*
//!   market (sentinels present) from a *producer outage* (no sentinels).

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use bytemuck::Pod;
use chrono::NaiveDate;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::warn;

use crate::ipc::append_log::AppendLog;
use crate::ipc::record::IndexRecord;

/// `Index.flags` bit 0: this record is a liveness sentinel, not a real quote
/// change. Written every [`SENTINEL_INTERVAL_MS`] while the quote is unchanged.
pub const FLAG_HEARTBEAT_SENTINEL: u8 = 0b0000_0001;

/// `Index.flags` bit 1: this record was produced by an offline backfill /
/// historical replay (merge-idx, migrate_to_sharded, ticks-to-idx), not by the
/// live aggregator. Lets a consumer tag synthetic vs real-time records when
/// joining backfill+live, and lets the audit understand why a "future ts"
/// guard might legitimately have to skip a backfilled record (R1 H12).
pub const FLAG_HISTORICAL_BACKFILL: u8 = 0b0000_0010;

/// `Bar.flags` bit 2: this renko brick is a synthetic continuation of a
/// multi-brick tick (i.e. one source tick crossed N >= 2 brick boundaries
/// and bricks 2..N were minted to maintain price-grid continuity). The
/// first brick of the sequence carries the full microstructure (tick_count,
/// realized_var, drift, …); synthetic bricks have `tick_count = 0` and zero
/// microstructure. Consumers training on tick-rate / OFI / spread should
/// filter `(flags & FLAG_RENKO_SYNTHETIC_BRICK) == 0`. Geometry-only
/// consumers can ignore the flag. Set by `nxr_sdk::renko::RenkoGenerator`.
pub const FLAG_RENKO_SYNTHETIC_BRICK: u8 = 0b0000_0100;

/// `Index.flags` bit 2 (INDEX flag space, FORWARDER -> CORE WIRE ONLY): this
/// provider frame re-affirms an unchanged quote the forwarder proved live
/// (venue sequence advanced, size moved, or venue-wide activity), rather than
/// carrying a new price. The core stamps it as a confirmation like any frame;
/// the bit lives only in provider state and never reaches a composite, `.idx`
/// or the bars (composites build their own flags). Bit 2 is
/// `FLAG_RENKO_SYNTHETIC_BRICK` in the *Bar* space, which never sees it.
pub const FLAG_REAFFIRM: u8 = 0b0000_0100;

/// `Index.flags` bit 4 (INDEX flag space, FORWARDER -> CORE WIRE ONLY, always
/// sent WITH [`FLAG_REAFFIRM`]): the forwarder re-sent the last quote WITHOUT a
/// venue frame, because the socket is alive but the book went quiet (venues push
/// on change). It refreshes the leg's liveness only; `ProviderEntry::last_update`
/// stays the last real frame, so every age reader sees the true age and the leg's
/// weight decays over its carry horizon (`tdwap` module header, **Carried legs**).
/// Like `FLAG_REAFFIRM` it lives only in provider state and never reaches a
/// composite, where bit 4 is [`FLAG_IDX_HEALED`].
pub const FLAG_CARRY: u8 = 0b0001_0000;

/// MITCH HEADER flag bit 7 (the header's flag space, distinct from `Index.flags`): the
/// header's 4 reserved bytes carry BOTH the forwarder send stamp (low 16 bits, epoch ms)
/// and the VENUE event lag (`quote_ms - venue_ms`, i16 ms, high 16 bits). Absolute time
/// stays in the header timestamp, which IS the forwarder quote time, so the frame is still
/// exactly 56 bytes: an old seat ignores the bit and parses the frame unchanged (it reads
/// the reserved word as a whole and merely mis-reports the hop-3 metric), and an old
/// forwarder leaves the bit clear, which a new seat reads as "no venue stamp".
pub const FLAG_VENUE_STAMP: u8 = 0b1000_0000;

/// Pack the venue event stamp into the header's reserved bytes (see [`FLAG_VENUE_STAMP`]).
/// The lag is clamped to i16 ms; a frame older than that is already past every age gate.
pub fn venue_stamp(now_ms: u64, quote_ms: u64, venue_ms: i64) -> [u8; 4] {
    let send = (now_ms as u16).max(1);
    let lag = (quote_ms as i64 - venue_ms).clamp(i16::MIN as i64, i16::MAX as i64) as i16;
    let mut b = [0u8; 4];
    b[..2].copy_from_slice(&send.to_le_bytes());
    b[2..].copy_from_slice(&lag.to_le_bytes());
    b
}

/// Venue event time of a frame, when its header carries [`FLAG_VENUE_STAMP`].
pub fn venue_ms(header_flags: u8, reserved: [u8; 4], quote_ms: i64) -> Option<i64> {
    (header_flags & FLAG_VENUE_STAMP != 0)
        .then(|| quote_ms - i64::from(i16::from_le_bytes([reserved[2], reserved[3]])))
}

/// Hop-3 delta (receiver minus forwarder send) for either stamp form. Venue-stamped frames
/// carry a 16-bit send counter (wraps at 65.5 s, far past any admissible frame age); legacy
/// frames the 32-bit one.
pub fn send_core_delta_hdr(header_flags: u8, reserved: [u8; 4], now_ms: u64) -> Option<i64> {
    if header_flags & FLAG_VENUE_STAMP != 0 {
        let send = u16::from_le_bytes([reserved[0], reserved[1]]);
        return (send != 0).then(|| i64::from((now_ms as u16).wrapping_sub(send) as i16));
    }
    send_core_delta_legacy(reserved, now_ms)
}

/// Legacy 32-bit stamp delta; `[0; 4]` = no stamp.
pub fn send_core_delta_legacy(reserved: [u8; 4], now_ms: u64) -> Option<i64> {
    if reserved == [0; 4] {
        return None;
    }
    Some(i64::from((now_ms as u32).wrapping_sub(u32::from_le_bytes(reserved)) as i32))
}

/// `Index.flags` bit 3: LEGACY (pre-2026-07-25 cutover) — this INDEX record's
/// `confidence` byte (Index body offset 36) carries a continuous freshness
/// FRACTION (`f = byte / 255 ∈ [0,1]`, ~1 when all providers fresh) rather than
/// the legacy integer active-provider count.
///
/// ⚠ NO LIVE WRITER SETS THIS ANY MORE. The TDWAP writer
/// (`nxr_sdk::tdwap::compute_vwap_at`) now emits the packed active-count byte
/// and sets [`FLAG_CONF_ACTIVE`] instead, because the fraction is ANTI-correlated
/// with breadth and a floor on it could not catch its own headline case (every
/// leg stale-but-not-corpse). This bit remains normative for HISTORICAL and
/// replay records and must keep being decoded as a fraction.
///
/// ⚠ This is the INDEX-record flag space (bits 0/1 = heartbeat/backfill).
/// Bit 2 is taken by `FLAG_RENKO_SYNTHETIC_BRICK` in the *Bar* flag space,
/// which shares this module. To avoid any cross-space confusion this uses
/// bit 3 — free in BOTH the INDEX and the Bar flag spaces.
pub const FLAG_CONF_FRESHNESS: u8 = 0b0000_1000;

/// `Index.flags` bit 6 (INDEX FLAG SPACE ONLY): this INDEX record's `confidence`
/// byte carries the PACKED ACTIVE-PROVIDER measurement written by
/// `nxr_sdk::tdwap::compute_vwap_at`:
///
/// - bits 0..6 (`& 0x7F`) = `active_count` — live, observed legs
///   (`tdwap::freshness > 0`, not injected), saturated at 64.
/// - bit 7 (`& 0x80`) = `fresh_weight_ok` — those legs' final share of the
///   mark `>= FRESH_WEIGHT_SHARE_FLOOR`.
///
/// Pack/unpack live in `mitch::index` (`conf_pack_active`, `conf_active_count`,
/// `conf_fresh_weight_ok`) — the single source of truth for the encoding.
///
/// THREE-STATE DECODE of `confidence` (readers MUST branch in this order):
/// 1. `FLAG_CONF_ACTIVE` set    → packed active-count + fresh-weight bit (above).
/// 2. `FLAG_CONF_FRESHNESS` set → legacy freshness fraction `byte / 255`
///    (historical records written before the cutover, and replay of them).
/// 3. neither                   → legacy active-provider COUNT (raw integer).
///    This is what `series-factory::resample_idx` deliberately leaves on healed /
///    resampled rows: it cannot recompute decay state, so it never fabricates a
///    marker. Consumers MUST treat this state as "no liveness metadata" and, on a
///    money path, fail CLOSED.
///
/// ⚠ NUMERIC COLLISION, BY CONSTRUCTION SAFE: 0x40 is also
/// [`FLAG_S10_FLAT_FILL`] in the *Bar* flag space. That is safe only because
/// `Index.flags` is NEVER copied into `Bar.flags`: `bar_builder.rs` only ORs
/// `FLAG_S10_FLAT_FILL` onto a bar it constructs itself (`bar_builder.rs:284`),
/// and `core/src/bars_s10.rs` / `core/src/bars_renko.rs` only ever READ index
/// flags (`FLAG_HEARTBEAT_SENTINEL` tests at `bars_s10.rs:243`,
/// `bars_renko.rs:440`) while writing their own bar flags from scratch
/// (`bars_s10.rs:578` writes `flags: 0`). Verified 2026-07-25. If any bar
/// producer ever starts propagating index flags, this bit MUST move first.
///
/// ⚠ Bit 7 is available for `fresh_weight_ok` ONLY because
/// `core::aggregator::MAX_ACCEPTED_PROVIDERS = 64` bounds the count at 64 (7
/// bits). Raising that constant above 127 collides with the fresh-weight bit and
/// silently corrupts both fields — re-encode before touching it.
pub const FLAG_CONF_ACTIVE: u8 = 0b0100_0000;

/// Liveness of an `Index` as a bps fraction, decoded per the THREE-STATE rule
/// above. The `/255` rescale is valid ONLY for [`FLAG_CONF_FRESHNESS`]: applied
/// to a [`FLAG_CONF_ACTIVE`] byte it reads the packed pair (e.g. 138 = 10 legs,
/// weight-ok) as "5411 bps of freshness", a number with no meaning. Under the
/// ACTIVE encoding the only fraction the byte carries is the fresh-weight
/// verdict, so that is what is reported; the COUNT is not a fraction and is read
/// via `mitch::index::conf_active_count`, never through here.
///
/// State 3 (no marker) certifies no liveness at all and reports 0.
#[inline]
pub fn conf_bps(confidence: u8, flags: u8) -> u16 {
    if flags & FLAG_CONF_ACTIVE != 0 {
        if mitch::index::conf_fresh_weight_ok(confidence) {
            10_000
        } else {
            0
        }
    } else if flags & FLAG_CONF_FRESHNESS != 0 {
        (u32::from(confidence) * 10_000 / 255) as u16
    } else {
        0
    }
}

/// Minimum FINAL share of the mark held by live, observed legs
/// (`compute_vwap_at` bit 7): the weight-aware companion of `active_count`,
/// which alone would pass 2 ticking legs carrying 1% of the mark.
///
/// 0.20 = two of ten equal legs: past `stale` a silent leg keeps only its
/// decaying kernel share and never the cap's excess, so two confirming legs
/// clear 0.20 from the crossing on, one does not
/// (`tdwap::tests::fresh_weight_floor_is_two_of_ten`). On final shares the
/// value does not dilute with breadth: a healthy book sits near 1.0.
///
/// Not refit on a leg replay: per-leg frames are not persisted (`/data/ticks`
/// is empty) and the 2026-09-06..10 replay tape carries <= 3 distinct sources
/// per pair, too few for a share distribution. The value is the doctrine's.
pub const FRESH_WEIGHT_SHARE_FLOOR: f64 = 0.20;

/// `Index.flags` bit 4: this INDEX record was rewritten by the offline
/// `heal-idx` pass (`series-factory::idx_heal`) — sorted, optionally
/// 50→100 ms bin-merged, and re-routed to its ts-correct UTC day-shard —
/// rather than written live by the aggregator. Distinct from
/// [`FLAG_RENKO_SYNTHETIC_BRICK`] (0x04, *Bar* flag space): heal previously
/// reused 0x04, which collided with the synthetic-brick bit and caused
/// healed INDEX rows to be misclassified as synthetic renko bricks by the
/// synthetic-brick exclusion in calibration/vol. Bit 4 is free in BOTH the
/// INDEX and the Bar flag spaces (0x01/0x02/0x04/0x08 taken).
pub const FLAG_IDX_HEALED: u8 = 0b0001_0000;

/// Bit 5 (free in BOTH the INDEX and Bar flag spaces): NO REAL ORDER BOOK
/// backs this record's bid/ask.
///
/// Operator ruling 2026-07-04: executed trades are the only truth; order
/// books are spoofable and partial — and NOTHING may fabricate a synthetic
/// book (the retired `infer_tick` ±0.5bp fabrication poisoned 23 months of
/// avg_spread_bps). Trade-derived records set `bid == ask == trade_px` and
/// carry this flag; bar builders MUST exclude flagged ticks from spread
/// sampling (a bar with zero book samples publishes `avg_spread_bps = NaN`
/// and sets this bit in the Bar flag space). Absence is flagged, never faked.
pub const FLAG_NO_BOOK: u8 = 0b0010_0000;

/// Bit 6 (Bar flag space): this s10 bar is a GAP-FILL FLAT BAR — emitted by
/// the producer when a 10 s bucket received ZERO ingested composite changes
/// (OHLC pinned to the previous close, tick_count == 0). One bit converts
/// the "gapless" contract from unfalsifiable to testable and lets consumers
/// distinguish quiet-market fill from real bars: render as doji/continuation,
/// never drop the candle (dropping is what produced the 2026-07-07 staircase
/// charts). Set by `bar_builder::flat_bar`; certifiers exempt flagged bars
/// from microstructure gates. (Independent DQ audit GATE-3, 2026-07-07.)
pub const FLAG_S10_FLAT_FILL: u8 = 0b0100_0000;

/// Bit 7: this record is a COMPOSED cross — derived on read from its legs,
/// never ingested. Informational provenance ONLY: a consumer that ignores it
/// still behaves correctly, because the record shape is identical either way.
///
/// On a `Bar` (`synth::compose::compose_cross_s10`): O/H/L/C are exact endpoints
/// / conservative-corner range; the path-dependent HF fields (realized_var,
/// bipower_var, drift, vol_imbalance, max_abs_return) are ZERO and MUST NOT be
/// read as measured. Certifiers exempt composed bars from microstructure gates,
/// same as flat-fill.
///
/// On an `Index` (`synth::cross::Route::compose`): bid/ask/mid are the signed
/// leg product; `ci` is the legs' relative error in quadrature and `confidence`
/// is repacked to the WEAKEST leg, so both are real and `FLAG_CONF_ACTIVE` is
/// set alongside this bit. A composed `ci` of 0 means the legs published no
/// interval, never certainty. The record's age is the OLDEST leg observation.
pub const FLAG_COMPOSED: u8 = 0b1000_0000;

/// Cadence at which the delta-gate writes a liveness sentinel while the quote
/// is unchanged. 60s bounds the "is this a gap or just quiet?" ambiguity.
pub const SENTINEL_INTERVAL_MS: i64 = 60_000;

/// Milliseconds per UTC day. Shared by all retention / cutoff math.
pub const MS_PER_DAY: i64 = 86_400_000;

/// Milliseconds per hour. Shared time constant.
pub const MS_PER_HOUR: i64 = 3_600_000;

/// Milliseconds per minute. Shared time constant (1-min calibration buckets).
pub const MS_PER_MIN: i64 = 60_000;

/// Seconds per UTC day. Shared time constant.
pub const SECS_PER_DAY: u64 = 86_400;

/// Milliseconds per 30-minute bucket (offline Parkinson HLC + sigma window).
pub const MS_PER_30MIN: i64 = 1_800_000;

/// S10 bar window in milliseconds (the canonical s10 cadence). Shared by the
/// live s10 producer, the synth s10 producer, and the offline backfill so a
/// single edit changes them all.
pub const BAR_MS_S10: i64 = 10_000;

/// Shard-rotation stagger for s10 producers: feed the writer `ts - SHIFT` so
/// the daily rollover fsync lands at 00:00:02 UTC, off the idx 00:00:00 hot
/// path. Single source of truth.
pub const ROLLOVER_SHIFT_MS_S10: i64 = 2_000;

/// Shard-rotation stagger for renko producers: feed the writer `ts - SHIFT`
/// so the daily rollover fsync lands at 00:00:04 UTC, off both idx
/// (00:00:00) and s10 (00:00:02). Single source of truth.
pub const ROLLOVER_SHIFT_MS_RENKO: i64 = 4_000;

/// Canonical timeframe ladder in seconds — server-enforced whitelist for
/// `/v1/ohlc` and `/v1/synth/ohlc`, single source of truth for the BTR TF
/// ladder. Was hardcoded `TF_WHITELIST_S` at `core/src/server/rest.rs:31`
/// (phase 59.R3.C3.O2, 2026-05-30).
pub const CANONICAL_TFS_S: &[u32] = &[
    10, 20, 30, 60, 120, 300, 600, 900, 1800,
    3600, 7200, 14400, 28800, 43200, 86400, 259200,
];

// ─────────────────────────────────────────────────────────────────────────
// Date / path math
// ─────────────────────────────────────────────────────────────────────────

/// UTC date for an epoch-ms timestamp — the shard bucket key for ∀ artifacts.
#[inline]
pub fn ts_ms_to_utc_date(ts_ms: i64) -> NaiveDate {
    let secs = ts_ms.div_euclid(1000);
    chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0)
        .unwrap_or_else(|| chrono::DateTime::<chrono::Utc>::from_timestamp(0, 0).unwrap())
        .date_naive()
}

/// Format `YYYY-MM-DD` (spec-canonical shard filename stem).
#[inline]
pub fn date_stem(d: NaiveDate) -> String {
    d.format("%Y-%m-%d").to_string()
}

/// UTC midnight (start-of-day) epoch-ms for a `NaiveDate`. Single source of
/// truth for the day-bucket alignment used across the series-factory bins
/// (mtf_sweep, renko_trailing_from_idx, synth_backfill_from_idx,
/// synth_sigma_benchmark). Was 4× verbatim local duplicates (phase
/// 59.R3.C5.C1, 2026-05-30).
#[inline]
pub fn day_start_ms(d: NaiveDate) -> i64 {
    use chrono::{NaiveDateTime, NaiveTime, TimeZone, Utc};
    let ndt = NaiveDateTime::new(d, NaiveTime::from_hms_opt(0, 0, 0).unwrap());
    Utc.from_utc_datetime(&ndt).timestamp_millis()
}

/// Parse a UTC date in `YYYY-MM-DD` format. Single source of truth for the
/// 5+ duplicate `parse_date` copies that previously lived in the offline bins.
#[inline]
pub fn parse_utc_date(s: &str) -> anyhow::Result<NaiveDate> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .with_context(|| format!("parse date `{}`", s))
}

/// Parse a UTC date in `YYYY-MM-DD` format OR the literal "today" (current
/// UTC date). Thin wrapper around [`parse_utc_date`] for binaries that accept
/// a `today` alias on the CLI (e.g. `backfill_all`).
#[inline]
pub fn parse_utc_date_or_today(s: &str) -> anyhow::Result<NaiveDate> {
    if s.eq_ignore_ascii_case("today") {
        return Ok(chrono::Utc::now().date_naive());
    }
    parse_utc_date(s)
}

/// Current UTC calendar date. Single source of truth for the "today" boundary
/// the offline rewrite tools use to skip the LIVE-OPEN shard.
///
/// ⚠ LIVE-SHARD SAFETY (data-corruption guard): the current UTC day's `.idx`
/// shard is the file the live aggregator (`IdxShardWriter`) currently holds
/// open in append mode. Any tool that atomically replaces a shard in place
/// (`rename <date>.idx → <date>.idx.bak`, then `<date>.new → <date>.idx`) MUST
/// NOT touch today's shard: the live writer's open fd follows the ORIGINAL
/// inode — now named `.idx.bak` — so it keeps appending live ticks to the
/// `.bak` file while readers/API see the frozen, resampled `.idx`. Confirmed
/// prod incident 2026-06-10 (BTC/ETH/BNB/SOL/USDC-USDT served ~16h-stale idx,
/// live data hidden in `.bak`). Compare a shard's date against this and SKIP
/// when equal. Only closed past-day shards (`shard_date < today_utc()`) are
/// safe to rewrite offline.
#[inline]
pub fn today_utc() -> NaiveDate {
    chrono::Utc::now().date_naive()
}

/// Inclusive set of UTC dates in `[from, to]` (ascending). Single source of
/// truth for the duplicate `day_range` copies in the offline bins.
pub fn day_range_inclusive(from: NaiveDate, to: NaiveDate) -> Vec<NaiveDate> {
    let mut out = Vec::new();
    let mut d = from;
    while d <= to {
        out.push(d);
        d = match d.succ_opt() {
            Some(n) => n,
            None => break,
        };
    }
    out
}

/// Per-ticker indexes directory, keyed by MITCH id: `<data>/indexes/<id>`.
///
/// HIDDEN CAT-2 series-share: wraps (WBTC, cbBTC, EURC, …) are mapped through
/// `series_canonical_ticker_id` so their idx data lands in / reads from the
/// UNDERLYING's directory while their exposed wire id stays distinct. Idempotent
/// for all non-CAT-2 ids. This is the SINGLE tightest chokepoint for idx shard
/// location (used by both writer-open and readers).
pub fn idx_dir(data_root: &Path, ticker_id: u64) -> PathBuf {
    let id = crate::series_alias::series_canonical_ticker_id(ticker_id);
    data_root.join("indexes").join(id.to_string())
}

/// Advisory lock-file path for a ticker's currently-open writer (R1 H9).
/// One per `idx_dir` — the live aggregator holds an exclusive flock here so
/// offline tools (`migrate_to_sharded`, `ticks_to_idx`) can detect contention
/// and skip the target ticker instead of producing torn writes.
pub(crate) fn writer_lock_path(ticker_dir: &Path) -> PathBuf {
    ticker_dir.join(".writer.lock")
}

/// Try to acquire an exclusive, non-blocking advisory lock on the per-ticker
/// writer-lock file. Returns the locked `File` handle (caller must hold it for
/// the writer's lifetime — `drop` releases the flock).
///
/// On lock contention, returns an error explicitly naming the path so callers
/// can surface "today's shard held by another writer (live aggregator likely)".
pub(crate) fn try_acquire_writer_lock(ticker_dir: &Path) -> Result<fs::File> {
    fs::create_dir_all(ticker_dir)
        .with_context(|| format!("create_dir_all {}", ticker_dir.display()))?;
    let lock_path = writer_lock_path(ticker_dir);
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("open writer-lock {}", lock_path.display()))?;
    file.try_lock_exclusive().map_err(|e| {
        anyhow::anyhow!(
            "writer-lock {} held by another writer (live aggregator likely): {}",
            lock_path.display(),
            e
        )
    })?;
    Ok(file)
}

/// Acquire exclusive `.writer.lock` for offline repair (`heal-idx`). While
/// held, the live aggregator cannot open `IdxShardWriter` for this ticker.
pub fn acquire_idx_writer_lock(ticker_dir: &Path) -> Result<fs::File> {
    try_acquire_writer_lock(ticker_dir)
}

/// Per-ticker bars directory, keyed by MITCH id: `<data>/bars/<id>`.
///
/// HIDDEN CAT-2 series-share: see [`idx_dir`]. A wrap shares its underlying's
/// bars (kline + renko) directory via `series_canonical_ticker_id`.
pub fn bars_dir(data_root: &Path, ticker_id: u64) -> PathBuf {
    let id = crate::series_alias::series_canonical_ticker_id(ticker_id);
    data_root.join("bars").join(id.to_string())
}

/// Shard file path for `(ticker_dir, date, ext)` — ext in {`idx`,`s10`,`renko`}.
pub fn shard_path(ticker_dir: &Path, date: NaiveDate, ext: &str) -> PathBuf {
    ticker_dir.join(format!("{}.{}", date_stem(date), ext))
}

/// Per-ticker volatility (`.vol`) directory, keyed by MITCH id: `<data>/vol`.
/// Files are id-keyed (`<id>.vol`) so the LIVE renko producer can prime its
/// in-process Parkinson ring from the same EMA-smoothed σ bins the offline
/// backfill wrote — the seam-glue path. Mirrors `idx_dir` / `bars_dir`.
pub fn vol_dir(data_root: &Path) -> PathBuf {
    data_root.join("vol")
}

/// Id-keyed persistent `.vol` path: `<data>/vol/<id>.vol`. The offline
/// backfill writes this and the live producer primes from it.
pub fn vol_path_for_id(data_root: &Path, ticker_id: u64) -> PathBuf {
    vol_dir(data_root).join(format!("{}.vol", ticker_id))
}

/// The sealed daily shard trees, as `(subdir, extension)`. `indexes` holds 56 B
/// [`IndexRecord`]; `bars` holds 96 B `Bar` under TWO extensions in ONE
/// directory. The rolling `.vol` is deliberately absent: it has no date, so it
/// cannot be swept, moved or archived per day. Use [`ticker_artifacts`] to see
/// everything, this table only when a per-day cutoff is the whole point.
pub const DAILY_TREES: [(&str, &str); 3] =
    [("indexes", "idx"), ("bars", "s10"), ("bars", "renko")];

/// One on-disk artefact owned by a ticker id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TickerArtifact {
    /// Subdirectory under `data_root`: `indexes`, `bars`, or `vol`.
    pub tree: &'static str,
    /// File extension: `idx`, `s10`, `renko`, or `vol`.
    pub ext: &'static str,
    /// `None` for the rolling `.vol`, which is one whole-file artefact spanning
    /// all history, replaced by atomic rename and read from its tail.
    pub date: Option<NaiveDate>,
    pub path: PathBuf,
}

/// Every file on disk owned by `ticker_id`: the sealed daily shards of both
/// trees PLUS the rolling `.vol`. The single answer to "what does this ticker
/// own"; migration, retention and archival call this and nothing else. A tool
/// that walks `{indexes,bars}` by hand silently drops `.vol`, which is exactly
/// how the phantom-id migration left every sigma prime pointing at a dead id.
///
/// Ids are RAW here, without the `series_alias` wrap mapping [`idx_dir`] and
/// [`bars_dir`] apply: a wrap owns no bytes of its own, and resolving it would
/// hand a caller the underlying's files to move or delete.
pub fn ticker_artifacts(data_root: &Path, ticker_id: u64) -> Result<Vec<TickerArtifact>> {
    let mut out = Vec::new();
    for (tree, ext) in DAILY_TREES {
        let dir = data_root.join(tree).join(ticker_id.to_string());
        for (date, path) in list_shards(&dir, ext)? {
            out.push(TickerArtifact {
                tree,
                ext,
                date: Some(date),
                path,
            });
        }
    }
    let vol = vol_path_for_id(data_root, ticker_id);
    if vol.is_file() {
        out.push(TickerArtifact {
            tree: "vol",
            ext: "vol",
            date: None,
            path: vol,
        });
    }
    Ok(out)
}

/// Re-key a ticker's rolling `.vol` from `old_id` to `new_id`, the `.vol` half
/// of any id migration. `false` means there was nothing to move. An existing
/// destination is an ERROR, never an overwrite: that would hand one ticker's
/// sigma prime to another.
pub fn rename_vol(data_root: &Path, old_id: u64, new_id: u64) -> Result<bool> {
    let src = vol_path_for_id(data_root, old_id);
    if !src.is_file() {
        return Ok(false);
    }
    let dst = vol_path_for_id(data_root, new_id);
    if dst.exists() {
        anyhow::bail!(
            "{} already exists: refusing to overwrite the sigma prime",
            dst.display()
        );
    }
    fs::create_dir_all(vol_dir(data_root))?;
    fs::rename(&src, &dst)
        .with_context(|| format!("rename {} -> {}", src.display(), dst.display()))?;
    Ok(true)
}

/// Every ticker id holding bytes on disk, across both shard trees and `vol/`.
/// The entry point for a whole-store pass (retention, migration, archival);
/// [`ticker_artifacts`] then enumerates each id.
pub fn stored_ticker_ids(data_root: &Path) -> Result<BTreeSet<u64>> {
    let mut ids = BTreeSet::new();
    for (tree, _) in DAILY_TREES {
        let dir = data_root.join(tree);
        if !dir.is_dir() {
            continue;
        }
        for e in fs::read_dir(&dir).with_context(|| format!("read_dir {}", dir.display()))? {
            let p = e?.path();
            if p.is_dir()
                && let Some(id) = p.file_name().and_then(|n| n.to_str()?.parse().ok())
            {
                ids.insert(id);
            }
        }
    }
    let vdir = vol_dir(data_root);
    if vdir.is_dir() {
        for e in fs::read_dir(&vdir).with_context(|| format!("read_dir {}", vdir.display()))? {
            let p = e?.path();
            if p.extension().and_then(|x| x.to_str()) == Some("vol")
                && let Some(id) = p.file_stem().and_then(|n| n.to_str()?.parse().ok())
            {
                ids.insert(id);
            }
        }
    }
    Ok(ids)
}

/// Manifest path inside a ticker directory.
pub fn manifest_path(ticker_dir: &Path) -> PathBuf {
    ticker_dir.join("manifest.json")
}

/// List existing daily shards in a ticker dir by extension, sorted by date.
pub fn list_shards(ticker_dir: &Path, ext: &str) -> Result<Vec<(NaiveDate, PathBuf)>> {
    let mut out = Vec::new();
    if !ticker_dir.exists() {
        return Ok(out);
    }
    let suffix = format!(".{}", ext);
    for entry in fs::read_dir(ticker_dir)
        .with_context(|| format!("read_dir {}", ticker_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n,
            None => continue,
        };
        if !name.ends_with(&suffix) {
            continue;
        }
        let stem = &name[..name.len() - suffix.len()];
        if let Ok(d) = NaiveDate::parse_from_str(stem, "%Y-%m-%d") {
            out.push((d, path));
        }
    }
    out.sort_by_key(|(d, _)| *d);
    Ok(out)
}

// ─────────────────────────────────────────────────────────────────────────
// Record timestamp trait (generic shard readers / manifest builders)
// ─────────────────────────────────────────────────────────────────────────

/// A fixed-size Pod record that carries an epoch-ms observation timestamp.
/// Implemented for [`IndexRecord`] (56B) and [`mitch::bar::Bar`] (96B) so the
/// shard reader / manifest builder are generic over both.
pub trait ShardRecord: Pod {
    /// Observation timestamp in epoch milliseconds.
    fn shard_ts_ms(&self) -> i64;
}

impl ShardRecord for IndexRecord {
    #[inline]
    fn shard_ts_ms(&self) -> i64 {
        // Copy the header out of the packed record before calling a method on
        // it (no reference to a packed field).
        let header = self.header;
        crate::mitch::timestamp::to_epoch_ms(header.get_timestamp())
    }
}

impl ShardRecord for crate::mitch::bar::Bar {
    #[inline]
    fn shard_ts_ms(&self) -> i64 {
        self.ts_ms()
    }
}

/// Read a whole shard, healing a torn trailing write: any bytes beyond the last
/// whole `size_of::<T>()` boundary are dropped. Returns the records as a `Vec`.
///
/// Torn writes happen when a process is killed mid-append (the OS guarantees
/// atomicity only up to a page); the trailing partial record is unrecoverable
/// and must be discarded, not parsed.
pub fn read_shard_aligned<T: Pod>(path: &Path) -> Result<Vec<T>> {
    let mut bytes = fs::read(path).with_context(|| format!("read shard {}", path.display()))?;
    let stride = std::mem::size_of::<T>();
    if stride == 0 {
        return Ok(Vec::new());
    }
    // Whole records only: the trailing partial record is discarded, not parsed.
    bytes.truncate(bytes.len() / stride * stride);
    // RECAST in place, no second `Vec<T>` and no memcpy. `try_cast_vec` needs the
    // alignment to match and the capacity to be a whole multiple of the stride;
    // a `Vec<u8>` from `fs::read` has slack capacity and align 1, so tighten the
    // slack and fall back to the old per-record copy when the alignment differs
    // (our record types are `repr(C, packed)`, align 1, so this never fires here).
    if bytes.capacity() % stride != 0 {
        bytes.shrink_to_fit();
    }
    match bytemuck::allocation::try_cast_vec::<u8, T>(bytes) {
        Ok(recs) => Ok(recs),
        Err((_, bytes)) => Ok((0..bytes.len() / stride)
            .map(|i| bytemuck::pod_read_unaligned(&bytes[i * stride..][..stride]))
            .collect()),
    }
}

/// Restart-seeding call sites want the very last record; reads a few extra
/// past it as cheap margin against an off-by-one, not because more are ever
/// consumed.
pub const TAIL_SEED_RECORDS: usize = 4;

/// Read just enough of a shard's TAIL to recover the last whole record
/// (healing a torn trailing write, same as `read_shard_aligned`) without
/// reading the whole file. For callers that only need the final record to
/// seed restart state - `read_shard_aligned` remains correct and in use for
/// callers that genuinely need every record (offline backfill/heal/audit
/// tools).
///
/// Reads at most `tail_records * size_of::<T>()` bytes from the end of the
/// file (the whole file if it's smaller than that - cheap either way at
/// that size). A live shard can be tens of MB; seeking avoids paying that
/// cost just to read the last ~100 bytes.
pub fn read_shard_tail<T: Pod>(path: &Path, tail_records: usize) -> Result<Vec<T>> {
    let stride = std::mem::size_of::<T>();
    if stride == 0 {
        return Ok(Vec::new());
    }
    let mut file = fs::File::open(path).with_context(|| format!("open shard {}", path.display()))?;
    let raw_len = file
        .metadata()
        .with_context(|| format!("stat shard {}", path.display()))?
        .len();
    // Round down to the last whole-record boundary BEFORE picking a seek
    // start: a torn trailing write (crash mid-append) can leave `raw_len`
    // short of a full record, and seeking off the raw length would offset
    // the whole read window by the torn remainder - silently reinterpreting
    // record N's tail + record N+1's head as one bogus record instead of
    // healing past it the way `read_shard_aligned` does.
    let len = (raw_len / stride as u64) * stride as u64;
    let want = (tail_records as u64).saturating_mul(stride as u64);
    let start = len.saturating_sub(want);
    file.seek(SeekFrom::Start(start))
        .with_context(|| format!("seek shard {}", path.display()))?;
    let mut bytes = Vec::with_capacity((raw_len - start) as usize);
    file.read_to_end(&mut bytes)
        .with_context(|| format!("read tail of shard {}", path.display()))?;
    let n = bytes.len() / stride;
    let aligned = &bytes[..n * stride];
    Ok(bytemuck::cast_slice::<u8, T>(aligned).to_vec())
}

/// Buffered streaming reader for any `[T: Pod]` shard file (4096 records per
/// refill). Used by the `*_from_idx` offline tools to avoid materializing whole
/// shards in memory. Returns `Ok(None)` at EOF; errors on misalignment.
///
/// Single source of truth for the previously duplicated `IdxStream` structs in
/// `s10_from_idx`, `renko_from_idx`, and `nxr_calibrate`.
pub struct ShardStream<T: Pod> {
    file: fs::File,
    buf: Vec<u8>,
    pos: usize,
    filled: usize,
    eof: bool,
    _marker: PhantomData<T>,
}

impl<T: Pod> ShardStream<T> {
    /// Open `path` for buffered streaming of `T` records.
    pub fn open(path: &Path) -> Result<Self> {
        let file = fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
        let stride = core::mem::size_of::<T>().max(1);
        Ok(Self {
            file,
            buf: vec![0u8; 4096 * stride],
            pos: 0,
            filled: 0,
            eof: false,
            _marker: PhantomData,
        })
    }

    fn refill(&mut self) -> Result<()> {
        if self.eof {
            return Ok(());
        }
        self.filled = 0;
        self.pos = 0;
        while self.filled < self.buf.len() {
            match self.file.read(&mut self.buf[self.filled..])? {
                0 => {
                    self.eof = true;
                    break;
                }
                n => self.filled += n,
            }
        }
        let stride = core::mem::size_of::<T>();
        if stride > 0 && !self.filled.is_multiple_of(stride) {
            // Heal torn-trailing-write at EOF (mirrors `read_shard_aligned`):
            // the OS guarantees atomicity only up to a page, so an
            // aggregator killed mid-append can leave a partial trailing
            // record. Drop the unrecoverable bytes; do not bail — that
            // would block the whole calibrator + offline-bin fleet on any
            // single shard with a torn tail.
            let aligned = (self.filled / stride) * stride;
            warn!(
                dropped_bytes = self.filled - aligned,
                stride,
                "ShardStream: torn-trailing write at EOF — truncated"
            );
            self.filled = aligned;
        }
        Ok(())
    }

    /// Next record, or `Ok(None)` at EOF.
    #[allow(clippy::should_implement_trait)] // ponytail: fallible `Result<Option<T>>`, not `Iterator`
    pub fn next(&mut self) -> Result<Option<T>> {
        let stride = core::mem::size_of::<T>();
        if stride == 0 {
            return Ok(None);
        }
        if self.pos >= self.filled {
            self.refill()?;
            if self.pos >= self.filled {
                return Ok(None);
            }
        }
        let slice = &self.buf[self.pos..self.pos + stride];
        let rec: T = *bytemuck::from_bytes(slice);
        self.pos += stride;
        Ok(Some(rec))
    }

    /// Next *chunk* of records as a borrowed slice over the currently-buffered
    /// region, or `Ok(None)` at EOF. Avoids the per-record 56B/96B copy that
    /// [`next`](Self::next) does (`*from_bytes`) — the hot offline consumers
    /// (`s10_from_idx`, both `renko_from_idx` passes, `merge_idx` inputs)
    /// iterate the returned slice by reference.
    ///
    /// Yields the same records in the same order as repeated [`next`] calls:
    /// it returns `&buf[pos..filled]` reinterpreted as `&[T]` and advances
    /// `pos` to `filled` so the following call refills. Buffer boundaries are
    /// an implementation detail (4096 records / refill) — callers MUST treat
    /// the chunk size as arbitrary and loop until `None`.
    pub fn next_chunk(&mut self) -> Result<Option<&[T]>> {
        let stride = core::mem::size_of::<T>();
        if stride == 0 {
            return Ok(None);
        }
        if self.pos >= self.filled {
            self.refill()?;
            if self.pos >= self.filled {
                return Ok(None);
            }
        }
        // `refill` heals any torn tail so `[pos..filled]` is always a whole
        // multiple of `stride`. T is `repr(C, packed)` (align 1) for our record
        // types, so `cast_slice` never trips the alignment check.
        let slice: &[T] = bytemuck::cast_slice(&self.buf[self.pos..self.filled]);
        self.pos = self.filled;
        Ok(Some(slice))
    }
}

// ─────────────────────────────────────────────────────────────────────────
// Manifest
// ─────────────────────────────────────────────────────────────────────────

/// Per-shard manifest entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShardEntry {
    pub date: String,
    pub first_ts: i64,
    pub last_ts: i64,
    pub n_records: u64,
    pub size_bytes: u64,
    pub sha256: String,
}

/// Per-ticker shard inventory + integrity hashes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub ticker: String,
    #[serde(default)]
    pub ticker_id: u64,
    #[serde(default)]
    pub kind: String, // "idx" | "s10" | "renko"
    pub shards: Vec<ShardEntry>,
    pub first_ts: i64,
    pub last_ts: i64,
    pub last_updated: i64,
    pub schema_version: u32,
    /// Renko build-time calibration provenance: the `k` (renko multiplier) the
    /// shards in this manifest were ACTUALLY built with, as resolved from
    /// `ticker-params.json` at `renko-from-idx` time. `None` for non-renko
    /// manifests and for legacy renko manifests written before this field
    /// existed (serde `default`). The cert asserts this equals the *current*
    /// `ticker-params.json` k within tolerance — a mismatch ⇒ shards were built
    /// with a stale k and must be regenerated.
    #[serde(default)]
    pub renko_k_used: Option<f64>,
    /// Unix-seconds `calibrated_at` copied from `ticker-params.json` at the
    /// time these renko shards were built. The cert flags `shards stale vs
    /// latest calibration` when the *current* ticker-params `calibrated_at` is
    /// strictly NEWER than this value (a re-calibration has landed since the
    /// shards were emitted). `None` for non-renko / legacy / pre-calibration
    /// manifests (serde `default`).
    #[serde(default)]
    pub renko_calibrated_at: Option<i64>,
}

impl Manifest {
    pub fn new(ticker: String, ticker_id: u64, kind: &str) -> Self {
        Self {
            ticker,
            ticker_id,
            kind: kind.to_string(),
            shards: Vec::new(),
            first_ts: i64::MAX,
            last_ts: i64::MIN,
            last_updated: 0,
            schema_version: 1,
            renko_k_used: None,
            renko_calibrated_at: None,
        }
    }

    /// Stamp the renko build-time calibration provenance (`k` actually used +
    /// the `calibrated_at` epoch-seconds copied from `ticker-params.json`).
    /// Called by `renko-from-idx` right after it resolves the calibrated k so
    /// the cert can prove "these shards were built with k=X at epoch T". A
    /// no-op-shaped setter (kept here so the single source of truth for the
    /// field semantics lives next to the struct).
    pub fn set_renko_provenance(&mut self, k_used: f64, calibrated_at: Option<i64>) {
        self.renko_k_used = Some(k_used);
        self.renko_calibrated_at = calibrated_at;
    }

    /// Insert or replace a shard entry by date; keeps shards sorted by date and
    /// recomputes the manifest-level first/last ts.
    pub fn upsert(&mut self, entry: ShardEntry) {
        if let Some(existing) = self.shards.iter_mut().find(|s| s.date == entry.date) {
            *existing = entry;
        } else {
            self.shards.push(entry);
        }
        self.shards.sort_by(|a, b| a.date.cmp(&b.date));
        if let Some(first) = self.shards.first() {
            self.first_ts = first.first_ts;
        }
        if let Some(last) = self.shards.last() {
            self.last_ts = last.last_ts;
        }
        self.last_updated = crate::now_ms() as i64;
    }

    /// Replace ALL shard entries in one batch: dedup-by-date (last wins),
    /// sort once, and recompute manifest-level first/last ts. O(n log n) total
    /// vs `upsert`'s O(n²) (per-call linear find + full re-sort). Use this when
    /// (re)building a manifest from a known set of shards — the offline
    /// `*_from_idx` / migration passes that emit every shard up front. The live
    /// aggregator keeps [`upsert`](Self::upsert) for its single-shard daily
    /// rotation. Final manifest is identical to feeding the same entries to
    /// `upsert` one by one.
    pub fn set_shards_batch(&mut self, mut entries: Vec<ShardEntry>) {
        // Dedup by date keeping the LAST occurrence (matches upsert's replace
        // semantics): stable so iteration order decides the winner.
        let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        let mut deduped: Vec<ShardEntry> = Vec::with_capacity(entries.len());
        for e in entries.drain(..) {
            if let Some(&i) = seen.get(&e.date) {
                deduped[i] = e;
            } else {
                seen.insert(e.date.clone(), deduped.len());
                deduped.push(e);
            }
        }
        deduped.sort_by(|a, b| a.date.cmp(&b.date));
        self.shards = deduped;
        self.first_ts = self.shards.first().map(|s| s.first_ts).unwrap_or(i64::MAX);
        self.last_ts = self.shards.last().map(|s| s.last_ts).unwrap_or(i64::MIN);
        self.last_updated = crate::now_ms() as i64;
    }

    /// Rescan all `<dir>/*.{kind_ext}` shards, drop stale entries for that
    /// extension, re-add fresh entries by scanning each file, and merge
    /// `kind_ext` into the comma-joined `kind` field (so a directory holding
    /// e.g. both `.s10` and `.renko` shards records both kinds).
    ///
    /// Replaces the duplicated manifest-merge loop in `s10_from_idx` and
    /// `renko_from_idx`.
    pub fn refresh_kind<T: ShardRecord>(&mut self, dir: &Path, kind_ext: &str) -> Result<()> {
        let existing = list_shards(dir, kind_ext)?;
        let existing_dates: Vec<String> = existing
            .iter()
            .map(|(d, _)| date_stem(*d))
            .collect();
        self.shards
            .retain(|s| !existing_dates.iter().any(|d| d == &s.date));
        for (date, path) in existing {
            self.upsert(shard_entry::<T>(date, &path)?);
        }
        if self.kind.is_empty() {
            self.kind = kind_ext.to_string();
        } else if !self.kind.split(',').any(|k| k == kind_ext) {
            self.kind = format!("{},{}", self.kind, kind_ext);
        }
        Ok(())
    }
}

/// Read manifest if present; else `None`.
pub fn read_manifest(path: &Path) -> Result<Option<Manifest>> {
    if !path.exists() {
        return Ok(None);
    }
    let raw =
        fs::read_to_string(path).with_context(|| format!("read manifest {}", path.display()))?;
    let m: Manifest =
        serde_json::from_str(&raw).with_context(|| format!("parse manifest {}", path.display()))?;
    Ok(Some(m))
}

/// Atomic manifest write (`.tmp` then rename).
pub fn write_manifest(path: &Path, m: &Manifest) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create_dir_all {}", parent.display()))?;
    }
    let tmp = path.with_extension("json.tmp");
    let json = serde_json::to_string_pretty(m)?;
    {
        let mut f = fs::File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        f.write_all(json.as_bytes())?;
        let _ = f.sync_data();
    }
    fs::rename(&tmp, path)
        .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}

/// Compute sha256 of a file (streamed, 1 MiB chunks).
pub fn sha256_file(path: &Path) -> Result<String> {
    use std::io::Read;
    let mut f =
        fs::File::open(path).with_context(|| format!("open for hash {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Build a [`ShardEntry`] for a finished shard file by scanning it. Generic
/// over any [`ShardRecord`] (idx or bar).
///
/// ONE full read: the record bounds, the record count, the size and the digest
/// all come off the same buffer. Rotation used to read the shard TWICE (once in
/// `read_shard_aligned` for the bounds, once in `sha256_file` for the digest),
/// on the writer thread, for every ticker at every rollover.
pub fn shard_entry<T: ShardRecord>(date: NaiveDate, path: &Path) -> Result<ShardEntry> {
    let bytes = fs::read(path).with_context(|| format!("read shard {}", path.display()))?;
    let stride = std::mem::size_of::<T>();
    let n = bytes.len().checked_div(stride).unwrap_or(0);
    // `T` is `repr(C, packed)` (align 1) for our record types, so the same cast
    // `read_shard_aligned` makes is alignment-safe over a `Vec<u8>`.
    let recs: &[T] = if n == 0 {
        &[]
    } else {
        bytemuck::cast_slice(&bytes[..n * stride])
    };
    Ok(ShardEntry {
        date: date_stem(date),
        first_ts: recs.first().map(|r| r.shard_ts_ms()).unwrap_or(0),
        last_ts: recs.last().map(|r| r.shard_ts_ms()).unwrap_or(0),
        n_records: n as u64,
        size_bytes: bytes.len() as u64,
        // The WHOLE file, a torn trailing partial record included: that is what
        // `sha256_file` covered, so every existing manifest digest still matches.
        sha256: sha256_bytes(&bytes),
    })
}

/// SHA-256 of an in-memory buffer, same hex encoding as [`sha256_file`].
fn sha256_bytes(bytes: &[u8]) -> String {
    use sha2::Digest;
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Atomic shard write: write `bytes` to `<path>.tmp` → fsync → rename → path.
/// For one-shot writers (migration / backfill); the live writer uses
/// [`IdxShardWriter`] which appends incrementally.
pub fn write_shard_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create_dir_all {}", parent.display()))?;
    }
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    let tmp = if ext.is_empty() {
        path.with_extension("tmp")
    } else {
        path.with_extension(format!("{ext}.tmp"))
    };
    {
        let mut f = fs::File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        f.write_all(bytes)?;
        let _ = f.sync_data();
    }
    fs::rename(&tmp, path)
        .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────
// IdxShardWriter — live, delta-gated, self-rotating .idx writer
// ─────────────────────────────────────────────────────────────────────────

/// Append-only writer for the canonical `indexes/<id>/<date>.idx` layout.
///
/// - Self-rotates at UTC midnight (the shard is chosen by the record's ts).
/// - Optional delta-gate: with `gate` enabled, a record is only appended when
///   the quote moved, the day rolled, or a sentinel is due.
/// - Seeds `last_bid/last_ask` from the tail of the latest existing shard on
///   open, so a process restart neither drops nor duplicates the first
///   post-restart record.
pub struct IdxShardWriter {
    dir: PathBuf,
    cur_date: Option<NaiveDate>,
    log: Option<AppendLog<IndexRecord>>,
    /// Group-commit mode: no per-file fdatasync; the writer thread sweeps.
    group_commit: bool,
    gate: bool,
    /// R1 H9: advisory writer-lock. Kept open for the writer's lifetime;
    /// dropping the field releases the flock automatically. `None` only for
    /// the unlocked-open variant used by offline tools that legitimately do
    /// not contend with the live aggregator (e.g. read-back paths constructed
    /// just to inspect `last_bar`).
    _writer_lock: Option<fs::File>,
    /// Whether to refresh `manifest.json` on rotation/flush. The live aggregator
    /// keeps this on (one rotation per day per ticker — cheap). Bulk migration
    /// turns it OFF: rebuilding+sha256'ing+fsync'ing a growing manifest on every
    /// one of ~730 daily rotations per ticker is O(n²) fsync churn on disk. The
    /// API reader uses `list_shards`, not the manifest, so it is optional for
    /// serving; a manifest can be rebuilt cheaply in one pass afterward.
    manifest: bool,
    have_last: bool,
    // Full market-state tuple of the last written record. A tick is dropped
    // ONLY when ALL of these are identical to the previous (a truly redundant
    // observation) — so volume / confidence-interval changes are never lost.
    // This matters because bars (s10/renko, carrying realized_var, OFI,
    // vbid/vask, avg_ci) are rebuilt FROM the .idx by the *-from-idx tools;
    // gating on price alone would corrupt their microstructure aggregates.
    last_bid: f64,
    last_ask: f64,
    last_vbid: u32,
    last_vask: u32,
    last_ci: u16,
    /// ts_ms of the last record we actually wrote (sentinel or otherwise).
    /// Used by the sentinel rule: if the quote has not changed AND the gap
    /// since the last write reaches [`SENTINEL_INTERVAL_MS`], emit a sentinel
    /// row so a downstream gap-detection audit can distinguish "quiet market"
    /// from "producer outage". (R1 C2)
    last_written_ts: i64,
    /// Cached `[start, end)` epoch-ms window of `cur_date`'s UTC day. A record
    /// whose `ts` falls inside this half-open window is provably same-day, so
    /// the hot path skips the per-record `ts_ms_to_utc_date` chrono conversion
    /// and routes with two integer compares. UTC days are exactly
    /// [`MS_PER_DAY`] ms (no DST, leap seconds absent from unix time), so the
    /// window ↔ `NaiveDate` mapping is exact. Set in lock-step with `cur_date`
    /// by [`ensure_shard`](Self::ensure_shard); an out-of-range ts (cold start
    /// / day rollover / backfill) falls back to the chrono path which then
    /// refreshes the window. `(MAX, MIN)` sentinel = "no cached day yet" so the
    /// first append always takes the chrono path.
    cur_day_start_ms: i64,
    cur_day_end_ms: i64,
}

/// [`StorageYml::orientation`](crate::pipeline_config::StorageYml::orientation)
/// under the process policy.
pub fn stored_orientation(ticker_id: u64) -> Option<bool> {
    storage_policy().orientation(ticker_id)
}

static POLICY: std::sync::OnceLock<crate::pipeline_config::StorageYml> = std::sync::OnceLock::new();

/// Install the process's storage policy from its boot config, validated. A
/// denomination names directories, so it is fixed for the process.
pub fn init_storage_policy(pl: &crate::pipeline_config::PipelineYml) -> Result<()> {
    pl.cexs.storage.validate(&pl.cexs.assets)?;
    POLICY
        .set(pl.cexs.storage.clone())
        .map_err(|_| anyhow::anyhow!("storage policy already installed"))
}

/// The process's storage policy. A binary that did not install one (offline
/// tools) reads the runtime config, else the binary-local one, validated;
/// neither on disk, or invalid, aborts: a wrong policy silently refuses or
/// admits series. Debug builds (tests) fall back to the hub alone.
pub fn storage_policy() -> &'static crate::pipeline_config::StorageYml {
    use crate::pipeline_config::{ConfigHint, PipelineYml};
    POLICY.get_or_init(|| {
        let path = [ConfigHint::Runtime, ConfigHint::Bin]
            .into_iter()
            .map(PipelineYml::resolve_path)
            .find(|p| p.exists());
        let Some(path) = path else {
            if !cfg!(debug_assertions) {
                panic!("storage policy: no pipeline config on disk");
            }
            warn!("no pipeline config on disk: storage policy = hub only (debug build)");
            return Default::default();
        };
        let pl = PipelineYml::load(&path)
            .unwrap_or_else(|e| panic!("storage policy: {} does not parse: {e:#}", path.display()));
        pl.cexs
            .storage
            .validate(&pl.cexs.assets)
            .unwrap_or_else(|e| panic!("storage policy: {e:#}"));
        pl.cexs.storage
    })
}

/// `B/Q` → `Q/B`, same instrument type and sub-type.
pub fn inverse_ticker_id(ticker_id: u64) -> Option<u64> {
    let t = mitch::ticker::TickerId::from_raw(ticker_id);
    mitch::ticker::TickerId::new(
        t.instrument_type(),
        t.quote_asset_class(),
        t.quote_asset_id(),
        t.base_asset_class(),
        t.base_asset_id(),
        t.sub_type(),
    )
    .map_or(None, |t| Some(t.raw))
}

/// May `ticker_id` own a stored series ([`stored_orientation`])?
pub fn storable_series(ticker_id: u64) -> bool {
    stored_orientation(ticker_id).is_some()
}

fn ensure_storable(ticker_id: u64) -> Result<()> {
    anyhow::ensure!(
        storable_series(ticker_id),
        "refused: {ticker_id} is not a stored-quote series (crosses compose on read)"
    );
    Ok(())
}

impl IdxShardWriter {
    /// Open the writer for `ticker_id` under `data_root`. `gate` toggles the
    /// delta-only-append behavior (off = append every record, for parity with
    /// the legacy writer during canary / migration). Manifest refresh is ON.
    pub fn open(data_root: &Path, ticker_id: u64, gate: bool) -> Result<Self> {
        Self::open_with(data_root, ticker_id, gate, true)
    }

    /// Like [`open`](Self::open) but lets the caller disable per-rotation
    /// manifest refresh (bulk migration sets `manifest=false` for speed).
    ///
    /// Acquires an exclusive advisory flock on `<ticker_dir>/.writer.lock`
    /// (R1 H9). On contention, returns an error naming the path so the
    /// caller can decide to skip the ticker (offline tools) vs hard-fail
    /// (live aggregator — a second instance starting up means a deploy bug).
    pub fn open_with(data_root: &Path, ticker_id: u64, gate: bool, manifest: bool) -> Result<Self> {
        ensure_storable(ticker_id)?;
        let dir = idx_dir(data_root, ticker_id);
        fs::create_dir_all(&dir)
            .with_context(|| format!("create_dir_all {}", dir.display()))?;
        let lock = try_acquire_writer_lock(&dir)?;
        let mut w = Self {
            dir,
            cur_date: None,
            log: None,
            group_commit: false,
            gate,
            manifest,
            have_last: false,
            last_bid: 0.0,
            last_ask: 0.0,
            last_vbid: 0,
            last_vask: 0,
            last_ci: 0,
            last_written_ts: 0,
            // "no cached day" sentinel: forces the first append onto the chrono
            // path, which sets the real window in ensure_shard.
            cur_day_start_ms: i64::MAX,
            cur_day_end_ms: i64::MIN,
            _writer_lock: Some(lock),
        };
        w.seed_from_tail()?;
        Ok(w)
    }

    /// Read the last record of the most-recent shard to seed the delta-gate
    /// baseline. Without this, a restart would re-write the first incoming
    /// record even if the quote was unchanged across the restart.
    fn seed_from_tail(&mut self) -> Result<()> {
        let shards = list_shards(&self.dir, "idx")?;
        if let Some((date, path)) = shards.last() {
            // Seed the rotation date from the latest shard so a same-day
            // restart does NOT trip the day-boundary "always write" exception.
            // If the latest shard predates today, the first record of today is
            // a genuine new-day write (handled by ensure_shard).
            self.cur_date = Some(*date);
            let recs = read_shard_tail::<IndexRecord>(path, TAIL_SEED_RECORDS)?;
            if let Some(last) = recs.last() {
                let idx = last.index;
                self.last_bid = idx.bid;
                self.last_ask = idx.ask;
                self.last_vbid = idx.vbid;
                self.last_vask = idx.vask;
                self.last_ci = idx.ci;
                self.have_last = true;
                // Seed the sentinel-gap clock from the tail's ts so a same-
                // session restart does not emit a spurious immediate sentinel
                // (or hide an outage by resetting to 0).
                self.last_written_ts = last.shard_ts_ms();
            }
        }
        Ok(())
    }

    /// Ensure the open log targets `date`'s shard, rotating (and finalizing the
    /// previous day's manifest entry) at the boundary.
    fn ensure_shard(&mut self, date: NaiveDate) -> Result<()> {
        if self.cur_date == Some(date) && self.log.is_some() {
            return Ok(());
        }
        // Finalize the previous day's manifest entry only on a genuine date
        // change. A same-day open with no live log (seeded-from-tail restart)
        // just reopens today's shard in append mode — no finalize, no rotate.
        if let Some(prev) = self.cur_date
            && prev != date
        {
            // Drop the old log first so its fdatasync runs and the file is
            // complete before we hash it.
            self.log = None;
            if self.manifest
                && let Err(e) = self.finalize_manifest(prev)
            {
                tracing::warn!(err = %e, "shard manifest finalize failed");
            }
        }
        let path = shard_path(&self.dir, date, "idx");
        self.log = Some({
            let mut log = AppendLog::open(&path)?;
            if self.group_commit {
                log.set_group_commit();
            }
            log
        });
        self.cur_date = Some(date);
        // Refresh the cached same-day fast-path window in lock-step with
        // cur_date. [start, start+MS_PER_DAY) is the exact epoch-ms span that
        // ts_ms_to_utc_date maps to `date`.
        self.cur_day_start_ms = day_start_ms(date);
        self.cur_day_end_ms = self.cur_day_start_ms + MS_PER_DAY;
        Ok(())
    }

    /// Append `rec` subject to the delta-gate. Returns `true` if a record
    /// (real OR sentinel) was written. The caller's broadcast / snapshot path
    /// is unaffected — only the *disk append* is gated.
    ///
    /// Sentinel rule (R1 C2): when the quote is unchanged but the gap since
    /// the last on-disk write reaches [`SENTINEL_INTERVAL_MS`], a copy of the
    /// record with [`FLAG_HEARTBEAT_SENTINEL`] set is written. This lets the
    /// gap-detection audit distinguish a *quiet* market (sentinels present)
    /// from a *producer outage* (no sentinels for > sentinel interval).
    ///
    /// Bounds-check (R1 H1): rejects ts > now+60s and ts < now-2y for any
    /// record whose `Index.flags` does NOT carry [`FLAG_HISTORICAL_BACKFILL`].
    /// Offline merge / migrate paths set that bit before calling `append`
    /// (single source of truth for "this row is from offline replay"); the
    /// live aggregator never sets it, so a bad clock or stale ws frame still
    /// fails loudly there.
    pub fn append(&mut self, rec: &IndexRecord) -> Result<bool> {
        // Default path: ask the OS for now_ms once. Hot callers (live
        // aggregator) should use `append_with_now` and supply a cycle-scoped
        // `now_ms` so they avoid one vDSO syscall per appended record.
        let now_ms = crate::now_ms() as i64;
        self.append_with_now(rec, now_ms)
    }

    /// Like [`append`] but takes a caller-supplied `now_ms` for the ts sanity
    /// bounds. Lets a tight loop (e.g. the aggregator cycle) capture the
    /// wall-clock once and amortise it across many `append` calls.
    /// Enable group-commit (see `AppendLog::set_group_commit`). Call before
    /// first append; applies to logs opened afterwards.
    pub fn set_group_commit(&mut self) {
        self.group_commit = true;
        if let Some(log) = self.log.as_mut() {
            log.set_group_commit();
        }
    }

    /// Push any buffered bytes to the OS (no fsync). The group-commit
    /// sweeper calls this before its filesystem-wide barrier.
    pub fn flush_buffers(&mut self) {
        if let Some(log) = self.log.as_mut() {
            let _ = log.flush_buffer_only();
        }
    }

    pub fn append_with_now(&mut self, rec: &IndexRecord, now_ms: i64) -> Result<bool> {
        let ts = rec.shard_ts_ms();
        // ts sanity: a future ts mis-routes the shard date (creates a "future"
        // shard) and a >2y-old ts is almost certainly a bug for LIVE writes.
        // Historical-backfill records bypass the guard because legitimate
        // 5y backfills land timestamps far older than `now-2y`.
        let body_flags = rec.index.flags;
        let is_historical = body_flags & FLAG_HISTORICAL_BACKFILL != 0;
        if ts > now_ms + MS_PER_MIN {
            return Err(anyhow::anyhow!(
                "IdxShardWriter::append: future ts {} > now+60s ({})",
                ts,
                now_ms + MS_PER_MIN
            ));
        }
        if !is_historical && ts < now_ms - 730 * MS_PER_DAY {
            return Err(anyhow::anyhow!(
                "IdxShardWriter::append: ancient ts {} < now-2y ({}) without FLAG_HISTORICAL_BACKFILL",
                ts,
                now_ms - 730 * MS_PER_DAY
            ));
        }
        // Same-day fast path: if `ts` falls inside the cached UTC-day window of
        // `cur_date`, it routes to that same shard — skip the per-record chrono
        // `ts_ms_to_utc_date` conversion and decide `new_day` with two int
        // compares. Decision-identical to the chrono path: the window is exactly
        // `[day_start_ms(cur_date), +MS_PER_DAY)`, the unique span ts_ms_to_utc_date
        // maps to `cur_date`. Out-of-window (cold start / rollover / backfill)
        // falls back to chrono, which sets `date` and refreshes the window via
        // ensure_shard. `date` is computed lazily — only the write path needs it.
        let (new_day, mut date) = if ts >= self.cur_day_start_ms && ts < self.cur_day_end_ms {
            // In-window ⇒ same UTC day as cur_date (which is Some here, since a
            // valid window is only ever set alongside cur_date).
            (false, self.cur_date)
        } else {
            let d = ts_ms_to_utc_date(ts);
            (self.cur_date != Some(d), Some(d))
        };
        // A LIVE writer never rotates BACKWARD (audit D11, 2026-07-05): a
        // near-midnight straggler carrying a prior-day ts used to compute
        // new_day=true, bypass the out-of-order drop below, and re-open
        // yesterday's shard for an out-of-order append (non-monotone record
        // + day-misrouted writer churn). Prior-day shards are closed history.
        if let (Some(cur), Some(d)) = (self.cur_date, date)
            && new_day && d < cur
        {
            tracing::warn!(
                ts,
                record_date = %d,
                current_date = %cur,
                "IdxShardWriter: dropped prior-day straggler (backward rotation forbidden)"
            );
            return Ok(false);
        }
        if self.have_last && !new_day && ts < self.last_written_ts {
            tracing::warn!(
                ts,
                last = self.last_written_ts,
                "IdxShardWriter: dropped out-of-order record"
            );
            return Ok(false);
        }
        // Copy market fields out of the packed body before comparing (no refs).
        // A record is redundant ONLY if the WHOLE market observation repeats:
        // price (bid/ask) AND volume (vbid/vask) AND confidence interval (ci).
        // Any change is new information (it feeds downstream bar microstructure),
        // so it is kept. Per-cycle metadata (tick_count/confidence/accepted/
        // rejected) is intentionally NOT part of the identity — it churns every
        // cycle and is not a market observation. Read fields via `addr_of!` to
        // avoid copying the whole 40B Index body out of the packed record.
        let bid = unsafe { core::ptr::addr_of!(rec.index.bid).read_unaligned() };
        let ask = unsafe { core::ptr::addr_of!(rec.index.ask).read_unaligned() };
        let vbid = unsafe { core::ptr::addr_of!(rec.index.vbid).read_unaligned() };
        let vask = unsafe { core::ptr::addr_of!(rec.index.vask).read_unaligned() };
        let ci = unsafe { core::ptr::addr_of!(rec.index.ci).read_unaligned() };
        let changed = !self.have_last
            || bid != self.last_bid
            || ask != self.last_ask
            || vbid != self.last_vbid
            || vask != self.last_vask
            || ci != self.last_ci;

        if !self.gate || changed || new_day {
            // Resolve the shard date: fast path supplied `Some(cur_date)`; the
            // chrono path supplied `Some(d)`. The `unwrap_or_else` is a
            // never-taken defensive fallback (date is always Some by here).
            let d = *date.get_or_insert_with(|| ts_ms_to_utc_date(ts));
            self.ensure_shard(d)?;
            self.log.as_mut().unwrap().append(rec)?;
            self.last_bid = bid;
            self.last_ask = ask;
            self.last_vbid = vbid;
            self.last_vask = vask;
            self.last_ci = ci;
            self.have_last = true;
            self.last_written_ts = ts;
            return Ok(true);
        }

        // Quote unchanged. If enough wall-clock has elapsed since the last
        // on-disk write, emit a liveness sentinel so the audit can tell quiet
        // markets apart from producer outages.
        if self.have_last && ts - self.last_written_ts >= SENTINEL_INTERVAL_MS {
            let mut sentinel = *rec;
            sentinel.index.flags |= FLAG_HEARTBEAT_SENTINEL;
            let d = *date.get_or_insert_with(|| ts_ms_to_utc_date(ts));
            self.ensure_shard(d)?;
            self.log.as_mut().unwrap().append(&sentinel)?;
            // Do NOT update last_{bid,ask,...} — those track the last real
            // market state, and a sentinel by definition carries the same
            // state. Only the wall-clock cursor advances.
            self.last_written_ts = ts;
            return Ok(true);
        }

        // Truly redundant observation: dropped (no real quote change, and the
        // sentinel cadence has not yet elapsed).
        Ok(false)
    }

    /// Force durability of the current shard and refresh its manifest entry.
    pub fn flush(&mut self) -> Result<()> {
        if let Some(log) = self.log.as_mut() {
            log.flush()?;
        }
        if let Some(date) = self.cur_date {
            self.finalize_manifest(date)?;
        }
        Ok(())
    }

    /// Recompute and upsert the manifest entry for `date`'s shard.
    fn finalize_manifest(&self, date: NaiveDate) -> Result<()> {
        let path = shard_path(&self.dir, date, "idx");
        if !path.exists() {
            return Ok(());
        }
        let mpath = manifest_path(&self.dir);
        let ticker = self
            .dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let ticker_id = ticker.parse::<u64>().unwrap_or(0);
        let mut m = read_manifest(&mpath)?
            .unwrap_or_else(|| Manifest::new(ticker.clone(), ticker_id, "idx"));
        m.upsert(shard_entry::<IndexRecord>(date, &path)?);
        write_manifest(&mpath, &m)
    }
}

impl Drop for IdxShardWriter {
    fn drop(&mut self) {
        // Best-effort durability + manifest finalize on graceful shutdown.
        // R1 H8: respect manifest=false — bulk migration disables manifest
        // refresh per rotation for O(n²) fsync churn reasons; honouring that
        // ON DROP too means a cleanly-finishing migration does not pay the
        // O(n*shards) hash bill it explicitly opted out of.
        if let Some(date) = self.cur_date {
            // Drop the log to fdatasync, then optionally hash.
            self.log = None;
            if self.manifest {
                let _ = self.finalize_manifest(date);
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────
// BarShardWriter — live, self-rotating .s10 / .renko writer
// ─────────────────────────────────────────────────────────────────────────

/// Last bar of `ticker_id`'s most-recent `ext` shard without opening a writer: no lock, no create.
/// Restart seeds read through this so a standby core never takes a live writer's flock.
pub fn read_last_bar(data_root: &Path, ticker_id: u64, ext: &str) -> Result<Option<crate::mitch::bar::Bar>> {
    let dir = bars_dir(data_root, ticker_id);
    if !dir.is_dir() {
        return Ok(None);
    }
    last_bar_in(&dir, ext)
}

fn last_bar_in(dir: &Path, ext: &str) -> Result<Option<crate::mitch::bar::Bar>> {
    match list_shards(dir, ext)?.last() {
        Some((_date, path)) => Ok(read_shard_tail::<crate::mitch::bar::Bar>(path, TAIL_SEED_RECORDS)?.last().copied()),
        None => Ok(None),
    }
}

/// Append-only writer for the canonical `bars/<id>/<date>.<ext>` layout,
/// where `ext` is `"s10"` (10s time-bucketed klines) or `"renko"` (price
/// movement bricks). 96 B records (`mitch::Bar`), ts-ascending.
///
/// Compared to [`IdxShardWriter`] this writer is intentionally simpler:
/// - **No delta-gate.** Bars are emitted at a producer-decided cadence (s10
///   every 10 s wall-clock, renko on price-cross). Every produced bar is
///   appended — the cadence policy lives in the producer, not the writer.
/// - **No sentinel.** Empty s10 windows are filled by the producer via
///   `flat_bar(ts_ms, ref_price)` so the on-disk series is zero-gap; the
///   writer never inserts synthetic rows.
///
/// Rotation matches `IdxShardWriter`: the shard for a record is chosen from
/// the record's `ts_ms` (UTC date). Manifest refresh is ON by default — one
/// rotation per day per ticker, cheap.
///
/// Producers stagger the rotation point away from `00:00:00` UTC by feeding
/// the writer a shifted ts (e.g. s10 → `ts - 2_000` ms, renko → `ts - 4_000`
/// ms) so the fsync storm on midnight does not pile onto idx's rotation. The
/// shift is the producer's responsibility; the writer just routes on whatever
/// ts is passed in.
pub struct BarShardWriter {
    dir: PathBuf,
    ticker_id: u64,
    ext: &'static str,
    cur_date: Option<NaiveDate>,
    log: Option<AppendLog<crate::mitch::bar::Bar>>,
    /// Group-commit mode: no per-file fdatasync; the writer thread sweeps.
    group_commit: bool,
    /// Whether to refresh `manifest.json` on rotation/flush. ON by default.
    manifest: bool,
    /// R1 H9: per-(ticker, ext) writer-lock. The s10 + renko producers and the
    /// offline `*_from_idx` replays both target `bars/<id>/<date>.<ext>` — flock
    /// lets the offline tool detect "live producer holds this stream" and skip.
    _writer_lock: Option<fs::File>,
}

impl BarShardWriter {
    /// Open the writer for `ticker_id` under `data_root`. `ext` must be one
    /// of `"s10"` or `"renko"`. Manifest refresh is ON.
    pub fn open(data_root: &Path, ticker_id: u64, ext: &'static str) -> Result<Self> {
        Self::open_with(data_root, ticker_id, ext, true)
    }

    /// Like [`open`](Self::open) but lets the caller disable per-rotation
    /// manifest refresh.
    pub fn open_with(
        data_root: &Path,
        ticker_id: u64,
        ext: &'static str,
        manifest: bool,
    ) -> Result<Self> {
        ensure_storable(ticker_id)?;
        let dir = bars_dir(data_root, ticker_id);
        fs::create_dir_all(&dir)
            .with_context(|| format!("create_dir_all {}", dir.display()))?;
        // R1 H9: per-stream lock — `<bars_dir>/.writer.<ext>.lock`. Separate
        // from .idx lock and per-ext so s10 and renko producers can both run
        // concurrently on the same ticker.
        let lock_path = dir.join(format!(".writer.{}.lock", ext));
        let lock_file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("open bar writer-lock {}", lock_path.display()))?;
        lock_file.try_lock_exclusive().map_err(|e| {
            anyhow::anyhow!(
                "bar writer-lock {} held by another writer (live producer likely): {}",
                lock_path.display(),
                e
            )
        })?;
        let mut w = Self {
            dir,
            ticker_id,
            ext,
            cur_date: None,
            log: None,
            group_commit: false,
            manifest,
            _writer_lock: Some(lock_file),
        };
        w.seed_from_tail()?;
        Ok(w)
    }

    /// Enable group-commit (mirror of `IdxShardWriter::set_group_commit`):
    /// no per-file fdatasync on append; the owning writer thread sweeps with
    /// `flush_buffers` + one fs-wide barrier. Without this every 10s bar
    /// append fdatasyncs (~290 serialized syncs/s at ~2.9k tickers) and the
    /// writer diverges from live emit (incident 2026-07-17: 22min+ s10 lag).
    pub fn set_group_commit(&mut self) {
        self.group_commit = true;
        if let Some(log) = self.log.as_mut() {
            log.set_group_commit();
        }
    }

    /// Push buffered bytes to the OS (no fsync). Group-commit sweeper calls
    /// this before its filesystem-wide barrier.
    pub fn flush_buffers(&mut self) {
        if let Some(log) = self.log.as_mut() {
            let _ = log.flush_buffer_only();
        }
    }

    /// Read the last record of the most-recent shard so a same-day restart
    /// reopens the existing shard in append mode (no rotation, no manifest
    /// finalize) instead of trying to start a fresh one.
    fn seed_from_tail(&mut self) -> Result<()> {
        let shards = list_shards(&self.dir, self.ext)?;
        if let Some((date, _path)) = shards.last() {
            self.cur_date = Some(*date);
        }
        Ok(())
    }

    /// Return the epoch-ms timestamp of the last bar in the most-recent shard,
    /// or `None` if no shards exist / the shard is empty. Producers use this
    /// at startup to skip emitting a bar for a bucket that already exists.
    /// Delegates to `last_bar` (one tail read) rather than reading the shard
    /// a second time - a caller wanting both fields should call `last_bar`
    /// directly and read both off the one returned `Bar`.
    pub fn last_ts_ms(&self) -> Result<Option<i64>> {
        Ok(self.last_bar()?.map(|b| b.ts_ms()))
    }

    /// Return the close price of the last bar in the most-recent shard, or
    /// `None` if no shards exist / shard empty. Renko producer uses this on
    /// open to seed its `last_close` so a restart preserves brick state
    /// continuity across processes. See `last_ts_ms` doc re: delegation.
    pub fn last_close(&self) -> Result<Option<f64>> {
        Ok(self.last_bar()?.map(|b| b.close))
    }

    /// Return the last bar in the most-recent shard, or `None` if no shards
    /// exist / shard empty. Renko producer uses this to warm-seed σ-EMA from
    /// the prior shard's `realized_var` on restart, eliminating cold-start
    /// brick storms (Sprint M2 — audit point #5(v), 2026-05-26).
    pub fn last_bar(&self) -> Result<Option<crate::mitch::bar::Bar>> {
        last_bar_in(&self.dir, self.ext)
    }

    /// Ensure the open log targets `date`'s shard, rotating (and finalizing
    /// the previous day's manifest entry) at the boundary.
    fn ensure_shard(&mut self, date: NaiveDate) -> Result<()> {
        if self.cur_date == Some(date) && self.log.is_some() {
            return Ok(());
        }
        if let Some(prev) = self.cur_date
            && prev != date
        {
            self.log = None;
            if self.manifest
                && let Err(e) = self.finalize_manifest(prev)
            {
                tracing::warn!(err = %e, "bar shard manifest finalize failed");
            }
        }
        let path = shard_path(&self.dir, date, self.ext);
        self.log = Some({
            let mut log = AppendLog::open(&path)?;
            if self.group_commit {
                log.set_group_commit();
            }
            log
        });
        self.cur_date = Some(date);
        Ok(())
    }

    /// Append `bar` to the appropriate daily shard. The shard date is taken
    /// from `bar.ts_ms()`; producers that want to stagger the rollover should
    /// stamp the bar's close_ts accordingly before calling.
    pub fn append(&mut self, bar: &crate::mitch::bar::Bar) -> Result<()> {
        self.append_routed(bar, bar.ts_ms())
    }

    /// Append `bar` unchanged while routing it to the daily shard for
    /// `route_ts_ms`. Live producers pass a stagger-shifted route timestamp
    /// (see `ROLLOVER_SHIFT_MS_*`) so midnight fsync lands off the idx hot
    /// path, without mutating the persisted bar's `close_ts`.
    pub fn append_routed(
        &mut self,
        bar: &crate::mitch::bar::Bar,
        route_ts_ms: i64,
    ) -> Result<()> {
        let date = ts_ms_to_utc_date(route_ts_ms);
        self.ensure_shard(date)?;
        self.log.as_mut().unwrap().append(bar)?;
        Ok(())
    }

    /// Force durability of the current shard and refresh its manifest entry.
    pub fn flush(&mut self) -> Result<()> {
        if let Some(log) = self.log.as_mut() {
            log.flush()?;
        }
        if let Some(date) = self.cur_date {
            self.finalize_manifest(date)?;
        }
        Ok(())
    }

    /// Recompute and upsert the manifest entry for `date`'s shard.
    fn finalize_manifest(&self, date: NaiveDate) -> Result<()> {
        let path = shard_path(&self.dir, date, self.ext);
        if !path.exists() {
            return Ok(());
        }
        let mpath = manifest_path(&self.dir);
        let ticker = self.ticker_id.to_string();
        let mut m = read_manifest(&mpath)?
            .unwrap_or_else(|| Manifest::new(ticker.clone(), self.ticker_id, self.ext));
        m.upsert(shard_entry::<crate::mitch::bar::Bar>(date, &path)?);
        // Make sure the manifest's kind field reflects every ext that has
        // shards in this dir (it could legitimately hold both .s10 and
        // .renko side by side).
        if m.kind.is_empty() {
            m.kind = self.ext.to_string();
        } else if !m.kind.split(',').any(|k| k == self.ext) {
            m.kind = format!("{},{}", m.kind, self.ext);
        }
        write_manifest(&mpath, &m)
    }
}

impl Drop for BarShardWriter {
    fn drop(&mut self) {
        // R1 H8: same manifest=false honouring as IdxShardWriter::Drop.
        if let Some(date) = self.cur_date {
            self.log = None;
            if self.manifest {
                let _ = self.finalize_manifest(date);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    /// Fixture id: writers store USD-quoted series only (`storable_series`);
    /// each test has its own root, so one id serves all.
    fn t(_n: u64) -> u64 {
        crate::resolve_ticker_id("BTC/USD")
    }
    use super::*;
    use crate::mitch::header::MitchHeader;
    use crate::mitch::common::message_type;
    use crate::mitch::index::Index;

    fn rec(ts_ms: i64, bid: f64, ask: f64) -> IndexRecord {
        rec_vol(ts_ms, bid, ask, 0, 0, 0)
    }

    fn rec_vol(ts_ms: i64, bid: f64, ask: f64, vbid: u32, vask: u32, ci: u16) -> IndexRecord {
        let mts = crate::mitch::timestamp::from_epoch_ms(ts_ms);
        let header = MitchHeader::new(message_type::INDEX, 0, mts, 1);
        let mut index = Index::new(1, bid, ask, ci, vbid, vask, 1, 1, 1, 0);
        index.ticker = 700;
        IndexRecord::new(header, index)
    }

    /// UTC midnight of yesterday (in epoch-ms) — always within the writer's
    /// `[now-2y, now+60s]` accept window. Tests that exercise `append()` use
    /// this instead of a hard-coded ts so they don't bit-rot as the wall
    /// clock advances past the guard (R1 H1).
    fn t_recent_day_start() -> i64 {
        let now = crate::now_ms() as i64;
        let d = ts_ms_to_utc_date(now - MS_PER_DAY);
        d.and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis()
    }

    #[test]
    fn gate_keeps_volume_and_ci_changes_at_same_price() {
        // Microstructure guarantee: a tick with unchanged bid/ask but changed
        // volume or ci must NOT be dropped — bars (vbid/vask/OFI/avg_ci) are
        // rebuilt from the .idx, so dropping these would corrupt them.
        let root = std::env::temp_dir().join("nxr_shard_microstructure_test");
        let _ = fs::remove_dir_all(&root);
        let t0 = t_recent_day_start();
        {
            let mut w = IdxShardWriter::open(&root, t(703), true).unwrap();
            assert!(w.append(&rec_vol(t0, 100.0, 101.0, 5, 5, 10)).unwrap()); // first
            assert!(w.append(&rec_vol(t0 + 100, 100.0, 101.0, 9, 5, 10)).unwrap()); // vbid Δ → kept
            assert!(w.append(&rec_vol(t0 + 200, 100.0, 101.0, 9, 9, 10)).unwrap()); // vask Δ → kept
            assert!(w.append(&rec_vol(t0 + 300, 100.0, 101.0, 9, 9, 22)).unwrap()); // ci Δ → kept
            assert!(!w.append(&rec_vol(t0 + 400, 100.0, 101.0, 9, 9, 22)).unwrap()); // identical → dropped
            w.flush().unwrap();
        }
        let dir = idx_dir(&root, t(703));
        let recs = read_shard_aligned::<IndexRecord>(&list_shards(&dir, "idx").unwrap()[0].1).unwrap();
        assert_eq!(recs.len(), 4); // 4 distinct observations kept, 1 identical dropped
        let _ = fs::remove_dir_all(&root);
    }

    /// ITEM 5: the in-place recast returns the SAME records as the old
    /// `cast_slice(..).to_vec()` path, from a buffer aligned for `T`, and still
    /// drops a torn trailing record.
    #[test]
    fn read_shard_aligned_recasts_in_place_and_stays_aligned() {
        let root = std::env::temp_dir()
            .join(format!("nxr_shard_recast_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("2026-01-02.idx");
        let recs: Vec<IndexRecord> = (0..256)
            .map(|i| rec(i * 100, 100.0 + i as f64, 101.0 + i as f64))
            .collect();
        let raw = bytemuck::cast_slice::<IndexRecord, u8>(&recs).to_vec();
        fs::write(&path, &raw).unwrap();

        let got = read_shard_aligned::<IndexRecord>(&path).unwrap();
        assert_eq!(
            bytemuck::cast_slice::<IndexRecord, u8>(&got),
            &raw[..],
            "recast must be byte-identical to the copy path"
        );
        assert_eq!(got.len(), recs.len());
        assert_eq!(
            got.as_ptr() as usize % std::mem::align_of::<IndexRecord>(),
            0,
            "returned buffer must be aligned for T"
        );

        // Torn tail: three stray bytes are dropped, never parsed as a record.
        let mut torn = raw.clone();
        torn.extend_from_slice(&[1, 2, 3]);
        fs::write(&path, &torn).unwrap();
        let got = read_shard_aligned::<IndexRecord>(&path).unwrap();
        assert_eq!(got.len(), recs.len(), "partial record is discarded");
        assert_eq!(bytemuck::cast_slice::<IndexRecord, u8>(&got), &raw[..]);
        let _ = fs::remove_dir_all(&root);
    }

    /// ITEM 4: one rotation now reads the shard ONCE. The manifest entry it
    /// writes must be exactly what the old two-read derivation produced (bounds
    /// and count off `read_shard_aligned`, digest off `sha256_file`), including
    /// for a shard with a torn trailing record, whose bytes are still hashed.
    #[test]
    fn shard_entry_matches_the_two_read_derivation() {
        let root = std::env::temp_dir()
            .join(format!("nxr_shard_entry_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("2026-01-02.idx");
        let recs: Vec<IndexRecord> = (0..97)
            .map(|i| rec(i * 100, 100.0 + i as f64, 101.0))
            .collect();
        fs::write(&path, bytemuck::cast_slice::<IndexRecord, u8>(&recs)).unwrap();

        let date = ts_ms_to_utc_date(recs[0].shard_ts_ms());
        let old = read_shard_aligned::<IndexRecord>(&path).unwrap();
        let e = shard_entry::<IndexRecord>(date, &path).unwrap();
        assert_eq!(e.date, date_stem(date));
        assert_eq!(e.n_records, old.len() as u64);
        assert_eq!(e.first_ts, old.first().unwrap().shard_ts_ms());
        assert_eq!(e.last_ts, old.last().unwrap().shard_ts_ms());
        assert_eq!(e.size_bytes, fs::metadata(&path).unwrap().len());
        assert_eq!(e.sha256, sha256_file(&path).unwrap(), "digest unchanged");

        // Torn trailing bytes: hashed (as `sha256_file` did), not counted.
        let mut torn = fs::read(&path).unwrap();
        torn.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef, 0x01]);
        fs::write(&path, &torn).unwrap();
        let e = shard_entry::<IndexRecord>(date, &path).unwrap();
        assert_eq!(e.n_records, recs.len() as u64);
        assert_eq!(e.size_bytes, torn.len() as u64);
        assert_eq!(e.sha256, sha256_file(&path).unwrap());
        let _ = fs::remove_dir_all(&root);
    }

    /// The enumerator is the ONLY inventory: a ticker holding all four artefact
    /// kinds must report all four, `.vol` included. Every tool that walks the
    /// store by hand has so far dropped `.vol`; this test is what stops the next
    /// one.
    #[test]
    fn ticker_artifacts_reports_every_kind_including_vol() {
        let root = std::env::temp_dir()
            .join(format!("nxr_shard_artifacts_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let id = 711u64;
        for (tree, ext) in DAILY_TREES {
            let dir = root.join(tree).join(id.to_string());
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(format!("2026-01-02.{ext}")), b"x").unwrap();
        }
        // Decoys: a manifest and a foreign ticker must not be reported.
        fs::write(manifest_path(&root.join("bars").join(id.to_string())), b"{}").unwrap();
        fs::create_dir_all(vol_dir(&root)).unwrap();
        fs::write(vol_path_for_id(&root, id), b"v").unwrap();
        fs::write(vol_path_for_id(&root, 712), b"v").unwrap();

        let found = ticker_artifacts(&root, id).unwrap();
        let mut kinds: Vec<&str> = found.iter().map(|a| a.ext).collect();
        kinds.sort_unstable();
        assert_eq!(kinds, ["idx", "renko", "s10", "vol"]);
        assert!(found.iter().all(|a| a.path.is_file()));
        // The rolling artefact is dateless by construction; the shards are not.
        assert_eq!(found.iter().filter(|a| a.date.is_none()).count(), 1);

        assert_eq!(
            stored_ticker_ids(&root).unwrap().into_iter().collect::<Vec<_>>(),
            vec![711, 712],
            "a vol-only ticker still has bytes on disk"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn date_bucket_rolls_at_utc_midnight() {
        let d = ts_ms_to_utc_date(1_716_249_600_000); // 2024-05-21 00:00 UTC
        assert_eq!(date_stem(d), "2024-05-21");
        let d2 = ts_ms_to_utc_date(1_716_249_600_000 + 86_399_999);
        assert_eq!(date_stem(d2), "2024-05-21");
        let d3 = ts_ms_to_utc_date(1_716_249_600_000 + 86_400_000);
        assert_eq!(date_stem(d3), "2024-05-22");
    }

    #[test]
    fn delta_gate_drops_unchanged_quotes() {
        let root = std::env::temp_dir().join("nxr_shard_gate_test");
        let _ = fs::remove_dir_all(&root);
        let t0 = t_recent_day_start();
        {
            let mut w = IdxShardWriter::open(&root, t(700), true).unwrap();
            assert!(w.append(&rec(t0, 100.0, 101.0)).unwrap()); // first: written
            assert!(!w.append(&rec(t0 + 100, 100.0, 101.0)).unwrap()); // same: gated (sentinel not yet due)
            assert!(w.append(&rec(t0 + 200, 100.5, 101.5)).unwrap()); // moved: written
            w.flush().unwrap();
        }
        let dir = idx_dir(&root, t(700));
        let shards = list_shards(&dir, "idx").unwrap();
        assert_eq!(shards.len(), 1);
        let recs = read_shard_aligned::<IndexRecord>(&shards[0].1).unwrap();
        assert_eq!(recs.len(), 2); // the gated-out record is absent
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn day_boundary_always_writes() {
        let root = std::env::temp_dir().join("nxr_shard_dayboundary_test");
        let _ = fs::remove_dir_all(&root);
        // Use yesterday + day-before-yesterday so both ts pass the H1 guard.
        let day1 = t_recent_day_start() - MS_PER_DAY;
        let day2 = day1 + 86_400_000;
        {
            let mut w = IdxShardWriter::open(&root, t(701), true).unwrap();
            assert!(w.append(&rec(day1, 100.0, 101.0)).unwrap());
            // Same quote but next day → still written (new shard).
            assert!(w.append(&rec(day2, 100.0, 101.0)).unwrap());
            w.flush().unwrap();
        }
        let dir = idx_dir(&root, t(701));
        assert_eq!(list_shards(&dir, "idx").unwrap().len(), 2);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cached_day_window_routes_identically_across_rollover() {
        // Regression for the ITEM-7 same-day fast path: an in-day record, a
        // rollover, and another in-day record on the new day must each route
        // to the correct UTC shard exactly as the per-record chrono path did.
        let root = std::env::temp_dir().join("nxr_shard_daywindow_test");
        let _ = fs::remove_dir_all(&root);
        let day1 = t_recent_day_start() - MS_PER_DAY;
        let day2 = day1 + MS_PER_DAY;
        {
            let mut w = IdxShardWriter::open(&root, t(704), true).unwrap();
            // day1 first (chrono path: no window yet) → shard A
            assert!(w.append(&rec(day1, 100.0, 101.0)).unwrap());
            // day1 mid (fast path in-window) price move → same shard A
            assert!(w.append(&rec(day1 + MS_PER_HOUR, 100.5, 101.5)).unwrap());
            // day1 late edge (fast path, ts = end-1ms) price move → shard A
            assert!(w
                .append(&rec(day1 + MS_PER_DAY - 1, 100.6, 101.6))
                .unwrap());
            // day2 start (out-of-window → chrono path, new_day) → shard B
            assert!(w.append(&rec(day2, 100.6, 101.6)).unwrap());
            // day2 mid (fast path against refreshed window) → shard B
            assert!(w.append(&rec(day2 + MS_PER_HOUR, 100.7, 101.7)).unwrap());
            w.flush().unwrap();
        }
        let dir = idx_dir(&root, t(704));
        let shards = list_shards(&dir, "idx").unwrap();
        assert_eq!(shards.len(), 2, "two daily shards");
        let a = read_shard_aligned::<IndexRecord>(&shards[0].1).unwrap();
        let b = read_shard_aligned::<IndexRecord>(&shards[1].1).unwrap();
        assert_eq!(a.len(), 3, "day1 shard has its 3 records");
        assert_eq!(b.len(), 2, "day2 shard has its 2 records");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn seed_from_tail_survives_restart() {
        let root = std::env::temp_dir().join("nxr_shard_restart_test");
        let _ = fs::remove_dir_all(&root);
        let t0 = t_recent_day_start();
        {
            let mut w = IdxShardWriter::open(&root, t(702), true).unwrap();
            w.append(&rec(t0, 100.0, 101.0)).unwrap();
            w.flush().unwrap();
        }
        {
            // Restart: same quote should be gated (seeded from tail), not re-written.
            // +100ms keeps us well under SENTINEL_INTERVAL_MS so no sentinel fires.
            let mut w = IdxShardWriter::open(&root, t(702), true).unwrap();
            assert!(!w.append(&rec(t0 + 100, 100.0, 101.0)).unwrap());
            w.flush().unwrap();
        }
        let dir = idx_dir(&root, t(702));
        let recs = read_shard_aligned::<IndexRecord>(&list_shards(&dir, "idx").unwrap()[0].1).unwrap();
        assert_eq!(recs.len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    /// Regression test for the boot-time OOM fix: `read_shard_tail` must
    /// recover the same last record a full `read_shard_aligned` read would,
    /// while only ever reading a small window from the end of the file -
    /// the whole point is NOT reading the full (potentially multi-MB) shard
    /// just to seed restart state from its last record.
    #[test]
    fn read_shard_tail_matches_full_read_on_a_large_shard() {
        let root = std::env::temp_dir().join("nxr_shard_tail_read_test");
        let _ = fs::remove_dir_all(&root);
        let t0 = t_recent_day_start();
        {
            let mut w = IdxShardWriter::open(&root, t(705), true).unwrap();
            // Distinct bid/ask each row so the delta gate keeps all of them -
            // need a shard meaningfully larger than the tail window below.
            for i in 0..200i64 {
                let px = 100.0 + i as f64 * 0.01;
                w.append(&rec(t0 + i * 100, px, px + 1.0)).unwrap();
            }
            w.flush().unwrap();
        }
        let dir = idx_dir(&root, t(705));
        let path = list_shards(&dir, "idx").unwrap()[0].1.clone();

        let full = read_shard_aligned::<IndexRecord>(&path).unwrap();
        assert_eq!(full.len(), 200, "sanity: all 200 distinct rows kept");

        let tail = read_shard_tail::<IndexRecord>(&path, TAIL_SEED_RECORDS).unwrap();
        assert!(!tail.is_empty());
        let tail_bid = tail.last().unwrap().index.bid;
        let full_bid = full.last().unwrap().index.bid;
        assert_eq!(
            tail_bid, full_bid,
            "tail read must recover the same last record as a full read"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Regression test for the seek-alignment bug found in code review: a
    /// torn trailing write (crash mid-append, `file_len % stride != 0`) must
    /// NOT shift the tail-read window off a record boundary. Before the fix,
    /// seeking off the raw (torn) file length reinterpreted the tail of the
    /// last whole record spliced with the torn partial one as one bogus
    /// record - exactly the state a crash-then-restart leaves on disk,
    /// since `AppendLog`'s own truncate-on-open healing hasn't run yet at
    /// the point restart-seeding calls `read_shard_tail`.
    #[test]
    fn read_shard_tail_heals_torn_trailing_write_on_large_shard() {
        let root = std::env::temp_dir().join("nxr_shard_tail_torn_test");
        let _ = fs::remove_dir_all(&root);
        let t0 = t_recent_day_start();
        {
            let mut w = IdxShardWriter::open(&root, t(707), true).unwrap();
            for i in 0..200i64 {
                let px = 100.0 + i as f64 * 0.01;
                w.append(&rec(t0 + i * 100, px, px + 1.0)).unwrap();
            }
            w.flush().unwrap();
        }
        let dir = idx_dir(&root, t(707));
        let path = list_shards(&dir, "idx").unwrap()[0].1.clone();

        let full = read_shard_aligned::<IndexRecord>(&path).unwrap();
        let last_whole_bid = full.last().unwrap().index.bid;

        // Simulate a crash mid-append: a partial record's worth of garbage
        // bytes trailing the last whole one, same as an OS-level torn write.
        let stride = std::mem::size_of::<IndexRecord>();
        {
            let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(&vec![0xAAu8; stride / 2]).unwrap();
        }

        let tail = read_shard_tail::<IndexRecord>(&path, TAIL_SEED_RECORDS).unwrap();
        let tail_bid = tail.last().unwrap().index.bid;
        assert_eq!(
            tail_bid, last_whole_bid,
            "torn trailing bytes must be healed away, not reinterpreted as a bogus record"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// A shard smaller than the requested tail window must fall back to
    /// reading the whole (small) file correctly, not error or truncate.
    #[test]
    fn read_shard_tail_handles_file_smaller_than_window() {
        let root = std::env::temp_dir().join("nxr_shard_tail_small_test");
        let _ = fs::remove_dir_all(&root);
        let t0 = t_recent_day_start();
        {
            let mut w = IdxShardWriter::open(&root, t(706), true).unwrap();
            w.append(&rec(t0, 100.0, 101.0)).unwrap();
            w.append(&rec(t0 + 100, 100.5, 101.5)).unwrap();
            w.flush().unwrap();
        }
        let dir = idx_dir(&root, t(706));
        let path = list_shards(&dir, "idx").unwrap()[0].1.clone();

        // Window (10 records) far larger than the actual file (2 records).
        let tail = read_shard_tail::<IndexRecord>(&path, 10).unwrap();
        assert_eq!(tail.len(), 2);
        let (bid0, bid1) = (tail[0].index.bid, tail[1].index.bid);
        assert_eq!(bid0, 100.0);
        assert_eq!(bid1, 100.5);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sentinel_emitted_after_interval_when_quote_unchanged() {
        // R1 C2: a quiet market (no quote change) must still emit a sentinel
        // row every SENTINEL_INTERVAL_MS so the audit can distinguish quiet
        // from outage. Caller's record is NOT mutated — a copy is written
        // with FLAG_HEARTBEAT_SENTINEL set.
        let root = std::env::temp_dir().join("nxr_shard_sentinel_test");
        let _ = fs::remove_dir_all(&root);
        let t0 = t_recent_day_start();
        {
            let mut w = IdxShardWriter::open(&root, t(704), true).unwrap();
            assert!(w.append(&rec(t0, 100.0, 101.0)).unwrap()); // first: written
            // Half-interval later, unchanged quote → still gated, no sentinel.
            assert!(!w
                .append(&rec(t0 + SENTINEL_INTERVAL_MS / 2, 100.0, 101.0))
                .unwrap());
            // Full-interval later, unchanged quote → sentinel emitted.
            assert!(w
                .append(&rec(t0 + SENTINEL_INTERVAL_MS, 100.0, 101.0))
                .unwrap());
            w.flush().unwrap();
        }
        let dir = idx_dir(&root, t(704));
        let recs =
            read_shard_aligned::<IndexRecord>(&list_shards(&dir, "idx").unwrap()[0].1).unwrap();
        assert_eq!(recs.len(), 2);
        // First record: real, no flag.
        let f0 = recs[0].index.flags;
        assert_eq!(f0 & FLAG_HEARTBEAT_SENTINEL, 0);
        // Second record: sentinel.
        let f1 = recs[1].index.flags;
        assert_eq!(f1 & FLAG_HEARTBEAT_SENTINEL, FLAG_HEARTBEAT_SENTINEL);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn future_ts_rejected() {
        // R1 H1: future ts > now+60s is a hard error (mis-routes shard date).
        let root = std::env::temp_dir().join("nxr_shard_future_ts_test");
        let _ = fs::remove_dir_all(&root);
        let mut w = IdxShardWriter::open(&root, t(705), true).unwrap();
        let future = crate::now_ms() as i64 + 5 * MS_PER_MIN; // +5min
        let r = rec(future, 100.0, 101.0);
        assert!(w.append(&r).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn shard_stream_round_trip() {
        // ShardStream<IndexRecord> must round-trip a multi-page shard 1:1.
        let root = std::env::temp_dir().join("nxr_shard_stream_test");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let p = root.join("2024-05-21.idx");
        let mut all = Vec::new();
        // 8200 records ⇒ exceeds the 4096-record refill page, exercises refill().
        for i in 0..8200i64 {
            let r = rec(1_716_249_600_000 + i * 1000, 100.0 + (i % 7) as f64, 101.0 + (i % 7) as f64);
            all.extend_from_slice(bytemuck::bytes_of(&r));
        }
        fs::write(&p, &all).unwrap();
        let mut stream = ShardStream::<IndexRecord>::open(&p).unwrap();
        let mut n = 0usize;
        while let Some(r) = stream.next().unwrap() {
            assert_eq!(r.shard_ts_ms(), 1_716_249_600_000 + (n as i64) * 1000);
            n += 1;
        }
        assert_eq!(n, 8200);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn manifest_refresh_kind_rescans_and_merges() {
        // refresh_kind drops stale entries for the matching extension, re-adds
        // fresh ones from disk, and merges the kind into the comma-joined field.
        let root = std::env::temp_dir().join("nxr_manifest_refresh_test");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        // Write two .idx shards.
        let d1 = NaiveDate::from_ymd_opt(2024, 5, 21).unwrap();
        let d2 = NaiveDate::from_ymd_opt(2024, 5, 22).unwrap();
        let r1 = rec(1_716_249_600_000, 100.0, 101.0);
        let r2 = rec(1_716_249_600_000 + 86_400_000, 102.0, 103.0);
        fs::write(shard_path(&root, d1, "idx"), bytemuck::bytes_of(&r1)).unwrap();
        fs::write(shard_path(&root, d2, "idx"), bytemuck::bytes_of(&r2)).unwrap();
        let mut m = Manifest::new("X".into(), 1, "");
        m.refresh_kind::<IndexRecord>(&root, "idx").unwrap();
        assert_eq!(m.shards.len(), 2);
        assert_eq!(m.kind, "idx");
        // Re-running should be idempotent.
        m.refresh_kind::<IndexRecord>(&root, "idx").unwrap();
        assert_eq!(m.shards.len(), 2);
        assert_eq!(m.kind, "idx");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn set_shards_batch_matches_sequential_upsert() {
        // The batch builder must produce a manifest identical to feeding the
        // same entries (incl. a duplicate-date replacement) to upsert one by one.
        let mk = |date: &str, first: i64, last: i64, n: u64| ShardEntry {
            date: date.to_string(),
            first_ts: first,
            last_ts: last,
            n_records: n,
            size_bytes: n * 56,
            sha256: format!("h{date}{n}"),
        };
        // Out-of-order input with a duplicate date (later one wins).
        let input = vec![
            mk("2024-05-22", 200, 299, 2),
            mk("2024-05-20", 0, 99, 1),
            mk("2024-05-21", 100, 199, 1),
            mk("2024-05-21", 100, 199, 9), // duplicate date → replaces above
        ];
        let mut seq = Manifest::new("X".into(), 1, "idx");
        for e in input.clone() {
            seq.upsert(e);
        }
        let mut batch = Manifest::new("X".into(), 1, "idx");
        batch.set_shards_batch(input);
        assert_eq!(batch.shards.len(), seq.shards.len());
        for (a, b) in batch.shards.iter().zip(seq.shards.iter()) {
            assert_eq!(a.date, b.date);
            assert_eq!(a.first_ts, b.first_ts);
            assert_eq!(a.last_ts, b.last_ts);
            assert_eq!(a.n_records, b.n_records);
            assert_eq!(a.sha256, b.sha256);
        }
        assert_eq!(batch.first_ts, seq.first_ts);
        assert_eq!(batch.last_ts, seq.last_ts);
        // Duplicate date resolved to the LATER entry (n=9) in both.
        let d21 = batch.shards.iter().find(|s| s.date == "2024-05-21").unwrap();
        assert_eq!(d21.n_records, 9);
    }

    #[test]
    fn bar_shard_writer_roundtrip() {
        // BarShardWriter must round-trip Bar records 1:1 through open / append /
        // reopen — and the seed_from_tail path must let a restart continue
        // writing into the same daily shard instead of starting fresh.
        use crate::mitch::bar::Bar;
        let root = std::env::temp_dir().join("nxr_bar_shard_writer_roundtrip");
        let _ = fs::remove_dir_all(&root);
        let t0 = t_recent_day_start();
        let mut bars: Vec<Bar> = Vec::new();
        {
            let mut w = BarShardWriter::open(&root, t(900), "s10").unwrap();
            for i in 0..5i64 {
                let ts = t0 + i * 10_000; // 10 s buckets
                let mts = crate::mitch::timestamp::from_epoch_ms(ts);
                let b = Bar::new_ohlcv(
                    mts, mts,
                    100.0 + i as f64,
                    100.5 + i as f64,
                    99.5 + i as f64,
                    100.25 + i as f64,
                    1, 1, 1,
                );
                w.append(&b).unwrap();
                bars.push(b);
            }
            w.flush().unwrap();
        }
        // Reopen: shards should already exist, last_ts_ms reports the last bar.
        let w2 = BarShardWriter::open(&root, t(900), "s10").unwrap();
        let last = w2.last_ts_ms().unwrap();
        assert_eq!(last, Some(t0 + 4 * 10_000));
        drop(w2);
        // Direct shard read must match the written sequence byte-for-byte.
        let dir = bars_dir(&root, t(900));
        let shards = list_shards(&dir, "s10").unwrap();
        assert_eq!(shards.len(), 1);
        let recs = read_shard_aligned::<Bar>(&shards[0].1).unwrap();
        assert_eq!(recs.len(), 5);
        for (a, b) in recs.iter().zip(bars.iter()) {
            // Bar derives PartialEq, compare full struct (incl. enrichment).
            assert_eq!(a, b);
        }
        // Manifest must have a single entry for this date with n_records=5.
        let m = read_manifest(&manifest_path(&dir)).unwrap().unwrap();
        assert_eq!(m.shards.len(), 1);
        assert_eq!(m.shards[0].n_records, 5);
        assert!(m.kind.contains("s10"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn torn_trailing_record_is_healed() {
        let root = std::env::temp_dir().join("nxr_shard_torn_test");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let p = root.join("2024-05-21.idx");
        let good = rec(1_716_249_600_000, 100.0, 101.0);
        let mut bytes = bytemuck::bytes_of(&good).to_vec();
        bytes.extend_from_slice(&[0u8; 20]); // torn partial record
        fs::write(&p, &bytes).unwrap();
        let recs = read_shard_aligned::<IndexRecord>(&p).unwrap();
        assert_eq!(recs.len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn append_routed_persists_real_close_ts() {
        use crate::mitch::bar::{Bar, BarKind};
        use crate::mitch::timestamp;

        let root = std::env::temp_dir().join("nxr_shard_append_routed_test");
        let _ = fs::remove_dir_all(&root);
        let close_ms = t_recent_day_start() + 3_500; // < 4s brick → would invert if shifted
        let route_ms = close_ms - ROLLOVER_SHIFT_MS_RENKO;
        let mts_open = timestamp::from_epoch_ms(close_ms - 1_000);
        let mts_close = timestamp::from_epoch_ms(close_ms);
        let bar = Bar::new_ohlcv(mts_open, mts_close, 100.0, 100.1, 99.9, 100.05, 1, 1, 5);
        let mut routed = bar;
        routed.kind = BarKind::Renko as u8;

        {
            let mut w = BarShardWriter::open(&root, t(704), "renko").unwrap();
            w.append_routed(&routed, route_ms).unwrap();
            w.flush().unwrap();
        }

        let dir = bars_dir(&root, t(704));
        let shards = list_shards(&dir, "renko").unwrap();
        assert_eq!(shards.len(), 1);
        let recs = read_shard_aligned::<Bar>(&shards[0].1).unwrap();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].close_time_ms(), close_ms);
        assert!(recs[0].open_time_ms() <= recs[0].close_time_ms());
        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod storable_tests {

    /// 09-30 audit: signers wrote `AUD/USDC`, core `QQQ/USDT`, `GHO/USDT`.
    /// Default USD plus one override (`GER40` → EUR) is the whole policy.
    #[test]
    fn only_the_policy_quote_stores() {
        let mut policy = crate::pipeline_config::StorageYml::default();
        policy.storage_quote_overrides.insert("GER40".into(), "EUR".into());
        let o = |s: &str| policy.orientation(crate::resolve_ticker_id(s));
        for fwd in ["BTC/USD", "MON/USD", "EUR/USD", "NVDA/USD", "XAU/USD", "QCAD/USD", "GER40/EUR"] {
            assert_eq!(o(fwd), Some(true), "{fwd}");
        }
        for inv in ["USD/JPY", "USD/KRW"] {
            assert_eq!(o(inv), Some(false), "{inv}");
        }
        for no in ["USD/USDC", "USD/GER40", "AUD/USDC", "CAD/USDC", "QQQ/USDT", "GHO/USDT", "BTC/USDT", "BTC/EUR", "EUR/GBP", "USDT/BRL", "ETH/BTC", "GER40/USD", "HK50/HKD"] {
            assert_eq!(o(no), None, "{no}");
        }
    }
}


#[cfg(test)]
mod venue_stamp_tests {
    use super::*;
    use mitch::header::MitchHeader;
    use mitch::common::message_type;

    /// Header time is the 2010-based u48 mts: pre-2010 epoch ms saturate to 0, so fixtures sit past 2010.
    const QUOTE_MS: i64 = mitch::timestamp::EPOCH_MS + 1_000_000;

    fn hdr(flags: u8, reserved: [u8; 4]) -> MitchHeader {
        let mut h = MitchHeader::new(message_type::INDEX, 42, mitch::timestamp::from_epoch_ms(QUOTE_MS), 1);
        h.flags |= flags;
        h._reserved = reserved;
        h
    }

    /// New forwarder -> new seat: venue time and the 16-bit send delta both round-trip.
    #[test]
    fn new_frame_round_trips() {
        let (now, quote, venue) = (5_000_000u64, QUOTE_MS as u64, QUOTE_MS - 40);
        let h = hdr(FLAG_VENUE_STAMP, venue_stamp(now, quote, venue));
        let packed = h.pack();
        let back = MitchHeader::unpack(&packed).unwrap();
        assert_eq!(venue_ms(back.flags, back._reserved, quote as i64), Some(venue));
        assert_eq!(send_core_delta_hdr(back.flags, back._reserved, now + 7), Some(7));
        assert_eq!(back.provider_id(), 42, "routing unchanged");
        assert_eq!(mitch::timestamp::to_epoch_ms(back.get_timestamp()), quote as i64, "quote time unchanged");
    }

    /// Old forwarder -> new seat: no flag, no venue time, legacy 32-bit stamp still works.
    #[test]
    fn old_frame_has_no_venue_stamp() {
        let stamp = (1_000_000u32).to_le_bytes();
        let h = hdr(0, stamp);
        let back = MitchHeader::unpack(&h.pack()).unwrap();
        assert_eq!(venue_ms(back.flags, back._reserved, 1_000_000), None);
        assert_eq!(send_core_delta_hdr(back.flags, back._reserved, 1_000_007), Some(7));
    }

    /// New frame -> OLD seat decoder: the header still unpacks, routing and quote time are
    /// untouched, and the old 32-bit stamp read is merely wrong (a metric, not a parse).
    #[test]
    fn new_frame_parses_on_old_seat() {
        let h = hdr(FLAG_VENUE_STAMP, venue_stamp(5_000_000, QUOTE_MS as u64, QUOTE_MS - 100));
        let packed = h.pack();
        let old = MitchHeader::unpack(&packed).unwrap();
        assert_eq!(old.provider_id(), 42);
        assert_eq!(mitch::timestamp::to_epoch_ms(old.get_timestamp()), QUOTE_MS);
        // The old decoder compares the whole reserved word; it never errors.
        let _ = old._reserved;
    }

    /// A frame with no reserved bytes at all (very old forwarder) reads "no stamp".
    #[test]
    fn absent_stamp_is_none() {
        let h = hdr(0, [0; 4]);
        assert_eq!(send_core_delta_hdr(h.flags, h._reserved, 9_999), None);
        assert_eq!(venue_ms(h.flags, h._reserved, 9_999), None);
    }
}
