//! Cross-provider composite: the ONE place provider legs are weighted.
//!
//! Level 2 of the two-level aggregation pipeline:
//!   Level 1: raw ticks -> per-provider Index (via `TickAccumulator`)
//!   Level 2: per-provider Indexes -> cross-provider composite (this module)
//!
//! ## Weight of leg `v` ([`Kernel`], [`compute_vwap_at`])
//!
//! ```text
//! w_v = b_v · r_v · s_ref² / (s_v² + σ²·τ_v + ρ_v) · (1 − τ_v / τ_evict)
//! shares = w / Σw, unmapped bloc bounded, water-filled at w_max(n_eff)
//! ```
//!
//! - `b_v`: evidence, the venue's volume weight (`ticker-params.json`,
//!   median venue = 1.0).
//! - `r_v`: join ramp, `(age since join) / (3·ema_ipi)` in `[1e-3, 1]`: a
//!   leg entering 3 bp off a stable mark fades in instead of stepping it.
//! - `s_v²`: the quote's own noise, relative half-spread floored per class
//!   (`s_min`), so a razor-thin book cannot claim infinite precision.
//! - `σ²·τ_v`: how far the price can have moved since the leg was last
//!   CONFIRMED, `τ_v` floored at the leg's own cadence (`ema_ipi_secs`, at most
//!   half the eviction age): weight is flat between normal confirmations and
//!   decays only past them, so the mark does not hop to the last leg that
//!   confirmed. `σ` = max(measured `.vol` sigma, class floor) per √s.
//! - `ρ_v`: the caller's measured disagreement of the leg, relative² (0 for a
//!   venue book): it lowers the leg's share, never `n_eff`, `s_ref`, `τ_evict`
//!   or the cap value.
//!
//! **Confirmation clock.** `τ_v` runs from `last_update`, stamped by every
//! frame the core admits: a new price, or a forwarder re-affirm of an
//! unchanged one (`shard::FLAG_REAFFIRM`, sent only on proof the book is live:
//! venue sequence advanced or size moved, indefinitely; venue-wide activity,
//! only 300 s pegged / 30 s otherwise past the last price change). Price
//! change is not liveness; confirmation is.
//!
//! **Carried legs.** A frameless forwarder re-send (`shard::FLAG_CARRY`) moves
//! `live_at` only, whatever the configuration: `last_update` stays the last REAL
//! frame, so every age reader (kernel, corpse filters, signers, reporting) sees
//! the true age. From the first carry to the next real frame a leg with a
//! [`CarryCfg`] is carried: its liveness runs on `live_at` (it fades `stale` after
//! the carries stop) and its eviction age is `carry.secs`, a hard ceiling. Two
//! sets of other legs judge it, both limited to legs whose last real frame is newer
//! than its own and both needing `carry.min_peers` members:
//!
//! - EJECTORS: any such leg, carried or dark included. Their base-weighted median is
//!   the reference (on the long path, only the HOLDERS' median, so a heavy dark leg at the
//!   old price cannot shield a frozen one); the carried leg keeps full presence within `carry.tol` of it and
//!   loses it linearly to 0 at `carry.zero`, and stays out until its own next real
//!   frame.
//! - HOLDERS: such legs that are not carried and younger than `stale`. Only they
//!   keep the leg on the long path (flat to 85% of `carry.secs`, then linear to 0,
//!   with no diffusion growth meanwhile). Without them it is held for the short
//!   `carry.lone` window only (flat to half of it, then linear to 0), whatever
//!   window the forwarder carried it for.
//!
//! The state outlives the carries, so a leg evicted at the ceiling does not
//! return when they stop. Without `carry.secs` a carry changes no weight: the leg
//! ages by diffusion from its real age.
//!
//! **Liveness** ([`freshness`]), one test for `n` and `active_count`: 1 inside
//! half the window, linear to 0 at `min(stale, τ_evict)`; `stale/2` is one
//! re-affirm interval of a live book.
//!
//! **Eviction.** `τ_evict = max((4·s_ref)² / σ², stale/2)`: a leg is dropped
//! once it can have diffused four typical half-spreads (`s_ref` =
//! base-weighted mean `s_v`), never inside one re-affirm interval, or once `τ_v`
//! passes the class backstop. The taper reaches 0 at `τ_evict`, so leaving
//! never steps the mark. An all-stale set has no weight to make a mark from.
//!
//! **Unmapped bloc.** Legs with no volume evidence (`mapped = false`) hold at
//! most `FRAC/(1+FRAC)` of the FINAL shares while the mapped mass is present;
//! the bound relaxes with that presence (freshness × ramp), so a dying mapped
//! venue is never held up by it. No mapped leg: no bound.
//!
//! **Cap.** The ONE concentration rule of the pipeline ([`Concentration`]):
//! every live leg is held to `w_max(n)`, `n = n_eff = (Σx)²/Σx²` over the
//! evidence legs (mapped, else all; never injected), `x = min(b, anom_k) ·
//! freshness · ramp`. Clipping at `anom_k` (median = 1) stops one wash-volume
//! venue from reading as single-source; `n_eff` stops dust venues from
//! inflating `n` and lowering the cap. The excess goes only to evidence legs,
//! in proportion to `w · freshness`: unmapped legs and legs past `stale` never
//! receive it, so the cap never holds a dying leg up.
//!
//! **`ci`.** Share-weighted cross-venue disagreement in quadrature with each
//! leg's half-spread × min(√(τ/ipi), 3), floored at the composite
//! half-spread. Deliberately on the pre-kernel scale: the BTR keeper's 25 bp
//! ci-spike trigger and the signer ceilings are calibrated to it.
//!
//! `confidence`: `active_count` (live, not injected) and bit 7 = final share
//! of those legs `>= FRESH_WEIGHT_SHARE_FLOOR`, read by the signed-quote gates.

// Time source: `coarsetime::Instant` is `repr(transparent) u64` with
// `derive(Copy)`, which lets `ProviderEntry` itself be `Copy` on the hot
// aggregator path. Millisecond resolution is enough for every age here.
/// Re-exported with [`Instant`]: a replay or test advances a simulated clock with it.
pub use coarsetime::Duration;
/// The clock [`ProviderEntry::last_update`] is stamped in. Re-exported so a
/// caller outside this crate can carry an observation instant around without a
/// direct `coarsetime` dependency: `coarse_now` alone is half the API, since a
/// struct field or a return type has to name the type.
pub use coarsetime::Instant;

use mitch::Index;

use crate::agg::is_valid_tick;

/// Smoothing factor for the inter-arrival time EMA.
/// alpha = 0.1 -> converges to true inter-arrival time after ~10 updates.
const IPI_ALPHA: f64 = 0.1;

/// A carried leg judged against live peers keeps full time factor to this share of its ceiling.
const CARRY_FLAT: f64 = 0.85;

/// Join ramp length in units of the leg's `ema_ipi_secs`.
const RAMP_IPI: f64 = 3.0;
/// Ramp floor: a lone joining leg still prices its ticker.
const RAMP_MIN: f64 = 1e-3;

/// Minimum price-presence factor for a leg to count as active (`confidence`
/// bits 0..7); core's live-coverage test uses the same bar.
pub const ACTIVE_PRESENCE: f64 = 0.5;

/// Liveness on the confirmation clock: 1 while `τ <= window/2`, linear to 0
/// at `window` (`min(stale, τ_evict)`; a live book re-affirms every stale/2).
#[inline]
pub fn freshness(tau: f64, window_secs: f64) -> f64 {
    (2.0 - 2.0 * tau / window_secs.max(f64::MIN_POSITIVE)).clamp(0.0, 1.0)
}

/// Per-ticker parameters of the price kernel (module header has the formula).
/// Class constants are `(σ floor bp/√min, s_min bp, backstop s)`; a measured
/// sigma can only raise `sigma` ([`Self::with_sigma`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Kernel {
    /// Diffusion, fraction of mid per √s: `max(realised, class floor)`.
    pub sigma: f64,
    /// Class floor of `sigma`: the shock threshold reads this (never the measured value), so every seat
    /// derives the same one.
    pub sigma_floor: f64,
    /// Half-spread floor, fraction of mid.
    pub s_min: f64,
    /// Backstop: a leg unconfirmed this long is evicted whatever its spread.
    pub horizon_secs: f64,
    /// Level = share-weighted median of leg mids, not the mean (pegged class).
    /// Pegged venues sit 0.5-2 bp apart at 1 bp ticks: a mean wanders between
    /// those levels as shares age, a median moves only when half the share
    /// reprices, and one venue cannot pull it at all.
    pub median: bool,
    /// Ceiling on any one evidence leg's final share, on top of `w_max(n)`,
    /// faded by the best presence among its PEER evidence legs:
    /// `1 − (1 − share_cap)·g_peer`. 1.0 = none.
    pub share_cap: f64,
}

/// A leg is dead once its price can have diffused this many reference
/// half-spreads since its last confirmation.
const EVICT_SPREADS: f64 = 4.0;

impl Kernel {
    /// `cexs.pegged` pairs (USD1/USDC, USDT/USD). σ 1.5 bp/√min: a held peg
    /// barely diffuses, so a confirmed flat book keeps its share for minutes.
    /// s_min 1 bp: one tick at 4 dp. Backstop 15 min; at a 1 bp book the
    /// diffusion bound evicts first (~7 min unconfirmed).
    pub const PEGGED: Self = Self { median: true, ..Self::class(1.5, 1.0, 900.0) };
    /// `cexs.crypto_majors` against a pegged quote (BTC/USDT, ETH/USD).
    /// σ 6 bp/√min, s_min 0.5 bp (sub-bp books), backstop 60 s.
    pub const MAJOR: Self = Self::class(6.0, 0.5, 60.0);
    /// Every other crypto pair. σ 20 bp/√min, s_min 2 bp, backstop 60 s.
    pub const ALT: Self = Self::class(20.0, 2.0, 60.0);
    /// FX, metals, commodities, equities (oracle relays). σ 2 bp/√min,
    /// s_min 0.5 bp, backstop 5 min: often one source, so it is kept through a
    /// relay gap. Weekend close is the closed-market handling upstream, not
    /// ageing.
    pub const FX_METAL: Self = Self::class(2.0, 0.5, 300.0);

    /// Class floors are quoted in bp per √minute.
    const fn class(sigma_bp_sqrt_min: f64, s_min_bp: f64, horizon_secs: f64) -> Self {
        // 1/√60.
        const PER_SQRT_MIN: f64 = 0.129_099_444_873_580_56;
        Self {
            sigma: sigma_bp_sqrt_min * 1e-4 * PER_SQRT_MIN,
            sigma_floor: sigma_bp_sqrt_min * 1e-4 * PER_SQRT_MIN,
            s_min: s_min_bp * 1e-4,
            horizon_secs,
            median: false,
            share_cap: 1.0,
        }
    }

    /// Class by MITCH wire bits alone, for a caller without the operator
    /// lists: a pair with a crypto leg ages as [`Self::ALT`], FX, metals,
    /// commodities and equities as [`Self::FX_METAL`].
    pub fn for_wire(ticker_id: u64) -> Self {
        use mitch::common::AssetClass::CR;
        let t = mitch::ticker::TickerId::from_raw(ticker_id);
        if t.base_asset_class() == CR || t.quote_asset_class() == CR {
            Self::ALT
        } else {
            Self::FX_METAL
        }
    }

    /// Set `sigma` from a measured value (fraction per √s), clamped to
    /// `[class floor, 10 × class floor]`: a quiet measurement never slows
    /// ageing below the floor, a garbage one cannot evict every leg at once.
    #[must_use]
    pub fn with_sigma(mut self, realised: f64) -> Self {
        if realised.is_finite() {
            self.sigma = realised.clamp(self.sigma, 10.0 * self.sigma);
        }
        self
    }

    /// Relative half-spread of a valid quote, floored at `s_min`.
    #[inline]
    fn spread(&self, e: &ProviderEntry) -> f64 {
        let (bid, ask) = (e.index.bid, e.index.ask);
        ((ask - bid) / (ask + bid)).max(self.s_min)
    }

    /// Confirmation age of an admissible leg: a valid tick inside the
    /// backstop. `None` = the leg is not part of this ticker's blend.
    #[inline]
    fn age(&self, e: &ProviderEntry, now: Instant) -> Option<f64> {
        let tau = now.duration_since(e.last_update).as_f64();
        (is_valid_tick(e.index.bid, e.index.ask) && tau <= self.horizon_secs).then_some(tau)
    }

    /// `(τ, taper / (s_v² + σ²τ_eff), τ_evict)` of a leg alive against `s_ref`,
    /// `None` past `τ_evict = max((EVICT_SPREADS·s_ref)²/σ², stale/2)`.
    /// `τ_eff = max(τ, min(ema_ipi, τ_evict/2))`: a leg is not younger than its
    /// own cadence, so its weight is flat between normal confirmations.
    #[inline]
    fn leg(
        &self,
        e: &ProviderEntry,
        now: Instant,
        s_ref: f64,
        stale: f64,
        peers: bool,
    ) -> Option<(f64, f64, f64)> {
        let (tau, t_eff, t_evict, var) = self.clocks(e, now, s_ref, stale)?;
        let s = self.spread(e);
        // A carried leg's time taper is its carry shape; its divergence factor is applied by the caller.
        let taper = if e.carried() { e.carry.time(t_eff, peers) } else { 1.0 - t_eff / t_evict };
        // With peers to judge it by, divergence prices a carried leg's staleness: the
        // diffusion term stays at the leg's cadence instead of growing with its real age.
        let t_var = if e.carried() && peers { 0.0 } else { t_eff };
        Some((tau, taper / (s * s + var * t_var + e.resid), t_evict))
    }

    /// `(τ, τ_eff, τ_evict, σ²)` of a live leg, the clocks behind [`Self::leg`].
    #[inline]
    fn clocks(&self, e: &ProviderEntry, now: Instant, s_ref: f64, stale: f64) -> Option<(f64, f64, f64, f64)> {
        let tau = self.age(e, now)?;
        let var = (self.sigma * self.sigma).max(f64::MIN_POSITIVE);
        // The BINDING bound: whichever of the diffusion age and the class
        // backstop comes first. Tapering against the diffusion bound alone let
        // a wide book (whose diffusion age runs past the backstop) leave at
        // full weight, which is exactly the step the taper exists to remove.
        let diffusion = ((EVICT_SPREADS * s_ref).powi(2) / var).max(0.5 * stale);
        // A carried leg's horizon is the carry window, whichever way that moves it.
        let t_evict = if e.carried() { e.carry.secs.max(0.5 * stale) } else { diffusion }
            .min(self.horizon_secs);
        let t_eff = tau.max(e.ema_ipi_secs.min(0.5 * t_evict));
        (t_eff <= t_evict).then_some((tau, t_eff, t_evict, var))
    }

    /// Kernel multipliers `(spread, age, sigma)` of a live leg with weight `w`:
    /// `spread = s_ref²/(s²+ρ)`, `sigma = (s²+ρ)/(s²+σ²τ_eff+ρ)`, `age` = taper ×
    /// join ramp, so `spread · age · sigma = w / base_weight`.
    fn factors(&self, e: &ProviderEntry, now: Instant, s_ref: f64, stale: f64, w: f64) -> (f64, f64, f64) {
        let Some((_, t_eff, t_evict, var)) = self.clocks(e, now, s_ref, stale) else {
            return (0.0, 0.0, 0.0);
        };
        let s = self.spread(e);
        let d0 = s * s + e.resid;
        let (k_spread, k_sigma) = (s_ref * s_ref / d0, d0 / (d0 + var * t_eff));
        let k_age = if e.base_weight > 0.0 {
            w / (e.base_weight * k_spread * k_sigma)
        } else {
            1.0 - t_eff / t_evict
        };
        (k_spread, k_age, k_sigma)
    }
}

/// Water-fill over `(raw share r, excess eligibility e, cap)`: `λ >= 0` such
/// that `Σ min(cap, r + λ·e) = 1`. `None` when capped excess has no eligible
/// home (every eligible leg capped, or none): the caller still CAPS every leg
/// and renormalises, so the cap is never skipped.
fn water_fill<I: Iterator<Item = (f64, f64, f64)> + Clone>(legs: I) -> Option<f64> {
    let mut lam = 0.0f64;
    loop {
        let (mut fixed, mut free_r, mut free_e) = (0.0f64, 0.0f64, 0.0f64);
        for (r, e, cap) in legs.clone() {
            if r + lam * e >= cap {
                fixed += cap;
            } else {
                free_r += r;
                free_e += e;
            }
        }
        let deficit = 1.0 - fixed - free_r;
        if deficit <= 1e-12 {
            return Some(lam);
        }
        if free_e <= 0.0 {
            return None;
        }
        let next = deficit / free_e;
        // The capped set only grows with λ, so this terminates in <= n rounds.
        if legs.clone().all(|(r, e, cap)| r + lam * e >= cap || r + next * e <= cap * (1.0 + 1e-12)) {
            return Some(next);
        }
        lam = next;
    }
}

/// `Σ unmapped final share <= FRAC · Σ mapped final share` while the mapped
/// mass is fresh. A bloc bound, not a per-leg constant: a small per-leg
/// fallback delists the tail and hands a lone mapped venue 93-98% of the mark,
/// and its right value depends on how many unmapped legs a ticker has. Adding
/// unmapped legs subdivides the bloc instead of growing it. 0.40 = the tail
/// holds at most ~29% (`0.4/1.4`). A fully unmapped ticker (every FX pair and
/// metal) has no bound. Env `NXR_UNMAPPED_BLOC_FRAC`, read once.
fn unmapped_bloc_frac() -> f64 {
    static F: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *F.get_or_init(|| {
        std::env::var("NXR_UNMAPPED_BLOC_FRAC")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(0.40)
    })
}

/// `cexs.concentration`: the ONE ceiling on a live leg's final share, by the
/// effective evidence count `n`, `w_max(n) = min(w_abs, w_floor + e^(-n·d))`.
///
/// Count-dependent because the danger flips with breadth: two sources where
/// one is shallow must not be forced toward 50/50 (a fixed 0.60 put 40% on the
/// shallow book), while twenty sources justify holding any one to ~1/4.
/// Defaults are the least-squares fit on the owner's points (1: 0.993,
/// 2: 0.95, 8: 0.352, 16: 0.277); this form cannot meet 2 and 8 together
/// (`y - y^4 <= 0.47 < 0.598` for `y = e^(-2d)`), so the fit splits the miss.
#[derive(Debug, Clone, Copy, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Concentration {
    /// Asymptotic floor as `n -> inf`.
    pub w_floor: f64,
    /// Diversification factor: decay rate per extra live leg.
    pub d: f64,
    /// Absolute maximum, binds at small `n`.
    pub w_abs: f64,
}

impl Default for Concentration {
    fn default() -> Self {
        Self {
            w_floor: 0.253,
            d: 0.228,
            w_abs: 0.99,
        }
    }
}

impl Concentration {
    /// Maximum final share of any one leg among `n >= 1` effective legs.
    #[inline]
    pub fn w_max(&self, n: f64) -> f64 {
        (self.w_floor + (-n.max(1.0) * self.d).exp()).min(self.w_abs)
    }

    /// `0 <= w_floor < w_abs <= 1`, `d > 0`, all finite, and `w_max(n) >= 1/n`
    /// for every `2 <= n <= 64` (below it the cap cannot be met: forced equal
    /// split). One leg is single-source and keeps its whole share.
    pub fn validate(&self) -> Result<(), String> {
        let ok = self.w_floor >= 0.0
            && self.w_floor < self.w_abs
            && self.w_abs <= 1.0
            && self.d.is_finite()
            && self.d > 0.0
            && (2..=64).all(|n| self.w_max(n as f64) >= 1.0 / n as f64);
        if ok {
            Ok(())
        } else {
            Err(format!(
                "cexs.concentration {self:?}: need 0 <= w_floor < w_abs <= 1, d > 0, \
                 w_max(n) >= 1/n for 2 <= n <= 64"
            ))
        }
    }

    /// The runtime config's block, read once; defaults when unreadable. An
    /// invalid block is refused at boot (`registry_gate`).
    pub fn get() -> Self {
        static C: std::sync::OnceLock<Concentration> = std::sync::OnceLock::new();
        *C.get_or_init(|| {
            use crate::pipeline_config::{ConfigHint, PipelineYml};
            PipelineYml::load_default(ConfigHint::Runtime)
                .map(|p| p.cexs.concentration)
                .ok()
                .filter(|c| c.validate().is_ok())
                .unwrap_or_else(|| {
                    tracing::warn!("cexs.concentration unreadable or invalid: defaults");
                    Concentration::default()
                })
        })
    }
}

/// `anom_k` (`NXR_ANOMALY_VOL_RATIO`): a base weight counts at most this many
/// median venues in `n`. Base weights are median-normalised, so the clip is
/// `anom_k · median`. Read once.
fn n_clip() -> f64 {
    static K: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *K.get_or_init(|| crate::config::NxrConfig::from_env().anomaly_vol_ratio.max(1.0))
}

/// Per-ticker weight-composition diagnostics, computed for free inside
/// [`compute_vwap_at`] and surfaced through [`WeightCache::weight_profile`].
///
/// Exists because there was NO per-ticker weight visibility: `/metrics`
/// counted weight-map misses per provider and nothing published what the legs
/// actually ended up worth, so the effect of a weight-policy change could only
/// be reconstructed offline. Both fields are measured on the FINAL blend
/// shares (kernel, bloc bound, water-fill cap), i.e. on real composite
/// influence rather than on the configured inputs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WeightProfile {
    /// Share of the blend held by the single heaviest leg, in `[0, 1]`.
    /// 1.0 means the composite is a single-venue mark.
    pub top_weight_share: f64,
    /// Effective venue count `(Σw)² / Σw²`. Equals N for N equal legs and
    /// collapses toward 1 as one leg takes over.
    pub n_eff: f64,
    /// Weighted cross-venue dispersion of provider mids, as a FRACTION of the
    /// composite mid (`sigma_disagree / vwap_mid`). The `Index::ci` term that
    /// measures the market rather than this node's polling — `ci` also carries
    /// a staleness widening and a half-spread floor, neither of which belongs
    /// in a published confidence. Paired with `n_eff` it becomes a standard
    /// error of the mean; alone it is a population std-dev and grows with
    /// breadth.
    pub dispersion: f64,
    /// Strength of the index shock behind this composite: 0 = none, 1 = full.
    pub shock_strength: f64,
    /// Largest FINAL share after the shock blend (0 = no shock). Reported apart
    /// from [`Self::top_weight_share`], which stays measured on the unshocked
    /// weights so the shock can never claim credit for a cap it did not move.
    pub shock_top_share: f64,
}

/// The cap that bound a leg's final share in [`compute_vwap_profiled_into`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bound {
    None,
    /// Held at `w_max(n)` by the water-fill.
    Wmax,
    /// Scaled down with the unmapped bloc.
    UnmappedBloc,
}

/// One entry's final weight from [`compute_vwap_profiled_into`]. Row `i` is
/// entry `i`; an invalid or evicted entry reads all zero, [`Bound::None`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LegShare {
    /// FINAL share of the blend (kernel, bloc bound, water-fill cap); the rows
    /// sum to 1 and their max is `WeightProfile::top_weight_share`.
    pub share: f64,
    /// Kernel multipliers, `k_spread · k_age · k_sigma = w / base_weight`.
    pub k_spread: f64,
    pub k_age: f64,
    pub k_sigma: f64,
    pub bound: Bound,
}

impl LegShare {
    const ZERO: Self = Self { share: 0.0, k_spread: 0.0, k_age: 0.0, k_sigma: 0.0, bound: Bound::None };
}

/// No-book effective-spread reconstruction (operator 2026-07-05): when the
/// composite has no real book (trades-only / honest_tick), the effective
/// half-spread = this K x cross-venue price dispersion (`sqrt(m2/w_sum)`).
/// Provisional 1.0 (full spread = 2 x dispersion) — the value measured as the
/// floor-bound majority of live records. Overridable via `NXR_SPREAD_DISAGREE_K`.
/// ponytail: provisional single global K; upgrade path = per-pair zero-intercept
/// regression of REAL live avg_spread_bps on 2 x dispersion over the post-heal
/// overlap (dispersion→spread map is per-pair; measured range K∈[1.6,2] full).
/// Read once (env parsed on first use) — this is on the per-cycle hot path.
fn disagree_to_half_spread_k() -> f64 {
    static K: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *K.get_or_init(|| {
        std::env::var("NXR_SPREAD_DISAGREE_K")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| *v >= 0.0 && v.is_finite())
            .unwrap_or(1.0)
    })
}

/// Scale factor for the sqrt-compressed CI u16 encoding.
///
/// Canonical definition lives in [`mitch::common::CI_SCALE`]; re-exported here
/// so existing `nxr_sdk::tdwap::CI_SCALE` call sites keep working without a
/// rename. See the mitch definition for encoding semantics.
pub use mitch::common::CI_SCALE;

/// Encode a confidence interval (micro basis points of mid) into the u16 wire format.
///
/// Formula: `encoded = round(sqrt(ci_ubp) * CI_SCALE)`, clamped to `[0, u16::MAX]`.
///
/// Square-root compression was chosen over `ln(1 + x)` because:
///  - Closed-form inverse is trivial: `(encoded / CI_SCALE)^2`.
///  - At low values, encoded grows linearly in sqrt, so adjacent bins remain
///    well-separated (e.g. 1 ubp -> 16, 4 ubp -> 32, 9 ubp -> 48).
///  - Variance / standard-deviation semantics: CI is a 1-sigma interval, and
///    combining independent sigmas goes as sqrt(sum of squares). Encoding in
///    sqrt space is natural for downstream ops (addition of variances).
#[inline]
pub fn encode_ci_ubp(ci_ubp: f64) -> u16 {
    mitch::common::ci_encode(ci_ubp)
}

/// Decode a u16 confidence interval back to micro basis points of mid.
/// Inverse of `encode_ci_ubp`.
#[inline]
pub fn decode_ci_ubp(encoded: u16) -> f64 {
    mitch::common::ci_decode(encoded)
}

/// Coarse monotonic "now" for callers outside this module that need to age
/// [`ProviderEntry::last_update`] (e.g. the sink's reject-median corpse
/// filter) without depending on `coarsetime` directly.
#[inline]
pub fn coarse_now() -> Instant {
    Instant::now()
}

/// The coarse clock backdated by `lateness_ms` — the observation instant for a
/// frame that waited somewhere (kernel receive queue) before we read it.
///
/// Exists so callers can stamp [`ProviderEntry::new_at`] / [`ProviderEntry::update_at`]
/// with FRAME time instead of drain time without taking a direct `coarsetime`
/// dependency, keeping the clock choice single-sourced in this module (the
/// module-level comment on the time source is the contract).
///
/// The caller is responsible for clamping `lateness_ms` to something plausible:
/// a value derived from an unvalidated wire timestamp can be absurd, and
/// backdating past the corpse-filter horizon is indistinguishable from dead.
#[inline]
pub fn coarse_now_backdated(lateness_ms: u64) -> Instant {
    // Saturates at the clock's origin: a node up for less than `lateness_ms` must not panic.
    coarse_now().checked_sub(Duration::from_millis(lateness_ms)).unwrap_or(Instant::from_u64(0))
}

/// Policy of a carried leg (`shard::FLAG_CARRY`, module header **Carried legs**).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CarryCfg {
    /// Hard time ceiling in seconds: a carried leg is evicted this long after its last
    /// real frame. 0 = never carried.
    pub secs: f64,
    /// A carried leg keeps full presence while it sits within `tol` (fraction of mid)
    /// of the live peers' median, and loses it linearly to 0 at `zero`.
    pub tol: f64,
    pub zero: f64,
    /// Divergence may only push a carried leg out when at least this many live peers
    /// agree on the reference (`reject_min_providers`: the core's own median veto
    /// needs as many); with fewer, only the time taper applies.
    pub min_peers: usize,
    /// Seconds a carried leg may be held when NO reference exists (fewer than `min_peers` newer
    /// legs), whatever window the forwarder carried it for: the short window. Linear to 0.
    pub lone: f64,
}

impl CarryCfg {
    pub const NONE: Self = Self { secs: 0.0, tol: 0.0, zero: 0.0, min_peers: 0, lone: 0.0 };

    /// Presence factor for a leg `div` (fraction of mid) away from the live peers.
    #[inline]
    fn divergence(&self, div: f64) -> f64 {
        ((self.zero - div) / (self.zero - self.tol).max(f64::MIN_POSITIVE)).clamp(0.0, 1.0)
    }

    /// Time factor at real age `tau`: flat to 85% of the ceiling then linear to 0 (peers
    /// to judge by), or flat to half the short `lone` window then linear to 0 at it (nobody to judge by).
    #[inline]
    fn time(&self, tau: f64, peers: bool) -> f64 {
        if peers {
            ((1.0 - tau / self.secs.max(f64::MIN_POSITIVE)) / (1.0 - CARRY_FLAT)).clamp(0.0, 1.0)
        } else {
            (2.0 * (1.0 - tau / self.lone.max(f64::MIN_POSITIVE))).clamp(0.0, 1.0)
        }
    }
}

