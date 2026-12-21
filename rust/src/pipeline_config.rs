//! Unified `nxrates.yml` schema — single source of truth shared by every
//! offline tool that consumes the pipeline configuration.
//!
//! Consolidated schema: each offline tool used to carry a near-identical
//! private copy of the `series.{renko,vol,calibration,pipeline}` schema
//! (renko_from_idx, nxr_calibrate, renko_trailing_from_idx, mtf_sweep,
//! generate_renko_from_ticks, fetch_crypto_history). They were not strictly
//! identical — some held a `target_bpd_by_class` table, some used `i64` vs
//! `usize` for `k_fit_windows_days`, some omitted `cexs`. The union here
//! supersedes all of them; bins import [`PipelineYml`] and access the
//! fields they need.
//!
//! `#[serde(default)]` is used on the leaf-level fields that only some
//! bins exercise so individual `nxrates.yml` files can omit them without
//! serde rejecting the parse. The required field set is the intersection
//! of what every bin needs.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::mtf::SigmaLeg;
use crate::vol::VolConfig;
use crate::vol_estimator::SigmaEstimator;

/// Default min 24h USD volume below which the core weights builder skips
/// emitting a synth injection rule (stablecoin- or USD-quoted pairs).
/// Was: hardcoded `100_000.0` at `core/src/weights.rs:190,211`. Phase
/// 59.R3.C2.O1 (2026-05-30).
pub const DEFAULT_MIN_VOLUME_INJECTION_USD: f64 = 100_000.0;

/// Default Binance historical-archive URL prefixes.
/// Fallback for `cexs.exchanges.binance.archive_url_template.*` when unset.
/// Phase 59.R3.C2.O4 (2026-05-30).
pub const DEFAULT_ARCHIVE_URL_BINANCE_MONTHLY: &str =
    "https://data.binance.vision/data/spot/monthly/aggTrades/{sym}/";
pub const DEFAULT_ARCHIVE_URL_BINANCE_DAILY: &str =
    "https://data.binance.vision/data/spot/daily/aggTrades/{sym}/";
pub const DEFAULT_ARCHIVE_URL_BINANCE_PROBE: &str = "https://data.binance.vision/data/spot/monthly/aggTrades/{sym}/{sym}-aggTrades-{y:04}-{m:02}.zip";

/// Default Bybit historical-archive URL prefixes.
pub const DEFAULT_ARCHIVE_URL_BYBIT_MONTHLY: &str = "https://public.bybit.com/spot/{sym}/";
pub const DEFAULT_ARCHIVE_URL_BYBIT_DAILY: &str = "https://public.bybit.com/spot/{sym}/";
pub const DEFAULT_ARCHIVE_URL_BYBIT_PROBE: &str =
    "https://public.bybit.com/trading/{sym}/{sym}{y:04}-{m:02}.csv.gz";

/// Default Bitget historical-archive URL prefix. Bitget exposes only a
/// daily (per-sequence) bucket — no monthly archives. Phase 59.R3.C3.O1
/// (2026-05-30).
pub const DEFAULT_ARCHIVE_URL_BITGET_MONTHLY: &str = "";
pub const DEFAULT_ARCHIVE_URL_BITGET_DAILY: &str =
    "https://img.bitgetimg.com/online/trades/SPBL/{sym}/";
pub const DEFAULT_ARCHIVE_URL_BITGET_PROBE: &str =
    "https://img.bitgetimg.com/online/trades/SPBL/{sym}/{ds}_{seq:03}.zip";

/// Default OKX historical-archive URL prefixes. OKX exposes both monthly
/// and daily traderecords buckets. Phase 59.R3.C3.O1 (2026-05-30).
pub const DEFAULT_ARCHIVE_URL_OKX_MONTHLY: &str =
    "https://static.okx.com/cdn/okex/traderecords/trades/monthly/{y:04}{m:02}/";
pub const DEFAULT_ARCHIVE_URL_OKX_DAILY: &str =
    "https://static.okx.com/cdn/okex/traderecords/trades/daily/{ds}/";
pub const DEFAULT_ARCHIVE_URL_OKX_PROBE: &str = "https://static.okx.com/cdn/okex/traderecords/trades/monthly/{y:04}{m:02}/{sym}-trades-{y:04}-{m:02}.zip";

/// Top-level wrapper matching the layout of `nxrates.yml`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PipelineYml {
    #[serde(default)]
    pub cexs: CexsYml,
    pub series: SeriesYml,
    #[serde(default)]
    pub network: NetworkYml,
    #[serde(default)]
    pub server: ServerYml,
    /// Runtime tuning knobs for the forwarders, fx provider server, and core
    /// REST/WS layer. Phase 59.R3.C2.O5 (2026-05-30) — was hardcoded
    /// `const FORWARDER_HEARTBEAT_SECS / PROVIDER_STALE_SECS / FRAME_BUF_MAX
    /// / STALE_SECS / REFRESH_OFFSET_SECS / FLUSH_MS` in
    /// `crypto/src/main.rs`, `crypto/src/bin/fx.rs`,
    /// `core/src/server/{rest,mod,ws}.rs`.
    #[serde(default)]
    pub runtime: RuntimeYml,
    /// Oracle price relays (`nxr-oracle` forwarder). Keyed by market-provider
    /// name (must exist in `mitch/ids/market-providers.csv`, e.g. `pyth`).
    #[serde(default)]
    pub oracles: OraclesYml,
    /// cTrader Open API brokers consumed by `nxr-ctrader`. Absent = disabled.
    #[serde(default)]
    pub ctrader: CtraderYml,
    /// On-chain pool legs, published by `nxr-oracle` as provider `onchain`.
    #[serde(default)]
    pub onchain: OnchainRosterYml,
    /// BTR DEX signed-quote endpoint (`/v1/quote/signed`). Absent = disabled.
    /// Domain binds to the DEPLOYED ExternalOracle (chain_id + address) —
    /// per-deployment config, never hardcoded. Signing key: env
    /// `NXR_SIGNER_KEY` + 32-byte-hex `NXR_COSIGN_SECRET` (both required when
    /// this block is present; never logged).
    #[serde(default)]
    pub signed_quotes: Option<SignedQuotesYml>,
}

/// `signed_quotes:` block — NXR-signed EIP-712 quote blobs for the BTR DEX
/// `ExternalOracle.batchPushSigned` relay path. Wire format is the FROZEN
/// spec `btr/dex/ORACLE_SIGNED_PUSH_SPEC.md` (24 B/feed packed records).
/// EIP-712 domain `name` default: the currently deployed consumer-contract
/// domain string. Kept as a per-deployment config default so the digest stays
/// byte-identical while no consumer brand is hardcoded in the signing path.
fn default_domain_name() -> String {
    "BTR ExternalOracle".to_string()
}

/// Label of the domain synthesized from the transitional singleton keys, and
/// the fallback `default_domain` when exactly one domain is declared.
pub const DEFAULT_DOMAIN_LABEL: &str = "default";

/// Packed record layout of a signed blob, a property of the CONSUMER: the
/// deployed `ExternalOracle` decodes exactly one of these, and the EIP-712
/// digest commits to BYTES rather than to a schema, so a signature over the
/// wrong layout still verifies and the contract simply misparses the prices.
/// It is therefore declared per domain, never inferred and never global.
///
/// PRODUCT RULE, unchanged: a feed's identity is its MITCH ticker id.
/// [`Self::Idx24`] is a COMPATIBILITY SHIM for oracles deployed before the
/// ticker-keyed record existed, not a return to slot-keyed configuration. It
/// is the only reason [`SignedFeedYml::idx`] exists, it is the only mode in
/// which that ordinal is read, and both go away with the last legacy oracle.
/// PARSED LENIENTLY, RESOLVED STRICTLY. The YAML field is a plain `String` and
/// unknown spellings are refused by [`RecordFormat::parse`] at signer boot, not
/// by serde at config load.
///
/// Both are FATAL to the node (`SignedQuotes::from_env` propagates, and the
/// server boots with `?`), exactly as every other `signed_quotes` config error
/// is: the deliberate choice here is the MESSAGE, not the blast radius. Serde
/// says `unknown variant \`ticker30\``, which reads as a typo; `parse` says the
/// spelling is RETIRED and names the two layouts this build emits, which is
/// what an operator holding a not-yet-migrated ConfigMap actually needs.
///
/// The derived `Deserialize` IS strict and is for the WIRE, not for config: a
/// co-sign proposal naming a layout this build does not implement must be
/// refused by the extractor, which costs one request rather than a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordFormat {
    /// LEGACY, 24 B/record, NO blob header, `sourceTs` repeated per record:
    /// `idx:u16 | priceB64:u64 | sigma:u32 | conf:u16 | sourceTs:u64`,
    /// big-endian. Keyed by the consumer's own `feedIds[]` array index, so
    /// every feed in an `idx24` domain MUST carry [`SignedFeedYml::idx`] and a
    /// ticker with no configured ordinal is not expressible in this layout.
    Idx24,
    /// NATIVE, 8 B header + 22 B/record:
    /// `version:u8 | sourceTs:u48 | reserved:u8` then
    /// `tickerId:u64 | priceB64:u64 | sigma:u32 | conf:u16`, big-endian.
    /// Keyed by the MITCH ticker id, so no ordinal exists or is required.
    Ticker22,
    /// V2 PACKED-SLOT, 9 B header + 100 B/record for `ExternalOracleV2`:
    /// `header = version:u8(=2) | seq:u32 | sourceTsDs:u32`, then per SLOT
    /// `slotId:u32 | priceWord:32 | sigmaWord:32 | confWord:32`, big-endian.
    /// 8 mids per slot; keyed by a per-feed `global_index` (slotId = gi/8,
    /// laneIdx = gi%8) with a per-feed `exp_bias`. See `server::signed_v2`.
    PackedV2,
    /// V4 DIFF wire for `ExternalOracleV3`: 12 B header (`version:u8(=4) | seq:u32 |
    /// sourceTsDs:u32 | nP:u8 | nS:u8 | nC:u8`) then three gi-sorted sparse
    /// sections — price 4 B (`gi:u8 | lane:u24`, 22-bit lanes, 10/slot),
    /// σ 5 B (`gi:u8 | σPbps:u32`), conf 3 B (`gi:u8 | confBps:u16`). Only
    /// CHANGED entries travel, so records are VARIABLE and there is no
    /// per-record stride. Keyed by `global_index` (u8 on this wire) with a
    /// per-feed `exp_bias`. See `server::signed_v4`.
    PackedV4,
    /// V5 DIFF wire for `ExternalOracleV4`: 11 B header (`version:u8(=5) |
    /// seq:u32 | sourceTsDs:u24 | nP:u8 | nS:u8 | nC:u8`) then three gi-sorted
    /// sparse sections — price 5 B (`gi:u8 | lane:u32`, 29-bit lanes, 8/slot),
    /// σ 5 B and conf 3 B unchanged from V4. `sourceTsDs` is DECISECONDS SINCE
    /// MIDNIGHT UTC (cyclic, no epoch), which is what removes V4's 2038 wrap;
    /// the domain NAME is `BTR ExternalOracleV4` and the struct typehash
    /// `BatchQuoteV4`, so a V5 signature can never verify as a V4 one.
    /// See `server::signed_v5`.
    PackedV5,
    /// P8 segment wire for BTR `MarkStoreP8`: 13 B header (`tier:u8 | srcSecs:u32 |
    /// laneMask:u64`) then one entry per set lane, ascending: `word:u32 | code:u8
    /// [| σ8:u8]` (`code` = conf code 0..61, `| 0x80` when σ8 follows). `word` is
    /// `exp7:u7 | mant:u25` with an ABSOLUTE exponent (`mark = mant << (exp7 - 16)`,
    /// exp7 17..79), so every `packedP8` lane MUST resolve to `exp_bias: 0`, refused
    /// at boot otherwise. `srcSecs` is the absolute unix source second. EIP-712
    /// domain version is "2" (name and `BatchQuoteV4` typehash unchanged), and the
    /// domain declares its `tier` (1 primary, 2 reference), the header's first byte.
    /// See `server::signed_p8`.
    PackedP8,
}

impl Default for RecordFormat {
    /// The layout this build is native to. An `idx24` consumer must SAY so.
    fn default() -> Self {
        Self::Ticker22
    }
}

impl RecordFormat {
    /// One config spelling to a layout. `Err` names what is accepted; the
    /// caller turns that into a signer boot failure.
    ///
    /// `ticker30` is named explicitly because it was briefly the emitted layout
    /// (2026-08-14 to 08-19) and may still sit in a ConfigMap: it is RETIRED,
    /// not merely misspelled, and an operator who reads "unknown value" would
    /// go looking for a typo instead of for the migration.
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim() {
            "idx24" => Ok(Self::Idx24),
            "ticker22" => Ok(Self::Ticker22),
            "packedV2" | "packed_v2" => Ok(Self::PackedV2),
            "packedV4" | "packed_v4" => Ok(Self::PackedV4),
            "packedV5" | "packed_v5" => Ok(Self::PackedV5),
            "packedP8" | "packed_p8" => Ok(Self::PackedP8),
            "ticker30" => Err(
                "signed_quotes record_format `ticker30` is RETIRED and this build cannot emit \
                 it. Declare `ticker22` if the consumer contract was migrated, `idx24` if it \
                 still decodes 24 B idx-keyed records."
                    .to_string(),
            ),
            other => Err(format!(
                "signed_quotes record_format {other:?} is not a layout this build emits; \
                 accepted: `idx24`, `ticker22`, `packedV2`, `packedV4`, `packedV5`, \
                 `packedP8`"
            )),
        }
    }

    /// Bytes per packed record. `None` = VARIABLE: `packedV4`/`packedV5`/
    /// `packedP8` are diff wires of per-section or per-lane entry sizes, so no
    /// single stride exists and a consumer must frame off the header counts,
    /// never off a stride.
    pub fn record_bytes(self) -> Option<usize> {
        match self {
            Self::Idx24 => Some(24),
            Self::Ticker22 => Some(22),
            Self::PackedV2 => Some(100),
            Self::PackedV4 | Self::PackedV5 | Self::PackedP8 => None,
        }
    }

    /// Bytes of blob preamble before the first record. `idx24` has none: it
    /// predates the version byte, which is why length can never discriminate
    /// the two (a 4-record 22 B blob is 96 B, also a whole number of 24 B
    /// records) and why the declared format is the only gate.
    pub fn header_bytes(self) -> usize {
        match self {
            Self::Idx24 => 0,
            Self::Ticker22 => 8,
            Self::PackedV2 => 9,
            Self::PackedV4 => 12,
            Self::PackedV5 => 11,
            Self::PackedP8 => 13,
        }
    }

    /// Config spelling, for errors and the served roster.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idx24 => "idx24",
            Self::Ticker22 => "ticker22",
            Self::PackedV2 => "packedV2",
            Self::PackedV4 => "packedV4",
            Self::PackedV5 => "packedV5",
            Self::PackedP8 => "packedP8",
        }
    }
}

impl std::fmt::Display for RecordFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `cexs.pegged_carry`: `lone_ms` for a pair with too few peers for the core's
/// median to veto a carried frame, `multi_ms` otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PeggedCarryYml {
    pub lone_ms: u64,
    pub multi_ms: u64,
    /// A carried leg keeps full presence within `tol_bp` of the live peers' median...
    pub tol_bp: f64,
    /// ...and loses it linearly to 0 at `zero_bp`.
    pub zero_bp: f64,
}

impl PeggedCarryYml {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.lone_ms > 0 && self.lone_ms <= self.multi_ms,
            "cexs.pegged_carry needs 0 < lone_ms <= multi_ms, got {} / {}",
            self.lone_ms,
            self.multi_ms
        );
        anyhow::ensure!(
            self.tol_bp.is_finite() && self.tol_bp > 0.0 && self.tol_bp < self.zero_bp && self.zero_bp.is_finite(),
            "cexs.pegged_carry needs 0 < tol_bp < zero_bp, got {} / {}",
            self.tol_bp,
            self.zero_bp
        );
        Ok(())
    }
}

/// One feed's lane assignment on ONE consumer, the value of a
/// [`SignedDomainYml::lane_map`] entry. Both fields are REQUIRED: a
/// half-specified lane is how a feed lands in the wrong slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LaneYml {
    /// This feed's global lane index on THIS oracle
    /// (`slotId = global_index / lanes_per_slot`).
    pub global_index: u16,
    /// This feed's signed `expBias` on THIS oracle:
    /// `mark1e18 = mantissa << (exp + expBias)`.
    pub exp_bias: i16,
}

/// [`SignedQuotesYml::leader_proposes`]. `enabled: false` (and the key absent) = today: every seat
/// proposes, no relay, no persisted high-water mark.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LeaderProposesYml {
    #[serde(default)]
    pub enabled: bool,
    /// A peer's relayed quorum blob defers this seat's own proposal only while its sourceTs is at
    /// most this old (and inside its own `blobMaxAgeMs`); past it this seat proposes itself.
    #[serde(default = "default_leader_fresh_ms")]
    pub fresh_ms: u64,
}

fn default_leader_fresh_ms() -> u64 {
    400
}

/// [`SignedQuotesYml::relay_fallback`]. Absent or `enabled: false` = today: no relay sent, kept or
/// served, and `/v1/quote/signed/relay` 404s. On (packedP8 wire 3 domains only): this seat pushes
/// its quorum blob to every peer, keeps peers' verified blobs, and when its own cosign round loses
/// the slot race serves a rival's held blob instead of a 503. `leader_proposes` implies it.
/// Only helps when the rival seat runs it too: arm every seat of a roster in one window.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RelayFallbackYml {
    #[serde(default)]
    pub enabled: bool,
    /// A held peer blob is kept and served only while its sourceTs is at most this old (and inside
    /// its own `blobMaxAgeMs`). Ignored while `leader_proposes` is on (its `fresh_ms` wins).
    #[serde(default = "default_leader_fresh_ms")]
    pub fresh_ms: u64,
}

/// [`SignedQuotesYml::cosign_compat`]: the previous image's commitments, accepted until `until_ms`.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CosignCompatYml {
    /// Unix ms after which the bridge is inert.
    pub until_ms: u64,
    /// The previous image's wrapped-basis policy hash (hex, as its proposals carry it).
    pub basis_policy: String,
    /// Highest feed `idx` the previous catalog carried: its lane-map commitment is recomputed
    /// over this replica's own feeds up to it.
    pub legacy_max_idx: u16,
    /// Domain labels the bridge spans; each must be a packed-layout domain of this config (any wire).
    pub domains: Vec<String>,
}

/// One allow-listed EIP-712 domain. Signers are CONSUMER AGNOSTIC: the domain
/// is a per-REQUEST parameter validated against this allow-list, never pod
/// identity, so one replica set serves every consumer.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SignedDomainYml {
    /// EIP-712 domain `name`. Binds every signature to the consumer contract's
    /// domain string; changing it changes the digest.
    #[serde(default = "default_domain_name")]
    pub name: String,
    /// EIP-712 domain chainId.
    pub chain_id: u64,
    /// Deployed ExternalOracle address (0x-hex, 20 bytes) — EIP-712
    /// `verifyingContract`.
    pub oracle: String,
    /// Packed record layout THIS consumer decodes. Absent = the deployment
    /// default [`SignedQuotesYml::record_format`], itself defaulting to
    /// [`RecordFormat::Ticker22`]. Declared here because it is a property of
    /// the oracle at [`Self::oracle`]: two domains on one node routinely differ
    /// while a legacy chain is migrated. Spelling is validated at signer boot,
    /// never at config load: see [`RecordFormat`].
    #[serde(default)]
    pub record_format: Option<String>,
    /// `packedP8` ONLY, and required there: the `MarkStoreP8` tier this domain signs
    /// (1 primary, 2 reference). It is the segment's first byte; `oracle` is that
    /// tier's `tierVerifier`.
    #[serde(default)]
    pub tier: Option<u8>,
    /// `packedP8` ONLY: the `MarkStoreP8` wire the oracle decodes, 2 (absent: header 13 B
    /// srcSecs, EIP-712 version "2") or 3 (15 B srcMs, version "3"). Selects the segment frame
    /// AND the digest, so it is the consumer's, declared per domain.
    #[serde(default)]
    pub wire: Option<u8>,
    /// `packedV2`/`packedV4` ONLY: the oracle's immutable deciseconds clock
    /// origin in SECONDS (`sourceTsDs = (sourceSec - epoch) * 10`). Persisted
    /// alongside BTR's deploy record. Absent falls back to the signer default
    /// 1735689600 (2025-01-01Z).
    ///
    /// `packedV5` has NO epoch — the V4 wire's clock is cyclic
    /// deciseconds-since-midnight, which is the change that removed the 2038
    /// wrap, and its `seq` is epoch-free too. Declaring one on a `packedV5`
    /// domain is a BOOT ERROR rather than a silently ignored key: an operator
    /// who set it believes it is doing something.
    #[serde(default)]
    pub epoch: Option<u32>,
    /// OPTIONAL per-domain lane map,
    /// `idx -> {global_index, exp_bias}`.
    ///
    /// ABSENT (the default, and every domain in the live ConfigMap today) =
    /// unchanged behaviour: lanes come from the per-feed
    /// [`SignedFeedYml::global_index`] / [`SignedFeedYml::exp_bias`].
    ///
    /// PRESENT = it OVERRIDES those fields for this domain alone. This exists
    /// because a lane map is a property of the CONSUMER, not of the feed, and
    /// two consumers genuinely disagree: `ExternalOracleV3` packs 10 lanes per
    /// slot and `ExternalOracleV4` packs 8, so the same feeds sit at different
    /// indices with different biases on the two oracles. Without this one
    /// signer tier cannot serve both wires, and a migration becomes a tight
    /// producer flip with a fail-closed gap on the volatiles.
    ///
    /// ⚠ KEYED BY [`SignedFeedYml::idx`], **NEVER BY SYMBOL**, and do not
    /// "simplify" it back. A SYMBOL IS A PRICE SOURCE; AN IDX IS A FEED, AND
    /// THE ORACLE HAS MORE FEEDS THAN SOURCES. Symbols are not unique across
    /// `feeds`: the retired Arc primary catalog carried
    ///
    /// ```yaml
    /// - { idx: 10, symbol: BTC-USDC, global_index: 21, exp_bias: 47 }  # WBTC
    /// - { idx: 11, symbol: BTC-USDC, global_index: 22, exp_bias: 47 }  # CBBTC
    /// ```
    ///
    /// — two distinct on-chain feeds, at two distinct lanes, both priced off
    /// the one NXR symbol `BTC-USDC`. Under a symbol-keyed map those collide:
    /// either the YAML carries a duplicate key or one entry silently wins and
    /// both feeds encode into the SAME lane — the exact wrong-lane write the
    /// lane-map commitment exists to prevent, arriving through the front door.
    /// `idx` is already the unique per-feed key and is what the keeper matches
    /// on.
    ///
    /// A present map is validated STRICTLY at boot and must be TOTAL over
    /// `feeds` BY IDX: every feed's `idx` named, no entry for an `idx` the
    /// catalog lacks, no duplicate `global_index`. A half-specified map
    /// silently encodes a feed into the wrong lane, which is worse than
    /// refusing to boot.
    ///
    /// ```yaml
    /// lane_map:
    ///   0:  { global_index: 0,  exp_bias: 28 }   # USDT
    ///   10: { global_index: 17, exp_bias: 45 }   # WBTC
    ///   11: { global_index: 18, exp_bias: 45 }   # CBBTC
    /// ```
    #[serde(default)]
    pub lane_map: Option<BTreeMap<u16, LaneYml>>,
    /// On-chain signer set of THIS consumer (0x addresses). Peers are pod-wide, but each store
    /// counts only its own roster: a non-roster signature lands the blob below k. Only these
    /// attesters are asked, counted toward `quorum` and served (own signature included only when
    /// listed). REQUIRED on every `domains:` entry (the signer refuses to boot without it); only
    /// the legacy singleton alias (no `domains:` map) counts self + every peer.
    #[serde(default)]
    pub signers: Option<Vec<String>>,
}

/// `#[serde(default)]` for a bool that must stay on when the YAML is silent.
fn default_true() -> bool {
    true
}

/// `signed_quotes.velocity_conf`: proposer-side velocity widening of the SIGNED confidence.
///
/// Stage 1: widening only (`final conf = max(legacy, velocity)`), volatile lanes only. The
/// velocity conf is a PROPOSER-SIDE OVERSTATEMENT: cosigners keep their legacy understatement
/// check and the on-chain halt ceiling UNCHANGED (no cap on the signed conf: an honest shock can
/// exceed any cap and would black out the blob). The proposer caps the EWMA part at
/// `k_hi·σ_ref·√τ` and clamps the total at `min(ci ceiling, halt)`. No determinism is required
/// across seats. Absent = off, byte-identical.
///
/// ROLL ORDER: `SignedQuotesYml` is `deny_unknown_fields`, so an old binary refuses this key at
/// boot. Put the new binary on every seat first, then add `velocity_conf:` to the config.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VelocityConfYml {
    /// Master switch. `false` = off, byte-identical (the struct may be present while the key
    /// rolls fleet-wide).
    #[serde(default)]
    pub enabled: bool,
    /// Z(v,u) base term (calm floor of the velocity multiplier). Default 0.5.
    #[serde(default)]
    pub z_c: Option<f64>,
    /// Z(v,u) slope on `(v − 1)₊`. Default 5.
    #[serde(default)]
    pub z_1: Option<f64>,
    /// Z(v,u) weight on `min(u²τ, 4)` (trend widening, gated on |u|). Default 1.
    #[serde(default)]
    pub z_2: Option<f64>,
    /// Fast EWMA half-life of the squared-return vol, ms. Default 1000.
    #[serde(default)]
    pub hl_f_ms: Option<f64>,
    /// Slow EWMA half-life of the squared-return vol, ms. Default 30000.
    #[serde(default)]
    pub hl_m_ms: Option<f64>,
    /// Exposure horizon τ (p95 move→land + pad), ms. Default 1830.
    #[serde(default)]
    pub tau_ms: Option<f64>,
    /// EWMA cap multiple of `σ_ref·√τ`. Default 8 (fitted Preset A canary); the shock is added on top.
    #[serde(default)]
    pub k_hi: Option<f64>,
    /// Instant-shock gate in σ_ref units (K·σ, never a hard bp). Default 3.
    #[serde(default)]
    pub z_s: Option<f64>,
    /// Instant-shock multiplier: the spread opens by at least `c_s·shock`. Default 1.
    #[serde(default)]
    pub c_s: Option<f64>,
    /// Instant-shock decay half-life, SECONDS. Default 0.5.
    #[serde(default)]
    pub hl_s: Option<f64>,
    /// Rolling shock horizon, in 50 ms buckets (default 8 = 400 ms). 1..=64.
    #[serde(default)]
    pub window_buckets: Option<u32>,
    /// Volatile lane PUBLISHED ids (`publish` alias, else the resolved symbol; e.g.
    /// `WMON-USDC`). WBTC/cbBTC/BTCB share `symbol: BTC-USDC`, so the raw symbol cannot name a
    /// lane; boot rejects an unknown lane. Empty = no lane widened.
    #[serde(default)]
    pub lanes: Vec<String>,
    /// Shock r3 ([`ShockR3Yml`]). Absent or `enabled: false` = the v2 shock, byte-identical.
    /// ROLL ORDER: this struct is `deny_unknown_fields`, so a binary built before this key refuses
    /// `shock_r3:` at boot. Roll images first, add the key to configs after.
    #[serde(default)]
    pub shock_r3: Option<ShockR3Yml>,
    /// Cap on the spike test's robust scale as a multiple of its gate floor:
    /// `scale = clamp(1.4826·MAD, floor, cap·floor)`. Absent = no cap. Must be finite and within
    /// 1.0..=20.0. The consumer MUST enforce that range (nx-rates `validate_velocity_conf`), not
    /// this crate. Do not set this key in any config until a consumer build that reads and
    /// validates it is live: older consumers refuse unknown keys, and a consumer that ignores it
    /// would silently run uncapped or with its built-in cap.
    /// ROLL ORDER: `deny_unknown_fields`; a binary built before this key refuses it at boot, and a
    /// binary that does not read it yet ignores it. Add the key to a config only once every seat
    /// runs a binary that reads it.
    #[serde(default)]
    pub spike_scale_cap: Option<f64>,
    /// RESERVED until the lead-weight gate lands in the consumer (no reader yet: a set value has
    /// no effect). Intended meaning: a lead-venue series is kept only if its weight is at least
    /// this share of the largest lead candidate's weight for the same base asset; absent = 0 =
    /// gate off, every series kept. Must be finite and within 0.0..=1.0, enforced by the consumer.
    /// Do not add to any config until the consumer reader lands (no binary reads it yet).
    /// Same roll order as above.
    #[serde(default)]
    pub lead_min_w_share: Option<f64>,
}

