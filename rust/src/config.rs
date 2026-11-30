//! Environment-based configuration for the NXRates stack.
//!
//! Storage taxonomy (all env-overrideable, all relative to `NXR_DATA_ROOT`):
//!
//! | Env var              | Default          | Purpose                                     |
//! |----------------------|------------------|---------------------------------------------|
//! | `NXR_DATA_ROOT`      | `/data`          | Parent directory for all other data dirs    |
//! | `NXR_DATA_TICKS`     | `<root>/ticks`   | Raw ingested ticks (generic, consumer-free) |
//! | `NXR_DATA_BARS`      | `<root>/bars`    | Aggregated bars (.bars, consumer-free)      |
//! | `NXR_DATA_INDEXES`   | `<root>/indexes` | Aggregator Index `.idx` AppendLogs          |
//! | `NXR_DATA_CONFIG`    | `<root>/config`  | Hot-reload weights, ticker params           |
//!
//! Individual env vars override the root-derived default. BTR-specific results
//! live in `/data/btr` controlled by `BTR_RESULTS_DIR` (outside NxrConfig).

use std::env;

/// Single configuration struct for the entire NXRates stack.
/// All fields are loaded from environment variables with `NXR_` prefix.
#[derive(Debug, Clone)]
pub struct NxrConfig {
    pub log_level: String,
    /// TCP port the aggregator listens on for MITCH frames from provider forwarders
    pub listen_port: u16,
    /// Aggregation cycle interval in milliseconds (default: 200 = 5 Hz): the
    /// row spacing (kernels, learners, signed `snapshots`).
    pub aggregation_interval_ms: u64,
    /// Aggregation tick (`network.signing_interval_ms`, YAML only): a divisor of
    /// `aggregation_interval_ms`. Off-row ticks refresh the signed view only and
    /// persist nothing. Absent ⇒ `aggregation_interval_ms` (one grid).
    pub signing_interval_ms: u64,
    /// Stored cadence (`network.storage_interval_ms`, YAML only): `.idx`, bars
    /// and the live tail keep one row per this many ms, a multiple of
    /// `aggregation_interval_ms`; the live path keeps the row rate. Absent ⇒
    /// the smallest multiple of the row spacing ≥ [`DEFAULT_STORAGE_INTERVAL_MS`].
    pub storage_interval_ms: u64,
    /// Duration in ms after which a quote is considered stale (weight decays to zero)
    pub stale_threshold_ms: u64,
    /// TDWAP per-provider decay-weight recompute cadence, in ms. The throttle
    /// freezes the normalized weight vector between refreshes so the emitted
    /// composite Index is byte-identical on a quiet (flat-quote) pair — the
    /// `.idx` 5-field delta-gate then suppresses the redundant write, which is
    /// what gives the on-disk diff-compression (otherwise sub-ULP decay drift
    /// every cycle defeats the gate and quiet pairs write every cycle, up to
    /// ~3× the disk). `None` ⇒ derive from `stale_threshold_ms`
    /// (`default_refresh_interval_ms`). Any value (derived or explicit) is hard-
    /// floored at `3 × aggregation_interval_ms` so the throttle can never
    /// collapse to per-cycle. Override via `NXR_WEIGHT_REFRESH_MS`.
    pub weight_refresh_ms: Option<u64>,
    /// Heartbeat interval in ms: when no new ticks arrive, re-emit the last index
    /// at this cadence so WS clients always have recent data. Also drives idx
    /// liveness sentinels on disk (via IdxShardWriter). Default: 1000 (1 Hz).
    pub heartbeat_interval_ms: u64,
    /// HTTP server host
    pub server_host: String,
    /// HTTP server port
    pub server_port: u16,
    /// UDP multicast group address for feed A (CME-style redundant feed).
    /// Publisher sends every frame to both A and B; consumers dedupe by
    /// `(mts, sequence)` from the MitchHeader. Running two groups on different
    /// LAN paths survives single-packet loss on one leg.
    pub multicast_addr_a: String,
    /// UDP multicast port for feed A.
    pub multicast_port_a: u16,
    /// UDP multicast group address for feed B (redundant peer of feed A).
    pub multicast_addr_b: String,
    /// UDP multicast port for feed B.
    pub multicast_port_b: u16,
    /// Raw tick cache (exchange dumps, provider tick recordings).
    pub ticks_dir: String,
    /// Generated bar files (.bars) produced by series-factory.
    pub bars_dir: String,
    /// Aggregator Index AppendLog directory (.idx files per ticker).
    pub indexes_dir: String,
    /// Comma-separated list of symbols to subscribe to
    pub symbols: String,
    /// Host for UDP sink (aggregator target for provider Indexes).
    pub sink_host: String,
    /// Port for UDP sink (aggregator target for provider Indexes).
    pub sink_port: u16,
    /// Path to the hot-reloadable TDWAP weights / ticker parameters file.
    /// Defaults to `<config_dir>/ticker-params.json`.
    pub ticker_params_path: String,
    /// Anomaly flag threshold: when raw_volume(p, t) > anomaly_vol_ratio ·
    /// median_t for a ticker, log a `weights_anomaly_high_vol` warn. Useful for
    /// spotting CMC scrape errors or genuine wash-trading. Default: 5.0.
    pub anomaly_vol_ratio: f64,
    /// Minimum number of OTHER live providers (with a finite, positive mid) for
    /// the ticker before the price-sanity reject band is enforced. Below this,
    /// the median reference is too thin to trust, so the gate is skipped and the
    /// quote is admitted (thin coverage is itself the bottleneck). Default: 2.
    pub reject_min_providers: usize,
}