/// Per-provider, per-ticker leg state.
///
/// Wraps a MITCH `Index` (the provider's latest aggregated quote) with the
/// fields the kernel and the liveness axis need. Forwarders aggregate raw
/// ticks locally (`TickAccumulator`) before sending to the sink.
///
/// All time-dependent operations accept an explicit `now: Instant`, so the
/// same struct is used by the live path (which passes `Instant::now()`) and
/// by backtest/replay consumers (which advance a simulated clock anchored at
/// the first observation). Wall-clock-convenience wrappers (`new`, `update`,
/// `inject`) call `Instant::now()` internally.
#[derive(Debug, Clone, Copy)]
pub struct ProviderEntry {
    /// Latest per-provider aggregate (MITCH canonical type).
    pub index: Index,
    /// Volume-normalized weight from ticker-params.json (1.0 = median exchange).
    pub base_weight: f64,
    /// Last CONFIRMATION: the frame time of the latest admitted frame, a new
    /// price or a re-affirm. The kernel's `τ` runs from here.
    pub last_update: Instant,
    /// Last LIVENESS proof: `last_update`, or a later frameless carry
    /// (`shard::FLAG_CARRY`). Never read as an age of the price.
    pub live_at: Instant,
    /// Carry policy (all zero = this leg is never carried). Set by the caller from
    /// `cexs.pegged_carry`.
    pub carry: CarryCfg,
    /// EMA of inter-arrival time in seconds (alpha = 0.1).
    /// Initialized to 5 s - crypto adapts down quickly, FX stays near actual cadence.
    pub ema_ipi_secs: f64,
    /// `true` when the latest value came from [`Self::inject_at`] (a
    /// triangulator injection rule) rather than from a provider frame.
    ///
    /// Injected legs are DERIVED, not observed: `inject_at` stamps
    /// `last_update = now` every cycle the product moves, so before this flag
    /// existed an injected leg was indistinguishable from a venue ticking at
    /// 10 Hz. That is how a composite whose real venues were all dead still
    /// reported `active_count > 0` and `fresh_weight_ok = true` — satisfying
    /// both liveness axes of the signed-quote gate on legs that never ticked
    /// (audit 2026-07-25; same class as the 11 h `provider_status: dead` /
    /// `status: fresh` incident).
    ///
    /// Injected legs still contribute their PRICE to the blend (the USDC→USDT
    /// bridge is a deliberate product feature) and still count in the
    /// fresh-weight DENOMINATOR, but they are excluded from `active_count` and
    /// from the fresh-weight NUMERATOR. A composite of entirely-injected legs
    /// therefore scores `active_count = 0` and `fresh_weight_share = 0` and
    /// fails both axes — which is the correct answer to "is there a live
    /// provider observation behind this mark".
    pub injected: bool,
    /// `true` when `base_weight` is evidence: a real `ticker-params.json`
    /// entry, or the explicit weight of a provider the volume survey never
    /// covers (oracle relays, brokers). `false` = the coverage fallback of a
    /// surveyed venue with no volume row. Splits the unmapped bloc bound and
    /// the water-fill eligibility in [`compute_vwap_at`]. Default `false`.
    pub mapped: bool,
    /// When this leg joined the blend; the join ramp runs from here. `None` =
    /// no ramp (a derived leg that is always present).
    pub joined: Option<Instant>,
    /// Silence before the latest frame, seconds. A gap past the leg's own
    /// eviction age means it was OUT of the blend and its return is a join,
    /// which the kernel ramps: the eviction age is the kernel's to know, so the
    /// gap is recorded here and judged there.
    pub last_gap_secs: f64,
    /// `ρ_v`: squared relative distance of the leg from its caller's
    /// reference, added to the kernel's variance. 0 = none measured.
    pub resid: f64,
    /// Liveness of the last frame REFUSED on price alone (peer-outlier / implied
    /// band). The venue is up and quoting; only its price is out of the blend.
    /// Read by the DISAGREEMENT floor and nothing else: never by
    /// [`Self::carried`], TDWAP, `live_n`, `min_active`, pegged sources or the
    /// coverage share. `reject_mid == 0` = no rejected frame since the last
    /// accepted one.
    pub reject_live_at: Instant,
    /// The mid of that rejected frame.
    pub reject_mid: f64,
    /// `last_update` when that rejected frame arrived: the window the reject is
    /// judged over starts at the venue's last ACCEPTED frame.
    pub reject_accepted_at: Instant,
    /// Exchange key (FNV-1a of the operator before the first `_`). 0 = unknown: such a leg
    /// never leads, never vetoes.
    pub exchange: u32,
    /// Latest venue EVENT time (epoch ms) for this leg; 0 = the frame carried none.
    /// Timing only: no venue stamp means the leg never leads or vetoes a shock.
    pub venue_ms: i64,
    /// Provider identity, so the shock's canonical order is a total order on every seat.
    pub provider_id: u16,
    /// Direction of the leg's last venue move (+1/-1/0), kept by the caller's ring past `W` so a
    /// held step still points the shock after its window move has aged out.
    pub move_dir: f64,
    /// The leg's own move over the shock window `W`, `ln(mid_now / mid_at(now−W))`,
    /// computed by the caller from its per-leg `(source_ts, mid)` ring. 0 = flat.
    /// Kept as an input so the SDK stays pure and every seat sees the same value.
    pub move_w: f64,
    /// The leg's signed PEAK move over the ring's `3·W` horizon and the venue time it was reached. The shock
    /// leads on the peak, so a leg that peaked keeps leading through a counter tick.
    pub peak_w: f64,
    pub peak_ms: i64,
    /// Venue-clock age of the newest venue frame (re-affirms count). `None` keeps the arrival age.
    pub venue_age: Option<Duration>,
}

impl ProviderEntry {
    /// Create from an Index (received from a forwarder or first flush).
    #[inline]
    pub fn new(index: Index, base_weight: f64) -> Self {
        Self::new_at(index, base_weight, Instant::now())
    }

    /// Create from an Index anchored at an explicit time (for simulated clocks).
    pub fn new_at(index: Index, base_weight: f64, now: Instant) -> Self {
        Self {
            index,
            base_weight,
            last_update: now,
            live_at: now,
            carry: CarryCfg::NONE,
            ema_ipi_secs: 5.0,
            injected: false,
            mapped: false,
            joined: Some(now),
            last_gap_secs: 0.0,
            resid: 0.0,
            reject_live_at: now,
            reject_mid: 0.0,
            reject_accepted_at: now,
            exchange: 0,
            venue_ms: 0,
            provider_id: 0,
            move_dir: 0.0,
            move_w: 0.0,
            peak_w: 0.0,
            peak_ms: 0,
            venue_age: None,
        }
    }

    /// Mark whether `base_weight` is evidence-backed (see [`Self::mapped`]).
    #[inline]
    #[must_use]
    pub const fn with_mapped(mut self, mapped: bool) -> Self {
        self.mapped = mapped;
        self
    }

    /// Replace the stored Index and update timing.
    #[inline]
    pub fn update(&mut self, index: Index) {
        self.update_at(index, Instant::now());
    }

    /// Replace the stored Index and update timing against an explicit clock.
    pub fn update_at(&mut self, index: Index, now: Instant) {
        // The cadence EMA and the join gap measure CONFIRMATION cadence (real frames and
        // carries): a quiet pegged book confirmed every 500 ms is not a 48 s leg.
        let gap = now.duration_since(self.live_at).as_f64();
        // A carried re-send proves liveness only: the price is as old as its last real frame.
        if index.flags & crate::shard::FLAG_CARRY != 0 {
            self.confirm(gap);
            self.live_at = self.live_at.max(now);
            return;
        }
        // `coarsetime::Instant::duration_since` saturates on underflow
        // (uses `u64::saturating_sub` internally), so the previous
        // `saturating_duration_since` → `duration_since` rename is safe.
        self.last_gap_secs = gap;
        self.confirm(gap);
        self.last_update = now;
        self.live_at = now;
        self.index = index;
        // An accepted price supersedes any rejected observation.
        self.reject_mid = 0.0;
        // A real provider frame supersedes any earlier injected value.
        self.injected = false;
    }

    #[inline]
    fn confirm(&mut self, gap_secs: f64) {
        self.ema_ipi_secs = IPI_ALPHA * gap_secs.clamp(1e-6, 300.0) + (1.0 - IPI_ALPHA) * self.ema_ipi_secs;
    }

    /// `true` once a frameless carry is newer than the last real frame, for a leg with a
    /// carry horizon. It stays true until the next real frame, so a leg the horizon
    /// evicted cannot come back when the carries stop. Without a horizon a carry changes
    /// no weight: the leg ages by diffusion from its real age.
    #[inline]
    pub fn carried(&self) -> bool {
        self.carry.secs > 0.0 && self.live_at > self.last_update
    }

    /// Directly set prices for injection/triangulation.
    /// Bypasses full Index replacement since injections produce one quote per cycle.
    #[inline]
    pub fn inject(&mut self, bid: f64, ask: f64, vbid: u32, vask: u32) {
        self.inject_at(bid, ask, vbid, vask, Instant::now());
    }

    /// Injection variant with an explicit clock.
    pub fn inject_at(&mut self, bid: f64, ask: f64, vbid: u32, vask: u32, now: Instant) {
        let ipi = now
            .duration_since(self.last_update)
            .as_f64()
            .clamp(1e-6, 300.0);
        self.ema_ipi_secs = IPI_ALPHA * ipi + (1.0 - IPI_ALPHA) * self.ema_ipi_secs;
        self.last_update = now;
        self.live_at = now;
        self.index.bid = bid;
        self.index.ask = ask;
        self.index.vbid = vbid;
        self.index.vask = vask;
        self.injected = true;
        self.reject_mid = 0.0;
    }
}

/// Cross-provider composite and confidence interval for one ticker (module
/// header: weight, eviction, cap, `ci`). `None` when no leg is alive.
///
/// `stale_threshold_secs` drives only the liveness axis; prices are aged by
/// `kernel`. Takes any `Clone` iterator over `&ProviderEntry` (slice,
/// `HashMap::values()`): it is walked a few times per call, never collected.
pub fn compute_vwap_at<'a, I>(
    ticker_id: u64,
    entries: I,
    stale_threshold_secs: f64,
    kernel: Kernel,
    now: Instant,
) -> Option<Index>
where
    I: IntoIterator<Item = &'a ProviderEntry>,
    I::IntoIter: Clone,
{
    compute_vwap_profiled_at(ticker_id, entries, stale_threshold_secs, kernel, now)
        .map(|(idx, _)| idx)
}

/// [`compute_vwap_at`] plus the per-ticker [`WeightProfile`]. Internal: the
/// profile reaches the aggregator through [`WeightCache::weight_profile`], so
/// it is never recomputed and never duplicates the weighting rules.
pub fn compute_vwap_profiled_at<'a, I>(
    ticker_id: u64,
    entries: I,
    stale_threshold_secs: f64,
    kernel: Kernel,
    now: Instant,
) -> Option<(Index, WeightProfile)>
where
    I: IntoIterator<Item = &'a ProviderEntry>,
    I::IntoIter: Clone,
{
    compute_vwap_profiled_into(ticker_id, entries, stale_threshold_secs, kernel, now, None)
}

/// [`compute_vwap_profiled_at`] that also writes one [`LegShare`] per entry
/// into `sink` (cleared first; left empty when the result is `None`). `None`
/// sink = the same arithmetic and no allocation.
pub fn compute_vwap_profiled_into<'a, I>(
    ticker_id: u64,
    entries: I,
    stale_threshold_secs: f64,
    kernel: Kernel,
    now: Instant,
    sink: Option<&mut Vec<LegShare>>,
) -> Option<(Index, WeightProfile)>
where
    I: IntoIterator<Item = &'a ProviderEntry>,
    I::IntoIter: Clone,
{
    composite_core(ticker_id, entries, stale_threshold_secs, kernel, now, sink)
}

/// The composite arithmetic of [`compute_vwap_profiled_into`]: plain weights only. The index shock is
/// applied by [`compute_vwap_shock_into`] on top of these final shares, so presence, `n_eff`, the
/// water-fill caps and the bloc bound here stay measured on the UNSHOCKED weights.
fn composite_core<'a, I>(
    ticker_id: u64,
    entries: I,
    stale_threshold_secs: f64,
    kernel: Kernel,
    now: Instant,
    mut sink: Option<&mut Vec<LegShare>>,
) -> Option<(Index, WeightProfile)>
where
    I: IntoIterator<Item = &'a ProviderEntry>,
    I::IntoIter: Clone,
{
    if let Some(s) = sink.as_deref_mut() {
        s.clear();
    }
    let entries = entries.into_iter();

    // Reference half-spread: base-weighted mean of the admissible legs' `s_v`.
    // It scales eviction, so "dead" means diffused past a few typical spreads
    // of THIS book, not of some other asset's.
    let (mut sb, mut b) = (0.0f64, 0.0f64);
    for e in entries.clone() {
        if kernel.age(e, now).is_some() {
            sb += e.base_weight * kernel.spread(e);
            b += e.base_weight;
        }
    }
    if b <= 0.0 {
        return None;
    }
    let s_ref = sb / b;
    let stale = stale_threshold_secs;

    // `(τ, presence, w)` of a live leg, `None` when evicted. Presence =
    // freshness (reaching 0 no later than eviction) × join ramp: it fades a leg
    // out of `n`, the bloc bound and the excess together. `s_ref²` keeps `w`
    // dimensionless; it cancels in the shares.
    // A carried leg is judged against every other leg whose LAST REAL FRAME is newer than its own
    // (carried or not: peers that moved and then went quiet are carried themselves, and still say
    // where the market went), weighted by base weight. Too few of them = no reference and only the
    // time taper applies; a reference that exists does not lapse until the leg has a real frame
    // of its own, so a diverged leg cannot come back when the peers go quiet.
    let peer_mid = |q: &ProviderEntry, live: bool| -> Option<f64> {
        let mut mids: Vec<(f64, f64)> = entries
            .clone()
            .filter(|e| !e.injected && e.last_update > q.last_update && kernel.age(e, now).is_some())
            // On the long path only the legs that hold it (live, not carried) set the reference: a
            // heavier dark or carried leg at the old price must not shield a frozen one.
            .filter(|e| !live || (!e.carried() && kernel.age(e, now).is_some_and(|t| t <= stale)))
            .map(|e| (e.index.mid(), e.base_weight.max(f64::MIN_POSITIVE)))
            .collect();
        (mids.len() >= q.carry.min_peers.max(1)).then(|| weighted_median(&mut mids))
    };
    // Only live legs can HOLD a carried leg on the long path: at least `min_peers` that are not
    // carried themselves, with a real frame newer than its own and younger than `stale`. Dark or
    // carried legs may still eject it (the reference above) but never keep it.
    let holders = |q: &ProviderEntry| {
        entries
            .clone()
            .filter(|e| !e.injected && !e.carried() && e.last_update > q.last_update)
            .filter(|e| kernel.age(e, now).is_some_and(|t| t <= stale))
            .count()
            >= q.carry.min_peers.max(1)
    };
    let weigh_raw = |e: &ProviderEntry| {
        let (reference, long) = if e.carried() {
            let long = holders(e);
            (peer_mid(e, long), long)
        } else {
            (None, false)
        };
        let div = reference.map_or(1.0, |m| e.carry.divergence((e.index.mid() - m).abs() / m.max(f64::MIN_POSITIVE)));
        kernel.leg(e, now, s_ref, stale, long).map(|(tau, u, t_evict)| {
            let u = u * div;
            // A leg that was out (its last gap ran past its own eviction age)
            // re-joins: the ramp runs from the frame that brought it back.
            let joined = if e.last_gap_secs > t_evict {
                Some(e.last_update)
            } else {
                e.joined
            };
            let ramp = joined.map_or(1.0, |j| {
                let window = (RAMP_IPI * e.ema_ipi_secs).max(f64::MIN_POSITIVE);
                (now.duration_since(j).as_f64() / window).clamp(RAMP_MIN, 1.0)
            });
            // Liveness runs on the last proof of life, the price taper on the real age.
            let live = if e.carried() { now.duration_since(e.live_at).as_f64() } else { tau };
            // Presence (weight mass in the median, `n_eff`, the caps) falls with the
            // carry taper too: a frozen book must not keep full presence for the horizon.
            let taper = if e.carried() { e.carry.time(tau, long) * div } else { 1.0 };
            let fr = freshness(live, stale.min(t_evict)) * taper;
            let g = fr * ramp;
            let w = e.base_weight * ramp * s_ref * s_ref * u;
            (tau, g, w, fr)
        })
    };
    // Raw weight is a prior on a leg's level, freshness says it is still being
    // confirmed: once a real leg is present, a leg with `freshness = 0` (silent
    // past `stale`, not yet evicted) must not keep its decayed prior in the
    // price. Weight is scaled by `f = fr + 1 - g_max` (the join ramp is already
    // in `w`), `g_max` = best `fr × ramp` among non-injected legs: `g_max = 0`
    // leaves every weight untouched (an all-stale ticker publishes its last
    // level as before) and `f` is continuous in every input. Each leg is
    // evaluated once: `(τ, g, w, f)`, `None` when evicted.
    let mut legs: Vec<Option<(f64, f64, f64, f64)>> = entries.clone().map(weigh_raw).collect();
    let g_max = entries
        .clone()
        .zip(&legs)
        .filter(|(e, _)| !e.injected)
        .filter_map(|(_, l)| l.map(|l| l.1))
        .fold(0.0f64, f64::max);
    for (_, _, w, fr) in legs.iter_mut().flatten() {
        *fr += 1.0 - g_max;
        *w *= *fr;
    }

    // One pass: mass by evidence, and `n_eff` sums over mapped and over all
    // observed legs (the latter used only when no mapped leg is live).
    let clip = n_clip();
    let (mut w_sum, mut w_map, mut w_map_g) = (0.0f64, 0.0f64, 0.0f64);
    let (mut nm1, mut nm2, mut na1, mut na2) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
    // Presence of the two most present evidence legs, mapped and all: the
    // pegged share cap fades with the SECOND (a lone live venue is never capped
    // toward a leg that is fading out, nor an unmapped one).
    let (mut gm, mut ga) = ([0.0f64; 2], [0.0f64; 2]);
    let top2 = |t: &mut [f64; 2], g: f64| {
        if g > t[0] {
            *t = [g, t[0]];
        } else if g > t[1] {
            t[1] = g;
        }
    };
    for (e, l) in entries.clone().zip(&legs) {
        let Some((_, g, w, _)) = *l else { continue };
        w_sum += w;
        let x = e.base_weight.min(clip) * g;
        if e.mapped {
            w_map += w;
            w_map_g += w * g;
            if !e.injected {
                nm1 += x;
                nm2 += x * x;
                top2(&mut gm, g);
            }
        }
        if !e.injected {
            na1 += x;
            na2 += x * x;
            top2(&mut ga, g);
        }
    }
    if w_sum < 1e-12 {
        return None;
    }
    let any_mapped = w_map > 0.0;
    let n = if any_mapped {
        crate::stats::n_eff_from_sums(nm1, nm2)
    } else {
        crate::stats::n_eff_from_sums(na1, na2)
    };

    // Unmapped bloc on pre-cap shares: `u = Φ·min(u_raw, B) + (1−Φ)·u_raw`,
    // `B = FRAC/(1+FRAC)`, `Φ` = the mapped mass's presence. Linear in `Φ`, so
    // the bound relaxes smoothly as the mapped legs fade and a dying mapped leg
    // is never held up. Each group is rescaled as a whole.
    let frac = unmapped_bloc_frac();
    let u_raw = (w_sum - w_map) / w_sum;
    let u = if any_mapped {
        let phi = w_map_g / w_map;
        phi * u_raw.min(frac / (1.0 + frac)) + (1.0 - phi) * u_raw
    } else {
        u_raw
    };
    let (k_map, k_un) = (
        (1.0 - u) / (1.0 - u_raw).max(f64::MIN_POSITIVE),
        if u_raw > 0.0 { u / u_raw } else { 1.0 },
    );
    // `(raw share, excess eligibility)`: only evidence legs receive the cap's
    // excess, in proportion to share × presence.
    let raw = |e: &ProviderEntry, g: f64, w: f64| -> (f64, f64) {
        let r = w / w_sum;
        if !any_mapped {
            (r, r * g)
        } else if e.mapped {
            (r * k_map, r * k_map * g)
        } else {
            (r * k_un, 0.0)
        }
    };
    let w_max = Concentration::get().w_max(n);
    // Pegged cap, per leg. A uniform cap relaxes as the FADING leg's own
    // presence falls (g₂ is its g), so a stale leg keeps a big share. Each
    // evidence leg is capped against its PEERS: `1 − (1 − c)·g_other`, g_other =
    // best presence among the other evidence legs. A fading leg is held tight by
    // its fresh peers, a fresh leg is capped loosely by the fading one, so share
    // only moves toward the fresher leg. Non-evidence legs keep the uniform g₂.
    let top = if any_mapped { gm } else { ga };
    let peg_of = |g: f64| 1.0 - (1.0 - kernel.share_cap) * g.min(1.0);
    let cap_of = |e: &ProviderEntry, g: f64, pegged: bool| {
        if !pegged {
            return w_max;
        }
        let evidence = !e.injected && (e.mapped || !any_mapped);
        let other = if !evidence || g >= top[0] { top[1] } else { top[0] };
        w_max.min(peg_of(other))
    };
    let tri = |e: &ProviderEntry, g: f64, w: f64, pegged: bool| {
        let (r, x) = raw(e, g, w);
        (r, x, cap_of(e, g, pegged))
    };
    let fill = |pegged: bool| {
        water_fill(
            legs.iter()
                .zip(entries.clone())
                .filter_map(|(l, e)| l.map(|(_, g, w, _)| tri(e, g, w, pegged))),
        )
    };
    let (pegged, lam) = match fill(true) {
        // The pegged cap never forces share onto a leg with no evidence: no
        // eligible home falls back to the ordinary cap, not to all-eligible.
        None if kernel.share_cap < 1.0 => (false, fill(false)),
        l => (true, l),
    };
    // No eligible home for the excess: rather than skip the cap, water-fill
    // again with EVERY leg eligible in proportion to its own share. Only a
    // single live leg (nothing to move share to) then keeps its raw 1.0.
    let all_eligible = lam.is_none().then(|| {
        water_fill(
            legs.iter()
                .zip(entries.clone())
                .filter_map(|(l, e)| l.map(|(_, g, w, _)| tri(e, g, w, pegged)))
                .map(|(r, _, c)| (r, r, c)),
        )
    });
    let share = |e: &ProviderEntry, g: f64, w: f64| {
        let (r, x) = raw(e, g, w);
        let cap = cap_of(e, g, pegged);
        match (lam, all_eligible) {
            (Some(l), _) => (r + l * x).min(cap),
            (None, Some(Some(l))) => (r + l * r).min(cap),
            (None, _) => r,
        }
    };

    let mut w_bid_sum = 0.0f64;
    let mut w_ask_sum = 0.0f64;
    let mut s_sum = 0.0f64;
    let mut total_bid_vol: u64 = 0;
    let mut total_ask_vol: u64 = 0;
    let mut accepted: u8 = 0;
    let mut rejected: u8 = 0;
    // Live (`freshness > 0`), observed legs: `mitch::Index::confidence` bits 0..6.
    let mut active_count: u32 = 0;

    // Welford-style weighted variance accumulator for the disagreement term.
    let mut mean_mid = 0.0f64;
    let mut m2 = 0.0f64;
    let mut stale_sq_sum = 0.0f64;

    // Final share held by legs that are live and observed: bit 7.
    let mut active_share = 0.0f64;

    // Share concentration, for `WeightProfile`.
    let mut s_sq_sum = 0.0f64;
    let mut s_max = 0.0f64;
    // `(mid, share)` of every contributing leg, for `kernel.median` only.
    let mut mids: Vec<(f64, f64)> = Vec::new();

    for (entry, l) in entries.zip(&legs) {
        if !is_valid_tick(entry.index.bid, entry.index.ask) {
            rejected = rejected.saturating_add(1);
            if let Some(s) = sink.as_deref_mut() {
                s.push(LegShare::ZERO);
            }
            continue;
        }
        let Some((age, g, w, f)) = *l else {
            if let Some(s) = sink.as_deref_mut() {
                s.push(LegShare::ZERO);
            }
            continue;
        };
        let sh = share(entry, g, w);
        if let Some(s) = sink.as_deref_mut() {
            let (r, x) = raw(entry, g, w);
            let cap = cap_of(entry, g, pegged);
            let at_cap = match (lam, all_eligible) {
                (Some(l), _) => r + l * x >= cap,
                (None, Some(Some(l))) => r + l * r >= cap,
                (None, _) => false,
            };
            let bound = if at_cap {
                Bound::Wmax
            } else if any_mapped && !entry.mapped && k_un < 1.0 {
                Bound::UnmappedBloc
            } else {
                Bound::None
            };
            let (k_spread, k_age, k_sigma) = kernel.factors(entry, now, s_ref, stale, w);
            // Shares at or under 1e-12 are out of the blend below.
            let share = if sh > 1e-12 { sh } else { 0.0 };
            s.push(LegShare { share, k_spread, k_age, k_sigma, bound });
        }
        // `active_count` is a money-path gate (`server::signed`
        // MIN_ACTIVE_PROVIDERS). `!injected`: `inject_at` refreshes
        // `last_update` every cycle the triangulated product moves.
        // Active = counts in the price: presence factor `f >= ACTIVE_PRESENCE`,
        // else a venue in the W/2..W gap would satisfy the breadth and
        // fresh-weight gates while the mark is already one thin venue.
        if g > 0.0 && f >= ACTIVE_PRESENCE && !entry.injected {
            active_count = active_count.saturating_add(1);
            active_share += sh;
        }
        if sh <= 1e-12 {
            continue;
        }
        let bid = entry.index.bid;
        let ask = entry.index.ask;
        let mid = (bid + ask) * 0.5;
        // Published staleness widening, on the scale consumers are calibrated
        // to (BTR keeper 25 bp ci-spike trigger, signer ci ceilings): the
        // leg's half-spread × √(τ/ipi), capped at 3×. The kernel's σ²τ decides
        // weight and eviction; it does not set the interval.
        let stale_unc = (ask - bid) * 0.5 * (age / entry.ema_ipi_secs.max(1e-6)).sqrt().min(3.0);
        stale_sq_sum += sh * stale_unc * stale_unc;

        if kernel.median {
            mids.push((mid, sh));
        }
        w_bid_sum += bid * sh;
        w_ask_sum += ask * sh;
        s_sq_sum += sh * sh;
        s_max = s_max.max(sh);

        let s_new = s_sum + sh;
        let delta = mid - mean_mid;
        mean_mid += (sh / s_new) * delta;
        m2 += sh * delta * (mid - mean_mid);
        s_sum = s_new;

        total_bid_vol += entry.index.vbid as u64;
        total_ask_vol += entry.index.vask as u64;
        accepted = accepted.saturating_add(1);
    }

    if s_sum < 1e-12 {
        if let Some(s) = sink {
            s.clear();
        }
        return None;
    }
    if let Some(s) = sink {
        for l in s.iter_mut() {
            l.share /= s_sum;
        }
    }

    let tdwap_bid = w_bid_sum / s_sum;
    let tdwap_ask = w_ask_sum / s_sum;
    let vwap_mid = (tdwap_bid + tdwap_ask) * 0.5;

    let sigma_disagree_sq = m2 / s_sum;
    // Dispersion alone, relative to mid: the market term of `ci`, no staleness
    // widening, no half-spread floor. `server::signed` divides it by
    // sqrt(n_eff) into a standard error of the mean.
    let profile = WeightProfile {
        top_weight_share: (s_max / s_sum).clamp(0.0, 1.0),
        n_eff: crate::stats::n_eff_from_sums(s_sum, s_sq_sum),
        dispersion: if vwap_mid > 0.0 {
            sigma_disagree_sq.max(0.0).sqrt() / vwap_mid
        } else {
            0.0
        },
        shock_strength: 0.0,
        shock_top_share: 0.0,
    };
    // NOT `stats::ci::rss`: both terms are already variances.
    let raw_ci = (sigma_disagree_sq + stale_sq_sum / s_sum).sqrt();
    let half_spread_agg = (tdwap_ask - tdwap_bid).abs() * 0.5;
    let conf_interval = raw_ci.max(half_spread_agg);

    // `confidence` (FLAG_CONF_ACTIVE): bits 0..6 = `active_count`, bit 7 =
    // final share of those legs over the floor. On final shares, not base
    // weight: it measures the influence the live legs actually have, and does
    // not dilute with breadth.
    let fresh_weight_ok = active_share / s_sum >= crate::shard::FRESH_WEIGHT_SHARE_FLOOR;
    let confidence = mitch::index::conf_pack_active(active_count, fresh_weight_ok);

    // Composite bid/ask resolution (operator ruling 2026-07-05 — NO order books,
    // trades only). Three cases:
    //  1. Crossed (tdwap_ask < tdwap_bid): collapse to mid.
    //  2. Real book present (tdwap_ask > tdwap_bid): keep it — venue books are
    //     ground truth; never overwrite (preserves the live calibration overlap).
    //  3. NO book (tdwap_ask == tdwap_bid: trades-only / honest_tick, every
    //     venue's bid==ask==trade_px): reconstruct the effective half-spread from
    //     CROSS-VENUE PRICE DISAGREEMENT — the venues still disagree, and that
    //     dispersion IS the real execution uncertainty (recovers cross-pair
    //     spreads a single-venue high-low/Roll estimator cannot). Only with ≥2
    //     disagreeing venues; a single no-book venue stays collapsed so the bar
    //     builder emits NaN + FLAG_NO_BOOK (honest absence, never fabricated).
    let sigma_disagree = sigma_disagree_sq.max(0.0).sqrt();
    // Median level: the share-weighted spread is kept, only the centre moves.
    let shift = if kernel.median { weighted_median(&mut mids) - vwap_mid } else { 0.0 };
    let (final_bid, final_ask) = if tdwap_ask < tdwap_bid {
        (vwap_mid, vwap_mid)
    } else if tdwap_ask > tdwap_bid {
        (tdwap_bid, tdwap_ask)
    } else if sigma_disagree > 0.0 && accepted >= 2 {
        let hs = disagree_to_half_spread_k() * sigma_disagree;
        (vwap_mid - hs, vwap_mid + hs)
    } else {
        (vwap_mid, vwap_mid)
    };
    let (final_bid, final_ask) = (final_bid + shift, final_ask + shift);

    let ci = if vwap_mid > 0.0 {
        encode_ci_ubp((conf_interval / vwap_mid) * 1e8)
    } else {
        0u16
    };

    Some((
        Index {
            ticker: ticker_id,
            bid: final_bid,
            ask: final_ask,
            vbid: total_bid_vol.min(u32::MAX as u64) as u32,
            vask: total_ask_vol.min(u32::MAX as u64) as u32,
            ci,
            tick_count: accepted as u16,
            confidence,
            accepted,
            rejected,
            // Signal that `confidence` is the PACKED active-count byte (bits 0..6
            // count, bit 7 fresh-weight-ok), not a legacy count and not the legacy
            // freshness fraction. Single-source bit in `nxr_sdk::shard`.
            // FLAG_NO_BOOK when NO provider carried depth (oracle relays publish
            // price±conf without book sizes): honest absence marker so the
            // integrity/dq phantom-quote gates don't flag oracle tickers. A
            // healthy multi-provider CEX composite always sums nonzero depth.
            flags: crate::shard::FLAG_CONF_ACTIVE
                | if total_bid_vol == 0 && total_ask_vol == 0 {
                    crate::shard::FLAG_NO_BOOK
                } else {
                    0
                },
        },
        profile,
    ))
}

/// Config of the COMPOSITE index shock blend, OFF by default. Off, or invalid, [`compute_vwap_shock_into`]
/// is [`compute_vwap_profiled_into`], bit for bit. Thresholds are multiples of the asset's CLASS σ floor
/// (never a per-seat measurement), of the legs' excess-return dispersion and of a per-class floor, never a
/// fixed bp of the mark.
#[derive(Debug, Clone, Copy, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct IndexShockCfg {
    /// Master switch. `false`: no shock is ever computed.
    pub enabled: bool,
    /// `K`: a leg's peak move must reach `K·σ_floor·√W`.
    pub k_sigma: f64,
    /// `K_d`: and `K_d` times the MAD of the legs' excess returns.
    pub k_disp: f64,
    /// Per-class absolute floor on the threshold, basis points.
    pub floor_bp: f64,
    /// Distinct exchange groups that must lead together. At least 2.
    pub min_groups: usize,
    /// A group counts toward the gate only when it carries this base share.
    pub min_group_share: f64,
    /// Leading base-weight mass, as a fraction of the live base mass.
    pub min_mass: f64,
    /// Ceiling on one exchange group's share of the FINAL weights.
    pub max_share: f64,
    /// Opposing base mass, as a fraction of the leading side's, that vetoes the shock.
    pub veto_ratio: f64,
    /// Window `W` in seconds: a leg's move is measured over it, and a lead holds one `W` past its peak
    /// then releases over the next.
    pub window_secs: f64,
    /// Ceiling on the shock's own mark displacement, in threshold units.
    pub k_cap: f64,
    /// Leader weight multiple at full strength.
    pub boost: f64,
    /// Weight multiple of a lagging leg at full strength.
    pub floor: f64,
    /// Smallest relative move that updates a leg's retained direction in the ring.
    pub dir_eps: f64,
    /// How long a retained direction outlives its move, milliseconds.
    pub dir_hold_ms: i64,
    /// Ceiling on a leg's venue-clock age, milliseconds; applied where the venue stamp is read (storage).
    pub age_clamp_ms: i64,
    /// A leg below `lag_frac·thr` on the trailing side of the pack is a lagger.
    pub lag_frac: f64,
    /// The leader-lagger gap, in `gap_frac·thr`, over which a lead's hold ramps from full to released.
    pub gap_frac: f64,
    /// Venue-time watermark, milliseconds: the rings are read at `grid − watermark_ms`, so every frame
    /// stamped at or before that has arrived on every seat. Keep at or above the p99 hop.
    pub watermark_ms: i64,
}