/// `velocity_conf.shock_r3`: r3 instant shock, off by default. Own keys (`z_s`, `c_s`, `hl_s`,
/// `window_buckets`), never the v2 keys; `rho` is accepted but unused.
/// `with_v2` is `"max"` | `"replace"`, default `"max"`; the consumer validates it at boot.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ShockR3Yml {
    /// Master switch. `false` = off, byte-identical.
    #[serde(default)]
    pub enabled: bool,
    /// Published lane ids on r3 (a subset of `velocity_conf.lanes`).
    #[serde(default)]
    pub lanes: Vec<String>,
    /// Full-size hold after the last move, ms. Default 300.
    #[serde(default)]
    pub hold_ms: Option<f64>,
    /// Unused (only a raise extends a shock); kept so existing configs parse. Default 0.5.
    #[serde(default)]
    pub rho: Option<f64>,
    /// Shock bound in 30 m σ units: `shock <= k_cap_sigma·σ30`. Default 4.
    #[serde(default)]
    pub k_cap_sigma: Option<f64>,
    /// An unconfirmed lead move adds at most `cap_x` horizon gates. Default 0 (nothing).
    #[serde(default)]
    pub cap_x: Option<f64>,
    /// Gate in σ_ref units. Default 3.
    #[serde(default)]
    pub z_s: Option<f64>,
    /// Shock per unit of move (1 = proportionate). Default 1.
    #[serde(default)]
    pub c_s: Option<f64>,
    /// Decay half-life after the hold, seconds. Default 0.75.
    #[serde(default)]
    pub hl_s: Option<f64>,
    /// Horizon floor, 50 ms buckets; horizon = max(this, hl_s/50 ms). The consumer clamps it to
    /// 1..=63 (not refused). Default 8.
    #[serde(default)]
    pub window_buckets: Option<u32>,
    /// Lead providers counted at full size when confirmed. Default Binance + Bybit perps.
    #[serde(default)]
    pub liquid_leads: Option<Vec<String>>,
    /// The v2 shock on an r3 lane: `max` (shock = max(v2, r3)) or `replace` (r3 only). Default `max`;
    /// any other value refuses boot.
    #[serde(default)]
    pub with_v2: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SignedQuotesYml {
    /// BREADTH WIDENING (default OFF). When on, a volatile lane whose measured
    /// live depth share is below `MIN_LIVE_SHARE` signs with its confidence
    /// scaled by the missing live share instead of refusing on `breadth`; the
    /// class ci ceiling still binds. Off = byte-identical pre-change behaviour.
    #[serde(default)]
    pub breadth_widen: bool,
    /// DEPLOYMENT-WIDE DEFAULT record layout, for domains that declare no
    /// [`SignedDomainYml::record_format`] of their own. Absent = the build's
    /// native [`RecordFormat::Ticker22`].
    ///
    /// This key was briefly accepted-and-ignored (the blob's version byte was
    /// held to be the sole discriminator). That is true of a blob once it
    /// exists, but it cannot tell an EMITTER which layout its consumer
    /// decodes, and every live signer ConfigMap already says `idx24` and means
    /// it. So the key is honoured again rather than duplicated: one enum, one
    /// meaning, overridable per domain. Spelling is validated at signer boot,
    /// never at config load: see [`RecordFormat`].
    #[serde(default)]
    pub record_format: Option<String>,
    /// Allow-listed EIP-712 domains, label → domain. A request names one via
    /// `?domain=<label>`; an unknown label is refused. Signing is consumer
    /// agnostic, so this is the ONLY place a consumer's domain is declared.
    #[serde(default)]
    pub domains: BTreeMap<String, SignedDomainYml>,
    /// Label served when a request names no domain. Optional when exactly one
    /// domain is declared.
    #[serde(default)]
    pub default_domain: Option<String>,
    /// DEPRECATED alias for a one-entry [`Self::domains`] map, labelled
    /// [`DEFAULT_DOMAIN_LABEL`]: the singleton domain that predates the
    /// per-request allow-list.
    ///
    /// It exists ONLY so one release can parse a not-yet-migrated ConfigMap.
    /// [`SignedQuotesYml`] is `deny_unknown_fields`, so without these fields
    /// the image and the ConfigMap can never be rolled in either order.
    /// REMOVE once every signer ConfigMap carries `domains`.
    #[serde(default)]
    pub oracle: Option<String>,
    #[serde(default)]
    pub chain_id: Option<u64>,
    #[serde(default)]
    pub domain_name: Option<String>,
    /// Required blob rebuild/cache floor in milliseconds. Must be in 1..=10
    /// so a newly observed provider tick is not hidden behind a stale cache.
    pub min_interval_ms: u64,
    /// Divisor `K` turning a feed's MEASURED 30-minute σ into its mark
    /// quantization grid: `grid_bps = clamp(σ_30m_bps / K, 0, mark_grid_ceil_bps)`.
    /// Absent = `signed::DEFAULT_MARK_GRID_SIGMA_DIVISOR`.
    ///
    /// The grid must be a fixed fraction of the asset's own move, not a flat
    /// number, because `grid_mask_bits` is RELATIVE: one flat 0.5 bps masks 2
    /// mantissa bits at an 18-bit mantissa and 9 at 25, so it eats every bit a
    /// wider lane adds. Measured on a 26-minute tape (1905 snapshots, all 26 feeds
    /// of the retired Arc catalog): entries-per-push was 19.01 at EVERY mantissa width.
    ///
    /// K = 100 puts the grid two orders of magnitude under a 30-minute move,
    /// i.e. far inside the noise the diff exists to elide and far outside
    /// anything a taker prices against.
    #[serde(default)]
    pub mark_grid_sigma_divisor: Option<f64>,
    /// Ceiling on the derived mark grid, in bps. Absent =
    /// `signed::DEFAULT_MARK_GRID_CEIL_BPS`. A backstop for a σ spike — a depeg
    /// or a flash move — blowing the grid open at exactly the moment precision
    /// matters most.
    #[serde(default)]
    pub mark_grid_ceil_bps: Option<f64>,
    /// Cap, in milliseconds, on how far the issued `sourceTs` may trail the
    /// NEWEST lane the build could observe. Absent = off (today's behaviour).
    ///
    /// The stamp is `min(observed_ms)` over every lane in the build, so one
    /// slow lane pins it: 1 s-cadence feeds (MUSD, USDAT) held `sourceTs`
    /// 187-274 ms old live while providers lagged 25 ms, which is what makes
    /// cosign answer `ts_regressed` in the thousands per seat and the
    /// full-catalog fetch 503 5-20 % of the time. With a cap the builder
    /// drops OPTIONAL lanes older than `newest - cap` and rebuilds through the
    /// same path it already uses for a lagging `last_source_ts`; a required
    /// lane under the floor still wins (nothing is dropped, the stamp stands).
    /// Roll at 150-250 ms, never below one provider poll.
    #[serde(default)]
    pub stamp_cap_ms: Option<u64>,
    /// Multi-timeframe σ legs, in MINUTES, with optional per-leg weights.
    /// Default 1 h / 24 h / 7 d, INVERSE-VARIANCE-weighted (weights = bar
    /// counts).
    ///
    /// Each leg is a Parkinson σ over the same 30 m bar and differs only in
    /// sample length, so the blend needs no annualisation. A leg that cannot
    /// reach the arming floor is DROPPED and the weights renormalise over the
    /// survivors; σ is never emitted from a short sample.
    ///
    /// The DEFAULT weights are inverse-variance (bar counts), because the
    /// default leg set now spans DIFFERENT estimators and bar widths whose
    /// sampling variances differ by an order of magnitude; a flat mean would
    /// let the noisy 12-bar fast leg drag the blend. A deployment that pins
    /// its own `sigma_windows_min` WITHOUT `weights` keeps EQUAL weighting:
    /// same-window Parkinson legs are equally efficient, and on the money path
    /// σ is a risk premium with asymmetric loss (understating it is the
    /// attack; overstating only widens the band and is separately capped at
    /// co-sign).
    #[serde(default)]
    pub sigma_windows_min: Option<crate::mtf::MtfWindows>,
    /// DEPRECATED alias for [`Self::sigma_windows_min`]: the single 30 m
    /// Parkinson window, in BARS, that predates the MTF blend.
    ///
    /// It exists ONLY so one release can parse a not-yet-migrated ConfigMap.
    /// [`SignedQuotesYml`] is `deny_unknown_fields`, so without this field the
    /// image and the ConfigMap can never be rolled in either order: migrating
    /// the ConfigMap first crashloops the old image, rolling the image first
    /// crashloops the new one. Accepting both keys makes IMAGE-FIRST valid.
    ///
    /// REMOVE once all three signer ConfigMaps (`nxr-signer-config`,
    /// `nxr-signer-ref-config`, `nxr-signer-arc-config`) carry
    /// `sigma_windows_min` and no longer carry this key.
    #[serde(default)]
    pub sigma_lookback_bars: Option<u32>,
    /// Required maximum age in milliseconds of the last real upstream provider
    /// observation — the GLOBAL default freshness tier (sub-second CEX legs).
    /// Must be in 1..=500; heartbeat emits never advance it. Per-feed
    /// `max_age_ms` overrides it for slower-cadence sources (Pyth-Lazer).
    pub mark_max_age_ms: u64,
    /// Required minimum accepted provider count on every direct/bridge leg.
    /// Must be >= 2. Provider identity authentication is a separate layer.
    pub min_accepted_providers: u8,
    /// RETIRED: gated only legacy `FLAG_CONF_FRESHNESS` records, which the
    /// signer now refuses outright. Still accepted so deployed ConfigMaps parse
    /// under `deny_unknown_fields`; read by nothing. Drop with the key.
    #[serde(default)]
    pub min_composite_freshness_bps: u16,
    /// Peer replicas for k-of-n co-signing (exclude self). Every URL is pinned
    /// to the exact signer address expected in its response.
    #[serde(default)]
    pub peers: Vec<SignedPeerYml>,
    /// Rolling-upgrade bridge for the NEW image's CM only (an old image refuses the key): until
    /// `until_ms` this replica countersigns proposals carrying the previous image's commitments
    /// and proposes under them, so old and new seats stay one quorum through a seat-by-seat roll.
    /// Gates peer acceptance only; what is signed is unchanged. Expires on its own.
    #[serde(default)]
    pub cosign_compat: Option<CosignCompatYml>,
    /// One proposer per subscription ([`LeaderProposesYml`]). Absent = every seat proposes on
    /// every cache miss, exactly as before.
    #[serde(default)]
    pub leader_proposes: Option<LeaderProposesYml>,
    /// Cosign-loss relay fallback ([`RelayFallbackYml`]). Absent = off. An old image refuses the key:
    /// set it only once every seat runs an image that knows it.
    #[serde(default)]
    pub relay_fallback: Option<RelayFallbackYml>,
    /// Confidence horizon in seconds per feed class (conf ∝ σ·sqrt(horizon)); a class absent here keeps
    /// 30. Only `volatile` (non-pegged crypto-wire pairs, `metal_backed` bases excluded) is a known key;
    /// any other key, or a value outside (0, 300], is refused at boot (signed.rs). Cosign does not
    /// hash it, but a seat on another value can be refused by `Refusal::Conf`: roll fleet-wide.
    #[serde(default)]
    pub conf_horizon_class_s: BTreeMap<String, f64>,
    /// Minimum signed confidence in bp per feed class, applied only to a class whose horizon is shortened
    /// by `conf_horizon_class_s`; absent keeps the 1 bp base floor. Only `volatile`; a value outside [1, 100]
    /// is refused at boot (signed.rs). Raises a conf, never lowers one. Roll fleet-wide with the horizon.
    #[serde(default)]
    pub conf_floor_bps_class: BTreeMap<String, f64>,
    /// Minimum signed confidence in bp for lanes whose on-chain encoding is FINE (tenths of a bp;
    /// [`SignedFeedYml::fine_conf`]), in [0.1, 1.0]; absent keeps the 1 bp base floor byte for byte. A whole-bp
    /// lane always keeps the 1 bp floor. Only the fine wire path rounds UP to the 0.1 bp step, so a value on a
    /// tenth is never understated. Because cosign reads a fine code as whole bps rounded UP, a seat on the old
    /// (absent) value does not refuse a sub-1 bp proposal; the floor may roll with the binary.
    #[serde(default)]
    pub conf_fine_floor_bps: Option<f64>,
    /// Extra base assets of the `volatile` conf class beyond `cexs.crypto_majors` (e.g. `MON`): the class is a
    /// positive membership, so a volatile asset no list names stays on the 30 s horizon until it is listed here.
    /// Only matters with a shortened `conf_horizon_class_s.volatile`; roll fleet-wide with it.
    #[serde(default)]
    pub conf_volatile_bases: Vec<String>,
    /// Proposer-side velocity widening of the signed confidence ([`VelocityConfYml`]). Absent = off,
    /// byte-identical. Widening only. Roll the binary on every seat before setting the key.
    #[serde(default)]
    pub velocity_conf: Option<VelocityConfYml>,
    /// Multiplier on the signed σ per feed class (the σ the on-chain stale term, vega term and curve dispersion
    /// read); a class absent here signs 1.0. Only `volatile`; a value outside [0.5, 1] is refused at boot
    /// (signed.rs): it may only shrink the wire σ. Conf, the mark grid and the cosign price tolerance read the
    /// unscaled σ. A cosigner refuses a proposer whose σ understates its own, so roll every COSIGNER seat first,
    /// proposer-eligible seats last, one config fleet-wide (any change of the value is the same roll, and
    /// `conf_volatile_bases` decides which lanes the class holds, so it rolls with it).
    #[serde(default)]
    pub sigma_wire_scale_class: BTreeMap<String, f64>,
    /// Calm-market wire σ per feed class: the value is λ in (0, 1], the weight of the long (blended) σ kept as a
    /// floor under the realised short-horizon σ. A class ABSENT here keeps today's wire σ (the default, a rollback
    /// is removing the key). Only `volatile`. The published σ becomes max(σ_short·√1800-basis, λ·σ_long, minSigma),
    /// with σ_short the realised 1 h vol on 5 m closes, rising at once and falling at most 25 % per 5 m bar (depth 12).
    /// Every seat (proposer and cosigner) must run the same value: a cosigner on the old σ refuses the lower one.
    #[serde(default)]
    pub sigma_calm_class: BTreeMap<String, f64>,
    /// Tick-noise floor η per feed class, in bp: the per-tick error of a mark, which the calm σ's forming-bar term must
    /// clear (`move > 3·sqrt(σ²·e/1800 + 2η²)`) before it counts. Only `volatile`; absent = 2 bp.
    #[serde(default)]
    pub sigma_tick_noise_bp_class: BTreeMap<String, f64>,
    /// ARCHIVE nodes (full history) queried for the σ HISTORY seed beside the
    /// cosign peers, in the same fan-out. Operator config only, never a peer's
    /// or a request's claim, and never a mark source: a cold FLEET has no warm
    /// peer to seed from, so peers alone can never bootstrap one.
    ///
    /// Must address a FULL node, never this signer tier's own Service: a VIP
    /// that round-robins onto the cold replicas reproduces the very bug this
    /// fixes, silently. The request carries `NXR_API_KEY`, so declare only an
    /// endpoint the operator trusts with it. Roll it to EVERY replica in one
    /// change: a partially seeded fleet is a partially armed one.
    #[serde(default)]
    pub archive_urls: Vec<String>,
    /// ARCHIVE READ upstream (base URL, e.g. `http://nxr-archive.nxr.svc:8080`).
    /// The READ side of [`Self::archive_urls`], which only ever seeds σ at boot:
    /// a history request whose range starts before this node's own oldest shard
    /// is forwarded WHOLE to this base, and its body, status and `x-nxr-*`
    /// headers are returned verbatim. Never merged with local data — a client
    /// summing depth across the boundary would be adding two different units.
    ///
    /// Absent ⇒ this node serves local data only, and an older-than-local
    /// request fails 503 naming the archive as unavailable instead of the
    /// empty 200 that used to read as "no data".
    ///
    /// Must address a FULL node, never this node's own Service: a VIP that
    /// round-robins back onto a light replica reproduces the missing history
    /// the proxy exists to hide. The `x-nxr-proxied: 1` guard turns that into
    /// one refused hop rather than an infinite loop.
    #[serde(default)]
    pub history_url: Option<String>,
    /// Minimum total signatures per served quote (self + peers). Required and
    /// must be >= 2; a build below quorum fails closed (503).
    pub quorum: Option<u8>,
    /// Co-sign sourceTs forward-skew bound (ms) vs this replica's clock.
    /// Default 5000. Backward bound is `mark_max_age_ms`.
    #[serde(default)]
    pub cosign_max_skew_ms: Option<i64>,
    /// Move-aware co-sign price tolerance. Absent or `enabled: false` = today's gate, byte for byte.
    /// Every cosign seat must run the same value (roll all seats in one config push).
    #[serde(default)]
    pub cosign_jump_accept: Option<CosignJumpAcceptYml>,
    /// Maximum proposed sourceTs lead over a co-signer's own real provider
    /// observation (ms). Default 250, hard-capped at 500.
    #[serde(default)]
    pub provenance_tolerance_ms: Option<i64>,
    /// Signable catalog (per-feed policy; signing itself is universal). A row is
    /// identified by its `symbol`, which resolves to the MITCH ticker id the
    /// wire carries: a ticker22 record is tickerId||priceB64||sigma||conf and
    /// holds no array ordinal, so nothing here binds to a consumer's slot
    /// numbering. A row ALSO carries [`SignedFeedYml::idx`] where a legacy
    /// `idx24` consumer needs one, which is the single exception and is read
    /// only by that layout. `/v1/quote/signed/meta` publishes each `ticker` as a STRING
    /// (a u64 id does not survive a JSON double); consumers subscribe via
    /// `GET /v1/quote/signed?tickers=…` or `?symbols=…`, and both absent
    /// defaults to this full list. Symbols are unique; two rows resolving to
    /// one ticker is legal and the first row's policy wins.
    pub feeds: Vec<SignedFeedYml>,
    /// Asset-level blacklist for UNIVERSAL signing. Any NON-catalog requested
    /// symbol whose base OR quote ASSET is listed here is refused (400) even
    /// when it resolves to a routable ticker. An entry may name the asset in
    /// any identifier form: its token SYMBOL (`USDF`, `BUSD`), its long human
    /// NAME, or its MITCH ASSET ID (decimal global id). Match is by asset
    /// identity, never by ticker id, so one entry covers every pair carrying
    /// that asset on either side, regardless of which exchange materialized it.
    /// This is the SOLE exclusion mechanism. It binds at UDP ingest as well as
    /// on the signing path (one predicate,
    /// [`crate::resolve::ticker_admissible`]), so a blacklisted asset never
    /// reaches state and cannot be reached as a route leg of some composed
    /// pair either. Empty (default) = universal signing for every routable
    /// symbol. Read through [`Self::blacklist_set`], never field-by-field: the
    /// normalization has to be identical everywhere it is applied.
    #[serde(default)]
    pub blacklisted_assets: Vec<String>,
    /// Base assets (canonical symbol, e.g. `AUDF`, `JPYC`, `QCAD`, `KRW1`) whose COMPOSED record may be signed when its
    /// legs published no uncertainty (`ci == 0`, a single-source broker FX leg): the signer floors the ci instead of
    /// refusing. Every other composed `ci == 0` record is refused. Empty (default) = refused for all.
    #[serde(default)]
    pub composed_ci_floor_assets: Vec<String>,
    /// Operator ALLOWLIST of session-relay addresses (`0x…`, 20 B) this
    /// replica may quorum-sign a `SessionGrant` for (`GET /v1/quote/session`
    /// and its cosign fan-out). Each replica validates a proposed grant's
    /// relay against ITS OWN list, exactly like the domain allow-list: nothing
    /// a proposer sends can widen it. Empty (default) = the endpoint refuses
    /// every relay (grants disabled).
    #[serde(default)]
    pub session_relays: Vec<String>,
    /// JSON-RPC endpoint per DOMAIN LABEL, for reading each oracle's live
    /// `expBias`. REQUIRED before automatic rebias may be armed on a domain:
    /// the decode scale is chain state, and a producer that learns it from
    /// this file alone keeps encoding under the old scale after a landed
    /// rebias — every subsequent mark for that feed a factor of two wrong.
    ///
    /// One BATCHED `eth_call` per poll carries the whole catalog, so the cost
    /// is one request per `bias_poll_ms` (0.2 rps at the 5 s default),
    /// independent of feed count.
    ///
    /// ```yaml
    /// rpc_urls:
    ///   monad-v4: https://rpc.example.org
    /// ```
    #[serde(default)]
    pub rpc_urls: BTreeMap<String, String>,
    /// `expBias` poll cadence in ms. Default 5000.
    #[serde(default)]
    pub bias_poll_ms: Option<u64>,
    /// How long a NEWLY OBSERVED chain bias is held before this replica encodes
    /// under it, in ms. Default 15000, and boot-checked to be at least two poll
    /// intervals: the window exists so every replica has READ the new value
    /// before any replica ENCODES under it. The feed is held out of the blob
    /// meanwhile (its on-chain lane is zeroed by the rebias anyway).
    #[serde(default)]
    pub bias_settle_ms: Option<u32>,
    /// First block of the `FeedExpBiasUpdated` / `FeedRegistered` backfill, per
    /// DOMAIN LABEL. Set it to the oracle's deploy block; 0 (the default) walks
    /// the whole chain, which is correct but slow.
    ///
    /// A partial window is still SOUND: the value that matters is the LAST
    /// event for a feed at or below the confirmed head, and the scan always
    /// runs up to that head. This only decides whether a feed that has NEVER
    /// been rebiased is served by the log source or by the getter/derivation.
    #[serde(default)]
    pub bias_log_from_block: BTreeMap<String, u64>,
    /// How many blocks a `FeedExpBiasUpdated` log must be behind the head
    /// before its bias is ADOPTED. Default 12.
    ///
    /// A rebias is a 2^n price move, so a REORGED one that stuck would be a
    /// silently wrong mark; the cost of waiting is latency on an event that
    /// happens a few times a year. A reorg deeper than this is not handled —
    /// the per-gi `lane_bias` cosign check is the backstop.
    #[serde(default)]
    pub bias_log_confirmations: Option<u64>,
    /// A held (unrefreshed) chain bias older than this ms is reported stale via
    /// `nxr_signed_bias_chain_stale`. It is still USED — the alternative,
    /// dropping back to the config value, is the silent revert of a landed
    /// rebias. Default 30000.
    #[serde(default)]
    pub bias_stale_ms: Option<u32>,
    /// FAIL CLOSED on a bias the chain has not vouched for. When `true`, a feed
    /// on an RPC-BACKED domain is held OUT of the blob (and refused on the
    /// cosign path) unless a chain read confirmed its `expBias` within
    /// `bias_stale_ms`. Default `false`.
    ///
    /// THIS IS THE INTERLOCK FOR THE KEEPER'S `rebias_autosend`, and the two
    /// must be armed together. `expBias` is HALF THE PRICE
    /// (`mark = mant << (exp + bias)`), so encoding under a scale the chain has
    /// left behind publishes a 2x-wrong mark. Without this gate a signer that
    /// restarts while the RPC is unreachable falls back to the value in THIS
    /// FILE — correct only until the first rebias lands, and silently wrong
    /// forever after. Arming automatic rebias with the gate off is arming a
    /// fleet that mis-scales after any restart.
    ///
    /// The COST is real, and is why it is opt-in rather than the default: with
    /// the RPC unreachable, fail-closed means the domain publishes NOTHING.
    /// Dark beats wrong, but an outage is still an outage. A domain with no
    /// `rpc_urls` entry is therefore EXEMPT — that configuration is config-only
    /// by explicit choice (and already warns at boot), so darkening it forever
    /// would be an outage with no safety gained, there being no chain read
    /// coming either way. Turn this on for a domain once its RPC is reliably
    /// reachable, then arm the keeper.
    #[serde(default)]
    pub require_chain_bias: bool,
    /// LIGHT NODE MODE (opt-in). When `true`, the aggregator restricts the
    /// MATERIALISED universe (`symbol_map`, and the triangulation rules whose
    /// outputs it persists) to the symbols this signer must sign: every
    /// `feeds[].symbol` plus each composed feed's LEGS found through the graph
    /// at sign time, instead of the full config universe (2000+ tickers). The
    /// s10/renko/σ producers and the shard writers then run for ~30 tickers,
    /// not thousands. σ for the signed symbols is bit-identical to the
    /// full-universe path (same per-ticker pipeline); only the ticker SET
    /// differs. `false` (default) keeps full-replica behavior.
    ///
    /// SERVE, not INGEST. This does NOT narrow what the node accepts on the
    /// wire, and must not: ingest admits on resolvability
    /// ([`crate::resolve::ticker_admissible`]) so a light node can price and
    /// sign any resolvable ticker, including one no feed declares. Coupling
    /// the two is what made `/v1/price/SOL-USDC` answer empty on a signer
    /// holding SOL's marks.
    // ponytail: legacy alias of `role: light`, kept so deployed signer ConfigMaps
    // still parse; remove once every ConfigMap says `role: light`, then `node_role`
    // reads `role` alone.
    #[serde(default)]
    pub sign_only: bool,
    /// NODE ROLE. `full` (the default, and what a config that names neither
    /// this key nor `sign_only` gets) is a whole replica: the full materialised
    /// universe, the long retention window, local disk as the only history
    /// source. `light` is a signer: materialise only the signed subset, keep a
    /// short window, and forward older history to [`Self::history_url`].
    ///
    /// [`Self::sign_only`] stays a working ALIAS for `light` so no existing
    /// ConfigMap breaks; when both keys are present this one WINS and a
    /// disagreement is reported at load. Rejecting unknown values is serde's
    /// (`unknown variant .., expected light or full`), contextualised with the
    /// config path by [`PipelineYml::load`].
    #[serde(default)]
    pub role: Option<NodeRole>,
    /// Retention, in whole days of sealed shards to keep BESIDES today's (so
    /// `1` = yesterday + today = 2 files per ticker). Naming it is the ONLY
    /// thing that arms the sweep; its ceiling follows the role.
    ///
    /// This bounds the INDEX tree (`indexes/*.idx`), which is the tree that
    /// actually costs disk: one 56 B record per emit cycle per ticker. Measured
    /// 2026-07-25: with no cap at all a light node wrote 1.3 GiB in 14 h and
    /// grew forever, and the index is nearly all of it. Sigma reads `.s10`
    /// bars, never the index, so this stays at 1 day while the bar trees are
    /// retained for as long as the longest σ leg needs
    /// ([`Self::bars_retention_days`]).
    ///
    /// ABSENT is meaningful, not "1": the default follows the ROLE
    /// ([`Self::index_retention_days`]), and an absent key leaves the hourly
    /// sweep DISARMED on every role, so a node that always kept everything
    /// keeps keeping everything until an operator asks it to prune.
    #[serde(default)]
    pub retention_days: Option<u16>,
    /// BYPASS the sweep's own safety valve. Default `false`.
    ///
    /// The valve refuses any sweep that would delete more than 25% of the
    /// existing sealed shards, or all of them, because the FIRST prune of a
    /// node that was never pruned looks exactly like a misconfiguration: a
    /// `retention_days: 2` typo on a 365-day archive is 363 days of history
    /// deleted in one pass, irrecoverably. With force off the sweep refuses and
    /// logs an ERROR stating the plan; the data is still there to fix the config
    /// against. Set this only after reading that line and deciding it is what
    /// you meant.
    #[serde(default)]
    pub retention_force: bool,
    /// DRY RUN: log exactly what the sweep would delete and delete nothing.
    /// Default `false`.
    ///
    /// This is how to REHEARSE the first prune on an archive node: set
    /// `retention_days` and this together, read the plan line, confirm the
    /// oldest/newest dates and the byte count, then drop this key (or set it
    /// false) and let the next hourly pass do the work. The valve above still
    /// evaluates in a dry run, so a rehearsal also tells you whether the live
    /// pass would be refused.
    #[serde(default)]
    pub retention_dry_run: bool,
}

/// Default index-tree retention for a light node: 1 sealed day + today.
pub const LIGHT_INDEX_RETENTION_DAYS: u16 = 1;

/// Default retention for a full node: the `/v1/bars` API contract, in days.
/// Longer than 365 is allowed (up to [`crate::pipeline_config`]'s role ceiling
/// of 400 in `core::retention`) so an archive can carry a margin over the
/// published contract without a second knob.
pub const FULL_INDEX_RETENTION_DAYS: u16 = 365;

/// Which side of the read path a node is on. See [`SignedQuotesYml::role`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeRole {
    /// Whole replica: full universe, long retention, local history only.
    #[default]
    Full,
    /// Signer: signed subset, short retention, older history proxied upstream.
    Light,
}

impl NodeRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Light => "light",
        }
    }
}

/// Bar width the σ estimator rolls up to, in minutes.
pub const SIGMA_BAR_MIN: u32 = 30;

/// Resolve per-leg σ specs for one feed: the deployment's windows (minutes)
/// plus the feed's optional per-leg estimator and bar-width declarations.
/// Undeclared keys fall back to all-Parkinson on the canonical 30 m bar; the
/// whole-set default (nothing declared anywhere) is
/// [`crate::mtf::DEFAULT_SIGMA_LEGS`] and is handled by the caller.
pub fn resolve_sigma_legs(
    windows_min: &[u32],
    estimators: Option<&[SigmaEstimator]>,
    bar_min: Option<&[u32]>,
) -> Vec<SigmaLeg> {
    windows_min
        .iter()
        .enumerate()
        .map(|(i, &w)| SigmaLeg {
            window_min: w,
            bar_min: bar_min
                .and_then(|v| v.get(i).copied())
                .unwrap_or(SIGMA_BAR_MIN),
            estimator: estimators
                .and_then(|v| v.get(i).copied())
                .unwrap_or(crate::vol_estimator::SigmaEstimator::Parkinson),
        })
        .collect()
}

impl SignedQuotesYml {
    /// σ legs for this signer, defaulted to 6 h / 2 d / 1 w equal-weighted.
    ///
    /// Resolves the deprecated [`Self::sigma_lookback_bars`] alias: neither key
    /// gives the default blend, the alias alone gives the single pre-MTF window
    /// it always meant (48 bars x 30 m = 1440 min, weight 1.0, numerically the
    /// old single-window path), and `sigma_windows_min` wins when both are set.
    pub fn sigma_windows(&self) -> crate::mtf::MtfWindows {
        match (&self.sigma_windows_min, self.sigma_lookback_bars) {
            (Some(w), _) => w.clone(),
            (None, Some(bars)) => crate::mtf::MtfWindows::new(
                vec![bars.max(1).saturating_mul(SIGMA_BAR_MIN)],
                vec![1.0],
            ),
            (None, None) => crate::mtf::MtfWindows::default(),
        }
    }

    /// Allow-listed domains, resolving the deprecated singleton alias: the map
    /// wins when both are set, and the singletons alone synthesize the
    /// one-entry map they always meant. Empty here is a boot error, raised by
    /// the signer (which also parses the addresses and rejects aliasing
    /// separators), not silently defaulted.
    pub fn domain_map(&self) -> BTreeMap<String, SignedDomainYml> {
        if !self.domains.is_empty() {
            return self.domains.clone();
        }
        let Some(oracle) = self.oracle.clone() else {
            return BTreeMap::new();
        };
        BTreeMap::from([(
            DEFAULT_DOMAIN_LABEL.to_string(),
            SignedDomainYml {
                name: self.domain_name.clone().unwrap_or_else(default_domain_name),
                chain_id: self.chain_id.unwrap_or_default(),
                oracle,
                // The singleton alias predates per-domain layouts, so it takes
                // the deployment default, which is where its `record_format`
                // was already written.
                record_format: None,
                tier: None,
                wire: None,
                epoch: None,
                // The singleton alias predates per-domain lane maps too: it
                // takes the per-feed catalog fields, as it always has.
                lane_map: None,
                signers: None,
            },
        )])
    }

    /// Resolved record layout for one domain: the domain's own declaration,
    /// then the deployment default, then the build's native layout. THE one
    /// resolution rule, so the boot validator and the emitter cannot disagree
    /// about which domains are legacy.
    pub fn record_format_for(&self, d: &SignedDomainYml) -> Result<RecordFormat, String> {
        match d.record_format.as_deref().or(self.record_format.as_deref()) {
            Some(s) => RecordFormat::parse(s),
            None => Ok(RecordFormat::default()),
        }
    }

    /// Labels of every declared domain served in `fmt`, sorted. An unresolvable
    /// spelling propagates so the signer refuses to arm.
    pub fn domains_in_format(&self, fmt: RecordFormat) -> Result<Vec<String>, String> {
        let mut out = Vec::new();
        for (label, d) in self.domain_map() {
            if self.record_format_for(&d)? == fmt {
                out.push(label);
            }
        }
        Ok(out)
    }

    /// Label used when a request names no domain: the declared one, else the
    /// sole declared domain. `None` = ambiguous (several domains, no default),
    /// which the signer refuses at boot.
    pub fn default_domain_label(&self) -> Option<String> {
        if let Some(l) = &self.default_domain {
            return Some(l.clone());
        }
        let m = self.domain_map();
        (m.len() == 1).then(|| m.into_keys().next().expect("len 1"))
    }

    /// True when the deprecated alias is present alongside the current key, so
    /// the loader can name the offending file in its WARN.
    fn has_stale_sigma_alias(&self) -> bool {
        self.sigma_windows_min.is_some() && self.sigma_lookback_bars.is_some()
    }

    /// This node's role: [`Self::role`] when named, else the `sign_only` alias,
    /// else [`NodeRole::Full`] — a config that names neither keeps exactly the
    /// behaviour it had.
    pub fn node_role(&self) -> NodeRole {
        match (self.role, self.sign_only) {
            (Some(r), _) => r,
            (None, true) => NodeRole::Light,
            (None, false) => NodeRole::Full,
        }
    }

    /// `role: full` beside `sign_only: true` is a contradiction that silently
    /// DISARMS the prune: `role` wins, so the node keeps the full universe and
    /// grows unbounded. Only this direction is reported — `role: light` with an
    /// absent `sign_only` is the recommended config, and a bool cannot tell
    /// "absent" from "false".
    fn has_role_alias_conflict(&self) -> bool {
        self.role == Some(NodeRole::Full) && self.sign_only
    }

    /// Configured index-tree retention, defaulted by ROLE: a light node keeps
    /// the σ-arming floor, a full node the `/v1/bars` contract.
    pub fn index_retention_days(&self) -> u16 {
        self.retention_days.unwrap_or(match self.node_role() {
            NodeRole::Light => LIGHT_INDEX_RETENTION_DAYS,
            NodeRole::Full => FULL_INDEX_RETENTION_DAYS,
        })
    }

    /// True when the hourly shard sweep must be armed: ONLY when an operator
    /// named `retention_days`, whatever the role. A node that never had a sweep
    /// (every deployed `sign_only` signer included) never starts deleting
    /// history because of an upgrade; a light node without the key just keeps
    /// the role default window as a report, not a prune.
    pub fn sweep_armed(&self) -> bool {
        self.retention_days.is_some()
    }

    /// Bars window the hourly sweep must honour, per ROLE.
    ///
    /// A light node's bar trees exist only to fill its σ legs, so the DERIVED
    /// window is the window. A full node's depth is its published history
    /// contract, so the derivation is only a FLOOR: arming a full node's sweep
    /// at `bars_retention_days()` alone would delete a year of `.s10` down to
    /// two weeks the first time an operator named `retention_days`.
    pub fn sweep_bars_days(&self) -> u16 {
        let derived = self.bars_retention_days();
        match self.node_role() {
            NodeRole::Light => derived,
            NodeRole::Full => derived.max(self.index_retention_days()),
        }
    }

    /// The archive read upstream, when configured and non-empty.
    pub fn history_upstream(&self) -> Option<&str> {
        self.history_url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
    }