impl NxrConfig {
    pub fn from_env() -> Self {
        Self::from_env_with_hint(crate::pipeline_config::ConfigHint::Runtime)
    }

    /// Like [`from_env`](Self::from_env) but with an explicit [`ConfigHint`]
    /// so offline tools (`ConfigHint::Bin`, default `./config.yml`) resolve the
    /// SAME YAML the long-running services do (`ConfigHint::Runtime`,
    /// `/etc/nxr/config.yml`) when `NXR_CONFIG` is unset.
    pub fn from_env_with_hint(hint: crate::pipeline_config::ConfigHint) -> Self {
        let data_root = env_or("NXR_DATA_ROOT", "/data");
        let ticks_dir = env_or("NXR_DATA_TICKS", &format!("{}/ticks", data_root));
        let bars_dir = env_or("NXR_DATA_BARS", &format!("{}/bars", data_root));
        let indexes_dir = env_or("NXR_DATA_INDEXES", &format!("{}/indexes", data_root));
        let config_dir = config_dir();
        let (aggregation_interval_ms, signing_interval_ms, storage_interval_ms) = resolve_intervals_ms(hint);
        let ticker_params_path = env_or(
            "NXR_TICKER_PARAMS_PATH",
            &format!("{}/ticker-params.json", config_dir),
        );

        Self {
            log_level: env_or("NXR_LOG_LEVEL", "info"),
            listen_port: env_or("NXR_LISTEN_PORT", "9500").parse().unwrap_or(9500),
            // SINGLE SOURCE OF TRUTH for the 5Hz/200ms aggregation cadence. The
            // live path (this config) and the backfill path (`backfill_all.rs`)
            // MUST resolve the cadence from the SAME `network.aggregation_interval_ms`
            // in `config.yml`, else the rebuilt `.idx` density diverges from live
            // and renko bpd calibrates off by the cadence ratio (the 100ms-vs-200ms
            // split-brain that produced ~2× target bpd). YAML is authoritative;
            // the `NXR_AGGREGATION_INTERVAL_MS` env var is a fallback used ONLY
            // when the YAML is absent (dev / no `/etc/nxr/config.yml`). When BOTH
            // are present and DISAGREE, `resolve_intervals_ms` panics at
            // boot (drift is fatal, never silent).
            aggregation_interval_ms,
            signing_interval_ms,
            storage_interval_ms,
            stale_threshold_ms: env_or("NXR_STALE_THRESHOLD_MS", "10000")
                .parse()
                .unwrap_or(10000),
            // None ⇒ derive from stale_threshold_ms; explicit value is hard-
            // floored at 3× aggregation_interval_ms in the aggregator.
            weight_refresh_ms: env_opt("NXR_WEIGHT_REFRESH_MS"),
            heartbeat_interval_ms: env_or("NXR_HEARTBEAT_INTERVAL_MS", "1000")
                .parse()
                .unwrap_or(1000),
            server_host: env_or("NXR_SERVER_HOST", "0.0.0.0"),
            server_port: env_or("NXR_SERVER_PORT", "40004").parse().unwrap_or(40004),
            multicast_addr_a: env_or("NXR_MULTICAST_ADDR_A", "239.0.42.1"),
            multicast_port_a: env_or("NXR_MULTICAST_PORT_A", "40006")
                .parse()
                .unwrap_or(40006),
            multicast_addr_b: env_or("NXR_MULTICAST_ADDR_B", "239.0.42.2"),
            multicast_port_b: env_or("NXR_MULTICAST_PORT_B", "40007")
                .parse()
                .unwrap_or(40007),
            ticks_dir,
            bars_dir,
            indexes_dir,
            // Forwarder subscription manifest. POLICY (operator 2026-06-02,
            // amended 2026-07-08): NO VOLATILE crypto symbol is quoted vs USD
            // natively — `<crypto>/USD` is the storage mark derived from every
            // surveyed market (`core::storage`). Native
            // `/USD` tickers are the CEX fiat-book anchors USDT/USD + USDC/USD
            // (kraken/binance/bitstamp/gemini/coinbase, listed here). The Pyth
            // grant covers 7 feeds (`config.yml oracles.providers.pyth.symbols`);
            // every other stablecoin peg is parked since 2026-08-10 and composes
            // on read off the CEX legs.
            // G5 feed-coverage adds (2026-07-22, signed-quotes tier): native
            // books the BASE/USD fallback cannot reach — RLUSD/USDC +
            // USDG/USDC (kraken lists both; neither was ever subscribed),
            // DAI/USDT (kraken; DAI had ZERO subscription), TUSD/USDT
            // (bybit/bitget/gate/htx; TUSD had ZERO subscription),
            // FDUSD/USDC (binance-only book, dormant until binance WS
            // heals) — plus USDT/USDC made EXPLICIT (fallback-reachable via
            // USDT/USD today, but it is the signed-manifest via-leg for 6
            // bridges; do not leave it implicit).
            // QQQB/USDT, QQQ/USDT + SPY/USDT (2026-09-22): the Binance bStocks wrappers
            // (venue symbols QQQBUSDT / SPYBUSDT, aliased for every venue by
            // `cexs.aliases`) are the QQQ and SPY equities
            // themselves; `QQQB/USDT` spelled here selects the same book and id.
            // NO `:PERP` entries here (2026-09-23). A perp VENUE re-labels every
            // book it is given with the marker, so a perp entry is what makes
            // binance_futures / bybit_linear subscribe at all; with the CEX perp
            // parity rows still commented behind the weekend gate, core admitted
            // none of what they sent and 96% of its `unknown_ticker` drops were
            // those ids. They come back in the SAME edit that uncomments the
            // rows in `cexs.storage.parity_legs`, never before: a subscribed
            // instrument no leg reads is ingest, UDP and log cost for nothing.
            // The Pepperstone INDEX perps are unaffected: they are broker
            // symbols under `ctrader.providers`, not CEX subscriptions.
            symbols: env_or(
                "NXR_SYMBOLS",
                "BTC/USDT,ETH/USDT,SOL/USDT,XRP/USDT,BNB/USDT,ADA/USDT,DOGE/USDT,\
                 AVAX/USDT,LINK/USDT,DOT/USDT,LTC/USDT,BCH/USDT,TRX/USDT,XMR/USDT,\
                 ZEC/USDT,SUI/USDT,HYPE/USDT,UNI/USDT,XLM/USDT,HBAR/USDT,ETC/USDT,\
                 TON/USDT,PEPE/USDT,SHIB/USDT,\
                 BTC/USDC,ETH/USDC,SOL/USDC,XRP/USDC,BNB/USDC,ADA/USDC,DOGE/USDC,\
                 AVAX/USDC,LINK/USDC,DOT/USDC,LTC/USDC,\
                 AAVE/USDT,ARB/USDT,APT/USDT,ONDO/USDT,ENA/USDT,MNT/USDT,\
                 POL/USDT,OP/USDT,FIL/USDT,ALGO/USDT,BONK/USDT,DASH/USDT,\
                 XAUT/USDT,XAUT/USDC,PAXG/USDT,GRT/USDT,PENDLE/USDT,RENDER/USDT,WLD/USDT,\
                 JUP/USDT,CAKE/USDT,ENS/USDT,MORPHO/USDT,LDO/USDT,CRV/USDT,\
                 ETHFI/USDT,RPL/USDT,CVX/USDT,EUL/USDT,INF/USDT,JTO/USDT,\
                 MET/USDT,ORCA/USDT,PUMP/USDT,XVS/USDT,LISTA/USDT,SOLV/USDT,\
                 HYPER/USDT,U/USDT,\
                 NEXO/USDT,SKY/USDT,FF/USDT,KMNO/USDT,BARD/USDT,CFG/USDT,\
                 PYTH/USDT,RAY/USDT,FLUID/USDT,COW/USDT,AR/USDT,ZRO/USDT,\
                 AXL/USDT,AERO/USDT,GNO/USDT,SYRUP/USDT,H/USDT,W/USDT,\
                 ZRX/USDT,1INCH/USDT,\
                 USDT/USD,USDC/USD,USDC/USDT,FDUSD/USDT,USDS/USDT,USD1/USDT,USD1/USDC,\
                 CRVUSD/USDT,BUIDL/USDC,USDF/USDT,RLUSD/USDT,USDY/USDT,\
                 AUSD/USDT,USDG/USDT,USDD/USDT,PYUSD/USDT,\
                 USDE/USDT,USDE/USDC,\
                 USDT/USDC,RLUSD/USDC,USDG/USDC,DAI/USDT,TUSD/USDT,FDUSD/USDC,\
                 QQQB/USDT,QQQ/USDT,SPY/USDT",
            ),
            sink_host: env_or("NXR_SINK_HOST", "127.0.0.1"),
            sink_port: env_or("NXR_SINK_PORT", "40010").parse().unwrap_or(40010),
            ticker_params_path,
            anomaly_vol_ratio: env_or("NXR_ANOMALY_VOL_RATIO", "5.0")
                .parse()
                .unwrap_or(5.0),
            reject_min_providers: env_or("NXR_REJECT_MIN_PROVIDERS", "2").parse().unwrap_or(2),
        }
    }