impl Default for IndexShockCfg {
    fn default() -> Self {
        Self {
            enabled: false,
            k_sigma: 3.0,
            k_disp: 3.0,
            floor_bp: 1.5,
            min_groups: 2,
            min_group_share: 0.10,
            min_mass: 0.30,
            max_share: 0.5,
            veto_ratio: 0.5,
            window_secs: 0.6,
            k_cap: 3.0,
            boost: 10.0,
            floor: 0.05,
            dir_eps: 1e-5,
            dir_hold_ms: 5_000,
            age_clamp_ms: 5_000,
            lag_frac: 0.5,
            gap_frac: 0.5,
            watermark_ms: 150,
        }
    }
}

impl IndexShockCfg {
    /// Refuses a shape the blend cannot honour: non-finite or out of range, or fewer than two exchanges.
    pub fn validate(&self) -> Result<(), String> {
        let reals = [
            self.k_sigma,
            self.k_disp,
            self.floor_bp,
            self.min_group_share,
            self.min_mass,
            self.max_share,
            self.veto_ratio,
            self.window_secs,
            self.k_cap,
            self.boost,
            self.floor,
            self.dir_eps,
            self.lag_frac,
            self.gap_frac,
        ];
        let ok = reals.iter().all(|v| v.is_finite())
            && self.k_sigma > 0.0
            && self.k_disp > 0.0
            && self.floor_bp >= 0.0
            && self.min_groups >= 2
            && self.min_group_share > 0.0
            && self.min_group_share <= 1.0
            && self.min_mass > 0.0
            && self.min_mass <= 1.0
            && self.max_share > 0.0
            && self.max_share <= 1.0
            && self.veto_ratio > 0.0
            && self.veto_ratio <= 1.0
            && self.window_secs >= 0.1
            && self.window_secs <= 2.0
            && self.k_cap > 0.0
            && self.k_cap <= 20.0
            && (1.0..=20.0).contains(&self.boost)
            && self.floor > 0.0
            && self.floor < 1.0
            && self.dir_eps > 0.0
            && self.lag_frac > 0.0
            && self.lag_frac <= 2.0
            && self.gap_frac > 0.0
            && self.gap_frac <= 2.0
            && (0..=60_000).contains(&self.dir_hold_ms)
            && (1..=60_000).contains(&self.age_clamp_ms)
            && (0..=1_000).contains(&self.watermark_ms);
        if ok {
            Ok(())
        } else {
            Err(format!("index_shock: bad shape {self:?}"))
        }
    }

    /// `cexs.index_shock` read once from the runtime pipeline config. An unreadable or invalid block
    /// logs and yields the disabled default, so a bad ConfigMap never changes the mark.
    pub fn get() -> Self {
        static C: std::sync::OnceLock<IndexShockCfg> = std::sync::OnceLock::new();
        *C.get_or_init(|| {
            use crate::pipeline_config::{ConfigHint, PipelineYml};
            let cfg = PipelineYml::load_default(ConfigHint::Runtime)
                .map(|p| p.cexs.index_shock)
                .unwrap_or_default();
            match cfg.validate() {
                Ok(()) => cfg,
                Err(e) => {
                    tracing::error!(err = %e, "cexs.index_shock invalid: disabled");
                    IndexShockCfg::default()
                }
            }
        })
    }
}

/// Gate ramps span this fraction of their threshold, so every gate opens continuously.
const SHOCK_GATE_RAMP: f64 = 0.1;

/// Excess past `thr`, as a ramp: 0 at `thr`, 1 at `2·thr`. A leader enters at 0, so its strength is continuous.
fn ramp(x: f64, thr: f64) -> f64 {
    ((x - thr) / thr).clamp(0.0, 1.0)
}

/// Smoothstep on `[0, 1]`.
fn smooth(x: f64) -> f64 {
    let x = x.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

/// A leader's hold `tau` seconds past its peak: full while the leader-lagger gap is open (`keep`), and
/// otherwise full for two windows past the peak, then linear to 0 at `3·w`. A lagger still behind never
/// lets the boost fall, and a leg that never converges still releases on time.
fn hold(tau: f64, w: f64, keep: f64) -> f64 {
    keep.max(((3.0 * w - tau) / w).clamp(0.0, 1.0))
}

/// Lower median: the dispersion inflates only once more than half the legs have moved.
fn median_of(v: &mut [f64]) -> f64 {
    v.sort_unstable_by(f64::total_cmp);
    v[(v.len() - 1) / 2]
}

/// Capital allocation with per-group ceilings `caps`: `μ` such that
/// `Σ min(caps[g], μ·t[g]) = 1`.
fn group_alloc(t: &[f64], caps: &[f64]) -> Vec<f64> {
    let mut mu = 1.0f64;
    for _ in 0..64 {
        let sum: f64 = t.iter().zip(caps).map(|(x, c)| (mu * x).min(*c)).sum();
        if (sum - 1.0).abs() <= 1e-12 {
            break;
        }
        if sum > 0.0 {
            mu *= 1.0 / sum;
        } else {
            break;
        }
    }
    t.iter().zip(caps).map(|(x, c)| (mu * x).min(*c)).collect()
}

/// Group key of an entry: its exchange, or a unique key per unknown-exchange leg so the
/// group cap can never fuse unrelated venues.
fn group_key(e: &ProviderEntry, i: usize) -> u64 {
    if e.exchange == 0 { 0x8000_0000_0000_0000 | i as u64 } else { u64::from(e.exchange) }
}

/// Rebuild final shares from `rows × factors`, then bound each exchange group at
/// `max(cap, its unshocked share)` and renormalise within the group. `shares` sums to 1.
fn shock_shares(rows: &[LegShare], entries: &[&ProviderEntry], factors: &[f64], cap: f64) -> Vec<f64> {
    let mut s: Vec<f64> = rows.iter().zip(factors).map(|(r, f)| r.share.max(0.0) * f).collect();
    let sum: f64 = s.iter().sum();
    if !(sum > 0.0) {
        return s;
    }
    for x in &mut s {
        *x /= sum;
    }
    let mut keys: Vec<u64> = entries.iter().enumerate().map(|(i, e)| group_key(e, i)).collect();
    keys.sort_unstable();
    keys.dedup();
    let totals: Vec<f64> = keys
        .iter()
        .map(|k| entries.iter().enumerate().filter(|(i, e)| group_key(e, *i) == *k).map(|(i, _)| s[i]).sum())
        .collect();
    // E: a group may never end above `max(max_share, its unshocked share)`; because the
    // unshocked shares sum to 1 the ceilings always admit a feasible allocation.
    let caps: Vec<f64> = keys
        .iter()
        .map(|k| {
            let pre: f64 = entries
                .iter()
                .enumerate()
                .filter(|(i, e)| group_key(e, *i) == *k)
                .map(|(i, _)| rows[i].share)
                .sum();
            cap.max(pre).clamp(0.0, 1.0)
        })
        .collect();
    let alloc = group_alloc(&totals, &caps);
    let asum: f64 = alloc.iter().sum();
    if !(asum > 0.0) {
        return s;
    }
    for (k, &a) in keys.iter().zip(&alloc) {
        let t = totals.iter().zip(&keys).find(|(_, kk)| **kk == *k).map_or(0.0, |(t, _)| *t);
        if t > 0.0 {
            let scale = (a / asum) / t;
            for (i, e) in entries.iter().enumerate() {
                if group_key(e, i) == *k {
                    s[i] *= scale;
                }
            }
        }
    }
    s
}

/// One index shock: the strength the gate and the caps allow, the factors of the legs, and the displacement
/// it moves the mark by (fraction of mid, signed like the lead).
struct Shock {
    strength: f64,
    factors: Vec<f64>,
    /// Final relative mark displacement (fraction of mid, signed like the move).
    disp: f64,
}

/// What the venue clock decides before any composite: direction, leaders, laggers and the strength the
/// gate allows. Every input is a per-leg venue fact or a venue-clock age, so every seat derives the same plan.
struct ShockPlan {
    dir: f64,
    thr: f64,
    /// Legs whose peak reached `thr` in the lead direction, on a real exchange.
    leaders: Vec<usize>,
    laggers: Vec<usize>,
    /// Gated full strength: `gate · max` over the leaders of `ramp · release`.
    s_full: f64,
    /// Each leader's own gated strength, `gate · ramp · hold`: a leader boosts by its own ramp and hold.
    lead_s: Vec<(usize, f64)>,
    leader_level: f64,
    lagger_level: Option<f64>,
}

/// Stage one: the shock plan from the venue-clock legs (canonical order, no composite). `now_ms` is the
/// evaluation time on the venue clock.
fn shock_plan(entries: &[&ProviderEntry], kernel: Kernel, now: Instant, stale: f64, cfg: &IndexShockCfg, now_ms: i64) -> Option<ShockPlan> {
    let w = cfg.window_secs;
    let (mut sb, mut b) = (0.0f64, 0.0f64);
    for e in entries {
        if kernel.age(e, now).is_some() {
            sb += e.base_weight * kernel.spread(e);
            b += e.base_weight;
        }
    }
    if !(b > 0.0 && kernel.sigma_floor.is_finite() && kernel.sigma_floor > 0.0) {
        return None;
    }
    let s_ref = sb / b;
    let live: Vec<usize> = (0..entries.len()).filter(|&i| kernel.leg(entries[i], now, s_ref, stale, false).is_some()).collect();
    let bw: f64 = live.iter().map(|&i| entries[i].base_weight).sum();
    if !(bw > 0.0) {
        return None;
    }
    // Only an observed leg carrying a venue stamp can time a shock. A leg without one never leads and never vetoes.
    let venue: Vec<usize> = live
        .iter()
        .copied()
        .filter(|&i| !entries[i].injected && !entries[i].carried() && entries[i].venue_ms != 0)
        .collect();
    if venue.is_empty() {
        return None;
    }
    let mv_c = live.iter().map(|&i| entries[i].base_weight * entries[i].move_w).sum::<f64>() / bw;
    let mut dev_src: Vec<f64> = venue.iter().map(|&i| entries[i].move_w - mv_c).collect();
    let med = median_of(&mut dev_src);
    let mut dev: Vec<f64> = venue.iter().map(|&i| (entries[i].move_w - mv_c - med).abs()).collect();
    let mad = 1.4826 * median_of(&mut dev);
    // The σ term is the class floor: a constant every seat shares, never the measured value.
    let thr = (cfg.k_sigma * kernel.sigma_floor * w.sqrt()).max(cfg.k_disp * mad).max(cfg.floor_bp * 1e-4);
    if !(thr.is_finite() && thr > 0.0) {
        return None;
    }
    // Direction: the base-weighted peaks of the legs whose peak reached `thr`. Window moves and retained
    // directions never pick it, so a counter tick cannot flip a lead.
    let dir_sum: f64 = venue
        .iter()
        .filter(|&&i| entries[i].exchange != 0 && entries[i].peak_w.abs() >= thr)
        .map(|&i| entries[i].base_weight * entries[i].peak_w)
        .sum();
    if dir_sum == 0.0 {
        return None;
    }
    let dir = dir_sum.signum();
    let leaders: Vec<usize> = venue
        .iter()
        .copied()
        .filter(|&i| entries[i].exchange != 0 && dir * entries[i].peak_w >= thr)
        .collect();
    if leaders.is_empty() {
        return None;
    }
    let opposing: Vec<usize> = venue
        .iter()
        .copied()
        .filter(|&i| entries[i].exchange != 0 && dir * entries[i].peak_w <= -thr)
        .collect();
    // Laggers: venue legs on the trailing side of the pack, neither leading nor vetoing.
    let mut mids_v: Vec<(f64, f64)> = venue.iter().map(|&i| (entries[i].index.mid(), entries[i].base_weight)).collect();
    let mid0 = weighted_median(&mut mids_v);
    if !(mid0.is_finite() && mid0 > 0.0) {
        return None;
    }
    let laggers: Vec<usize> = venue
        .iter()
        .copied()
        .filter(|&i| {
            entries[i].exchange != 0
                && !leaders.contains(&i)
                && !opposing.contains(&i)
                && dir * (entries[i].index.mid() / mid0).ln() < cfg.lag_frac * thr
        })
        .collect();
    let wmean = |set: &[usize]| -> Option<f64> {
        let (mut sw, mut sm) = (0.0f64, 0.0f64);
        for &i in set {
            let wgt = entries[i].base_weight;
            sw += wgt;
            sm += wgt * entries[i].index.mid();
        }
        (sw > 0.0).then(|| sm / sw)
    };
    let leader_level = wmean(&leaders)?;
    let lagger_level = wmean(&laggers);
    // The leader-lagger gap: the hold stays full while it is open, and ramps out as the laggers close it.
    let keep = lagger_level.map_or(0.0, |l| {
        if l > 0.0 {
            (dir * (leader_level / l).ln() / (cfg.gap_frac * thr)).clamp(0.0, 1.0)
        } else {
            0.0
        }
    });
    // A leader's strength: ramps in on its peak (0 at `thr`, full at `2·thr`), holds one `W`, then releases.
    let str_of = |i: usize| -> f64 {
        let tau = ((now_ms - entries[i].peak_ms) as f64 / 1000.0).max(0.0);
        ramp(dir * entries[i].peak_w, thr) * hold(tau, w, keep)
    };
    let lead_mass: f64 = leaders.iter().filter(|&&i| str_of(i) > 0.0).map(|&i| entries[i].base_weight).sum::<f64>() / bw;
    let opp_mass: f64 = opposing.iter().map(|&i| entries[i].base_weight).sum::<f64>() / bw;
    // Leader groups: each counts only above `min_group_share`; its presence is its strongest leader.
    let mut groups: Vec<(u32, f64, f64)> = Vec::new();
    for &i in &leaders {
        let e = entries[i];
        let s = str_of(i);
        match groups.iter_mut().find(|g| g.0 == e.exchange) {
            Some(g) => {
                g.1 += e.base_weight;
                g.2 = g.2.max(s);
            }
            None => groups.push((e.exchange, e.base_weight, s)),
        }
    }
    let count: f64 = groups
        .iter()
        .filter(|g| g.1 / bw >= cfg.min_group_share)
        .map(|g| g.2.clamp(0.0, 1.0))
        .sum();
    let gate_groups = smooth(count - (cfg.min_groups as f64 - 1.0));
    let gate_mass = smooth((lead_mass - (1.0 - SHOCK_GATE_RAMP) * cfg.min_mass) / (SHOCK_GATE_RAMP * cfg.min_mass));
    let veto = if lead_mass > 0.0 {
        smooth((cfg.veto_ratio * lead_mass - opp_mass) / (SHOCK_GATE_RAMP * cfg.veto_ratio * lead_mass))
    } else {
        0.0
    };
    let gate = gate_groups.min(gate_mass).min(veto);
    let top = leaders.iter().map(|&i| str_of(i)).fold(0.0f64, f64::max);
    let s_full = gate * top;
    if !(s_full > 0.0) {
        return None;
    }
    let lead_s: Vec<(usize, f64)> = leaders.iter().map(|&i| (i, gate * str_of(i))).collect();
    Some(ShockPlan { dir, thr, leaders, laggers, s_full, lead_s, leader_level, lagger_level })
}

/// Stage two, on the composite of the SAME legs in canonical order: the caps the composite allows, the
/// strength they leave and the factors. `None` = no displacement survives, the plain mark stands.
fn shock_apply(plan: &ShockPlan, entries: &[&ProviderEntry], rows: &[LegShare], cfg: &IndexShockCfg) -> Option<Shock> {
    let mid_ref = rows.iter().zip(entries).map(|(r, e)| r.share * e.index.mid()).sum::<f64>().max(f64::MIN_POSITIVE);
    // E: the shock's own displacement may never exceed `min(k_cap·thr, the leaders' move)`. With laggers the
    // leaders' move is the room left between the composite and the leaders' level, so the mark can at most meet them.
    let leaders_move = if plan.lagger_level.is_some() {
        (plan.dir * (plan.leader_level / mid_ref - 1.0)).max(0.0)
    } else {
        plan.leaders.iter().map(|&i| plan.dir * entries[i].peak_w).fold(0.0f64, f64::max)
    };
    let cap = (cfg.k_cap * plan.thr).min(leaders_move);
    if !(cap > 0.0) {
        return None;
    }
    // `k` scales every leader's own strength together; the cap shrinks `k`, never one leader alone.
    let factors_at = |k: f64| -> Vec<f64> {
        (0..entries.len())
            .map(|i| {
                if let Some(&(_, s)) = plan.lead_s.iter().find(|x| x.0 == i) {
                    1.0 + k * s * (cfg.boost - 1.0)
                } else if plan.laggers.contains(&i) {
                    1.0 - k * plan.s_full * (1.0 - cfg.floor)
                } else {
                    1.0
                }
            })
            .collect()
    };
    let delta_at = |k: f64| -> f64 {
        let ns = shock_shares(rows, entries, &factors_at(k), cfg.max_share);
        rows.iter().zip(&ns).zip(entries).map(|((r, n), e)| (n - r.share) * e.index.mid()).sum()
    };
    let mut k = 1.0f64;
    let mut rel = plan.dir * delta_at(k) / mid_ref;
    if !(rel >= 0.0) {
        return None;
    }
    if rel > cap {
        k *= cap / rel;
        rel = plan.dir * delta_at(k) / mid_ref;
    }
    if !(rel > 0.0) {
        return None;
    }
    Some(Shock { strength: k * plan.s_full, factors: factors_at(k), disp: rel.min(cap) })
}

impl ProviderEntry {
    /// The leg on the VENUE clock: with a venue age set (and no carry) its confirmation and liveness stamps
    /// sit at `now − venue_age`, so every seat ages the leg the same way. Other legs keep their arrival stamps.
    fn on_venue_clock(mut self, now: Instant) -> Self {
        if let Some(a) = self.venue_age {
            if self.carry.secs == 0.0 {
                self.last_update = now - a;
                self.live_at = self.last_update;
            }
        }
        self
    }
}

/// Canonical sort key of a leg: every field the blend reads, as bits.
fn canon_key(e: &ProviderEntry) -> [u64; 20] {
    [
        e.index.bid.to_bits(),
        e.index.ask.to_bits(),
        e.index.vbid as u64,
        e.index.vask as u64,
        e.index.flags as u64,
        e.base_weight.to_bits(),
        e.carry.secs.to_bits(),
        e.carry.tol.to_bits(),
        e.carry.zero.to_bits(),
        e.carry.min_peers as u64,
        e.carry.lone.to_bits(),
        u64::from(e.injected) | (u64::from(e.mapped) << 1),
        e.move_w.to_bits(),
        e.move_dir.to_bits(),
        e.venue_ms as u64,
        u64::from(e.exchange),
        u64::from(e.provider_id),
        e.peak_w.to_bits(),
        e.peak_ms as u64,
        e.venue_age.map_or(u64::MAX, |d| d.as_f64().to_bits()),
    ]
}

/// [`compute_vwap_profiled_into`] with the index shock blend of [`IndexShockCfg`]. With the blend off,
/// invalid, or no shock qualifying, the result is [`compute_vwap_profiled_into`]'s, bit for bit, over the
/// caller's legs, and `sink` rows stay in the caller's order. A firing shock is computed on the venue clock
/// in a canonical order, so its result depends on the venue facts alone.
///
/// `now_ms` is the EVALUATION time on the venue clock: the 200 ms grid less the watermark, so the rings
/// hold every frame the evaluation reads.
#[allow(clippy::too_many_arguments)]
pub fn compute_vwap_shock_into<'a, I>(
    ticker_id: u64,
    entries: I,
    stale_threshold_secs: f64,
    kernel: Kernel,
    now: Instant,
    now_ms: i64,
    cfg: &IndexShockCfg,
    sink: Option<&mut Vec<LegShare>>,
) -> Option<(Index, WeightProfile)>
where
    I: IntoIterator<Item = &'a ProviderEntry>,
    I::IntoIter: Clone,
{
    if !cfg.enabled || cfg.validate().is_err() {
        return composite_core(ticker_id, entries, stale_threshold_secs, kernel, now, sink);
    }
    let orig: Vec<&ProviderEntry> = entries.into_iter().collect();
    // F: pre-gate on the leg moves, peaks and retained directions: nothing past the floor means no shock work.
    let floor = cfg.floor_bp * 1e-4;
    if orig.iter().all(|e| e.move_w.abs() < floor && e.peak_w.abs() < floor && e.move_dir == 0.0) {
        return composite_core(ticker_id, orig.iter().copied(), stale_threshold_secs, kernel, now, sink);
    }
    // The venue-clock view in canonical order: the decision and a firing blend read only this.
    let view: Vec<ProviderEntry> = orig.iter().map(|e| e.on_venue_clock(now)).collect();
    let mut order: Vec<usize> = (0..view.len()).collect();
    order.sort_by_cached_key(|&i| canon_key(&view[i]));
    let canon: Vec<&ProviderEntry> = order.iter().map(|&i| &view[i]).collect();
    let Some(plan) = shock_plan(&canon, kernel, now, stale_threshold_secs, cfg, now_ms) else {
        return composite_core(ticker_id, orig.iter().copied(), stale_threshold_secs, kernel, now, sink);
    };
    let mut rows = vec![LegShare::ZERO; canon.len()];
    let Some((plain, mut prof)) = composite_core(
        ticker_id,
        canon.iter().copied(),
        stale_threshold_secs,
        kernel,
        now,
        Some(&mut rows),
    ) else {
        return composite_core(ticker_id, orig.iter().copied(), stale_threshold_secs, kernel, now, sink);
    };
    let Some(shock) = shock_apply(&plan, &canon, &rows, cfg) else {
        return composite_core(ticker_id, orig.iter().copied(), stale_threshold_secs, kernel, now, sink);
    };
    let shares = shock_shares(&rows, &canon, &shock.factors, cfg.max_share);
    let mut delta: f64 = rows
        .iter()
        .zip(&shares)
        .zip(&canon)
        .map(|((r, n), e)| (n - r.share) * e.index.mid())
        .sum();
    // E: the mark itself may never move past the capped displacement, whatever the share non-linearity did.
    let mid_ref = (plain.bid + plain.ask) * 0.5;
    if delta != 0.0 && mid_ref > 0.0 {
        let rel = delta.signum() * delta / mid_ref;
        if rel > shock.disp {
            delta *= shock.disp / rel;
        }
    }
    let mut out = plain;
    out.bid += delta;
    out.ask += delta;
    // E: widen the published interval by `shock_strength × displacement`, so a concentrated boost raises
    // confidence (spread) instead of only moving the mark.
    if shock.strength > 0.0 && shock.disp > 0.0 {
        let add = shock.strength * shock.disp * 1e8;
        out.ci = mitch::common::ci_encode(mitch::common::ci_decode(out.ci) + add);
    }
    prof.shock_strength = shock.strength;
    prof.shock_top_share = shares.iter().copied().fold(0.0f64, f64::max);
    if let Some(s) = sink {
        s.clear();
        s.resize(orig.len(), LegShare::ZERO);
        for (j, &i) in order.iter().enumerate() {
            let mut row = rows[j];
            row.share = shares[j];
            s[i] = row;
        }
    }
    Some((out, prof))
}

/// Share-weighted median of `(mid, share)`, `shares > 0`, non-empty: the mean
/// of the share quantile over the central [`MEDIAN_BAND`] of the mass. One leg at
/// an end holding `s` of the mass enters it only past 40%, and moves the level by
/// at most `(s − 0.4) / 0.2` of its own deviation (half of it at `s` = 0.5).
///
/// Continuous in prices and in shares, a share reaching 0 included: a plain
/// lower median steps a whole venue gap when the half-mass point crosses a leg
/// boundary, and interpolating between leg mass centres stepped it when a leg's
/// share faded to 0 (the vanishing leg still placed a knot; USDT/USD 15 bp,
/// 2026-10-25 replay). At the full band, a 1% share shift moves it at most 5%
/// of a gap.
pub fn weighted_median(mids: &mut [(f64, f64)]) -> f64 {
    mids.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    let total = mids.iter().map(|m| m.1).sum::<f64>();
    if !(total.is_finite() && total > 0.0) {
        return mids[mids.len() / 2].0;
    }
    let (lo, hi) = (total * (0.5 - MEDIAN_BAND / 2.0), total * (0.5 + MEDIAN_BAND / 2.0));
    let (mut c, mut acc) = (0.0f64, 0.0f64);
    for &(m, w) in mids.iter() {
        acc += m * ((c + w).min(hi) - c.max(lo)).max(0.0);
        c += w;
    }
    acc / (hi - lo)
}

/// Central mass fraction [`weighted_median`] averages over.
pub const MEDIAN_BAND: f64 = 0.2;

/// Share-weighted median interpolated between adjacent legs' mass centres
/// (`C_{i-1} + w_i/2`): the depeg detector's level. [`weighted_median`] would move its
/// exit verdicts both ways (up to 67 bp on 2-4 groups).
pub fn interpolated_median(mids: &mut [(f64, f64)]) -> f64 {
    mids.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    let half = 0.5 * mids.iter().map(|m| m.1).sum::<f64>();
    let (mut c, mut prev) = (0.0f64, None::<(f64, f64)>);
    for &(m, w) in mids.iter() {
        let centre = c + 0.5 * w;
        if centre >= half {
            return prev.map_or(m, |(pm, pc)| pm + (m - pm) * (half - pc) / (centre - pc));
        }
        prev = Some((m, centre));
        c += w;
    }
    mids[mids.len() - 1].0
}

// ── Throttled TDWAP: weight-vector freeze with change-triggered refresh ─────
//
// Problem: on quiet markets where no provider's quote changes between
// aggregation cycles, the kernel's ageing term `σ²τ` keeps shifting
// the cross-provider weight ratios by tiny ULPs every cycle. The 5-field
// delta-gate (bid, ask, vbid, vask, ci) on the shard writer never matches,
// so a quiet stablecoin pair writes ~every cycle (20 Hz) instead of
// approximately never. This defeats the entire point of the delta-gate.
//
// Fix: cache the *normalized* weight vector at refresh boundaries
// (`refresh_interval_ms`, default stale/5 = 2 s at the 10 s prod threshold).
// Between refreshes, reuse the same weight vector → composite VWAP is
// bit-identical when raw provider quotes are bit-identical → delta-gate
// fires only on real moves. When any provider's price/volume actually
// changes, force a refresh on the next call so the new quote is reflected
// immediately with up-to-date kernel weights.
//
// Refresh trigger (any of):
//   - `force_refresh = true` from caller
//   - cache empty / different provider set / different ticker_id
//   - any provider's (bid, ask, vbid, vask, last_update) differs from cache
//   - elapsed since last refresh ≥ refresh_interval_ms
//
// Bit-identity guarantee: when the trigger does NOT fire, we replay the
// previous cycle's `Index` with all metadata (tick_count, confidence,
// accepted, rejected, ci) preserved verbatim — no floating-point work at
// all. This is what the shard delta-gate needs.
//
// Backwards-compat: `compute_vwap` and `compute_vwap_at` are unchanged.
// New behavior is opt-in via `compute_vwap_throttled`.

/// Per-provider snapshot used to detect "did anything actually change?".
///
/// Cheap to compare (5 scalar fields). We compare bit-for-bit on
/// the float fields (with `to_bits`) so that a no-op recomputation by the
/// upstream forwarder that lands the same f64 still counts as "unchanged".
///
/// `last_update: Instant` is deliberately NOT part of this fingerprint. RCA:
/// every idempotent forwarder re-send advances `e.last_update` (via update()/
/// inject()) → fingerprint diff → forced recompute path. The throttle hot-path
/// (bit-identical replay) would be effectively unreachable for active pairs,
/// so TDWAP fanout / shard delta-gate would behave as if throttle were
/// disabled. Genuine quote changes still flip `bid_bits` / `ask_bits` / vbid /
/// vask.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ProviderFingerprint {
    provider_id: u16,
    bid_bits: u64,
    ask_bits: u64,
    vbid: u32,
    vask: u32,
    /// Part of the fingerprint because it changes `confidence` (active_count +
    /// fresh-weight bit) WITHOUT changing any price field: a real frame whose
    /// bid/ask happen to equal the injected value flips `injected` false and
    /// must force a recompute, else the throttle replays a composite that
    /// understates liveness.
    injected: bool,
    /// The shock inputs. A leg's window move or exchange can change on its own
    /// (a move ages out of `W`, a provider is re-keyed) and either flips the
    /// shock, so the throttle must not replay a cached composite across it.
    move_bits: u64,
    exchange: u32,
    dir_bits: u64,
    venue_ms: i64,
    peak_bits: u64,
    peak_ms: i64,
    age_bits: u64,
}

impl ProviderFingerprint {
    #[inline]
    fn from_entry(provider_id: u16, e: &ProviderEntry) -> Self {
        Self {
            provider_id,
            bid_bits: e.index.bid.to_bits(),
            ask_bits: e.index.ask.to_bits(),
            vbid: e.index.vbid,
            vask: e.index.vask,
            injected: e.injected,
            move_bits: e.move_w.to_bits(),
            exchange: e.exchange,
            dir_bits: e.move_dir.to_bits(),
            venue_ms: e.venue_ms,
            peak_bits: e.peak_w.to_bits(),
            peak_ms: e.peak_ms,
            age_bits: e.venue_age.map_or(u64::MAX, |d| d.as_f64().to_bits()),
        }
    }