    /// Whole days of `.s10` / `.renko` shards a light node must keep for the
    /// LONGEST configured σ leg to be able to fill, derived rather than tuned.
    ///
    /// Derived, not a free knob, but also not the expensive tree: `.s10` is
    /// 96 B x 8640 bars/day = 810 KiB/day/ticker, so a 26-feed signer holding
    /// 14 days of bars is ~290 MiB. The 1.3 GiB/14 h figure that forced the
    /// original 1-day cap is the INDEX tree, which keeps its own short window.
    ///
    /// The `+1` covers the partial day at the window's far edge: a window of
    /// exactly N days spans N+1 UTC shards unless it lands on midnight.
    ///
    /// SESSION TAPES: a leg is N REAL-tick bars, and FX trades ~5 days in 7, so
    /// 336 real 30 m bars span ~9-10 CALENDAR days, not 7. That is what the
    /// per-feed `sigma_window_bars` scan horizon declares, so the widest one
    /// configured is folded in here: retention can never be shorter than the
    /// scan a feed is allowed to ask for. This is why per-asset-class WINDOW
    /// SETS are not needed: the leg definition ("336 real bars") is universal,
    /// only the calendar horizon it is hunted over is asset-class specific.
    pub fn bars_retention_days(&self) -> u16 {
        let leg_days = self.sigma_windows().max_days(SIGMA_BAR_MIN);
        let scan_days = self
            .feeds
            .iter()
            .filter_map(|f| f.sigma_window_bars)
            .max()
            .map_or(0, |b| {
                (u64::from(b) * u64::from(SIGMA_BAR_MIN)).div_ceil(1_440) as u16
            });
        leg_days.max(scan_days).saturating_add(1)
    }

    /// The exact ticker-symbol set this signer must aggregate to sign: every
    /// feed symbol, uppercased/deduped. A composed feed's LEGS are found
    /// through the cross graph at sign time (via `sigma_key`'s route), not
    /// declared here, which is what makes the universe derived rather than a
    /// hand-maintained catalogue.
    /// The blacklist as the predicate consumes it: trimmed, uppercased, empties
    /// dropped. ONE normalization, so the ingest gate and the signing path can
    /// never disagree about whether an operator's entry matched.
    pub fn blacklist_set(&self) -> std::collections::HashSet<String> {
        self.blacklisted_assets
            .iter()
            .map(|a| a.trim().to_ascii_uppercase())
            .filter(|a| !a.is_empty())
            .collect()
    }

    pub fn signed_symbols(&self) -> std::collections::BTreeSet<String> {
        let mut s = std::collections::BTreeSet::new();
        for f in &self.feeds {
            s.insert(f.symbol.to_uppercase());
        }
        s
    }
}

/// One countersigning replica. `signer` is the expected ECDSA address recovered
/// from this URL's response; a different key never counts toward quorum.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SignedPeerYml {
    pub url: String,
    pub signer: String,
}

/// One signed-quote feed: an NXR symbol this deployment may sign, plus its
/// signing policy and its on-chain ordinal.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SignedFeedYml {
    /// NXR symbol whose mark/σ/CI back the feed (e.g. `BTC-USDC`).
    pub symbol: String,
    /// This feed's ordinal, and the UNIQUE KEY of a row in
    /// [`SignedQuotesYml::feeds`]. Two roles, both real:
    ///
    /// 1. LEGACY consumer ordinal — this feed's position in the deployed
    ///    `ExternalOracle.feedIds[]` array, read by [`RecordFormat::Idx24`],
    ///    which has no other way to name a feed. NXR holding a copy of BTR's
    ///    ordinal table is precisely what drifted and crashlooped the signers,
    ///    so nothing under `ticker22` may read it for identity, no default may
    ///    be invented for it, and an `idx24` domain whose feeds lack it is a
    ///    BOOT ERROR rather than a guess (`signed.rs::validate_idx24_ordinals`).
    /// 2. The key of a per-domain [`SignedDomainYml::lane_map`] entry, because
    ///    it is the only per-feed value that is unique. See that field.
    ///
    /// IDENTITY IS THE MITCH TICKER ID, and role 1 is still a compatibility
    /// shim that goes away with the last legacy oracle. Role 2 does not: a
    /// packed oracle addresses more FEEDS than NXR has price SOURCES.
    #[serde(default)]
    pub idx: Option<u16>,
    /// Required maximum deviation, in basis points, between a proposed mark
    /// and each co-signer's own live mark. Runtime policy accepts 0.01..=5.0.
    /// One basis point is 0.01%; for example, 0.25 bps is 0.0025%.
    pub cosign_tolerance_bps: f64,
    /// Per-feed freshness tier (ms) for THIS feed's own source leg, by source
    /// cadence: unset = global `mark_max_age_ms` (sub-second CEX books); a
    /// composed feed's legs stay on the global CEX bound. Bounds 1..=1500
    /// enforced at boot (signed.rs `validate_feed_max_age_ms`).
    #[serde(default)]
    pub max_age_ms: Option<u64>,
    /// DECLARED single-source allowance: this feed may be signed while only ONE
    /// provider leg is live (`active_count == 1`), instead of the default floor of
    /// `MIN_ACTIVE_PROVIDERS` (2).
    ///
    /// DECLARED, never inferred. The whole point is that a feed we have decided is
    /// legitimately single-source passes at 1, while a feed that silently DEGRADES
    /// from 2 legs to 1 still fails closed. Runtime leg counts must never grant this
    /// allowance to themselves.
    ///
    /// PEGGED-ONLY, enforced structurally at boot (`signed.rs` refuses a
    /// `single_source` feed whose symbol is not in the pegged class) — never by
    /// convention. See that validator for the safety argument.
    ///
    /// A composed row (a pair inferred from stored tickers, e.g. `USDS-USDC`)
    /// ignores it: its floor is 2 live providers on its weakest leg, 1 when one
    /// venue holds ≥ `SOLO_LIVE_SHARE` of live depth, or the row's declared
    /// `min_active_providers` (`signed.rs::min_active_floor`).
    #[serde(default)]
    pub single_source: bool,
    /// When true, a failed `own_view` omits this feed from the signed blob instead
    /// of 503ing the whole quote. Required (non-optional) feeds still fail closed.
    /// Cosign accepts an ordered subsequence that includes every required feed.
    /// Use for newly armed assets (FX) so a dark leg cannot darken stables.
    #[serde(default)]
    pub optional: bool,
    /// Per-feed override for the LIVE ticking-leg floor (`MIN_ACTIVE_PROVIDERS`).
    /// `None` = global const (2). Set `1` for declared single-venue FX (e.g. Pyth
    /// AUD/USD) where `single_source` is illegal because the pair is not pegged.
    /// Bounds 1..=64 enforced at boot.
    #[serde(default)]
    pub min_active_providers: Option<u8>,
    /// Per-feed override for `min_accepted_providers` (weighted composite
    /// providers). `None` = global. Tighten-only: boot refuses a value below
    /// the global (so never under the mainnet floor) or outside 1..=64.
    #[serde(default)]
    pub min_accepted_providers: Option<u8>,
    /// Per-feed σ-understatement allowance (PBPS) at co-sign, overriding the
    /// global `SIGMA_UNDERSTATEMENT_TOL_PBPS` (100). A thin feed whose
    /// independent 30 m Parkinson windows legitimately diverge more than the
    /// absolute floor refuses every blob that includes it (XAUT, 2026-07-29:
    /// 3-5 % replica divergence at σ > 2500 PBPS). Bounds 100..=2000 enforced
    /// at boot (signed.rs); absent = global default.
    #[serde(default)]
    pub sigma_tol_pbps: Option<u32>,
    /// Re-emit cadence (ms) of this feed's slowest POLLED source (an on-chain
    /// pool composite: `onchain.poll_ms`). Each seat polls on its own phase, so
    /// two healthy seats observe the same state up to one cadence apart: at
    /// co-sign the proposed sourceTs may lead this seat's own observation by
    /// `provenance_tolerance_ms` + this. Timestamp only: the price must still
    /// sit inside `cosign_tolerance_bps` of this seat's own mark. Absent = 0
    /// (push-stream feeds: CEX books). Bounds 250..=2000 and below the feed's
    /// `max_age_ms`, enforced at boot (signed.rs).
    #[serde(default)]
    pub source_cadence_ms: Option<u64>,
    /// Per-feed DISK-SCAN horizon for the σ window, in 30 m units. `None` = the
    /// longest configured σ leg (`sigma_windows_min`, 336 bars = 7 d), which is
    /// a CRYPTO shape: it assumes the tape never stops, so 7 d always holds 336
    /// real bars.
    ///
    /// A session-traded instrument breaks that assumption. USD/BRL ticks only
    /// 12:00-21:00 UTC Mon-Fri (MEASURED over 2026-07-25..08-03: 9 h/day, 0
    /// bars at any weekend hour), so a 24 h scan holds ~18 real bars mid-week
    /// but ZERO from session close until the next open. σ then refuses for the
    /// first 4 h of every session (8 bars x 30 m) even though the tape is live
    /// and the mark is fresh: idx 27 was excluded as `mark_unavailable` for
    /// exactly that reason on 2026-08-03 12:00-16:00 UTC.
    ///
    /// This widens ONLY the scan horizon. The estimator still takes the newest
    /// `sigma_lookback_bars` REAL-tick bars (`tick_count > 0`), so dark slots
    /// are never counted and σ is not smoothed across a wider sample. Bounded
    /// by `retention_days` (7 d = 336) at boot: a scan cannot outrun the shards
    /// retention keeps.
    #[serde(default)]
    pub sigma_window_bars: Option<u32>,
    /// Per-leg σ ESTIMATOR for THIS feed, aligned with the leg order of the
    /// deployment's `sigma_windows_min` (`parkinson` | `gk` | `yz`; the long
    /// spellings `garman_klass` / `yang_zhang` are accepted). Absent =
    /// all-Parkinson over whatever windows are configured, EXCEPT when nothing
    /// σ-related is declared anywhere, where the whole default leg set applies
    /// (1 h @ 5 m YZ / 24 h @ 30 m GK / 7 d @ 30 m GK). Vector length must
    /// equal the window count; a mismatch is a BOOT ERROR, never a silent
    /// realignment.
    #[serde(default)]
    pub sigma_estimators: Option<Vec<SigmaEstimator>>,
    /// Per-leg σ rollup width in minutes for THIS feed, aligned with
    /// `sigma_windows_min`. Absent = every leg on the canonical 30 m bar.
    /// Each leg must resolve to at least MIN_VOL_BARS bars at its own width,
    /// and its per-bar estimate is rescaled to the per-30 m-bar contract scale
    /// before blending, so mixed widths stay one dimension.
    #[serde(default)]
    pub sigma_bar_min: Option<Vec<u32>>,
    /// Publish the RECIPROCAL of `symbol`: the mark is `1/mid(symbol)` and the
    /// record carries the reciprocal pair's MITCH ticker id.
    ///
    /// Set where the feed is DENOMINATED in a pair NXR only serves the other
    /// way up. BTR declares that split per asset (`sdk/src/venues/nxr.ts`
    /// `NXR_MARKS`: `nxrSymbol` = what the record means, `nxrQuote` = the pair
    /// actually served), and its generator emits `invert: true` for exactly the
    /// four USD-base FX legs whose `nxrQuote` is set: `USD-CAD`, `USD-BRL`,
    /// `USD-JPY`, `USD-KRW`. Dropping the flip there publishes 1.387 into a
    /// CAD/USD slot: a plausible number, upside down.
    ///
    /// σ and CI are RELATIVE (log-return σ, bps confidence) and invariant under
    /// inversion, so only the mid flips.
    #[serde(default)]
    pub invert: bool,
    /// Publish under this `BASE-QUOTE` instead of the pair `symbol` /
    /// `invert` resolve to. Same mark, different id: for a CAT-2
    /// wrap priced 1:1 off its underlying (`EURC-USDC` off `USDC-EUR` inverted,
    /// `WBTC-USDC` off `BTC-USDC`), where the wrap has no book of its own and
    /// the signer never composes. Boot refuses a `publish` whose
    /// `series_alias::wrap_underlying_ticker_id` differs from the resolved
    /// pair's, so it can only relabel a wrap, never re-price. A measured wrap
    /// (WBTC, cbBTC) is then scaled by its basis (nx-rates `wrapped_basis`).
    #[serde(default)]
    pub publish: Option<String>,
    /// V2 (`packedV2`) ONLY: this feed's global lane index on `ExternalOracleV2`
    /// (`slotId = global_index / 8`, `laneIdx = global_index % 8`). Mirror of
    /// BTR's oracle V2 lanes deploy record `feeds.<SYM>.globalIndex`,
    /// hand-synced into the signer ConfigMap exactly like [`Self::idx`]. A feed
    /// under a `packedV2` domain that lacks this is NOT expressible (a wrong or
    /// unregistered index reverts the whole batch on-chain), so signing refuses
    /// it with a 400 rather than packing the wrong slot.
    #[serde(default)]
    pub global_index: Option<u16>,
    /// V2 (`packedV2`) ONLY: this feed's per-feed signed `expBias` (int8 on
    /// chain). Mirror of that record's `feeds.<SYM>.expBias`. Sets
    /// the lane's decode scale: `mark1e18 = mantissa << (exp + expBias)`.
    #[serde(default)]
    pub exp_bias: Option<i16>,
    /// `packedV5` ONLY: this feed's `ExternalOracleV4` **feedId** (0x-hex, 32
    /// bytes) — the contract's own opaque key, mirrored from BTR's deployment
    /// record exactly like [`Self::global_index`].
    ///
    /// Required only to quorum-sign a `BiasUpdate` for this feed. A bias write
    /// IS a price write (`mark = mant << (exp + expBias)`), so the same rule the
    /// cosign path already applies to a `globalIndex` applies here: a replica
    /// must never attest a feedId it cannot name. Absent ⇒ this replica refuses
    /// to sign a rebias for the feed, which is a legitimate answer.
    #[serde(default)]
    pub feed_id: Option<String>,
    /// EXPLICIT per-feed override of the producer-side mark quantization grid,
    /// in basis points of relative precision. Applies to `packedV2` and
    /// `packedV4`. When absent the grid is DERIVED from the feed's measured σ
    /// (`mark_grid_sigma_divisor`), which is the normal path; set this only to
    /// pin one feed. Before lane encoding the mark's 23-bit
    /// mantissa has its low n bits zeroed (n derived from this value; see
    /// `signed_v2::grid_mask_bits`), so cross-replica f64 noise below the grid
    /// encodes to IDENTICAL lane bits on every replica and the contract's
    /// lane-diff skips the slot write (calldata + SSTORE savings; measured
    /// ~0.003 ETH/push mostly full-slot rewrites). Absent = 0.5 bps default
    /// (`signed_v2::DEFAULT_MARK_GRID_BPS`) — well under any
    /// `cosign_tolerance_bps`, well over the lane LSB (~0.0012-0.0024 bps).
    /// Set `0.0` to disable (raw encode).
    #[serde(default)]
    pub mark_grid_bps: Option<f64>,
    /// Signer emit deadband, bps of the last EMITTED mark: a build re-encodes
    /// the last emitted value until the live mark is at least this far from it,
    /// then emits the live mark as is (no averaging, no lag past `eps`).
    /// Absent or `0.0` = off. Producer-only: cosign checks the raw mark.
    #[serde(default)]
    pub deadband_bps: Option<f64>,
    /// `packedP8` wire 3 ONLY: sign this lane's confidence in tenths of a bp (code `64 + t`, up
    /// to 6.3 bp; plain codes past it). Set only where the store's `laneCls` bit 192 + lane is
    /// set: lane data, never a symbol list. Off = plain codes, byte for byte. A wire-2 P8
    /// domain with any fine lane is a boot error (signed.rs `check_fine_conf_wire`).
    #[serde(default)]
    pub fine_conf: bool,
}

impl SignedFeedYml {
    /// True when this feed declares any per-leg σ key, so the signer can tell
    /// a deliberate override set apart from the whole-set default.
    pub fn has_sigma_leg_overrides(&self) -> bool {
        self.sigma_estimators.is_some() || self.sigma_bar_min.is_some()
    }
}

/// `oracles:` block — Pyth Pro (Lazer) push providers consumed by the
/// `nxr-oracle` forwarder.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct OraclesYml {
    /// Oracle forwarder flush cadence (ms). Default 250 when absent.
    #[serde(default)]
    pub aggregation_interval_ms: Option<u64>,
    #[serde(default)]
    pub providers: BTreeMap<String, OracleProviderYml>,
    /// App-path jump guard of the `nxr-oracle` forwarder. Required there:
    /// the forwarder refuses to boot without it.
    #[serde(default)]
    pub jump_guard: Option<JumpGuardYml>,
    /// z-score outlier gate of the `nxr-oracle` forwarder. Absent = defaults.
    #[serde(default)]
    pub z_gate: ZGateYml,
}

/// `oracles.z_gate`: a sample scoring above `threshold` sigma is rejected;
/// sigma is floored at `min_sd_bps` of price, so moves under
/// `threshold * min_sd_bps` always pass.
#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ZGateYml {
    #[serde(default = "ZGateYml::default_threshold")]
    pub threshold: f64,
    #[serde(default = "ZGateYml::default_min_sd_bps")]
    pub min_sd_bps: f64,
}

impl ZGateYml {
    fn default_threshold() -> f64 {
        4.0
    }
    fn default_min_sd_bps() -> f64 {
        2.0
    }
    /// Bounds keep a typo from disabling the gate: `min_sd_bps` in [0.1, 100] and the
    /// always-pass window `threshold * min_sd_bps` <= 50 bp.
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.threshold.is_finite() && self.threshold > 0.0 && self.threshold <= 20.0,
            "oracles.z_gate.threshold must be finite and in (0, 20], got {}",
            self.threshold
        );
        anyhow::ensure!(
            self.min_sd_bps.is_finite() && self.min_sd_bps >= 0.1 && self.min_sd_bps <= 100.0,
            "oracles.z_gate.min_sd_bps must be finite and in [0.1, 100], got {}",
            self.min_sd_bps
        );
        anyhow::ensure!(
            self.threshold * self.min_sd_bps <= 50.0,
            "oracles.z_gate threshold * min_sd_bps must be <= 50 bp, got {}",
            self.threshold * self.min_sd_bps
        );
        Ok(())
    }
    /// The stddev floor for `price`.
    pub fn min_sd(&self, price: f64) -> f64 {
        price * self.min_sd_bps / 1e4
    }
}

impl Default for ZGateYml {
    fn default() -> Self {
        Self { threshold: Self::default_threshold(), min_sd_bps: Self::default_min_sd_bps() }
    }
}

/// `oracles.jump_guard`: a sample further than `frac` (`frac_warmup` while
/// the z-gate warms) from the last accepted print waits for confirmation; a
/// hold persisting `force_after_held` rounds emits anyway; a peg ticker's
/// held jump needs another provider within `peg_corroborate_ms`.
#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct JumpGuardYml {
    pub frac: f64,
    pub frac_warmup: f64,
    pub force_after_held: u32,
    pub peg_corroborate_ms: u64,
}

/// Relay view of `onchain:`: the `ASSET/QUOTE` tickers the poller publishes.
/// Every other key belongs to, and is validated by, `nxr-onchain`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct OnchainRosterYml {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub pools: Vec<OnchainLegYml>,
    /// `quality.<ASSET>`: only whether a redemption-rate anchor exists (its legs
    /// ride provider `onchain_rate`); the rest is `nxr-onchain`'s.
    #[serde(default)]
    pub quality: std::collections::BTreeMap<String, OnchainQualityRosterYml>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct OnchainQualityRosterYml {
    #[serde(default)]
    pub rate: Option<serde_yml::Value>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OnchainLegYml {
    pub asset: String,
    pub quote: String,
    #[serde(default)]
    pub address: Option<String>,
    #[serde(default)]
    pub pool_id: Option<String>,
}

impl OnchainRosterYml {
    /// An enabled section with at least one redemption-rate anchor: the poller
    /// emits those rates as provider `onchain_rate`.
    pub fn has_rate_legs(&self) -> bool {
        self.enabled && self.quality.values().any(|q| q.rate.is_some())
    }

    /// Located legs on an enabled section; a locator-less pool is a candidate.
    pub fn symbols(&self) -> impl Iterator<Item = String> + '_ {
        self.pools
            .iter()
            .filter(|p| self.enabled && (p.address.is_some() || p.pool_id.is_some()))
            .map(|p| format!("{}/{}", p.asset, p.quote).to_uppercase())
    }
}

/// `oracles.providers.<name>:` — one Lazer subscription + its feed manifest.
/// Bearer token comes from env `NXR_ORACLE_TOKEN_<NAME>`; endpoint override
/// from env `NXR_ORACLE_URL_<NAME>` (comma-separated).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct OracleProviderYml {
    /// Canonical "BASE/QUOTE" → DECIMAL Lazer feed id. Gated / coming-soon
    /// feeds may be listed: the server refuses them per-feed
    /// (ignoreInvalidFeeds) and the forwarder resubscribes hourly, so a
    /// state/entitlement flip onboards without a restart.
    #[serde(default)]
    pub symbols: BTreeMap<String, String>,
    /// Subscription channel (e.g. "fixed_rate@200ms"). NEVER `real_time`:
    /// only ~30 stable feeds carry it; `ignoreInvalidFeeds` silently drops
    /// the rest (verified 2026-07-12 profiling).
    #[serde(default)]
    pub channel: String,
    /// Stream endpoints, ALL consumed concurrently with first-arrival dedup
    /// on `feedUpdateTimestamp` (any endpoint may die; no gap).
    #[serde(default)]
    pub urls: Vec<String>,
}

/// `ctrader:` block — cTrader Open API spot providers consumed by the
/// `nxr-ctrader` forwarder. One entry per broker (IC Markets, Pepperstone,
/// Tickmill are all cTrader brokers and share one Spotware application).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct CtraderYml {
    /// Forwarder flush cadence (ms). Default 250 when absent.
    #[serde(default)]
    pub aggregation_interval_ms: Option<u64>,
    #[serde(default)]
    pub providers: BTreeMap<String, CtraderProviderYml>,
    /// Basis gate for the later brokers against the incumbent. Absent = off.
    #[serde(default)]
    pub basis_gate: Option<BasisGateYml>,
    /// Class default base weight of a broker leg (no volume to survey). Absent =
    /// the non-CEX default; see core `weights::resolve`.
    #[serde(default)]
    pub prior_weight: Option<f64>,
    /// Broker-attest roster TOML (`deploy/broker-attest-roster.toml`; relative = to the config file's directory).
    /// Absent = the seat neither ingests nor serves `/v1/broker/attest`.
    #[serde(default)]
    pub attest_roster: Option<String>,
}

/// Ceiling on a configured `prior_weight`; core `weights` clamps runtime weights to the same.
pub const PRIOR_WEIGHT_MAX: f64 = 100.0;

impl CtraderYml {
    /// Base weight prior of provider `name`: its own, else the class default.
    pub fn prior_weight_of(&self, name: &str) -> Option<f64> {
        self.providers.get(name).and_then(|p| p.prior_weight).or(self.prior_weight)
    }

    /// Every configured prior is finite, > 0 and <= [`PRIOR_WEIGHT_MAX`].
    pub fn validate_priors(&self) -> anyhow::Result<()> {
        let own = self.providers.iter().map(|(k, p)| (k.as_str(), p.prior_weight));
        for (k, w) in std::iter::once(("ctrader", self.prior_weight)).chain(own) {
            if let Some(w) = w {
                anyhow::ensure!(
                    w.is_finite() && w > 0.0 && w <= PRIOR_WEIGHT_MAX,
                    "{k}.prior_weight must be in (0, {PRIOR_WEIGHT_MAX}]"
                );
            }
        }
        Ok(())
    }
}

/// `ctrader.basis_gate:` - a broker leg whose per-minute mean basis against the
/// incumbent's mid sits beyond its class band for `minutes` consecutive
/// minutes is not pooled (core `basis_gate`). Every `ctrader.providers` entry
/// but `incumbent` is gated.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BasisGateYml {
    /// Provider name (`ctrader.providers` key) whose mid is the reference.
    pub incumbent: String,
    /// Consecutive breaching minutes to exclude; as many in-hysteresis minutes to re-admit.
    #[serde(default = "BasisGateYml::default_minutes")]
    pub minutes: u32,
    /// Band (bp) per mitch asset-class alias of the ticker's base (FX, CM, IP, EQ...).
    /// A class without an entry is not gated.
    #[serde(default)]
    pub bands_bps: BTreeMap<String, f64>,
    /// Band (bp) per canonical symbol, winning over the class band.
    #[serde(default)]
    pub overrides_bps: BTreeMap<String, f64>,
    /// Asset classes whose validated challenger legs are evaluated and metered but
    /// NOT pooled (shadow). Absent/empty = every validated leg pools.
    #[serde(default)]
    pub shadow_classes: Vec<String>,
}

impl BasisGateYml {
    fn default_minutes() -> u32 {
        5
    }

    pub fn validate(&self, providers: &BTreeMap<String, CtraderProviderYml>) -> anyhow::Result<()> {
        use mitch::common::AssetClass;
        anyhow::ensure!(self.minutes > 0, "ctrader.basis_gate.minutes must be > 0");
        anyhow::ensure!(
            providers.contains_key(&self.incumbent)
                && crate::get_market_provider_id_by_name(&self.incumbent).is_some(),
            "ctrader.basis_gate.incumbent {:?} is not a configured, registered provider",
            self.incumbent
        );
        let classes: std::collections::BTreeSet<String> =
            (0..16u8).map(|i| format!("{:?}", AssetClass::from_id(i))).collect();
        for n in providers.keys() {
            anyhow::ensure!(
                crate::get_market_provider_id_by_name(n).is_some(),
                "ctrader.providers.{n} is not a registered provider"
            );
        }
        for k in &self.shadow_classes {
            anyhow::ensure!(classes.contains(k), "ctrader.basis_gate.shadow_classes: unknown class {k:?}");
        }
        for (k, v) in &self.bands_bps {
            anyhow::ensure!(classes.contains(k), "ctrader.basis_gate.bands_bps: unknown class {k:?}");
            anyhow::ensure!(v.is_finite() && *v > 0.0, "ctrader.basis_gate.bands_bps.{k} must be > 0");
        }
        for (k, v) in &self.overrides_bps {
            anyhow::ensure!(
                crate::try_resolve_ticker_id(k).is_some(),
                "ctrader.basis_gate.overrides_bps: unresolvable symbol {k:?}"
            );
            anyhow::ensure!(v.is_finite() && *v > 0.0, "ctrader.basis_gate.overrides_bps.{k} must be > 0");
        }
        Ok(())
    }
}

/// `ctrader.providers.<name>:` — one broker session + its symbol manifest.
/// `<name>` must resolve in `mitch/ids/market-providers.csv`.
/// Secrets come from env, never YAML: `NXR_CTRADER_CLIENT_ID`,
/// `NXR_CTRADER_CLIENT_SECRET`, `NXR_CTRADER_ACCESS_TOKEN` for `openapi`, and
/// `NXR_CTRADER_FIX_PASSWORD` for `fix`, each with an optional `_<NAME>`
/// suffixed override (the app credentials are shared across brokers; the
/// access token and the FIX password are per account).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct CtraderProviderYml {
    /// Inbound transport: `openapi` (Open API WS, needs an approved Spotware
    /// application) or `fix` (FIX 4.4 QUOTE session, credentials self-served
    /// from the platform UI). Defaults to `openapi`.
    #[serde(default)]
    pub transport: String,
    /// FIX gateway host. Not published: it ships with the FIX credentials.
    #[serde(default)]
    pub fix_host: String,
    /// FIX gateway port, likewise credential-supplied.
    #[serde(default)]
    pub fix_port: u16,
    /// TLS on the FIX socket. Defaults to true; only a broker that publishes a
    /// plaintext gateway should ever set it false.
    #[serde(default = "default_true")]
    pub fix_tls: bool,
    /// SenderCompID exactly as the credentials page shows it:
    /// `<environment>.<brokerUID>.<traderLogin>` (e.g. `live.theBroker.12345`).
    /// TargetCompID (CSERVER) and the QUOTE sub-ids are fixed by the protocol.
    #[serde(default)]
    pub fix_sender_comp_id: String,
    /// Canonical "BASE/QUOTE" → broker-side cTrader symbol name (e.g.
    /// "XAU/USD" → "XAUUSD"), or a LIST of spellings when the broker's own
    /// name for an instrument is not settled (`US500-PERP` vs `SP500-PERP`):
    /// the first one the broker actually lists wins and the rest cost nothing.
    /// Symbol IDs are NOT configured: they differ per broker, so they are
    /// resolved at connect via ProtoOASymbolsListReq.
    #[serde(default)]
    pub symbols: BTreeMap<String, BrokerSymbol>,
    /// Endpoint host: `demo.ctraderapi.com` or `live.ctraderapi.com`.
    /// Demo and live are fully separate account systems.
    #[serde(default)]
    pub host: String,
    /// `traderLogin` of the account to authenticate (the login shown in the
    /// cTrader UI). Selects one `ctidTraderAccountId` out of the token grant.
    #[serde(default)]
    pub trader_login: i64,
    /// Base weight prior of this broker; wins over `ctrader.prior_weight`.
    #[serde(default)]
    pub prior_weight: Option<f64>,
}

/// One broker-side symbol name, or the spellings to try for it.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum BrokerSymbol {
    One(String),
    Any(Vec<String>),
}

impl BrokerSymbol {
    /// The spellings, in config order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        match self {
            Self::One(s) => std::slice::from_ref(s),
            Self::Any(v) => v.as_slice(),
        }
        .iter()
        .map(String::as_str)
    }
}

/// `runtime:` block — forwarder + server tuning knobs. All `Option<…>`
/// fields fall back to their per-callsite `DEFAULT_RUNTIME_*` constant when
/// the YAML is silent (so old `config.yml` files keep working).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct RuntimeYml {
    /// Forwarder heartbeat cadence (seconds). Was: hardcoded
    /// `FORWARDER_HEARTBEAT_SECS = 5` in `crypto/src/main.rs:34`.
    #[serde(default)]
    pub forwarder_heartbeat_secs: Option<u64>,
    /// REST `/health` stale-forwarder threshold (seconds). Was: hardcoded
    /// `STALE_SECS = 20` in `core/src/server/rest.rs:786`.
    #[serde(default)]
    pub health_stale_secs: Option<u64>,
    /// Daily-refresh wait offset past UTC midnight (seconds). Was: hardcoded
    /// `REFRESH_OFFSET_SECS = 30` in `core/src/server/mod.rs:232`.
    #[serde(default)]
    pub daily_refresh_offset_secs: Option<u64>,
    /// WS flush cadence (ms). Was: hardcoded `FLUSH_MS = 100` in
    /// `core/src/server/ws.rs:92`.
    #[serde(default)]
    pub ws_flush_ms: Option<u64>,
}

/// Per-callsite runtime defaults. Mirror the prior `const` values so
/// YAML-silent configs preserve audit-frozen behaviour.
pub const DEFAULT_RUNTIME_FORWARDER_HEARTBEAT_SECS: u64 = 5;
pub const DEFAULT_RUNTIME_PROVIDER_STALE_SECS: u64 = 30;
pub const DEFAULT_RUNTIME_FRAME_BUF_MAX: usize = 2 * 1024 * 1024;
pub const DEFAULT_RUNTIME_HEALTH_STALE_SECS: u64 = 20;
pub const DEFAULT_RUNTIME_DAILY_REFRESH_OFFSET_SECS: u64 = 30;
pub const DEFAULT_RUNTIME_WS_FLUSH_MS: u64 = 200;

/// YAML-side mirror of [`crate::synth::pairs::SynthPairSpec`] — owned strings
/// so deserialization works without `'static` lifetime gymnastics.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SynthPairYml {
    pub synth_sym: String,
    pub base_sym: String,
    pub quote_sym: String,
}

/// Source of the default `NXR_CONFIG` fallback path. Determines what
/// the resolver returns when the env var is unset.
///
/// - [`ConfigHint::Runtime`] — long-running cluster services (core sink,
///   crypto forwarders, REST/WS server). Default = `/etc/nxr/config.yml`
///   (matches container layout where the chart mounts the values yml).
/// - [`ConfigHint::Bin`] — offline tools / one-shot binaries
///   (`nxr_calibrate`, `merge_idx`, `mtf_sweep`, …). Default = `./config.yml`
///   (matches dev workflow: `cd nx-rates && cargo run --bin …`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigHint {
    Runtime,
    Bin,
}

impl ConfigHint {
    /// Default path applied when `NXR_CONFIG` is unset.
    pub const fn default_path(self) -> &'static str {
        match self {
            ConfigHint::Runtime => "/etc/nxr/config.yml",
            ConfigHint::Bin => "config.yml",
        }
    }
}