    pub fn symbol_list(&self) -> Vec<String> {
        self.symbols
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    }

    /// Data root directory inferred from `indexes_dir` (its parent). Falls
    /// back to `/data` if `indexes_dir` is at the filesystem root. Single
    /// source of truth for the 3 inline `Path::new(&self.indexes_dir).parent()…`
    /// copies in `core/src/{main,aggregator,server/rest}.rs`.
    pub fn data_root(&self) -> std::path::PathBuf {
        std::path::Path::new(&self.indexes_dir)
            .parent()
            .unwrap_or_else(|| std::path::Path::new("/data"))
            .to_path_buf()
    }

    /// Sink targets from `NXR_SINK_HOST` (signing-tier gate G3): the FIRST
    /// comma-separated entry is the primary core sink (existing live path,
    /// unchanged); every ADDITIONAL entry is an additive best-effort fan-out
    /// sink (signer tier). Each entry accepts an optional `:port` suffix;
    /// default is `NXR_SINK_PORT`. Single-host configs are byte-identical to
    /// the pre-G3 behavior.
    pub fn sink_targets(&self) -> ((String, u16), Vec<(String, u16)>) {
        split_sink_hosts(&self.sink_host, self.sink_port)
    }
}

/// Pure core of [`NxrConfig::sink_targets`] (unit-testable without env state).
pub fn split_sink_hosts(raw: &str, default_port: u16) -> ((String, u16), Vec<(String, u16)>) {
    let mut entries = raw
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| parse_host_port(s, default_port));
    let primary = entries
        .next()
        .unwrap_or_else(|| (raw.trim().to_string(), default_port));
    (primary, entries.collect())
}