    /// Order-independent 64-bit digest of one provider's contribution.
    ///
    /// All six fields are folded into one lane word, then Fibonacci-hashed: ONE
    /// multiply and one xor-shift per provider, so the whole set costs a
    /// 3-cycle chain of adds instead of five dependent `splitmix` rounds per
    /// provider (measured 6.8 ns vs 50.7 ns per 10-provider set on the dev
    /// machine, against 30.9 ns for the Vec+sort this replaced). The caller
    /// SUMS these, which is what makes the set order irrelevant, and a
    /// duplicated tuple then counts twice instead of cancelling as it would
    /// under an XOR.
    ///
    /// Each field gets its OWN odd multiplier before the sum. Xor-ing rotated
    /// words put different fields in the same bit position (`rotate_left(17)`
    /// vs `rotate_left(41)` aliased bid bit i with ask bit i-24; the bare
    /// `provider_id` aliased `vask` bit 0..15), so a forwarder could flip a
    /// chosen bit PAIR and leave the digest — and therefore the throttle —
    /// untouched. `2^i * K1 == 2^j * K2 (mod 2^64)` has no solution for
    /// distinct odd multipliers and i != j, so no single-bit pair cancels.
    #[inline]
    fn digest(&self) -> u64 {
        /// Distinct odd multipliers, one per field (see above): a per-field
        /// rotation would re-alias (rotation is a bijection on the bit
        /// positions, so two fields always collide somewhere), a per-field
        /// `mix64` costs 5 dependent ops. `provider_id` stays raw: it only has
        /// to differ from every MULTIPLIED field, which it does.
        const K_BID: u64 = 0xc2b2_ae3d_27d4_eb4f;
        const K_ASK: u64 = 0x1656_67b1_9e37_79f9;
        const K_VOL: u64 = 0x27d4_eb2f_1656_67c5;
        /// Distinguishes an injected leg from a real one without stealing a bit
        /// of `vbid`: an added constant carries, a shifted flag would alias
        /// with `vbid`'s top bit.
        const INJECTED: u64 = 0x2545_f491_4f6c_dd1d;
        /// Shock inputs, same no-alias rule.
        const K_MOVE: u64 = 0x9e37_79b9_7f4a_7c15;
        /// Distinct from `K_BID`: an equal multiplier aliased bid bits with the exchange key.
        const K_EX: u64 = 0x3c79_ac49_2ba7_b653;
        const K_DIR: u64 = 0xd6e8_feb8_6659_fd93;
        const K_VMS: u64 = 0xa076_1d64_78bd_642f;
        const K_PK: u64 = 0xe703_7ed1_a0b4_28db;
        const K_PT: u64 = 0x8ebc_6af0_9c88_c6e3;
        const K_AGE: u64 = 0x5899_65cc_7537_4cc3;
        // `vbid`/`vask` share one word: disjoint 32-bit halves cannot cancel.
        let vol = (u64::from(self.vbid) << 32) | u64::from(self.vask);
        let mut lane = u64::from(self.provider_id)
            .wrapping_add(self.bid_bits.wrapping_mul(K_BID))
            .wrapping_add(self.ask_bits.wrapping_mul(K_ASK))
            .wrapping_add(vol.wrapping_mul(K_VOL))
            .wrapping_add(self.move_bits.wrapping_mul(K_MOVE))
            .wrapping_add(u64::from(self.exchange).wrapping_mul(K_EX))
            .wrapping_add(self.dir_bits.wrapping_mul(K_DIR))
            .wrapping_add((self.venue_ms as u64).wrapping_mul(K_VMS))
            .wrapping_add(self.peak_bits.wrapping_mul(K_PK))
            .wrapping_add((self.peak_ms as u64).wrapping_mul(K_PT))
            .wrapping_add(self.age_bits.wrapping_mul(K_AGE));
        if self.injected {
            lane = lane.wrapping_add(INJECTED);
        }
        let x = lane.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        x ^ (x >> 29)
    }
}

/// SplitMix64 finalizer: 5 ops, full avalanche, no table or allocation.
#[inline]
fn mix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Digest of a whole provider set: `(sum of per-provider digests, count)`.
///
/// The count is mixed in so an empty set cannot collide with a set whose
/// digests sum to zero, and it makes the length comparison implicit. Replaces
/// a `Vec` build + sort + positional compare per ticker per pass (~1 900/s at
/// 3.8 k tickers × 20 Hz): no allocation now, and O(N) instead of O(N log N).
/// The only behavioural difference is a 2^-64 chance that a genuinely changed
/// set hashes the same, against an exact compare before; a collision costs one
/// throttled refresh, i.e. a stale composite for one `refresh_interval_ms`.
#[inline]
fn fingerprint_of(entries: &[(u16, ProviderEntry)]) -> (u64, u32) {
    let mut sum = 0u64;
    for (pid, e) in entries {
        sum = sum.wrapping_add(ProviderFingerprint::from_entry(*pid, e).digest());
    }
    let count = u32::try_from(entries.len()).unwrap_or(u32::MAX);
    (sum ^ mix64(u64::from(count)), count)
}

/// Per-ticker cache for the throttled-weight TDWAP path.
///
/// One instance per ticker, owned by the aggregator and kept resident across
/// cycles. Memory: a fixed ~100 bytes per ticker, independent of provider
/// count (it used to hold two `Vec<ProviderFingerprint>` of 40 B × N each).
#[derive(Debug, Default, Clone)]
pub struct WeightCache {
    /// Last full-refresh time. `None` ⇒ never computed; first call forces refresh.
    last_refresh: Option<Instant>,
    /// Composite Index produced at the last refresh — replayed verbatim
    /// between refreshes for bit-identity. `None` ⇒ no valid cached composite.
    cached_index: Option<Index>,
    /// Provider-set digest captured at the last refresh: `(sum of per-provider
    /// digests, provider count)`. Order-independent, so it replaces the sorted
    /// `Vec<ProviderFingerprint>` this used to be compared against.
    fingerprint: (u64, u32),
    /// Weight composition measured at the last refresh, alongside
    /// `cached_index`. Published as per-ticker gauges by the aggregator; it is
    /// a by-product of the blend, so observing it costs nothing and cannot
    /// disagree with the composite it describes.
    profile: Option<WeightProfile>,
}

impl WeightCache {
    /// Create an empty cache. First `compute_vwap_throttled` call will refresh.
    pub const fn new() -> Self {
        Self {
            last_refresh: None,
            cached_index: None,
            fingerprint: (0, 0),
            profile: None,
        }
    }

    /// Force the next call to refresh (e.g. on config / weights reload).
    #[inline]
    pub fn invalidate(&mut self) {
        self.last_refresh = None;
        self.cached_index = None;
        self.fingerprint = (0, 0);
        self.profile = None;
    }

    /// Weight composition measured by the most recent REFRESH, consumed once.
    /// Returns `None` on every replay cycle, so a caller publishing it as a
    /// gauge does the work only when the composite actually changed and a
    /// quiet ticker costs nothing.
    #[inline]
    pub fn take_weight_profile(&mut self) -> Option<WeightProfile> {
        self.profile.take()
    }

    /// Returns the cached composite without recomputation. Test/debug aid;
    /// production path uses `compute_vwap_throttled` directly.
    #[inline]
    pub fn cached(&self) -> Option<Index> {
        self.cached_index
    }
}

/// Throttled cross-provider TDWAP.
///
/// Behaves like [`compute_vwap_at`] when a refresh is needed; otherwise
/// returns a bit-identical clone of the previous composite. See module
/// docs above for the refresh-trigger policy.
///
/// `entries` is a slice (not an iterator) because we need to walk it twice
/// in the worst case (fingerprint compare + recomputation) and slice access
/// keeps the hot path branch-free.
///
/// `refresh_interval_ms` is the maximum age of a cached weight vector
/// ([`default_refresh_interval_ms`]). Callers should clamp it
/// `≥ aggregation_interval_ms` or the throttle is a no-op.
pub fn compute_vwap_throttled(
    ticker_id: u64,
    entries: &[(u16, ProviderEntry)],
    stale_threshold_secs: f64,
    kernel: Kernel,
    cache: &mut WeightCache,
    refresh_interval_ms: u64,
    force_refresh: bool,
) -> Option<Index> {
    compute_vwap_throttled_at(
        ticker_id,
        entries,
        stale_threshold_secs,
        kernel,
        cache,
        refresh_interval_ms,
        force_refresh,
        Instant::now(),
    )
}

/// Throttled TDWAP with an explicit clock (for tests and replay).
#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_vwap_throttled_at(
    ticker_id: u64,
    entries: &[(u16, ProviderEntry)],
    stale_threshold_secs: f64,
    kernel: Kernel,
    cache: &mut WeightCache,
    refresh_interval_ms: u64,
    force_refresh: bool,
    now: Instant,
) -> Option<Index> {
    // One pass, no allocation, no sort: an order-independent digest of the
    // (provider, price, size, injected) tuples plus their count. Nothing is
    // retained from `entries`, so reordering the caller's provider list — the
    // `state` inner map does not promise an order — cannot alone force a
    // refresh.
    let current = fingerprint_of(entries);

    // Decide: refresh or replay?
    let must_refresh = force_refresh
        || cache.last_refresh.is_none()
        || cache.cached_index.is_none()
        || cache.cached_index.map(|i| i.ticker) != Some(ticker_id)
        || cache.fingerprint != current
        || cache
            .last_refresh
            .map(|t| now.duration_since(t) >= Duration::from_millis(refresh_interval_ms))
            .unwrap_or(true);

    if !must_refresh {
        // Hot path: replay verbatim. No allocation, no `Instant::now()`. The
        // returned Index is byte-identical to the one produced at the last
        // refresh, so the 5-field delta-gate will correctly suppress the write.
        return cache.cached_index;
    }

    // Cold path: full recomputation. Reuse the existing `compute_vwap_at`
    // implementation by walking the (pid, entry) pairs as `&ProviderEntry`.
    let (composite, profile) = compute_vwap_profiled_at(
        ticker_id,
        entries.iter().map(|(_, e)| e),
        stale_threshold_secs,
        kernel,
        now,
    )?;

    // Commit the new state.
    cache.fingerprint = current;
    cache.cached_index = Some(composite);
    cache.profile = Some(profile);
    cache.last_refresh = Some(now);
    Some(composite)
}

/// Compute the refresh interval for the throttled VWAP path.
///
/// Policy: refresh at `stale_threshold_secs / 5 · 1000` ms, but never faster
/// than **3× the aggregation cycle** (`3 · aggregation_interval_ms`). The 3×
/// floor — not the old 1× floor — guarantees the throttle holds the normalized
/// per-provider weight vector constant across multiple aggregation cycles, so
/// on a quiet (flat-quote) pair the emitted composite Index is byte-identical
/// run-to-run and the `.idx` 5-field delta-gate suppresses the redundant
/// write. With a 1× floor (the previous behaviour) a low `stale_threshold` or
/// a per-cycle `NXR_TDWAP_THROTTLE=0` could collapse the window to one cycle,
/// at which point sub-ULP kernel drift each cycle defeats the gate and quiet
/// pairs write every cycle — up to ~3× the on-disk footprint. The explicit
/// `NXR_WEIGHT_REFRESH_MS` override is clamped to this same 3× floor by the
/// aggregator before use.
///
/// Deferral cost: between refreshes an UNCHANGED quote's kernel ageing waits
/// for the next boundary (<= 2 s at prod defaults, against eviction horizons of
/// ~7 s for majors up to minutes for pegged pairs). A price move never waits:
/// it breaks the fingerprint.
///
/// Examples (agg=200ms prod default, 3× floor = 600ms):
/// - Production crypto (stale=10s, agg=200ms): refresh = 2000 ms.
/// - Aggressive FX (stale=2s, agg=200ms): refresh = max(400, 600) = 600 ms.
/// - Pathological tight stale (0.2s, agg=200ms): refresh = max(40, 600) =
///   600 ms — the 3× floor keeps the throttle effective (the old 1× floor
///   would have dropped to per-cycle here and defeated the delta-gate).
#[inline]
pub fn default_refresh_interval_ms(stale_threshold_secs: f64, aggregation_interval_ms: u64) -> u64 {
    let hl_over_5_ms = (stale_threshold_secs * 1000.0 / 5.0).round();
    // Hard floor: never faster than 3× the aggregation cycle, so the throttle
    // always spans multiple cycles and the .idx delta-gate keeps its
    // diff-compression on quiet pairs.
    let min_refresh_ms = (aggregation_interval_ms as f64) * 3.0;
    let clamped = hl_over_5_ms.max(min_refresh_ms);
    clamped.min(u64::MAX as f64) as u64
}

/// `n_eff` over clipped base weights of fresh legs, as `compute_vwap_at` counts it.
#[cfg(test)]
fn n_of(bs: &[f64]) -> f64 {
    let (a, q) = bs
        .iter()
        .map(|b| b.min(n_clip()))
        .fold((0.0, 0.0), |(a, q), x| (a + x, q + x * x));
    crate::stats::n_eff_from_sums(a, q)
}

#[cfg(test)]
mod backdate_tests {
    use super::*;

    /// Past node uptime the stamp saturates at the clock origin: older than now, never fresher.
    #[test]
    fn backdating_past_uptime_saturates_old_not_fresh() {
        let t = coarse_now_backdated(u64::MAX / 4);
        assert_eq!(t, Instant::from_u64(0));
        assert!(coarse_now().duration_since(t).as_f64() > 0.0);
    }
}

#[cfg(test)]
mod injected_leg_liveness_tests {
    use super::*;

    fn leg(mid: f64) -> Index {
        let half = mid * 0.0001;
        Index::new(
            448509915440349184,
            mid - half,
            mid + half,
            16,
            1_000,
            1_000,
            10,
            1,
            1,
            0,
        )
    }

    /// An entry whose latest value came from a triangulator INJECTION rule.
    /// `inject_at` is what production calls (`triangulator::apply_injections`).
    fn injected_entry(mid: f64, now: Instant) -> ProviderEntry {
        let mut e = ProviderEntry::new_at(leg(mid), 1.0, now);
        let half = mid * 0.0001;
        e.inject_at(mid - half, mid + half, 0, 0, now);
        e
    }

    /// THE regression. Before the fix, `inject_at` stamped `last_update = now`
    /// every cycle the triangulated product moved, so injected legs scored
    /// `decay ≈ 1` and were counted in BOTH liveness axes. A composite backed
    /// only by injections therefore published `active_count = 2` and
    /// `fresh_weight_ok = true` — satisfying breadth AND liveness on legs that
    /// never ticked, which is what a signed mark is gated on.
    #[test]
    fn composite_of_only_injected_legs_fails_both_liveness_axes() {
        let now = Instant::now();
        let entries = [injected_entry(75.0, now), injected_entry(75.1, now)];

        let snap = compute_vwap_at(448509915440349184, entries.iter(), 10.0, Kernel::ALT, now)
            .expect("injected legs still produce a PRICE — only liveness is withheld");

        assert_eq!(
            mitch::index::conf_active_count(snap.confidence),
            0,
            "injected legs must not count as ticking"
        );
        assert!(
            !mitch::index::conf_fresh_weight_ok(snap.confidence),
            "fresh-weight numerator must exclude injected legs (bit 7 clear)"
        );
        // signed.rs gates on `active >= MIN_ACTIVE_PROVIDERS` (2).
        assert!(
            mitch::index::conf_active_count(snap.confidence) < 2,
            "must fail the signed-quote breadth gate"
        );
        // The price is still blended (the USDC->USDT bridge is a real feature),
        // and `accepted` still counts the legs as non-corpse — the two axes are
        // deliberately independent.
        assert!(snap.mid() > 74.0 && snap.mid() < 76.0);
        assert_eq!(snap.accepted, 2);
    }

    /// One real provider alongside an injected leg: the real one counts, the
    /// injected one does not. Pins that the fix is a numerator change, not a
    /// blanket rejection.
    #[test]
    fn injected_leg_does_not_inflate_a_real_provider_count() {
        let now = Instant::now();
        let entries = [
            ProviderEntry::new_at(leg(75.0), 1.0, now),
            injected_entry(75.1, now),
        ];
        let snap = compute_vwap_at(448509915440349184, entries.iter(), 10.0, Kernel::ALT, now)
            .expect("has a price");
        assert_eq!(
            mitch::index::conf_active_count(snap.confidence),
            1,
            "only the real provider ticks"
        );
        // active_bw_sum/bw_sum = 1.0/2.0 = 0.5 >= FRESH_WEIGHT_SHARE_FLOOR (0.20)
        assert!(mitch::index::conf_fresh_weight_ok(snap.confidence));
        assert!(
            mitch::index::conf_active_count(snap.confidence) < 2,
            "1 ticking leg still fails the signed breadth gate"
        );
    }

    /// A real frame supersedes an injected value even when the prices are
    /// bit-identical — the fingerprint carries `injected`, so the throttle
    /// cannot replay a composite that understates liveness.
    #[test]
    fn real_frame_clears_injected_and_is_not_throttled_away() {
        let now = Instant::now();
        let mut e = injected_entry(75.0, now);
        assert!(e.injected);
        let before = ProviderFingerprint::from_entry(7, &e);

        // Same bid/ask/vbid/vask as the injected value: ONLY `injected` differs.
        let mut same = leg(75.0);
        same.vbid = 0;
        same.vask = 0;
        e.update_at(same, now);

        assert!(!e.injected, "a provider frame supersedes the injection");
        assert_ne!(
            before,
            ProviderFingerprint::from_entry(7, &e),
            "injected->real must break the fingerprint or the throttle replays stale liveness"
        );
    }
}

#[cfg(test)]
mod fingerprint_tests {
    use super::*;

    const TID: u64 = 448_509_915_440_349_184;

    fn leg(mid: f64) -> Index {
        let half = mid * 0.0001;
        Index::new(TID, mid - half, mid + half, 16, 1_000, 1_000, 10, 1, 1, 0)
    }

    fn legs(now: Instant) -> Vec<(u16, ProviderEntry)> {
        (1..=5_u16)
            .map(|pid| (pid, ProviderEntry::new_at(leg(100.0 + f64::from(pid)), 1.0, now)))
            .collect()
    }

    /// The digest must not depend on the order the caller lists providers in:
    /// `state`'s inner map promises none, and the old implementation sorted a
    /// `Vec` every pass to hide that.
    #[test]
    fn fingerprint_is_order_independent() {
        let now = Instant::now();
        let base = legs(now);
        let expected = fingerprint_of(&base);
        let mut reversed = base.clone();
        reversed.reverse();
        assert_eq!(fingerprint_of(&reversed), expected, "reversed");
        let mut rotated = base.clone();
        rotated.rotate_left(2);
        assert_eq!(fingerprint_of(&rotated), expected, "rotated");
    }

    /// A real value change, and a lost leg, must both flip it — otherwise the
    /// throttle would replay a composite built from a quote that no longer
    /// exists.
    #[test]
    fn fingerprint_flips_on_value_change_and_on_leg_count() {
        let now = Instant::now();
        let base = legs(now);
        let expected = fingerprint_of(&base);
        let mut moved = base.clone();
        moved[2].1.update_at(leg(102.5), now);
        assert_ne!(fingerprint_of(&moved), expected, "a moved quote must flip it");
        let fewer = base[..4].to_vec();
        assert_ne!(fingerprint_of(&fewer), expected, "a dropped leg must flip it");
    }

    /// Every single-bit change in any fingerprinted field must move the digest.
    /// Cheap insurance for the folded-lane hash: a structural alias (say
    /// `injected` cancelling a `vbid` bit) would throttle away a real change.
    #[test]
    fn fingerprint_reacts_to_every_single_bit() {
        let now = Instant::now();
        let base = legs(now);
        let expected = fingerprint_of(&base);
        for field in 0..5 {
            for bit in 0..64 {
                let mut probe = base.clone();
                let mut f = ProviderFingerprint::from_entry(probe[2].0, &probe[2].1);
                match field {
                    0 => f.bid_bits ^= 1 << bit,
                    1 => f.ask_bits ^= 1 << bit,
                    2 => f.vbid ^= 1 << (bit % 32),
                    3 => f.vask ^= 1 << (bit % 32),
                    _ => f.provider_id ^= 1 << (bit % 16),
                }
                probe[2].0 = f.provider_id;
                probe[2].1.inject_at(
                    f64::from_bits(f.bid_bits),
                    f64::from_bits(f.ask_bits),
                    f.vbid,
                    f.vask,
                    now,
                );
                // `inject_at` sets `injected`, which is itself fingerprinted:
                // without this the probe differs from the base in a SECOND
                // field and the assert passes even when the field under test is
                // absent from the digest.
                probe[2].1.injected = base[2].1.injected;
                assert_ne!(
                    fingerprint_of(&probe),
                    expected,
                    "bit {bit} of field {field} did not move the fingerprint"
                );
            }
        }
        // And the injected flag on its own.
        let mut injected = base.clone();
        let (bid, ask) = (injected[2].1.index.bid, injected[2].1.index.ask);
        injected[2].1.inject_at(bid, ask, 0, 0, now);
        assert_ne!(fingerprint_of(&injected), expected);
    }

    /// The structural alias the per-field multipliers exist to kill: under the
    /// old `bid.rotate_left(17) ^ ask.rotate_left(41)` lane, bid bit i and ask
    /// bit i-24 landed in the SAME xor position and cancelled, so a forwarder
    /// could flip the pair and keep the digest (and the throttled replay) it
    /// had. Same for `provider_id` bit k against `vask` bit k.
    #[test]
    fn fingerprint_reacts_to_compensating_bit_pairs() {
        let now = Instant::now();
        let base = legs(now);
        let expected = fingerprint_of(&base);
        // `None` = leave that field alone; every probe differs from the base in
        // EXACTLY the two bits under test.
        let flip = |prices: Option<(u64, u64)>, pid_bit: Option<u64>, vask_bit: Option<u64>| {
            let mut probe = base.clone();
            let f = ProviderFingerprint::from_entry(probe[2].0, &probe[2].1);
            let (bid, ask) = prices.map_or((f.bid_bits, f.ask_bits), |(i, j)| {
                (f.bid_bits ^ (1 << i), f.ask_bits ^ (1 << j))
            });
            probe[2].0 = f.provider_id ^ pid_bit.map_or(0, |k| 1 << k);
            probe[2].1.inject_at(
                f64::from_bits(bid),
                f64::from_bits(ask),
                f.vbid,
                f.vask ^ vask_bit.map_or(0, |k| 1 << k),
                now,
            );
            probe[2].1.injected = base[2].1.injected;
            fingerprint_of(&probe) != expected
        };
        for i in 0..64u64 {
            let pair = (i, (i + 40) % 64);
            assert!(
                flip(Some(pair), None, None),
                "bid bit {i} + ask bit {} cancelled",
                pair.1
            );
        }
        for k in 0..16u64 {
            assert!(
                flip(None, Some(k), Some(k)),
                "provider_id bit {k} + vask bit {k} cancelled"
            );
        }
    }

    /// Same set in a different order replays the cached composite; one changed
    /// quote refreshes it. Pins the throttle contract end to end, not just the
    /// digest.
    #[test]
    fn reorder_replays_and_a_changed_quote_refreshes() {
        let t0 = Instant::now();
        let mut cache = WeightCache::new();
        let mut entries = legs(t0);
        compute_vwap_throttled_at(TID, &entries, 10.0, Kernel::ALT, &mut cache, 60_000, false, t0)
            .expect("composite");
        let refreshed_at = cache.last_refresh.expect("stamped on refresh");

        let t1 = t0 + Duration::from_millis(1_000);
        let mut reversed = entries.clone();
        reversed.reverse();
        compute_vwap_throttled_at(TID, &reversed, 10.0, Kernel::ALT, &mut cache, 60_000, false, t1)
            .expect("composite");
        assert_eq!(
            cache.last_refresh,
            Some(refreshed_at),
            "a reordered set must replay, not refresh"
        );

        entries[2].1.update_at(leg(102.5), t1);
        let t2 = t1 + Duration::from_millis(1_000);
        compute_vwap_throttled_at(TID, &entries, 10.0, Kernel::ALT, &mut cache, 60_000, false, t2)
            .expect("composite");
        assert_eq!(
            cache.last_refresh,
            Some(t2),
            "a changed quote must refresh"
        );
    }
}

#[cfg(test)]
mod conf_input_tests {
    use super::*;

    fn leg(mid: f64) -> Index {
        let half = mid * 0.0001;
        Index::new(
            448509915440349184,
            mid - half,
            mid + half,
            16,
            1_000,
            1_000,
            10,
            1,
            1,
            0,
        )
    }

    /// `WeightProfile::dispersion` is the input the SIGNED WIRE confidence is
    /// built from, so it must measure the MARKET's disagreement and nothing
    /// else. A leg that has merely not printed lately still widens `ci` — that
    /// is deliberate, `ci` is the ingest agreement gate — but it must not move
    /// dispersion by one bit, or age is back in the DEX spread through the side
    /// door.
    #[test]
    fn a_stale_leg_widens_ci_but_never_the_published_dispersion() {
        let now = Instant::now();
        let profile_and_ci = |age_ms: u64| {
            let at = now - Duration::from_millis(age_ms);
            let entries = [
                ProviderEntry::new_at(leg(100.0), 1.0, at),
                ProviderEntry::new_at(leg(100.0), 1.0, at),
            ];
            let (idx, p) = compute_vwap_profiled_at(448509915440349184, entries.iter(), 10.0, Kernel::ALT, now)
                .expect("legs blend");
            (p, decode_ci_ubp(idx.ci))
        };
        let (fresh, ci_fresh) = profile_and_ci(0);
        let (stale, ci_stale) = profile_and_ci(8_000);
        assert_eq!(fresh.dispersion, 0.0, "identical mids ⇒ zero dispersion");
        assert_eq!(
            stale.dispersion, 0.0,
            "age must not manufacture cross-venue disagreement"
        );
        assert!(
            ci_stale > ci_fresh,
            "ci itself is UNCHANGED and still widens with age: {ci_stale} vs {ci_fresh}"
        );
    }

    /// Dispersion is the population spread of venue mids, relative to mid, and
    /// `n_eff` is what turns it into a standard error downstream.
    #[test]
    fn dispersion_measures_venue_disagreement_relative_to_mid() {
        let now = Instant::now();
        let of = |mids: &[f64]| {
            let entries: Vec<ProviderEntry> = mids
                .iter()
                .map(|m| ProviderEntry::new_at(leg(*m), 1.0, now))
                .collect();
            compute_vwap_profiled_at(448509915440349184, entries.iter(), 10.0, Kernel::ALT, now)
                .expect("legs blend")
                .1
        };
        let one = of(&[100.0]);
        assert_eq!(one.dispersion, 0.0);
        assert!((one.n_eff - 1.0).abs() < 1e-9);
        // ±0.1 around 100 ⇒ population sigma 0.1 ⇒ 10 bps of mid.
        let two = of(&[99.9, 100.1]);
        assert!(
            (two.dispersion - 0.001).abs() < 1e-6,
            "dispersion {}",
            two.dispersion
        );
        assert!((two.n_eff - 2.0).abs() < 1e-9);
    }
}

#[cfg(test)]
mod median_tests {
    use super::*;

    fn legs(mids: &[(f64, f64)], now: Instant) -> Vec<ProviderEntry> {
        mids.iter()
            .map(|&(mid, w)| {
                let idx = Index::new(1, mid - 1e-5, mid + 1e-5, 16, 1_000, 1_000, 10, 1, 1, 0);
                let mut e = ProviderEntry::new_at(idx, w, now).with_mapped(true);
                e.joined = None;
                e
            })
            .collect()
    }

    /// One venue cannot pull a pegged median; the mean follows it by its share.
    #[test]
    fn pegged_median_ignores_one_off_venue() {
        let now = Instant::now();
        let e = legs(&[(1.0, 1.0), (1.0001, 1.0), (1.0002, 1.0), (1.0050, 1.0)], now);
        let mid = |k: Kernel| compute_vwap_at(1, e.iter(), 10.0, k, now).unwrap().mid();
        assert!((mid(Kernel { median: false, ..Kernel::PEGGED }) - 1.0).abs() > 10e-4, "mean moves ~12 bp");
        assert!((mid(Kernel::PEGGED) - 1.00015).abs() < 0.2e-4, "median stays inside the cluster");
    }

    /// Continuous in shares: a small share change moves the level a little,
    /// never a whole venue gap.
    #[test]
    fn interpolated_median_is_continuous() {
        let a = weighted_median(&mut [(1.0, 0.5), (1.0002, 0.5)]);
        let b = weighted_median(&mut [(1.0, 0.51), (1.0002, 0.49)]);
        assert!((a - b).abs() <= 0.0002 * 0.01 / MEDIAN_BAND + 1e-12, "{a} {b}");
        assert_eq!(weighted_median(&mut [(1.0, 1.0)]), 1.0);
        // A leg whose share fades to 0 leaves the level where it was.
        let base = weighted_median(&mut [(1.0, 0.3), (1.0005, 0.3), (1.0018, 0.39)]);
        let fade = weighted_median(&mut [(1.0, 0.3), (1.0005, 0.3), (1.0012, 1e-9), (1.0018, 0.39)]);
        assert!((base - fade).abs() < 1e-9, "{base} {fade}");
    }

    /// No usable shares (all 0, or non-finite): the plain middle leg, never NaN.
    #[test]
    fn a_median_without_usable_shares_is_the_middle_leg() {
        assert_eq!(weighted_median(&mut [(1.0002, 0.0), (1.0, 0.0), (1.0001, 0.0)]), 1.0001);
        assert_eq!(weighted_median(&mut [(1.0, f64::NAN), (1.0001, 1.0)]), 1.0001);
    }

    /// A heavy leg at a deviating end: under 40% of the mass it cannot move the
    /// level at all; at 45% it moves it at most a quarter of its deviation.
    #[test]
    fn a_heavy_deviating_leg_is_bounded() {
        let m = weighted_median(&mut [(1.0, 0.31), (1.0001, 0.3), (1.01, 0.39)]);
        assert!((m - 1.0001).abs() < 1e-12, "a 39% leg: {m}");
        let m = weighted_median(&mut [(1.0, 0.3), (1.0001, 0.25), (1.01, 0.45)]);
        assert!(m - 1.0001 <= 0.25 * (1.01 - 1.0001) + 1e-12, "a 45% leg: {m}");
    }
}

#[cfg(test)]
mod unmapped_bloc_tests {
    use super::*;

    fn leg(mid: f64) -> Index {
        let half = mid * 0.0001;
        Index::new(
            448509915440349184,
            mid - half,
            mid + half,
            16,
            1_000,
            1_000,
            10,
            1,
            1,
            0,
        )
    }

    /// `(entry, profile)` for a set of `(base_weight, mapped)` legs, all at the
    /// same mid and the same age so decay is a common factor and every measured
    /// share is a pure function of the weighting.
    fn profile_of(legs: &[(f64, bool)]) -> WeightProfile {
        let now = Instant::now();
        let entries: Vec<ProviderEntry> = legs
            .iter()
            .enumerate()
            .map(|(i, (w, mapped))| {
                let mut e =
                    ProviderEntry::new_at(leg(100.0 + i as f64), *w, now).with_mapped(*mapped);
                e.joined = None;
                e
            })
            .collect();
        compute_vwap_profiled_at(448509915440349184, entries.iter(), 10.0, Kernel::ALT, now)
            .expect("legs blend")
            .1
    }