impl PipelineYml {
    /// Every symbol the config declares directly: every relay (oracle and
    /// broker) symbol, uppercased. Does NOT include derived
    /// auto-cross outputs (those come from `build_auto_cross_rules`, whose owner
    /// is the aggregator) nor the `NXR_SYMBOLS` env base list.
    ///
    /// SINGLE SOURCE for "what symbols does this deployment declare". Both
    /// `core`'s `register_config_symbols` (REST/WS resolution + the UDP registry
    /// gate) and `nxr-calibrate`'s roster read it, so the set a ticker must be in
    /// to be *served* can never drift from the set it must be in to be
    /// *calibrated*. That drift is exactly what hid 17 of the 23 DEX pool assets
    /// from calibration: the calibrator keyed its roster off `pair_volumes` (CEX
    /// volume), so Pyth-only stables/metals/FX — which have full tick history and
    /// need no volume for the fit — were never candidates (found 2026-07-25).
    pub fn configured_symbols(&self) -> std::collections::BTreeSet<String> {
        let mut out = std::collections::BTreeSet::new();
        // Oracle and broker symbols count too: this set is what the aggregator
        // admits, so a section missing here is silently dropped as
        // `unknown_ticker` no matter how healthy the forwarder is. The
        // state-only `:PERP` rows are NOT here: `configured_perp_symbols`.
        out.extend(self.relay_manifest(false));
        out
    }

    /// The `<X>:PERP` rows of `oracles.providers.*` / `ctrader.providers.*`:
    /// STATE-ONLY ids, excluded from [`Self::configured_symbols`] and
    /// [`Self::relay_symbols`] for the same reason an `NXR_SYMBOLS` perp entry
    /// is excluded from the served list (`core::main::split_perp_symbols`):
    /// a perp is a parity/derived leg and nothing else, never served, never
    /// published as an asset, never sharded, never an auto-cross leg. It still
    /// has to be ADMITTED at the UDP gate, which is the one thing this set is
    /// for.
    pub fn configured_perp_symbols(&self) -> std::collections::BTreeSet<String> {
        self.relay_manifest(true)
    }

    /// Every symbol declared by a relay forwarder (`oracles` + `ctrader`),
    /// uppercased, split on the one axis every caller splits it on: `perp` =
    /// the state-only `:PERP` rows, `!perp` = everything that is served and
    /// sharded. One iteration behind `configured_symbols`, `relay_symbols` and
    /// `configured_perp_symbols`.
    fn relay_manifest(&self, perp: bool) -> std::collections::BTreeSet<String> {
        self.oracles
            .providers
            .values()
            .flat_map(|p| p.symbols.keys())
            .chain(self.ctrader.providers.values().flat_map(|p| p.symbols.keys()))
            .map(|s| s.to_uppercase())
            .chain(self.onchain.symbols())
            .filter(|s| crate::is_perp_symbol(s) == perp)
            .collect()
    }

    /// Every symbol a RELAY forwarder observes directly: `oracles.providers.*`
    /// (`nxr-oracle`) plus `ctrader.providers.*` (`nxr-ctrader`). This is
    /// `configured_symbols()`, the half that gets a persisted `.idx`.
    ///
    /// Used by the offline tools that must not touch a cross: a cross is a pure
    /// function of its legs, is composed on read, and is gated out of the sink
    /// by `core::aggregator::append_idx_unless_composed`, so backfilling one or
    /// reporting its absent `.idx` as a fault is always wrong. A relay symbol
    /// that is ALSO listed as a cross stays here: observed beats derived, the
    /// same precedence `composed_gate_set` applies.
    pub fn relay_symbols(&self) -> std::collections::BTreeSet<String> {
        // A perp leg gets no `.idx`: see `configured_perp_symbols`.
        self.relay_manifest(false)
    }

    /// Relay provider names (`oracles.providers` ∪ `ctrader.providers` keys,
    /// plus `pyth_app` / `onchain` while those sources publish).
    /// Each must resolve in `mitch/ids/market-providers.csv`, so a per-provider
    /// staging tree (`indexes/<provider>/…`) is named after this key exactly the
    /// way `cexs.exchanges` keys are. Offline re-aggregation needs the union:
    /// keying only off `cexs.exchanges` makes an oracle- or broker-sourced
    /// ticker look sourceless.
    pub fn relay_providers(&self) -> Vec<String> {
        self.oracles
            .providers
            .keys()
            .map(String::as_str)
            .chain(self.ctrader.providers.keys().map(String::as_str))
            .chain(self.onchain.symbols().next().map(|_| "onchain"))
            .chain(self.onchain.has_rate_legs().then_some("onchain_rate"))
            .map(str::to_owned)
            .collect()
    }

    /// Read and parse a pipeline-yaml file from disk. Single source of truth
    /// for the 6+ `serde_yaml::from_str(&fs::read_to_string(p)?)?` callsites
    /// in `series-factory/src/bin/*`. Uses `serde_yml` (the maintained fork);
    /// schema is forward-compatible with serde_yaml-emitted files because
    /// only the `Deserialize` derives are exercised.
    pub fn load(path: &std::path::Path) -> anyhow::Result<Self> {
        use anyhow::Context;
        let s = std::fs::read_to_string(path)
            .with_context(|| format!("read pipeline yaml {}", path.display()))?;
        let parsed = serde_yml::from_str::<Self>(&s)
            .with_context(|| format!("parse pipeline yaml {}", path.display()))?;
        // `cexs.assets` IS the crypto universe: a token there that an equity or
        // commodity row also holds must be pinned CR, or it stores under that id.
        let clashes = crate::resolve::unpinned_clashes(
            mitch::common::AssetClass::CR,
            parsed.cexs.assets.iter().map(String::as_str),
        );
        anyhow::ensure!(
            clashes.is_empty(),
            "cexs.assets {clashes:?} resolve outside CR: add them to sdk/rust/data/class-pins.csv"
        );
        parsed.oracles.z_gate.validate()?;
        if let Some(c) = &parsed.cexs.pegged_carry {
            c.validate()?;
        }
        if let Some(g) = &parsed.ctrader.basis_gate {
            g.validate(&parsed.ctrader.providers)?;
        }
        parsed.ctrader.validate_priors()?;
        if parsed
            .signed_quotes
            .as_ref()
            .is_some_and(SignedQuotesYml::has_stale_sigma_alias)
        {
            tracing::warn!(
                config = %path.display(),
                "signed_quotes carries BOTH sigma_windows_min and the DEPRECATED \
                 sigma_lookback_bars: sigma_windows_min wins and the stale key is \
                 ignored — delete sigma_lookback_bars from this file"
            );
        }
        if let Some(sq) = parsed.signed_quotes.as_ref() {
            // The role decides retention, the sweep and the history proxy. A
            // value serde cannot name already failed the parse above; a URL it
            // cannot route fails here, at load, not on the first old request.
            if let Some(url) = sq.history_upstream() {
                anyhow::ensure!(
                    url.starts_with("http://") || url.starts_with("https://"),
                    "signed_quotes.history_url must be an http(s) base URL, got {url:?}"
                );
            }
            if sq.has_role_alias_conflict() {
                tracing::warn!(
                    config = %path.display(),
                    role = sq.node_role().as_str(),
                    "signed_quotes sets role: full beside sign_only: true — role WINS, so \
                     the retention sweep is DISARMED and disk grows unbounded; delete \
                     sign_only from this file"
                );
            }
        }
        Ok(parsed)
    }

    /// Resolve the canonical NXR config path: env `NXR_CONFIG` if set,
    /// else `hint.default_path()`. Single SDK home for the 8+ ad-hoc
    /// `std::env::var("NXR_CONFIG").unwrap_or_else(...)` callsites in
    /// `crypto/`, `core/`, and `series-factory/bin/*`.
    pub fn resolve_path(hint: ConfigHint) -> std::path::PathBuf {
        std::env::var("NXR_CONFIG")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::path::PathBuf::from(hint.default_path()))
    }

    /// Load using the canonical NXR_CONFIG resolution policy. Phase 59.R3.L1.
    pub fn load_default(hint: ConfigHint) -> anyhow::Result<Self> {
        Self::load(&Self::resolve_path(hint))
    }

    /// `--check-config` (any position): load the config exactly as boot does
    /// (parse + validators + storage policy), print `CHECK_CONFIG_OK` or
    /// `CHECK_CONFIG_FAIL <err>` and exit 0 / 78. Call first thing in `main`;
    /// no-op without the flag. Used by ops `scripts/check-nxr-config.sh` to
    /// vet a candidate ConfigMap against every deployed image before apply.
    pub fn check_config_and_exit_if_requested(hint: ConfigHint) {
        if !std::env::args().any(|a| a == "--check-config") {
            return;
        }
        let r = Self::load_default(hint).and_then(|pl| crate::shard::init_storage_policy(&pl));
        match r {
            Ok(()) => {
                println!("CHECK_CONFIG_OK");
                std::process::exit(0);
            }
            Err(e) => {
                println!("CHECK_CONFIG_FAIL {e:#}");
                std::process::exit(78);
            }
        }
    }
}

/// `cexs.exchanges.<name>:` per-exchange metadata. New fields are wholly
/// optional so legacy configs (`mitch_id` + `weight` + `cmc_slug` only) keep
/// parsing. WS / REST URLs were hardcoded in
/// `crypto/src/exchange/*.rs` until phase 59.R2C.4; once moved to YAML
/// the per-handler struct factory reads them at startup.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ExchangeYml {
    #[serde(default)]
    pub mitch_id: Option<u16>,
    #[serde(default)]
    pub cmc_slug: Option<String>,
    #[serde(default)]
    pub weight: Option<f64>,
    /// WebSocket endpoint (audit-frozen URL — preserved from prior hardcode).
    #[serde(default)]
    pub ws_url: Option<String>,
    /// REST markets / exchangeInfo endpoint (audit-frozen).
    #[serde(default)]
    pub rest_url: Option<String>,
    /// Public 24 h ticker endpoints for the weights venue-volume source, in the order the
    /// venue's parser expects (kraken: AssetPairs then Ticker). Empty = the built-in default.
    #[serde(default)]
    pub ticker_24h_urls: Vec<String>,
    /// Per-exchange quote-asset suffix list used by `normalize_symbol`
    /// (suffix-split mode). Was hardcoded in 13 adapters
    /// (`crypto/src/exchange/{binance,bybit,bitget,...}.rs::quote_suffixes`).
    /// Empty ⇒ fall back to `nxr_sdk::resolve::DEFAULT_QUOTE_SUFFIXES`.
    /// Phase 59.R3.H1 (2026-05-30).
    #[serde(default)]
    pub quote_suffixes: Vec<String>,
    /// Extra quotes that SPLIT a listing symbol (`XRPUSD1` is `XRP/USD1`, not an
    /// unsplittable native) but admit it only via the survey tier: the static
    /// tier's "base/USD is static" rule never applies to these quotes.
    #[serde(default)]
    pub survey_quote_suffixes: Vec<String>,
    /// Fallback ticker list used by `parse_markets_response` when REST returns
    /// a malformed / geo-blocked response. Was hardcoded in
    /// `crypto/src/exchange/{bullish,bitunix,weex}.rs` (phase 59.R3.C2.O2,
    /// 2026-05-30). Empty ⇒ adapter receives an empty market list (failing
    /// loudly is preferable to silently shipping a stale audit-frozen set).
    #[serde(default)]
    pub fallback_markets: Vec<String>,
    /// Per-exchange symbol-alias map for `normalize_symbol` / `format_symbol`.
    /// Keyed by the exchange-native code → canonical NXR code (e.g. Kraken
    /// `XBT → BTC`, Bitfinex `UST → USDT`). `format_symbol` walks the same
    /// map in reverse. Was hardcoded `.replace("XBT","BTC")` and
    /// `("UST","USDT")` literal arrays in `kraken.rs` / `bitfinex.rs`
    /// (phase 59.R3.C2.O3, 2026-05-30). Wins over the top-level
    /// `cexs.aliases`, which applies to every venue (weights survey and the
    /// forwarder's codec alike).
    #[serde(default)]
    pub aliases: BTreeMap<String, String>,
    /// Historical-archive URL template(s) used by `series-factory` sources.
    /// Was hardcoded in `series-factory/src/sources/{binance,bybit}.rs` and
    /// `series-factory/src/bin/fetch_crypto_history.rs` (phase 59.R3.C2.O4,
    /// 2026-05-30). `None` ⇒ fall back to the per-source `DEFAULT_ARCHIVE_URL_*`
    /// const.
    #[serde(default)]
    pub archive_url_template: Option<ArchiveUrlTemplate>,
    /// Canonical "BASE/QUOTE" pairs to drop from this exchange's resolved
    /// symbol list even when present in both `NXR_SYMBOLS` and the
    /// exchange's own live markets response. For cross-exchange ticker
    /// collisions: a short/generic base symbol (e.g. "U") can denote two
    /// completely unrelated assets on different exchanges (confirmed
    /// 2026-07-12: Bybit's & XT.com's "U" is an unrelated ~$0.0003 token,
    /// not United Stables the ~$1 stablecoin every other connected exchange
    /// lists under the same ticker) - mixing them into one VWAP composite
    /// silently corrupts the aggregate. Checked in `client.rs::get_symbols`
    /// after the existing supported-set intersection.
    #[serde(default)]
    pub exclude_symbols: Vec<String>,
    /// Canonical "BASE/QUOTE" pairs `nxr-weights` keeps on this venue whatever
    /// their 24h volume or rank: a deep book that trades little (kraken AUSD/USD).
    #[serde(default)]
    pub include_symbols: Vec<String>,
    /// Per-provider inbound-silence watchdog threshold, seconds. Applied
    /// PER SUBSCRIBED SYMBOL: a pair whose ticker has been silent this long,
    /// while the session keeps streaming other pairs, has lost its subscription
    /// venue-side and is silently shipping stale marks rather than showing an
    /// outage (kraken, documented 2026-07-22 in
    /// `ops/k0s/services/nxr-config-configmap.yaml:1278-1284`, then again
    /// 2026-07-25: three stablecoin legs frozen at the subscribe instant for
    /// 10.7 h with zero log lines). Enforced in
    /// `crypto/src/client.rs::connect_and_process`: some symbols dark ⇒
    /// unsubscribe+resubscribe those pairs only; all dark ⇒ reconnect with
    /// backoff. `None` ⇒ `nxr_crypto::exchange::DEFAULT_STALE_TIMEOUT_MS`, `0`
    /// disables. Raise for genuinely low-volume venues whose top-of-book can
    /// legitimately sit unchanged for minutes; never set below the venue's own
    /// `heartbeat_interval_ms`, or the watchdog will thrash.
    #[serde(default)]
    pub stale_timeout_s: Option<u64>,
    /// Send throttle for a venue that streams every best-bid/offer change
    /// (`crypto/src/client.rs`): a changed quote whose mid moved less than
    /// `min_move_bps` from the last SENT mid is not forwarded while the last send is
    /// younger than `min_send_interval_ms`, and size-only re-affirms keep that spacing.
    /// Both absent (the default) = no throttle. Set both or neither.
    #[serde(default)]
    pub min_send_interval_ms: Option<u64>,
    #[serde(default)]
    pub min_move_bps: Option<f64>,
    /// Hard ceiling on how many markets this venue may be subscribed to at once.
    /// Bounds the weights-driven subscription set (`crypto/src/markets.rs`),
    /// which grows with whatever `nxr-weights` last observed and is therefore
    /// not bounded by anything in this repo. WS gateways cap subscriptions per
    /// connection, so an unbounded set is a silent venue, not a rich one.
    /// `None` ⇒ `nxr_crypto::exchange::DEFAULT_MAX_SUBSCRIPTIONS`.
    #[serde(default)]
    pub max_subscriptions: Option<usize>,
}

/// Per-exchange historical-archive URL prefixes. Each field is the URL stem
/// up to (and including) the trailing `/`; the adapter appends
/// `{filename}` (already `format!`-built with sym/date) to compose the full
/// download URL. `None` fields fall back to the per-source default const.
///
/// `monthly` / `daily` are used by the bulk-fetch adapters
/// (`sources/{binance,bybit}.rs`); `probe` is used by `fetch_crypto_history`
/// to HEAD-probe coverage (bybit's probe path differs from its bulk path).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ArchiveUrlTemplate {
    /// Monthly archive URL prefix. Interpolates `{sym}` for the symbol token.
    /// Example: `https://data.binance.vision/data/spot/monthly/aggTrades/{sym}/`.
    #[serde(default)]
    pub monthly: Option<String>,
    /// Daily archive URL prefix. Interpolates `{sym}`.
    #[serde(default)]
    pub daily: Option<String>,
    /// Probe URL template — used by `fetch_crypto_history` coverage probe.
    /// Interpolates `{sym}`, `{y}`, `{m}` (zero-padded year/month).
    #[serde(default)]
    pub probe: Option<String>,
}

/// `network:` block — UDP + listener cfg. Today these knobs are env-driven via
/// `NxrConfig::from_env()`; the schema is here so `PipelineYml::load` accepts a
/// YAML that documents the values. Reading them at runtime stays env-first
/// (operator policy: per-pod override without YAML re-render).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct NetworkYml {
    #[serde(default)]
    pub listen_port: Option<u16>,
    #[serde(default)]
    pub aggregation_interval_ms: Option<u64>,
    /// See `NxrConfig::signing_interval_ms`.
    #[serde(default)]
    pub signing_interval_ms: Option<u64>,
    #[serde(default)]
    pub stale_threshold_ms: Option<u64>,
    #[serde(default)]
    pub heartbeat_interval_ms: Option<u64>,
    #[serde(default)]
    pub server_host: Option<String>,
    #[serde(default)]
    pub server_port: Option<u16>,
    #[serde(default)]
    pub multicast_addr_a: Option<String>,
    #[serde(default)]
    pub multicast_port_a: Option<u16>,
    #[serde(default)]
    pub multicast_addr_b: Option<String>,
    #[serde(default)]
    pub multicast_port_b: Option<u16>,
    /// Bar feeds — distinct multicast legs for s10 / renko / synth flavors.
    /// Was: `core::bars_s10::MCAST_S10_*` + `core::bars_renko::MCAST_RENKO_*`
    /// (phase 59.R2C.6).
    #[serde(default)]
    pub bars: BarsMcastYml,
    /// Authenticated forwarder -> aggregator ingress. When `signed_quotes` is
    /// configured this block is mandatory and raw MITCH UDP is refused.
    #[serde(default)]
    pub udp_auth: Option<UdpAuthYml>,
}

/// Versioned HMAC envelope policy for the private UDP ingest leg. Key bytes
/// are read from the named environment variables and never stored in YAML.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct UdpAuthYml {
    pub max_age_ms: u64,
    pub max_future_ms: u64,
    /// Sliding replay window (1..=1024 sequence numbers). MUST exceed
    /// `max_age_ms` x peak frame rate, else a duplicate that is still fresh
    /// enough to pass the staleness gate has already fallen out of the window.
    pub replay_window: u16,
    pub keys: Vec<UdpAuthKeyYml>,
    /// Unauthenticated-frame disposition. Defaults to `strict` so an operator
    /// can never silently weaken ingest by omitting the field.
    #[serde(default)]
    pub mode: UdpAuthMode,
    /// One-shot staleness grace, in ms, for the backlog the ingest socket queues
    /// across the core's own boot (the socket is bound before the boot gates, so
    /// a restart leaves frames in `SO_RCVBUF` that are legitimately older than
    /// the drain instant). Without it, sealing forwarders would have every
    /// drained frame rejected as `stale`.
    ///
    /// Defaults to 0 = mechanism off, so it can never be enabled by omission.
    /// **Bounded by the replay bitmap** and asserted at boot — see
    /// `udp_auth::max_drain_grace_ms`. It does NOT weaken anti-replay: the
    /// bitmap, not the freshness bound, is the control. Raise `replay_window` in
    /// the SAME change if you raise this.
    #[serde(default)]
    pub drain_grace_ms: u64,
}

/// How the aggregator treats a datagram that carries NO `NXR1` envelope.
///
/// This knob exists ONLY to make the forwarder cutover zero-downtime. Core and
/// the forwarders cannot switch atomically: enabling auth on core first would
/// reject every raw frame in flight, and sealing forwarders first would have
/// core decode the 26 B header as MITCH. `Permissive` bridges that window.
///
/// It NEVER weakens the sealed path: a datagram beginning with `NXR1` is fully
/// verified (tag, freshness, replay, provider authority) in BOTH modes, and a
/// bad tag is rejected rather than retried as legacy. The only difference is
/// whether an envelope-less frame is admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum UdpAuthMode {
    /// Envelope-less datagrams are REJECTED. The real invariant; the only mode
    /// permitted once `signed_quotes` is armed.
    #[default]
    Strict,
    /// Envelope-less datagrams are accepted as legacy raw MITCH. TRANSITIONAL
    /// ONLY -- ingest is spoofable exactly as it was before udp_auth existed.
    Permissive,
}

/// One independently rotatable forwarder credential and its exact MITCH
/// provider authority. Provider 0 must be listed to authorize heartbeats.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct UdpAuthKeyYml {
    pub key_id: u16,
    pub key_env: String,
    pub allowed_provider_ids: Vec<u16>,
}

/// `network.bars:` — per-feed multicast addr+port. Empty fields fall back to
/// the audit-frozen const values to keep deploy stable when YAML is silent.
/// 2026-06-01: synth shares the same leg as native (operator: "s10_synth and
/// s10 are the same object") — only 2 legs total now (s10, renko).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct BarsMcastYml {
    #[serde(default)]
    pub s10_addr: Option<String>,
    #[serde(default)]
    pub s10_port: Option<u16>,
    #[serde(default)]
    pub renko_addr: Option<String>,
    #[serde(default)]
    pub renko_port: Option<u16>,
}

/// `server:` block — REST/WS layer cfg. Phase 59.R2C.5 moved
/// `core::server::security` defaults here.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ServerYml {
    /// Default CORS origins applied when `NXR_CORS_ORIGINS` is unset. Was:
    /// `core::server::security::DEFAULT_CORS_ORIGINS`.
    #[serde(default)]
    pub cors_origins: Vec<String>,
    /// Per-IP token-bucket + global concurrency caps. Was:
    /// `core::server::security::{DEFAULT_MAX_CONCURRENCY, DEFAULT_RL_BURST,
    /// DEFAULT_RL_PER_SEC}`.
    #[serde(default)]
    pub rate_limits: RateLimitsYml,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct RateLimitsYml {
    #[serde(default)]
    pub max_concurrency: Option<usize>,
    #[serde(default)]
    pub burst: Option<u32>,
    #[serde(default)]
    pub per_sec: Option<u64>,
}

/// `cexs:` block — exchange + asset metadata + classification lists.
///
/// CANONICAL HOME for soft / changeable asset lists. All previously
/// hardcoded `const` arrays in `core/`, `weights/`, `series-factory/bin/*`
/// now read from these fields (operator mandate 2026-05-29: NO hardcoded
/// vars; consolidated config). Empty `Vec` = falls back to sdk default
/// when the callsite needs one.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct CexsYml {
    /// PERP-CONFIRMED ADMISSION (default OFF). When on, an ingest frame the
    /// peer-median veto dropped is ADMITTED to the price if its return since the
    /// venue's last accepted mid agrees in sign with the perp-lead move and is
    /// within K*sigma of it. Off = every such frame stays rejected.
    #[serde(default)]
    pub perp_confirmed_admit: bool,
    /// Min 24h USD volume for a volatile asset to be eligible (weights scraper).
    /// Was: `weights::config::default_min_volatile`.
    #[serde(default)]
    pub min_volume_volatile_usd: Option<f64>,
    /// Min 24h USD volume for a stablecoin to be eligible (weights scraper).
    /// Stablecoin lower bar is intentional (most stable liquidity is on-chain).
    /// Was: `weights::config::default_min_stable`.
    #[serde(default)]
    pub min_volume_stable_usd: Option<f64>,
    /// Min 24h USD volume threshold used by `core::weights` injection-rule
    /// builder (`load_file`) to decide whether to emit a synth injection for
    /// a stablecoin-quoted or USD-quoted pair. Was: hardcoded `100_000.0`
    /// literal at `core/src/weights.rs:190,211` (phase 59.R3.C2.O1,
    /// 2026-05-30). Distinct from the scraper's eligibility threshold above.
    /// `None` ⇒ falls back to [`DEFAULT_MIN_VOLUME_INJECTION_USD`].
    #[serde(default)]
    pub min_volume_injection_usd: Option<f64>,
    /// Weights scraper poll cadence (minutes). Was:
    /// `weights::config::default_scrape_interval`.
    #[serde(default)]
    pub scrape_interval_minutes: Option<u64>,
    /// Max wait (s) for the shared `<NXR_DATA_CONFIG>/weights-fetch.lock` that
    /// serializes every `nxr-weights` run's CMC scrape. `None` => 900.
    #[serde(default)]
    pub weights_lock_wait_secs: Option<u64>,
    /// Path to the rendered weights file consumed by the NXR collector.
    /// Was: `weights::config::default_weights_path`.
    #[serde(default)]
    pub weights_path: Option<String>,
    /// Ticker alias map: non-standard → canonical (e.g. `XBT → BTC`). Was:
    /// `weights::config::Cexs::aliases`.
    #[serde(default)]
    pub aliases: BTreeMap<String, String>,
    /// USD-pegged subset of `assets`: a PRICE property, not universe membership.
    /// Selects the tight ingest band plus absolute peg anchor, the peg-tight
    /// signed-quote ci ceiling, and it is the only thing that makes
    /// `signed_quotes.single_source` legal on a feed.
    #[serde(default)]
    pub pegged: Vec<String>,
    /// Frameless carry windows of a quiet pegged book on a live shard socket
    /// (`nxr-crypto`; core decays the carried leg over `multi_ms`). Absent =
    /// the 5 s short carry everywhere.
    #[serde(default)]
    pub pegged_carry: Option<PeggedCarryYml>,
    /// Per-venue early-flush window of `nxr-crypto` (ms): a changed or re-affirmed ticker is
    /// sent within it, at most one flush per window per venue. Required by the forwarder (boot and
    /// `--check-config` refuse without it, see `coalesce_ms_checked`; core and the other
    /// binaries never read it), 0 < coalesce_ms <= `network.aggregation_interval_ms`. Older images ignore the key (`CexsYml` does not deny
    /// unknown fields).
    #[serde(default)]
    pub coalesce_ms: Option<u64>,
    /// Re-affirm grid of a proven-live flat book (ms), read by BOTH the forwarder and core:
    /// the forwarder re-sends its last quote when the wall clock enters a later `reaffirm_ms`
    /// cell, so forwarders on different nodes accept the SAME venue message and stamp it with
    /// that message's own time. A quiet leg's `sourceTs` then advances on a fleet-wide grid
    /// instead of a per-forwarder timer, which is what the co-sign gate compares.
    /// `network.aggregation_interval_ms ..= DEFAULT_REAFFIRM_MS`; absent = the default
    /// (`reaffirm_ms_checked`, called at boot and by `--check-config` of both binaries).
    #[serde(default)]
    pub reaffirm_ms: Option<u64>,
    /// Tokens pegged to a NON-USD fiat, as `TOKEN: ISO4217`. Deliberately NOT
    /// part of `pegged`, which means USD-pegged specifically and carries an
    /// absolute $1 anchor: EURC trades ~1.14, and its 2026-08-02 membership in
    /// `pegged` rejected every quote for 56.6 h on the ingest peg band.
    ///
    /// What it IS for: a token whose MITCH wire class is `CR` but whose price
    /// process is a fiat cross. `EURC-USDC` decodes CR/CR, so the wire class
    /// alone hands a EUR/USD pair Bitcoin's volatility prior — measured on the
    /// BTR oracle 2026-09-01, EURC read sigmaPbps 4000. A leg carried here is
    /// pegged to SOMETHING, which with a USD-pegged other leg makes the PAIR an
    /// FX cross (`vol_estimator::PegClass::CrossFiat`).
    ///
    /// Only tokens are needed: a genuine fiat leg (`EUR`, `CAD`) already
    /// decodes `AssetClass::FX` and is its own peg currency, so it needs no
    /// entry. Values are compared case-insensitively.
    #[serde(default)]
    pub fiat_pegged: BTreeMap<String, String>,
    /// USD fiat quote aliases recognized by the synth-injection builder as
    /// the "raw USD" leg (distinct from on-chain stables). Was: hardcoded
    /// `"USD"` literal at `core/src/weights.rs:226` (phase 59.R3.C5.A3,
    /// 2026-05-30). When the quote is one of these, the builder emits a
    /// `target × bridge_stable/USD` (inverted) injection rule.
    /// Defaults to `["USD"]` if YAML key is absent.
    #[serde(default)]
    pub usd_aliases: Vec<String>,
    /// Major-cap crypto asset symbols (base side). Was:
    /// `series_factory/{nxr_calibrate,renko_trailing,mtf_sweep}::CRYPTO_MAJORS`.
    #[serde(default)]
    pub crypto_majors: Vec<String>,
    /// FX major currency symbols. Was: `series_factory::nxr_calibrate::FX_MAJORS`.
    #[serde(default)]
    pub fx_majors: Vec<String>,
    /// Metal-backed tokens (XAUT, PAXG): wire class CR, but they price like
    /// the metal. Selects the FX/metal price kernel (`tdwap::Kernel`), not the
    /// crypto one. Empty = `asset_class::DEFAULT_METAL_BACKED`.
    #[serde(default)]
    pub metal_backed: Vec<String>,
    /// All scrape-able assets (input list for the weights scraper).
    #[serde(default)]
    pub assets: Vec<String>,
    /// Per-exchange metadata. Keyed by lowercase exchange name (e.g. `binance`).
    /// Mitch IDs canonical here (phase 59.R2C.3 dropped the Rust mirror).
    /// URLs canonical here (phase 59.R2C.4 dropped the per-handler hardcode).
    #[serde(default)]
    pub exchanges: BTreeMap<String, ExchangeYml>,
    /// Volume scraper config — URLs + intervals. Was: `weights::scraper::CMC_PAIRS_URL`.
    #[serde(default)]
    pub scraper: ScraperYml,
    /// Per-asset market ranking + storage denomination
    /// (`docs/internal/storage-quote.md`).
    #[serde(default)]
    pub storage: StorageYml,
    /// The one cap on a live leg's final share (`tdwap::Concentration`).
    #[serde(default)]
    pub concentration: crate::tdwap::Concentration,
    /// Info score (spec 1215): per-seat blend in core, venues scope in the writer.
    /// Absent (older ConfigMap) = blend 0, 7-venue scope on the writer side only.
    #[serde(default)]
    pub info: InfoYml,
    /// Writer venue scope (CMC slugs, spec D9): only these carry weight in the survey.
    /// Absent = the full `exchanges` set (today). Writer-only; core never reads it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub weights_venues: Vec<String>,
}

/// `cexs.info`: Hayashi-Yoshida lead/lag information score settings (spec D8).
/// `blend` is per-seat via `NXR_INFO_BLEND` at deploy; the file carries scores
/// only, so one survey cannot flip every seat at once.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct InfoYml {
    /// Core consumer blend: 0 = volume weights (today), 1 = full `q^blend`.
    #[serde(default)]
    pub blend: f64,
    /// Estimator map name (`odds` only; validated at weights boot).
    #[serde(default = "info_map_default")]
    pub map: String,
    /// Producer block size, minutes.
    #[serde(default = "info_block_default")]
    pub block_min: u64,
    /// Producer ring length, blocks (24 h).
    #[serde(default = "info_ring_default")]
    pub ring_blocks: u64,
}
fn info_map_default() -> String { "odds".to_string() }
fn info_block_default() -> u64 { 20 }
fn info_ring_default() -> u64 { 72 }
impl Default for InfoYml {
    fn default() -> Self {
        Self { blend: 0.0, map: info_map_default(), block_min: info_block_default(), ring_blocks: info_ring_default() }
    }
}

/// Flat-book re-affirm cadence (ms) the forwarders ran before the `cexs.reaffirm_ms` key existed:
/// the largest a grid may be, since a slower one is never better than the timer it replaces.
pub const DEFAULT_REAFFIRM_MS: u64 = 500;

impl CexsYml {
    /// `coalesce_ms` for the forwarder: required, `1..=agg` (the floor timer it undercuts).
    /// Called by `nxr-crypto` boot AND its `--check-config`, so a ConfigMap without the key
    /// fails the pre-apply check for the new image. Other binaries never call it.
    pub fn coalesce_ms_checked(&self, agg: u64) -> anyhow::Result<u64> {
        match self.coalesce_ms {
            Some(ms) if (1..=agg).contains(&ms) => Ok(ms),
            other => anyhow::bail!("cexs.coalesce_ms {other:?} missing or outside 1..={agg} (network.aggregation_interval_ms)"),
        }
    }

