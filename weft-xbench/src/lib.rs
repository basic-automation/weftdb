//! Cross-engine interpolation benchmark (evidence track EVI-13).
//!
//! The first report's scope is the 1.0 plan's decision 18: WeftDB — **stored, in-memory and
//! `f64`** — against `DuckDB` `DOUBLE` (and, in EVI-14, `DECIMAL`), on missing-completely-at-random
//! gaps, block missingness and the UCI household-power corpus, at three scales. This crate holds
//! the two arms that slice names, **load** and **interpolation**:
//!
//! - **load** times getting a dataset into durable storage: WeftDB's `SegmentStore` seal against
//!   `DuckDB`'s appender followed by `CHECKPOINT`. The in-memory arm has nothing to load and reports
//!   no load figure rather than a zero.
//! - **interpolation** times reconstructing a regular grid from the loaded data with
//!   piecewise-linear interpolation, the one method every arm implements. `DuckDB` has no native
//!   interpolation, so its arm is the SQL a `DuckDB` user would write: two `ASOF JOIN`s for the knots
//!   either side of each grid instant, extended past the data along the first and last segments'
//!   lines exactly as splimes' `Linear` does.
//!
//! Every arm is checked against the in-memory WeftDB reconstruction on the same grid (the
//! reference), and synthetic datasets are also scored against their analytic ground truth. A
//! result whose grid or values disagree with the reference fails its correctness gate, and the
//! report says so beside its timing instead of dropping it.
//!
//! Since #148 every engine is also asked the fair protocol's other two ways (roadmap 1.2): its
//! native fill where it has one (class A, [`ArmClass::Native`]), reported with how far its answer
//! lies from the line because most compute something else, and its knots fetched into this client
//! and interpolated here (class C, [`ArmClass::ClientSide`], [`client_linear`]), gated like the SQL.
//!
//! Both engines write to [`std::env::temp_dir`]; point `TMPDIR` at the reference volume (decision
//! 19: `/mnt/weftbench`) so they share a disk.

#![recursion_limit = "1024"]
#![forbid(clippy::pedantic, clippy::nursery, clippy::all)]
#![allow(clippy::multiple_crate_versions)]

pub mod clickhouse;
pub mod combine;
pub mod duck;
pub mod influxdb3;
pub mod iotdb;
pub mod questdb;
pub mod render;
pub mod timescale;
pub mod tsbs;
pub mod tsbs_clickhouse;
pub mod tsbs_questdb;
pub mod tsbs_timescale;
pub mod weft;

/// A count or timestamp as `f64`, `NaN` in the case a type has no `f64` form (no integer type is in that case).
#[must_use]
pub fn as_f64<T: ToPrimitive + Copy>(v: T) -> f64 {
	v.to_f64().unwrap_or(f64::NAN)
}

/// Substitute each `{name}` in a SQL template with the value paired with `name`.
pub(crate) fn fill(template: &str, args: &[(&str, &dyn std::fmt::Display)]) -> String {
	args.iter().fold(template.to_owned(), |sql, (name, value)| sql.replace(&format!("{{{name}}}"), &value.to_string()))
}

use std::time::Instant;

use bigdecimal::{BigDecimal, FromPrimitive, ToPrimitive};
use chrono::{DateTime, Utc};
use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use serde::{Deserialize, Serialize};
use splimes::{Point, Resolution, Spline};
use weft_bench::{
	accuracy::{synthetic_ground_truth, AccuracyMetrics}, report::RunMetadata, scale::ScalePreset, schema::{BetweenRun, ResultDigest}, stats::{BootstrapConfig, LatencyCis, LatencyStats}, uci::UciCorpus, InterpolationProfile, SignalShape, SyntheticParams
};

/// Version of the report this crate writes. Separate from `weft-bench`'s schema: the shapes differ.
///
/// v2 (EVI-15R) adds `invocation`, `scratch_dir` and `optimized`, which the renderer's
/// reproduction and caveat sections read; a v1 report deserializes with them empty.
///
/// v3 (EVI-14) adds the `downsample` phase, the `storage_bytes` of a load, and three arms
/// (`weftdb-stored-bulk`, `duckdb-decimal`, and a store-backed `weftdb-stored`).
///
/// v4 (#146) adds each result's `warmth` (warm, OS-cold or restarted) and the report's
/// `cold_hook`; a v3 report deserializes with every result warm.
///
/// v5 (#147) keeps each result's raw `samples_ns`; an older report deserializes with none.
///
/// v6 (#147) adds each gate's `answer_sha256`, a combined report's `between_run` and
/// `combined_from`, and the run manifest: the `inputs` files' hashes, the `binary_sha256` and the
/// engine `containers`.
///
/// v7 (#148) adds each arm's interpolation `class` (native, portable SQL, client-side) and, for a
/// native fill that computes another answer, its `own_answer`, and each gate's `unfilled_points`.
///
/// v8 (#516) adds each gate's `indeterminate`: a digest disagreement where every run stayed inside
/// its tolerance is non-determinism, not a wrong answer and not a failure. The combined gate's
/// `passed` stays false to keep the row out of verdicts.
///
/// v9 (TAG-12, #341) adds `tsbs_queries`: WeftDB's timed answers to TSBS's tag-grouped devops
/// queries (`--tsbs-queries`), each gated against the in-memory reference. Absent when empty.
pub const XBENCH_SCHEMA_VERSION: u32 = 9;

/// The reductions the downsample phase computes per bucket.
pub const DOWNSAMPLE_AGGREGATIONS: [weft_reduce::Aggregation; 3] = [weft_reduce::Aggregation::Min, weft_reduce::Aggregation::Max, weft_reduce::Aggregation::Avg];

/// Seed for every generated dataset unless the caller gives another.
pub const DEFAULT_SEED: u64 = 0x5EED_E713;

/// Decimal places synthetic values are rounded to, so every engine stores the same exact numbers
/// and EVI-14's `DECIMAL` arm can hold them.
pub const SYNTHETIC_DECIMALS: u32 = 6;

/// Share of samples removed from the synthetic datasets, by either missingness pattern.
pub const MISSINGNESS: f64 = 0.20;

/// How missing samples are distributed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DatasetKind {
	/// Synthetic signal, each sample dropped independently (missing completely at random).
	Mcar,
	/// Synthetic signal with contiguous runs of samples removed (an outage).
	Block,
	/// The UCI household-power corpus: real data, its own gaps, no ground truth.
	Uci,
	/// One host's field from TSBS's `cpu-only` generator: a gap-free random walk every ten
	/// seconds, no ground truth.
	Tsbs,
}

/// One benchmark input: the knots every arm loads and the grid every arm fills.
#[derive(Debug, Clone)]
pub struct Dataset {
	/// Name recorded in the report (`<kind>-<scale>`).
	pub name: String,
	/// Missingness pattern.
	pub kind: DatasetKind,
	/// Size preset.
	pub scale: ScalePreset,
	/// Time-sorted knots.
	pub points: Vec<Point>,
	/// First grid instant.
	pub start: DateTime<Utc>,
	/// Last grid instant (inclusive).
	pub end: DateTime<Utc>,
	/// Grid step.
	pub resolution: Resolution,
	/// Analytic ground truth on the grid, for synthetic datasets.
	pub truth: Option<Vec<f64>>,
	/// Share of the source series that is missing.
	pub missingness_fraction: f64,
	/// Bucket width for the downsample phase.
	pub bucket: Resolution,
}

/// One downsample bucket, as `f64` for comparison across engines.
#[derive(Debug, Clone, PartialEq)]
pub struct BucketRow {
	/// The bucket's epoch-aligned start, in nanoseconds.
	pub start_ns: i64,
	/// Rows in the bucket.
	pub count: u64,
	/// Smallest value.
	pub min: f64,
	/// Largest value.
	pub max: f64,
	/// Mean.
	pub avg: f64,
}

impl BucketRow {
	/// `weft_reduce`'s buckets as rows.
	///
	/// # Errors
	///
	/// If a bucket lacks one of [`DOWNSAMPLE_AGGREGATIONS`] or its start is out of range.
	pub fn from_weft(buckets: &[weft_reduce::Bucket]) -> anyhow::Result<Vec<Self>> {
		buckets.iter()
			.map(|b| {
				let get = |k: &str| b.values.get(k).and_then(ToPrimitive::to_f64).ok_or_else(|| anyhow::anyhow!("bucket at {} has no {k}", b.timestamp));
				Ok(Self { start_ns: b.timestamp.timestamp_nanos_opt().ok_or_else(|| anyhow::anyhow!("bucket start {} out of range", b.timestamp))?, count: b.count as u64, min: get("min")?, max: get("max")?, avg: get("avg")? })
			})
			.collect()
	}
}

impl Dataset {
	/// Number of instants on the grid.
	#[must_use]
	pub fn grid_len(&self) -> usize {
		weft_bench::adapter::grid_timestamps(self.start, self.end, self.resolution).len()
	}

	/// A synthetic dataset over one day at `scale.point_count()` samples, reconstructed per second.
	///
	/// Both patterns start from the same seeded profile; `Block` generates it gap-free and then
	/// removes runs, so the two differ only in where the gaps fall. The ground truth is the
	/// profile's analytic signal, which removal does not change.
	///
	/// # Errors
	///
	/// If `kind` is [`DatasetKind::Uci`] or [`DatasetKind::Tsbs`] (use [`Dataset::uci`] or
	/// [`Dataset::tsbs`]) or the truth cannot be computed.
	pub fn synthetic(kind: DatasetKind, scale: ScalePreset, seed: u64) -> anyhow::Result<Self> {
		let missingness = match kind {
			DatasetKind::Mcar => MISSINGNESS,
			DatasetKind::Block => 0.0,
			DatasetKind::Uci | DatasetKind::Tsbs => anyhow::bail!("a {} dataset is loaded from its file", kind.as_str()),
		};
		let params = SyntheticParams { seed, input_points: scale.point_count(), missingness_fraction: missingness, signal_shape: SignalShape::MultiSine, spline: Spline::Linear, resolution: Resolution::Seconds, value_decimals: Some(SYNTHETIC_DECIMALS), ..SyntheticParams::default() };
		let name = format!("{}-{}", kind.as_str(), scale.as_str());
		let profile = InterpolationProfile::synthetic(name.clone(), params);
		let generated = profile.generate();
		let (points, missingness_fraction) = if kind == DatasetKind::Block {
			let before = generated.len();
			let kept = remove_blocks(generated, MISSINGNESS, seed);
			let removed = as_f64(before - kept.len()) / as_f64(before);
			(kept, removed)
		} else {
			(generated, MISSINGNESS)
		};
		let truth = synthetic_ground_truth(&profile)?;
		Ok(Self { name, kind, scale, points, start: profile.start(), end: profile.end(), resolution: profile.resolution, truth: Some(truth), missingness_fraction, bucket: Resolution::Minutes })
	}

	/// The first `scale.point_count()` rows of a UCI corpus, reconstructed per minute (the corpus'
	/// own cadence) from its first to its last instant.
	///
	/// # Errors
	///
	/// If the corpus has fewer than two rows or an instant outside chrono's range.
	pub fn uci(corpus: &UciCorpus, scale: ScalePreset) -> anyhow::Result<Self> {
		let rows = scale.point_count().min(corpus.timestamps.len());
		anyhow::ensure!(rows >= 2, "the UCI corpus needs at least two rows, found {rows}");
		let points = corpus.timestamps[..rows].iter().zip(&corpus.values[..rows]).map(|(&t, v)| DateTime::<Utc>::from_timestamp(t, 0).map(|at| Point::new(at, v.clone())).ok_or_else(|| anyhow::anyhow!("UCI instant {t} is out of range"))).collect::<anyhow::Result<Vec<_>>>()?;
		let (start, end) = (points[0].timestamp, points[rows - 1].timestamp);
		Ok(Self { name: format!("uci-{}", scale.as_str()), kind: DatasetKind::Uci, scale, points, start, end, resolution: Resolution::Minutes, truth: None, missingness_fraction: corpus.missingness_fraction(), bucket: Resolution::Hours })
	}

	/// A TSBS series over the synthetic datasets' span, `scale.point_count()` seconds from its
	/// first reading, reconstructed per second: the same grid as the synthetic datasets, from a
	/// knot every TSBS `--log-interval` instead of every second.
	///
	/// # Errors
	///
	/// If fewer than two readings fall in the span.
	pub fn tsbs(series: &tsbs::TsbsSeries, scale: ScalePreset) -> anyhow::Result<Self> {
		let start = series.points.first().ok_or_else(|| anyhow::anyhow!("the TSBS series is empty"))?.timestamp;
		let span = chrono::Duration::seconds(i64::try_from(scale.point_count())?);
		let points: Vec<Point> = series.points.iter().take_while(|p| p.timestamp - start <= span).cloned().collect();
		anyhow::ensure!(points.len() >= 2, "{} readings of {} fall in the {} span; at least two are needed", points.len(), series.host, scale.as_str());
		Ok(Self { name: format!("tsbs-{}", scale.as_str()), kind: DatasetKind::Tsbs, scale, start, end: start + span, points, resolution: Resolution::Seconds, truth: None, missingness_fraction: 0.0, bucket: Resolution::Minutes })
	}
}