    /// The sink sees the blend's own final shares and changes nothing: rows
    /// align with entries, sum to 1, max = `top_weight_share`, and the index
    /// and profile are bit-identical with and without it.
    #[test]
    fn leg_share_sink_reports_final_shares_without_moving_the_mark() {
        let now = coarse_now();
        let mut legs = vec![
            (100.0, true, 0u64, 100.0),
            (1.0, true, 8_000, 100.02),
            (1.0, true, 0, 99.99),
            (30.0, false, 0, 100.01),
            (30.0, false, 3_000, 100.03),
        ];
        legs.extend((0..9).map(|i| (1.0, true, 0, 100.0 + f64::from(i) * 0.001)));
        let mut entries: Vec<ProviderEntry> = legs
            .iter()
        .map(|(w, mapped, age_ms, mid)| {
            let mut e = ProviderEntry::new_at(leg(*mid), *w, coarse_now_backdated(*age_ms)).with_mapped(*mapped);
            e.joined = None;
            e
        })
        .collect();
        let mut bad = ProviderEntry::new_at(leg(100.0), 1.0, now);
        bad.index.bid = f64::NAN;
        entries.push(bad);
        let id = 448509915440349184;
        let plain = compute_vwap_profiled_at(id, entries.iter(), 10.0, Kernel::ALT, now).unwrap();
        let mut sink = vec![LegShare::ZERO; 3];
        let with = compute_vwap_profiled_into(id, entries.iter(), 10.0, Kernel::ALT, now, Some(&mut sink)).unwrap();
        assert_eq!(plain.0.bid.to_bits(), with.0.bid.to_bits());
        assert_eq!(plain.0.ask.to_bits(), with.0.ask.to_bits());
        assert_eq!(plain.0, with.0);
        assert_eq!(plain.1, with.1);
        assert_eq!(sink.len(), entries.len());
        let sum: f64 = sink.iter().map(|l| l.share).sum();
        assert!((sum - 1.0).abs() < 1e-12, "sum {sum}");
        let max = sink.iter().map(|l| l.share).fold(0.0, f64::max);
        assert_eq!(max, with.1.top_weight_share);
        assert_eq!(sink[0].bound, Bound::Wmax, "{sink:?}");
        assert_eq!(sink[3].bound, Bound::UnmappedBloc, "{sink:?}");
        assert_eq!(sink[legs.len()], LegShare::ZERO);
        for (l, e) in sink.iter().zip(&entries).take(legs.len()) {
            let k = l.k_spread * l.k_age * l.k_sigma;
            assert!(k > 0.0 && k.is_finite(), "{l:?}");
            assert!(e.base_weight > 0.0);
        }
        assert!(sink[1].k_age < sink[2].k_age, "the aged leg tapers: {sink:?}");
    }

    /// Uncapped, all mapped: final shares are `base · k_spread · k_age · k_sigma`
    /// normalised, so the factors are the kernel's own weight.
    #[test]
    fn leg_share_factors_multiply_to_the_kernel_weight() {
        let now = coarse_now();
        let entries: Vec<ProviderEntry> = [(1.0, 0u64, 100.0, 1.0), (2.0, 7_000, 100.02, 3.0), (1.5, 0, 99.98, 0.5)]
            .iter()
            .map(|(w, age_ms, mid, wide)| {
                let mut e = ProviderEntry::new_at(leg(*mid), *w, coarse_now_backdated(*age_ms)).with_mapped(true);
                e.index.ask += mid * 1e-4 * wide;
                e.joined = None;
                e
            })
            .collect();
        let mut sink = Vec::new();
        compute_vwap_profiled_into(1, entries.iter(), 10.0, Kernel::ALT, now, Some(&mut sink)).unwrap();
        let w: Vec<f64> =
            sink.iter().zip(&entries).map(|(l, e)| e.base_weight * l.k_spread * l.k_age * l.k_sigma).collect();
        let total: f64 = w.iter().sum();
        for (l, w) in sink.iter().zip(&w) {
            assert_eq!(l.bound, Bound::None, "{sink:?}");
            assert!((l.share - w / total).abs() < 1e-12, "{sink:?}");
        }
    }

    /// Owner calibration: ~0.99 alone, falling with breadth to ~0.41 at 8.
    #[test]
    fn w_max_decays_with_the_live_leg_count() {
        let c = Concentration::default();
        c.validate().unwrap();
        assert!((c.w_max(1.0) - 0.99).abs() < 1e-12, "the curve passes w_abs at n=1");
        assert!((c.w_max(2.0) - 0.887).abs() < 1e-3, "n=2 {}", c.w_max(2.0));
        assert!((c.w_max(8.0) - 0.414).abs() < 1e-3, "n=8 {}", c.w_max(8.0));
        assert!((c.w_max(16.0) - 0.279).abs() < 1e-3, "n=16 {}", c.w_max(16.0));
        assert_eq!(c.w_max(0.0), c.w_max(1.0), "n < 1 reads as one leg");
        for n in 1..64 {
            let n = n as f64;
            assert!(c.w_max(n + 1.0) < c.w_max(n) || c.w_max(n) == c.w_abs, "n={n}");
            assert!(c.w_max(n) > c.w_floor);
        }
        assert!(Concentration { d: 0.0, ..c }.validate().is_err());
        assert!(Concentration { w_floor: 0.99, ..c }.validate().is_err());
        assert!(Concentration { w_abs: 0.4, w_floor: 0.1, ..c }.validate().is_err());
        // w_max(3) = 0.01 + e^-3 = 0.06 < 1/3: the cap could not be met.
        assert!(Concentration { w_floor: 0.01, d: 1.0, w_abs: 0.99 }.validate().is_err());
    }

    /// Two sources, one shallow (99/1 by volume): the deep one is held to
    /// `w_max(n_eff)`, not forced to 50/50. A 60/40 pair is under the cap and
    /// keeps its volume-proportional split. One leg keeps the whole mark.
    #[test]
    fn two_sources_one_shallow_keep_the_deep_book() {
        let now = Instant::now();
        let pair = |a: f64, b: f64| {
            let legs = [a, b].map(|w| ProviderEntry::new_at(leg(100.0), w, now).with_mapped(true));
            compute_vwap_profiled_at(1, legs.iter(), 10.0, Kernel::ALT, now).unwrap().1
        };
        let cap = Concentration::get().w_max(n_of(&[99.0, 1.0]));
        assert!(cap > Concentration::get().w_max(2.0));
        assert!((pair(99.0, 1.0).top_weight_share - cap).abs() < 1e-9);
        assert!((pair(60.0, 40.0).top_weight_share - 0.60).abs() < 1e-9);
        let one = [ProviderEntry::new_at(leg(100.0), 1.0, now)];
        let p = compute_vwap_profiled_at(1, one.iter(), 10.0, Kernel::ALT, now).unwrap().1;
        assert_eq!(p.top_weight_share, 1.0);
    }

    /// Wash volume: one venue with 50x the volume counts `anom_k` venues in
    /// `n`, not 50, and is held at `w_max(n_eff)` with the clip applied.
    #[test]
    fn wash_volume_venue_counts_at_most_anom_k_in_n() {
        let mut legs = vec![(50.0, true)];
        legs.extend(std::iter::repeat_n((1.0, true), 7));
        let p = profile_of(&legs);
        let bs: Vec<f64> = legs.iter().map(|(b, _)| *b).collect();
        let cap = Concentration::get().w_max(n_of(&bs));
        assert!((p.top_weight_share - cap).abs() < 1e-9, "{}", p.top_weight_share);
    }

    /// Dust venues: twenty 0.01-weight listings add ~0.4 to `n`, not 20, so
    /// they cannot pull the cap down and pull the excess onto themselves.
    #[test]
    fn dust_venues_do_not_inflate_n() {
        let mut legs = vec![(1.0, true)];
        legs.extend(std::iter::repeat_n((0.01, true), 20));
        let p = profile_of(&legs);
        assert!(n_of(&legs.iter().map(|l| l.0).collect::<Vec<_>>()) < 1.5);
        assert!(p.top_weight_share > 0.8, "dust took the mark: {}", p.top_weight_share);
    }

    /// NON-NEGOTIABLE: a ticker with no mapped leg has no bound applied and
    /// composites exactly as it always did (every FX pair, every metal).
    #[test]
    fn fully_unmapped_ticker_is_unchanged() {
        let now = Instant::now();
        let mids = [100.0_f64, 101.0, 102.0, 103.0, 104.0];
        let unmapped: Vec<ProviderEntry> = mids
            .iter()
            .map(|m| ProviderEntry::new_at(leg(*m), 1.0, now))
            .collect();
        let mapped: Vec<ProviderEntry> = unmapped.iter().map(|e| e.with_mapped(true)).collect();
        let (a, pa) =
            compute_vwap_profiled_at(448509915440349184, unmapped.iter(), 10.0, Kernel::ALT, now)
                .unwrap();
        let (b, _) =
            compute_vwap_profiled_at(448509915440349184, mapped.iter(), 10.0, Kernel::ALT, now)
                .unwrap();
        assert_eq!(a.bid.to_bits(), b.bid.to_bits());
        assert_eq!(a.ask.to_bits(), b.ask.to_bits());
        assert!((pa.n_eff - 5.0).abs() < 1e-9, "n_eff {}", pa.n_eff);
        assert!((pa.top_weight_share - 0.2).abs() < 1e-9);
        assert!((a.mid() - 102.0).abs() < 1e-6, "equal-weight mean");
    }

    /// `ρ_v` is precision only: legs 4 bp off with ρ = (4 bp)² lose most of
    /// their pull on the mean and stay in the blend.
    #[test]
    fn resid_lowers_a_legs_pull_and_keeps_it() {
        let now = Instant::now();
        let run = |rho: f64| {
            let es: Vec<ProviderEntry> = [100.0_f64, 100.0, 100.0, 100.0, 100.04, 100.04]
                .iter()
                .map(|m| {
                    let mut e = ProviderEntry::new_at(leg(*m), 1.0, now).with_mapped(true);
                    if *m > 100.0 {
                        e.resid = rho;
                    }
                    e
                })
                .collect();
            compute_vwap_profiled_at(448509915440349184, es.iter(), 10.0, Kernel::MAJOR, now).unwrap()
        };
        let ((a, _), (b, pb)) = (run(0.0), run(4e-4f64.powi(2)));
        assert!((a.mid() - 100.04 / 3.0 - 200.0 / 3.0).abs() < 1e-9, "unweighted mean {}", a.mid());
        assert!(b.mid() - 100.0 < 0.3 * (a.mid() - 100.0), "pull {} vs {}", b.mid(), a.mid());
        assert_eq!(b.accepted, 6, "a disagreeing leg is down-weighted, never dropped");
        assert!(pb.n_eff > 4.0, "n_eff {}", pb.n_eff);
    }

    /// One mapped venue among k unpriced legs: the bloc holds exactly
    /// `FRAC/(1+FRAC)` of the FINAL shares whatever k, and unmapped legs do
    /// not count in `n`, so dust listings cannot lower the mapped venue's cap.
    #[test]
    fn unmapped_bloc_is_bounded_on_final_shares() {
        let frac = unmapped_bloc_frac();
        for k in [1_usize, 2, 4, 8, 16] {
            let mut legs = vec![(1.0, true)];
            legs.extend(std::iter::repeat_n((1.0, false), k));
            let p = profile_of(&legs);
            let top = 1.0 / (1.0 + frac);
            assert!((p.top_weight_share - top).abs() < 1e-9, "k={k}: {}", p.top_weight_share);
        }
    }

    /// The bloc bound relaxes as the mapped venue goes quiet: its share falls
    /// continuously from `1/(1+FRAC)` to its own kernel weight and out, it is
    /// never held up by the bound.
    #[test]
    fn a_quiet_mapped_leg_is_not_held_up_by_the_bloc() {
        let t0 = Instant::now();
        let mut mapped = ProviderEntry::new_at(leg(101.0), 1.0, t0).with_mapped(true);
        mapped.joined = None;
        let mut legs: Vec<ProviderEntry> = (0..4)
            .map(|_| {
                let mut e = ProviderEntry::new_at(leg(100.0), 1.0, t0);
                e.joined = None;
                e
            })
            .collect();
        legs.push(mapped);
        let frac = unmapped_bloc_frac();
        let mut prev = 1.0 / (1.0 + frac);
        for ms in (0..=12_000u64).step_by(100) {
            let now = t0 + Duration::from_millis(ms);
            for e in legs.iter_mut().take(4) {
                e.update_at(e.index, now);
            }
            let sh = compute_vwap_at(1, legs.iter(), 10.0, Kernel::ALT, now).unwrap().mid() - 100.0;
            if ms <= 4_500 {
                assert!((sh - 1.0 / (1.0 + frac)).abs() < 1e-6, "t+{ms}: fresh bound {sh}");
            }
            assert!(sh <= prev + 1e-9, "t+{ms} ms: mapped share rose {prev} -> {sh}");
            assert!(prev - sh < 0.02, "t+{ms} ms: mapped share stepped {prev} -> {sh}");
            prev = sh;
        }
        assert!(prev.abs() < 1e-9, "evicted mapped leg still holds {prev}");
    }

    /// A ticker with enough mapped mass is left ALONE: the bound must not
    /// reweight books that were never in trouble. Live DOT/USDT shape
    /// (2026-08-11): 4 mapped venues summing ~5.95, 2 unmapped legs.
    #[test]
    fn mapped_rich_ticker_is_untouched() {
        let legs = [
            (3.76, true),
            (1.0, true),
            (0.68, true),
            (0.51, true),
            (1.0, false),
            (1.0, false),
        ];
        let bounded = profile_of(&legs);
        let all_mapped: Vec<(f64, bool)> = legs.iter().map(|(w, _)| (*w, true)).collect();
        let unbounded = profile_of(&all_mapped);
        assert!(
            (bounded.top_weight_share - unbounded.top_weight_share).abs() < 1e-12,
            "{} != {}",
            bounded.top_weight_share,
            unbounded.top_weight_share
        );
        assert!((bounded.n_eff - unbounded.n_eff).abs() < 1e-12);
    }

    /// PHASE 4 — the signed-quote liveness gate. `fresh_weight_share` is
    /// `active_bw_sum / bw_sum` and both sums are now BLOC-SCALED, so the gate
    /// sees the weights the composite is actually built from.
    ///
    /// Case: the mapped venue goes quiet while the unmapped tail keeps ticking.
    /// On RAW base weights an unmapped bloc rescaled downward drags the share
    /// with it, so signing stops with five real venues live (measured 0.032 at
    /// a 0.01 per-leg fallback, against a 0.20 floor). Under the bloc bound the
    /// tail keeps its bounded-but-real share and the gate stays open.
    #[test]
    fn fresh_weight_share_is_measured_on_the_weights_actually_used() {
        let now = Instant::now();
        // Quiet mapped venue: silent long enough that live_decay < 0.1.
        let quiet =
            ProviderEntry::new_at(leg(100.0), 1.0, coarse_now_backdated(30_000)).with_mapped(true);
        let mut entries = vec![quiet];
        entries.extend(
            (0..5).map(|i| ProviderEntry::new_at(leg(100.0 + f64::from(i) * 0.01), 1.0, now)),
        );
        let snap =
            compute_vwap_at(448509915440349184, entries.iter(), 10.0, Kernel::ALT, now).unwrap();
        assert_eq!(
            mitch::index::conf_active_count(snap.confidence),
            5,
            "five unmapped venues are genuinely ticking"
        );
        assert!(
            mitch::index::conf_fresh_weight_ok(snap.confidence),
            "five live venues must not read as a decayed composite"
        );
    }