    /// `reaffirm_ms` grid of the forwarder AND of core's frame stamp: absent = the default.
    /// Below `agg` the forwarder cannot resolve a cell (its flush window is `<= agg`), and above
    /// [`DEFAULT_REAFFIRM_MS`] the grid is worse than the per-forwarder timer it replaces.
    pub fn reaffirm_ms_checked(&self, agg: u64) -> anyhow::Result<u64> {
        let ceiling = DEFAULT_REAFFIRM_MS.max(agg);
        match self.reaffirm_ms {
            None => Ok(ceiling),
            Some(ms) if (agg..=ceiling).contains(&ms) => Ok(ms),
            other => anyhow::bail!(
                "cexs.reaffirm_ms {other:?} outside {agg}..={ceiling} (network.aggregation_interval_ms .. DEFAULT_REAFFIRM_MS)"
            ),
        }
    }
}

/// `cexs.storage:` block: per-asset market ranking and the published
/// storage denomination. Genuinely YAML-sourced: no env indirection, no Rust
/// literal that outranks the file (the mistake the retired env-only weight
/// caps made).
///
/// Serde ignores unknown keys, so a ConfigMap still carrying the retired
/// `pivot:` key falls back to defaults rather than failing: roll the ConfigMap
/// with the image that reads `storage:`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct StorageYml {
    /// Markets aggregated per asset (top-N by volume).
    #[serde(default)]
    pub max_markets_per_asset: Option<usize>,
    /// Trust floor per market, either side.
    #[serde(default)]
    pub min_market_volume_usd: Option<f64>,
    /// PUBLISHED denomination for every CR asset: it decides the ticker_id, and
    /// therefore the `.idx`/`.s10` directory name, so it is fixed for the
    /// process. Every market of an asset is converted straight into it.
    /// Absent = `USD`.
    pub storage_quote: Option<String>,
    /// Per-asset stored quote, keyed by base asset symbol: a home-currency
    /// instrument (`GER40: EUR`). With `storage_quote` this is the whole storage
    /// policy; every other pair is inferred on read (`nxr_sdk::shard`).
    #[serde(default)]
    pub storage_quote_overrides: std::collections::BTreeMap<String, String>,
    /// PARITY LEGS, keyed by base asset: another instrument's price joins the
    /// asset's storage vector at 1:1, converted over its own bridge at epoch -1
    /// like any market and held to the same `w_max(n)` cap. `XAUT: [XAU/USD]`
    /// blends spot gold into the token's mark; `QQQ: [NDX/USD]`
    /// carries the index, rebased (`multiplier`), into an RTH-only equity. A closed
    /// market goes stale and drops out by the ordinary freshness gate. The
    /// asset's published id is unchanged: a leg is an input, never an output.
    #[serde(default)]
    pub parity_legs: BTreeMap<String, Vec<ParityLegYml>>,
    /// SECONDARY-source switch for `role: reference` parity legs. OFF (default):
    /// such rows are not resolved at all.
    #[serde(default)]
    pub perp_reference: PerpReferenceYml,
    /// GENERIC perp legs: virtual parity rows derived from the weights file's `perp_markets`
    /// for every volatile asset with an eligible perp. Absent = off.
    #[serde(default)]
    pub perp_legs: PerpLegsYml,
    /// Non-pegged assets that publish a mark only with >= 1 own (volume-mapped)
    /// leg, as a pegged asset with a parity row does: Pyth alone is no price.
    #[serde(default)]
    pub no_fallback: Vec<String>,
    /// Serve a pegged non-USD cross (USDT/USDC) composed from its two stored USD legs instead of its own
    /// venue book (which freezes on the venue tick lattice). Absent = on; `false` restores the book.
    /// Boot-frozen: read [`Self::compose_pegged_crosses`].
    #[serde(default)]
    pub compose_pegged_crosses: Option<bool>,
    /// Weight multiplier on a tokenised WRAPPER book (an EQ asset's surveyed
    /// markets), on top of its survey weight. The ladder for an ETF is cash
    /// relay (1.0) > index-derived leg (`ParityLegYml::weight`) > perp-derived
    /// ~ wrapper: the cash book tracks spot best, the index CFD next, and a
    /// wrapper carries a premium and twice the tracking noise (measured
    /// 2026-09-23: QQQ wrapper basis sd 1.1 bp vs 0.7 for the index leg,
    /// SPY 3.3 vs 1.3, wrapper premium +7 bp on SPY).
    #[serde(default)]
    pub wrapper_weight: Option<f64>,
    /// Band of a tokenised WRAPPER book (an EQ asset's surveyed markets) in
    /// the deviation guard, in bp. Absent = the class band. A wrapper is a
    /// claim on the same underlying, so its honest premium is small and a wide
    /// one is a broken claim, not a market.
    #[serde(default)]
    pub wrapper_max_dev_bps: Option<f64>,
    /// Per base asset class (`EQ`): how far, in bp, a mark with no fresh
    /// external reference (relay book or derived leg) may drift from the last
    /// mark that had one. Past it the id stops publishing and goes stale
    /// instead of following wrapper books alone. Absent class = no bound.
    #[serde(default)]
    pub unanchored_drift_bps: BTreeMap<String, f64>,
    /// Pegged mark guard: a move past this many bp from the published mid is
    /// held (wire confidence widened over the gap, sourceTs frozen) until it is
    /// confirmed; inside it the mid is EMA-smoothed. Absent = 4. > 0.
    #[serde(default)]
    pub peg_confirm_bps: Option<f64>,
    /// A held pegged move publishes once every sample for this many ms sat past
    /// the band on one side, at the smallest such level. Absent = 1500. >= 0.
    #[serde(default)]
    pub peg_confirm_ms: Option<f64>,
    /// Hard bound: raw publishes this many ms after the mark first left the
    /// band, whatever the path. Absent = 3000. >= `peg_confirm_ms`.
    #[serde(default)]
    pub peg_confirm_max_ms: Option<f64>,
    /// Weight of a venue's NON-deepest admissible markets in its single leg:
    /// leg weight = deepest + g * sum(others), price = weight-averaged over the
    /// folded markets. Absent or 0 = one market per venue (the deepest), output
    /// unchanged. In [0, 1].
    ///
    /// Exposure: a sibling adds at most `g x` its own weight, and the TOTAL
    /// sibling weight of a venue is capped at the deepest market's weight, so a
    /// leg is at most 2x today's whatever the sibling count. Weight is 24 h
    /// volume, not depth: wash or promo volume on a sibling (zero-fee USD1/USDC
    /// pairs) buys weight, bounded by that cap and the venue-level `w_max(n_eff)`.
    /// Tune g from the shadow soak, not from volume alone.
    #[serde(default)]
    pub multi_market_g: Option<f64>,
    /// Per base asset override of `multi_market_g`.
    #[serde(default)]
    pub multi_market_g_by_asset: BTreeMap<String, f64>,
    /// Quote assets whose markets may fold into a venue's leg. Absent = USDT,
    /// USDC, USD1, FDUSD. Unknown names warn at boot; a non-stablecoin quote
    /// (BTC, ETH, ...) is refused unless `multi_market_allow_nonstable`.
    #[serde(default)]
    pub multi_market_quotes: Option<Vec<String>>,
    /// A sibling whose mid differs from the venue's deepest market's by more
    /// than this many bp is not folded (a thin off-market or stale book must not
    /// pull the leg). Absent = 25.
    #[serde(default)]
    pub multi_market_max_div_bps: Option<f64>,
    /// Allow non-stablecoin quotes in `multi_market_quotes` (bridge noise: the
    /// counter/USD leg is itself a composite). Absent = false.
    #[serde(default)]
    pub multi_market_allow_nonstable: Option<bool>,
    /// A sibling folds only when its weight is at least this fraction of the
    /// venue's deepest market. Absent = 0.1.
    #[serde(default)]
    pub multi_market_min_ratio: Option<f64>,
    /// Leg-age cap on the storage mark. Default `off`. `shadow` composes the capped mark beside the live
    /// one and records the delta only (no live or wire change); `on` weights stale legs 0 in the live mark.
    /// Every cosign seat must run the same `on` value (roll all seats in one config push).
    #[serde(default)]
    pub leg_age_cap: LegAgeCapYml,
}

/// `storage.leg_age_cap` mode. `shadow` is the evidence step before `on`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LegAgeCapMode {
    #[default]
    Off,
    Shadow,
    On,
}

/// `storage.leg_age_cap`: the per-asset-class leg age cap. Inert unless `mode` is `shadow` or `on` and a max age resolves.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LegAgeCapYml {
    /// `off` (default) = the pre-cap mark, byte for byte. `shadow` = record only. `on` = drop stale legs.
    #[serde(default)]
    pub mode: LegAgeCapMode,
    /// Default max leg age in whole ms for assets without an override. Integers only: YAML `1.5`,
    /// negatives and NaN fail at parse. Zero is rejected by [`LegAgeCapYml::validate`].
    #[serde(default)]
    pub max_age_ms: Option<u32>,
    /// Per base-asset max age in whole ms (e.g. `BTC: 300`, `ETH: 300` for the hot lanes).
    #[serde(default)]
    pub max_age_ms_by_asset: BTreeMap<String, u32>,
    /// Stale legs are only dropped while at least this many legs stay fresh. Absent = 3.
    #[serde(default)]
    pub min_sources: Option<usize>,
    /// Shadow only: |capped - live| above this (bps) counts as a cosign cliff crossing. Absent = 2.
    /// Set it to the asset's signed `cosign_tolerance_bps`.
    #[serde(default)]
    pub shadow_tolerance_bps: Option<f64>,
}

/// `signed_quotes.cosign_jump_accept`: a proposer price ahead of this seat's own mark in the direction the
/// seat already sees the market moving may exceed `cosign_tolerance_bps` by up to the move the seat has
/// observed over `window_ms` (capped at `cap_bps`). Against the move, the tolerance is unchanged.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CosignJumpAcceptYml {
    /// Default false: the gate is unchanged.
    #[serde(default)]
    pub enabled: bool,
    /// Look-back window in ms for the seat's own move, the σ-widening input. Absent = 10000. The price allowance
    /// reads the move over `signed_quotes.cosign_max_skew_ms` instead, so a stopped move gives no allowance.
    #[serde(default)]
    pub window_ms: Option<i64>,
    /// Ceiling on the extra price tolerance, bps. Absent = 150; above 150 is refused.
    #[serde(default)]
    pub cap_bps: Option<f64>,
}

impl CosignJumpAcceptYml {
    /// Config-load check: a positive window no longer than 60 s, and a finite non-negative cap.
    pub fn validate(&self) -> anyhow::Result<()> {
        let w = self.window_ms.unwrap_or(10_000);
        anyhow::ensure!((1..=60_000).contains(&w), "cosign_jump_accept.window_ms must be in [1, 60000]");
        let c = self.cap_bps.unwrap_or(150.0);
        anyhow::ensure!(c.is_finite() && (0.0..=150.0).contains(&c), "cosign_jump_accept.cap_bps must be in [0, 150]");
        Ok(())
    }
}

impl LegAgeCapYml {
    /// Config-load check beyond the type: no zero ages, no zero `min_sources`, a finite non-negative tolerance.
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.max_age_ms != Some(0), "storage.leg_age_cap.max_age_ms must be >= 1 ms");
        for (asset, ms) in &self.max_age_ms_by_asset {
            anyhow::ensure!(*ms >= 1, "storage.leg_age_cap.max_age_ms_by_asset[{asset}] must be >= 1 ms");
        }
        anyhow::ensure!(self.min_sources != Some(0), "storage.leg_age_cap.min_sources must be >= 1");
        if let Some(t) = self.shadow_tolerance_bps {
            anyhow::ensure!(t.is_finite() && t >= 0.0, "storage.leg_age_cap.shadow_tolerance_bps must be finite and >= 0");
        }
        Ok(())
    }
}

/// `cexs.storage.perp_reference`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PerpReferenceYml {
    #[serde(default)]
    pub enabled: bool,
    /// The primary must be dark this many seconds before the reference prices
    /// (fallback), and live this many seconds before it releases.
    #[serde(default = "perp_ref_dwell_s")]
    pub dwell_s: f64,
    /// The last primary mark expires after this many hours: past it the sanity
    /// band has nothing to hold and the asset stays dark.
    #[serde(default = "perp_ref_max_primary_age_h")]
    pub max_primary_age_h: f64,
}

fn perp_ref_dwell_s() -> f64 {
    60.0
}

fn perp_ref_max_primary_age_h() -> f64 {
    12.0
}

impl Default for PerpReferenceYml {
    fn default() -> Self {
        Self { enabled: false, dwell_s: perp_ref_dwell_s(), max_primary_age_h: perp_ref_max_primary_age_h() }
    }
}

/// Defaults follow the feed-quality rule (feedq-1124 §1/§4): linear perps only, perp group <= 30%,
/// one exchange (spot + perp) <= 30%, basis = 5-15 min median of perp - spot.
/// `cexs.storage.perp_legs`: one class rule, no per-asset rows. Each eligible
/// `perp_markets` row becomes a derived `ParityLegYml` (`pair: <A>/<Q>:PERP`,
/// `weight: base_factor`, `multiplier: basis`, `max_dev_bps`).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct PerpLegsYml {
    #[serde(default)]
    pub enabled: bool,
    /// SHADOW (non-signing canary): with `enabled: false`, the legs are derived and their basis
    /// learned, but they never enter a mark; the would-be index offset is exported
    /// (`nxr_perp_shadow_dev_bps`, `nxr_perp_shadow_leg_dev_bps`). Ignored while `enabled`.
    #[serde(default)]
    pub shadow: bool,
    /// Perp venues (`cexs.exchanges` keys) whose listings may become legs.
    #[serde(default)]
    pub venues: Vec<String>,
    /// Multiplier on the perp's volume weight (owner ladder: CEX perp ~0.3).
    #[serde(default = "perp_base_factor")]
    pub base_factor: f64,
    /// Lead-venue factor per perp venue (`venues` key -> multiplier on `base_factor`), in
    /// [0.5, 1.5] (feedq-1124 §1.4). A venue that leads spot weighs more, inside the
    /// `max_share` / `family_max_share` caps. Absent = 1.
    #[serde(default)]
    pub lead: BTreeMap<String, f64>,
    /// Computed perp lead factors per asset (`<ASSET>` -> venue -> f_v), injected by the
    /// weights writer from the info score (spec section 4.4, R4). Empty = the fixed `lead` map.
    /// Core never computes these: the writer publishes them beside `info_score`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub lead_computed: BTreeMap<String, BTreeMap<String, f64>>,
    /// LEAD/LAG blend per asset (`enabled` only), keyed by UPPERCASE asset; an unlisted asset is 0
    /// (off). On (`lambda > 0`): that asset's perp legs leave the vector, the spot legs + the learned
    /// basis set the LEVEL, and the perp group's rebased deviation from that mark moves it by
    /// `lambda` x the deviation in the same pass (the MOVE), only while the [`PerpAgreeYml`] gate
    /// holds. A deviation past the asset's `max_dev_bps` moves nothing.
    #[serde(default)]
    pub lead_lag: BTreeMap<String, PerpLeadYml>,
    /// Ceiling on the LEAD-ONLY legs' combined share of an asset's lead blend while a class-eligible perp
    /// is fresh (the incumbent keeps the rest), in (0, 0.5].
    #[serde(default = "perp_lead_only_max_share")]
    pub lead_only_max_share: f64,
    /// Venue agreement gate for every lead/lag move.
    #[serde(default)]
    pub agree: PerpAgreeYml,
    /// All perp legs of one asset together, fraction of the vector weight.
    #[serde(default = "perp_max_share")]
    pub max_share: f64,
    /// One operator family (an exchange's spot + perp legs) together, fraction of the vector weight.
    #[serde(default = "perp_family_max_share")]
    pub family_max_share: f64,
    #[serde(default)]
    pub eligibility: PerpEligibilityYml,
    #[serde(default)]
    pub basis: PerpBasisYml,
    /// The leg's deviation band (residual after the basis), bps.
    #[serde(default = "perp_max_dev_bps")]
    pub max_dev_bps: f64,
    /// Basis learning holds this many seconds either side of each funding print.
    #[serde(default = "perp_funding_freeze_s")]
    pub funding_freeze_s: f64,
    /// LEAD CLAMP (off by default): a perp deviation past `max_dev_bps` moves the mark by
    /// `lambda` x `max_dev_bps` (the band, sign kept) instead of 0. A bigger move never gives less lead.
    #[serde(default)]
    pub lead_clamp: bool,
    /// ON-CHAIN DECAY in SIGMAS of the previous lead sigma (0 = off): the move threshold is
    /// `twap_decay_sigmas * sigma`. The leg keeps `twap_decay_floor` of its weight past it.
    #[serde(default = "perp_twap_decay_sigmas")]
    pub twap_decay_sigmas: f64,
    /// Legacy absolute threshold (bp); unused by the sigma-scaled decay.
    #[serde(default)]
    pub twap_decay_bps: f64,
    /// The least share of its configured weight an on-chain leg keeps under the decay (0..=1).
    #[serde(default = "perp_twap_decay_floor")]
    pub twap_decay_floor: f64,
}

fn perp_twap_decay_floor() -> f64 {
    0.3
}
fn perp_lead_only_max_share() -> f64 {
    0.2
}
fn perp_twap_decay_sigmas() -> f64 {
    0.0
}

/// One asset's lead/lag row (`perp_legs.lead_lag.<ASSET>`). Unset fields take the class value.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Default)]
pub struct PerpLeadYml {
    /// In [0, 1]; 0 = off. Fit from a non-circular lead-lag test (perp vs perp-free spot).
    #[serde(default)]
    pub lambda: f64,
    /// The asset's perp group cap (vector caps + shadow gauge); else `perp_legs.max_share`.
    #[serde(default)]
    pub max_share: Option<f64>,
    /// The lead move's deviation band, bps; else `perp_legs.max_dev_bps`. Never above `basis.reset_bps`.
    #[serde(default)]
    pub max_dev_bps: Option<f64>,
    /// CONFIRMED RE-ADMIT (per asset, off by default): a deviation-held leg whose move is confirmed by a perp venue
    /// and by a second independent non-perp venue re-enters at once, not after `DEV_READMIT_MS`.
    #[serde(default)]
    pub confirmed_readmit: bool,
    /// LEAD-ONLY venues of this asset (`cexs.exchanges` perp keys): their listing becomes a lead input while
    /// `lambda > 0` even below the class size floors (volume, volume ratio, open interest); listing age and
    /// spread still apply. A lead-only leg never enters the vector, its blend share is capped at
    /// `perp_legs.lead_only_max_share`, and lead-only legs alone never widen the single-venue clamp.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lead_venues: Vec<String>,
}

/// LEAD reference: perps never agree in ABSOLUTE LEVEL, so the lead is the blended basis-adjusted perp
/// LEVEL minus the spot level, x lambda; RETURNS are only the sigma/outlier screen. Bounds
/// are dynamic, scaled by the asset's own realized sigma (`K * sigma * sqrt(dt)`): no fixed bp gate.
/// A gross venue outlier is dropped; the rest must only be coherent within
/// `max(k_floor * sigma*sqrt(dt), 0.5 * |blend|)`. On breach the farthest venue is dropped (re-checked)
/// while the blend keeps moving the mark. `max_gap_bps` stays for `perp_decay_mid` (DEX decay) only.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct PerpAgreeYml {
    #[serde(default)]
    pub venues: Vec<String>,
    /// DEX-decay venue gap in SIGMAS of the previous lead sigma (`perp_decay_mid`); not the lead gate.
    #[serde(default = "perp_agree_gap_sigmas")]
    pub max_gap_sigmas: f64,
    /// Legacy absolute gap (bps); unused by the sigma-scaled decay.
    #[serde(default = "perp_agree_gap_bps")]
    pub max_gap_bps: f64,
    /// Fewest fresh venues that still move the lead. 1 = never close the lead while one venue remains.
    #[serde(default = "lead_min_fresh")]
    pub lead_min_fresh: usize,
    /// Return window (ms): each venue's and the spot mark's return are measured over it.
    #[serde(default = "lead_window_ms")]
    pub lead_window_ms: u32,
    /// Realized-sigma EWMA memory (s) of 1 s mark returns (1-5 min).
    #[serde(default = "lead_sigma_ewma_s")]
    pub lead_sigma_ewma_s: u32,
    /// Minimum `sigma * sqrt(dt)` (bps) for quiet markets, so a dead tape still has a scale.
    #[serde(default = "lead_sigma_floor_bps")]
    pub lead_sigma_floor_bps: f64,
    /// Deadband in sigmas: a pass moving less than this x `sigma*sqrt(dt)` moves nothing.
    #[serde(default = "lead_deadband_sigmas")]
    pub lead_deadband_sigmas: f64,
    /// Per-venue deadband from the leg's own basis MAD, in MADs (funding/basis jumps are not moves).
    #[serde(default = "lead_deadband_mad_k")]
    pub lead_deadband_mad_k: f64,
    /// Slope of the move-proportional part of the dispersion bound (dimensionless).
    #[serde(default = "lead_gap_k")]
    pub lead_gap_k: f64,
    /// Per asset-class K multipliers (`CR`, `EQ`, `FX`, `CM`, `IP`; `default` for the rest).
    #[serde(default)]
    pub lead_k: BTreeMap<String, PerpLeadKYml>,
}

impl PerpAgreeYml {
    /// The K row for an asset class (exact, else `default`, else the CR defaults).
    pub fn k_for(&self, class: &str) -> PerpLeadKYml {
        self.lead_k.get(class).or_else(|| self.lead_k.get("default")).copied().unwrap_or_default()
    }
}

/// A class's lead K multipliers: every bound is `K x sigma * sqrt(dt)` (no fixed bp).
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq)]
pub struct PerpLeadKYml {
    /// Venue outlier cap (a venue this far from the spot return in sigmas is a bad print).
    #[serde(default = "lead_k_out")]
    pub k_out: f64,
    /// Clamp on the lead move past the band.
    #[serde(default = "lead_k_dev")]
    pub k_dev: f64,
    /// Cap on a LONE venue's move.
    #[serde(default = "lead_k_single")]
    pub k_single: f64,
    /// Floor of the dispersion bound.
    #[serde(default = "lead_k_floor")]
    pub k_floor: f64,
}

impl Default for PerpLeadKYml {
    fn default() -> Self {
        Self { k_out: lead_k_out(), k_dev: lead_k_dev(), k_single: lead_k_single(), k_floor: lead_k_floor() }
    }
}

impl Default for PerpAgreeYml {
    fn default() -> Self {
        Self {
            venues: Vec::new(),
            max_gap_sigmas: perp_agree_gap_sigmas(),
            max_gap_bps: perp_agree_gap_bps(),
            lead_min_fresh: lead_min_fresh(),
            lead_window_ms: lead_window_ms(),
            lead_sigma_ewma_s: lead_sigma_ewma_s(),
            lead_sigma_floor_bps: lead_sigma_floor_bps(),
            lead_deadband_sigmas: lead_deadband_sigmas(),
            lead_deadband_mad_k: lead_deadband_mad_k(),
            lead_gap_k: lead_gap_k(),
            lead_k: BTreeMap::new(),
        }
    }
}

fn perp_agree_gap_bps() -> f64 {
    3.0
}
fn perp_agree_gap_sigmas() -> f64 {
    0.3
}
fn lead_min_fresh() -> usize {
    1
}
fn lead_window_ms() -> u32 {
    2_000
}
fn lead_sigma_ewma_s() -> u32 {
    180
}
fn lead_sigma_floor_bps() -> f64 {
    1.0
}
fn lead_deadband_sigmas() -> f64 {
    0.1
}
fn lead_deadband_mad_k() -> f64 {
    3.0
}
fn lead_gap_k() -> f64 {
    0.5
}
/// Replay-derived CR defaults: at the 09:39 BTC crash sigma*sqrt(dt) ~ 10 bp, so 3x = the 30 bp clamp,
/// 1x = the 10 bp single-venue cap, 12x = the 120 bp venue cap, 3x = the 30 bp dispersion floor.
fn lead_k_out() -> f64 {
    12.0
}
fn lead_k_dev() -> f64 {
    3.0
}
fn lead_k_single() -> f64 {
    1.0
}
fn lead_k_floor() -> f64 {
    3.0
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq)]
pub struct PerpEligibilityYml {
    #[serde(default = "perp_min_vol")]
    pub min_vol_usd: f64,
    #[serde(default = "perp_min_oi")]
    pub min_oi_usd: f64,
    #[serde(default = "perp_min_age")]
    pub min_age_days: f64,
    #[serde(default = "perp_min_ratio")]
    pub min_vol_ratio_to_spot_median: f64,
    #[serde(default = "perp_max_spread")]
    pub max_spread_bps: f64,
}

/// The derived leg's `MultiplierYml` (seed 1, `ref: survey`).
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq)]
pub struct PerpBasisYml {
    #[serde(default = "perp_learn")]
    pub learn: LearnWindow,
    #[serde(default = "perp_window_h")]
    pub window_h: f64,
    #[serde(default = "perp_min_overlap")]
    pub min_overlap_min: usize,
    #[serde(default = "perp_cap_bps")]
    pub cap_bps: f64,
    /// Never below `max_dev_bps` (boot refusal): a step inside the band must not re-seed.
    #[serde(default = "perp_reset_bps")]
    pub reset_bps: f64,
    #[serde(default = "mult_max_stale_h")]
    pub max_stale_h: f64,
}

fn perp_base_factor() -> f64 {
    0.15
}
fn perp_max_share() -> f64 {
    0.30
}
fn perp_family_max_share() -> f64 {
    0.30
}
fn perp_max_dev_bps() -> f64 {
    30.0
}
fn perp_funding_freeze_s() -> f64 {
    120.0
}
fn perp_min_vol() -> f64 {
    5.0e6
}
fn perp_min_oi() -> f64 {
    2.0e6
}
fn perp_min_age() -> f64 {
    14.0
}
fn perp_min_ratio() -> f64 {
    1.0
}
fn perp_max_spread() -> f64 {
    10.0
}
fn perp_learn() -> LearnWindow {
    LearnWindow::RollingCommon
}
fn perp_window_h() -> f64 {
    0.25
}
fn perp_min_overlap() -> usize {
    5
}
fn perp_cap_bps() -> f64 {
    150.0
}
fn perp_reset_bps() -> f64 {
    60.0
}

impl Default for PerpEligibilityYml {
    fn default() -> Self {
        Self {
            min_vol_usd: perp_min_vol(),
            min_oi_usd: perp_min_oi(),
            min_age_days: perp_min_age(),
            min_vol_ratio_to_spot_median: perp_min_ratio(),
            max_spread_bps: perp_max_spread(),
        }
    }
}

impl Default for PerpBasisYml {
    fn default() -> Self {
        Self {
            learn: perp_learn(),
            window_h: perp_window_h(),
            min_overlap_min: perp_min_overlap(),
            cap_bps: perp_cap_bps(),
            reset_bps: perp_reset_bps(),
            max_stale_h: mult_max_stale_h(),
        }
    }
}

impl Default for PerpLegsYml {
    fn default() -> Self {
        Self {
            enabled: false,
            shadow: false,
            venues: Vec::new(),
            base_factor: perp_base_factor(),
            lead: BTreeMap::new(),
            lead_computed: BTreeMap::new(),
            lead_lag: BTreeMap::new(),
            lead_only_max_share: perp_lead_only_max_share(),
            agree: PerpAgreeYml::default(),
            max_share: perp_max_share(),
            family_max_share: perp_family_max_share(),
            eligibility: PerpEligibilityYml::default(),
            basis: PerpBasisYml::default(),
            max_dev_bps: perp_max_dev_bps(),
            funding_freeze_s: perp_funding_freeze_s(),
            lead_clamp: false,
            twap_decay_sigmas: perp_twap_decay_sigmas(),
            twap_decay_bps: 0.0,
            twap_decay_floor: perp_twap_decay_floor(),
        }
    }
}

fn asset_of(pair: &str) -> &str {
    pair.split('/').next().unwrap_or(pair)
}

impl PerpLegsYml {
    /// Boot refusal on an unusable rule (checked even while off, so enabling never meets a new error).
    pub fn validate(&self) -> anyhow::Result<()> {
        let b = &self.basis;
        let fin = |x: f64| x.is_finite();
        anyhow::ensure!(fin(self.base_factor) && self.base_factor > 0.0 && self.base_factor <= 1.0, "perp_legs.base_factor {} outside (0, 1]", self.base_factor);
        anyhow::ensure!(fin(self.max_share) && self.max_share > 0.0 && self.max_share < 1.0, "perp_legs.max_share {} outside (0, 1)", self.max_share);
        anyhow::ensure!(fin(self.family_max_share) && self.family_max_share > 0.0 && self.family_max_share < 1.0, "perp_legs.family_max_share {} outside (0, 1)", self.family_max_share);
        anyhow::ensure!(fin(self.max_dev_bps) && self.max_dev_bps > 0.0, "perp_legs.max_dev_bps must be > 0");
        anyhow::ensure!(
            fin(b.reset_bps) && b.reset_bps >= self.max_dev_bps,
            "perp_legs.basis.reset_bps {} < max_dev_bps {}: a basis step inside the deviation band would re-seed the leg",
            b.reset_bps,
            self.max_dev_bps
        );
        anyhow::ensure!(fin(b.cap_bps) && b.cap_bps >= b.reset_bps, "perp_legs.basis.cap_bps {} < reset_bps {}", b.cap_bps, b.reset_bps);
        anyhow::ensure!(b.window_h > 0.0 && b.window_h <= 168.0, "perp_legs.basis.window_h outside (0, 168]");
        anyhow::ensure!(fin(b.max_stale_h) && b.max_stale_h > 0.0, "perp_legs.basis.max_stale_h must be > 0");
        anyhow::ensure!(fin(self.funding_freeze_s) && self.funding_freeze_s >= 0.0, "perp_legs.funding_freeze_s must be >= 0");
        anyhow::ensure!(fin(self.twap_decay_sigmas) && self.twap_decay_sigmas >= 0.0, "perp_legs.twap_decay_sigmas must be finite and >= 0");
        anyhow::ensure!(
            fin(self.twap_decay_floor) && (0.0..=1.0).contains(&self.twap_decay_floor),
            "perp_legs.twap_decay_floor {} outside [0, 1]",
            self.twap_decay_floor
        );
        for (v, f) in &self.lead {
            anyhow::ensure!(self.is_venue(v), "perp_legs.lead.{v}: not a perp_legs venue");
            anyhow::ensure!(fin(*f) && (0.5..=1.5).contains(f), "perp_legs.lead.{v} {f} outside [0.5, 1.5]");
        }
        for (a, m) in &self.lead_computed {
            anyhow::ensure!(!a.is_empty() && *a == a.to_ascii_uppercase(), "perp_legs.lead_computed.{a}: key must be an UPPERCASE asset");
            for (v, f) in m {
                anyhow::ensure!(self.is_venue(v), "perp_legs.lead_computed.{a}.{v}: not a perp_legs venue");
                anyhow::ensure!(fin(*f) && (0.5..=1.5).contains(f), "perp_legs.lead_computed.{a}.{v} {f} outside [0.5, 1.5]");
            }
        }
        for (a, r) in &self.lead_lag {
            anyhow::ensure!(!a.is_empty() && *a == a.to_ascii_uppercase(), "perp_legs.lead_lag.{a}: key must be an UPPERCASE asset");
            anyhow::ensure!(fin(r.lambda) && (0.0..=1.0).contains(&r.lambda), "perp_legs.lead_lag.{a}.lambda {} outside [0, 1]", r.lambda);
            if let Some(m) = r.max_share {
                anyhow::ensure!(fin(m) && m > 0.0 && m < 1.0, "perp_legs.lead_lag.{a}.max_share {m} outside (0, 1)");
            }
            if let Some(d) = r.max_dev_bps {
                anyhow::ensure!(fin(d) && d > 0.0 && d <= b.reset_bps, "perp_legs.lead_lag.{a}.max_dev_bps {d} outside (0, reset_bps {}]", b.reset_bps);
            }
            for (i, v) in r.lead_venues.iter().enumerate() {
                anyhow::ensure!(!v.is_empty() && !r.lead_venues[..i].contains(v), "perp_legs.lead_lag.{a}.lead_venues: empty or repeated {v:?}");
            }
        }
        let s = self.lead_only_max_share;
        anyhow::ensure!(fin(s) && s > 0.0 && s <= 0.5, "perp_legs.lead_only_max_share {s} outside (0, 0.5]");
        let g = &self.agree;
        anyhow::ensure!(fin(g.max_gap_sigmas) && g.max_gap_sigmas > 0.0, "perp_legs.agree.max_gap_sigmas must be > 0");
        anyhow::ensure!(g.lead_min_fresh >= 1, "perp_legs.agree.lead_min_fresh must be >= 1");
        if !g.venues.is_empty() {
            anyhow::ensure!(
                g.lead_min_fresh <= g.venues.len(),
                "perp_legs.agree.lead_min_fresh {} > {} agree venues",
                g.lead_min_fresh,
                g.venues.len()
            );
        }
        anyhow::ensure!(fin(g.lead_gap_k) && (0.0..=1.0).contains(&g.lead_gap_k), "perp_legs.agree.lead_gap_k must be in [0, 1]");
        anyhow::ensure!((100..=10_000).contains(&g.lead_window_ms), "perp_legs.agree.lead_window_ms must be in [100, 10000]");
        anyhow::ensure!((10..=600).contains(&g.lead_sigma_ewma_s), "perp_legs.agree.lead_sigma_ewma_s must be in [10, 600]");
        anyhow::ensure!(fin(g.lead_sigma_floor_bps) && g.lead_sigma_floor_bps > 0.0, "perp_legs.agree.lead_sigma_floor_bps must be > 0");
        anyhow::ensure!(fin(g.lead_deadband_sigmas) && g.lead_deadband_sigmas >= 0.0, "perp_legs.agree.lead_deadband_sigmas must be finite and >= 0");
        anyhow::ensure!(fin(g.lead_deadband_mad_k) && g.lead_deadband_mad_k >= 0.0, "perp_legs.agree.lead_deadband_mad_k must be finite and >= 0");
        for (class, k) in &g.lead_k {
            for (name, v) in [("k_out", k.k_out), ("k_dev", k.k_dev), ("k_single", k.k_single), ("k_floor", k.k_floor)] {
                anyhow::ensure!(fin(v) && v > 0.0, "perp_legs.agree.lead_k.{class}.{name} must be finite and > 0");
            }
            anyhow::ensure!(k.k_out >= k.k_dev, "perp_legs.agree.lead_k.{class}.k_out {} < k_dev {}: a legitimate move would drop every venue", k.k_out, k.k_dev);
        }
        for v in &g.venues {
            anyhow::ensure!(self.venues.contains(v), "perp_legs.agree.venues: {v} is not a perp_legs venue");
        }
        let mut uniq = g.venues.clone();
        uniq.sort();
        uniq.dedup();
        anyhow::ensure!(
            !self.lead_lag.values().any(|r| r.lambda > 0.0) || uniq.len() >= 2,
            "perp_legs.lead_lag on with < 2 distinct agree.venues: one venue alone would move the mark"
        );
        anyhow::ensure!(!self.active() || !self.venues.is_empty(), "perp_legs enabled or shadow with no venues");
        Ok(())
    }