impl DatasetKind {
	/// Stable label used in dataset names.
	#[must_use]
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Mcar => "mcar",
			Self::Block => "block",
			Self::Uci => "uci",
			Self::Tsbs => "tsbs",
		}
	}
}

/// Remove about `fraction` of `points` as contiguous runs, seeded. A run is 1/200 of the series
/// (at least ten samples), so a small series still has outages several samples long; the first and
/// last samples are kept so the grid's ends stay inside the data.
fn remove_blocks(points: Vec<Point>, fraction: f64, seed: u64) -> Vec<Point> {
	let n = points.len();
	if n < 4 {
		return points;
	}
	let run = (n / 200).max(10).min(n / 4).max(1);
	let target = (as_f64(n) * fraction).to_usize().unwrap_or(0);
	let mut drop = vec![false; n];
	let mut dropped = 0;
	let mut rng = ChaCha8Rng::seed_from_u64(seed ^ 0xB10C);
	let mut attempts = 0;
	while dropped < target && attempts < 100_000 {
		attempts += 1;
		let at = rng.random_range(1..n - run);
		for flag in &mut drop[at..at + run] {
			if !*flag {
				*flag = true;
				dropped += 1;
			}
		}
	}
	points.into_iter().zip(drop).filter_map(|(p, d)| (!d).then_some(p)).collect()
}

/// What an arm reports about itself, recorded with each of its results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmInfo {
	/// Stable arm name (`weftdb-memory`, `duckdb-double`, …).
	pub arm: String,
	/// Engine and version that produced the numbers.
	pub engine: String,
	/// The value type the engine computes and returns in.
	pub value_type: String,
	/// How the arm stores and reconstructs.
	pub method: String,
	/// Which of the three interpolation classes the arm is (v7); `None` in an older report.
	#[serde(default)]
	pub class: Option<ArmClass>,
	/// For a native fill that computes a different answer from the linear reconstruction, what it
	/// computes instead (v7). Its gate checks the grid's shape, not the values, and the report
	/// shows how far it lies from the reconstruction and the truth instead of timing it against
	/// arms that answer the question asked.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub own_answer: Option<String>,
}

/// The fair protocol's three ways to interpolate with an engine (roadmap 1.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArmClass {
	/// (A) The engine's own interpolation or fill: WeftDB's reconstruction, `TimescaleDB`'s
	/// `time_bucket_gapfill` + `interpolate`, `QuestDB`'s `SAMPLE BY … FILL(LINEAR)`, `InfluxDB` 3's
	/// `date_bin_gapfill` + `interpolate`, `IoTDB`'s `FILL METHOD LINEAR`, `ClickHouse`'s `WITH FILL …
	/// INTERPOLATE`.
	Native,
	/// (B) The linear reconstruction in portable SQL: a time grid, the knots either side of each
	/// instant (`ASOF`/`LATERAL` joins or windows), the line between them.
	PortableSql,
	/// (C) The raw knots fetched into this Rust client and interpolated there, end to end.
	ClientSide,
}

impl ArmClass {
	/// The class's letter and name, as the report prints it.
	#[must_use]
	pub const fn label(self) -> &'static str {
		match self {
			Self::Native => "A · native",
			Self::PortableSql => "B · portable SQL",
			Self::ClientSide => "C · client-side",
		}
	}
}

/// The linear reconstruction a client writes after fetching the knots.
///
/// On the grid `start + i·step` for `i < n`, the line between the knots either side of each
/// instant, the first and last segments extended past the data (splimes' `Linear`). `t` must not decrease; of knots at
/// one instant the last wins. `f64` throughout, as a client holding `f64` rows computes it.
#[must_use]
pub fn client_linear(t: &[i64], v: &[f64], start: i64, step: i64, n: usize) -> Vec<f64> {
	let (mut kt, mut kv): (Vec<i64>, Vec<f64>) = (Vec::with_capacity(t.len()), Vec::with_capacity(v.len()));
	for (&ti, &vi) in t.iter().zip(v) {
		if kt.last() == Some(&ti) {
			*kv.last_mut().unwrap_or(&mut 0.0) = vi;
		} else {
			kt.push(ti);
			kv.push(vi);
		}
	}
	if kt.len() < 2 {
		return vec![kv.first().copied().unwrap_or(f64::NAN); n];
	}
	let mut out = Vec::with_capacity(n);
	let mut seg = 0;
	for i in 0..n {
		let g = start + i64::try_from(i).unwrap_or(i64::MAX) * step;
		while seg + 2 < kt.len() && kt[seg + 1] <= g {
			seg += 1;
		}
		let (a_t, a_v, b_t, b_v) = (kt[seg], kv[seg], kt[seg + 1], kv[seg + 1]);
		// The SQL arms' arithmetic, not a fused multiply-add, so the classes compute alike.
		out.push(if g == a_t {
			a_v
		} else {
			let rise = (b_v - a_v) * (as_f64(g - a_t) / as_f64(b_t - a_t));
			a_v + rise
		});
	}
	out
}

/// A native fill's rows `(bucket start, value)` placed on the grid `start + i·step` for `i < n`;
/// an instant with no row, or a null one, is `NaN` (unfilled), and a row off the grid is dropped.
#[must_use]
pub fn place(rows: &[(i64, f64)], start: i64, step: i64, n: usize) -> Vec<f64> {
	let mut out = vec![f64::NAN; n];
	for &(b, v) in rows {
		if b >= start && (b - start) % step == 0 {
			if let Some(slot) = usize::try_from((b - start) / step).ok().and_then(|i| out.get_mut(i)) {
				*slot = v;
			}
		}
	}
	out
}

impl ArmInfo {
	/// The engine the arm runs on, as the cold hook names it: the arm name's first word
	/// (`clickhouse` for `clickhouse-double`).
	#[must_use]
	pub fn engine_key(&self) -> &str {
		self.arm.split('-').next().unwrap_or(&self.arm)
	}
}

/// An arm's reconstruction in the type its engine returns; converted to `f64` only after timing.
#[derive(Debug)]
pub enum Output {
	/// Exact-decimal points (the `BigDecimal` WeftDB arms).
	Decimal(Vec<Point>),
	/// Binary floats on the grid, in grid order.
	Float(Vec<f64>),
}

impl Output {
	/// The values as `f64`, in grid order (`NaN` where a decimal has no `f64` image).
	#[must_use]
	pub fn to_f64(&self) -> Vec<f64> {
		match self {
			Self::Decimal(points) => points.iter().map(|p| p.value.to_f64().unwrap_or(f64::NAN)).collect(),
			Self::Float(values) => values.clone(),
		}
	}
}

/// One measured phase of one arm on one dataset.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArmResult {
	/// Dataset name.
	pub dataset: String,
	/// Missingness pattern.
	pub kind: DatasetKind,
	/// Size preset name.
	pub scale: String,
	/// Knots loaded.
	pub input_points: usize,
	/// Grid instants reconstructed (interpolation phase) or rows loaded (load phase).
	pub output_points: usize,
	/// Share of the source series missing.
	pub missingness_fraction: f64,
	/// The arm's own report.
	pub arm: ArmInfo,
	/// `load` or `interpolate`.
	pub phase: Phase,
	/// Timed repetitions.
	pub reps: usize,
	/// Latency distribution over the reps.
	pub latency: LatencyStats,
	/// Bootstrap confidence intervals for the latency.
	pub latency_ci: LatencyCis,
	/// The correctness gate (interpolation phase only).
	pub correctness: Option<Correctness>,
	/// Error against the analytic ground truth (synthetic datasets, interpolation phase).
	pub accuracy: Option<AccuracyMetrics>,
	/// Bytes on disk after the load (load phase of a storing arm).
	#[serde(default)]
	pub storage_bytes: Option<u64>,
	/// What was warm when the reps ran (`warm` in a v3 report, which timed only warm reps).
	#[serde(default)]
	pub warmth: Warmth,
	/// Every timed rep behind [`Self::latency`], in nanoseconds and in the order taken (v5);
	/// empty in older reports.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub samples_ns: Vec<u64>,
	/// How the runs a combined report pooled differed (`weft-xbench combine`, v6); `None` for one run.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub between_run: Option<BetweenRun>,
}

/// What was warm when a result's reps ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Warmth {
	/// Back-to-back reps: the engine's caches and the OS page cache hold what the last rep read.
	#[default]
	Warm,
	/// The OS page cache dropped before each rep; the engine kept running, its own caches intact.
	OsCold,
	/// The engine restarted (an in-process arm closed and reopened its files) and the OS page
	/// cache dropped before each rep: the first query after a restart.
	Restarted,
}

impl Warmth {
	/// The name the report and the console use.
	#[must_use]
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Warm => "warm",
			Self::OsCold => "os-cold",
			Self::Restarted => "restarted",
		}
	}
}

/// The command that makes a rep cold.
///
/// It runs as `sh -c 'HOOK "$@"' sh ACTION ENGINE` outside the clock: `drop-caches ENGINE` empties the OS page cache, `restart ENGINE` restarts that engine's
/// server (the in-process engines, `weftdb` and `duckdb`, have none to restart; the arm reopens
/// its files itself). `scripts/xbench/cold-hook.sh` is the reference host's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cold {
	/// The hook command line.
	pub hook: String,
	/// Cold reps per phase and warmth.
	pub reps: usize,
}

impl Cold {
	/// Run the hook for `action` on `engine`.
	///
	/// # Errors
	///
	/// If the hook cannot start or exits unsuccessfully.
	pub async fn run(&self, action: &str, engine: &str) -> anyhow::Result<()> {
		let status = tokio::process::Command::new("sh").arg("-c").arg(format!("{} \"$@\"", self.hook)).arg("sh").arg(action).arg(engine).status().await?;
		anyhow::ensure!(status.success(), "cold hook `{} {action} {engine}` exited with {status}", self.hook);
		Ok(())
	}
}

/// How many reps of each kind a run times.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Protocol {
	/// Timed loads per arm and dataset.
	pub load_reps: usize,
	/// Warm reps per phase.
	pub reps: usize,
	/// Seed for the synthetic datasets and the bootstrap.
	pub seed: u64,
	/// OS-cold and post-restart reps, when the run has a hook to make them.
	pub cold: Option<Cold>,
}

/// Which phase a result times.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
	/// Getting the dataset into durable storage.
	Load,
	/// Reconstructing the grid from loaded data.
	Interpolate,
	/// Reducing loaded data into buckets (count, min, max, avg).
	Downsample,
}

/// Agreement of an arm's grid with the in-memory WeftDB reference.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Correctness {
	/// Grid instants expected.
	pub expected_points: usize,
	/// Grid instants returned.
	pub actual_points: usize,
	/// Every returned value is finite.
	pub values_finite: bool,
	/// Largest absolute difference from the reference, over the grid.
	pub max_abs_diff_vs_reference: f64,
	/// The tolerance the difference was held to.
	pub tolerance: f64,
	/// Grid size matches, values are finite and within tolerance.
	pub passed: bool,
	/// Grid instants the arm left without a value (v7): a native fill does not extend past the
	/// first and last knots. Always zero for an arm held to the reference.
	#[serde(default)]
	pub unfilled_points: usize,
	/// Set only by `combine` (#516): the runs' answer digests differed while every run stayed
	/// inside its tolerance, so the answer is not reproducible bit for bit but no run was wrong.
	/// Such a row is neither a pass nor a failure, and stays out of win/loss verdicts.
	#[serde(default)]
	pub indeterminate: bool,
	/// SHA-256 of this arm's answer ([`grid_digest`], [`bucket_digest`]), so separate runs of one arm
	/// can be shown to answer alike (v6). Engines differ in the last bits of a float, so arms are
	/// compared with each other by [`Self::max_abs_diff_vs_reference`], not by this.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub answer_sha256: Option<String>,
}

/// Significant digits an answer's digest keeps of each float: a run that differs past them (a
/// parallel sum's rounding order) still answers alike, one that differs within them does not.
const DIGEST_DIGITS: usize = 12;

/// SHA-256 of an interpolated grid, each value to `DIGEST_DIGITS` (12) significant digits.
#[must_use]
pub fn grid_digest(values: &[f64]) -> String {
	ResultDigest::of(values.iter().enumerate().map(|(i, v)| (i, format!("{v:.*e}", DIGEST_DIGITS - 1))))
}

/// SHA-256 of downsample buckets: start, count, min and max exactly, the mean to
/// `DIGEST_DIGITS` (12) significant digits.
#[must_use]
pub fn bucket_digest(rows: &[BucketRow]) -> String {
	ResultDigest::of(rows.iter().map(|r| (r.start_ns, format!("{} {:e} {:e} {:.*e}", r.count, r.min, r.max, DIGEST_DIGITS - 1, r.avg))))
}