    /// The inverse: ONE ticking mapped venue behind a dead unmapped tail must
    /// not be reported as a healthy multi-venue composite. The weight axis
    /// alone cannot see this (the live leg holds most of the mass by design),
    /// which is why `active_count` is the companion gate — pin that it is the
    /// axis that fails here.
    #[test]
    fn one_live_venue_still_fails_the_breadth_gate() {
        let now = Instant::now();
        let stale = coarse_now_backdated(30_000);
        let mut entries = vec![ProviderEntry::new_at(leg(100.0), 1.0, now).with_mapped(true)];
        entries.extend(
            (0..5).map(|i| ProviderEntry::new_at(leg(100.0 + f64::from(i) * 0.01), 1.0, stale)),
        );
        let snap =
            compute_vwap_at(448509915440349184, entries.iter(), 10.0, Kernel::ALT, now).unwrap();
        assert_eq!(mitch::index::conf_active_count(snap.confidence), 1);
        assert!(
            mitch::index::conf_active_count(snap.confidence) < 2,
            "one ticking leg must fail MIN_ACTIVE_PROVIDERS regardless of weight share"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PEGGED weighting under the mean: these pin the kernel, not the level.
    const WEIGHTS: Kernel = Kernel { median: false, ..Kernel::PEGGED };

    #[test]
    fn ci_roundtrip_preserves_order_of_magnitude() {
        // Round-trip through encode/decode for a spread of plausible CI values.
        // Tolerance is loose: quantization by the sqrt-then-u16 cast introduces
        // up to ~(2 * sqrt(x) / CI_SCALE + 1 / CI_SCALE^2) absolute error in ubp.
        for &ci_ubp in &[
            0.0,
            1.0,
            10.0,
            100.0,
            1_000.0,
            10_000.0,
            100_000.0,
            1_000_000.0,
        ] {
            let encoded = encode_ci_ubp(ci_ubp);
            let decoded = decode_ci_ubp(encoded);
            // Error bound for sqrt-u16 quantization
            let err_bound = 2.0 * ci_ubp.sqrt() / CI_SCALE + 1.0 / (CI_SCALE * CI_SCALE);
            assert!(
                (decoded - ci_ubp).abs() <= err_bound + 1e-9,
                "ci_ubp={ci_ubp} encoded={encoded} decoded={decoded} err_bound={err_bound}"
            );
        }
    }

    #[test]
    fn ci_does_not_saturate_at_10_percent_mid() {
        // 10% of mid = 1e7 ubp - must not saturate (prior linear encoding capped at 65535 ubp = 0.065%).
        let encoded = encode_ci_ubp(1e7);
        assert!(
            encoded < u16::MAX,
            "10% CI should not saturate, got {encoded}"
        );
        let decoded = decode_ci_ubp(encoded);
        assert!(
            (decoded - 1e7).abs() / 1e7 < 0.01,
            "decoded {decoded} differs from 1e7 by >1%"
        );
    }

    #[test]
    fn ci_saturation_threshold_exceeds_old_limit() {
        // Old encoding saturated at 65535 ubp. New encoding must not saturate there.
        let encoded = encode_ci_ubp(65535.0);
        assert!(
            encoded < u16::MAX,
            "new encoding must not saturate at old-linear-max, got {encoded}"
        );
    }

    #[test]
    fn ci_zero_and_negative() {
        assert_eq!(encode_ci_ubp(0.0), 0);
        assert_eq!(encode_ci_ubp(-1.0), 0);
        assert_eq!(encode_ci_ubp(f64::NAN), 0);
        assert_eq!(decode_ci_ubp(0), 0.0);
    }

    // ── Throttled-TDWAP tests ────────────────────────────────────────────────
    //
    // These verify the bit-identity property that the delta-gate needs:
    // when no provider's quote changes between cycles within one refresh
    // window, the composite Index returned by `compute_vwap_throttled_at`
    // is byte-identical to the previous call.

    use crate::mitch::Index as MitchIndex;

    fn mk_entry(
        bid: f64,
        ask: f64,
        vbid: u32,
        vask: u32,
        base_weight: f64,
        now: Instant,
    ) -> ProviderEntry {
        let idx = MitchIndex::new(1, bid, ask, 0, vbid, vask, 1, 1, 1, 0);
        let mut e = ProviderEntry::new_at(idx, base_weight, now);
        // Anchor ema_ipi to a stable value so successive `update_at` calls in
        // the same test do not move the cadence between cycles; no join ramp
        // unless a test sets one.
        e.ema_ipi_secs = 1.0;
        e.joined = None;
        e
    }

    fn idx_eq_bytewise(a: Index, b: Index) -> bool {
        // The composite Index produced by compute_vwap must be reproduced
        // byte-for-byte by the cache replay. Compare every field; floats via
        // `to_bits` so a NaN-bit equality survives.
        a.ticker == b.ticker
            && a.bid.to_bits() == b.bid.to_bits()
            && a.ask.to_bits() == b.ask.to_bits()
            && a.vbid == b.vbid
            && a.vask == b.vask
            && a.ci == b.ci
            && a.tick_count == b.tick_count
            && a.confidence == b.confidence
            && a.accepted == b.accepted
            && a.rejected == b.rejected
            && a.flags == b.flags
    }

    /// Bit 7 (`fresh_weight_ok`) must NOT dilute as venues are added.
    ///
    /// This is the invariant that killed the first draft of this gate: the old
    /// `confidence` byte published `Σ base_weight·decay / Σ base_weight`, which
    /// FALLS with breadth, so a 0.20 floor on it would have rejected our deepest
    /// books (measured 0.059 BTC-USDC / 0.082 ETH-USDC) while admitting a
    /// single-leg feed. Bit 7 uses the ACTIVE-weight share instead, so adding
    /// fresh venues must never clear the bit.
    #[test]
    fn fresh_weight_bit_does_not_dilute_with_breadth() {
        let t0 = Instant::now();
        let mut prev_set = true;
        for n in 1..=10usize {
            let entries: Vec<(u16, ProviderEntry)> = (0..n)
                .map(|i| {
                    (
                        i as u16 + 1,
                        mk_entry(100.00, 100.02, 1_000, 1_100, 1.0, t0),
                    )
                })
                .collect();
            let out = compute_vwap_at(1, entries.iter().map(|(_, e)| e), 30.0, Kernel::ALT, t0)
                .expect("composite");
            assert_eq!(
                out.flags & crate::shard::FLAG_CONF_ACTIVE,
                crate::shard::FLAG_CONF_ACTIVE,
                "n={n}: must publish the ACTIVE encoding"
            );
            assert_eq!(
                mitch::index::conf_active_count(out.confidence) as usize,
                n,
                "n={n}: every leg is fresh, so all must count as ticking"
            );
            let ok = mitch::index::conf_fresh_weight_ok(out.confidence);
            assert!(ok, "n={n}: all-fresh book must set fresh_weight_ok");
            assert!(prev_set && ok, "n={n}: bit 7 regressed as breadth grew");
            prev_set = ok;
        }
    }

    #[test]
    fn throttled_replay_is_bit_identical_within_refresh_window() {
        // Setup: 2 providers, both fresh, prices unchanged. Refresh at 1000ms.
        // Walk forward in 50ms steps for 900ms (< refresh interval). Every
        // returned Index must be byte-identical to the first.
        let t0 = Instant::now();
        let p_a = mk_entry(100.00, 100.02, 1_000, 1_100, 1.0, t0);
        let p_b = mk_entry(100.01, 100.03, 2_000, 2_200, 1.5, t0);
        let entries: Vec<(u16, ProviderEntry)> = vec![(1, p_a), (2, p_b)];

        let mut cache = WeightCache::new();
        let first =
            compute_vwap_throttled_at(42, &entries, 10.0, Kernel::ALT, &mut cache, 1000, false, t0)
                .expect("first call must produce a composite");

        // 18 cycles at 50ms each = 900ms elapsed, still within the 1000ms refresh.
        for step in 1..=18u64 {
            let now = t0 + Duration::from_millis(step * 50);
            let cur = compute_vwap_throttled_at(
                42,
                &entries,
                10.0,
                Kernel::ALT,
                &mut cache,
                1000,
                false,
                now,
            )
            .expect("cached replay must produce a composite");
            assert!(
                idx_eq_bytewise(first, cur),
                "cycle {step}: replay diverged from refresh; expected {first:?} got {cur:?}",
            );
        }
    }

    #[test]
    fn throttled_recomputes_after_refresh_interval() {
        // Past the refresh window we MUST recompute. The decay on the
        // 1000ms-older quote shifts weight, so the recomputed composite
        // differs from the cached one — verifies the throttle isn't sticky.
        let t0 = Instant::now();
        // Two providers with intentionally different mids so the weight shift
        // produces a non-zero composite Δ.
        let p_a = mk_entry(100.00, 100.02, 1_000, 1_100, 1.0, t0);
        let p_b = mk_entry(101.00, 101.02, 2_000, 2_200, 1.0, t0);
        let entries: Vec<(u16, ProviderEntry)> = vec![(1, p_a), (2, p_b)];

        let mut cache = WeightCache::new();
        let first =
            compute_vwap_throttled_at(42, &entries, 10.0, Kernel::ALT, &mut cache, 200, false, t0)
                .unwrap();

        // 300ms later — well past the 200ms refresh interval.
        // Both providers age equally so normalized weights are unchanged in
        // ratio, but absolute decay still re-runs through `compute_vwap_at`
        // and the cached_index timestamp updates.
        let t1 = t0 + Duration::from_millis(300);
        let refreshed =
            compute_vwap_throttled_at(42, &entries, 10.0, Kernel::ALT, &mut cache, 200, false, t1)
                .unwrap();
        // The composite VWAP itself is invariant under uniform aging when
        // the same multiplicative decay applies to both providers, but the
        // refresh DID run — we verify the cache timestamp moved.
        assert!(cache.last_refresh.is_some());
        // Same provider state ⇒ same VWAP. Bit-identity not required across
        // refreshes (the math reruns), but value equality is the natural
        // invariant for identical inputs at uniform age.
        assert!(idx_eq_bytewise(first, refreshed) || (first.bid - refreshed.bid).abs() < 1e-9);
    }

    #[test]
    fn no_book_spread_from_cross_venue_dispersion() {
        // Trades-only / honest_tick: every venue reports bid==ask==trade_px, so
        // there is NO book — but the venues DISAGREE, and that dispersion must
        // become the composite effective spread (operator ruling 2026-07-05).
        let t0 = Instant::now();
        // Two venues, each a locked quote at its own trade price: 100.00 vs 100.10.
        let p_a = mk_entry(100.00, 100.00, 1_000, 1_000, 1.0, t0);
        let p_b = mk_entry(100.10, 100.10, 1_000, 1_000, 1.0, t0);
        let entries: Vec<(u16, ProviderEntry)> = vec![(1, p_a), (2, p_b)];
        let idx = compute_vwap_at(7, entries.iter().map(|(_, e)| e), 10.0, Kernel::ALT, t0)
            .expect("composite");
        // Copy packed fields to locals before use (packed struct → no field refs).
        let (bid, ask) = (idx.bid, idx.ask);
        // mid ~100.05, and a real (non-degenerate) spread synthesized from the
        // 0.10 cross-venue disagreement — NOT collapsed to bid==ask.
        assert!(
            ask > bid,
            "no-book multi-venue must synthesize a spread, got bid={bid} ask={ask}"
        );
        let mid = (bid + ask) * 0.5;
        assert!((mid - 100.05).abs() < 0.02, "mid off: {mid}");
        // half-spread = k * sqrt(m2/w_sum); with equal weights the mid variance
        // is 0.05^2, so sqrt = 0.05, half-spread = k*0.05 (k default 1.0).
        let hs = (ask - bid) * 0.5;
        assert!(
            hs > 0.0 && hs < 0.20,
            "half-spread out of expected band: {hs}"
        );
    }

    #[test]
    fn no_book_single_venue_stays_collapsed() {
        // A single no-book venue has zero dispersion ⇒ must NOT fabricate a
        // spread; bid==ask so the bar builder emits NaN + FLAG_NO_BOOK.
        let t0 = Instant::now();
        let p = mk_entry(100.00, 100.00, 1_000, 1_000, 1.0, t0);
        let entries: Vec<(u16, ProviderEntry)> = vec![(1, p)];
        let idx = compute_vwap_at(7, entries.iter().map(|(_, e)| e), 10.0, Kernel::ALT, t0)
            .expect("composite");
        let (bid, ask) = (idx.bid, idx.ask);
        assert_eq!(
            bid.to_bits(),
            ask.to_bits(),
            "single no-book venue must stay collapsed (honest absence)"
        );
    }

    #[test]
    fn throttled_force_refresh_on_price_change() {
        // Provider B's price moves mid-window. The cache must detect the
        // fingerprint change and recompute immediately — not wait for the
        // refresh window. The composite bid/ask MUST move.
        let t0 = Instant::now();
        let p_a = mk_entry(100.00, 100.02, 1_000, 1_100, 1.0, t0);
        let p_b = mk_entry(100.00, 100.02, 1_000, 1_100, 1.0, t0);
        let mut entries: Vec<(u16, ProviderEntry)> = vec![(1, p_a), (2, p_b)];

        let mut cache = WeightCache::new();
        let first =
            compute_vwap_throttled_at(42, &entries, 10.0, Kernel::ALT, &mut cache, 1000, false, t0)
                .unwrap();

        // 100ms in — well within refresh window. Push a new price into B.
        let t1 = t0 + Duration::from_millis(100);
        entries[1].1.update_at(
            MitchIndex::new(1, 105.00, 105.02, 0, 1_000, 1_100, 1, 1, 1, 0),
            t1,
        );

        let post_change =
            compute_vwap_throttled_at(42, &entries, 10.0, Kernel::ALT, &mut cache, 1000, false, t1)
                .unwrap();
        assert!(
            post_change.bid > first.bid + 1.0,
            "VWAP must respond to a 5-unit move on provider B; first={first:?} post={post_change:?}",
        );
    }

    #[test]
    fn throttled_handles_provider_set_change() {
        // A provider joins mid-window. Must force refresh regardless of
        // the interval — adding a quote source is new information.
        let t0 = Instant::now();
        let p_a = mk_entry(100.00, 100.02, 1_000, 1_100, 1.0, t0);
        let mut entries: Vec<(u16, ProviderEntry)> = vec![(1, p_a)];

        let mut cache = WeightCache::new();
        let _first =
            compute_vwap_throttled_at(42, &entries, 10.0, Kernel::ALT, &mut cache, 1000, false, t0)
                .unwrap();
        let cached_before_join = cache.cached_index.unwrap();

        // Add provider B 100ms later.
        let t1 = t0 + Duration::from_millis(100);
        let p_b = mk_entry(110.00, 110.02, 5_000, 5_500, 1.0, t1);
        entries.push((2, p_b));

        let after_join =
            compute_vwap_throttled_at(42, &entries, 10.0, Kernel::ALT, &mut cache, 1000, false, t1)
                .unwrap();
        assert_ne!(
            cached_before_join.bid.to_bits(),
            after_join.bid.to_bits(),
            "joining a provider with a different mid must shift the composite",
        );
    }

    /// A quiet interval moves the mark only through legs that fall OVERDUE.
    ///
    /// Every leg ages together and no quote changes. Inside every leg's own
    /// cadence (`τ_eff = max(τ, ema_ipi)`) nothing re-weights, so the mark is
    /// exactly still; past it, the fast legs' silence is evidence and they
    /// fade toward the slow ones, a bounded drift, never a walk to the last
    /// leg that ticked.
    #[test]
    fn quiet_interval_does_not_move_the_composite() {
        let t0 = Instant::now();
        // Deliberately heterogeneous cadences (the live BTC/USDT book spans
        // 0.09..3.29 frames/s) and heterogeneous prices, so any residual
        // re-weighting shows up as a mid move.
        let mut legs = Vec::new();
        for (i, (px, ipi, bw)) in [
            (63_700.0f64, 0.21f64, 1.00f64),
            (63_690.0, 0.47, 3.99),
            (63_712.0, 1.18, 3.53),
            (63_680.0, 6.65, 0.02),
            (63_725.0, 7.12, 0.19),
        ]
        .iter()
        .enumerate()
        {
            let mut e = mk_entry(px - 0.5, px + 0.5, 1_000, 1_000, *bw, t0);
            e.ema_ipi_secs = *ipi;
            legs.push((i as u16 + 1, e));
        }
        let mid_at = |ms: u64| {
            let now = t0 + Duration::from_millis(ms);
            compute_vwap_at(1, legs.iter().map(|(_, e)| e), 10.0, Kernel::ALT, now)
                .expect("composite")
                .mid()
        };
        let first_mid = mid_at(0);
        assert_eq!(mid_at(200).to_bits(), first_mid.to_bits(), "inside every cadence: still");
        for step in 1..=90u64 {
            let drift_bps = ((mid_at(step * 100) - first_mid) / first_mid).abs() * 1e4;
            assert!(drift_bps < 0.5, "t+{} ms: drifted {drift_bps:.4} bps", step * 100);
        }
    }

    /// A departing contributor must not step the mark: its weight is tapered
    /// to exactly zero at eviction, so the cycle that drops it moves nothing.
    #[test]
    fn provider_dropout_does_not_step_the_composite() {
        let t0 = Instant::now();
        const STALE: f64 = 10.0;
        // Survivors agree near 63 700; the departing leg sits 100 bps below, so
        // any discontinuity in its weight is plainly visible in the mid.
        let mut legs = vec![
            (1u16, mk_entry(63_699.5, 63_700.5, 1_000, 1_000, 1.0, t0)),
            (2u16, mk_entry(63_701.5, 63_702.5, 1_000, 1_000, 1.0, t0)),
            (3u16, mk_entry(63_062.0, 63_063.0, 1_000, 1_000, 1.0, t0)),
        ];
        let mid = |legs: &[(u16, ProviderEntry)], now| {
            compute_vwap_at(1, legs.iter().map(|(_, e)| e), STALE, Kernel::ALT, now)
                .expect("composite")
                .mid()
        };
        let mut prev = mid(&legs, t0);
        let mut last_share = f64::INFINITY;
        let mut evicted_step = None;
        for step in 1..=150u64 {
            let now = t0 + Duration::from_millis(step * 100);
            for (_, e) in legs.iter_mut().take(2) {
                e.update_at(e.index, now);
            }
            let cur = mid(&legs, now);
            // Share of the departing leg, from where the mid sits between it
            // and the survivors: must fall monotonically.
            let share = (63_701.0 - cur) / (63_701.0 - 63_062.5);
            assert!(
                share <= last_share + 1e-12,
                "share rose at t+{} ms",
                step * 100
            );
            if share.abs() < 1e-12 && evicted_step.is_none() {
                evicted_step = Some(((cur - prev) / prev).abs() * 1e4);
            }
            last_share = share;
            prev = cur;
        }
        let step_bps = evicted_step.expect("the silent leg must be evicted");
        assert!(
            step_bps < 0.05,
            "eviction stepped the mark {step_bps:.4} bps"
        );
        assert!(
            (prev - 63_701.0).abs() < 1e-6,
            "survivors' blend, got {prev}"
        );
    }

    /// Confirmation keeps a quiet dominant book in the mark: Binance USD1/USDC
    /// flat for 300 s, re-affirmed every 5 s, against thinner books that keep
    /// moving. Its share stays pinned at the `w_max(n_eff)` cap throughout.
    #[test]
    fn quiet_confirmed_dominant_venue_keeps_its_share() {
        let t0 = Instant::now();
        let book = |bid: f64, ask: f64, bw: f64, at| mk_entry(bid, ask, 1_000, 1_000, bw, at);
        let mut legs = vec![(1u16, book(0.9992, 0.9993, 3.0, t0))];
        legs.extend((0..4).map(|i| (i + 2, book(0.9990, 0.9996, 0.5, t0))));
        for step in 1..=300u64 {
            let now = t0 + Duration::from_secs(step);
            if step % 5 == 0 {
                let idx = legs[0].1.index;
                legs[0].1.update_at(idx, now);
            }
            for (_, e) in legs.iter_mut().skip(1) {
                let mut idx = e.index;
                idx.bid += if step % 2 == 0 { 1e-4 } else { -1e-4 };
                e.update_at(idx, now);
            }
            let (_, p) =
                compute_vwap_profiled_at(1, legs.iter().map(|(_, e)| e), 10.0, Kernel::PEGGED, now)
                    .expect("composite");
            let cap = Concentration::get().w_max(n_of(&[3.0, 0.5, 0.5, 0.5, 0.5]));
            assert!(
                (p.top_weight_share - cap).abs() < 1e-9,
                "t+{step} s: share {}",
                p.top_weight_share
            );
        }
    }

    /// No frames at all: the interval widens with the leg's age, and the leg is
    /// evicted at the class backstop even when its spread is too wide for the
    /// diffusion test to fire first.
    #[test]
    fn dead_venue_widens_then_is_evicted_at_the_horizon() {
        let t0 = Instant::now();
        let dead = [mk_entry(0.9950, 1.0050, 1_000, 1_000, 1.0, t0)];
        let at = |secs: u64| {
            compute_vwap_at(
                1,
                dead.iter(),
                10.0,
                Kernel::PEGGED,
                t0 + Duration::from_secs(secs),
            )
        };
        let ci = |secs| decode_ci_ubp(at(secs).expect("alive").ci);
        assert!(
            ci(600) > ci(0),
            "ci must widen as the leg ages: {} vs {}",
            ci(600),
            ci(0)
        );
        assert!(at(899).is_some());
        assert!(
            at(901).is_none(),
            "past the 15 min backstop the ticker has no mark"
        );
    }

    /// A thin venue quoting a razor spread cannot take the mark: its kernel
    /// weight is floored at `s_min` and its final share capped at `w_max(n_eff)`.
    #[test]
    fn thin_tight_venue_never_passes_the_cap() {
        let t0 = Instant::now();
        let thin = mk_entry(100.0, 100.000_01, 10, 10, 0.5, t0);
        let deep = mk_entry(99.97, 100.03, 1_000, 1_000, 1.0, t0);
        for age_ms in (0..8_000u64).step_by(250) {
            let now = t0 + Duration::from_millis(age_ms);
            let mut fresh = thin;
            fresh.update_at(thin.index, now);
            let legs = [fresh, deep];
            let (_, p) = compute_vwap_profiled_at(1, legs.iter(), 10.0, Kernel::ALT, now)
                .expect("composite");
            assert!(
                p.top_weight_share <= Concentration::get().w_max(n_of(&[0.5, 1.0])) + 1e-9,
                "age {age_ms}: {}",
                p.top_weight_share
            );
        }
    }

    /// Two legs, one stops confirming: once past its confirmation window it is
    /// not held at the cap's `1 - w_max(2)` floor, it fades on its own kernel
    /// weight.
    #[test]
    fn a_dying_leg_is_not_held_up_by_the_cap() {
        let t0 = Instant::now();
        let mut live = mk_entry(0.9999, 1.0000, 1_000, 1_000, 1.0, t0);
        let dying = mk_entry(0.9997, 0.9998, 1_000, 1_000, 1.0, t0);
        let share_of_dying = |live: &ProviderEntry, now| {
            let legs = [*live, dying];
            let idx = compute_vwap_at(1, legs.iter(), 10.0, Kernel::PEGGED, now).expect("mark");
            (0.99995 - idx.mid()) / (0.99995 - 0.99975)
        };
        let mut prev = 0.5 + 1e-9;
        for secs in (5u64..=300).step_by(5) {
            let now = t0 + Duration::from_secs(secs);
            live.update_at(live.index, now);
            let sh = share_of_dying(&live, now);
            assert!(sh <= prev + 1e-12, "t+{secs} s: share rose to {sh}");
            prev = sh;
        }
        assert!(prev < 0.2, "dying leg still holds {prev} after 300 s");
    }

    /// Healthy pegged book: ci stays on the half-spread scale (0.05 bp for a
    /// 5 dp USDC/USDT book), not the kernel's 1 bp spread floor.
    #[test]
    fn healthy_pegged_ci_is_on_the_spread_scale() {
        let t0 = Instant::now();
        let legs = [
            mk_entry(0.99990, 0.99991, 1_000, 1_000, 1.0, t0),
            mk_entry(0.99990, 0.99991, 1_000, 1_000, 1.0, t0),
        ];
        let idx = compute_vwap_at(1, legs.iter(), 10.0, Kernel::PEGGED, t0).expect("mark");
        let ci_bp = decode_ci_ubp(idx.ci) / 1e4;
        assert!(ci_bp > 0.02 && ci_bp < 0.1, "ci {ci_bp} bp");
    }

    /// Two legs at the same cadence, one just confirmed and one about to: the
    /// weight is flat inside the cadence, so the mark does not hop to the
    /// last leg that confirmed. Past its cadence a leg decays as before.
    #[test]
    fn weight_is_flat_between_normal_updates() {
        let t0 = Instant::now();
        let k = Kernel::FX_METAL.with_sigma(4.0 * Kernel::FX_METAL.sigma);
        let leg = |mid: f64, age_ms: u64| {
            let mut e = mk_entry(mid - 0.005, mid + 0.005, 10, 10, 1.0, t0);
            e.ema_ipi_secs = 1.4;
            e.last_update = t0 - Duration::from_millis(age_ms);
            e
        };
        let mid = |a: u64, b: u64| {
            compute_vwap_at(1, [leg(100.0, a), leg(100.1, b)].iter(), 10.0, k, t0).unwrap().mid()
        };
        assert!((mid(0, 1_300) - 100.05).abs() < 1e-9, "flat inside the cadence");
        assert!((mid(1_300, 0) - 100.05).abs() < 1e-9);
        assert!(mid(0, 3_000) < 100.05 - 1e-4, "past the cadence the older leg fades");
    }

    /// The floor on final shares: the live legs carry at least 0.20 of the
    /// mark. Of ten equal pegged legs, two still confirming clear it from the
    /// moment the other eight pass `stale` (those keep only their decaying
    /// kernel share, never the cap's excess); one alone does too once the
    /// silent ones carry no weight (the breadth gate, `active_count >= 2`,
    /// still refuses it).
    #[test]
    fn fresh_weight_floor_is_two_of_ten() {
        let t0 = Instant::now();
        for (live, ok) in [(2usize, true), (1, true)] {
            let mut legs: Vec<ProviderEntry> =
                (0..10).map(|_| mk_entry(0.99990, 0.99991, 1_000, 1_000, 1.0, t0)).collect();
            for secs in (5u64..=300).step_by(5) {
                let now = t0 + Duration::from_secs(secs);
                for e in legs.iter_mut().take(live) {
                    e.update_at(e.index, now);
                }
                if secs <= 10 {
                    continue;
                }
                let idx = compute_vwap_at(1, legs.iter(), 10.0, Kernel::PEGGED, now).unwrap();
                assert_eq!(mitch::index::conf_active_count(idx.confidence) as usize, live);
                let bit = mitch::index::conf_fresh_weight_ok(idx.confidence);
                if ok || secs <= 15 {
                    assert_eq!(bit, ok, "{live} of 10 live at t+{secs} s");
                }
            }
        }
    }

    #[test]
    fn measured_sigma_is_clamped_to_ten_floors() {
        let k = Kernel::MAJOR;
        assert_eq!(k.with_sigma(0.0).sigma, k.sigma);
        assert_eq!(k.with_sigma(1.0).sigma, 10.0 * k.sigma);
        assert_eq!(k.with_sigma(3.0 * k.sigma).sigma, 3.0 * k.sigma);
    }

    #[test]
    fn water_fill_caps_and_renormalises() {
        let rs = [0.8, 0.1, 0.1];
        let lam = water_fill(rs.iter().map(|r| (*r, *r, 0.6))).unwrap();
        let shares: Vec<f64> = rs.iter().map(|r| (r + lam * r).min(0.6)).collect();
        assert!((shares[0] - 0.6).abs() < 1e-12);
        assert!((shares[1] - 0.2).abs() < 1e-12);
        // An ineligible leg (e = 0) keeps its raw share; the excess goes elsewhere.
        let legs = [(0.8, 0.8), (0.1, 0.0), (0.1, 0.1)];
        let lam = water_fill(legs.iter().map(|(r, e)| (*r, *e, 0.6))).unwrap();
        let sh: Vec<f64> = legs.iter().map(|(r, e)| (r + lam * e).min(0.6)).collect();
        assert!(
            (sh[1] - 0.1).abs() < 1e-12 && (sh[2] - 0.3).abs() < 1e-12,
            "{sh:?}"
        );
        // No eligible home for the excess: raw shares stand.
        assert!(water_fill([(1.0, 1.0, 0.6)].into_iter()).is_none());
        assert_eq!(
            water_fill([(0.5, 0.5, 0.6), (0.5, 0.5, 0.6)].into_iter()),
            Some(0.0)
        );
        // Per-leg caps: the tight leg stops at 0.5, the loose one takes the rest.
        let legs = [(0.9, 0.9, 0.5), (0.1, 0.1, 0.95)];
        let lam = water_fill(legs.iter().copied()).unwrap();
        let sh: Vec<f64> = legs.iter().map(|(r, e, c)| (r + lam * e).min(*c)).collect();
        assert!(
            (sh[0] - 0.5).abs() < 1e-12 && (sh[1] - 0.5).abs() < 1e-12,
            "{sh:?}"
        );
    }

    /// The cap is never skipped: with the excess having no eligible home (a
    /// stale peer, an unmapped one) every leg becomes eligible in proportion
    /// to its own share, and only a single live leg keeps the whole mark.
    #[test]
    fn the_cap_holds_when_no_leg_is_eligible_for_the_excess() {
        let t0 = Instant::now();
        let mut legs = [
            mk_entry(0.99995, 1.00005, 1_000, 1_000, 50.0, t0).with_mapped(true),
            mk_entry(0.99965, 0.99975, 1_000, 1_000, 1.0, t0),
        ];
        // The peer is unmapped AND past its window: ineligible on both counts.
        let now = t0 + Duration::from_secs(8);
        legs[0].update_at(legs[0].index, now);
        let (_, p) = compute_vwap_profiled_at(1, legs.iter(), 10.0, Kernel::PEGGED, now).unwrap();
        let cap = Concentration::get().w_max(1.0);
        assert!(p.top_weight_share <= cap + 1e-9, "top {}", p.top_weight_share);
        let one = [mk_entry(0.99995, 1.00005, 1_000, 1_000, 1.0, t0)];
        let (_, p1) = compute_vwap_profiled_at(1, one.iter(), 10.0, Kernel::PEGGED, t0).unwrap();
        assert_eq!(p1.top_weight_share, 1.0, "one live leg is the whole mark");
    }

    /// A leg that was evicted and comes back ramps in again: the re-join is
    /// keyed on its own eviction age, not on a flat timeout.
    #[test]
    fn a_returning_leg_ramps_in_again() {
        let t0 = Instant::now();
        let mut legs = [
            mk_entry(0.99995, 1.00005, 1_000, 1_000, 1.0, t0),
            mk_entry(0.99995, 1.00005, 1_000, 1_000, 1.0, t0),
            mk_entry(0.99965, 0.99975, 1_000, 1_000, 1.0, t0),
        ];
        let mid_at = |legs: &[ProviderEntry; 3], now| {
            compute_vwap_at(1, legs.iter(), 10.0, WEIGHTS, now).unwrap().mid()
        };
        // The odd leg goes silent past the PEGGED eviction age while the other
        // two keep confirming, then it returns.
        let gone = t0 + Duration::from_secs(600);
        for s in (5..=600).step_by(5) {
            let at = t0 + Duration::from_secs(s);
            for e in legs.iter_mut().take(2) {
                e.update_at(e.index, at);
            }
        }
        let before = mid_at(&legs, gone);
        legs[2].update_at(legs[2].index, gone);
        let back = mid_at(&legs, gone);
        assert!(
            ((back - before) / before).abs() * 1e4 < 0.2,
            "a returning leg stepped the mark {:.3} bp",
            ((back - before) / before).abs() * 1e4
        );
        // ...and it is fully back once the ramp completes.
        let later = gone + Duration::from_secs(60);
        for s in (5..=60).step_by(5) {
            let at = gone + Duration::from_secs(s);
            for e in legs.iter_mut() {
                e.update_at(e.index, at);
            }
        }
        let full = mid_at(&legs, later);
        assert!(full < before - 1e-5 && full > 0.99975, "ramped in: {full}");
    }

    /// A leg crossing `τ = stale` fades out of `n` continuously, so the cap on
    /// the dominant leg moves smoothly: no mark step at the crossing.
    #[test]
    fn a_leg_crossing_stale_does_not_step_the_mark() {
        let t0 = Instant::now();
        let book = |bid: f64, ask: f64, bw: f64| {
            let mut e = mk_entry(bid, ask, 1_000, 1_000, bw, t0).with_mapped(true);
            e.joined = None;
            e
        };
        // A dominant book held at the cap, two peers 1 bp off, and a leg 3 bp
        // off that stops confirming: `n` falls 2.8 -> 2.3 as it crosses stale.
        let mut legs = [
            book(0.99995, 1.00005, 50.0),
            book(0.99985, 0.99995, 1.0),
            book(0.99985, 0.99995, 1.0),
            book(0.99965, 0.99975, 1.0),
        ];
        let (_, p0) = compute_vwap_profiled_at(1, legs.iter(), 10.0, WEIGHTS, t0).unwrap();
        let cap = Concentration::get().w_max(n_of(&[50.0, 1.0, 1.0, 1.0]));
        assert!((p0.top_weight_share - cap).abs() < 1e-9);
        let mid0 = compute_vwap_at(1, legs.iter(), 10.0, WEIGHTS, t0).unwrap().mid();
        let mut prev = mid0;
        let mut worst = 0.0f64;
        for ms in (0..=20_000u64).step_by(200) {
            let now = t0 + Duration::from_millis(ms);
            for e in legs.iter_mut().take(3) {
                e.update_at(e.index, now);
            }
            let mid = compute_vwap_at(1, legs.iter(), 10.0, WEIGHTS, now).unwrap().mid();
            worst = worst.max(((mid - prev) / prev).abs() * 1e4);
            prev = mid;
        }
        let total = ((prev - mid0) / mid0).abs() * 1e4;
        assert!(total > 0.1, "the crossing moved nothing: {total:.3} bp");
        assert!(
            worst < 0.1 && worst < total / 4.0,
            "a stale crossing stepped the mark {worst:.4} bp of {total:.3}"
        );
    }

    /// A leg joining 3 bp off a stable pegged mark ramps in over ~3 ema_ipi:
    /// no single cycle moves the mark by more than a fraction of its final
    /// displacement.
    #[test]
    fn a_joining_leg_ramps_in() {
        let t0 = Instant::now();
        let mut legs: Vec<ProviderEntry> = (0..2)
            .map(|_| {
                let mut e = mk_entry(0.99995, 1.00005, 1_000, 1_000, 1.0, t0).with_mapped(true);
                e.joined = None;
                e
            })
            .collect();
        let mid0 = compute_vwap_at(1, legs.iter(), 10.0, WEIGHTS, t0).unwrap().mid();
        let mut joiner = mk_entry(0.99965, 0.99975, 1_000, 1_000, 1.0, t0).with_mapped(true);
        joiner.joined = Some(t0);
        legs.push(joiner);
        let mut prev = mid0;
        let mut worst = 0.0f64;
        for ms in (0..=6_000u64).step_by(200) {
            let now = t0 + Duration::from_millis(ms);
            for e in legs.iter_mut() {
                e.update_at(e.index, now);
            }
            let mid = compute_vwap_at(1, legs.iter(), 10.0, WEIGHTS, now).unwrap().mid();
            worst = worst.max(((mid - prev) / prev).abs() * 1e4);
            prev = mid;
        }
        let total = ((prev - mid0) / mid0).abs() * 1e4;
        assert!(total > 0.9, "the joiner never entered: {total:.3} bp");
        assert!(worst < 0.2, "joining stepped the mark {worst:.3} bp of {total:.3}");
    }

    /// A σ high enough to evict inside one re-affirm interval does not: a leg
    /// confirmed every stale/2 stays in the blend.
    #[test]
    fn eviction_never_lands_inside_a_reaffirm_interval() {
        let t0 = Instant::now();
        let k = Kernel::ALT.with_sigma(10.0 * Kernel::ALT.sigma);
        let e = mk_entry(100.0, 100.02, 1_000, 1_000, 1.0, t0);
        let at = |s: u64| compute_vwap_at(1, [e].iter(), 10.0, k, t0 + Duration::from_secs(s));
        assert!(at(4).is_some(), "evicted before stale/2");
        assert!(at(6).is_none(), "past max(diffusion, stale/2) the leg is gone");
    }

    /// A leg whose presence reached 0 (silent past `stale`) while fresher evidence
    /// exists leaves the price; a ticker with no fresh leg keeps today's blend.
    #[test]
    fn a_zero_presence_leg_does_not_pull_the_price() {
        let t0 = Instant::now();
        let leg = |mid: f64, base: f64, age_ms: u64| {
            let mut e = mk_entry(mid - 5e-5, mid + 5e-5, 1_000, 1_000, base, t0);
            e.last_update = t0 - Duration::from_millis(age_ms);
            e
        };
        let mid = |legs: &[ProviderEntry]| {
            compute_vwap_at(1, legs.iter(), 10.0, Kernel::PEGGED, t0).expect("mark").mid()
        };
        let m = mid(&[leg(0.97, 9.0, 0), leg(1.0, 1.0, 10_500)]);
        assert!((m - 0.97).abs() < 1e-4 * 0.97, "dead leg pulled the mid to {m}");
        // Nothing fresh: unchanged blend of the stale legs (median of a 0.9 / 0.1 split).
        let all = mid(&[leg(0.97, 9.0, 10_500), leg(1.0, 1.0, 10_500)]);
        assert!((all - 0.97).abs() < 1e-9, "all-stale moved to {all}");
        // Two fresh legs: unchanged.
        let two = mid(&[leg(0.97, 9.0, 0), leg(1.0, 1.0, 0)]);
        assert!((two - 0.97).abs() < 1e-9, "two fresh moved to {two}");
        // Fading 5..10.5 s (mean kernel): linear taper, <= 0.04% per 50 ms of a 2.8% swing; the old jump was the whole swing.
        let mut prev = f64::INFINITY;
        for ms in (5_000..=10_500).step_by(50) {
            let legs = [leg(0.97, 9.0, 0), leg(1.0, 1.0, ms)];
            let m = compute_vwap_at(1, legs.iter(), 10.0, WEIGHTS, t0).unwrap().mid();
            assert!(m <= prev + 1e-12 && prev - m < 4e-4 || prev.is_infinite(), "step at {ms} ms: {prev} -> {m}");
            prev = m;
        }
    }

    /// Active = carries the price: a leg at freshness ~0.05 next to a fresh one
    /// is ~all of nothing in the mark, so it must not satisfy `active_count >= 2`.
    #[test]
    fn a_fading_leg_does_not_count_as_active() {
        let t0 = Instant::now();
        let leg = |mid: f64, age_ms: u64| {
            let mut e = mk_entry(mid - 5e-5, mid + 5e-5, 1_000, 1_000, 1.0, t0);
            e.last_update = t0 - Duration::from_millis(age_ms);
            e
        };
        let active = |b_ms: u64| {
            let idx =
                compute_vwap_at(1, [leg(0.97, 0), leg(1.0, b_ms)].iter(), 10.0, Kernel::PEGGED, t0)
                    .unwrap();
            mitch::index::conf_active_count(idx.confidence)
        };
        assert_eq!(active(1_000), 2);
        assert_eq!(active(9_750), 1, "fr 0.05 leg counted active");
    }

    /// A just-joined leg (ramp ~0.1) must not zero the silent legs: it is a
    /// ~10% voice, not the whole price.
    #[test]
    fn a_joiner_does_not_zero_the_silent_legs() {
        let t0 = Instant::now();
        let mut joiner = mk_entry(0.99995, 1.00005, 1_000, 1_000, 1.0, t0);
        joiner.joined = Some(t0 - Duration::from_millis(300));
        let silent = |mid: f64| {
            let mut e = mk_entry(mid - 5e-5, mid + 5e-5, 1_000, 1_000, 1.0, t0);
            e.last_update = t0 - Duration::from_millis(10_500);
            e
        };
        let m = compute_vwap_at(1, [joiner, silent(0.97), silent(0.97)].iter(), 10.0, WEIGHTS, t0)
            .unwrap()
            .mid();
        assert!(m < 0.985, "joiner alone set the price: {m}");
    }

    #[test]
    fn default_refresh_interval_clamps_to_3x_aggregation_cycle() {
        // Crypto default: stale=10s, agg=50ms → HL/5 = 2000 ms, well above the
        // 3× floor (150ms) → 2000.
        assert_eq!(default_refresh_interval_ms(10.0, 50), 2000);
        // Prod agg=200ms, stale=10s → 2000 ms, above 3× floor (600ms) → 2000.
        assert_eq!(default_refresh_interval_ms(10.0, 200), 2000);
        // Sub-second HL: stale=0.2s, agg=50ms → HL/5 = 40ms, clamped UP to the
        // 3× floor = 150ms (previously 50ms with the 1× floor).
        assert_eq!(default_refresh_interval_ms(0.2, 50), 150);
        // FX-ish at prod agg: stale=2s, agg=200ms → HL/5 = 400ms, below the 3×
        // floor (600ms) → clamped UP to 600.
        assert_eq!(default_refresh_interval_ms(2.0, 200), 600);
        // FX-ish at agg=50ms: stale=2s → 400ms, above 3× floor (150ms) → 400.
        assert_eq!(default_refresh_interval_ms(2.0, 50), 400);
    }

    // ── Per-leg pegged cap ───────────────────────────────────────────────────
    //
    // Live mechanism (AUSD-USD lane dark): a thin Kraken book (base R/2 >> the
    // onchain composite's 1.0) goes silent; its raw share stays above any cap
    // while a UNIFORM cap `1 − (1 − c)·g₂` relaxes with Kraken's OWN fading
    // presence (g₂), so it keeps 0.85+ while `f < ACTIVE_PRESENCE` (not counted
    // active) and the onchain leg falls under FRESH_WEIGHT_SHARE_FLOOR (0.20).
    // Per-leg caps hold the fading leg by its peers' presence instead.

    /// Result of one frame: `(mark mid, [kraken share, onchain share], bit 7)`.
    fn ausd_frame(
        share_cap: f64,
        r: f64,
        silence_secs: f64,
        stale: f64,
        kraken_mid: f64,
        onchain_mid: f64,
    ) -> (f64, [f64; 2], bool) {
        let t0 = Instant::now();
        let now = t0 + Duration::from_millis((silence_secs * 1e3) as u64);
        let k =
            mk_entry(kraken_mid - 5e-5, kraken_mid + 5e-5, 1_000, 1_000, r, t0).with_mapped(true);
        let o = mk_entry(
            onchain_mid - 5e-5,
            onchain_mid + 5e-5,
            1_000,
            1_000,
            1.0,
            now,
        )
        .with_mapped(true);
        let kernel = Kernel {
            share_cap,
            ..Kernel::PEGGED
        };
        let mut sink = Vec::new();
        let (idx, _) = compute_vwap_profiled_into(1, [&k, &o], stale, kernel, now, Some(&mut sink))
            .expect("mark");
        (
            (idx.bid + idx.ask) * 0.5,
            [sink[0].share, sink[1].share],
            mitch::index::conf_fresh_weight_ok(idx.confidence),
        )
    }

    /// Silence grid covering fresh -> faded -> evicted.
    fn silences(stale: f64) -> impl Iterator<Item = f64> {
        (0..=72).map(move |i| stale * 1.2 * i as f64 / 72.0)
    }

    #[test]
    fn ausd_kraken_fade_never_goes_dark_with_the_per_leg_cap() {
        for stale in [10.0, 300.0] {
            for r in [8.0, 20.0, 100.0, 1000.0] {
                let mut baseline_dark = false;
                for sil in silences(stale) {
                    // Baseline: no pegged cap (share_cap 1.0), the live default.
                    baseline_dark |= !ausd_frame(1.0, r, sil, stale, 1.0, 1.0).2;
                    let (mid, sh, ok) = ausd_frame(0.5, r, sil, stale, 1.0001, 1.0);
                    assert!(
                        ok,
                        "stale {stale} R {r} silence {sil:.1}: dark, shares {sh:?}"
                    );
                    assert!((sh[0] + sh[1] - 1.0).abs() < 1e-9);
                    // Onchain owns at least half as soon as Kraken presence < 1.
                    if sil > 0.5 * stale + 1e-3 {
                        assert!(
                            sh[1] >= 0.5 - 1e-9,
                            "stale {stale} R {r} sil {sil:.1}: onchain {}",
                            sh[1]
                        );
                        assert!(
                            (mid - 1.0).abs() <= 1e-4 * sh[0] + 1e-9,
                            "mark off onchain: {mid}"
                        );
                        // Kraken 1 bp off: the mark stays within 1 bp of onchain.
                        assert!(
                            (mid - 1.0).abs() <= 1e-4 + 1e-9,
                            "mid {mid} at silence {sil:.1}"
                        );
                    }
                }
                // The slow (300 s) fade only goes dark at R = 1000 (w_max and the diffusion taper hold R <= 100).
                if (stale == 10.0 && r >= 20.0) || r >= 1000.0 {
                    assert!(
                        baseline_dark,
                        "stale {stale} R {r}: baseline never dark, mechanism not reproduced"
                    );
                }
            }
        }
    }

    /// 12 live (dark, up) episodes: Kraken silent `dark` seconds, then re-confirms.
    #[test]
    fn ausd_dark_up_episodes_keep_bit7() {
        let stale = 300.0;
        for r in [20.0, 100.0, 1000.0] {
            for dark in [
                120.0, 180.0, 240.0, 300.0, 360.0, 150.0, 200.0, 270.0, 330.0, 780.0, 1200.0,
                1980.0,
            ] {
                let mut sil = 0.0;
                while sil <= dark {
                    let (mid, _, ok) = ausd_frame(0.5, r, sil, stale, 1.0002, 1.0);
                    assert!(ok, "R {r} dark {dark} at +{sil}s");
                    assert!((mid - 1.0).abs() < 2.1e-4);
                    sil += 15.0;
                }
                // Back up: Kraken re-confirms, still not dark.
                assert!(ausd_frame(0.5, r, 0.0, stale, 1.0002, 1.0).2);
            }
        }
    }

    /// Onchain at 0.97, Kraken stale pinned at 1.0000: never worse than the
    /// uncapped baseline toward the stale leg.
    #[test]
    fn ausd_depeg_stale_leg_never_pulls_more_than_baseline() {
        for stale in [10.0, 300.0] {
            for r in [8.0, 100.0, 1000.0] {
                for sil in silences(stale) {
                    let new = ausd_frame(0.5, r, sil, stale, 1.0, 0.97).0;
                    let old = ausd_frame(1.0, r, sil, stale, 1.0, 0.97).0;
                    // Onchain fully present: Kraken never holds above 0.5 (mid 0.985).
                    assert!(
                        new <= 0.985 + 1e-9,
                        "stale {stale} R {r} sil {sil:.1}: {new}"
                    );
                    // The cap's pull toward the fading leg is bounded by 0.5·g·|Δ|
                    // (same bound as the uniform cap had); at g = 0 it is nil.
                    let g = freshness(sil, stale);
                    assert!(
                        new - old <= 0.5 * g * 0.03 + 1e-6,
                        "stale {stale} R {r} sil {sil:.1}: new {new} old {old}"
                    );
                    if g > 0.0 {
                        continue;
                    }
                    assert!(
                        new <= old + 1e-6,
                        "stale {stale} R {r} sil {sil:.1}: new {new} old {old}"
                    );
                }
            }
        }
    }

    /// Kraken fresh, onchain fading: Kraken is capped at 0.5 only while onchain
    /// is present; a lone live leg keeps the whole share.
    #[test]
    fn ausd_symmetry_fresh_kraken_stale_onchain() {
        let t0 = Instant::now();
        let stale = 10.0;
        let now = t0 + Duration::from_secs(0);
        let kernel = Kernel {
            share_cap: 0.5,
            ..Kernel::PEGGED
        };
        let run = |onchain_age_ms: u64| {
            let k = mk_entry(0.99995, 1.00005, 1_000, 1_000, 8.0, now).with_mapped(true);
            let mut o = mk_entry(0.99995, 1.00005, 1_000, 1_000, 1.0, now).with_mapped(true);
            o.last_update = t0 - Duration::from_millis(onchain_age_ms);
            let mut sink = Vec::new();
            let _ = compute_vwap_profiled_into(1, [&k, &o], stale, kernel, now, Some(&mut sink))
                .unwrap();
            [sink[0].share, sink[1].share]
        };
        let fresh = run(0);
        assert!((fresh[0] - 0.5).abs() < 1e-6, "both fresh: {fresh:?}");
        let half = run(7_500);
        assert!(
            half[0] > 0.5 && half[0] <= 1.0 - 0.5 * 0.5 + 1e-6,
            "onchain g .5: kraken {half:?}"
        );
        let gone = run(10_500);
        assert!(
            gone[0] > 0.97,
            "onchain absent: kraken keeps whole share {gone:?}"
        );
    }

    /// Random pairs: shares sum to 1 and the new cap never moves share toward
    /// the less fresh leg compared with the uniform-cap shares.
    #[test]
    fn per_leg_cap_moves_share_toward_the_fresher_leg() {
        let mut x = 0x9E3779B97F4A7C15u64;
        let mut u = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 11) as f64 / (1u64 << 53) as f64
        };
        let stale = 10.0;
        for _ in 0..2_000 {
            let (ra, rb) = (0.2 + 200.0 * u(), 0.2 + 200.0 * u());
            let (ta, tb) = (u() * 11.0, u() * 11.0);
            let t0 = Instant::now();
            let now = t0 + Duration::from_secs(12);
            let at = |age: f64| now - Duration::from_millis((age * 1e3) as u64);
            let a = mk_entry(0.99995, 1.00005, 1_000, 1_000, ra, at(ta)).with_mapped(true);
            let b = mk_entry(0.99995, 1.00005, 1_000, 1_000, rb, at(tb)).with_mapped(true);
            let sh = |cap: f64| {
                let mut s = Vec::new();
                let k = Kernel {
                    share_cap: cap,
                    ..Kernel::PEGGED
                };
                compute_vwap_profiled_into(1, [&a, &b], stale, k, now, Some(&mut s))
                    .map(|_| [s[0].share, s[1].share])
            };
            let (Some(off), Some(on)) = (sh(1.0), sh(0.5)) else {
                continue;
            };
            assert!((on[0] + on[1] - 1.0).abs() < 1e-9, "{on:?}");
            // Fresher leg (smaller age) never loses share to the cap.
            let (ga, gb) = (freshness(ta, stale), freshness(tb, stale));
            let (fresher, staler) = if ga > gb { (0, 1) } else { (1, 0) };
            if (ga - gb).abs() > 0.05 {
                // Each leg capped by its PEER's presence: the stale one is held by
                // the fresher peer, the fresher one only by the fading peer.
                let c = |g_other: f64| 1.0 - 0.5 * g_other;
                assert!(
                    on[staler] <= c([ga, gb][fresher]) + 1e-9,
                    "ages {ta:.2}/{tb:.2}: {on:?}"
                );
                assert!(
                    on[fresher] <= c([ga, gb][staler]) + 1e-9,
                    "ages {ta:.2}/{tb:.2}: {on:?}"
                );
                assert!(
                    on[staler] <= off[staler].max(c([ga, gb][staler])) + 1e-9,
                    "off {off:?} on {on:?}"
                );
            }
        }
    }
}