    /// The asset's confirmed re-admit flag (`lead_lag.<ASSET>.confirmed_readmit`), off when unlisted.
    pub fn confirmed_readmit_of(&self, asset: &str) -> bool {
        self.lead_lag.get(&asset.to_ascii_uppercase()).is_some_and(|r| r.confirmed_readmit)
    }

    /// The asset's lead row resolved: `(lambda, max_share, max_dev_bps)`; unlisted = `(0, class, class)`.
    pub fn lead_of(&self, asset: &str) -> (f64, f64, f64) {
        self.lead_lag
            .get(&asset.to_ascii_uppercase())
            .map_or((0.0, self.max_share, self.max_dev_bps), |r| (r.lambda, r.max_share.unwrap_or(self.max_share), r.max_dev_bps.unwrap_or(self.max_dev_bps)))
    }

    /// The venue's lead factor (1 when unset).
    pub fn lead_factor(&self, venue: &str) -> f64 {
        self.lead.get(venue).copied().unwrap_or(1.0)
    }

    /// Computed factor wins when the writer published one for this asset+venue (spec 4.4);
    /// else the fixed `lead` map. Both perp legs must be significant for the computed value
    /// to be used (writer side); core trusts the published number, clamped to [0.5, 1.5].
    pub fn lead_factor_for(&self, venue: &str, asset: &str) -> f64 {
        self.lead_computed
            .get(&asset.to_ascii_uppercase())
            .and_then(|m| m.get(venue))
            .map_or_else(|| self.lead_factor(venue), |f| f.clamp(0.5, 1.5))
    }

    /// Legs are derived (live or shadow).
    pub fn active(&self) -> bool {
        self.enabled || self.shadow
    }

    /// A listed perp becomes a leg: a class leg ([`Self::class_eligible`]) or a lead-only one
    /// ([`Self::lead_only`]).
    pub fn eligible(&self, row: &crate::weights_schema::PerpMarket, spot_median_usd: Option<f64>, now_s: u64) -> bool {
        self.class_eligible(row, spot_median_usd, now_s) || self.lead_only(row, now_s)
    }

    /// A configured venue, and every floor met. An unknown fact (no OI, no listing date, no spread,
    /// no spot median) is never eligible.
    pub fn class_eligible(&self, row: &crate::weights_schema::PerpMarket, spot_median_usd: Option<f64>, now_s: u64) -> bool {
        let e = &self.eligibility;
        let ok = |x: Option<f64>, pass: &dyn Fn(f64) -> bool| x.is_some_and(|x| x.is_finite() && pass(x));
        self.venues.iter().any(|v| v == &row.provider)
            && row.vol_usd.is_finite()
            && row.vol_usd >= e.min_vol_usd
            && ok(row.oi_usd, &|x| x >= e.min_oi_usd)
            && self.listing_ok(row, now_s)
            && ok(spot_median_usd, &|m| m > 0.0 && row.vol_usd >= e.min_vol_ratio_to_spot_median * m)
    }

    /// LEAD-ONLY candidate: one of the asset's `lead_venues` with `lambda > 0`, a positive volume and the
    /// class listing age and spread. The size floors are waived: the leg's blend share is capped and it
    /// never enters the vector. A row that is also [`Self::class_eligible`] is a class leg.
    pub fn lead_only(&self, row: &crate::weights_schema::PerpMarket, now_s: u64) -> bool {
        self.lead_lag
            .get(&asset_of(&row.pair).to_ascii_uppercase())
            .is_some_and(|r| r.lambda > 0.0 && r.lead_venues.iter().any(|v| v == &row.provider))
            && row.vol_usd.is_finite()
            && row.vol_usd > 0.0
            && self.listing_ok(row, now_s)
    }

    /// Listing age and quoted spread within the class floors.
    fn listing_ok(&self, row: &crate::weights_schema::PerpMarket, now_s: u64) -> bool {
        let e = &self.eligibility;
        row.spread_bps.is_some_and(|x| x.is_finite() && (0.0..=e.max_spread_bps).contains(&x))
            && row.listed_at.is_some_and(|t| t <= now_s && (now_s - t) as f64 >= e.min_age_days * 86_400.0)
    }

    /// `v` is a class venue or any asset's lead-only venue.
    pub fn is_venue(&self, v: &str) -> bool {
        self.venues.iter().any(|x| x == v) || self.lead_lag.values().any(|r| r.lead_venues.iter().any(|x| x == v))
    }

    /// Every perp venue to survey and subscribe: the class venues, then the lead-only ones, once each.
    pub fn all_venues(&self) -> Vec<String> {
        let mut out = self.venues.clone();
        for v in self.lead_lag.values().flat_map(|r| &r.lead_venues) {
            if !out.contains(v) {
                out.push(v.clone());
            }
        }
        out
    }

    /// The derived row for an eligible `row`: what a hand-written `parity_legs` entry would say.
    pub fn leg_row(&self, row: &crate::weights_schema::PerpMarket) -> ParityLegYml {
        let b = &self.basis;
        ParityLegYml {
            pair: row.leg_symbol(),
            provider: Some(row.provider.clone()),
            weight: self.base_factor * self.lead_factor_for(&row.provider, asset_of(&row.pair)),
            share: None,
            max_dev_bps: Some(self.max_dev_bps),
            multiplier: Some(MultiplierYml {
                learn: b.learn,
                window_h: b.window_h,
                min_overlap_min: b.min_overlap_min,
                cap_bps: b.cap_bps,
                reset_bps: b.reset_bps,
                max_stale_h: b.max_stale_h,
                seed: 1.0,
                reference: BasisRef::Survey,
            }),
            fallback_ci_bps: None,
            role: LegRole::Blend,
            fallback_band_bps: None,
        }
    }
}

/// What a parity leg does to the asset's mark.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LegRole {
    /// Joins the TDWAP vector (the original behaviour).
    #[default]
    Blend,
    /// SECONDARY source: never in the vector while a primary prices; metered
    /// against it (deviation gauge + flag), exposed as a labelled reference
    /// while the primary's market is shut, and the degraded fallback mark when
    /// the primary is dark. Never signed. Needs `cexs.storage.perp_reference`.
    Reference,
}

/// One parity leg. `provider` absent = NXR's own composite for `pair`, read at
/// epoch -1 and weighted as a relay venue; present = that venue's book for
/// `pair`, weighted from the survey like any surveyed market. A perp leg names
/// its own id (`XAU/USDT:PERP`), so no book kind is needed to tell it apart.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ParityLegYml {
    pub pair: String,
    #[serde(default)]
    pub provider: Option<String>,
    /// Multiplier on the leg's base weight (relay median for a composite, the
    /// survey's for a venue book). 1.0 = one median
    /// venue; 0.5 halves a two-leg blend's exposure to a wrapper premium.
    #[serde(default = "parity_weight_default")]
    pub weight: f64,
    /// ABSOLUTE share of the asset's vector this leg claims, in (0, 1); the
    /// other legs split the rest by their own weights, then `w_max(n)` binds on
    /// the final shares. `weight` cannot express a fixed split: one median venue among
    /// 19 CEX books is ~0.05 whatever the multiplier, and the same multiplier
    /// is 0.5 of a two-leg blend. Ignored when set with `weight` (share wins).
    #[serde(default)]
    pub share: Option<f64>,
    /// The leg's band in the storage deviation guard: dropped when its
    /// converted mid sits further than this from the median of the other
    /// legs (never the mark). Absent = the class band. On a derived leg the
    /// gate is on the RESIDUAL after rebasing, at half the band while seeded.
    #[serde(default)]
    pub max_dev_bps: Option<f64>,
    /// DERIVED leg: the leg enters at `price x seed x exp(-b)`, `b` learned as
    /// the median 1-minute log-ratio `ln(leg x seed / reference)` over common
    /// quoting minutes. Rebases a perp onto its cash reference (`b` ~ bps) or
    /// an index composite onto its ETF (`seed` ~ 1/41, `b` the correction).
    #[serde(default)]
    pub multiplier: Option<MultiplierYml>,
    /// FALLBACK leg (a protocol exchange rate, provider `onchain_rate`): out of
    /// the vector while any other leg of the asset converts; alone, it prices,
    /// the mark's confidence widened by this many bps and the asset flagged
    /// rate-only (`nxr_storage_fallback_only`). Absent = an ordinary leg.
    #[serde(default)]
    pub fallback_ci_bps: Option<f64>,
    /// [`LegRole`]; absent = `blend`.
    #[serde(default)]
    pub role: LegRole,
    /// Reference leg: the fallback mark must stay within this many bps of the
    /// last primary mark, else the asset stays dark. Absent = 150.
    #[serde(default)]
    pub fallback_band_bps: Option<f64>,
}

impl Default for ParityLegYml {
    fn default() -> Self {
        Self {
            pair: String::new(),
            provider: None,
            weight: 1.0,
            share: None,
            max_dev_bps: None,
            multiplier: None,
            fallback_ci_bps: None,
            role: LegRole::Blend,
            fallback_band_bps: None,
        }
    }
}

/// Basis / multiplier estimator knobs for a derived parity leg. Every window
/// is in COMMON minutes (both the leg and the reference fresh): a weekend does
/// not advance it, so Friday's estimate carries until `max_stale_h`.
#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
pub struct MultiplierYml {
    pub learn: LearnWindow,
    /// Ring length, hours of common minutes (6.5 = one RTH session, 24 = a
    /// stationary basis). At most 168.
    pub window_h: f64,
    /// Common minutes filled before the ring's median is used; below it the
    /// persisted value carries if younger than `max_stale_h`, else the leg is
    /// refused (`reason="warmup"`).
    #[serde(default = "mult_min_overlap")]
    pub min_overlap_min: usize,
    /// `|b|` is clamped to this, in bps of log-ratio (300 = 3% either side of
    /// `seed`).
    #[serde(default = "mult_cap_bps")]
    pub cap_bps: f64,
    /// Regime reset: >= 20 of the last 30 common minutes further than
    /// `max(3 x MAD(ring), reset_bps)` from `b`, on one side, replace the ring
    /// with those 30. 8 bps (the QQQ/SPY rows) catches an ETF ex-div step
    /// (QQQ ~15, SPY ~30 per quarter) the 6.5 h window takes 3 h to half-absorb.
    #[serde(default = "mult_reset_bps")]
    pub reset_bps: f64,
    /// Age of the last common minute past which the leg is refused
    /// (`reason="basis_stale"`). 96 h covers Good Friday (Thu 20:00 -> Mon
    /// 13:30 UTC = 89.5 h).
    #[serde(default = "mult_max_stale_h")]
    pub max_stale_h: f64,
    /// Prior multiplier the estimator corrects (1.0 for a basis, ~1/41 for
    /// QQQ from NDX): `cap_bps` bounds the CORRECTION, so the seed must be
    /// within it of the truth.
    #[serde(default = "mult_seed")]
    pub seed: f64,
    /// What `b` is measured against: `relay` (default) = the asset's own
    /// CFD/relay books on its id, `survey` = the median of its surveyed CEX
    /// books this cycle (XAUT, which has no relay). Never the published mark
    /// (contains the leg: self-chasing), never another parity leg.
    #[serde(default, rename = "ref")]
    pub reference: BasisRef,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LearnWindow {
    /// Rolling ring over the last `window_h` of common minutes.
    RollingCommon,
    /// The first `window_h` of common minutes after each session open (a gap
    /// > 4 h), frozen until the next open. Noisier (opening auction).
    DailyOpenVwap,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BasisRef {
    #[default]
    Relay,
    Survey,
}

fn parity_weight_default() -> f64 {
    1.0
}
fn mult_min_overlap() -> usize {
    60
}
fn mult_cap_bps() -> f64 {
    300.0
}
fn mult_reset_bps() -> f64 {
    30.0
}
fn mult_max_stale_h() -> f64 {
    96.0
}
fn mult_seed() -> f64 {
    1.0
}

impl StorageYml {
    /// `compose_pegged_crosses`, default on.
    pub fn compose_pegged_crosses(&self) -> bool {
        self.compose_pegged_crosses.unwrap_or(true)
    }

    /// `(peg_confirm_bps, peg_confirm_ms, peg_confirm_max_ms)` with their defaults.
    pub fn peg_confirm(&self) -> (f64, f64, f64) {
        (
            self.peg_confirm_bps.unwrap_or(4.0),
            self.peg_confirm_ms.unwrap_or(1500.0),
            self.peg_confirm_max_ms.unwrap_or(3000.0),
        )
    }

    /// The storage hub: the default stored quote (`storage_quote`, else USD).
    pub fn hub(&self) -> String {
        self.storage_quote.as_deref().unwrap_or("USD").to_ascii_uppercase()
    }

    /// Storage quote for `asset`: its override, else the hub.
    pub fn storage_quote_for(&self, asset: &str) -> String {
        self.storage_quote_overrides
            .get(&asset.to_ascii_uppercase())
            .map_or_else(|| self.hub(), |q| q.to_ascii_uppercase())
    }

    /// Storage pair for a `parity_legs` key: a key naming a pair (`USD/KRW`,
    /// an FX ticker whose base is the USD numeraire) IS the target; an asset
    /// key is `<asset>/<storage_quote_for(asset)>`.
    pub fn storage_pair(&self, asset: &str) -> String {
        if asset.contains('/') {
            asset.to_ascii_uppercase()
        } else {
            format!("{asset}/{}", self.storage_quote_for(asset))
        }
    }

    /// THE definition of a stored series. `Some(true)`: `<asset>/<its stored
    /// quote>`. `Some(false)`: USD-base FX (`USD/JPY`), the market convention,
    /// stored inverted because the hub is the base. `None`: a cross, composed
    /// on read and never stored.
    pub fn orientation(&self, ticker_id: u64) -> Option<bool> {
        use mitch::ticker::TickerId;
        type Asset = (mitch::common::AssetClass, u16);
        let sides = |id: u64| -> (Asset, Asset) {
            let t = TickerId::from_raw(id);
            ((t.base_asset_class(), t.base_asset_id()), (t.quote_asset_class(), t.quote_asset_id()))
        };
        let hub = sides(crate::try_resolve_ticker_id(&format!("BTC/{}", self.hub()))?).1;
        let stored = |a: Asset| {
            self.storage_quote_overrides
                .iter()
                .filter_map(|(k, q)| crate::try_resolve_ticker_id(&format!("{k}/{q}")).map(sides))
                .find(|(b, _)| *b == a)
                .map_or(hub, |(_, q)| q)
        };
        let (b, q) = sides(crate::series_canonical_ticker_id(ticker_id));
        if b == q {
            None
        } else if q == stored(b) {
            Some(true)
        } else if b == hub && q.0 == mitch::common::AssetClass::FX && stored(q) == hub {
            Some(false)
        } else {
            None
        }
    }

    /// Refuse a policy that cannot mean what it says: the hub and every
    /// override pair resolve, keys are upper-case asset symbols, and no crypto
    /// asset (`cexs.assets`) is overridden off the hub.
    pub fn validate(&self, assets: &[String]) -> anyhow::Result<()> {
        let (bps, ms, max) = self.peg_confirm();
        anyhow::ensure!(
            bps.is_finite() && bps > 0.0 && ms.is_finite() && ms >= 0.0 && max.is_finite() && max >= ms,
            "peg_confirm: bps {bps} > 0, ms {ms} >= 0 and max_ms {max} >= ms, all finite"
        );
        let hub = self.hub();
        anyhow::ensure!(
            crate::try_resolve_ticker_id(&format!("BTC/{hub}")).is_some(),
            "storage_quote {hub} does not resolve"
        );
        for (k, q) in &self.storage_quote_overrides {
            anyhow::ensure!(
                *k == k.to_ascii_uppercase() && *q == q.to_ascii_uppercase(),
                "storage_quote_overrides {k}: {q} must be upper-case"
            );
            anyhow::ensure!(
                crate::try_resolve_ticker_id(&format!("{k}/{q}")).is_some(),
                "storage_quote_overrides {k}: {k}/{q} does not resolve"
            );
            anyhow::ensure!(
                !assets.iter().any(|a| a.eq_ignore_ascii_case(k)),
                "storage_quote_overrides {k}: a crypto asset is stored in the hub"
            );
        }
        Ok(())
    }

    /// `(provider, leg pair)` of every pair-keyed row's venue leg (`USDT/KRW`
    /// @ upbit into `USD/KRW`). The venue's other books in the leg's quote carry
    /// the local premium the basis absorbs for this leg alone: they are
    /// subscribed only as the leg and never enter a composite.
    pub fn fx_leg_books(&self) -> Vec<(String, String)> {
        self.parity_legs
            .iter()
            .filter(|(k, _)| k.contains('/'))
            .flat_map(|(_, legs)| legs)
            .filter_map(|l| Some((l.provider.as_ref()?.to_ascii_lowercase(), l.pair.to_ascii_uppercase())))
            .collect()
    }
}

/// `cexs.scraper:` block — endpoints + selectors for CEX volume scraping.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ScraperYml {
    /// CoinMarketCap pairs endpoint. Defaults to the production CMC API
    /// when absent. Override here to test against a staging mirror or to
    /// pin against a specific API version without rebuilding.
    #[serde(default)]
    pub cmc_pairs_url: Option<String>,
}

/// `series:` block — pipeline-internal config.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SeriesYml {
    pub renko: RenkoYml,
    pub vol: VolConfig,
    pub calibration: CalibrationYml,
    pub pipeline: PipelineParamsYml,
}

/// `series.renko:` block. `max_pct` dropped 2026-05-24 (operator: markets be
/// markets); serde tolerates extra keys so a stale `max_pct:` in older yml
/// is silently ignored.
#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
pub struct RenkoYml {
    pub min_pct: f32,
}

fn default_rolling_window_days() -> usize {
    365
}
fn default_bracket_max_iters() -> usize {
    12
}
fn default_accept_tol() -> f64 {
    0.05
}

/// `series.calibration:` block. Mirrors `series_factory::bar_construction::
/// calibrate::CalibrationConfig` plus the per-class target table.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CalibrationYml {
    pub target_bpd: f64,
    /// Single trailing window (days) over which the per-UTC-day brick-count
    /// MEDIAN is computed and driven to `target_bpd`. Replaces the legacy MTF
    /// `k_fit_windows_days` blend — one window, one median, one engine
    /// (`docs/renko-methodology.md` §3). Default 365 (one full bull/bear/chop
    /// rotation; 2× the longest σ-blend window).
    #[serde(default = "default_rolling_window_days")]
    pub rolling_window_days: usize,
    pub min_window_days: usize,
    /// Iteration cap for the BOUNDED log-k bracket fallback inside
    /// `scale_to_target_k` (the wrong-tread safety net; methodology §4 step 6).
    /// Renamed from `max_rounds`. Default 12.
    #[serde(default = "default_bracket_max_iters", alias = "max_rounds")]
    pub bracket_max_iters: usize,
    /// Warm-start accept tolerance: the direct scale-to-target step accepts when
    /// `|median/target − 1| ≤ accept_tol`. ALSO the advisory achieved-err warn
    /// threshold (NOT a ticker-drop gate — methodology §4 step 8). Default 0.05.
    #[serde(default = "default_accept_tol", alias = "tolerance")]
    pub accept_tol: f64,
    pub mult_bounds: [f64; 2],
    /// Per-pair `target_bpd` overrides keyed by pair string (e.g. "USDC/USDT"
    /// → 50). Highest-priority lookup; reserve for genuine per-pair exceptions
    /// the class default can't express (a specific LSD/LST, a one-off regime).
    #[serde(default)]
    pub target_bpd_overrides: BTreeMap<String, f64>,
    /// Per-asset-class `target_bpd` defaults keyed by `AssetClassBucket::as_key`
    /// (e.g. "crypto_stable" → 50). Applied when no per-pair override matches,
    /// using the class detected by `asset_class::bucket_for_pair` (which reads
    /// MITCH wire bits + the `cexs.pegged` membership list). Lets every
    /// stable/stable pair inherit the low target by CLASS, so a newly listed
    /// stablecoin can't silently fall back to the flat 300 default just because
    /// nobody added it to the per-pair override list.
    #[serde(default)]
    pub target_bpd_by_class: BTreeMap<String, f64>,
    /// PART B4 (2026-06-09): per-pair FORCED renko-k escape hatch keyed by pair
    /// string (e.g. "BTC/USDT" → 0.42). When present and within
    /// `[K_FLOOR, K_MAX_SAFETY]` (no upper market ceiling — only the numeric
    /// safety cap), the calibrator EMITS this k directly and SKIPS the fit for
    /// that pair. Reserved for "structural-floor" tickers the
    /// staircase prevents the fit from landing within `RENKO_BPD_ACCEPT_TOL` of
    /// target (surfaced by the per-ticker `achieved_err` log). Empty by default —
    /// add entries only after the fit log shows a ticker's floor exceeds tol.
    #[serde(default)]
    pub renko_k_overrides: BTreeMap<String, f64>,
}

impl CalibrationYml {
    /// Resolve `target_bpd` for a given pair string (e.g. "BTC/USDT") WITHOUT
    /// class detection. Lookup: per-pair override → flat top-level `target_bpd`.
    /// Prefer `target_for_pair_classed` where the caller knows the asset class.
    pub fn target_for_pair(&self, pair: &str) -> f64 {
        self.target_bpd_overrides
            .get(pair)
            .copied()
            .unwrap_or(self.target_bpd)
    }

    /// Resolve `target_bpd` using the detected asset-class bucket.
    /// Lookup order: per-pair override → per-class default → flat `target_bpd`.
    /// `class_key` is `AssetClassBucket::as_key()` (e.g. "crypto_stable").
    /// Never skips — operator policy: the calibrator always has a target.
    pub fn target_for_pair_classed(&self, pair: &str, class_key: &str) -> f64 {
        if let Some(&v) = self.target_bpd_overrides.get(pair) {
            return v;
        }
        if let Some(&v) = self.target_bpd_by_class.get(class_key) {
            return v;
        }
        self.target_bpd
    }

    /// Assert the YAML `mult_bounds` are sane bracket bounds for the calibrator.
    ///
    /// LOWER bound is a hard floor: `mult_bounds[0]` MUST equal
    /// `renko::MULT_LOWER_BOUND` (= K_FLOOR). The bisection does NOT auto-expand
    /// downward — a too-flat asset that can't reach target even at K_FLOOR is
    /// legitimately dropped (operator directive 2026-06-09: "Maybe a minimum").
    ///
    /// UPPER bound is now only the INITIAL bracket HINT for the full-history
    /// log-k bisection — NOT a ceiling. The bisection auto-EXPANDS `k_hi` upward
    /// (doubling) when the median==target crossing sits above `mult_bounds[1]`,
    /// so a storming crypto calibrates beyond the old 4.0 wall (operator
    /// directive: "K should not have a max"). We therefore only require it to be
    /// a positive, above-the-floor seed — no equality to a fixed ceiling.
    ///
    /// Returns an error (callers `bail!`/`expect` at startup) rather than
    /// panicking inline, so config-load surfaces a clean diagnostic.
    pub fn assert_bounds_consistent(&self) -> Result<(), String> {
        use crate::renko::MULT_LOWER_BOUND;
        if (self.mult_bounds[0] - MULT_LOWER_BOUND).abs() > f64::EPSILON {
            return Err(format!(
                "calibration.mult_bounds[0]={} disagrees with renko::MULT_LOWER_BOUND={} (K_FLOOR)",
                self.mult_bounds[0], MULT_LOWER_BOUND
            ));
        }
        if self.mult_bounds[1].partial_cmp(&self.mult_bounds[0]).is_none_or(|o| o.is_le()) {
            return Err(format!(
                "calibration.mult_bounds[1]={} must be > mult_bounds[0]={} (it seeds the \
                 bisection's INITIAL upper bracket; the search auto-expands it upward as needed)",
                self.mult_bounds[1], self.mult_bounds[0]
            ));
        }
        Ok(())
    }
}

/// `series.pipeline:` block — replay / backfill knobs.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PipelineParamsYml {
    pub bootstrap_days: i64,
    #[serde(default)]
    pub max_bars: usize,
    #[serde(default)]
    pub max_mem_gb: usize,
    #[serde(default)]
    pub exchanges: Vec<String>,
    #[serde(default)]
    pub pairs: Vec<String>,
    /// Disk-footprint guard knobs for the backfill orchestrator. Single-source
    /// YAML (operator mandate, no hardcoded magic in the binary). See
    /// `backfill-all`'s pre-flight headroom guard + monthly stream-and-delete.
    #[serde(default)]
    pub backfill: BackfillDiskYml,
}

/// `series.pipeline.backfill:` — disk-footprint guard knobs for `backfill-all`.
///
/// The orchestrator now fetches raw `.ticks` one calendar month at a time,
/// folds each month into the per-provider `.idx`, then deletes that month's
/// raw `.ticks` before fetching the next. Peak raw footprint is therefore
/// bounded to ~1 month × n_exchanges (not the full backfill range). These
/// knobs drive the pre-flight headroom guard that aborts the run if the
/// projected monthly raw peak would not fit the free space on the data PVC.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BackfillDiskYml {
    /// Conservative estimate of raw `.ticks` bytes produced per exchange per
    /// calendar day for a liquid pair (binance/bybit monthly aggTrades for a
    /// top pair run ~1-2 GiB/month ≈ 30-70 MiB/day; we size for the worst
    /// liquid pair). Used by the pre-flight guard to project the monthly peak.
    pub bytes_per_exchange_day: u64,
    /// Safety factor applied to free space in the headroom guard: the run
    /// aborts unless `projected_peak <= free_bytes * safety_factor`. `< 1.0`
    /// leaves a margin (e.g. 0.8 = require 25% headroom above the projection).
    pub headroom_safety_factor: f64,
}