/// `host[:port]` → (host, port). The suffix is a port only when it parses as
/// u16 AND the prefix has no further `:` (keeps bare IPv6 literals whole).
fn parse_host_port(entry: &str, default_port: u16) -> (String, u16) {
    if let Some((host, port)) = entry.rsplit_once(':')
        && !host.is_empty()
        && !host.contains(':')
        && let Ok(port) = port.parse::<u16>()
    {
        return (host.to_string(), port);
    }
    (entry.to_string(), default_port)
}

/// Default aggregation cadence (ms) when NEITHER the YAML
/// `network.aggregation_interval_ms` NOR `NXR_AGGREGATION_INTERVAL_MS` is set.
/// 200 ms = 5 Hz = the production cadence.
pub const DEFAULT_AGGREGATION_INTERVAL_MS: u64 = 200;

/// Resolve the aggregation cadence from the SINGLE source of truth and assert
/// the live/backfill representations can never silently diverge.
///
/// Resolution order:
///   1. YAML `network.aggregation_interval_ms` (authoritative — the exact value
///      `backfill_all.rs` reads, so live and historical `.idx` density match).
///   2. `NXR_AGGREGATION_INTERVAL_MS` env var (fallback, dev / YAML-absent).
///   3. [`DEFAULT_AGGREGATION_INTERVAL_MS`].
///
/// BOOT ASSERTION: when the YAML value AND the env var are BOTH present and
/// DISAGREE, this panics at startup (modeled on
/// `CalibrationYml::assert_bounds_consistent`). A cadence mismatch between the
/// two unlinked representations is exactly the split-brain that built backfill
/// `.idx` at 2× live density → renko bpd ratio-of-two. Failing fast at boot is
/// strictly better than shipping a divergent series.
fn resolve_intervals_ms(hint: crate::pipeline_config::ConfigHint) -> (u64, u64, u64) {
    use crate::pipeline_config::PipelineYml;

    let env_val: Option<u64> = env_opt("NXR_AGGREGATION_INTERVAL_MS");
    let net = PipelineYml::load_default(hint).ok().map(|y| y.network);
    let agg = reconcile_aggregation_interval_ms(
        env_val,
        net.as_ref().and_then(|n| n.aggregation_interval_ms),
    );
    let storage = check_storage_interval_ms(net.as_ref().and_then(|n| n.storage_interval_ms), agg);
    (agg, check_signing_interval_ms(net.and_then(|n| n.signing_interval_ms), agg), storage)
}