#[cfg(test)]
mod carry_tests {
    use super::*;
    use crate::shard::{FLAG_CARRY, FLAG_REAFFIRM};

    const STALE: f64 = 2.0;

    fn idx(mid: f64, flags: u8) -> Index {
        let mut i = Index::new(1, mid - 0.00005, mid + 0.00005, 0, 1_000, 1_000, 1, 1, 1, 0);
        i.flags = flags;
        i
    }

    fn leg(mid: f64, t: Instant) -> ProviderEntry {
        let mut e = ProviderEntry::new_at(idx(mid, 0), 1.0, t).with_mapped(true);
        e.ema_ipi_secs = 1.0;
        e.joined = None;
        e
    }

    /// Shares of `[frozen, live]` after `secs` of the frozen leg being carried
    /// (`carry.secs`) while the live leg prints a real frame every second.
    fn shares(carry_secs: f64, secs: u64) -> (f64, ProviderEntry) {
        let t0 = Instant::now();
        let (mut a, mut b) = (leg(1.0, t0), leg(1.0, t0));
        a.carry = CarryCfg { secs: carry_secs, tol: 0.00005, zero: 0.0002, min_peers: 1, lone: 5.0 };
        for t in 1..=secs {
            let now = t0 + Duration::from_secs(t);
            b.update_at(idx(1.0, 0), now);
            a.update_at(idx(1.0, FLAG_REAFFIRM | FLAG_CARRY), now);
        }
        let now = t0 + Duration::from_secs(secs);
        let mut sink = Vec::new();
        compute_vwap_profiled_into(1, [&a, &b], STALE, Kernel::PEGGED, now, Some(&mut sink)).unwrap();
        (sink[0].share, a)
    }

    /// Frozen 60 s replay: the carried leg's share falls monotonically from ~1/2
    /// to 0 at the carry horizon, and its age is the real-frame age throughout.
    #[test]
    fn a_frozen_carried_leg_decays_monotonically_to_the_horizon() {
        let mut prev = f64::MAX;
        for t in 1..=60u64 {
            let (share, a) = shares(60.0, t);
            assert!(share <= prev + 1e-12, "t {t}: {share} > {prev}");
            prev = share;
            let age = Instant::now().duration_since(a.last_update).as_f64();
            assert!(age >= 0.0 && a.live_at > a.last_update, "t {t}");
        }
        assert!(shares(60.0, 1).0 > 0.45);
        assert!(prev < 1e-6, "zero at the horizon: {prev}");
    }

    /// Carry frames never refresh `last_update`: the leg's age is the real age.
    #[test]
    fn carry_frames_keep_the_real_frame_time() {
        let t0 = Instant::now();
        let mut a = leg(1.0, t0);
        a.carry = CarryCfg { secs: 60.0, tol: 0.00005, zero: 0.0002, min_peers: 1, lone: 5.0 };
        let t = t0 + Duration::from_secs(30);
        a.update_at(idx(1.0, FLAG_REAFFIRM | FLAG_CARRY), t);
        assert_eq!(a.last_update, t0);
        assert_eq!(a.live_at, t);
        assert!(a.carried());
        // A real frame resets both clocks and ends the carry.
        a.update_at(idx(1.0, FLAG_REAFFIRM), t);
        assert_eq!((a.last_update, a.live_at), (t, t));
        assert!(!a.carried());
    }

    /// No horizon configured: a carry is liveness only, never a fresh frame.
    #[test]
    fn carry_flag_without_a_horizon_never_moves_last_update() {
        let t0 = Instant::now();
        let mut a = leg(1.0, t0);
        let t = t0 + Duration::from_secs(5);
        a.update_at(idx(1.0, FLAG_CARRY), t);
        assert_eq!((a.last_update, a.live_at), (t0, t));
    }

    /// Production stale (10 s): once the carries stop the leg neither returns
    /// after the horizon evicted it nor jumps back up in weight; its share only falls.
    #[test]
    fn a_leg_evicted_at_the_horizon_stays_gone_after_the_carry_stops() {
        let t0 = Instant::now();
        let (mut a, mut b) = (leg(1.0, t0), leg(1.0, t0));
        a.carry = CarryCfg { secs: 60.0, tol: 0.00005, zero: 0.0002, min_peers: 1, lone: 5.0 };
        let mut prev = f64::MAX;
        for t in 1..=120u64 {
            let now = t0 + Duration::from_secs(t);
            b.update_at(idx(1.0, 0), now);
            if t <= 40 {
                a.update_at(idx(1.0, FLAG_REAFFIRM | FLAG_CARRY), now); // carries stop at 40 s
            }
            let mut sink = Vec::new();
            compute_vwap_profiled_into(1, [&a, &b], 10.0, Kernel::PEGGED, now, Some(&mut sink)).unwrap();
            let share = sink[0].share;
            assert!(share <= prev + 1e-12, "t {t}: {share} > {prev}");
            prev = share;
            if t >= 60 {
                assert!(share < 1e-9, "t {t}: back at {share}");
            }
        }
    }

    /// The carried leg's presence falls with its time taper near the ceiling (it feeds
    /// `n_eff` and the caps), instead of staying at 1.
    #[test]
    fn a_carried_legs_presence_decays_with_the_taper() {
        let t0 = Instant::now();
        let mut a = leg(1.0, t0);
        a.carry = CarryCfg { secs: 60.0, tol: 0.00005, zero: 0.0002, min_peers: 1, lone: 5.0 };
        let now = t0 + Duration::from_secs(54);
        let b = leg(1.0, now);
        a.update_at(idx(1.0, FLAG_REAFFIRM | FLAG_CARRY), now);
        let p = compute_vwap_profiled_into(1, [&a, &b], 10.0, Kernel::PEGGED, now, None).unwrap().1;
        // Time factor at 54 s of 60 s is 0.4: the carried leg counts for well under a leg.
        assert!(p.n_eff < 1.95 && p.n_eff > 1.0, "n_eff {}", p.n_eff);
    }

    /// Frozen carried leg, peers real every second, calm (same price): its share is
    /// constant across a 45 s silence, so the quiet-but-alive book neither fades nor flaps.
    #[test]
    fn a_calm_carried_leg_keeps_its_share_across_a_long_gap() {
        let t0 = Instant::now();
        let (mut a, mut b) = (leg(1.0, t0), leg(1.0, t0));
        a.carry = CarryCfg { secs: 60.0, tol: 0.00005, zero: 0.0002, min_peers: 1, lone: 5.0 };
        let mut first = None;
        for t in 1..=45u64 {
            let now = t0 + Duration::from_secs(t);
            b.update_at(idx(1.00001, 0), now);
            a.update_at(idx(1.0, FLAG_REAFFIRM | FLAG_CARRY), now);
            let mut sink = Vec::new();
            compute_vwap_profiled_into(1, [&a, &b], 10.0, Kernel::PEGGED, now, Some(&mut sink)).unwrap();
            let s = *first.get_or_insert(sink[0].share);
            assert!((sink[0].share - s).abs() < 1e-6, "t {t}: {} vs {s}", sink[0].share);
        }
    }

    /// Bias of the mark while one carried leg is frozen at 1.0000 and its three peers jump
    /// 20 bp at t = 10 s (the pegged band): per initial share, the seconds the mark equals the
    /// frozen price and the seconds with bias over 10 bp, after the jump.
    /// `cargo test -p nxr-sdk bias_table -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bias_table() {
        for (name, w0) in [("USDE 0.69", 0.69), ("USDC bridge 0.87", 0.87)] {
            let t0 = Instant::now();
            let mut q = leg(1.0, t0);
            q.base_weight = w0;
            q.carry = CFG3;
            let mut peers: Vec<ProviderEntry> = (0..3).map(|_| leg(1.0, t0)).collect();
            for p in &mut peers {
                p.base_weight = (1.0 - w0) / 3.0;
            }
            let (mut full, mut over10) = (0u32, 0u32);
            let mut row = String::new();
            for t in 1..=40u64 {
                let now = t0 + Duration::from_secs(t);
                q.update_at(idx(1.0, FLAG_REAFFIRM | FLAG_CARRY), now);
                let px = if t >= 10 { 1.002 } else { 1.0 };
                for p in &mut peers {
                    p.update_at(idx(px, 0), now);
                }
                let mut sink = Vec::new();
                let legs = [&q, &peers[0], &peers[1], &peers[2]];
                let m = compute_vwap_profiled_into(1, legs, 10.0, Kernel::PEGGED, now, Some(&mut sink)).unwrap().0;
                let bias = ((px - (m.bid + m.ask) / 2.0) * 1e4).max(0.0);
                if t >= 10 && bias > 19.9 { full += 1; }
                if t >= 10 && bias > 10.0 { over10 += 1; }
                if [9, 10, 11, 12, 15].contains(&t) {
                    row += &format!(" t{t}: share {:.2} bias {:.1}bp;", sink[0].share, bias);
                }
            }
            println!("{name}: on-frozen {full}s, >10bp {over10}s |{row}");
        }
    }

    const CFG3: CarryCfg = CarryCfg { secs: 60.0, tol: 0.00005, zero: 0.0002, min_peers: 2, lone: 5.0 };

    fn leg_w(mid: f64, t: Instant, w: f64) -> ProviderEntry {
        let mut e = leg(mid, t);
        e.base_weight = w;
        e
    }

    fn blend(legs: &[&ProviderEntry], now: Instant) -> (f64, Vec<f64>, f64) {
        let mut sink = Vec::new();
        let (m, p) = compute_vwap_profiled_into(1, legs.iter().copied(), 10.0, Kernel::PEGGED, now, Some(&mut sink)).unwrap();
        ((m.bid + m.ask) / 2.0, sink.iter().map(|s| s.share).collect(), p.n_eff)
    }

    /// One thin live peer is no consensus: it cannot judge (or eject) a big carried leg, which
    /// is held for the short lone window only. No sudden push-out: its share only falls.
    #[test]
    fn a_single_thin_peer_cannot_eject_a_big_carried_leg_but_the_lone_window_applies() {
        let t0 = Instant::now();
        let (mut big, mut thin) = (leg_w(1.0, t0, 0.9), leg_w(1.0, t0, 0.1));
        big.carry = CFG3;
        let mut prev = f64::MAX;
        for t in 1..=12u64 {
            let now = t0 + Duration::from_secs(t);
            big.update_at(idx(1.0, FLAG_REAFFIRM | FLAG_CARRY), now);
            thin.update_at(idx(if t >= 5 { 1.0005 } else { 1.0 }, 0), now);
            let share = blend(&[&big, &thin], now).1[0];
            assert!(share <= prev + 1e-9, "t {t}: share rose {prev} -> {share}");
            prev = share;
            if t >= 5 {
                assert!(share < 1e-9, "t {t}: held past the lone window: {share}");
            }
        }
    }

    /// Three live peers agreeing do push a diverged carried leg out, and the reference is
    /// weighted: a thin outlier among them does not move it.
    #[test]
    fn a_peer_consensus_pushes_a_diverged_carried_leg_out_and_the_reference_is_weighted() {
        let t0 = Instant::now();
        let mut q = leg_w(1.0, t0, 0.6);
        q.carry = CFG3;
        let mut peers = [leg_w(1.0, t0, 0.2), leg_w(1.0, t0, 0.15), leg_w(1.0, t0, 0.05)];
        let now = t0 + Duration::from_secs(5);
        q.update_at(idx(1.0, FLAG_REAFFIRM | FLAG_CARRY), now);
        for (p, px) in peers.iter_mut().zip([1.0, 1.0, 1.002]) {
            p.update_at(idx(px, 0), now);
        }
        assert!(blend(&[&q, &peers[0], &peers[1], &peers[2]], now).1[0] > 0.5, "thin outlier is outweighed");
        for p in &mut peers[..2] {
            p.update_at(idx(1.002, 0), now);
        }
        assert!(blend(&[&q, &peers[0], &peers[1], &peers[2]], now).1[0] < 1e-9, "the peer weight moved");
    }

    /// Peers drift +2 bp over 10 s and hold: the frozen leg stops pinning the mark quickly.
    #[test]
    fn a_slow_depeg_does_not_ride_the_frozen_price() {
        for w0 in [0.69, 0.87] {
            let t0 = Instant::now();
            let mut q = leg_w(1.0, t0, w0);
            q.carry = CFG3;
            let mut peers: Vec<_> = (0..3).map(|_| leg_w(1.0, t0, (1.0 - w0) / 3.0)).collect();
            let (mut over1, mut max_bias) = (0, 0.0f64);
            for t in 1..=60u64 {
                let now = t0 + Duration::from_secs(t);
                q.update_at(idx(1.0, FLAG_REAFFIRM | FLAG_CARRY), now);
                let px = 1.0 + 0.0002f64.min(0.00002 * t as f64);
                for p in &mut peers {
                    p.update_at(idx(px, 0), now);
                }
                let bias = (px - blend(&[&q, &peers[0], &peers[1], &peers[2]], now).0) * 1e4;
                max_bias = max_bias.max(bias);
                over1 += usize::from(bias > 1.0);
            }
            println!("slow depeg w0 {w0}: bias>1bp {over1}s max {max_bias:.2}bp");
            assert!(over1 <= 8 && max_bias < 2.0, "w0 {w0}: {over1}s over 1 bp, max {max_bias}");
        }
    }

    /// A quiet leg confirmed by carries every 500 ms is a 0.5 s cadence leg, not a 48 s one:
    /// right after each real frame its share does not dip.
    #[test]
    fn the_cadence_ema_follows_confirmations_not_real_frames() {
        let t0 = Instant::now();
        let (mut a, mut b) = (leg(1.0, t0), leg(1.0, t0));
        a.carry = CarryCfg { secs: 60.0, tol: 0.00005, zero: 0.0002, min_peers: 1, lone: 5.0 };
        a.ema_ipi_secs = 48.0;
        let (mut lo, mut hi) = (1.0f64, 0.0f64);
        for ms in (0..=200_000u64).step_by(250) {
            let now = t0 + Duration::from_millis(ms);
            if ms % 1000 == 0 {
                b.update_at(idx(1.0, 0), now);
            }
            if ms % 48_000 == 0 && ms > 0 {
                a.update_at(idx(1.0, FLAG_REAFFIRM), now);
            } else if ms % 1000 == 500 {
                a.update_at(idx(1.0, FLAG_REAFFIRM | FLAG_CARRY), now);
            }
            if ms > 100_000 {
                let s = blend(&[&a, &b], now).1[0];
                (lo, hi) = (lo.min(s), hi.max(s));
            }
        }
        assert!(hi - lo < 0.02, "share ranged {lo}..{hi}");
    }

    /// Quiet night: every leg carried, nobody to judge by. The lone window applies; past it
    /// nothing is alive (the same as the 5 s carry it replaces).
    #[test]
    fn all_legs_carried_are_held_for_the_lone_window_only() {
        let t0 = Instant::now();
        let mut ls: Vec<_> = (0..3).map(|_| { let mut e = leg(1.0, t0); e.carry = CFG3; e }).collect();
        for t in 1..=12u64 {
            let now = t0 + Duration::from_secs(t);
            for l in &mut ls {
                l.update_at(idx(1.0, FLAG_REAFFIRM | FLAG_CARRY), now);
            }
            let alive = compute_vwap_profiled_into(1, ls.iter(), 10.0, Kernel::PEGGED, now, None).is_some();
            assert_eq!(alive, t < 5, "t {t}");
        }
    }
}

/// Ports of the adversarial review hunts N1 to N6 (frozen carried leg against peers that
/// jump, go quiet, drop out, or confirm slowly).
#[cfg(test)]
mod carry_hunts {
    use super::*;
    use crate::shard::{FLAG_CARRY, FLAG_REAFFIRM};
    const C: u8 = FLAG_REAFFIRM | FLAG_CARRY;
    const CFG: CarryCfg = CarryCfg { secs: 60.0, tol: 0.5e-4, zero: 2e-4, min_peers: 2, lone: 5.0 };

    fn idx(mid: f64, flags: u8) -> Index {
        let mut i = Index::new(1, mid - 0.00005, mid + 0.00005, 0, 1_000, 1_000, 1, 1, 1, 0);
        i.flags = flags;
        i
    }
    fn leg(mid: f64, t: Instant, w: f64) -> ProviderEntry {
        let mut e = ProviderEntry::new_at(idx(mid, 0), w, t).with_mapped(true);
        e.ema_ipi_secs = 1.0;
        e.joined = None;
        e
    }
    fn run(legs: &[&ProviderEntry], now: Instant) -> Option<(f64, Vec<f64>)> {
        let mut sink = Vec::new();
        let (m, _) = compute_vwap_profiled_into(1, legs.iter().copied(), 10.0, Kernel::PEGGED, now, Some(&mut sink))?;
        Some(((m.bid + m.ask) / 2.0, sink.iter().map(|s| s.share).collect()))
    }
    fn t0() -> Instant {
        Instant::now() + Duration::from_secs(100)
    }

    /// Frozen leg + ONE live venue that jumps 20 bp 0.5 s after the leg's last real frame (fewer
    /// than `min_peers`), carried for `carry_ms`. Returns `(seconds the leg is still in the
    /// blend, seconds above 10 bp of bias)`.
    fn two_venue(w0: f64, carry_ms: u64, third_dark: bool) -> (f64, f64) {
        let t0 = t0();
        let mut q = leg(1.0, t0, w0);
        q.carry = CFG;
        let mut p = leg(1.0, t0, 1.0 - w0);
        let d = leg(1.0, t0, 0.0001);
        let (mut last_in, mut o10) = (0.0, 0.0);
        for ms in (100..=90_000u64).step_by(100) {
            let now = t0 + Duration::from_millis(ms);
            let px = if ms >= 500 { 1.002 } else { 1.0 };
            if ms % 1000 == 0 {
                p.update_at(idx(px, 0), now);
            }
            if ms % 500 == 0 && ms <= carry_ms {
                q.update_at(idx(1.0, C), now);
            }
            let legs: Vec<&ProviderEntry> = if third_dark { vec![&q, &p, &d] } else { vec![&q, &p] };
            let Some((m, sh)) = run(&legs, now) else { continue };
            if ms >= 500 {
                o10 += 0.1 * f64::from(u8::from((px - m) * 1e4 > 10.0));
                if sh[0] > 1e-9 {
                    last_in = ms as f64 / 1000.0;
                }
            }
        }
        (last_in, o10)
    }

    /// N1: a lone live venue (below `min_peers`, even with a dark third listed) cannot hold a
    /// frozen leg past the lone window, whatever the forwarder carried it for.
    #[test]
    fn n1_a_lone_live_venue_cannot_hold_a_frozen_leg_past_the_lone_window() {
        for w0 in [0.5, 0.69, 0.87] {
            // Carries for 5 s, or for the forwarder's full 60 s window (a Bybit-style duplicate
            // snapshot made it pick the long one): the core holds the leg for the lone window only.
            for carry_ms in [5_000u64, 60_000] {
                for dark in [false, true] {
                    let (last_in, o10) = two_venue(w0, carry_ms, dark);
                    assert!(last_in <= 5.6 && o10 <= 5.0, "w0 {w0} carry {carry_ms} dark {dark}: in until {last_in}s, >10bp {o10}s");
                }
            }
        }
    }

    /// N3: peers confirming every `cad` s sit `d` bp from a calm frozen carried leg; the excess
    /// pull of the mark toward the frozen price stays under half a bp (measured peak 0.32).
    #[test]
    fn n3_slow_peers_pull_the_mark_toward_a_calm_carried_leg_by_under_half_a_bp() {
        for cad in [1u64, 5, 10] {
            for w0 in [1.0 / 3.0, 0.69] {
                for d_bp in [0.25, 0.5, 1.0, 1.5] {
                    let t0 = t0();
                    let wp = (1.0 - w0) / 2.0;
                    let mut q = leg(1.0, t0, w0);
                    q.carry = CFG;
                    let px = 1.0 + d_bp * 1e-4;
                    let mut ps = [leg(px, t0, wp), leg(px, t0, wp)];
                    for p in &mut ps {
                        p.ema_ipi_secs = cad as f64;
                    }
                    for ms in (100..=50_000u64).step_by(100) {
                        let now = t0 + Duration::from_millis(ms);
                        if ms % (cad * 1000) == 0 {
                            for p in &mut ps {
                                p.update_at(idx(px, 0), now);
                            }
                        }
                        if ms % 500 == 0 {
                            q.update_at(idx(1.0, C), now);
                        }
                        if ms >= 20_000
                            && let Some((_, sh)) = run(&[&q, &ps[0], &ps[1]], now)
                        {
                            // Excess pull toward the frozen price vs. the leg at its base share.
                            let excess = (sh[0] - w0).max(0.0) * d_bp;
                            assert!(excess < 0.5, "cad {cad} w0 {w0:.2} d {d_bp}: excess pull {excess} bp at {ms} ms");
                        }
                    }
                }
            }
        }
    }

    /// N4: calm carried leg against a 1 s peer sampled every 100 ms: no sawtooth.
    #[test]
    fn n4_no_sawtooth_between_peer_frames() {
        let cfg = CarryCfg { secs: 60.0, tol: 2e-4, zero: 5e-4, min_peers: 1, lone: 5.0 };
        let t0 = t0();
        let (mut a, mut b) = (leg(1.0, t0, 1.0), leg(1.0, t0, 1.0));
        a.carry = cfg;
        let (mut lo, mut hi) = (1.0f64, 0.0f64);
        for ms in (100..=40_000u64).step_by(100) {
            let now = t0 + Duration::from_millis(ms);
            if ms % 1000 == 0 {
                b.update_at(idx(1.0, 0), now);
            }
            if ms % 500 == 0 {
                a.update_at(idx(1.0, C), now);
            }
            if ms > 5_000 {
                let s = run(&[&a, &b], now).unwrap().1[0];
                (lo, hi) = (lo.min(s), hi.max(s));
            }
        }
        assert!(hi - lo < 0.02, "share ranged {lo}..{hi}");
    }

    /// H1: two live peers jump 20 bp and eject q; one then goes fully dark. q stays out.
    #[test]
    fn h1_an_ejected_leg_stays_out_when_a_peer_goes_dark() {
        for (w0, dark_at) in [(0.87, 10_000u64), (0.69, 10_000), (0.87, 3_000)] {
            let t0 = t0();
            let mut q = leg(1.0, t0, w0);
            q.carry = CFG;
            let mut p1 = leg(1.0, t0, (1.0 - w0) * 0.6);
            let mut p2 = leg(1.0, t0, (1.0 - w0) * 0.4);
            let (mut o10, mut ejected) = (0.0, false);
            for ms in (100..=60_000u64).step_by(100) {
                let now = t0 + Duration::from_millis(ms);
                let px = if ms >= 500 { 1.002 } else { 1.0 };
                if ms % 1000 == 0 {
                    p1.update_at(idx(px, 0), now);
                    if ms <= dark_at {
                        p2.update_at(idx(px, 0), now);
                    }
                }
                if ms % 500 == 0 {
                    q.update_at(idx(1.0, C), now);
                }
                let Some((m, sh)) = run(&[&q, &p1, &p2], now) else { continue };
                if ms >= 2_000 {
                    ejected |= sh[0] < 1e-9;
                    // Once ejected it stays out, even after p2 is dark and ages past `stale`.
                    assert!(!ejected || sh[0] < 1e-9, "w0 {w0} dark at {dark_at}: back at {ms} ms ({})", sh[0]);
                    o10 += 0.1 * f64::from(u8::from((px - m) * 1e4 > 10.0));
                }
            }
            assert!(ejected && o10 <= 1.0, "w0 {w0} dark at {dark_at}: ejected {ejected}, >10bp {o10}s");
        }
    }

    /// D1: q frozen and carried; d's last real frame is 200 ms NEWER than q's at the old price,
    /// then d goes dark (mode 0) or is carried itself (mode 1); one live venue p jumps 20 bp.
    /// d may eject q but never hold it past `stale`: only p (one live holder) is left, so q is
    /// not on the long path (54 to 58 s above 10 bp before).
    #[test]
    fn d1_a_dark_or_carried_newer_leg_cannot_hold_a_frozen_leg() {
        for mode in [0u8, 1] {
            for (w0, wd) in [(0.5, 0.3), (0.69, 0.2), (0.5, 0.1), (0.3, 0.4), (0.87, 0.1)] {
                let t0 = t0();
                let mut q = leg(1.0, t0, w0);
                q.carry = CFG;
                let mut d = leg(1.0, t0, wd);
                d.carry = CFG;
                let mut p = leg(1.0, t0, 1.0 - w0 - wd);
                let (mut last_in, mut o10) = (0.0, 0.0);
                for ms in (100..=90_000u64).step_by(100) {
                    let now = t0 + Duration::from_millis(ms);
                    let px = if ms >= 500 { 1.002 } else { 1.0 };
                    if ms == 200 {
                        d.update_at(idx(1.0, 0), now);
                    }
                    if mode == 1 && ms % 500 == 0 && ms > 200 {
                        d.update_at(idx(1.0, C), now);
                    }
                    if ms % 1000 == 0 {
                        p.update_at(idx(px, 0), now);
                    }
                    if ms % 500 == 0 {
                        q.update_at(idx(1.0, C), now);
                    }
                    let Some((m, sh)) = run(&[&q, &d, &p], now) else { continue };
                    if ms >= 500 {
                        o10 += 0.1 * f64::from(u8::from((px - m) * 1e4 > 10.0));
                        if sh[0] > 1e-9 {
                            last_in = ms as f64 / 1000.0;
                        }
                    }
                }
                // Dark (mode 0) it still counts as a holder until `stale` (10 s) passes; carried
                // (mode 1) it never holds: the lone window.
                let bound = if mode == 0 { 10.3 } else { 5.6 };
                assert!(last_in <= bound && o10 <= bound, "mode {mode} w0 {w0} wd {wd}: in until {last_in}s, >10bp {o10}s");
            }
        }
    }

    /// N6: peers move 20 bp with real frames, then go quiet at the new level and are carried
    /// themselves: the frozen old-price leg does not come back (~20 bp bias for 49 to 56 s before).
    #[test]
    fn n6_peers_that_move_then_go_quiet_still_eject_the_frozen_leg() {
        for (w0, quiet_after) in [(0.69, 3_000u64), (0.87, 3_000), (0.87, 8_000)] {
            let t0 = t0();
            let mut q = leg(1.0, t0, w0);
            q.carry = CFG;
            let mut ps: Vec<_> = (0..3)
                .map(|_| {
                    let mut e = leg(1.0, t0, (1.0 - w0) / 3.0);
                    e.carry = CFG;
                    e
                })
                .collect();
            let (mut on, mut o10) = (0.0, 0.0);
            for ms in (100..=60_000u64).step_by(100) {
                let now = t0 + Duration::from_millis(ms);
                let px = if ms >= 500 { 1.002 } else { 1.0 };
                for p in &mut ps {
                    if ms % 1000 == 0 && ms <= quiet_after {
                        p.update_at(idx(px, 0), now);
                    } else if ms % 500 == 0 && ms > quiet_after {
                        p.update_at(idx(px, C), now);
                    }
                }
                if ms % 500 == 0 {
                    q.update_at(idx(1.0, C), now);
                }
                let Some((m, _)) = run(&[&q, &ps[0], &ps[1], &ps[2]], now) else { break };
                let b = (px - m) * 1e4;
                if ms >= 500 {
                    on += 0.1 * f64::from(u8::from(b > 19.9));
                    o10 += 0.1 * f64::from(u8::from(b > 10.0));
                }
            }
            assert!(o10 <= 1.0 && on <= 1.0, "w0 {w0} quiet after {quiet_after}: on-frozen {on:.1}s >10bp {o10:.1}s");
        }
    }