impl Default for BackfillDiskYml {
    fn default() -> Self {
        // Defaults sized for the launch universe (binance/bybit liquid pairs).
        // ~70 MiB/exch/day is a conservative upper bound for the heaviest
        // monthly aggTrades; safety_factor 0.8 keeps 20% slack on free space.
        Self {
            bytes_per_exchange_day: 70 * 1024 * 1024,
            headroom_safety_factor: 0.8,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The on-chain decay: a finite, non-negative trigger and a floor in [0, 1]; anything else refuses at boot.
    #[test]
    fn twap_decay_bounds_are_validated() {
        let ok = PerpLegsYml::default();
        ok.validate().unwrap();
        let with = |bps: f64, floor: f64| PerpLegsYml { twap_decay_bps: bps, twap_decay_floor: floor, ..PerpLegsYml::default() };
        with(25.0, 0.3).validate().unwrap();
        with(0.0, 0.0).validate().unwrap();
        with(25.0, 1.0).validate().unwrap();
        for (bps, floor) in [(-1.0, 0.3), (f64::NAN, 0.3), (f64::INFINITY, 0.3), (25.0, 1.5), (25.0, -0.1), (25.0, f64::NAN), (25.0, f64::INFINITY)] {
            assert!(with(bps, floor).validate().is_err(), "bps {bps} floor {floor} must refuse");
        }
    }

    /// Per-asset lead/lag: unlisted = 0; overrides resolve; the agree gate needs 2 distinct venues once on.
    #[test]
    fn perp_lead_lag_table_and_agree_gate() {
        let y = "enabled: false\nshadow: true\nvenues: [va, vb]\nlead_lag: {AAA: {lambda: 0.3, max_share: 0.3, max_dev_bps: 30}, BBB: {lambda: 0}}\nagree: {venues: [va, vb], max_gap_bps: 3}\n";
        let c: PerpLegsYml = serde_yml::from_str(y).unwrap();
        c.validate().unwrap();
        assert_eq!((c.agree.lead_min_fresh, c.agree.lead_gap_k, c.agree.lead_window_ms, c.agree.lead_sigma_ewma_s), (1, 0.5, 2_000, 180));
        assert_eq!(c.agree.lead_sigma_floor_bps, 1.0);
        assert_eq!(c.agree.k_for("CR"), PerpLeadKYml::default(), "class defaults are the CR K row");
        let mut badwindow = c.clone();
        badwindow.agree.lead_window_ms = 0;
        assert!(badwindow.validate().is_err(), "a zero return window is refused");
        let mut badk = c.clone();
        badk.agree.lead_k.insert("CR".into(), PerpLeadKYml { k_out: 1.0, k_dev: 3.0, ..PerpLeadKYml::default() });
        assert!(badk.validate().is_err(), "k_out < k_dev would drop every venue");
        let mut toomany = c.clone();
        toomany.agree.lead_min_fresh = 3;
        assert!(toomany.validate().is_err(), "min_fresh cannot exceed the venues");
        assert_eq!(c.lead_of("aaa"), (0.3, 0.3, 30.0));
        assert_eq!(c.lead_of("BBB").0, 0.0);
        assert_eq!(c.lead_of("ZZZ"), (0.0, c.max_share, c.max_dev_bps), "unlisted = off, class values");
        let mut one = c.clone();
        one.agree.venues = vec!["va".into(), "va".into()];
        assert!(one.validate().is_err(), "one venue alone may never move a mark");
        let mut off = one.clone();
        off.lead_lag.clear();
        off.validate().unwrap();
        let mut bad = c.clone();
        bad.agree.venues.push("vc".into());
        assert!(bad.validate().is_err(), "agree venue outside venues");
        let mut lower = c.clone();
        lower.lead_lag.insert("aaa".into(), PerpLeadYml::default());
        assert!(lower.validate().is_err());
        let mut wide = c.clone();
        wide.lead_lag.get_mut("AAA").unwrap().max_dev_bps = Some(c.basis.reset_bps + 1.0);
        assert!(wide.validate().is_err(), "band above reset_bps");
        let mut lam = c;
        lam.lead_lag.get_mut("AAA").unwrap().lambda = 1.5;
        assert!(lam.validate().is_err());
    }

    /// Lead-only venues: below the size floors a listed perp of a `lead_venues` venue still leads (lambda > 0),
    /// spread and listing age still apply, a class leg stays a class leg, and the venue counts as surveyed.
    #[test]
    fn perp_lead_only_venues() {
        let y = "enabled: true\nvenues: [va, vb]\nlead_lag: {AAA: {lambda: 0.2, lead_venues: [vc, vb]}, BBB: {lambda: 0, lead_venues: [vc]}}\nagree: {venues: [va, vb]}\n";
        let c: PerpLegsYml = serde_yml::from_str(y).unwrap();
        c.validate().unwrap();
        assert_eq!(c.lead_only_max_share, 0.2);
        assert_eq!(c.all_venues(), ["va", "vb", "vc"]);
        assert!(c.is_venue("vc") && !c.is_venue("vd"));
        let now = 1_796_000_000u64;
        let row = |venue: &str, pair: &str, vol: f64, oi: f64, spread: f64, age_d: u64| crate::weights_schema::PerpMarket {
            provider: venue.into(),
            pair: pair.into(),
            vol_usd: vol,
            oi_usd: Some(oi),
            listed_at: Some(now - age_d * 86_400),
            spread_bps: Some(spread),
            funding_interval_h: Some(8.0),
            next_funding_ms: Some(0),
        };
        let med = Some(1.0e6);
        // Thin OKX-like row: below the volume and OI floors, tight spread: lead-only, not a class leg.
        let thin = row("vc", "AAA/USDT", 4.4e6, 1.8e6, 1.2, 400);
        assert!(!c.class_eligible(&thin, med, now) && c.lead_only(&thin, now) && c.eligible(&thin, med, now));
        // A class venue below its floors, listed as lead-only for this asset (Bybit MON): lead-only.
        let vb = row("vb", "AAA/USDT", 3.0e6, 4.7e6, 12.0, 400);
        assert!(!c.class_eligible(&vb, med, now) && c.lead_only(&vb, now));
        // Wide spread (Bitget MON, 25 bp) or a young listing: never.
        assert!(!c.eligible(&row("vc", "AAA/USDT", 2.0e5, 1.0e6, 25.0, 400), med, now));
        assert!(!c.eligible(&row("vc", "AAA/USDT", 4.4e6, 1.8e6, 1.2, 3), med, now));
        // Lambda 0 or another asset: the venue is not lead-only there.
        assert!(!c.lead_only(&row("vc", "BBB/USDT", 4.4e6, 1.8e6, 1.2, 400), now));
        assert!(!c.lead_only(&row("vc", "CCC/USDT", 4.4e6, 1.8e6, 1.2, 400), now));
        // A class-eligible row stays a class leg (the class path decides first).
        let big = row("va", "AAA/USDT", 4.0e7, 5.0e6, 2.0, 400);
        assert!(c.class_eligible(&big, med, now) && !c.lead_only(&big, now));
        // A lead factor may name a lead-only venue; a repeated lead venue or a share outside (0, 0.5] is refused.
        let mut f = c.clone();
        f.lead.insert("vc".into(), 0.5);
        f.validate().unwrap();
        let mut rep = c.clone();
        rep.lead_lag.get_mut("AAA").unwrap().lead_venues.push("vc".into());
        assert!(rep.validate().is_err());
        for s in [0.0, 0.51, f64::NAN] {
            let mut x = c.clone();
            x.lead_only_max_share = s;
            assert!(x.validate().is_err(), "share {s}");
        }
    }

    /// An old image (no `coalesce_ms` field) must keep booting on a config that carries it:
    /// `CexsYml` ignores unknown keys, so the key may ship ahead of the image.
    #[test]
    fn cexs_coalesce_ms_parses_and_unknown_keys_are_ignored() {
        let c = serde_yml::from_str::<CexsYml>("coalesce_ms: 5").unwrap();
        assert_eq!(c.coalesce_ms, Some(5));
        assert!(serde_yml::from_str::<CexsYml>("some_future_key: 1").is_ok());
        assert_eq!(serde_yml::from_str::<CexsYml>("{}").unwrap().coalesce_ms, None);
    }

    #[test]
    fn coalesce_ms_checked_bounds() {
        let c = |v: Option<u64>| CexsYml { coalesce_ms: v, ..Default::default() };
        assert!(c(None).coalesce_ms_checked(200).is_err());
        assert!(c(Some(0)).coalesce_ms_checked(200).is_err());
        assert_eq!(c(Some(1)).coalesce_ms_checked(200).unwrap(), 1);
        assert_eq!(c(Some(200)).coalesce_ms_checked(200).unwrap(), 200);
        assert!(c(Some(201)).coalesce_ms_checked(200).is_err());
    }

    /// The grid may not be finer than the aggregation cycle (the forwarder cannot resolve it) nor
    /// coarser than the timer it replaces; absent = that timer, so an old ConfigMap keeps today's
    /// cadence instead of failing to boot.
    #[test]
    fn reaffirm_ms_checked_bounds_and_default() {
        let c = |v: Option<u64>| CexsYml { reaffirm_ms: v, ..Default::default() };
        assert_eq!(c(None).reaffirm_ms_checked(200).unwrap(), DEFAULT_REAFFIRM_MS);
        assert!(c(Some(199)).reaffirm_ms_checked(200).is_err());
        assert_eq!(c(Some(200)).reaffirm_ms_checked(200).unwrap(), 200);
        assert_eq!(c(Some(DEFAULT_REAFFIRM_MS)).reaffirm_ms_checked(200).unwrap(), DEFAULT_REAFFIRM_MS);
        assert!(c(Some(DEFAULT_REAFFIRM_MS + 1)).reaffirm_ms_checked(200).is_err());
        // A cycle at or above the old timer: the default follows the cycle, never below its floor.
        assert_eq!(c(None).reaffirm_ms_checked(1_000).unwrap(), 1_000);
        assert_eq!(c(Some(1_000)).reaffirm_ms_checked(1_000).unwrap(), 1_000);
    }

    #[test]
    fn z_gate_defaults_when_absent_and_rejects_typos() {
        let d = serde_yml::from_str::<OraclesYml>("aggregation_interval_ms: 250").unwrap().z_gate;
        assert_eq!((d.threshold, d.min_sd_bps), (4.0, 2.0));
        assert_eq!(d.min_sd(100.0), 100.0 * 2e-4, "default floor is the old constant");
        let z = serde_yml::from_str::<OraclesYml>("z_gate: {min_sd_bps: 3.5}").unwrap().z_gate;
        assert_eq!((z.threshold, z.min_sd_bps), (4.0, 3.5));
        assert!(serde_yml::from_str::<OraclesYml>("z_gate: {treshold: 4.0}").is_err());
    }

    #[test]
    fn z_gate_bounds_are_enforced() {
        let z = |y: &str| serde_yml::from_str::<OraclesYml>(y).unwrap().z_gate.validate();
        assert!(ZGateYml::default().validate().is_ok());
        assert!(z("aggregation_interval_ms: 250").is_ok());
        assert!(z("z_gate: {threshold: 20, min_sd_bps: 2.5}").is_ok(), "exactly 50 bp");
        assert!(z("z_gate: {threshold: 0.5, min_sd_bps: 100}").is_ok(), "exactly 50 bp");
        assert!(z("z_gate: {threshold: 4, min_sd_bps: 0.1}").is_ok(), "lower bound");
        for bad in [
            "z_gate: {threshold: 0}",
            "z_gate: {min_sd_bps: 0}",
            "z_gate: {min_sd_bps: 0.09}",
            "z_gate: {threshold: 4, min_sd_bps: 12.6}",
            "z_gate: {threshold: 20, min_sd_bps: 2.6}",
            "z_gate: {threshold: 1, min_sd_bps: 100}",
            "z_gate: {threshold: -1}",
            "z_gate: {min_sd_bps: -0.5}",
            "z_gate: {threshold: 20.1}",
            "z_gate: {min_sd_bps: 100.1}",
            "z_gate: {threshold: .nan}",
            "z_gate: {min_sd_bps: .nan}",
            "z_gate: {threshold: .inf}",
        ] {
            assert!(z(bad).is_err(), "{bad}");
        }
    }

    /// Raw serde bypasses `validate`; `PipelineYml::load` is the production path.
    #[test]
    fn pegged_carry_needs_positive_ordered_windows() {
        let ok = |lone_ms, multi_ms| PeggedCarryYml { lone_ms, multi_ms, tol_bp: 1.5, zero_bp: 5.0 }.validate().is_ok();
        assert!(ok(5_000, 60_000) && ok(5_000, 5_000));
        assert!(!ok(0, 60_000) && !ok(9, 5));
        let bp = |tol_bp, zero_bp| PeggedCarryYml { lone_ms: 1, multi_ms: 2, tol_bp, zero_bp }.validate().is_ok();
        assert!(bp(1.5, 5.0) && !bp(0.0, 5.0) && !bp(5.0, 5.0) && !bp(1.0, f64::NAN));
        assert!(serde_yml::from_str::<PeggedCarryYml>("{lone_ms: 1}").is_err());
    }

    #[test]
    fn load_rejects_a_bad_z_gate() {
        let Ok(base) = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../config.yml")) else {
            return; // submodule checked out standalone: no full config to mutate
        };
        let dir = std::env::temp_dir().join(format!("zg-load-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pipeline.yml");
        let load = |z: &str| {
            std::fs::write(&path, base.replacen("\noracles:\n", &format!("\noracles:\n  z_gate: {z}\n"), 1)).unwrap();
            PipelineYml::load(&path)
        };
        assert!(load("{threshold: 4, min_sd_bps: 2}").is_ok());
        for bad in ["{min_sd_bps: 0.01}", "{threshold: 20, min_sd_bps: 50}", "{threshold: 0}"] {
            let err = format!("{:#}", load(bad).unwrap_err());
            assert!(err.contains("z_gate"), "{bad}: {err}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The deployed `config.yml` must actually reach `StorageYml`. These two keys
    /// sat in the YAML with no field behind them, so serde dropped them and the
    /// file asserted a storage policy the code never applied. Parse the REAL
    /// file, not a fixture: a fixture would have passed the whole time.
    #[test]
    fn repo_config_storage_quote_is_load_bearing() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config.yml");
        let Ok(raw) = std::fs::read_to_string(path) else {
            return; // submodule checked out standalone: nothing to pin
        };
        let y: PipelineYml = serde_yml::from_str(&raw).expect("config.yml parses");
        let storage = y.cexs.storage;
        assert_eq!(
            storage.storage_quote.as_deref(),
            Some("USD"),
            "config.yml declares storage_quote but StorageYml did not read it"
        );
        assert_eq!(storage.storage_quote_for("BTC"), "USD");
        // Overrides are home-currency instruments only: no crypto asset.
        for asset in storage.storage_quote_overrides.keys() {
            assert!(!y.cexs.assets.iter().any(|a| a.eq_ignore_ascii_case(asset)), "{asset} is a crypto asset");
        }
        assert_eq!(storage.storage_quote_for("GER40"), "EUR");
    }

    /// U3/U4 grammar: an absolute share, a derived leg with its defaults, a
    /// perp venue leg, and the shipped rows.
    #[test]
    fn parity_leg_share_and_multiplier_parse() {
        let y: StorageYml = serde_yml::from_str(concat!(
            "parity_legs:\n",
            "  XAUT: [{pair: XAU/USD, share: 0.35, max_dev_bps: 60, multiplier: {learn: rolling_common, window_h: 24, cap_bps: 100, ref: survey}}]\n",
            "  QQQ: [{pair: NDX/USD, multiplier: {learn: daily_open_vwap, window_h: 6.5, seed: 0.024339}},\n",
            "        {pair: QQQ/USDT:PERP, provider: binance_futures, weight: 0.5}]\n",
        ))
        .expect("parse");
        let xau = &y.parity_legs["XAUT"][0];
        assert_eq!(xau.share, Some(0.35));
        assert_eq!(xau.weight, 1.0);
        let m = xau.multiplier.unwrap();
        assert_eq!(
            (m.learn, m.reference),
            (LearnWindow::RollingCommon, BasisRef::Survey)
        );
        assert_eq!(
            (
                m.min_overlap_min,
                m.cap_bps,
                m.reset_bps,
                m.max_stale_h,
                m.seed
            ),
            (60, 100.0, 30.0, 96.0, 1.0)
        );
        let q = &y.parity_legs["QQQ"];
        let m = q[0].multiplier.unwrap();
        assert_eq!(
            (m.learn, m.reference, m.cap_bps),
            (LearnWindow::DailyOpenVwap, BasisRef::Relay, 300.0)
        );
        assert!((m.seed - 0.024339).abs() < 1e-12);
        assert_eq!((q[1].pair.as_str(), q[1].weight), ("QQQ/USDT:PERP", 0.5));

        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config.yml");
        if let Ok(raw) = std::fs::read_to_string(path) {
            let y: PipelineYml = serde_yml::from_str(&raw).expect("config.yml parses");
            let legs = &y.cexs.storage.parity_legs;
            assert_eq!(legs["XAUT"][0].share, Some(0.35));
            assert_eq!(y.cexs.concentration, crate::tdwap::Concentration::default());
            assert!(
                legs.values()
                    .flatten()
                    .all(|l| !l.pair.starts_with("QQQB") && !l.pair.starts_with("SPYB")),
                "wrappers are survey markets of the ETF, never a leg"
            );
            for a in ["QQQ", "SPY"] {
                assert!(
                    legs[a].iter().any(|l| l.multiplier.is_some()),
                    "{a} needs its index-derived leg"
                );
            }
        }
    }

    fn cal() -> CalibrationYml {
        CalibrationYml {
            target_bpd: 300.0,
            rolling_window_days: 365,
            min_window_days: 30,
            bracket_max_iters: 12,
            accept_tol: 0.05,
            mult_bounds: [0.05, 4.0],
            target_bpd_overrides: BTreeMap::from([("USDC/USDT".to_string(), 50.0)]),
            target_bpd_by_class: BTreeMap::from([("crypto_stable".to_string(), 50.0)]),
            renko_k_overrides: BTreeMap::new(),
        }
    }

    /// Minimal `signed_quotes:` yaml with whatever σ keys the case needs.
    fn signed_yml(sigma_keys: &str) -> SignedQuotesYml {
        let y = format!(
            "oracle: \"0x0000000000000000000000000000000000000000\"\n\
             chain_id: 143\n\
             min_interval_ms: 5\n\
             mark_max_age_ms: 500\n\
             min_accepted_providers: 2\n\
             min_composite_freshness_bps: 500\n\
             quorum: 2\n\
             feeds: []\n{sigma_keys}"
        );
        serde_yml::from_str::<SignedQuotesYml>(&y).expect("signed_quotes parses")
    }

    #[test]
    fn sigma_alias_both_keys_absent_is_the_default_blend() {
        assert_eq!(
            signed_yml("").sigma_windows(),
            crate::mtf::MtfWindows::default()
        );
        assert_eq!(
            signed_yml("").sigma_windows().windows_min,
            crate::mtf::DEFAULT_SIGMA_WINDOWS_MIN.to_vec()
        );
    }

    /// THE rollout-safety property: an UNMIGRATED ConfigMap must still parse
    /// (`deny_unknown_fields` would otherwise crashloop the new image) and must
    /// reproduce the pre-MTF single-window σ exactly — one leg of 48 x 30 m.
    #[test]
    fn sigma_alias_alone_reproduces_the_single_window_path() {
        let w = signed_yml("sigma_lookback_bars: 48\n").sigma_windows();
        assert_eq!(w.windows_min, vec![48 * SIGMA_BAR_MIN]);
        assert_eq!(w.weights, vec![1.0]);
        assert_eq!(
            w.bars(SIGMA_BAR_MIN),
            vec![48],
            "48 bars, exactly as before"
        );
        assert_eq!(w.max_bars(SIGMA_BAR_MIN), 48);
        // One leg at weight 1 IS that leg: the blend is the identity, so σ is
        // numerically identical to the old single-window Parkinson value.
        let single = 0.0137_f64;
        assert_eq!(w.blend(&[Some((single, 1.0))]), Some(single));
    }

    #[test]
    fn sigma_windows_min_alone_is_used_verbatim() {
        let w =
            signed_yml("sigma_windows_min:\n  windows_min: [360, 2880]\n  weights: [2.0, 1.0]\n")
                .sigma_windows();
        assert_eq!(w.windows_min, vec![360, 2_880]);
        assert_eq!(w.weights, vec![2.0, 1.0]);
    }

    /// Per-feed σ leg keys parse (serde aliases included) and resolve per leg.
    #[test]
    fn sigma_leg_overrides_parse_and_resolve() {
        let parse = |feeds: &str| -> SignedQuotesYml {
            let y = format!(
                "oracle: \"0x0000000000000000000000000000000000000000\"\n\
                 chain_id: 143\n\
                 min_interval_ms: 5\n\
                 mark_max_age_ms: 500\n\
                 min_accepted_providers: 2\n\
                 min_composite_freshness_bps: 500\n\
                 quorum: 2\n\
                 feeds:\n{feeds}"
            );
            serde_yml::from_str::<SignedQuotesYml>(&y).expect("signed_quotes parses")
        };
        let y = parse(
            "  - { symbol: BTC-USDC, cosign_tolerance_bps: 2.0, sigma_estimators: [yz, gk, parkinson], sigma_bar_min: [5, 30, 30] }\n",
        );
        assert_eq!(y.feeds.len(), 1);
        let f = &y.feeds[0];
        assert!(f.has_sigma_leg_overrides());
        assert_eq!(
            f.sigma_estimators,
            Some(vec![
                crate::vol_estimator::SigmaEstimator::Yz,
                crate::vol_estimator::SigmaEstimator::Gk,
                crate::vol_estimator::SigmaEstimator::Parkinson,
            ])
        );
        assert_eq!(f.sigma_bar_min, Some(vec![5, 30, 30]));
        // Long spellings alias to the same variants.
        let y2 = parse(
            "  - { symbol: BTC-USDC, cosign_tolerance_bps: 2.0, sigma_estimators: [yang_zhang, garman_klass] }\n",
        );
        assert_eq!(
            y2.feeds[0].sigma_estimators,
            Some(vec![
                crate::vol_estimator::SigmaEstimator::Yz,
                crate::vol_estimator::SigmaEstimator::Gk,
            ])
        );
        // Undeclared keys fall back to all-Parkinson on the 30 m bar.
        let legs = resolve_sigma_legs(&crate::mtf::DEFAULT_SIGMA_WINDOWS_MIN, None, None);
        assert_eq!(legs.len(), 3);
        assert!(legs.iter().all(|l| l.estimator
            == crate::vol_estimator::SigmaEstimator::Parkinson
            && l.bar_min == SIGMA_BAR_MIN));
        // Declared widths and estimators land on the matching legs.
        let legs = resolve_sigma_legs(
            &crate::mtf::DEFAULT_SIGMA_WINDOWS_MIN,
            f.sigma_estimators.as_deref(),
            f.sigma_bar_min.as_deref(),
        );
        assert_eq!(legs[0].bar_min, 5);
        assert_eq!(legs[0].estimator, crate::vol_estimator::SigmaEstimator::Yz);
        assert_eq!(legs[1].estimator, crate::vol_estimator::SigmaEstimator::Gk);
        assert_eq!(
            legs[2].estimator,
            crate::vol_estimator::SigmaEstimator::Parkinson
        );
        // A feed without the keys declares no override.
        let plain = parse("  - { symbol: BTC-USDC, cosign_tolerance_bps: 2.0 }\n");
        assert!(!plain.feeds[0].has_sigma_leg_overrides());
    }
    #[test]
    fn sigma_windows_min_wins_when_both_keys_are_present() {
        let c = signed_yml(
            "sigma_lookback_bars: 48\nsigma_windows_min:\n  windows_min: [60, 1440, 10080]\n",
        );
        assert!(c.has_stale_sigma_alias(), "loader must WARN on this file");
        assert_eq!(
            c.sigma_windows().windows_min,
            crate::mtf::DEFAULT_SIGMA_WINDOWS_MIN.to_vec()
        );
    }

    #[test]
    fn classed_resolution_order() {
        let c = cal();
        // 1. explicit per-pair override wins over everything.
        assert_eq!(
            c.target_for_pair_classed("USDC/USDT", "crypto_stable"),
            50.0
        );
        // 2. no override, but class default applies — the whole point: a stable
        //    pair NOT in the override list still gets 50 by class detection.
        assert_eq!(
            c.target_for_pair_classed("FDUSD/USDT", "crypto_stable"),
            50.0
        );
        // 3. no override, no class default → flat default.
        assert_eq!(c.target_for_pair_classed("BTC/USDT", "crypto_major"), 300.0);
        // unclassified bucket also falls back to flat default.
        assert_eq!(c.target_for_pair_classed("FOO/BAR", "default"), 300.0);
    }

    /// EURC/USDC (2026-07-21): classify_ticker (asset_class.rs) wrongly buckets
    /// it `crypto_stable` (EURC ∈ cexs.pegged, CR/CR vs USDC) even though
    /// EURC is EUR-pegged (~1.14), not a $1 peg. The real repo config.yml
    /// carries an explicit per-pair override to force it back to the
    /// FX-appropriate flat tier regardless of the (wrong) class the runtime
    /// detects it as — this is the actual end-to-end proof the override wins.
    #[test]
    fn eurc_usdc_override_beats_wrong_crypto_stable_class_in_real_config() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.yml");
        let pl = PipelineYml::load(&root).expect("parse repo config.yml");
        assert_eq!(
            pl.series
                .calibration
                .target_for_pair_classed("EURC/USDC", "crypto_stable"),
            300.0,
            "EURC/USDC must resolve to the FX-appropriate 300bpd tier, not the 50bpd $1-stable tier"
        );
    }

    /// Anchor 24-asset set (2026-07-21): SYRUPUSDC (Maple's yield-bearing
    /// vault share, NAV ≈1.174) deliberately is NOT in `cexs.pegged` (same
    /// reasoning as EURC/SUSDE), so classify_ticker would bucket its /USDT and
    /// /USDC crosses `crypto_alt` (no class default, flat 300bpd) without the
    /// explicit override. AUSD (Agora Dollar) IS in `cexs.pegged`, so its
    /// (CR,FX) /USD leg needs the same explicit-override treatment U/USDG/USDF/
    /// USDTB/BFUSD all needed — class detection never fires for a CR,FX pair.
    #[test]
    fn syrupusdc_and_ausd_overrides_in_real_config() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.yml");
        let pl = PipelineYml::load(&root).expect("parse repo config.yml");
        assert_eq!(
            pl.series
                .calibration
                .target_for_pair_classed("SYRUPUSDC/USDC", "crypto_alt"),
            50.0,
            "SYRUPUSDC/USDC override must win over the crypto_alt default"
        );
        assert_eq!(
            pl.series
                .calibration
                .target_for_pair_classed("SYRUPUSDC/USDT", "crypto_alt"),
            50.0,
            "SYRUPUSDC/USDT override must win over the crypto_alt default"
        );
        assert_eq!(
            pl.series
                .calibration
                .target_for_pair_classed("SYRUPUSDC/USD", "fx_cross"),
            300.0,
            "SYRUPUSDC/USD must stay at the FX-like default - NOT overridden to the $1-stable tier"
        );
        assert_eq!(
            pl.series
                .calibration
                .target_for_pair_classed("AUSD/USD", "fx_cross"),
            50.0,
            "AUSD/USD must resolve to 50bpd via explicit override (same-class fix as U/USD)"
        );
    }

    #[test]
    fn non_classed_helper_unchanged() {
        let c = cal();
        // Legacy path: only the per-pair override map, no class layer.
        assert_eq!(c.target_for_pair("USDC/USDT"), 50.0);
        assert_eq!(c.target_for_pair("FDUSD/USDT"), 300.0); // not in override map
    }

    /// ARCHIVE FALLBACK: `archive_urls` is OPTIONAL. The live signer
    /// ConfigMaps are `deny_unknown_fields` and none of them carries the key,
    /// so a non-defaulted field would crashloop the fleet on the image roll.
    #[test]
    fn archive_urls_is_optional_and_parses() {
        assert!(
            signed_yml("").archive_urls.is_empty(),
            "absent = today's peers-only seed"
        );
        assert_eq!(
            signed_yml("archive_urls: ['http://nxr-svc.nxr.svc.cluster.local']\n").archive_urls,
            vec!["http://nxr-svc.nxr.svc.cluster.local"]
        );
    }

    #[test]
    fn signed_quotes_requires_pinned_peers_and_tight_ms_freshness() {
        let current: SignedQuotesYml = serde_yml::from_str(
            "oracle: '0x1111111111111111111111111111111111111111'\n\
             chain_id: 56\nmin_interval_ms: 5\nmark_max_age_ms: 500\nmin_accepted_providers: 3\n\
             min_composite_freshness_bps: 9000\nquorum: 2\npeers:\n\
               - { url: 'http://signer.internal:8080', signer: '0x2222222222222222222222222222222222222222' }\n\
             feeds:\n  - { symbol: 'BTC-USDC', cosign_tolerance_bps: 2.0 }\n",
        )
        .expect("parse hardened signed_quotes schema");
        assert_eq!(current.min_interval_ms, 5);
        assert_eq!(current.mark_max_age_ms, 500);
        assert_eq!(current.peers.len(), 1);
        assert_eq!(current.feeds[0].cosign_tolerance_bps, 2.0);

        let missing_feed_tolerance = "oracle: '0x1111111111111111111111111111111111111111'\n\
             chain_id: 56\nmin_interval_ms: 5\nmark_max_age_ms: 500\nmin_accepted_providers: 3\n\
             min_composite_freshness_bps: 9000\nquorum: 2\npeers:\n\
               - { url: 'http://signer.internal:8080', signer: '0x2222222222222222222222222222222222222222' }\n\
             feeds:\n  - { symbol: 'BTC-USDC' }\n";
        assert!(
            serde_yml::from_str::<SignedQuotesYml>(missing_feed_tolerance).is_err(),
            "every feed must explicitly set cosign_tolerance_bps"
        );

        let legacy = "oracle: '0x1111111111111111111111111111111111111111'\n\
                      chain_id: 56\nmark_max_age_s: 120\nmin_accepted_providers: 3\n\
                      min_composite_freshness_bps: 9000\nquorum: 2\n\
                      peers: ['http://signer.internal:8080']\ncosign_tolerance_bps: 25\n\
                      feeds:\n  - { symbol: 'BTC-USDC' }\n";
        assert!(
            serde_yml::from_str::<SignedQuotesYml>(legacy).is_err(),
            "legacy seconds/unpinned-peer config must fail closed"
        );
    }

    /// Light-node mode: opt-in flag + the exact ticker subset it scopes
    /// the aggregator to (every feed symbol, plus each composed feed's legs).
    /// The repo `config.yml` must actually carry the MINUTE-based windows: a
    /// serde default would silently paper over a stale `_days` key.
    #[test]
    fn repo_config_declares_vol_windows_in_minutes() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.yml");
        let pl = PipelineYml::load(&root).expect("parse repo config.yml");
        assert_eq!(
            pl.series.vol.sigma_blend_windows_min.windows_min,
            vec![20_160, 86_400, 259_200],
            "14 d / 60 d / 180 d expressed in minutes"
        );
    }

    /// Retention must be DERIVED so that the longest configured σ leg can
    /// actually fill: a leg the retention cannot feed is a σ that silently
    /// degrades forever.
    #[test]
    fn bars_retention_covers_the_longest_window() {
        let base: SignedQuotesYml = serde_yml::from_str(
            "oracle: '0x1111111111111111111111111111111111111111'\n\
             chain_id: 1\nmin_interval_ms: 5\nmark_max_age_ms: 500\nmin_accepted_providers: 1\n\
             min_composite_freshness_bps: 500\nquorum: 1\npeers: []\n\
             feeds:\n\
               - { symbol: 'BTC-USDC', cosign_tolerance_bps: 5.0 }\n",
        )
        .expect("parse");
        // Default legs are 6 h / 2 d / 1 w ⇒ longest = 7 d ⇒ 7 + edge day.
        assert_eq!(base.sigma_windows().max_days(SIGMA_BAR_MIN), 7);
        assert_eq!(base.bars_retention_days(), 8);
        // The INDEX window is untouched: σ never reads it and it is the tree
        // that actually costs disk. Absent key + no role = FULL node, whose
        // retention is the `/v1/bars` contract.
        assert_eq!(base.retention_days, None);
        assert_eq!(base.index_retention_days(), FULL_INDEX_RETENTION_DAYS);

        // A longer leg pulls retention up with it, no second knob to forget.
        let long = SignedQuotesYml {
            sigma_windows_min: Some(crate::mtf::MtfWindows::equal([360u32, 2_880, 17_280])),
            ..base.clone()
        };
        assert_eq!(long.bars_retention_days(), 13, "12 d leg + edge day");

        // A session-traded feed declaring a WIDER calendar scan (its 336 real
        // bars span ~10 calendar days) must widen retention too, or the scan
        // reads shards that were already deleted.
        let mut fx = base.clone();
        fx.feeds[0].sigma_window_bars = Some(480); // 10 d
        assert_eq!(
            fx.bars_retention_days(),
            11,
            "scan horizon wins over the leg"
        );
    }

    /// The derived bar window follows the RAISED bound, not the retired 14-day
    /// wall: a full node's σ leg may legitimately span weeks, and clamping the
    /// derivation at 14 would delete bars the longest leg needs to fill.
    #[test]
    fn derived_bar_window_is_not_capped_at_the_old_light_ceiling() {
        let base: SignedQuotesYml = serde_yml::from_str(
            "oracle: '0x1111111111111111111111111111111111111111'\n\
             chain_id: 1\nmin_interval_ms: 5\nmark_max_age_ms: 500\nmin_accepted_providers: 1\n\
             min_composite_freshness_bps: 500\nquorum: 1\npeers: []\n\
             feeds:\n\
               - { symbol: 'BTC-USDC', cosign_tolerance_bps: 5.0 }\n",
        )
        .expect("parse");
        // 20 d leg ⇒ 20 + edge day, i.e. past the old 14-day ceiling.
        let long = SignedQuotesYml {
            sigma_windows_min: Some(crate::mtf::MtfWindows::equal([360u32, 2_880, 28_800])),
            ..base
        };
        assert_eq!(long.bars_retention_days(), 21);
    }

    #[test]
    fn sign_only_defaults_false_and_signed_symbols_covers_bridge_legs() {
        let sq: SignedQuotesYml = serde_yml::from_str(
            "oracle: '0x1111111111111111111111111111111111111111'\n\
             chain_id: 143\nmin_interval_ms: 5\nmark_max_age_ms: 500\nmin_accepted_providers: 1\n\
             min_composite_freshness_bps: 500\nquorum: 2\npeers:\n\
               - { url: 'http://s.internal:80', signer: '0x2222222222222222222222222222222222222222' }\n\
             feeds:\n\
               - { symbol: 'USDT-USD', cosign_tolerance_bps: 2.0 }\n\
               - { symbol: 'usds-usdc', cosign_tolerance_bps: 2.0 }\n\
               - { symbol: 'ETH-USDC', cosign_tolerance_bps: 5.0 }\n",
        )
        .expect("parse sign_only-absent schema");
        // Opt-in: absent ⇒ false, so full-replica behavior is untouched by default.
        assert!(!sq.sign_only);
        // signed_symbols() = every feed symbol (a composed feed's legs are found
        // via the graph at sign time, not declared), uppercased + deduped.
        let s = sq.signed_symbols();
        assert!(s.contains("USDT-USD"));
        assert!(s.contains("USDS-USDC"), "case-normalized feed symbol");
        assert!(s.contains("ETH-USDC"));
        assert_eq!(s.len(), 3, "USDT-USD + USDS-USDC + ETH-USDC, deduped");

        let on: SignedQuotesYml = serde_yml::from_str(
            "oracle: '0x1111111111111111111111111111111111111111'\n\
             chain_id: 1\nmin_interval_ms: 5\nmark_max_age_ms: 500\nmin_accepted_providers: 2\n\
             min_composite_freshness_bps: 9000\nquorum: 2\nsign_only: true\npeers:\n\
               - { url: 'http://s.internal:80', signer: '0x2222222222222222222222222222222222222222' }\n\
             feeds:\n  - { symbol: 'BTC-USDC', cosign_tolerance_bps: 5.0 }\n",
        )
        .expect("parse explicit sign_only:true");
        assert!(on.sign_only);
    }

    /// Role parsing. The whole point of the key is that an operator can say
    /// READ-ONLY-LIGHT without also flipping the materialisation switch, and
    /// that the old `sign_only: true` ConfigMaps keep meaning what they meant.
    #[test]
    fn role_parses_light_and_full_with_sign_only_as_light_alias() {
        let base = "oracle: '0x1111111111111111111111111111111111111111'\n\
             chain_id: 1\nmin_interval_ms: 5\nmark_max_age_ms: 500\n\
             min_accepted_providers: 1\nquorum: 2\npeers:\n\
               - { url: 'http://s.internal:80', signer: '0x2222222222222222222222222222222222222222' }\n\
             feeds:\n  - { symbol: 'BTC-USDC', cosign_tolerance_bps: 5.0 }\n";
        let parse = |extra: &str| -> SignedQuotesYml {
            serde_yml::from_str(&format!("{base}{extra}")).expect("parse role schema")
        };

        // Neither key: FULL, today's behaviour, and no sweep armed.
        let none = parse("");
        assert_eq!(none.node_role(), NodeRole::Full);
        assert!(none.role.is_none());
        assert!(
            !none.sweep_armed(),
            "an unconfigured node must not start pruning"
        );
        assert_eq!(none.history_upstream(), None);

        assert_eq!(parse("role: light\n").node_role(), NodeRole::Light);
        assert_eq!(parse("role: full\n").node_role(), NodeRole::Full);

        // The alias: an old ConfigMap keeps its role, and still does NOT prune.
        let alias = parse("sign_only: true\n");
        assert_eq!(alias.node_role(), NodeRole::Light);
        assert!(!alias.sweep_armed(), "upgrading a sign_only signer must not arm a sweep");
        assert!(!parse("role: light\n").sweep_armed());
        assert!(parse("sign_only: true\nretention_days: 3\n").sweep_armed());
        assert_eq!(
            alias.index_retention_days(),
            LIGHT_INDEX_RETENTION_DAYS,
            "light keeps the 1-day index floor, the tree that costs the disk"
        );

        // role WINS over a contradicting alias, and the loader says so.
        let both = parse("role: full\nsign_only: true\n");
        assert_eq!(both.node_role(), NodeRole::Full);
        assert!(both.has_role_alias_conflict());
        assert!(!parse("role: light\n").has_role_alias_conflict());

        // An unknown role is a LOAD error, not a silent fallback to full.
        let bad = serde_yml::from_str::<SignedQuotesYml>(&format!("{base}role: lite\n"));
        let msg = bad.expect_err("unknown role must be rejected").to_string();
        assert!(
            msg.contains("unknown variant") && msg.contains("light"),
            "error must name the accepted values, got: {msg}"
        );
    }

    /// A full node keeps the published contract by default; a named retention
    /// always wins and is what arms the sweep.
    #[test]
    fn retention_defaults_follow_role_and_enable_the_sweep() {
        let base = "oracle: '0x1111111111111111111111111111111111111111'\n\
             chain_id: 1\nmin_interval_ms: 5\nmark_max_age_ms: 500\n\
             min_accepted_providers: 1\nquorum: 2\npeers:\n\
               - { url: 'http://s.internal:80', signer: '0x2222222222222222222222222222222222222222' }\n\
             feeds:\n  - { symbol: 'BTC-USDC', cosign_tolerance_bps: 5.0 }\n";
        let parse = |extra: &str| -> SignedQuotesYml {
            serde_yml::from_str(&format!("{base}{extra}")).expect("parse retention schema")
        };
        assert_eq!(parse("").index_retention_days(), FULL_INDEX_RETENTION_DAYS);
        let explicit = parse("retention_days: 400\n");
        assert_eq!(explicit.index_retention_days(), 400);
        assert!(
            explicit.sweep_armed(),
            "naming a retention on a full node is the opt-in to pruning"
        );
        assert_eq!(
            parse("role: light\nretention_days: 14\n").index_retention_days(),
            14
        );
        // A full node's BAR window follows its retention, never the σ
        // derivation: the sweep must not cut a year of `.s10` to two weeks.
        let full = parse("retention_days: 365\n");
        assert_eq!(full.sweep_bars_days(), 365);
        // A light node's bars exist to fill σ, so the derivation IS the window.
        let light = parse("role: light\nretention_days: 14\n");
        assert_eq!(light.sweep_bars_days(), light.bars_retention_days());
        assert_eq!(light.bars_retention_days(), 8, "default σ legs");
    }

    /// The valve's two switches are OFF unless named: a config that lands with
    /// no opinion must never bypass a safety check or silently refuse to prune.
    #[test]
    fn retention_valve_keys_default_off_and_parse() {
        let base = "oracle: '0x1111111111111111111111111111111111111111'\n\
             chain_id: 1\nmin_interval_ms: 5\nmark_max_age_ms: 500\n\
             min_accepted_providers: 1\nquorum: 2\npeers:\n\
               - { url: 'http://s.internal:80', signer: '0x2222222222222222222222222222222222222222' }\n\
             feeds:\n  - { symbol: 'BTC-USDC', cosign_tolerance_bps: 5.0 }\n";
        let bare: SignedQuotesYml = serde_yml::from_str(base).expect("parse without valve keys");
        assert!(!bare.retention_force);
        assert!(!bare.retention_dry_run);
        let armed: SignedQuotesYml = serde_yml::from_str(&format!(
            "{base}retention_days: 365\nretention_force: true\nretention_dry_run: true\n"
        ))
        .expect("parse with valve keys");
        assert!(armed.retention_force);
        assert!(armed.retention_dry_run);
    }

    /// `history_url` is base-URL only, normalised to "absent" when empty.
    #[test]
    fn history_url_is_optional_and_trimmed() {
        let base = "oracle: '0x1111111111111111111111111111111111111111'\n\
             chain_id: 1\nmin_interval_ms: 5\nmark_max_age_ms: 500\n\
             min_accepted_providers: 1\nquorum: 2\npeers:\n\
               - { url: 'http://s.internal:80', signer: '0x2222222222222222222222222222222222222222' }\n\
             feeds:\n  - { symbol: 'BTC-USDC', cosign_tolerance_bps: 5.0 }\n";
        let bare: SignedQuotesYml = serde_yml::from_str(base).expect("parse without history_url");
        assert_eq!(bare.history_upstream(), None);
        let set: SignedQuotesYml = serde_yml::from_str(&format!(
            "{base}history_url: '  http://nxr-archive.nxr.svc:8080 '\n"
        ))
        .expect("parse with history_url");
        assert_eq!(
            set.history_upstream(),
            Some("http://nxr-archive.nxr.svc:8080")
        );
        let empty: SignedQuotesYml =
            serde_yml::from_str(&format!("{base}history_url: ''\n")).expect("parse empty");
        assert_eq!(empty.history_upstream(), None);
    }

    /// PART B4 (2026-06-09): the per-pair forced-k escape hatch. The calibrator
    /// binary short-circuits the fit when `renko_k_overrides` has the pair AND
    /// the k is in `[K_FLOOR, K_MAX_SAFETY]` (no upper market ceiling — operator
    /// directive: "K should not have a max"). This pins the field's
    /// deserialization + the exact bounds predicate the binary applies.
    #[test]
    fn renko_k_override_short_circuits_fit() {
        use crate::renko::{K_FLOOR, K_MAX_SAFETY};
        // Field deserializes from YAML and defaults to empty when absent.
        // "BIG/HI": 9.0 is now ACCEPTED (above the old 4.0 wall, below safety cap).
        let y: CalibrationYml = serde_yml::from_str(
            "target_bpd: 300\nrolling_window_days: 365\nmin_window_days: 30\n\
             bracket_max_iters: 12\naccept_tol: 0.05\nmult_bounds: [0.05, 4.0]\n\
             renko_k_overrides:\n  \"BTC/USDT\": 0.42\n  \"BAD/LOW\": 0.001\n  \"BIG/HI\": 9.0\n",
        )
        .expect("parse CalibrationYml with renko_k_overrides");

        // Present + in-bounds ⇒ the binary emits this k and skips the fit.
        let forced = y.renko_k_overrides.get("BTC/USDT").copied();
        assert_eq!(forced, Some(0.42));
        assert!(
            (K_FLOOR..=K_MAX_SAFETY).contains(&forced.unwrap()),
            "in-bounds override short-circuits"
        );

        // Below K_FLOOR is still ignored (the floor is preserved).
        assert!(
            !(K_FLOOR..=K_MAX_SAFETY).contains(&y.renko_k_overrides["BAD/LOW"]),
            "below K_FLOOR ignored"
        );
        // Above the OLD 4.0 ceiling is now ACCEPTED (no upper market cap).
        assert!(
            (K_FLOOR..=K_MAX_SAFETY).contains(&y.renko_k_overrides["BIG/HI"]),
            "k above old 4.0 wall now accepted"
        );

        // Absent pair ⇒ no override ⇒ normal fit path.
        assert!(!y.renko_k_overrides.contains_key("ETH/USDT"));

        // Default (field omitted) ⇒ empty map.
        let c = cal();
        assert!(c.renko_k_overrides.is_empty());
    }

    /// Lean calibration field set (2026-06-10, `docs/renko-methodology.md`):
    /// the new `rolling_window_days` / `accept_tol` / `bracket_max_iters` parse,
    /// the legacy `max_rounds`/`tolerance` keys still deserialize via serde
    /// `alias` (forward-compat with un-migrated yml), and omitted fields take the
    /// documented defaults (365 / 0.05 / 12).
    #[test]
    fn lean_calibration_fields_parse_with_defaults_and_aliases() {
        // New canonical keys.
        let y: CalibrationYml = serde_yml::from_str(
            "target_bpd: 300\nrolling_window_days: 365\nmin_window_days: 30\n\
             bracket_max_iters: 12\naccept_tol: 0.05\nmult_bounds: [0.05, 4.0]\n",
        )
        .expect("parse lean CalibrationYml");
        assert_eq!(y.rolling_window_days, 365);
        assert_eq!(y.bracket_max_iters, 12);
        assert!((y.accept_tol - 0.05).abs() < 1e-12);

        // Legacy aliases: an un-migrated yml using `max_rounds` / `tolerance`
        // still deserializes into the renamed fields.
        let legacy: CalibrationYml = serde_yml::from_str(
            "target_bpd: 300\nrolling_window_days: 365\nmin_window_days: 30\n\
             max_rounds: 20\ntolerance: 0.08\nmult_bounds: [0.05, 4.0]\n",
        )
        .expect("parse legacy-aliased CalibrationYml");
        assert_eq!(
            legacy.bracket_max_iters, 20,
            "max_rounds aliases bracket_max_iters"
        );
        assert!(
            (legacy.accept_tol - 0.08).abs() < 1e-12,
            "tolerance aliases accept_tol"
        );

        // Omitted optional fields → documented defaults.
        let minimal: CalibrationYml =
            serde_yml::from_str("target_bpd: 300\nmin_window_days: 30\nmult_bounds: [0.05, 4.0]\n")
                .expect("parse minimal CalibrationYml");
        assert_eq!(minimal.rolling_window_days, 365);
        assert_eq!(minimal.bracket_max_iters, 12);
        assert!((minimal.accept_tol - 0.05).abs() < 1e-12);
    }

    #[test]
    fn onchain_located_legs_join_the_relay_roster() {
        let mut y: PipelineYml = serde_yml::from_str(
            "series:\n  renko: { min_pct: 0.001 }\n\
             \x20 vol: { ema_period: 1, winsorize_pct: [0.05, 0.95], winsorize_min_samples: 1 }\n\
             \x20 calibration: { target_bpd: 300, min_window_days: 30, mult_bounds: [0.05, 4.0] }\n\
             \x20 pipeline: { bootstrap_days: 1 }\n\
             onchain:\n  min_legs: 2\n  pools:\n\
             \x20   - { asset: mUSD, chain: monad, dex: u, kind: v3, base: mUSD, quote: USDC, address: '0x99' }\n\
             \x20   - { asset: wstETH, chain: ethereum, dex: u, kind: v4, base: wstETH, quote: ETH, pool_id: '0x77' }\n\
             \x20   - { asset: GHO, chain: monad, dex: u, kind: v3, base: GHO, quote: USDC }\n",
        ).unwrap();
        assert!(y.configured_symbols().is_empty() && y.relay_providers().is_empty());
        y.onchain.enabled = true;
        assert_eq!(y.configured_symbols().into_iter().collect::<Vec<_>>(), vec!["MUSD/USDC", "WSTETH/ETH"]);
        assert_eq!(y.relay_symbols(), y.configured_symbols());
        assert_eq!(y.relay_providers(), vec!["onchain"]);
    }

    /// A broker section must reach BOTH rosters: `configured_symbols` (what is
    /// served / calibrated) and `relay_symbols` (what is materialized, backfilled
    /// and held to account by the checkers). Every section-blind union found so
    /// far dropped the newest section silently, so pin both.
    #[test]
    fn relay_rosters_cover_every_forwarder_section() {
        let y: PipelineYml = serde_yml::from_str(
            "series:\n  renko: { min_pct: 0.001 }\n\
             \x20 vol: { ema_period: 1, winsorize_pct: [0.05, 0.95], winsorize_min_samples: 1 }\n\
             \x20 calibration: { target_bpd: 300, min_window_days: 30, mult_bounds: [0.05, 4.0] }\n\
             \x20 pipeline: { bootstrap_days: 1 }\n\
             oracles:\n  providers:\n    pyth:\n      symbols:\n        XAU/USD: \"1\"\n\
             ctrader:\n  providers:\n    pepperstone:\n      symbols:\n        eur/usd: EURUSD\n",
        )
        .expect("parse pipeline yaml with all three sections");

        let all = y.configured_symbols();
        assert!(all.contains("EUR/USD"), "broker symbol must be served");
        assert!(all.contains("XAU/USD"));

        let relay = y.relay_symbols();
        assert!(
            relay.contains("EUR/USD") && relay.contains("XAU/USD"),
            "every forwarder-observed symbol is materializable: {relay:?}"
        );
        assert!(
            !relay.contains("ETH/BTC"),
            "a cross composes on read and must never be backfilled or reported missing"
        );
        assert_eq!(y.relay_providers(), vec!["pyth", "pepperstone"]);
    }

    /// REGRESSION GUARD, not a style test. `SignedQuotesYml` is
    /// `deny_unknown_fields`, so a schema drift does not degrade: it fails to
    /// parse and crashloops the whole signer fleet on boot.
    ///
    /// Feeds are keyed by SYMBOL (resolved to a MITCH ticker id). The `idx`
    /// array ordinal is OPTIONAL and read only by an `idx24` domain, so a live
    /// ConfigMap that still carries it parses either way: with `idx` for a
    /// legacy consumer, without it for a ticker-keyed one.
    #[test]
    fn live_configmap_feeds_parse() {
        let feeds: Vec<SignedFeedYml> = serde_yml::from_str(
            r#"
- { symbol: USDT-USD, cosign_tolerance_bps: 5.0, max_age_ms: 60000, single_source: true, optional: true }
- { symbol: ETH-USDC, cosign_tolerance_bps: 5.0, max_age_ms: 30000, sigma_window_bars: 336 }
- { symbol: BTC-USDC, cosign_tolerance_bps: 5.0, max_age_ms: 30000, optional: true, sigma_window_bars: 336 }
- { symbol: XAUT-USDC, cosign_tolerance_bps: 5.0, max_age_ms: 30000, optional: true, min_active_providers: 1, sigma_tol_pbps: 500, sigma_window_bars: 336 }
- { symbol: USD-CAD, cosign_tolerance_bps: 5.0, max_age_ms: 30000, invert: true, min_active_providers: 1, optional: true, sigma_window_bars: 336 }
- { symbol: USD-JPY, cosign_tolerance_bps: 5.0, max_age_ms: 30000, invert: true, min_active_providers: 1, optional: true, sigma_window_bars: 336 }
- { symbol: NVDA-USDC, cosign_tolerance_bps: 5.0, max_age_ms: 60000, min_active_providers: 1, optional: true, sigma_window_bars: 336 }
"#,
        )
        .expect("the rendered ConfigMap feeds block must parse");
        assert_eq!(feeds.len(), 7);
        assert!(feeds.iter().all(|f| f.min_accepted_providers.is_none()));
        let f: SignedFeedYml = serde_yml::from_str(
            "{ symbol: ETH-USDC, cosign_tolerance_bps: 5.0, min_accepted_providers: 4 }",
        )
        .expect("per-feed min_accepted_providers parses");
        assert_eq!(f.min_accepted_providers, Some(4));
        assert!(!f.fine_conf, "fine_conf defaults off");
        let f: SignedFeedYml =
            serde_yml::from_str("{ symbol: ETH-USDC, cosign_tolerance_bps: 5.0, fine_conf: true }")
                .expect("per-feed fine_conf parses");
        assert!(f.fine_conf);
        // `conf_fine_floor_bps` defaults to None (byte-identical) and parses as a tenth of a bp.
        let base = |extra: &str| {
            format!(
                "oracle: '0x1111111111111111111111111111111111111111'\nchain_id: 1\n\
                 min_interval_ms: 5\nmark_max_age_ms: 500\nmin_accepted_providers: 1\n\
                 quorum: 1\npeers: []\nfeeds:\n  - {{ symbol: 'WBTC-USDC', cosign_tolerance_bps: 5.0, fine_conf: true }}\n{extra}"
            )
        };
        let absent: SignedQuotesYml = serde_yml::from_str(&base("")).expect("parse off");
        assert_eq!(absent.conf_fine_floor_bps, None, "flag off by default");
        let on: SignedQuotesYml =
            serde_yml::from_str(&base("conf_fine_floor_bps: 0.3\n")).expect("parse on");
        assert_eq!(on.conf_fine_floor_bps, Some(0.3));
        // `velocity_conf` is absent by default (byte-identical) and parses once the key is set.
        assert!(absent.velocity_conf.is_none(), "velocity_conf off by default");
        let vc: SignedQuotesYml = serde_yml::from_str(&base(
            "velocity_conf: {enabled: true, z_c: 0.4, lanes: ['WMON-USDC']}\n",
        ))
        .expect("velocity_conf parses");
        let vc = vc.velocity_conf.expect("present");
        assert!(vc.enabled);
        assert_eq!(vc.z_c, Some(0.4));
        assert_eq!(vc.lanes, vec!["WMON-USDC".to_string()]);
        // `VelocityConfYml` is deny_unknown_fields: a typo is refused, never silently dropped.
        assert!(
            serde_yml::from_str::<SignedQuotesYml>(&base("velocity_conf: {bogus: 1}\n")).is_err(),
            "an unknown velocity_conf key must be refused"
        );
        // The two new keys are absent by default, parse once set, and a typo of either is refused.
        assert!(
            vc.spike_scale_cap.is_none() && vc.lead_min_w_share.is_none(),
            "new keys off by default"
        );
        let set: SignedQuotesYml = serde_yml::from_str(&base(
            "velocity_conf: {enabled: true, z_c: 0.4, lanes: ['WMON-USDC'], spike_scale_cap: 3.0, lead_min_w_share: 0.02}\n",
        ))
        .expect("spike_scale_cap and lead_min_w_share parse");
        let set = set.velocity_conf.expect("present");
        assert_eq!((set.spike_scale_cap, set.lead_min_w_share), (Some(3.0), Some(0.02)));
        assert!(
            serde_yml::from_str::<SignedQuotesYml>(&base("velocity_conf: {spike_cap: 3.0}\n"))
                .is_err(),
            "a typo of spike_scale_cap must be refused"
        );
        assert!(
            serde_yml::from_str::<SignedQuotesYml>(&base("velocity_conf: {lead_min_share: 0.02}\n"))
                .is_err(),
            "a typo of lead_min_w_share must be refused"
        );
        assert!(vc.shock_r3.is_none(), "shock_r3 off by default");
        let r3: SignedQuotesYml = serde_yml::from_str(&base(
            "velocity_conf: {enabled: true, lanes: ['ETH-USDC'], shock_r3: {enabled: true, lanes: ['ETH-USDC'], hold_ms: 250, c_s: 1.0, hl_s: 0.75, liquid_leads: [binance_futures], with_v2: replace}}\n",
        ))
        .expect("shock_r3 parses");
        let r3 = r3.velocity_conf.expect("present").shock_r3.expect("shock_r3 present");
        assert!(r3.enabled);
        assert_eq!(r3.hold_ms, Some(250.0));
        assert_eq!(r3.rho, None);
        assert_eq!((r3.c_s, r3.hl_s, r3.z_s), (Some(1.0), Some(0.75), None));
        assert_eq!(r3.liquid_leads, Some(vec!["binance_futures".to_string()]));
        assert_eq!(r3.with_v2.as_deref(), Some("replace"));
        assert!(
            serde_yml::from_str::<SignedQuotesYml>(&base("velocity_conf: {shock_r3: {bogus: 1}}\n")).is_err(),
            "an unknown shock_r3 key must be refused"
        );
        assert_eq!(
            feeds.iter().map(|f| f.symbol.as_str()).collect::<Vec<_>>(),
            vec![
                "USDT-USD",
                "ETH-USDC",
                "BTC-USDC",
                "XAUT-USDC",
                "USD-CAD",
                "USD-JPY",
                "NVDA-USDC"
            ],
            "a feed is named by its symbol, which resolves to the MITCH ticker the wire carries"
        );

        // Every feed row above omits `idx`, and that must stay legal: nothing
        // under `ticker22` reads an ordinal.
        assert!(
            feeds.iter().all(|f| f.idx.is_none()),
            "ticker22 needs no ordinal"
        );

        // A live legacy row DOES carry one, and it must parse. The legacy
        // maps are 0-BASED, so slot 0 is a real feed and the "no slot" sentinel
        // is the field's ABSENCE, never a literal 0.
        let legacy: Vec<SignedFeedYml> = serde_yml::from_str(
            r#"
- { idx: 0, symbol: USDT-USDC, cosign_tolerance_bps: 5.0, max_age_ms: 1500, single_source: true, optional: true }
- { idx: 17, symbol: BTC-USDC, cosign_tolerance_bps: 5.0, max_age_ms: 30000 }
"#,
        )
        .expect("a legacy ConfigMap row carrying `idx` must parse");
        assert_eq!(
            legacy[0].idx,
            Some(0),
            "0 is a real slot, not a sentinel"
        );
        assert_eq!(legacy[1].idx, Some(17));

        assert_eq!(
            feeds
                .iter()
                .filter(|f| f.invert)
                .map(|f| f.symbol.as_str())
                .collect::<Vec<_>>(),
            vec!["USD-CAD", "USD-JPY"],
            "the USD-base FX legs publish the reciprocal"
        );
        assert!(!feeds[0].invert, "invert defaults false");
    }

    fn shock_r3_cfg(vc: &str) -> String {
        format!(
            "oracle: '0x1111111111111111111111111111111111111111'\nchain_id: 1\n\
             min_interval_ms: 5\nmark_max_age_ms: 500\nmin_accepted_providers: 1\n\
             quorum: 1\npeers: []\nfeeds:\n  - {{ symbol: 'WBTC-USDC', cosign_tolerance_bps: 5.0, fine_conf: true }}\n\
             velocity_conf: {{{vc}}}\n"
        )
    }

    #[test]
    fn shock_r3_empty_block_off() {
        let cfg: SignedQuotesYml =
            serde_yml::from_str(&shock_r3_cfg("shock_r3: {}")).expect("empty shock_r3 parses");
        let r3 = cfg.velocity_conf.expect("present").shock_r3.expect("block present");
        assert!(!r3.enabled, "enabled defaults false");
        assert!(r3.lanes.is_empty(), "lanes default empty");
        assert_eq!(r3.with_v2, None, "with_v2 absent = max");
    }

    #[test]
    fn shock_r3_keys_round_trip() {
        let cfg: SignedQuotesYml = serde_yml::from_str(&shock_r3_cfg(
            "shock_r3: {enabled: true, lanes: ['ETH-USDC'], z_s: 2.5, c_s: 1.5, hl_s: 0.6, \
             window_buckets: 12, hold_ms: 250, rho: 0.4, k_cap_sigma: 3.0, cap_x: 1.0, \
             liquid_leads: [binance_futures, bybit_futures], with_v2: replace}",
        ))
        .expect("every shock_r3 key parses");
        let r3 = cfg.velocity_conf.expect("present").shock_r3.expect("block present");
        assert!(r3.enabled);
        assert_eq!(r3.lanes, vec!["ETH-USDC".to_string()]);
        assert_eq!(r3.z_s, Some(2.5));
        assert_eq!(r3.c_s, Some(1.5));
        assert_eq!(r3.hl_s, Some(0.6));
        assert_eq!(r3.window_buckets, Some(12));
        assert_eq!(r3.hold_ms, Some(250.0));
        assert_eq!(r3.rho, Some(0.4));
        assert_eq!(r3.k_cap_sigma, Some(3.0));
        assert_eq!(r3.cap_x, Some(1.0));
        assert_eq!(
            r3.liquid_leads,
            Some(vec!["binance_futures".to_string(), "bybit_futures".to_string()])
        );
        assert_eq!(r3.with_v2.as_deref(), Some("replace"));
    }

    #[test]
    fn shock_r3_unknown_key_refused() {
        assert!(
            serde_yml::from_str::<SignedQuotesYml>(&shock_r3_cfg("shock_r3: {bogus: 1}")).is_err(),
            "an unknown shock_r3 key must be refused"
        );
    }

    /// The per-domain `lane_map` YAML shape an operator actually writes.
    ///
    /// It exists because a lane map is a property of the CONSUMER: V3 packs 10
    /// lanes per slot and V4 packs 8, so one signer tier cannot serve both
    /// wires off a single per-feed assignment during a migration.
    #[test]
    fn a_domain_lane_map_parses_and_is_optional() {
        let d: SignedDomainYml = serde_yml::from_str(
            r#"
name: "BTR ExternalOracleV4"
chain_id: 143
oracle: "0x842c2736F072A8A7b523D23bd3Ef21F21AC24d5C"
record_format: packedV5
lane_map:
  0:  { global_index: 0,  exp_bias: 28 }
  10: { global_index: 17, exp_bias: 45 }
  11: { global_index: 18, exp_bias: 45 }
"#,
        )
        .expect("lane_map parses");
        assert_eq!(d.epoch, None, "packedV5 carries no epoch");
        let m = d.lane_map.expect("present");
        assert_eq!(m[&0], LaneYml { global_index: 0, exp_bias: 28 });
        // KEYED BY IDX: idx 10 (WBTC) and idx 11 (CBBTC) are two feeds off the
        // ONE symbol BTC-USDC, and they must reach two distinct lanes. A
        // symbol-keyed map cannot express this at all.
        assert_eq!(m[&10], LaneYml { global_index: 17, exp_bias: 45 });
        assert_eq!(m[&11], LaneYml { global_index: 18, exp_bias: 45 });
        assert_eq!(m.len(), 3);

        // ABSENT is the default and the unchanged path — every live domain.
        let plain: SignedDomainYml =
            serde_yml::from_str("name: n\nchain_id: 1\noracle: \"0x11\"\n").expect("parses");
        assert!(plain.lane_map.is_none());
        assert_eq!(plain.record_format, None);

        // A HALF-WRITTEN lane must not default: both fields are required, and a
        // silently-zero global_index would encode a feed into lane 0.
        assert!(
            serde_yml::from_str::<SignedDomainYml>(
                "name: n\nchain_id: 1\noracle: \"0x11\"\nlane_map:\n  7: { global_index: 1 }\n"
            )
            .is_err(),
            "a lane without exp_bias must be a parse error"
        );
        // …and an unknown key inside a lane is refused rather than ignored.
        assert!(
            serde_yml::from_str::<SignedDomainYml>(
                concat!(
                    "name: n\nchain_id: 1\noracle: \"0x11\"\n",
                    "lane_map:\n  7: { global_index: 1, exp_bias: 2, slot: 0 }\n"
                )
            )
            .is_err(),
            "deny_unknown_fields must catch a typo'd lane key"
        );
    }

    #[test]
    fn ctrader_basis_gate_defaults_and_validation() {
        let ct = |y: &str| serde_yml::from_str::<CtraderYml>(y).unwrap();
        assert!(ct("providers: {}").basis_gate.is_none(), "absent = off, consumers unchanged");
        let base = "providers: {pepperstone: {}, icmarkets: {}}\nbasis_gate: ";
        let ok = |g: &str| {
            let c = ct(&format!("{base}{g}"));
            c.basis_gate.as_ref().unwrap().validate(&c.providers)
        };
        let d = ct(&format!("{base}{{incumbent: pepperstone}}")).basis_gate.unwrap();
        assert_eq!(d.minutes, 5);
        assert!(d.shadow_classes.is_empty());
        assert!(ok("{incumbent: pepperstone, shadow_classes: [IP]}").is_ok());
        let c = ct("providers: {pepperstone: {}, nobroker: {}}\nbasis_gate: {incumbent: pepperstone}");
        assert!(c.basis_gate.unwrap().validate(&c.providers).is_err(), "unregistered challenger");
        assert!(ok("{incumbent: pepperstone, bands_bps: {FX: 3, IP: 10}, overrides_bps: {WTI/USD: 8}}").is_ok());
        for bad in [
            "{incumbent: pepperstone, minutes: 0}",
            "{incumbent: nobody}",
            "{incumbent: pepperstone, bands_bps: {FX: 0}}",
            "{incumbent: pepperstone, bands_bps: {FX: -3}}",
            "{incumbent: pepperstone, bands_bps: {ZZ: 3}}",
            "{incumbent: pepperstone, overrides_bps: {WTI/USD: 0}}",
            "{incumbent: pepperstone, overrides_bps: {NOPE/NOPE: 5}}",
            "{incumbent: pepperstone, shadow_classes: [ZZ]}",
        ] {
            assert!(ok(bad).is_err(), "{bad}");
        }
        assert!(serde_yml::from_str::<CtraderYml>(&format!("{base}{{incumbent: pepperstone, band_bps: {{}}}}")).is_err());
    }

    #[test]
    fn ctrader_prior_weight_resolution_and_validation() {
        let ct = |y: &str| serde_yml::from_str::<CtraderYml>(y).unwrap();
        let c = ct("providers: {pepperstone: {}, icmarkets: {prior_weight: 2.0}}");
        assert_eq!(c.prior_weight_of("pepperstone"), None, "absent = unchanged");
        let c = ct("prior_weight: 4.0\nproviders: {pepperstone: {}, icmarkets: {prior_weight: 2.0}}");
        assert_eq!(c.prior_weight_of("pepperstone"), Some(4.0));
        assert_eq!(c.prior_weight_of("icmarkets"), Some(2.0), "per-provider wins");
        assert!(c.validate_priors().is_ok());
        for bad in ["prior_weight: 0", "prior_weight: -1", "prior_weight: 101", "prior_weight: .nan",
            "providers: {x: {prior_weight: 0}}", "providers: {x: {prior_weight: 1e9}}"] {
            assert!(ct(bad).validate_priors().is_err(), "{bad}");
        }
    }


    #[test]
    fn leg_age_cap_rejects_non_integer_negative_and_zero_values() {
        for bad in ["max_age_ms: 1.5", "max_age_ms: -5", "max_age_ms: .nan", "max_age_ms_by_asset: {BTC: 2.5}", "max_age_ms_by_asset: {BTC: -1}"] {
            assert!(serde_yml::from_str::<LegAgeCapYml>(bad).is_err(), "must not parse: {bad}");
        }
        let zero: LegAgeCapYml = serde_yml::from_str("max_age_ms: 0").unwrap();
        assert!(zero.validate().is_err(), "zero max age");
        let zero_asset: LegAgeCapYml = serde_yml::from_str("max_age_ms_by_asset: {BTC: 0}").unwrap();
        assert!(zero_asset.validate().is_err(), "zero per-asset max age");
        let ok: LegAgeCapYml = serde_yml::from_str("mode: on\nmax_age_ms: 300\nmax_age_ms_by_asset: {BTC: 300}").unwrap();
        assert!(ok.validate().is_ok());
    }
}

#[cfg(test)]
mod cosign_jump_accept_tests {
    use super::CosignJumpAcceptYml;

    #[test]
    fn cosign_jump_accept_defaults_off_and_validates_bounds() {
        let d: CosignJumpAcceptYml = serde_yml::from_str("{}").expect("empty block parses");
        assert!(!d.enabled, "default off");
        assert!(d.validate().is_ok());
        let bad_w: CosignJumpAcceptYml = serde_yml::from_str("enabled: true\nwindow_ms: 0").unwrap();
        assert!(bad_w.validate().is_err(), "zero window refused");
        let bad_c: CosignJumpAcceptYml = serde_yml::from_str("enabled: true\ncap_bps: -1").unwrap();
        assert!(bad_c.validate().is_err(), "negative cap refused");
        assert!(serde_yml::from_str::<CosignJumpAcceptYml>("enabled: true\nbogus: 1").is_err(), "unknown key refused");
    }
}