/// Stored cadence when `network.storage_interval_ms` is absent (owner
/// 2026-11-30: rows may run faster, history is kept at 200 ms at most).
pub const DEFAULT_STORAGE_INTERVAL_MS: u64 = 200;

/// `s` is a valid `network.storage_interval_ms` for row spacing `agg`.
pub fn storage_interval_valid(s: u64, agg: u64) -> bool {
    agg > 0 && s >= agg && s.is_multiple_of(agg)
}

/// `network.storage_interval_ms` against the row spacing. Absent ⇒ the
/// smallest multiple of `agg` ≥ [`DEFAULT_STORAGE_INTERVAL_MS`]. PANICS unless
/// a multiple of `agg`: a stored row must be a row, or `.idx` and the bars
/// built from it would carry values no row ever held.
pub fn check_storage_interval_ms(storage: Option<u64>, agg: u64) -> u64 {
    match storage {
        None => DEFAULT_STORAGE_INTERVAL_MS.div_ceil(agg.max(1)) * agg.max(1),
        Some(s) if storage_interval_valid(s, agg) => s,
        Some(s) => panic!(
            "network.storage_interval_ms={s} must be a multiple of \
             network.aggregation_interval_ms={agg}"
        ),
    }
}

/// `s` is a valid `network.signing_interval_ms` for row spacing `agg`.
pub fn signing_interval_valid(s: u64, agg: u64) -> bool {
    s > 0 && s <= agg && agg.is_multiple_of(s)
}

/// `network.signing_interval_ms` against the row spacing. PANICS unless it
/// divides `agg`: a tick that does not land on every row would space rows
/// unevenly, the split-brain the boot assertion above exists for.
fn check_signing_interval_ms(signing: Option<u64>, agg: u64) -> u64 {
    match signing {
        None => agg,
        Some(s) if signing_interval_valid(s, agg) => s,
        Some(s) => panic!(
            "network.signing_interval_ms={s} must be > 0 and divide \
             network.aggregation_interval_ms={agg}"
        ),
    }
}

/// Pure reconciliation core (no IO) for [`resolve_intervals_ms`].
/// Extracted so the boot-assertion semantics are unit-testable without env /
/// filesystem state. PANICS when both sources are present and disagree.
fn reconcile_aggregation_interval_ms(env_val: Option<u64>, yaml_val: Option<u64>) -> u64 {
    if let (Some(e), Some(y)) = (env_val, yaml_val)
        && e != y
    {
        panic!(
            "aggregation cadence SPLIT-BRAIN: env NXR_AGGREGATION_INTERVAL_MS={e} \
             disagrees with YAML network.aggregation_interval_ms={y}. These are TWO \
             representations of ONE value (live aggregator vs backfill); a mismatch \
             builds backfill .idx at a different density than live and skews renko bpd \
             by the cadence ratio. Set them equal (YAML is authoritative) or unset the \
             env var.",
        );
    }

    // YAML wins (single source); env is the YAML-absent fallback; const last.
    yaml_val
        .or(env_val)
        .unwrap_or(DEFAULT_AGGREGATION_INTERVAL_MS)
}