    /// S1: q carried at the old price; `nd` newer legs (total weight `wd`) print one real frame at
    /// the old price then go dark (mode 0) or are carried (mode 1); TWO live venues jump 20 bp.
    /// The live legs hold q and set the reference, so the dark or carried ones cannot shield it
    /// (59.9 s in, 52 s above 10 bp before).
    #[test]
    fn s1_dark_newer_legs_shield_while_live_legs_hold() {
        for mode in [0u8, 1] {
            for (w0, wd, nd) in [(0.3, 0.0, 0usize), (0.3, 0.4, 1), (0.3, 0.4, 3), (0.2, 0.5, 2), (0.4, 0.4, 2), (0.5, 0.3, 1)] {
                let t0 = t0();
                let mut q = leg(1.0, t0, w0);
                q.carry = CFG;
                let mut ds: Vec<ProviderEntry> = (0..nd)
                    .map(|_| {
                        let mut d = leg(1.0, t0, wd / nd as f64);
                        d.carry = CFG;
                        d
                    })
                    .collect();
                let wl = (1.0 - w0 - wd) / 2.0;
                let (mut p1, mut p2) = (leg(1.0, t0, wl), leg(1.0, t0, wl));
                let (mut last_in, mut o10) = (0.0, 0.0);
                for ms in (100..=90_000u64).step_by(100) {
                    let now = t0 + Duration::from_millis(ms);
                    let px = if ms >= 500 { 1.002 } else { 1.0 };
                    for d in ds.iter_mut() {
                        if ms == 200 {
                            d.update_at(idx(1.0, 0), now);
                        }
                        if mode == 1 && ms % 500 == 0 && ms > 200 {
                            d.update_at(idx(1.0, C), now);
                        }
                    }
                    if ms % 1000 == 0 {
                        p1.update_at(idx(px, 0), now);
                    }
                    if ms % 1000 == 300 {
                        p2.update_at(idx(px, 0), now);
                    }
                    if ms % 500 == 0 {
                        q.update_at(idx(1.0, C), now);
                    }
                    let mut all: Vec<&ProviderEntry> = vec![&q, &p1, &p2];
                    all.extend(ds.iter());
                    let Some((m, sh)) = run(&all, now) else { continue };
                    if ms >= 1_500 {
                        o10 += 0.1 * f64::from(u8::from((px - m) * 1e4 > 10.0));
                        if sh[0] > 1e-9 {
                            last_in = ms as f64 / 1000.0;
                        }
                    }
                }
                // Dark legs still count as peers until `stale` (10 s); carried ones never.
                let bound = if mode == 0 { 9.0 } else { 0.5 };
                assert!(o10 <= bound && last_in <= if mode == 0 { 10.3 } else { 5.6 },
                    "mode {mode} w0 {w0} wd {wd} nd {nd}: in until {last_in}s, >10bp {o10}s");
            }
        }
    }

    /// P1: peers drift away linearly from t = 10 s (2 bp per second of 10): the frozen leg never
    /// pins the mark more than a bp or two, and the mark never steps more than a bp in a second.
    #[test]
    fn p1_linear_drift_never_rides_the_frozen_price() {
        for w0 in [0.69, 0.87] {
            let t0 = t0();
            let mut q = leg(1.0, t0, w0);
            q.carry = CFG;
            let mut peers: Vec<_> = (0..3).map(|_| leg(1.0, t0, (1.0 - w0) / 3.0)).collect();
            let (mut maxb, mut maxstep, mut prev) = (0.0f64, 0.0f64, 1.0f64);
            for t in 1..=60u64 {
                let now = t0 + Duration::from_secs(t);
                q.update_at(idx(1.0, C), now);
                let px = 1.0 + 0.00002 * (t.saturating_sub(10)) as f64;
                for p in &mut peers {
                    p.update_at(idx(px, 0), now);
                }
                let (m, _) = run(&[&q, &peers[0], &peers[1], &peers[2]], now).unwrap();
                maxb = maxb.max((px - m) * 1e4);
                maxstep = maxstep.max(((m - prev) * 1e4).abs());
                prev = m;
            }
            assert!(maxb < 2.0 && maxstep < 3.0, "w0 {w0}: max bias {maxb} bp, max 1 s step {maxstep} bp");
        }
    }

    /// P1c: peers jump 20 bp at t = 10 s: the mark is on the frozen price for at most a second.
    #[test]
    fn p1c_a_20bp_jump_leaves_the_frozen_price_at_once() {
        for w0 in [0.69, 0.87] {
            let t0 = t0();
            let mut q = leg(1.0, t0, w0);
            q.carry = CFG;
            let mut peers: Vec<_> = (0..3).map(|_| leg(1.0, t0, (1.0 - w0) / 3.0)).collect();
            let (mut on, mut o10) = (0, 0);
            for t in 1..=40u64 {
                let now = t0 + Duration::from_secs(t);
                q.update_at(idx(1.0, C), now);
                let px = if t >= 10 { 1.002 } else { 1.0 };
                for p in &mut peers {
                    p.update_at(idx(px, 0), now);
                }
                let (m, _) = run(&[&q, &peers[0], &peers[1], &peers[2]], now).unwrap();
                let b = (px - m) * 1e4;
                on += i32::from(t >= 10 && b > 19.9);
                o10 += i32::from(t >= 10 && b > 10.0);
            }
            assert!(on <= 1 && o10 <= 1, "w0 {w0}: on-frozen {on}s, >10bp {o10}s");
        }
    }

    /// S2: a holder confirming around the `stale` edge (p2 every k s) churns the holder count.
    /// Calm quotes: q never flips out of the blend or moves the mark; 1 bp off: no step above 1 bp.
    #[test]
    fn s2_holder_churn_at_the_stale_edge_does_not_flip_a_calm_leg() {
        for px in [1.0, 1.0001, 1.00015] {
            for k in [5_000u64, 9_500, 10_000, 10_100, 10_500, 12_000, 20_000] {
                let t0 = t0();
                let mut q = leg(1.0, t0, 0.5);
                q.carry = CFG;
                let (mut p1, mut p2) = (leg(px, t0, 0.25), leg(px, t0, 0.25));
                let (mut prev_m, mut maxstep) = (None::<f64>, 0.0f64);
                for ms in (100..=40_000u64).step_by(100) {
                    let now = t0 + Duration::from_millis(ms);
                    if ms % 1000 == 0 {
                        p1.update_at(idx(px, 0), now);
                    }
                    if ms % k == 0 {
                        p2.update_at(idx(px, 0), now);
                    }
                    if ms % 500 == 0 {
                        q.update_at(idx(1.0, C), now);
                    }
                    let Some((m, _)) = run(&[&q, &p1, &p2], now) else { continue };
                    if let Some(pm) = prev_m {
                        maxstep = maxstep.max(((m - pm) * 1e4).abs());
                    }
                    prev_m = Some(m);
                }
                assert!(maxstep < 1.0, "px {px} k {k}: mark stepped {maxstep} bp");
            }
        }
    }
}

#[cfg(test)]
mod shock_tests {
    use super::*;

    const TICKER: u64 = 448509915440349184;
    const STALE: f64 = 10.0;
    /// The evaluation instant (grid less watermark) these tests hang the venue clock on.
    const NOW_MS: i64 = 10_000_000;

    fn cfg(enabled: bool) -> IndexShockCfg {
        IndexShockCfg { enabled, ..IndexShockCfg::default() }
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn index_at(mid: f64) -> Index {
        let half = mid * 0.0001;
        Index::new(TICKER, mid - half, mid + half, 16, 1_000, 1_000, 10, 1, 1, 0)
    }

    fn index_wide(mid: f64) -> Index {
        let half = mid * 0.0005;
        Index::new(TICKER, mid - half, mid + half, 16, 1_000, 1_000, 10, 1, 1, 0)
    }

    /// Test-only exchange key: the operator prefix. Production seats name the operator
    /// themselves (`weights::exchange_key`), so the SDK owns no venue naming.
    fn exkey(provider: &str) -> u32 {
        provider
            .split('_')
            .next()
            .unwrap_or_default()
            .bytes()
            .fold(0x811c_9dc5u32, |h, b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193))
            .max(1)
    }

    fn pid(name: &str) -> u16 {
        ((exkey(name) >> 8) & 0xFFFF) as u16 + 1
    }

    /// A leg on a named venue whose newest venue frame is `age_ms` before `now_ms`, with window move `mv`.
    /// Its peak is that move, reached at its venue time. `last_update` is the ARRIVAL stamp.
    fn leg(now: Instant, now_ms: i64, mid: f64, age_ms: u64, mv: f64, provider: &str) -> ProviderEntry {
        let mut e = ProviderEntry::new_at(index_at(mid), 1.0, now).with_mapped(true);
        e.last_update = now - ms(age_ms);
        e.live_at = e.last_update;
        e.ema_ipi_secs = 0.1;
        e.joined = None;
        e.exchange = exkey(provider);
        e.provider_id = pid(provider);
        e.venue_ms = now_ms - age_ms as i64;
        e.venue_age = Some(ms(age_ms));
        e.move_w = mv;
        e.peak_w = mv;
        e.peak_ms = e.venue_ms;
        e.move_dir = if mv > 0.0 { 1.0 } else if mv < 0.0 { -1.0 } else { 0.0 };
        e
    }

    fn bits(idx: &Index) -> (u64, u64, u16) {
        (idx.bid.to_bits(), idx.ask.to_bits(), idx.ci)
    }

    fn thr_floor(k: &Kernel, c: &IndexShockCfg) -> f64 {
        (c.k_sigma * k.sigma_floor * c.window_secs.sqrt()).max(c.floor_bp * 1e-4)
    }

    fn shock(es: &[ProviderEntry], now: Instant, now_ms: i64, c: &IndexShockCfg) -> Option<(Index, WeightProfile)> {
        compute_vwap_shock_into(TICKER, es.iter(), STALE, Kernel::MAJOR, now, now_ms, c, None)
    }

    fn plain(es: &[ProviderEntry], now: Instant) -> Index {
        compute_vwap_profiled_into(TICKER, es.iter(), STALE, Kernel::MAJOR, now, None).unwrap().0
    }

    /// Five quiet laggers plus four leaders (two per exchange): the leaders' window move is `mv`.
    fn micro_book(now: Instant, now_ms: i64, mv: f64) -> Vec<ProviderEntry> {
        let mut es: Vec<ProviderEntry> = (0..5).map(|i| leg(now, now_ms, 100.0, 300, 0.0, &format!("v{i}_spot"))).collect();
        for p in ["okx_swap", "okx_spot", "bybit_swap", "bybit_spot"] {
            es.push(leg(now, now_ms, 100.0 * (1.0 + mv), 40, mv, p));
        }
        es
    }

    /// Same shape as [`micro_book`] but every moving leg on its OWN exchange.
    fn seat_book(now: Instant, now_ms: i64, mv: f64) -> Vec<ProviderEntry> {
        let mut es: Vec<ProviderEntry> = (0..5).map(|i| leg(now, now_ms, 100.0, 300, 0.0, &format!("v{i}_spot"))).collect();
        for p in ["okx_swap", "bybit_swap", "kraken_swap", "gate_swap"] {
            es.push(leg(now, now_ms, 100.0 * (1.0 + mv), 40, mv, p));
        }
        es
    }

    /// Nine venues on five exchanges, a fixed 2 bp basis, zero window move, and a re-drawn ±1 retained
    /// direction per leg (the ring's last move, which random ticks scatter).
    fn calm_book(now: Instant, seed: u64) -> Vec<ProviderEntry> {
        let names = ["okx_swap", "okx_spot", "bybit_swap", "bybit_spot", "gate_spot", "kraken_spot", "x_spot", "y_spot", "z_spot"];
        let ages = [0u64, 40, 90, 150, 10, 250, 60, 0, 120];
        let mut s = seed;
        (0..names.len())
            .map(|i| {
                s = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                let mid = if i % 2 == 0 { 100.0 } else { 100.02 };
                let mut e = leg(now, NOW_MS, mid, ages[i], 0.0, names[i]);
                e.move_dir = if (s >> 33) & 1 == 0 { 1.0 } else { -1.0 };
                e
            })
            .collect()
    }

    /// Calm with a persistent basis, sub-bp steps and a wide-tick venue: nothing qualifies, so the
    /// blend-on result is the plain composite bit for bit, and the sink still carries every leg.
    #[test]
    fn calm_random_dirs_no_fire() {
        let now = Instant::now() + Duration::from_secs(10);
        for seed in 1..=8u64 {
            let mut es = calm_book(now, seed);
            es[2].index = index_wide(100.0);
            let (off, poff) = compute_vwap_profiled_into(TICKER, es.iter(), STALE, Kernel::MAJOR, now, None).unwrap();
            let mut rows = Vec::new();
            let (on, pon) = compute_vwap_shock_into(TICKER, es.iter(), STALE, Kernel::MAJOR, now, NOW_MS, &cfg(true), Some(&mut rows)).unwrap();
            assert_eq!(bits(&on), bits(&off), "calm must not fire (seed {seed})");
            assert_eq!(pon.n_eff.to_bits(), poff.n_eff.to_bits());
            assert_eq!(pon.shock_strength, 0.0);
            assert_eq!(rows.len(), es.len(), "plain path must fill the sink");
        }
    }

    /// A 10 bp move arriving as 10 ms micro-ticks on two exchanges reaches half the move by
    /// 150 ms, never retraces, and holds while the laggers stay behind.
    #[test]
    fn microtick_half_move_by_150() {
        let base = Instant::now() + Duration::from_secs(10);
        let c = cfg(true);
        let full = 0.0010;
        let mv_at = |dt: u64| full * (dt.min(100) as f64 / 100.0);
        let mid_at = |dt: u64, cc: &IndexShockCfg| {
            let now = base + ms(dt);
            let now_ms = NOW_MS + dt as i64;
            let es = micro_book(now, now_ms, mv_at(dt));
            shock(&es, now, now_ms, cc).map_or_else(|| plain(&es, now).mid(), |x| x.0.mid())
        };
        let half = 100.0 * (1.0 + full / 2.0);
        assert!((0..=150).step_by(10).any(|dt| mid_at(dt, &c) >= half), "no half move by 150 ms");
        assert!(mid_at(150, &cfg(false)) < half, "blend off should lag");
        let mut prev = 0.0;
        for dt in (0..=300).step_by(10) {
            let m = mid_at(dt, &c);
            assert!(m >= prev - 1e-9, "retrace at {dt} ms: {prev} -> {m}");
            prev = m;
        }
        assert!(mid_at(300, &c) >= mid_at(150, &c) - 1e-12, "retraced before laggers caught up");
    }

    /// Laggards micro-ticking sub-threshold noise do not veto the leaders.
    #[test]
    fn laggers_microtick_no_veto() {
        let now = Instant::now() + Duration::from_secs(10);
        let mut es = micro_book(now, NOW_MS, 0.0010);
        for (i, e) in es.iter_mut().take(5).enumerate() {
            e.move_w = if i % 2 == 0 { 0.000_02 } else { -0.000_02 };
        }
        let (on, p) = shock(&es, now, NOW_MS, &cfg(true)).unwrap();
        assert!(p.shock_strength > 0.0, "micro-ticking laggers must not veto");
        assert!(on.mid() > plain(&es, now).mid());
    }

    /// One exchange's spot+perp moving, plus a 3% mirror venue, is one group: never a shock.
    #[test]
    fn one_group_never_fires() {
        let now = Instant::now() + Duration::from_secs(10);
        let mv = (100.5f64 / 100.0).ln();
        let mut es: Vec<ProviderEntry> = (0..8).map(|i| leg(now, NOW_MS, 100.0, 0, 0.0, &format!("v{i}_spot"))).collect();
        for p in ["okx_swap", "okx_spot"] {
            es.push(leg(now, NOW_MS, 100.5, 40, mv, p));
        }
        let mut mirror = leg(now, NOW_MS, 100.5, 40, mv, "mirror_swap");
        mirror.base_weight = 0.3;
        es.push(mirror);
        let off = plain(&es, now);
        let (on, p) = shock(&es, now, NOW_MS, &cfg(true)).unwrap();
        assert_eq!(bits(&on), bits(&off));
        assert_eq!(p.shock_strength, 0.0);
    }

    /// Two colluding venues at 0.15 base each against three quiet 0.2 venues do fire, but the FINAL share of
    /// each is bounded by `max_share`, the mark displacement by `k_cap·thr`, and the CI widens.
    #[test]
    fn colluders_bounded_by_cap() {
        let now = Instant::now() + Duration::from_secs(10);
        let k = Kernel::MAJOR;
        let step = 0.005f64;
        let mv = (1.0 + step).ln();
        let mut es: Vec<ProviderEntry> = (0..3)
            .map(|i| {
                let mut e = leg(now, NOW_MS, 100.0, 300, 0.0, &format!("honest{i}_spot"));
                e.base_weight = 0.2;
                e
            })
            .collect();
        for p in ["colla_swap", "collb_swap"] {
            let mut e = leg(now, NOW_MS, 100.0 * (1.0 + step), 40, mv, p);
            e.base_weight = 0.15;
            es.push(e);
        }
        let c = cfg(true);
        let (off, _) = compute_vwap_profiled_into(TICKER, es.iter(), STALE, k, now, None).unwrap();
        let mut rows = Vec::new();
        let (on, p) = compute_vwap_shock_into(TICKER, es.iter(), STALE, k, now, NOW_MS, &c, Some(&mut rows)).unwrap();
        assert!(p.shock_strength > 0.0, "two colluders at 0.15 must fire");
        for row in rows.iter().skip(3) {
            assert!(row.share <= 0.5 + 1e-9, "colluder share {} past max_share", row.share);
        }
        let ref_mid = (off.bid + off.ask) * 0.5;
        let disp = (on.mid() - ref_mid) / ref_mid;
        assert!(disp <= c.k_cap * thr_floor(&k, &c) + 1e-9, "displacement {disp} past k_cap*thr");
        assert!(on.mid() <= 100.0 * (1.0 + step) + 1e-9, "move past the step");
        assert!(on.mid() > ref_mid);
        assert!(mitch::common::ci_decode(on.ci) > mitch::common::ci_decode(off.ci), "concentrated shock must widen ci");
    }

    /// A 10 bp step held by its peak for 2 s with laggers converging at 1 s. Returns the mark per 50 ms.
    /// `unstamped` adds a venue with no venue stamp at the new level: it never leads and never vetoes.
    fn held_mids(unstamped: bool) -> Vec<f64> {
        let base = Instant::now() + Duration::from_secs(10);
        let c = cfg(true);
        let step = 0.0010f64;
        let new = 100.0 * (1.0 + step);
        (0..=40)
            .map(|k| {
                let dt = k * 50;
                let now = base + ms(dt);
                let now_ms = NOW_MS + dt as i64;
                let conv = (dt as f64 / 1000.0).min(1.0);
                let mut es: Vec<ProviderEntry> = (0..5)
                    .map(|i| leg(now, now_ms, 100.0 + (new - 100.0) * conv, 20, 0.0, &format!("lag{i}_spot")))
                    .collect();
                for p in ["okx_swap", "bybit_swap", "kraken_swap", "gate_swap"] {
                    let mut e = leg(now, now_ms, new, 20, 0.0, p);
                    // The step's peak, held in the ring from its venue time; the window move has aged out.
                    e.peak_w = step;
                    e.peak_ms = NOW_MS;
                    e.move_dir = if dt <= 600 { 1.0 } else { 0.0 };
                    es.push(e);
                }
                if unstamped {
                    let mut u = leg(now, now_ms, new, 20, 0.0, "unst_swap");
                    u.venue_ms = 0;
                    u.venue_age = None;
                    es.push(u);
                }
                shock(&es, now, now_ms, &c).map_or_else(|| plain(&es, now).mid(), |x| x.0.mid())
            })
            .collect()
    }

    /// A held step never retraces, and ends at the new level once the laggers have caught up.
    #[test]
    fn hold_no_retrace_past_window() {
        let mids = held_mids(false);
        for (k, pair) in mids.windows(2).enumerate() {
            assert!(pair[1] >= pair[0] - 1e-9, "retrace at {} ms: {} -> {}", (k + 1) * 50, pair[0], pair[1]);
        }
        let end = *mids.last().unwrap();
        assert!(end > 100.05, "held step lost: {end}");
    }

    /// Same, with a venue that carries no stamp in the book: still monotone.
    #[test]
    fn mixed_unstamped_monotone() {
        let mids = held_mids(true);
        for (k, pair) in mids.windows(2).enumerate() {
            assert!(pair[1] >= pair[0] - 1e-9, "retrace with an unstamped leg at {} ms: {} -> {}", (k + 1) * 50, pair[0], pair[1]);
        }
    }

    /// Same exchange events, per-leg ARRIVAL offsets of 10–180 ms across the grid: the shock fires on both
    /// seats and the verdict and the mark are bit-identical. The venue ages are the same on both.
    #[test]
    fn arrival_skew_same_mark() {
        let base = Instant::now() + Duration::from_secs(10);
        let c = cfg(true);
        let es1 = seat_book(base, NOW_MS, 0.0010);
        let skews = [10u64, 180, 60, 120, 90, 150, 30, 170, 45];
        let es2: Vec<ProviderEntry> = es1
            .iter()
            .enumerate()
            .map(|(i, e)| {
                let mut x = *e;
                x.last_update = x.last_update + ms(skews[i % skews.len()]);
                x.live_at = x.last_update;
                x.last_gap_secs += 0.037;
                x
            })
            .collect();
        let (a, pa) = shock(&es1, base, NOW_MS, &c).unwrap();
        let (b, pb) = shock(&es2, base, NOW_MS, &c).unwrap();
        assert!(pa.shock_strength > 0.0 && pb.shock_strength > 0.0, "shock must fire on both seats");
        assert_eq!(pa.shock_strength.to_bits(), pb.shock_strength.to_bits(), "arrival skew changed the strength");
        assert_eq!(pa.shock_top_share.to_bits(), pb.shock_top_share.to_bits(), "arrival skew changed the shares");
        assert_eq!(bits(&a), bits(&b), "arrival skew changed the mark");
    }

    /// A single small counter tick on one leader's window (0.2 bp down) does not drop the lead: its peak is held.
    #[test]
    fn leader_reversal_keeps_lead() {
        let now = Instant::now() + Duration::from_secs(10);
        let mut held = seat_book(now, NOW_MS, 0.0010);
        let (_, p0) = shock(&held, now, NOW_MS, &cfg(true)).unwrap();
        assert!(p0.shock_strength > 0.0);
        let k = held.iter().position(|e| e.exchange != 0 && e.peak_w > 0.0).unwrap();
        held[k].move_w = -0.000_02;
        held[k].move_dir = -1.0;
        let (_, p1) = shock(&held, now, NOW_MS, &cfg(true)).unwrap();
        assert!(p1.shock_strength > 0.0, "a counter tick dropped the leader");
    }

    /// Enabled, but nothing qualifies, on a book of flat reaffirm-only venues whose venue age is fresh and
    /// arrival age is not: the mark is the disabled mark, bit for bit.
    #[test]
    fn reaffirm_only_plain_mark() {
        let now = Instant::now() + Duration::from_secs(10);
        let mut es: Vec<ProviderEntry> = (0..6)
            .map(|i| leg(now, NOW_MS, 100.0 + 0.01 * i as f64, 150 + 40 * i as u64, 0.0, &format!("v{i}_spot")))
            .collect();
        for e in es.iter_mut() {
            e.venue_age = Some(ms(3_000));
            e.last_update = now - ms(20);
            e.live_at = e.last_update;
        }
        let off = plain(&es, now);
        let (on, p) = shock(&es, now, NOW_MS, &cfg(true)).unwrap();
        assert_eq!(p.shock_strength, 0.0);
        assert_eq!(bits(&on), bits(&off));
    }

    /// Disabled on a FIRING book is the plain composite bit for bit; enabled on the same book does fire.
    #[test]
    fn disabled_identity_firing() {
        let now = Instant::now() + Duration::from_secs(10);
        let es = micro_book(now, NOW_MS, 0.0010);
        let off = plain(&es, now);
        let (dis, pd) = compute_vwap_shock_into(TICKER, es.iter(), STALE, Kernel::MAJOR, now, NOW_MS, &cfg(false), None).unwrap();
        let (on, p) = shock(&es, now, NOW_MS, &cfg(true)).unwrap();
        assert!(p.shock_strength > 0.0, "the book must fire for this to mean anything");
        assert_eq!(bits(&dis), bits(&off));
        assert_eq!(pd.shock_strength, 0.0);
        assert_ne!(bits(&on), bits(&off));
    }

    /// An invalid shape falls back to the plain composite, bit for bit, where a valid one fires.
    #[test]
    fn invalid_cfg_plain_path() {
        let now = Instant::now() + Duration::from_secs(10);
        let es = micro_book(now, NOW_MS, 0.0010);
        let bad = IndexShockCfg { min_groups: 1, ..cfg(true) };
        let (on, p) = shock(&es, now, NOW_MS, &bad).unwrap();
        assert_eq!(bits(&on), bits(&plain(&es, now)));
        assert_eq!(p.shock_strength, 0.0);
    }

    /// A leg without a venue stamp never leads: with the stamps gone the four would-be leaders cannot
    /// fire, and the mark is the plain composite bit for bit.
    #[test]
    fn unstamped_leg_never_leads() {
        let now = Instant::now() + Duration::from_secs(10);
        let mut es = micro_book(now, NOW_MS, 0.0010);
        for e in es.iter_mut().skip(5) {
            e.venue_ms = 0;
        }
        let (on, p) = shock(&es, now, NOW_MS, &cfg(true)).unwrap();
        assert_eq!(p.shock_strength, 0.0);
        assert_eq!(bits(&on), bits(&plain(&es, now)));
    }

    /// E: with two exchanges the ceiling still binds: a boosted group stops at `max_share`.
    #[test]
    fn two_groups_cap_binds() {
        let now = Instant::now() + Duration::from_secs(10);
        let a = leg(now, NOW_MS, 100.0, 40, 0.0, "a_spot");
        let b = leg(now, NOW_MS, 100.0, 40, 0.0, "b_spot");
        let rows = [LegShare { share: 0.5, ..LegShare::ZERO }; 2];
        let s = shock_shares(&rows, &[&a, &b], &[10.0, 1.0], 0.5);
        assert!((s[0] - 0.5).abs() < 1e-9 && (s[1] - 0.5).abs() < 1e-9, "{s:?}");
    }

    /// Replay of a real step: two deep venues on two exchanges print +10.8 bp within 35 ms, five venues
    /// print the same step 200–300 ms later. Sweeping the evaluation instant 0–100 ms past the second print,
    /// the shocked mark reaches half the move, and the disabled path is the plain mark bit for bit throughout.
    #[test]
    fn replay_step_half_move_100ms() {
        const MV: f64 = 0.001_08;
        const T0: i64 = NOW_MS;
        const T1: i64 = NOW_MS + 35;
        let now = Instant::now() + Duration::from_secs(10);
        let (on_cfg, off_cfg) = (cfg(true), cfg(false));
        let mut t50 = None;
        for d in 0..=100i64 {
            let e = T1 + d;
            let mut es: Vec<ProviderEntry> = (0..5)
                .map(|i| leg(now, e, 100.0, (e - (T0 - 100)) as u64, 0.0, &format!("v{i}_spot")))
                .collect();
            es.push(leg(now, e, 100.0 * (1.0 + MV), (e - T0) as u64, MV, "okx_swap"));
            es.push(leg(now, e, 100.0 * (1.0 + MV), (e - T1) as u64, MV, "bybit_swap"));
            let base = plain(&es, now);
            let (dis, pd) = compute_vwap_shock_into(TICKER, es.iter(), STALE, Kernel::MAJOR, now, e, &off_cfg, None).unwrap();
            assert_eq!(bits(&dis), bits(&base), "disabled path moved at +{d} ms");
            assert_eq!(pd.shock_strength, 0.0);
            let (on, _) = shock(&es, now, e, &on_cfg).unwrap();
            let frac = (on.mid() - base.mid()) / (100.0 * MV);
            if t50.is_none() && frac >= 0.5 {
                t50 = Some(d);
            }
        }
        let t50 = t50.expect("shocked mark never reached half the move within 100 ms");
        eprintln!("replay_step time_to_50pct_ms={t50}");
    }

    #[test]
    fn index_shock_defaults() {
        assert!(!IndexShockCfg::default().enabled);
        assert!(IndexShockCfg::default().validate().is_ok());
        assert!(IndexShockCfg { min_groups: 1, ..cfg(true) }.validate().is_err());
        assert!(IndexShockCfg { k_sigma: f64::NAN, ..cfg(true) }.validate().is_err());
        assert!(IndexShockCfg { floor: 0.0, ..cfg(true) }.validate().is_err());
        assert!(IndexShockCfg { window_secs: 2.5, ..cfg(true) }.validate().is_err());
        assert!(IndexShockCfg { window_secs: 0.09, ..cfg(true) }.validate().is_err());
        assert!(IndexShockCfg { k_cap: 0.0, ..cfg(true) }.validate().is_err());
        assert!(IndexShockCfg { min_group_share: 0.0, ..cfg(true) }.validate().is_err());
        assert!(IndexShockCfg { dir_eps: 0.0, ..cfg(true) }.validate().is_err());
        assert!(IndexShockCfg { lag_frac: 0.0, ..cfg(true) }.validate().is_err());
        assert!(IndexShockCfg { watermark_ms: 2_000, ..cfg(true) }.validate().is_err());
    }

    #[test]
    fn exkey_groups_by_prefix() {
        assert_eq!(exkey("okx_swap"), exkey("okx_spot"));
        assert_ne!(exkey("okx_swap"), exkey("bybit_swap"));
        assert_ne!(exkey(""), 0);
    }

    #[test]
    fn hold_gap_then_ramp() {
        assert_eq!(hold(0.0, 0.6, 0.0), 1.0);
        assert!((hold(1.2, 0.6, 0.0) - 1.0).abs() < 1e-12);
        assert!((hold(1.5, 0.6, 0.0) - 0.5).abs() < 1e-12);
        assert_eq!(hold(1.8, 0.6, 0.0), 0.0);
        assert_eq!(hold(2.5, 0.6, 1.0), 1.0, "an open gap holds");
    }
}