/// Relative tolerance against the reference.
///
/// Binary floating point and exact decimals agree to about 1e-12 of the series' magnitude on a
/// linear interpolation; anything past 1e-9 is a different answer, not rounding.
pub const RELATIVE_TOLERANCE: f64 = 1e-9;

impl Correctness {
	/// Compare buckets with the reference's: the same buckets, with the same counts, and min, max
	/// and avg within tolerance. A missing, extra or shifted bucket fails outright.
	#[must_use]
	pub fn check_buckets(rows: &[BucketRow], reference: &[BucketRow]) -> Self {
		let same_shape = rows.len() == reference.len() && rows.iter().zip(reference).all(|(a, b)| a.start_ns == b.start_ns && a.count == b.count);
		let flat = |rs: &[BucketRow]| rs.iter().flat_map(|r| [r.min, r.max, r.avg]).collect::<Vec<f64>>();
		let mut gate = Self::check(&flat(rows), &flat(reference), reference.len() * 3);
		gate.answer_sha256 = Some(bucket_digest(rows));
		gate.expected_points = reference.len();
		gate.actual_points = rows.len();
		if !same_shape {
			gate.max_abs_diff_vs_reference = f64::INFINITY;
			gate.passed = false;
		}
		gate
	}

	/// Compare `values` with `reference` on a grid of `expected` instants.
	#[must_use]
	pub fn check(values: &[f64], reference: &[f64], expected: usize) -> Self {
		let values_finite = values.iter().all(|v| v.is_finite());
		let max_abs_diff_vs_reference = if values.len() == reference.len() { values.iter().zip(reference).map(|(a, b)| (a - b).abs()).fold(0.0, f64::max) } else { f64::INFINITY };
		let magnitude = reference.iter().map(|v| v.abs()).fold(1.0, f64::max);
		let tolerance = RELATIVE_TOLERANCE * magnitude;
		let passed = values.len() == expected && values_finite && max_abs_diff_vs_reference <= tolerance;
		Self { expected_points: expected, actual_points: values.len(), values_finite, max_abs_diff_vs_reference, tolerance, passed, unfilled_points: 0, answer_sha256: Some(grid_digest(values)), indeterminate: false }
	}

	/// The gate of a native fill that answers a different question ([`ArmInfo::own_answer`]): the
	/// grid's shape, not its values. It passes when the grid has `expected` instants and every
	/// filled one is finite; the largest difference from the reference over the filled instants
	/// and the count of unfilled ones are recorded, not judged.
	#[must_use]
	pub fn check_shape(values: &[f64], reference: &[f64], expected: usize) -> Self {
		let filled: Vec<(f64, f64)> = values.iter().zip(reference).filter(|(v, _)| !v.is_nan()).map(|(a, b)| (*a, *b)).collect();
		let values_finite = filled.iter().all(|(v, _)| v.is_finite());
		let max_abs_diff_vs_reference = filled.iter().map(|(a, b)| (a - b).abs()).fold(0.0, f64::max);
		let magnitude = reference.iter().map(|v| v.abs()).fold(1.0, f64::max);
		let unfilled_points = values.len() - filled.len();
		Self { expected_points: expected, actual_points: values.len(), values_finite, max_abs_diff_vs_reference, tolerance: RELATIVE_TOLERANCE * magnitude, passed: values.len() == expected && values_finite && !filled.is_empty(), unfilled_points, answer_sha256: Some(grid_digest(values)), indeterminate: false }
	}
}

/// Engine versions the run used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineVersion {
	/// Engine name.
	pub engine: String,
	/// Version string as the engine reports it.
	pub version: String,
}

/// The cross-engine report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct XbenchReport {
	/// [`XBENCH_SCHEMA_VERSION`].
	pub schema_version: u32,
	/// Hardware, disk, toolchain: the same run metadata `weft-bench` records.
	pub metadata: RunMetadata,
	/// Engines and versions.
	pub engines: Vec<EngineVersion>,
	/// Seed for the synthetic datasets.
	pub seed: u64,
	/// The repository commit the WeftDB arms were built from, when the run could read it.
	pub source_commit: Option<String>,
	/// The command line that produced the report, for the reproduction section.
	#[serde(default)]
	pub invocation: Vec<String>,
	/// Where both engines wrote their files (`TMPDIR`).
	#[serde(default)]
	pub scratch_dir: Option<String>,
	/// Whether the binary was an optimised build (`None` in a v1 report, which did not record it).
	#[serde(default)]
	pub optimized: Option<bool>,
	/// The hook that made the cold reps, when the run had any.
	#[serde(default)]
	pub cold_hook: Option<String>,
	/// Every arm × dataset × phase × warmth.
	pub results: Vec<ArmResult>,
	/// The input files the datasets were read from (`--uci`, `--tsbs`), with their hashes (v6).
	#[serde(default)]
	pub inputs: Vec<InputFile>,
	/// SHA-256 of the binary that ran (v6).
	#[serde(default)]
	pub binary_sha256: Option<String>,
	/// The engine servers' containers as `docker inspect` described them (`--container`, v6).
	#[serde(default)]
	pub containers: Vec<Container>,
	/// For a combined report, each pooled run's report file and its SHA-256 (v6); empty for one run.
	#[serde(default)]
	pub combined_from: Vec<InputFile>,
	/// WeftDB's timed answers to TSBS's tag-grouped queries (`--tsbs-queries`, v9); empty when the
	/// phase did not run.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub tsbs_queries: Vec<TsbsQueryResult>,
}

/// One TSBS query type, timed over its seeded instances against the WeftDB store (TAG-12, #341).
///
/// Each rep answers a different instance, as a `tsbs_run_queries` file of generated queries does,
/// so the latency spans the hosts and windows drawn, not one cached question. Every answer is
/// compared with [`tsbs::TsbsCpu::answer`] outside the timed span.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TsbsQueryResult {
	/// The query type, as `tsbs_generate_queries --query-type` names it.
	pub query: String,
	/// The engine arm that answered: `weftdb-store`, `timescaledb` with `--timescale`, `clickhouse`
	/// with `--clickhouse`, or `questdb` with `--questdb` (whose `cpu-max-all-*` and
	/// `groupby-orderby-limit` ask another question: [`tsbs_questdb::asks_another_question`]).
	pub arm: String,
	/// Hosts in the loaded data.
	pub hosts: usize,
	/// Readings loaded, across every host (each one ten field values).
	pub readings: usize,
	/// Timed instances.
	pub reps: usize,
	/// Latency distribution over the reps.
	pub latency: LatencyStats,
	/// Bootstrap confidence intervals for the latency.
	pub latency_ci: LatencyCis,
	/// Every timed rep, in nanoseconds and in the order taken.
	pub samples_ns: Vec<u64>,
	/// Rows returned across every instance.
	pub answer_rows: usize,
	/// Instances whose answer differed from the reference.
	pub mismatches: usize,
	/// Every instance answered as the reference does.
	pub passed: bool,
}

/// A file the run read, as the run found it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputFile {
	/// What the file was (`uci`, `tsbs`, `run`).
	pub role: String,
	/// The path given.
	pub path: String,
	/// Its size.
	pub bytes: u64,
	/// Its SHA-256.
	pub sha256: String,
}

impl InputFile {
	/// Hash the file at `path`.
	///
	/// # Errors
	///
	/// If the file cannot be read.
	pub fn hash(role: &str, path: &std::path::Path) -> anyhow::Result<Self> {
		use sha2::Digest as _;
		let mut file = std::fs::File::open(path).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
		let mut hasher = sha2::Sha256::new();
		let bytes = std::io::copy(&mut file, &mut hasher)?;
		Ok(Self { role: role.to_string(), path: path.display().to_string(), bytes, sha256: hex(&hasher.finalize()) })
	}
}

fn hex(bytes: &[u8]) -> String {
	use std::fmt::Write as _;
	bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
		let _ = write!(s, "{b:02x}");
		s
	})
}

/// An engine server's container: the image it ran and how it was started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Container {
	/// The engine (`clickhouse`, `timescaledb`, …).
	pub engine: String,
	/// The container's name.
	pub name: String,
	/// The image reference it was started from.
	pub image: String,
	/// The image's content digest (`sha256:…`), which pins it where a tag does not.
	pub image_id: String,
	/// Entrypoint and command, which carry the engine's command-line settings.
	pub command: Vec<String>,
	/// Environment, which carries the settings some images read (`IoTDB`, `QuestDB`); a variable
	/// whose name suggests a secret is kept with its value replaced.
	pub env: Vec<String>,
}

/// Names of environment variables whose values a report must not carry.
const SECRET_NAMES: [&str; 5] = ["PASS", "SECRET", "TOKEN", "KEY", "CREDENTIAL"];

impl Container {
	/// Describe the container `name` of `engine` from `docker inspect`.
	///
	/// # Errors
	///
	/// If `docker inspect` fails or prints something else than one container.
	pub fn inspect(engine: &str, name: &str) -> anyhow::Result<Self> {
		let out = std::process::Command::new("docker").args(["inspect", "--type", "container", name]).output()?;
		anyhow::ensure!(out.status.success(), "docker inspect {name}: {}", String::from_utf8_lossy(&out.stderr).trim());
		Self::from_inspect(engine, name, &serde_json::from_slice(&out.stdout)?)
	}

	/// Describe a container from `docker inspect`'s JSON.
	///
	/// # Errors
	///
	/// If the JSON is not one container's description.
	pub fn from_inspect(engine: &str, name: &str, json: &serde_json::Value) -> anyhow::Result<Self> {
		let c = json.as_array().and_then(|a| a.first()).ok_or_else(|| anyhow::anyhow!("docker inspect {name}: no container"))?;
		let strings = |v: &serde_json::Value| v.as_array().map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_string)).collect::<Vec<_>>()).unwrap_or_default();
		let config = &c["Config"];
		let command = [strings(&config["Entrypoint"]), strings(&config["Cmd"])].concat();
		let env = strings(&config["Env"])
			.into_iter()
			.map(|kv| match kv.split_once('=') {
				Some((k, _)) if SECRET_NAMES.iter().any(|s| k.to_ascii_uppercase().contains(s)) => format!("{k}=<redacted>"),
				_ => kv,
			})
			.collect();
		Ok(Self { engine: engine.to_string(), name: name.to_string(), image: config["Image"].as_str().unwrap_or_default().to_string(), image_id: c["Image"].as_str().unwrap_or_default().to_string(), command, env })
	}
}

impl XbenchReport {
	/// True when every interpolation result and every TSBS query passed its correctness gate.
	#[must_use]
	pub fn all_correct(&self) -> bool {
		self.results.iter().filter_map(|r| r.correctness.as_ref()).all(|c| c.passed) && self.tsbs_queries.iter().all(|q| q.passed)
	}
}

/// How long a restarted server gets to answer again.
pub const RESTART_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Call `probe` on the blocking pool until it succeeds, for up to [`RESTART_TIMEOUT`]: a
/// restarted server refuses connections, then errors, for a while before it answers.
///
/// # Errors
///
/// The probe's last error, once the timeout passes.
pub async fn await_ready<T: Send + 'static>(engine: &'static str, mut probe: impl FnMut() -> anyhow::Result<T> + Send + 'static) -> anyhow::Result<T> {
	tokio::task::spawn_blocking(move || {
		let deadline = Instant::now() + RESTART_TIMEOUT;
		loop {
			match probe() {
				Ok(value) => return Ok(value),
				Err(e) if Instant::now() >= deadline => return Err(e.context(format!("{engine} did not answer within {RESTART_TIMEOUT:?} of a restart"))),
				Err(_) => std::thread::sleep(std::time::Duration::from_millis(250)),
			}
		}
	})
	.await?
}