/// `NXR_DATA_CONFIG`, default `<NXR_DATA_ROOT>/config`: the hot-reload and
/// per-ticker state directory (`ticker-params.json`, `basis.json`).
pub fn config_dir() -> String {
    let data_root = env_or("NXR_DATA_ROOT", "/data");
    env_or("NXR_DATA_CONFIG", &format!("{}/config", data_root))
}

fn env_or(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.to_string())
}

/// Read an optional numeric env var. `None` if unset or unparseable.
fn env_opt<T: std::str::FromStr>(key: &str) -> Option<T> {
    env::var(key).ok().and_then(|v| v.parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregation_yaml_is_single_source_of_truth() {
        // YAML present ⇒ YAML wins, even alongside an (equal) env value.
        assert_eq!(reconcile_aggregation_interval_ms(Some(200), Some(200)), 200);
        // YAML present, env absent ⇒ YAML.
        assert_eq!(reconcile_aggregation_interval_ms(None, Some(200)), 200);
        // YAML absent, env present ⇒ env fallback.
        assert_eq!(reconcile_aggregation_interval_ms(Some(150), None), 150);
        // Neither ⇒ the 200ms/5Hz default const.
        assert_eq!(
            reconcile_aggregation_interval_ms(None, None),
            DEFAULT_AGGREGATION_INTERVAL_MS
        );
    }

    #[test]
    fn sink_hosts_split_primary_and_additive_fanout() {
        // Single host (every current deployment) — byte-identical behavior.
        assert_eq!(
            split_sink_hosts("nxr-svc", 40010),
            (("nxr-svc".into(), 40010), vec![])
        );
        // G3: primary + 3 additive signer sinks, per-entry port override.
        let (primary, fanout) = split_sink_hosts(
            "nxr-svc, nxr-signer-0-svc.nxr.svc.cluster.local:40010,\
             nxr-signer-1-svc.nxr.svc.cluster.local,nxr-signer-2-svc.nxr.svc.cluster.local:40011",
            40010,
        );
        assert_eq!(primary, ("nxr-svc".into(), 40010));
        assert_eq!(
            fanout,
            vec![
                ("nxr-signer-0-svc.nxr.svc.cluster.local".into(), 40010),
                ("nxr-signer-1-svc.nxr.svc.cluster.local".into(), 40010),
                ("nxr-signer-2-svc.nxr.svc.cluster.local".into(), 40011),
            ]
        );
        // Bare IPv6 literal stays whole (no bogus port split).
        assert_eq!(split_sink_hosts("::1", 40010).0, ("::1".into(), 40010));
        // Empty/degenerate input keeps the raw host + default port (old path).
        assert_eq!(split_sink_hosts("", 40010).0, ("".into(), 40010));
    }

    #[test]
    fn storage_interval_is_a_multiple_of_the_row_spacing() {
        assert_eq!(check_storage_interval_ms(None, 50), 200, "absent = 200 ms over fast rows");
        assert_eq!(check_storage_interval_ms(None, 200), 200);
        assert_eq!(check_storage_interval_ms(None, 300), 300, "absent never stores below a row");
        assert_eq!(check_storage_interval_ms(None, 1000), 1000);
        assert_eq!(check_storage_interval_ms(Some(200), 50), 200);
        assert_eq!(check_storage_interval_ms(Some(50), 50), 50, "= rows: unsplit");
        assert_eq!(check_storage_interval_ms(Some(1000), 100), 1000);
        for bad in [0, 25, 175, 210] {
            let r = std::panic::catch_unwind(|| check_storage_interval_ms(Some(bad), 50));
            assert!(r.is_err(), "{bad} ms must not boot over 50 ms rows");
        }
    }

    #[test]
    fn signing_interval_divides_the_row_spacing() {
        assert_eq!(check_signing_interval_ms(None, 200), 200, "absent = one grid");
        assert_eq!(check_signing_interval_ms(Some(100), 200), 100);
        assert_eq!(check_signing_interval_ms(Some(200), 200), 200);
        for bad in [0, 150, 300] {
            let r = std::panic::catch_unwind(|| check_signing_interval_ms(Some(bad), 200));
            assert!(r.is_err(), "{bad} ms must not boot");
        }
    }

    #[test]
    #[should_panic(expected = "SPLIT-BRAIN")]
    fn aggregation_split_brain_panics_at_boot() {
        // env=200 (live) vs YAML=100 (backfill) — the exact prod drift that
        // built backfill .idx at 2× live density. MUST be fatal at boot.
        reconcile_aggregation_interval_ms(Some(200), Some(100));
    }
}