/// Elapsed nanoseconds since `since`, saturated into a `u64`.
#[must_use]
pub fn span_ns(since: Instant) -> u64 {
	u64::try_from(since.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// Latency statistics and their bootstrap intervals, seeded from the dataset seed.
#[must_use]
pub fn latency(samples: &[u64], seed: u64) -> (LatencyStats, LatencyCis) {
	(LatencyStats::from_samples(samples), LatencyStats::bootstrap_cis(samples, &BootstrapConfig { seed: seed ^ 0x_C0FF_EE15_C0DE_u64, ..BootstrapConfig::default() }))
}

/// Accuracy of `values` (grid order) against `truth`, or `None` when the lengths differ.
#[must_use]
pub fn accuracy(values: &[f64], ds: &Dataset, truth: &[f64]) -> Option<AccuracyMetrics> {
	let grid = weft_bench::adapter::grid_timestamps(ds.start, ds.end, ds.resolution);
	if grid.len() != values.len() {
		return None;
	}
	// A native fill's unfilled instants are left out, not scored as zeros.
	let (points, truth): (Vec<Point>, Vec<f64>) = grid.into_iter().zip(values).zip(truth).filter(|((_, v), _)| !v.is_nan()).map(|((t, v), truth)| (Point::new(t, BigDecimal::from_f64(*v).unwrap_or_default()), *truth)).unzip();
	AccuracyMetrics::from_aligned(&points, &truth).ok()
}

/// Measure one arm on one dataset.
///
/// `load_reps` timed loads (when the arm loads), then `reps` timed reconstructions from the last load, each checked against `reference` (the in-memory
/// WeftDB grid, in `f64`) and, for synthetic data, scored against the ground truth.
///
/// Knot copies for the arms that take points per call are made before the timer starts.
///
/// With [`Protocol::cold`], an arm that loads then times `cold.reps` more of each phase OS-cold and
/// as many after a restart, each gated like the warm reps; the hook and the reopen run outside the
/// clock.
///
/// # Errors
///
/// If `reps` or `load_reps` is zero, or the arm fails to load or reconstruct, or the cold hook
/// fails.
pub async fn measure<A: weft::Arm>(arm: &mut A, ds: &Dataset, reference: &Reference, protocol: &Protocol) -> anyhow::Result<Vec<ArmResult>> {
	let Protocol { load_reps, reps, seed, ref cold } = *protocol;
	anyhow::ensure!(reps > 0 && load_reps > 0, "reps and load reps must be > 0");
	anyhow::ensure!(cold.as_ref().is_none_or(|c| c.reps > 0), "cold reps must be > 0");
	let info = arm.info();
	let row = |phase, warmth, output_points, reps, samples: &[u64], correctness, accuracy, storage_bytes| {
		let (latency, latency_ci) = latency(samples, seed);
		ArmResult { dataset: ds.name.clone(), kind: ds.kind, scale: ds.scale.as_str().to_string(), input_points: ds.points.len(), output_points, missingness_fraction: ds.missingness_fraction, arm: info.clone(), phase, reps, latency, latency_ci, correctness, accuracy, storage_bytes, warmth, samples_ns: samples.to_vec(), between_run: None }
	};
	// An arm with nothing loaded keeps nothing to go cold.
	let warmths: &[Warmth] = match cold {
		Some(_) if arm.loads() => &[Warmth::Warm, Warmth::OsCold, Warmth::Restarted],
		_ => &[Warmth::Warm],
	};
	let mut results = Vec::with_capacity(3 * warmths.len());

	let mut load_samples = Vec::with_capacity(load_reps);
	// An arm whose load is another arm's figure loads once: it only needs the data there.
	for _ in 0..if arm.loads() && arm.reports_load() { load_reps } else { 1 } {
		// Outside the clock: the previous rep's teardown is not part of this load.
		arm.unload();
		let t0 = Instant::now();
		arm.load(ds).await?;
		load_samples.push(span_ns(t0));
	}
	if arm.loads() && arm.reports_load() {
		results.push(row(Phase::Load, Warmth::Warm, ds.points.len(), load_reps, &load_samples, None, None, arm.storage_bytes()));
	}

	let engine = info.engine_key();
	for &warmth in warmths {
		let reps = if warmth == Warmth::Warm { reps } else { cold.as_ref().map_or(reps, |c| c.reps) };
		let mut samples = Vec::with_capacity(reps);
		let mut last = None;
		for _ in 0..reps {
			chill(arm, cold.as_ref(), warmth, engine).await?;
			let knots = ds.points.clone();
			let t0 = Instant::now();
			let output = arm.interpolate(ds, knots).await?;
			samples.push(span_ns(t0));
			last = Some(output);
		}
		let values = last.map(|o| o.to_f64()).unwrap_or_default();
		let correctness = if info.own_answer.is_some() { Correctness::check_shape(&values, &reference.grid, ds.grid_len()) } else { Correctness::check(&values, &reference.grid, ds.grid_len()) };
		let accuracy = ds.truth.as_deref().and_then(|truth| accuracy(&values, ds, truth));
		results.push(row(Phase::Interpolate, warmth, values.len(), reps, &samples, Some(correctness), accuracy, None));

		if arm.downsamples() {
			let mut samples = Vec::with_capacity(reps);
			let mut last = Vec::new();
			for _ in 0..reps {
				chill(arm, cold.as_ref(), warmth, engine).await?;
				let knots = ds.points.clone();
				let t0 = Instant::now();
				let buckets = arm.downsample(ds, knots).await?;
				samples.push(span_ns(t0));
				last = buckets;
			}
			let correctness = Correctness::check_buckets(&last, &reference.buckets);
			results.push(row(Phase::Downsample, warmth, last.len(), reps, &samples, Some(correctness), None, None));
		}
	}
	Ok(results)
}

/// Make the next rep `warmth`: restart the engine and reopen the arm's handle on it, then drop the
/// OS page cache, so nothing the reopen read stays cached. A warm rep needs nothing.
async fn chill<A: weft::Arm>(arm: &mut A, cold: Option<&Cold>, warmth: Warmth, engine: &str) -> anyhow::Result<()> {
	let Some(cold) = cold else { return Ok(()) };
	match warmth {
		Warmth::Warm => return Ok(()),
		Warmth::OsCold => {}
		Warmth::Restarted => {
			cold.run("restart", engine).await?;
			arm.reopen().await?;
		}
	}
	cold.run("drop-caches", engine).await
}

/// What every arm is checked against: WeftDB's in-memory grid (`f64`) and `weft_reduce`'s buckets.
#[derive(Debug, Clone)]
pub struct Reference {
	/// The in-memory reconstruction, in grid order.
	pub grid: Vec<f64>,
	/// The in-memory reduction, in bucket order.
	pub buckets: Vec<BucketRow>,
}

/// The in-memory WeftDB reconstruction of `ds`, in `f64`: the reference every arm is checked against.
///
/// # Errors
///
/// If splimes refuses the dataset.
pub async fn reference(ds: &Dataset) -> anyhow::Result<Reference> {
	use weft::Arm;
	let grid = weft::WeftMemory.interpolate(ds, ds.points.clone()).await?.to_f64();
	let buckets = weft::WeftMemory.downsample(ds, ds.points.clone()).await?;
	Ok(Reference { grid, buckets })
}

/// The engine servers a run compares against, beside the in-process engines. An engine left
/// `None` is not run, and the report's engine list says which ran.
#[derive(Debug, Clone, Default)]
pub struct Servers {
	/// A `ClickHouse` HTTP endpoint (`--clickhouse URL`).
	pub clickhouse: Option<clickhouse::Server>,
	/// A `PostgreSQL` connection string for a server with `TimescaleDB` (`--timescale URL`).
	pub timescale: Option<String>,
	/// A `QuestDB` server's `host:port` (`--questdb ADDR`), QWP and HTTP on the one port.
	pub questdb: Option<questdb::Server>,
	/// An `InfluxDB` 3 HTTP endpoint (`--influxdb3 URL`).
	pub influxdb3: Option<influxdb3::Server>,
	/// An Apache `IoTDB` REST service (`--iotdb URL`).
	pub iotdb: Option<iotdb::Server>,
}

/// Run every arm over every dataset.
///
/// # Errors
///
/// If any arm fails outright; a wrong answer is not an error, it fails that result's gate.
pub async fn run(datasets: &[Dataset], servers: &Servers, protocol: &Protocol, metadata: RunMetadata, source_commit: Option<String>, invocation: Vec<String>) -> anyhow::Result<XbenchReport> {
	let mut results = Vec::new();
	for ds in datasets {
		let reference = reference(ds).await?;
		results.extend(measure(&mut weft::WeftMemory, ds, &reference, protocol).await?);
		results.extend(measure(&mut weft::WeftStore::stored(), ds, &reference, protocol).await?);
		results.extend(measure(&mut weft::WeftStore::stored_f64(), ds, &reference, protocol).await?);
		results.extend(measure(&mut weft::WeftStore::stored_bulk(), ds, &reference, protocol).await?);
		results.extend(measure(&mut duck::Duck::double(), ds, &reference, protocol).await?);
		results.extend(measure(&mut duck::Duck::decimal(), ds, &reference, protocol).await?);
		results.extend(measure(&mut duck::Duck::client(), ds, &reference, protocol).await?);
		if let Some(server) = &servers.clickhouse {
			results.extend(measure(&mut clickhouse::ClickHouse::double(server.clone()), ds, &reference, protocol).await?);
			results.extend(measure(&mut clickhouse::ClickHouse::decimal(server.clone()), ds, &reference, protocol).await?);
			results.extend(measure(&mut clickhouse::ClickHouse::double_merge(server.clone()), ds, &reference, protocol).await?);
			results.extend(measure(&mut clickhouse::ClickHouse::native(server.clone()), ds, &reference, protocol).await?);
			results.extend(measure(&mut clickhouse::ClickHouse::client(server.clone()), ds, &reference, protocol).await?);
		}
		if let Some(url) = &servers.timescale {
			results.extend(measure(&mut timescale::Timescale::double(url), ds, &reference, protocol).await?);
			results.extend(measure(&mut timescale::Timescale::numeric(url), ds, &reference, protocol).await?);
			results.extend(measure(&mut timescale::Timescale::native(url), ds, &reference, protocol).await?);
			results.extend(measure(&mut timescale::Timescale::client(url), ds, &reference, protocol).await?);
		}
		if let Some(server) = &servers.questdb {
			results.extend(measure(&mut questdb::QuestDb::double(server.clone()), ds, &reference, protocol).await?);
			results.extend(measure(&mut questdb::QuestDb::decimal(server.clone()), ds, &reference, protocol).await?);
			results.extend(measure(&mut questdb::QuestDb::double_linear(server.clone()), ds, &reference, protocol).await?);
			results.extend(measure(&mut questdb::QuestDb::native(server.clone()), ds, &reference, protocol).await?);
			results.extend(measure(&mut questdb::QuestDb::client(server.clone()), ds, &reference, protocol).await?);
		}
		if let Some(server) = &servers.influxdb3 {
			results.extend(measure(&mut influxdb3::Influx::double(server.clone()), ds, &reference, protocol).await?);
			results.extend(measure(&mut influxdb3::Influx::native(server.clone()), ds, &reference, protocol).await?);
			results.extend(measure(&mut influxdb3::Influx::client(server.clone()), ds, &reference, protocol).await?);
		}
		if let Some(server) = &servers.iotdb {
			results.extend(measure(&mut iotdb::IoTdb::double(server.clone()), ds, &reference, protocol).await?);
			results.extend(measure(&mut iotdb::IoTdb::native(server.clone()), ds, &reference, protocol).await?);
			results.extend(measure(&mut iotdb::IoTdb::client(server.clone()), ds, &reference, protocol).await?);
		}
	}
	let mut engines = vec![EngineVersion { engine: "weftdb".into(), version: weftdb::database::config::VERSION.into() }, EngineVersion { engine: "duckdb".into(), version: duck::duckdb_version()? }];
	if let Some(server) = &servers.clickhouse {
		engines.push(EngineVersion { engine: "clickhouse".into(), version: server.version()? });
	}
	if let Some(url) = &servers.timescale {
		engines.push(EngineVersion { engine: "timescaledb".into(), version: timescale::version(url).await? });
	}
	if let Some(server) = &servers.questdb {
		engines.push(EngineVersion { engine: "questdb".into(), version: server.version()? });
	}
	if let Some(server) = &servers.influxdb3 {
		engines.push(EngineVersion { engine: "influxdb3".into(), version: server.version()? });
	}
	if let Some(server) = &servers.iotdb {
		engines.push(EngineVersion { engine: "iotdb".into(), version: server.version()? });
	}
	Ok(XbenchReport { schema_version: XBENCH_SCHEMA_VERSION, metadata, engines, seed: protocol.seed, source_commit, invocation, scratch_dir: Some(std::env::temp_dir().display().to_string()), optimized: Some(!cfg!(debug_assertions)), cold_hook: protocol.cold.as_ref().map(|c| c.hook.clone()), results, inputs: Vec::new(), binary_sha256: None, containers: Vec::new(), combined_from: Vec::new(), tsbs_queries: Vec::new() })
}

/// Time WeftDB's answers to each of `queries` over `cpu`, loaded once into a tagged store.
///
/// The store is a [`weft::TsbsWeft`]. Each query type draws `reps + 1` seeded instances: the first
/// is answered untimed as a warm-up, then each of the others is timed and then gated against the
/// reference outside the timed span.
///
/// # Errors
///
/// If the store cannot be loaded, an instance cannot be drawn ([`tsbs::TsbsCpu::instances`]), or
/// the store fails a query outright. A wrong answer is not an error; it fails that query's gate.
pub async fn run_tsbs_queries(cpu: &tsbs::TsbsCpu, queries: &[tsbs::TsbsQuery], reps: usize, seed: u64) -> anyhow::Result<Vec<TsbsQueryResult>> {
	run_tsbs_queries_against(cpu, cpu, queries, reps, seed).await
}

/// [`run_tsbs_queries`] with the store loaded from `loaded` and the answers gated against
/// `reference`: the same data in a run, and different data in the test that the gate can fail.
async fn run_tsbs_queries_against(loaded: &tsbs::TsbsCpu, reference: &tsbs::TsbsCpu, queries: &[tsbs::TsbsQuery], reps: usize, seed: u64) -> anyhow::Result<Vec<TsbsQueryResult>> {
	anyhow::ensure!(reps > 0, "the TSBS query phase needs at least one rep");
	let store = weft::TsbsWeft::load(loaded).await?;
	let out = time_tsbs_queries(&store, reference, queries, reps, seed).await;
	drop(store);
	out
}

/// The same TSBS query phase as [`run_tsbs_queries`], answered by `TimescaleDB` at `url`.
///
/// The server is loaded in TSBS's layout and asked the SQL TSBS generates for it
/// ([`tsbs_timescale`]). The seed draws the same instances as [`run_tsbs_queries`] with that seed,
/// so the two arms answer the same questions.
///
/// # Errors
///
/// No reps, an instance that cannot be drawn, a load or query error, or a value the decoder
/// refuses ([`tsbs_timescale::TsbsTimescale::answer`]).
pub async fn run_tsbs_queries_timescale(url: &str, cpu: &tsbs::TsbsCpu, queries: &[tsbs::TsbsQuery], reps: usize, seed: u64) -> anyhow::Result<Vec<TsbsQueryResult>> {
	run_tsbs_queries_timescale_against(url, cpu, cpu, queries, reps, seed).await
}

/// [`run_tsbs_queries_timescale`] with the server loaded from `loaded` and the answers gated
/// against `reference`.
async fn run_tsbs_queries_timescale_against(url: &str, loaded: &tsbs::TsbsCpu, reference: &tsbs::TsbsCpu, queries: &[tsbs::TsbsQuery], reps: usize, seed: u64) -> anyhow::Result<Vec<TsbsQueryResult>> {
	anyhow::ensure!(reps > 0, "the TSBS query phase needs at least one rep");
	let db = tsbs_timescale::TsbsTimescale::load(url, loaded).await?;
	let out = time_tsbs_queries(&db, reference, queries, reps, seed).await;
	drop(db);
	out
}

/// The same TSBS query phase as [`run_tsbs_queries`], answered by `ClickHouse` at `server`.
///
/// The server is loaded in TSBS's layout and asked the SQL TSBS generates for it
/// ([`tsbs_clickhouse`]), on the same seeded instances as [`run_tsbs_queries`], each with its
/// window floored to the second as TSBS writes it for `ClickHouse`, and gated on that window.
///
/// # Errors
///
/// As [`run_tsbs_queries_timescale`].
pub async fn run_tsbs_queries_clickhouse(server: clickhouse::Server, cpu: &tsbs::TsbsCpu, queries: &[tsbs::TsbsQuery], reps: usize, seed: u64) -> anyhow::Result<Vec<TsbsQueryResult>> {
	run_tsbs_queries_clickhouse_against(server, cpu, cpu, queries, reps, seed).await
}

/// [`run_tsbs_queries_clickhouse`] with the server loaded from `loaded` and the answers gated
/// against `reference`.
async fn run_tsbs_queries_clickhouse_against(server: clickhouse::Server, loaded: &tsbs::TsbsCpu, reference: &tsbs::TsbsCpu, queries: &[tsbs::TsbsQuery], reps: usize, seed: u64) -> anyhow::Result<Vec<TsbsQueryResult>> {
	anyhow::ensure!(reps > 0, "the TSBS query phase needs at least one rep");
	let db = tsbs_clickhouse::TsbsClickHouse::load(server, loaded).await?;
	let out = time_tsbs_queries(&db, reference, queries, reps, seed).await;
	drop(db);
	out
}

/// The same TSBS query phase as [`run_tsbs_queries`], answered by `QuestDB` at `server`.
///
/// The server is loaded in TSBS's layout over QWP and asked the SQL TSBS generates for it
/// ([`tsbs_questdb`]), on the same seeded instances as [`run_tsbs_queries`], each with its window
/// floored to the second as TSBS writes it. Two query types are gated against the question
/// `QuestDB`'s SQL asks, not the other engines' ([`tsbs_questdb::reference`]), so their timings are
/// not comparable with the other arms'.
///
/// # Errors
///
/// As [`run_tsbs_queries_timescale`].
pub async fn run_tsbs_queries_questdb(server: questdb::Server, cpu: &tsbs::TsbsCpu, queries: &[tsbs::TsbsQuery], reps: usize, seed: u64) -> anyhow::Result<Vec<TsbsQueryResult>> {
	run_tsbs_queries_questdb_against(server, cpu, cpu, queries, reps, seed).await
}

/// [`run_tsbs_queries_questdb`] with the server loaded from `loaded` and the answers gated against
/// `reference`.
async fn run_tsbs_queries_questdb_against(server: questdb::Server, loaded: &tsbs::TsbsCpu, reference: &tsbs::TsbsCpu, queries: &[tsbs::TsbsQuery], reps: usize, seed: u64) -> anyhow::Result<Vec<TsbsQueryResult>> {
	anyhow::ensure!(reps > 0, "the TSBS query phase needs at least one rep");
	let db = tsbs_questdb::TsbsQuestDb::load(server, loaded).await?;
	let out = time_tsbs_queries(&db, reference, queries, reps, seed).await;
	drop(db);
	out
}

/// An engine answering TSBS's devops queries in the reference's shape, for the timed phase.
pub trait TsbsArm: Sync {
	/// The arm's name in the report.
	fn arm(&self) -> &'static str;

	/// The instance as this arm's TSBS generator writes it, which the reference answers too: the
	/// instance itself unless the engine's literals are coarser (`ClickHouse`'s whole seconds).
	fn asked(&self, instance: &tsbs::QueryInstance) -> tsbs::QueryInstance {
		instance.clone()
	}

	/// The reference's answer to the question this arm's TSBS SQL asks for `instance` (already
	/// [`Self::asked`]): [`tsbs::TsbsCpu::answer`]'s unless the engine's generator asks something
	/// else (`QuestDB`'s `cpu-max-all` and `groupby-orderby-limit`, [`tsbs_questdb::reference`]).
	///
	/// # Errors
	///
	/// As [`tsbs::TsbsCpu::answer`].
	fn reference(&self, cpu: &tsbs::TsbsCpu, query: tsbs::TsbsQuery, instance: &tsbs::QueryInstance) -> anyhow::Result<tsbs::TsbsAnswer> {
		cpu.answer(query, instance)
	}

	/// Answer one instance of `query`.
	fn answer(&self, query: tsbs::TsbsQuery, instance: &tsbs::QueryInstance) -> impl std::future::Future<Output = anyhow::Result<tsbs::TsbsAnswer>> + Send;
}

impl TsbsArm for weft::TsbsWeft {
	fn arm(&self) -> &'static str {
		"weftdb-store"
	}

	async fn answer(&self, query: tsbs::TsbsQuery, instance: &tsbs::QueryInstance) -> anyhow::Result<tsbs::TsbsAnswer> {
		Self::answer(self, query, instance).await
	}
}

/// Time `queries` against `store`, each over `reps` seeded instances after one untimed warm-up,
/// and gate every answer against `reference` outside the timed span.
async fn time_tsbs_queries(store: &impl TsbsArm, reference: &tsbs::TsbsCpu, queries: &[tsbs::TsbsQuery], reps: usize, seed: u64) -> anyhow::Result<Vec<TsbsQueryResult>> {
	anyhow::ensure!(reps > 0, "the TSBS query phase needs at least one rep");
	let cpu = reference;
	let mut out = Vec::with_capacity(queries.len());
	for (q, &query) in queries.iter().enumerate() {
		// One stream per query type, so adding a type does not redraw another's instances.
		let drawn = cpu.instances(query, reps + 1, seed.wrapping_add(u64::try_from(q)?.wrapping_mul(0x9E37_79B9_7F4A_7C15)))?;
		// As the arm's generator writes each instance; the reference answers that same question.
		let instances: Vec<tsbs::QueryInstance> = drawn.iter().map(|i| store.asked(i)).collect();
		let (warm, timed) = instances.split_first().ok_or_else(|| anyhow::anyhow!("no instance drawn for {}", query.name()))?;
		store.answer(query, warm).await?;
		let mut samples_ns = Vec::with_capacity(reps);
		let (mut answer_rows, mut mismatches) = (0, 0);
		for instance in timed {
			let t0 = Instant::now();
			let got = store.answer(query, instance).await?;
			samples_ns.push(span_ns(t0));
			answer_rows += got.rows();
			if got != store.reference(cpu, query, instance)? {
				mismatches += 1;
			}
		}
		let (latency, latency_ci) = latency(&samples_ns, seed);
		out.push(TsbsQueryResult { query: query.name(), arm: store.arm().into(), hosts: cpu.hosts.len(), readings: cpu.len(), reps, latency, latency_ci, samples_ns, answer_rows, mismatches, passed: mismatches == 0 });
	}
	Ok(out)
}

#[cfg(test)]
mod tests {
	use chrono::TimeZone;
	use weft_bench::RunMetadata;

	use super::*;
	use crate::weft::Arm;

	/// `hosts` hosts with seeded integer readings every minute for thirteen hours from
	/// 2016-01-01, long enough for TSBS's 12-hour windows.
	fn tsbs_cpu(hosts: usize) -> tsbs::TsbsCpu {
		let mut rng = ChaCha8Rng::seed_from_u64(341);
		let mut cpu = tsbs::TsbsCpu::default();
		for h in 0..hosts {
			let readings = (0..780_i64).map(|step| tsbs::CpuReading { ts_ns: 1_451_606_400_000_000_000 + step * 60_000_000_000, values: std::array::from_fn(|_| rng.random_range(0..100)) }).collect();
			cpu.hosts.insert(format!("host_{h}"), readings);
		}
		cpu
	}

	#[tokio::test]
	async fn the_tsbs_query_phase_times_every_query_and_passes_on_the_same_data() {
		let cpu = tsbs_cpu(9);
		let results = run_tsbs_queries(&cpu, &tsbs::TsbsQuery::ALL, 3, 7).await.expect("runs");
		assert_eq!(results.iter().map(|r| r.query.as_str()).collect::<Vec<_>>(), tsbs::TsbsQuery::ALL.map(tsbs::TsbsQuery::name));
		for r in &results {
			assert!(r.passed && r.mismatches == 0, "{}: {} mismatches", r.query, r.mismatches);
			assert_eq!((r.reps, r.samples_ns.len(), r.hosts, r.readings), (3, 3, 9, 9 * 780), "{}", r.query);
			assert!(r.answer_rows > 0, "{}: a real answer, not an empty one", r.query);
		}
		// lastpoint names every host in each of its three instances.
		assert_eq!(results.last().map(|r| r.answer_rows), Some(3 * 9));
	}

	#[tokio::test]
	async fn the_tsbs_query_gate_fails_an_answer_that_differs_from_the_reference() {
		let loaded = tsbs_cpu(9);
		let mut reference = loaded.clone();
		// Every host's every reading is one higher in the reference: every MAX, every mean and
		// every latest value differs, so every instance must count as a mismatch.
		for readings in reference.hosts.values_mut() {
			for r in readings {
				r.values[0] += 1;
			}
		}
		let queries = [tsbs::TsbsQuery::SingleGroupby { metrics: 1, hosts: 1, hours: 1 }, tsbs::TsbsQuery::CpuMaxAll { hosts: 1, hours: tsbs::MAX_ALL_HOURS }, tsbs::TsbsQuery::HighCpu { hosts: 1, hours: tsbs::HIGH_CPU_HOURS }, tsbs::TsbsQuery::GroupbyOrderbyLimit, tsbs::TsbsQuery::DoubleGroupby { metrics: 1, hours: tsbs::DOUBLE_GROUPBY_HOURS }, tsbs::TsbsQuery::Lastpoint];
		let results = run_tsbs_queries_against(&loaded, &reference, &queries, 2, 7).await.expect("runs");
		for r in &results {
			assert!(!r.passed && r.mismatches == 2, "{}: passed {} with {} mismatches", r.query, r.passed, r.mismatches);
		}
		let mut report = XbenchReport { schema_version: XBENCH_SCHEMA_VERSION, metadata: RunMetadata::capture("2026-11-23T00:00:00Z".into()), engines: vec![], seed: 7, source_commit: None, invocation: vec![], scratch_dir: None, optimized: None, cold_hook: None, results: vec![], inputs: vec![], binary_sha256: None, containers: vec![], combined_from: vec![], tsbs_queries: vec![] };
		assert!(report.all_correct());
		report.tsbs_queries = results;
		assert!(!report.all_correct(), "a failed TSBS query fails the run");
	}

	/// Every TSBS query answered by `TimescaleDB` with TSBS's own SQL, when `WEFT_XBENCH_TIMESCALE`
	/// holds a connection string; without it this passes. The same data passes every instance, and
	/// data one higher in the reference fails every instance.
	#[tokio::test(flavor = "multi_thread")]
	async fn timescale_answers_every_tsbs_query_as_the_reference_when_a_server_is_given() {
		let Ok(url) = std::env::var("WEFT_XBENCH_TIMESCALE") else { return };
		let cpu = tsbs_cpu(9);
		let results = run_tsbs_queries_timescale(&url, &cpu, &tsbs::TsbsQuery::ALL, 3, 7).await.expect("runs");
		assert_eq!(results.iter().map(|r| r.query.as_str()).collect::<Vec<_>>(), tsbs::TsbsQuery::ALL.map(tsbs::TsbsQuery::name));
		for r in &results {
			assert_eq!(r.arm, "timescaledb");
			assert!(r.passed && r.mismatches == 0, "{}: {} mismatches", r.query, r.mismatches);
			assert_eq!((r.reps, r.samples_ns.len(), r.hosts, r.readings), (3, 3, 9, 9 * 780), "{}", r.query);
			assert!(r.answer_rows > 0, "{}: a real answer, not an empty one", r.query);
		}
		// The WeftDB arm answers the same instances with the same seed: the same row counts.
		let weft = run_tsbs_queries(&cpu, &tsbs::TsbsQuery::ALL, 3, 7).await.expect("runs");
		assert_eq!(results.iter().map(|r| r.answer_rows).collect::<Vec<_>>(), weft.iter().map(|r| r.answer_rows).collect::<Vec<_>>());
		let mut reference = cpu.clone();
		for readings in reference.hosts.values_mut() {
			for r in readings {
				r.values[0] += 1;
			}
		}
		let queries = [tsbs::TsbsQuery::SingleGroupby { metrics: 1, hosts: 1, hours: 1 }, tsbs::TsbsQuery::CpuMaxAll { hosts: 1, hours: tsbs::MAX_ALL_HOURS }, tsbs::TsbsQuery::HighCpu { hosts: 1, hours: tsbs::HIGH_CPU_HOURS }, tsbs::TsbsQuery::GroupbyOrderbyLimit, tsbs::TsbsQuery::DoubleGroupby { metrics: 1, hours: tsbs::DOUBLE_GROUPBY_HOURS }, tsbs::TsbsQuery::Lastpoint];
		let results = run_tsbs_queries_timescale_against(&url, &cpu, &reference, &queries, 2, 7).await.expect("runs");
		for r in &results {
			assert!(!r.passed && r.mismatches == 2, "{}: passed {} with {} mismatches", r.query, r.passed, r.mismatches);
		}
	}

	/// Every TSBS query answered by `QuestDB` with TSBS's own SQL, when `WEFT_XBENCH_QUESTDB` names a
	/// server (`host:port`); without it this passes. The readings are shifted half a minute off the
	/// minute, as in the `ClickHouse` test, so the floored window matters. Data one higher in the
	/// reference fails every instance; a reference that asks the other engines' question for
	/// `groupby-orderby-limit` (the latest five minutes) fails it too, as does one that keeps
	/// `cpu-max-all`'s bucket starts.
	#[tokio::test(flavor = "multi_thread")]
	async fn questdb_answers_every_tsbs_query_as_the_reference_when_a_server_is_given() {
		let Ok(addr) = std::env::var("WEFT_XBENCH_QUESTDB") else { return };
		let mut cpu = tsbs_cpu(9);
		for readings in cpu.hosts.values_mut() {
			for r in readings {
				r.ts_ns += 30_000_000_000;
			}
		}
		let results = run_tsbs_queries_questdb(questdb::Server::new(&addr), &cpu, &tsbs::TsbsQuery::ALL, 3, 7).await.expect("runs");
		assert_eq!(results.iter().map(|r| r.query.as_str()).collect::<Vec<_>>(), tsbs::TsbsQuery::ALL.map(tsbs::TsbsQuery::name));
		for r in &results {
			assert_eq!(r.arm, "questdb");
			assert!(r.passed && r.mismatches == 0, "{}: {} mismatches", r.query, r.mismatches);
			assert_eq!((r.reps, r.samples_ns.len(), r.hosts, r.readings), (3, 3, 9, 9 * 780), "{}", r.query);
			assert!(r.answer_rows > 0, "{}: a real answer, not an empty one", r.query);
		}
		let mut reference = cpu.clone();
		for readings in reference.hosts.values_mut() {
			for r in readings {
				r.values[0] += 1;
			}
		}
		let queries = [tsbs::TsbsQuery::SingleGroupby { metrics: 1, hosts: 1, hours: 1 }, tsbs::TsbsQuery::CpuMaxAll { hosts: 1, hours: tsbs::MAX_ALL_HOURS }, tsbs::TsbsQuery::HighCpu { hosts: 1, hours: tsbs::HIGH_CPU_HOURS }, tsbs::TsbsQuery::GroupbyOrderbyLimit, tsbs::TsbsQuery::DoubleGroupby { metrics: 1, hours: tsbs::DOUBLE_GROUPBY_HOURS }, tsbs::TsbsQuery::Lastpoint];
		let results = run_tsbs_queries_questdb_against(questdb::Server::new(&addr), &cpu, &reference, &queries, 2, 7).await.expect("runs");
		for r in &results {
			assert!(!r.passed && r.mismatches == 2, "{}: passed {} with {} mismatches", r.query, r.passed, r.mismatches);
		}
		let db = tsbs_questdb::TsbsQuestDb::load(questdb::Server::new(&addr), &cpu).await.expect("loads");
		// `groupby-orderby-limit` as TSBS writes it for `QuestDB` is the earliest five minutes,
		// oldest first: not the latest five the other engines' SQL asks.
		let query = tsbs::TsbsQuery::GroupbyOrderbyLimit;
		let instance = db.asked(&cpu.instances(query, 1, 7).expect("draws")[0]);
		let got = db.answer(query, &instance).await.expect("answers");
		assert_eq!(got, TsbsArm::reference(&db, &cpu, query, &instance).expect("reference"));
		assert_ne!(got, cpu.answer(query, &instance).expect("reference"), "not the latest five");
		// `cpu-max-all` answers hours of the day, so the reference's own bucket starts do not match.
		let query = tsbs::TsbsQuery::CpuMaxAll { hosts: 1, hours: tsbs::MAX_ALL_HOURS };
		let instance = db.asked(&cpu.instances(query, 1, 7).expect("draws")[0]);
		let got = db.answer(query, &instance).await.expect("answers");
		assert_eq!(got, TsbsArm::reference(&db, &cpu, query, &instance).expect("reference"));
		assert_ne!(got, cpu.answer(query, &instance).expect("reference"), "hours of the day, not bucket starts");
		let table = db.table().to_string();
		drop(db);
		let server = questdb::Server::new(&addr);
		assert!(server.exec(&format!("SELECT count() FROM {table}")).is_err(), "the table is dropped with the load");
	}

	/// Every TSBS query answered by `ClickHouse` with TSBS's own SQL, when `WEFT_XBENCH_CLICKHOUSE`
	/// names a server; without it this passes. The readings are shifted half a minute off the minute
	/// so that a window floored to the second can differ from the instance's own: the gate must
	/// still pass, because the reference answers the floored window. Data one higher in the
	/// reference fails every instance.
	#[tokio::test(flavor = "multi_thread")]
	async fn clickhouse_answers_every_tsbs_query_as_the_reference_when_a_server_is_given() {
		let Ok(url) = std::env::var("WEFT_XBENCH_CLICKHOUSE") else { return };
		let mut cpu = tsbs_cpu(9);
		for readings in cpu.hosts.values_mut() {
			for r in readings {
				r.ts_ns += 30_000_000_000;
			}
		}
		let results = run_tsbs_queries_clickhouse(clickhouse::Server::new(&url), &cpu, &tsbs::TsbsQuery::ALL, 3, 7).await.expect("runs");
		assert_eq!(results.iter().map(|r| r.query.as_str()).collect::<Vec<_>>(), tsbs::TsbsQuery::ALL.map(tsbs::TsbsQuery::name));
		for r in &results {
			assert_eq!(r.arm, "clickhouse");
			assert!(r.passed && r.mismatches == 0, "{}: {} mismatches", r.query, r.mismatches);
			assert_eq!((r.reps, r.samples_ns.len(), r.hosts, r.readings), (3, 3, 9, 9 * 780), "{}", r.query);
			assert!(r.answer_rows > 0, "{}: a real answer, not an empty one", r.query);
		}
		let mut reference = cpu.clone();
		for readings in reference.hosts.values_mut() {
			for r in readings {
				r.values[0] += 1;
			}
		}
		let queries = [tsbs::TsbsQuery::SingleGroupby { metrics: 1, hosts: 1, hours: 1 }, tsbs::TsbsQuery::CpuMaxAll { hosts: 1, hours: tsbs::MAX_ALL_HOURS }, tsbs::TsbsQuery::HighCpu { hosts: 1, hours: tsbs::HIGH_CPU_HOURS }, tsbs::TsbsQuery::GroupbyOrderbyLimit, tsbs::TsbsQuery::DoubleGroupby { metrics: 1, hours: tsbs::DOUBLE_GROUPBY_HOURS }, tsbs::TsbsQuery::Lastpoint];
		let results = run_tsbs_queries_clickhouse_against(clickhouse::Server::new(&url), &cpu, &reference, &queries, 2, 7).await.expect("runs");
		for r in &results {
			assert!(!r.passed && r.mismatches == 2, "{}: passed {} with {} mismatches", r.query, r.passed, r.mismatches);
		}
		// Without the legacy setting, TSBS's `ANY INNER JOIN` keeps one row per host: wrong.
		let db = tsbs_clickhouse::TsbsClickHouse::load(clickhouse::Server::new(&url), &cpu).await.expect("loads").with_default_any_join();
		let query = tsbs::TsbsQuery::DoubleGroupby { metrics: 1, hours: tsbs::DOUBLE_GROUPBY_HOURS };
		let instance = db.asked(&cpu.instances(query, 1, 7).expect("draws")[0]);
		let (got, want) = (db.answer(query, &instance).await.expect("answers"), cpu.answer(query, &instance).expect("reference"));
		assert_eq!(got.rows(), 9, "one row per host under the default ANY INNER JOIN");
		assert!(want.rows() > 9 * 12, "the question has every hour of every host: {}", want.rows());
		drop(db);
		// A window starting half a second after a reading: `ClickHouse` is asked from that reading's
		// whole second, so its answer includes the reading, as the floored window's reference does
		// and the instance's own does not.
		let db = tsbs_clickhouse::TsbsClickHouse::load(clickhouse::Server::new(&url), &cpu).await.expect("loads");
		// The first `high-cpu` reading of host_0, so the edge decides whether it is in the answer.
		let at = cpu.hosts["host_0"].iter().find(|r| r.values[0] > tsbs::HIGH_CPU_ABOVE).expect("a seeded reading above 90").ts_ns;
		let raw = tsbs::QueryInstance { hosts: vec!["host_0".into()], start_ns: at + 500_000_000, end_ns: at + 3_600_000_000_000 };
		let query = tsbs::TsbsQuery::HighCpu { hosts: 1, hours: tsbs::HIGH_CPU_HOURS };
		let got = db.answer(query, &raw).await.expect("answers");
		assert_eq!(got, cpu.answer(query, &db.asked(&raw)).expect("reference"));
		let tsbs::TsbsAnswer::Readings(rows) = &got else { panic!("high-cpu answers readings") };
		assert!(rows.iter().any(|(_, r)| r.ts_ns == at), "the reading at the floored start is answered");
		assert_ne!(got, cpu.answer(query, &raw).expect("reference"), "the instance's own window excludes the reading");
	}

	#[tokio::test]
	async fn cpu_max_all_32_24_is_timed_and_gated_over_32_hosts() {
		// 33 hosts, a reading every ten minutes for 26 hours: enough for its 24-hour window.
		let mut rng = ChaCha8Rng::seed_from_u64(32);
		let mut loaded = tsbs::TsbsCpu::default();
		for h in 0..33 {
			let readings = (0..156_i64).map(|step| tsbs::CpuReading { ts_ns: 1_451_606_400_000_000_000 + step * 600_000_000_000, values: std::array::from_fn(|_| rng.random_range(0..100)) }).collect();
			loaded.hosts.insert(format!("host_{h}"), readings);
		}
		let (queries, skipped) = loaded.queries();
		assert!(skipped.is_empty(), "{skipped:?}");
		let q = tsbs::TsbsQuery::IF_ANSWERABLE[0];
		assert_eq!(queries.last(), Some(&q));
		let results = run_tsbs_queries(&loaded, &[q], 2, 7).await.expect("runs");
		assert_eq!(results.len(), 1);
		let r = &results[0];
		assert_eq!(r.query, "cpu-max-all-32-24");
		assert!(r.passed && r.mismatches == 0, "{} mismatches", r.mismatches);
		// A 24-hour window starting inside an hour touches 25 hourly buckets; the first is empty
		// when the window starts after that hour's last ten-minute reading.
		assert_eq!(r.hosts, 33);
		assert!((2 * 24..=2 * 25).contains(&r.answer_rows), "{} rows", r.answer_rows);
		// Every reading's last field one higher in the reference: every hour's MAX differs, so both
		// instances must fail the gate.
		let mut reference = loaded.clone();
		for readings in reference.hosts.values_mut() {
			for r in readings {
				r.values[9] += 1;
			}
		}
		let results = run_tsbs_queries_against(&loaded, &reference, &[q], 2, 7).await.expect("runs");
		assert!(!results[0].passed && results[0].mismatches == 2, "{:?}", (results[0].passed, results[0].mismatches));
	}

	#[test]
	fn a_container_is_described_with_its_secrets_redacted() {
		let json = serde_json::json!([{ "Image": "sha256:abc", "Config": { "Image": "timescale/timescaledb:2.17.2-pg16", "Entrypoint": ["docker-entrypoint.sh"], "Cmd": ["postgres", "-c", "timescaledb.telemetry_level=off"], "Env": ["POSTGRES_PASSWORD=hunter2", "POSTGRES_DB=xbench", "API_TOKEN=t"] } }]);
		let c = Container::from_inspect("timescaledb", "xbench-ts", &json).expect("describes");
		assert_eq!((c.image.as_str(), c.image_id.as_str()), ("timescale/timescaledb:2.17.2-pg16", "sha256:abc"));
		assert_eq!(c.command, ["docker-entrypoint.sh", "postgres", "-c", "timescaledb.telemetry_level=off"]);
		assert_eq!(c.env, ["POSTGRES_PASSWORD=<redacted>", "POSTGRES_DB=xbench", "API_TOKEN=<redacted>"]);
		assert!(Container::from_inspect("x", "y", &serde_json::json!([])).is_err());
	}

	#[test]
	fn the_client_line_is_the_reference_line() {
		// Knots at 10, 20 (twice, the last wins) and 40; the grid runs past both ends.
		let line = client_linear(&[10, 20, 20, 40], &[1.0, 9.0, 3.0, 7.0], 0, 10, 6);
		assert_eq!(line, [-1.0, 1.0, 3.0, 5.0, 7.0, 9.0]);
		assert_eq!(client_linear(&[5], &[2.0], 0, 1, 2), [2.0, 2.0]);
	}

	#[test]
	fn a_native_fill_is_placed_on_the_grid_and_judged_by_its_shape() {
		let grid = place(&[(10, 1.0), (20, f64::NAN), (25, 9.0), (30, 3.0), (90, 4.0)], 10, 10, 4);
		assert_eq!(grid.iter().map(|v| if v.is_nan() { None } else { Some(*v) }).collect::<Vec<_>>(), [Some(1.0), None, Some(3.0), None]);
		let gate = Correctness::check_shape(&grid, &[1.0, 2.0, 2.5, 4.0], 4);
		assert!(gate.passed);
		assert_eq!((gate.unfilled_points, gate.max_abs_diff_vs_reference), (2, 0.5));
		assert!(!Correctness::check_shape(&[f64::NAN; 4], &[1.0; 4], 4).passed, "a fill that filled nothing fails");
	}

	#[test]
	fn digests_hold_an_answer_not_its_last_bits() {
		let a = grid_digest(&[1.0, 2.5, 3.25]);
		assert_eq!(a, grid_digest(&[1.0, 2.5, 3.25 + 1e-15]), "below twelve digits is rounding");
		assert_ne!(a, grid_digest(&[1.0, 2.5, 3.2501]));
		let row = |avg: f64| BucketRow { start_ns: 0, count: 3, min: 1.0, max: 2.0, avg };
		assert_eq!(bucket_digest(&[row(1.5)]), bucket_digest(&[row(1.5 + 1e-15)]));
		assert_ne!(bucket_digest(&[row(1.5)]), bucket_digest(&[BucketRow { count: 4, ..row(1.5) }]));
		let gate = Correctness::check(&[1.0, 2.0], &[1.0, 2.0], 2);
		assert_eq!(gate.answer_sha256.as_deref(), Some(grid_digest(&[1.0, 2.0]).as_str()));
	}

	fn ts(secs: i64) -> DateTime<Utc> {
		Utc.timestamp_opt(secs, 0).single().expect("valid instant")
	}

	/// A hand-made dataset whose grid starts before the first knot and ends after the last, so
	/// both extrapolation edges and exact knot hits are exercised.
	fn edge_dataset() -> Dataset {
		let points = [(10, "1.5"), (13, "2.25"), (14, "-0.75"), (20, "4.125"), (27, "3"), (31, "0.5")].iter().map(|&(t, v)| Point::new(ts(t), v.parse().expect("decimal"))).collect();
		Dataset { name: "edge".into(), kind: DatasetKind::Mcar, scale: ScalePreset::Tiny, points, start: ts(5), end: ts(36), resolution: Resolution::Seconds, truth: None, missingness_fraction: 0.0, bucket: Resolution::Minutes }
	}

	async fn values_of<A: Arm>(arm: &mut A, ds: &Dataset) -> Vec<f64> {
		arm.load(ds).await.expect("loads");
		arm.interpolate(ds, ds.points.clone()).await.expect("interpolates").to_f64()
	}

	#[tokio::test]
	async fn every_arm_matches_the_reference_including_both_extrapolation_edges() {
		let ds = edge_dataset();
		let reference = reference(&ds).await.expect("reference").grid;
		assert_eq!(reference.len(), ds.grid_len());
		for (name, values) in [("stored", values_of(&mut weft::WeftStore::stored(), &ds).await), ("stored-f64", values_of(&mut weft::WeftStore::stored_f64(), &ds).await), ("stored-bulk", values_of(&mut weft::WeftStore::stored_bulk(), &ds).await), ("duckdb", values_of(&mut duck::Duck::double(), &ds).await), ("duckdb-decimal", values_of(&mut duck::Duck::decimal(), &ds).await)] {
			let gate = Correctness::check(&values, &reference, ds.grid_len());
			assert!(gate.passed, "{name}: {gate:?}\n got {values:?}\nwant {reference:?}");
		}
		// The first grid instant (5) lies before the first knot (10): the first segment's line
		// extended, 1.5 + (2.25 - 1.5) * (5 - 10) / 3 = 0.25.
		assert!((reference[0] - 0.25).abs() < 1e-12, "{}", reference[0]);
	}

	#[tokio::test]
	async fn duckdb_keeps_the_last_of_duplicate_instants_as_splimes_does() {
		let mut ds = edge_dataset();
		ds.points.insert(3, Point::new(ts(14), "9".parse().expect("decimal")));
		let reference = reference(&ds).await.expect("reference").grid;
		let values = values_of(&mut duck::Duck::double(), &ds).await;
		assert!(Correctness::check(&values, &reference, ds.grid_len()).passed, "got {values:?}\nwant {reference:?}");
	}

	/// The `ClickHouse` arms against a live server, when `WEFT_XBENCH_CLICKHOUSE` names one
	/// (`http://127.0.0.1:8123`); without it there is nothing to test against and this passes.
	#[tokio::test]
	async fn clickhouse_matches_the_reference_on_edges_and_duplicates_when_a_server_is_given() {
		let Ok(url) = std::env::var("WEFT_XBENCH_CLICKHOUSE") else { return };
		let server = clickhouse::Server::new(&url);
		let mut ds = edge_dataset();
		ds.points.insert(3, Point::new(ts(14), "9".parse().expect("decimal")));
		let reference = reference(&ds).await.expect("reference");
		for mut arm in [clickhouse::ClickHouse::double(server.clone()), clickhouse::ClickHouse::decimal(server.clone())] {
			let name = arm.info().arm;
			let values = values_of(&mut arm, &ds).await;
			let gate = Correctness::check(&values, &reference.grid, ds.grid_len());
			assert!(gate.passed, "{name}: {gate:?}\n got {values:?}\nwant {:?}", reference.grid);
			assert!(arm.storage_bytes().is_some_and(|b| b > 0), "{name}: bytes on disk");
			let buckets = arm.downsample(&ds, ds.points.clone()).await.expect("downsamples");
			assert!(Correctness::check_buckets(&buckets, &reference.buckets).passed, "{name}: got {buckets:?}\nwant {:?}", reference.buckets);
		}
	}

	/// The `TimescaleDB` arms against a live server, when `WEFT_XBENCH_TIMESCALE` holds a connection
	/// string (`postgresql://postgres:…@127.0.0.1:5432/xbench`); without it this passes.
	#[tokio::test(flavor = "multi_thread")]
	async fn timescale_matches_the_reference_on_edges_and_duplicates_when_a_server_is_given() {
		let Ok(url) = std::env::var("WEFT_XBENCH_TIMESCALE") else { return };
		let mut ds = edge_dataset();
		ds.points.insert(3, Point::new(ts(14), "9".parse().expect("decimal")));
		let reference = reference(&ds).await.expect("reference");
		for mut arm in [timescale::Timescale::double(&url), timescale::Timescale::numeric(&url)] {
			let name = arm.info().arm;
			let values = values_of(&mut arm, &ds).await;
			let gate = Correctness::check(&values, &reference.grid, ds.grid_len());
			assert!(gate.passed, "{name}: {gate:?}\n got {values:?}\nwant {:?}", reference.grid);
			assert!(arm.storage_bytes().is_some_and(|b| b > 0), "{name}: bytes on disk");
			let buckets = arm.downsample(&ds, ds.points.clone()).await.expect("downsamples");
			assert!(Correctness::check_buckets(&buckets, &reference.buckets).passed, "{name}: got {buckets:?}\nwant {:?}", reference.buckets);
		}
	}

	/// The `QuestDB` arms against a live server, when `WEFT_XBENCH_QUESTDB` names one
	/// (`127.0.0.1:9000`); without it this passes.
	#[tokio::test(flavor = "multi_thread")]
	async fn questdb_matches_the_reference_on_edges_and_duplicates_when_a_server_is_given() {
		let Ok(addr) = std::env::var("WEFT_XBENCH_QUESTDB") else { return };
		let server = questdb::Server::new(&addr);
		let mut ds = edge_dataset();
		ds.points.insert(3, Point::new(ts(14), "9".parse().expect("decimal")));
		let reference = reference(&ds).await.expect("reference");
		for mut arm in [questdb::QuestDb::double(server.clone()), questdb::QuestDb::decimal(server.clone())] {
			let name = arm.info().arm;
			let values = values_of(&mut arm, &ds).await;
			let gate = Correctness::check(&values, &reference.grid, ds.grid_len());
			assert!(gate.passed, "{name}: {gate:?}\n got {values:?}\nwant {:?}", reference.grid);
			assert!(arm.storage_bytes().is_some_and(|b| b > 0), "{name}: bytes on disk");
			let buckets = arm.downsample(&ds, ds.points.clone()).await.expect("downsamples");
			assert!(Correctness::check_buckets(&buckets, &reference.buckets).passed, "{name}: got {buckets:?}\nwant {:?}", reference.buckets);
		}
	}

	/// The `InfluxDB` 3 arm against a live server, when `WEFT_XBENCH_INFLUXDB3` names one
	/// (`http://127.0.0.1:8181`); without it this passes. A series and an instant are `InfluxDB`'s
	/// key, so the duplicate instant is checked for interpolation (the last value wins, as in
	/// splimes) and the buckets on the dataset without it, where every row counts once anyway.
	#[tokio::test(flavor = "multi_thread")]
	async fn influxdb3_matches_the_reference_on_edges_and_duplicates_when_a_server_is_given() {
		let Ok(url) = std::env::var("WEFT_XBENCH_INFLUXDB3") else { return };
		let mut arm = influxdb3::Influx::double(influxdb3::Server::new(&url));
		let plain = edge_dataset();
		let mut dup = edge_dataset();
		dup.points.insert(3, Point::new(ts(14), "9".parse().expect("decimal")));
		let reference = reference(&dup).await.expect("reference");
		let values = values_of(&mut arm, &dup).await;
		let gate = Correctness::check(&values, &reference.grid, dup.grid_len());
		assert!(gate.passed, "{gate:?}\n got {values:?}\nwant {:?}", reference.grid);
		let reference = reference_of(&plain).await;
		arm.load(&plain).await.expect("loads");
		let buckets = arm.downsample(&plain, plain.points.clone()).await.expect("downsamples");
		assert!(Correctness::check_buckets(&buckets, &reference.buckets).passed, "got {buckets:?}\nwant {:?}", reference.buckets);
		assert!(arm.storage_bytes().is_none(), "the WAL's bytes are not reported as storage");
	}

	/// The `IoTDB` arm against a live server, when `WEFT_XBENCH_IOTDB` names its REST service
	/// (`http://127.0.0.1:18080`); without it this passes. A device and an instant are `IoTDB`'s key,
	/// so the duplicate instant is checked for interpolation (the last value wins, as in splimes) and
	/// the buckets on the dataset without it, where every row counts once anyway.
	#[tokio::test(flavor = "multi_thread")]
	async fn iotdb_matches_the_reference_on_edges_and_duplicates_when_a_server_is_given() {
		let Ok(url) = std::env::var("WEFT_XBENCH_IOTDB") else { return };
		let mut arm = iotdb::IoTdb::double(iotdb::Server::new(&url));
		let plain = edge_dataset();
		let mut dup = edge_dataset();
		dup.points.insert(3, Point::new(ts(14), "9".parse().expect("decimal")));
		let reference = reference(&dup).await.expect("reference");
		let values = values_of(&mut arm, &dup).await;
		let gate = Correctness::check(&values, &reference.grid, dup.grid_len());
		assert!(gate.passed, "{gate:?}\n got {values:?}\nwant {:?}", reference.grid);
		let reference = reference_of(&plain).await;
		arm.load(&plain).await.expect("loads");
		let buckets = arm.downsample(&plain, plain.points.clone()).await.expect("downsamples");
		assert!(Correctness::check_buckets(&buckets, &reference.buckets).passed, "got {buckets:?}\nwant {:?}", reference.buckets);
		assert!(arm.storage_bytes().is_some_and(|b| b > 0), "the flushed TsFiles are reported as storage");
	}

	/// An arm whose teardown is slow and whose load is instant: the in-memory reference with a
	/// load phase, so its answers pass the gates.
	struct SlowTeardown;

	impl Arm for SlowTeardown {
		fn info(&self) -> ArmInfo {
			ArmInfo { arm: "slow-teardown".into(), ..weft::WeftMemory.info() }
		}

		fn unload(&mut self) {
			std::thread::sleep(std::time::Duration::from_millis(200));
		}

		fn reopen(&mut self) -> impl std::future::Future<Output = anyhow::Result<()>> {
			std::future::ready(Ok(()))
		}

		fn load(&mut self, _ds: &Dataset) -> impl std::future::Future<Output = anyhow::Result<()>> {
			std::future::ready(Ok(()))
		}

		async fn interpolate(&mut self, ds: &Dataset, knots: Vec<splimes::Point>) -> anyhow::Result<Output> {
			weft::WeftMemory.interpolate(ds, knots).await
		}

		async fn downsample(&mut self, ds: &Dataset, knots: Vec<splimes::Point>) -> anyhow::Result<Vec<BucketRow>> {
			weft::WeftMemory.downsample(ds, knots).await
		}
	}

	#[tokio::test]
	async fn a_load_is_timed_without_the_previous_loads_teardown() {
		let ds = edge_dataset();
		let reference = reference_of(&ds).await;
		let results = measure(&mut SlowTeardown, &ds, &reference, &Protocol { load_reps: 3, reps: 1, seed: DEFAULT_SEED, cold: None }).await.expect("measures");
		let load = results.iter().find(|r| r.phase == Phase::Load).expect("a load row");
		assert!(load.latency.max_ns < 100_000_000, "a 200 ms teardown leaked into the load clock: {:?}", load.latency);
	}

	/// The reference with a load phase that counts its reopens.
	#[derive(Default)]
	struct Reopens(usize);

	impl Arm for Reopens {
		fn info(&self) -> ArmInfo {
			ArmInfo { arm: "probe-arm".into(), ..weft::WeftMemory.info() }
		}

		fn unload(&mut self) {}

		fn load(&mut self, _ds: &Dataset) -> impl std::future::Future<Output = anyhow::Result<()>> {
			std::future::ready(Ok(()))
		}

		fn reopen(&mut self) -> impl std::future::Future<Output = anyhow::Result<()>> {
			self.0 += 1;
			std::future::ready(Ok(()))
		}

		async fn interpolate(&mut self, ds: &Dataset, knots: Vec<splimes::Point>) -> anyhow::Result<Output> {
			weft::WeftMemory.interpolate(ds, knots).await
		}

		async fn downsample(&mut self, ds: &Dataset, knots: Vec<splimes::Point>) -> anyhow::Result<Vec<BucketRow>> {
			weft::WeftMemory.downsample(ds, knots).await
		}
	}

	#[tokio::test]
	async fn cold_reps_restart_and_drop_caches_before_each_rep_and_are_gated() {
		let ds = edge_dataset();
		let reference = reference_of(&ds).await;
		let log = std::env::temp_dir().join(format!("weft-xbench-cold-hook-{}.log", std::process::id()));
		let _ = std::fs::remove_file(&log);
		let protocol = Protocol { load_reps: 1, reps: 1, seed: DEFAULT_SEED, cold: Some(Cold { hook: format!("echo >>{} ", log.display()), reps: 2 }) };
		let mut arm = Reopens::default();
		let results = measure(&mut arm, &ds, &reference, &protocol).await.expect("measures");
		let rows: Vec<(Phase, Warmth, usize, bool)> = results.iter().map(|r| (r.phase, r.warmth, r.reps, r.correctness.as_ref().is_none_or(|c| c.passed))).collect();
		assert_eq!(rows, [(Phase::Load, Warmth::Warm, 1, true), (Phase::Interpolate, Warmth::Warm, 1, true), (Phase::Downsample, Warmth::Warm, 1, true), (Phase::Interpolate, Warmth::OsCold, 2, true), (Phase::Downsample, Warmth::OsCold, 2, true), (Phase::Interpolate, Warmth::Restarted, 2, true), (Phase::Downsample, Warmth::Restarted, 2, true)]);
		assert_eq!(arm.0, 4, "one reopen per post-restart rep");
		let calls = std::fs::read_to_string(&log).expect("the hook ran");
		let _ = std::fs::remove_file(&log);
		let os = "drop-caches probe\n".repeat(4);
		let restarted = "restart probe\ndrop-caches probe\n".repeat(4);
		assert_eq!(calls, format!("{os}{restarted}"), "the engine key is the arm name's first word");
	}

	#[tokio::test]
	async fn a_failing_cold_hook_stops_the_run_and_an_unloaded_arm_stays_warm() {
		let ds = edge_dataset();
		let reference = reference_of(&ds).await;
		let failing = Protocol { load_reps: 1, reps: 1, seed: DEFAULT_SEED, cold: Some(Cold { hook: "false".into(), reps: 1 }) };
		assert!(measure(&mut Reopens::default(), &ds, &reference, &failing).await.is_err());
		let results = measure(&mut weft::WeftMemory, &ds, &reference, &failing).await.expect("the in-memory arm has nothing to chill");
		assert!(results.iter().all(|r| r.warmth == Warmth::Warm));
	}

	async fn reference_of(ds: &Dataset) -> Reference {
		reference(ds).await.expect("reference")
	}

	#[test]
	fn block_removal_takes_contiguous_runs_near_the_target_share() {
		let ds = Dataset::synthetic(DatasetKind::Block, ScalePreset::Tiny, DEFAULT_SEED).expect("builds");
		assert!((0.18..=0.25).contains(&ds.missingness_fraction), "{}", ds.missingness_fraction);
		let mcar = Dataset::synthetic(DatasetKind::Mcar, ScalePreset::Tiny, DEFAULT_SEED).expect("builds");
		// Block gaps are long; MCAR gaps are mostly single samples, so the largest block gap is
		// several times the largest MCAR gap.
		let widest = |ds: &Dataset| ds.points.windows(2).map(|w| (w[1].timestamp - w[0].timestamp).num_milliseconds()).max().unwrap_or(0);
		assert!(widest(&ds) > 3 * widest(&mcar), "block {} vs mcar {}", widest(&ds), widest(&mcar));
		assert_eq!(ds.truth.as_ref().map(Vec::len), Some(ds.grid_len()));
	}

	#[test]
	fn a_shifted_missing_or_wrong_bucket_fails_the_gate() {
		let row = |start_ns, count, avg| BucketRow { start_ns, count, min: 0.0, max: 2.0, avg };
		let reference = [row(0, 3, 1.0), row(60, 2, 1.5)];
		assert!(Correctness::check_buckets(&reference, &reference).passed);
		assert!(!Correctness::check_buckets(&[row(0, 3, 1.0), row(120, 2, 1.5)], &reference).passed, "shifted");
		assert!(!Correctness::check_buckets(&[row(0, 3, 1.0), row(60, 1, 1.5)], &reference).passed, "count differs");
		assert!(!Correctness::check_buckets(&[row(0, 3, 1.0)], &reference).passed, "missing");
		assert!(!Correctness::check_buckets(&[row(0, 3, 1.0), row(60, 2, 1.6)], &reference).passed, "wrong avg");
	}

	#[test]
	fn a_wrong_or_short_grid_fails_the_gate() {
		let reference = [1.0, 2.0, 3.0];
		assert!(Correctness::check(&[1.0, 2.0, 3.0], &reference, 3).passed);
		assert!(!Correctness::check(&[1.0, 2.0, 3.1], &reference, 3).passed);
		assert!(!Correctness::check(&[1.0, 2.0], &reference, 3).passed);
		assert!(!Correctness::check(&[1.0, f64::NAN, 3.0], &reference, 3).passed);
	}

	#[tokio::test]
	async fn the_in_process_arms_reopen_their_files_and_still_pass_cold() {
		let datasets = [Dataset::synthetic(DatasetKind::Mcar, ScalePreset::Tiny, DEFAULT_SEED).expect("builds")];
		// A hook that does nothing: what is tested is that a reopened store or database file
		// answers as the loaded one did.
		let protocol = Protocol { load_reps: 1, reps: 1, seed: DEFAULT_SEED, cold: Some(Cold { hook: "true".into(), reps: 2 }) };
		let report = run(&datasets, &Servers::default(), &protocol, RunMetadata::capture("test".into()), None, vec![]).await.expect("runs");
		// The 17 warm rows, and the 10 read rows of the six storing arms again OS-cold and restarted.
		assert_eq!(report.results.len(), 17 + 2 * 10);
		assert_eq!(report.results.iter().filter(|r| r.warmth == Warmth::Restarted && r.arm.arm.starts_with("weftdb-memory")).count(), 0);
		assert_eq!(report.cold_hook.as_deref(), Some("true"));
		assert!(report.all_correct(), "{:#?}", report.results.iter().filter(|r| !r.correctness.as_ref().is_none_or(|c| c.passed)).collect::<Vec<_>>());
	}

	#[tokio::test]
	async fn a_tiny_run_reports_both_phases_for_storing_arms_and_passes() {
		let datasets = [Dataset::synthetic(DatasetKind::Mcar, ScalePreset::Tiny, DEFAULT_SEED).expect("builds")];
		let report = run(&datasets, &Servers::default(), &Protocol { load_reps: 1, reps: 2, seed: DEFAULT_SEED, cold: None }, RunMetadata::capture("test".into()), None, vec![]).await.expect("runs");
		// memory: interpolate + downsample; stored, stored-bulk, duckdb-double, duckdb-decimal:
		// load + interpolate + downsample; stored-f64: load + interpolate; duckdb-client: interpolate
		// only (its load is duckdb-double's).
		assert_eq!(report.results.len(), 17);
		assert!(report.results.iter().any(|r| r.arm.arm == "duckdb-client" && r.arm.class == Some(ArmClass::ClientSide) && r.correctness.as_ref().is_some_and(|c| c.passed)));
		assert!(report.results.iter().filter(|r| r.phase == Phase::Load).all(|r| r.storage_bytes.is_some_and(|b| b > 0)), "every load reports its bytes on disk");
		assert!(report.all_correct(), "{:#?}", report.results.iter().filter_map(|r| r.correctness.as_ref()).collect::<Vec<_>>());
		assert!(report.results.iter().filter(|r| r.phase == Phase::Interpolate).all(|r| r.accuracy.is_some()));
		assert!(report.engines.iter().any(|e| e.engine == "duckdb" && !e.version.is_empty()));
		// The weftdb engine row names the weftdb crate these arms link, read from its own
		// manifest, not `weft-bench`'s version (the two diverged at weftdb 0.4).
		let weftdb_manifest = include_str!("../../weftdb/Cargo.toml");
		let weftdb_version = weftdb_manifest.lines().find_map(|l| l.strip_prefix("version = \"")?.strip_suffix('"')).expect("weftdb/Cargo.toml has a version line");
		let reported = report.engines.iter().find(|e| e.engine == "weftdb").map(|e| e.version.as_str());
		assert!(reported == Some(weftdb_version), "weftdb engine version {reported:?}, its manifest says {weftdb_version}");
	}

	#[test]
	fn a_tsbs_dataset_is_the_synthetic_grid_over_ten_second_knots() {
		use std::fmt::Write as _;
		let mut lp = String::new();
		for i in 0..800_i64 {
			for host in ["host_0", "host_1"] {
				writeln!(lp, "cpu,hostname={host},region=eu-central-1 usage_user={}i,usage_system=1i {}", 50 + i % 7, 1_451_606_400_000_000_000 + i * 10_000_000_000).expect("writes");
			}
		}
		let series = tsbs::load_from_reader(lp.as_bytes(), tsbs::DEFAULT_HOST, tsbs::DEFAULT_FIELD, 7_200).expect("reads");
		assert_eq!((series.points.len(), series.hosts), (721, 2));
		let ds = Dataset::tsbs(&series, ScalePreset::Tiny).expect("builds");
		assert_eq!((ds.name.as_str(), ds.kind, ds.points.len(), ds.grid_len()), ("tsbs-tiny", DatasetKind::Tsbs, 361, 3_601));
		assert_eq!(ds.points.last().expect("knots").timestamp, ds.end, "the last knot closes the grid");
		assert!(Dataset::synthetic(DatasetKind::Tsbs, ScalePreset::Tiny, DEFAULT_SEED).is_err());
	}
}
