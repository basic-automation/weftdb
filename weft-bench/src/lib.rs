//! # Weft-Bench
//!
//! A reproducible, correctness-gated benchmark harness for WeftDB, the first track
//! on the roadmap's benchmark-led commercial thesis. Weft-Bench is both an
//! internal engineering suite and a public/customer-runnable diagnostic: every
//! number it emits ships with the dataset seed, the workload profile, and a
//! correctness verdict, so results are reproducible and trustworthy rather than
//! synthetic wins.
//!
//! ## Shape (this is the scaffold)
//!
//! - [`accuracy`] — reconstruction-quality metrics ([`AccuracyMetrics`]:
//!   RMSE / MAE / max-error / bias) scored against the synthetic profile's known
//!   analytic ground truth, so the reconstruction methods can be compared on
//!   accuracy, not only speed.
//! - [`profile`] — workload profiles + dataset sourcing. The flagship is
//!   [`InterpolationProfile::interpolation_heavy_irregular`] (seeded synthetic);
//!   [`InterpolationProfile::from_line_protocol`] drives the same workload from a
//!   TSBS / `InfluxDB`-Line-Protocol payload.
//! - [`adapter`] — the vendor-neutral [`SystemAdapter`] trait every benchmarked
//!   system is driven through.
//! - [`weft_adapter`] — the WeftDB reference adapter ([`WeftAdapter`]).
//! - [`baseline_adapter`] — the portable client-side linear baseline
//!   ([`BaselineLinearAdapter`]) WeftDB is compared against (fair-protocol class C).
//! - [`forward_fill_adapter`] — the portable forward-fill / LOCF baseline
//!   ([`ForwardFillAdapter`]), the in-process mirror of native TSDB
//!   `FILL(previous)` gap-fill (fair-protocol class B reproduced portably).
//! - [`line_protocol`] — `InfluxDB` Line Protocol parsing ([`parse_points`]) for
//!   TSBS-compatible dataset ingest.
//! - [`soak`] — the soak harness skeleton (SOA-1): config, lifecycle and run
//!   record that SOA-2/3/4 build on, reusing EVI-3's run metadata and redaction
//!   and carrying its own [`soak::SOAK_SCHEMA_VERSION`]; SOA-2 adds the
//!   preflight gate, device resolution and redacted soak outputs on top of it.
//! - [`soak_sched`] — the open-loop scheduler (SOA-3): planned ticks on the
//!   clock, HDR interval logs, and harness self-monitoring, driving a
//!   [`soak`] harness through [`soak::SoakHarness::start_checked`].
//! - [`soak_hdr`] — the HDR-style histogram the interval logs summarize with.
//! - [`soak_null`] — the null server (SOA-3): the [`soak_null::SoakServer`]
//!   seam and its no-live-server implementation, so the harness runs end to
//!   end without a server until SOA-5's client arrives.
//! - [`soak_workload`] — the deterministic workload model (SOA-4): lanes,
//!   format-exact value grids and line-protocol body encoders, derived
//!   from a soak config's seed alone, supplying the work each scheduler
//!   tick performs.
//! - [`soak_oracle`] — the soak oracle core (SOA-6): judges a run's
//!   read-back against the workload model's expected grids, exactly, and
//!   records its verdict on the [`soak`] run record (soak schema v2);
//!   SOA-7 adds the oracle self-test that exercises the core against
//!   known-good and known-corrupt read-backs.
//! - [`soak_digest`] — window digests (SOA-7): a SHA-256 over a window's
//!   canonical point encoding, computed from the model and from a
//!   read-back, localizing a mismatch to a window the oracle then judges
//!   tick by tick; recorded on the [`soak`] run record (soak schema v3).
//! - [`soak_failure`] — failure deck, phases, recovery windows, SIGTERM
//!   verdict and the maintenance driver (SOA-8): an ordered deck of
//!   failure cards a run subjects its server to, each moving through
//!   phases within `Running` and recovering inside its window, driven
//!   card by card by the maintenance driver; recorded on the [`soak`]
//!   run record (soak schema v4).
//! - [`soak_read`] — derived-read checks (SOA-10): derives the expected
//!   buckets of the stored downsample read from the workload model and
//!   judges a server's observed buckets against them, exactly; recorded
//!   on the [`soak`] run record (soak schema v5).
//! - [`soak_backup`] — the backup lane (SOA-11): the online prefix
//!   check on a backup taken while ingest runs, the final restore
//!   verification through PAC-13's restore path, and the RPO/RTO the
//!   lane measures, derived by EVI-19's formulas; recorded on the
//!   [`soak`] run record (soak schema v6).
//! - [`soak_upgrade`] — the upgrade lane (SOA-16): judges a
//!   post-upgrade read-back against the run's whole acknowledged
//!   history, exactly, and records the upgrade step that produced it;
//!   recorded on the [`soak`] run record (soak schema v7).
//! - [`soak_compare`] — nightly-to-nightly comparison of soak reports
//!   (SOA-15): per-rule outcome changes, metric drift with documented
//!   tolerances, and the regression gate that fails the workflow.
//! - [`soak_report`] — the soak report and SLO evaluator (SOA-13): the
//!   [`SoakReport`](soak_report::SoakReport) wrapping a finished run with the SLO evaluator
//!   verdict (R1–R8), coverage floors, and a generated honesty section;
//!   no new schema version — the report is a new artifact beside the
//!   run record, not a field on it.
//! - [`schema`] — the serializable [`BenchResult`] record (Phase 1.1 latency
//!   distribution + correctness + dataset metadata + end-to-end timing spans).
//! - [`stats`] — p50/p95/p99 latency summarization + seeded bootstrap
//!   confidence intervals ([`LatencyStats::bootstrap_cis`]).
//! - [`report`] — the JSON report runner: a [`BenchReport`] envelope (run
//!   metadata + results) persisted as a durable `reports/json/` artifact.
//! - [`engine`] — calibrates the interpolation backends before an interpolation run,
//!   as `weft-server` does at startup, and records the result ([`EngineMetadata`]) in
//!   the report's run metadata.
//!
//! Competitor adapters (`ClickHouse`, `InfluxDB 3`, `QuestDB`, `TimescaleDB`,
//! `DuckDB`), additional workloads, dataset corpora, and report runners land in
//! subsequent increments per the roadmap.

#![recursion_limit = "1024"]
#![deny(clippy::pedantic, clippy::nursery, clippy::all)]
#![allow(clippy::multiple_crate_versions)]

pub mod accuracy;
pub mod adapter;
pub mod analytics;
pub mod baseline_adapter;
pub mod clock;
pub mod combine;
pub mod compare;
pub mod compressed_query;
pub mod compression;
pub mod conformance;
pub mod crash_matrix;
pub mod downsample;
pub mod e2e_interpolation;
pub mod engine;
pub mod export;
pub mod failure;
pub mod fan_out;
pub mod forward_fill_adapter;
pub mod gap_fill;
pub mod gpu_economics;
pub mod gpu_memory;
pub mod ingest;
pub mod line_protocol;
pub mod manifest;
pub mod num;
pub mod parquet_report;
pub mod point_lookup;
pub mod profile;
pub mod query_mix;
pub mod range_fetch;
pub mod redaction;
pub mod report;
pub mod scale;
pub mod schema;
pub mod soak;
pub mod soak_backup;
pub mod soak_client;
pub mod soak_compare;
pub mod soak_digest;
pub mod soak_failure;
pub mod soak_hdr;
pub mod soak_null;
pub mod soak_oracle;
pub mod soak_read;
pub mod soak_report;
pub mod soak_sched;
pub mod soak_system;
pub mod soak_ttl;
pub mod soak_upgrade;
pub mod soak_workload;
pub mod sparse;
pub mod stats;
pub mod stored_weft_adapter;
pub mod sweep;
pub mod uci;
pub mod weft_adapter;

use std::time::Instant;

use bigdecimal::ToPrimitive;

use crate::adapter::grid_timestamps;
pub use crate::{
	accuracy::{synthetic_ground_truth, AccuracyError, AccuracyMetrics}, adapter::{AdapterInfo, SystemAdapter}, analytics::{run_analytics_pipeline, AnalyticsParams, AnalyticsPoint}, baseline_adapter::BaselineLinearAdapter, compressed_query::{run_compressed_query, CompressedQueryParams, CompressedQueryPoint}, compression::{load_csv_corpus, run_compression, run_compression_on, CompressionParams, CompressionProfile, CorpusRun, ValueShape}, downsample::{run_downsample, run_downsample_on, Aggregation, DownsampleParams, DownsampleProfile}, engine::{CalibrationStatus, EngineMetadata}, fan_out::{run_fan_out, FanOutParams}, forward_fill_adapter::ForwardFillAdapter, gap_fill::{run_gap_fill, run_gap_fill_on, GapFillCorpus, GapFillParams, GapFillProfile}, ingest::{run_ingest_growth, run_ingest_on, run_ingest_online, GrowthPoint, IngestProfile, OnlineParams, OnlinePoint, DEFAULT_INGEST_BATCH_ROWS}, line_protocol::{parse, parse_points, FieldValue, LineRecord, ParseError, TimestampPrecision}, point_lookup::{run_point_lookup, run_point_lookup_on, LookupMode, PointLookupParams, PointLookupProfile}, profile::{DatasetSource, InterpolationProfile, LineProtocolProfileError, SignalShape, SyntheticParams}, query_mix::{run_query_mix, QueryMixParams}, range_fetch::{run_range_fetch, run_range_fetch_on, RangeFetchParams, RangeFetchProfile}, report::{BenchReport, RunMetadata}, scale::{ScalePreset, DEFAULT_SCALE_PRESET}, schema::{BenchResult, CorrectnessReport, DatasetMeta, ResultDigest, StorageEstimate, TimingBreakdown, SCHEMA_VERSION}, soak::{PreflightCheck, ResolvedDevice, SoakConfig, SoakHarness, SoakPreflight, SoakRun, SoakState, SOAK_SCHEMA_VERSION}, soak_backup::{BackupLaneChecker, BackupLaneVerdict, BackupMismatch, BackupMismatchKind, BackupPrefixVerdict, RecoveryTiming, RestoreVerdict, MAX_REPORTED_BACKUP_MISMATCHES}, soak_client::{IngestClient, IngestFlow, IngestTarget, DEFAULT_SOAK_ASPECT, MAX_RESPONSE_BYTES, SOAK_CLIENT_FIELD, SOAK_CLIENT_PHYSICAL_TYPE, SOAK_CLIENT_PRECISION, SOAK_CLIENT_TIMESTAMP_UNIT}, soak_digest::{expected_window_digest, observed_window_digest, WindowDigest}, soak_failure::{DeckAction, FailureCard, FailureDeck, FailureKind, MaintenanceDriver, MaintenanceKind, PhaseRecord, RecoveryRecord, RecoveryWindow, SigtermObservation, SigtermVerdict, SoakPhase}, soak_hdr::HdrHistogram, soak_null::{NullServer, SoakServer}, soak_oracle::{MismatchKind, ObservedPoint, OracleMismatch, OracleSelfTestReport, OracleVerdict, SelfTestCheck, SoakOracle, MAX_REPORTED_MISMATCHES}, soak_read::{DerivedBucket, DerivedMismatch, DerivedMismatchKind, DerivedReadChecker, DerivedReadVerdict, MAX_REPORTED_DERIVED_MISMATCHES}, soak_sched::{IntervalLog, IntervalRecord, OpenLoopScheduler, SchedulerConfig, SchedulerReport, SelfMonitor, TickDecision}, soak_system::{evaluate_flush_check, resolve_store_device, ContaminationFlag, ContaminationLedger, ContaminationPolicy, ContaminationVerdict, DeviceCounters, FlushCheckResult, FlushEvidence, FlushFailureKind, PressureStall, ProcRoot, SamplerShutdown, SamplerThread, StoreDevice, StrictMode, SystemSample, SystemSampler, DEFAULT_PROC_ROOT}, soak_upgrade::{UpgradeLaneChecker, UpgradeLaneVerdict, UpgradeMismatch, UpgradeMismatchKind, UpgradeStep, MAX_REPORTED_UPGRADE_MISMATCHES}, soak_workload::{GridValue, LaneWeights, ValueFormat, ValueGrid, WorkloadLane, WorkloadModel, WorkloadParams, WorkloadStep, SOAK_WORKLOAD_EPOCH_NS, SOAK_WORKLOAD_MEASUREMENT}, sparse::{run_sparse, SparseParams, SparseProfile, SparseTable}, stats::{BootstrapConfig, ConfidenceInterval, LatencyCis, LatencyStats}, stored_weft_adapter::StoredWeftAdapter, uci::{load_uci_corpus, load_uci_corpus_from_reader, UciCorpus, DEFAULT_UCI_COLUMN, UCI_COLUMNS}, weft_adapter::WeftAdapter
};

/// Workload class label recorded for the interpolation profile.
const WORKLOAD_UPSAMPLE_INTERPOLATE: &str = "upsample_interpolate";

/// Elapsed nanoseconds since `since`, saturated into a `u64` so a pathologically
/// long span can never overflow or wrap the recorded timing.
fn span_ns(since: Instant) -> u64 {
	crate::num::u128_to_u64(since.elapsed().as_nanos())
}

/// Run an interpolation profile against an adapter for `reps` timed repetitions
/// and return a fully-populated [`BenchResult`].
///
/// The dataset is generated once (seeded, reproducible); each rep receives a
/// fresh clone so in-place mutation by an adapter never contaminates later reps.
/// Latency is measured around the adapter call only. Correctness is judged on
/// the final rep's output: the produced grid must be the expected size and every
/// value must be finite. The result carries the adapter's own
/// capability/provenance report (`adapter_info`), which every adapter must give:
/// a number with no record of what produced it cannot be published.
///
/// # Errors
///
/// Returns an error if `reps == 0`, or if any rep's adapter call fails.
pub async fn run_profile<A: SystemAdapter + ?Sized>(adapter: &A, profile: &InterpolationProfile, reps: usize) -> anyhow::Result<BenchResult> {
	let adapter_info = Some(adapter.adapter_info());
	anyhow::ensure!(reps > 0, "reps must be > 0");

	// End-to-end span starts at the very top of the timed work (dataset
	// generation included) and is read off again after the last rep, so the
	// reported breakdown accounts for the whole run, not just the adapter calls.
	let run_start = Instant::now();

	let gen_start = Instant::now();
	let dataset = profile.generate();
	let dataset_generation_ns = span_ns(gen_start);
	let input_points = dataset.len();
	let (start, end) = (profile.start(), profile.end());
	let expected_output_points = grid_timestamps(start, end, profile.resolution).len();
	// Untimed: a stored adapter loads the dataset here, so the reps time its read path.
	// The span still counts toward `end_to_end_ns`, never toward `measured_ns`.
	adapter.prepare(&dataset).await?;

	let mut samples_ns: Vec<u64> = Vec::with_capacity(reps);
	let mut last_output: Vec<splimes::Point> = Vec::new();

	for _ in 0..reps {
		let mut points = dataset.clone();
		let t0 = Instant::now();
		let output = adapter.interpolate_range(&mut points, start, end, profile.resolution, profile.spline).await?;
		samples_ns.push(span_ns(t0));
		last_output = output;
	}

	// The operation under test is the sum of the timed adapter calls; the
	// end-to-end span is the whole function up to here.
	let measured_ns = samples_ns.iter().copied().fold(0_u64, u64::saturating_add);
	let end_to_end_ns = span_ns(run_start);
	let timing = TimingBreakdown { dataset_generation_ns, measured_ns, end_to_end_ns };

	let actual_output_points = last_output.len();
	let values_finite = last_output.iter().all(|p| p.value.to_f64().is_some_and(f64::is_finite));
	let correctness = CorrectnessReport { output_count_ok: actual_output_points > 0 && actual_output_points == expected_output_points, expected_output_points, actual_output_points, values_finite, result_sha256: Some(ResultDigest::of(last_output.iter().map(|p| (p.timestamp.to_rfc3339(), p.value.normalized())))) };

	// Quality alongside speed: when the profile has a known analytic ground truth
	// (synthetic source), score the final rep's reconstruction against it. Reusing
	// `last_output` means no extra adapter run. A line-protocol source has no
	// ground truth (`synthetic_ground_truth` errors) and a grid-size mismatch makes
	// alignment fail — either way accuracy is simply absent, never fatal.
	let accuracy = accuracy::synthetic_ground_truth(profile).ok().and_then(|truth| AccuracyMetrics::from_aligned(&last_output, &truth).ok());

	// North-star storage term: estimate total bytes/point of the *stored* point
	// columns — value under the narrowest lossless physical encoding (tolerance 0,
	// so any loss would be reported, never silent) and timestamp under lossless
	// delta-of-delta + varint coding. The input dataset is the data on disk; the
	// interpolated output is computed on read, not stored. Timestamps are stored
	// as microsecond epochs (the declared unit).
	let stored_values: Vec<bigdecimal::BigDecimal> = dataset.iter().map(|p| p.value.clone()).collect();
	let stored_timestamps: Vec<i64> = dataset.iter().map(|p| p.timestamp.timestamp_micros()).collect();
	let storage = Some(StorageEstimate::from_columns(&stored_values, &stored_timestamps, weft_physical_type::TimeUnit::Micros, &bigdecimal::BigDecimal::from(0)));

	let latency = LatencyStats::from_samples(&samples_ns);
	// Bootstrap CIs for the latency distribution (fair-protocol Phase 1.1). The
	// resampling seed is derived from the dataset seed so the interval is
	// reproducible yet decoupled from the dataset-generation RNG stream.
	let latency_ci = Some(LatencyStats::bootstrap_cis(&samples_ns, &BootstrapConfig { seed: profile.seed ^ 0x_C0FF_EE15_C0DE_u64, ..BootstrapConfig::default() }));
	let throughput_points_per_sec = if latency.mean_ns > 0 {
		let secs = crate::num::u64_to_f64(latency.mean_ns) / 1e9;
		let points = crate::num::usize_to_f64(actual_output_points);
		points / secs
	} else {
		0.0
	};

	Ok(BenchResult { schema_version: SCHEMA_VERSION, profile: profile.name.clone(), adapter: adapter.name().to_string(), workload: WORKLOAD_UPSAMPLE_INTERPOLATE.to_string(), reps, dataset: DatasetMeta { input_points, output_points: actual_output_points, irregular: true, missingness_fraction: profile.missingness_fraction, seed: profile.seed, signal_shape: profile.ground_truth_shape() }, latency, latency_ci, throughput_points_per_sec, timing, correctness, accuracy, storage, cold_warm: crate::schema::ColdWarm::from_samples(&samples_ns), gpu_pool: None, adapter_info, growth: None, online: None, compressed_query: None, analytics: None, samples_ns: samples_ns.clone(), between_run: None, gpu_economics: None })
}

/// Measure reconstruction *accuracy*: run `adapter` once over `profile` and score
/// its output grid against the profile's known analytic ground truth.
///
/// This is the quality counterpart to [`run_profile`]'s speed measurement. It is
/// only meaningful for a synthetic ([`DatasetSource::Generated`]) profile; a
/// line-protocol profile has no ground truth and yields
/// [`AccuracyError::NoGroundTruth`]. A single run (not `reps`) is enough because
/// accuracy is deterministic for a seed — the reconstruction of a fixed dataset
/// does not vary across repetitions.
///
/// # Errors
///
/// Propagates an adapter failure, or surfaces an [`AccuracyError`] (no ground
/// truth, a length mismatch between the output grid and the truth grid, or a
/// non-finite predicted value) as an `anyhow::Error`.
pub async fn measure_accuracy<A: SystemAdapter + ?Sized>(adapter: &A, profile: &InterpolationProfile) -> anyhow::Result<AccuracyMetrics> {
	let truth = accuracy::synthetic_ground_truth(profile)?;
	let mut points = profile.generate();
	adapter.prepare(&points).await?;
	let (start, end) = (profile.start(), profile.end());
	let output = adapter.interpolate_range(&mut points, start, end, profile.resolution, profile.spline).await?;
	Ok(AccuracyMetrics::from_aligned(&output, &truth)?)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn weft_adapter_runs_interpolation_heavy_irregular() {
		let profile = InterpolationProfile::interpolation_heavy_irregular();
		let adapter = WeftAdapter::new();
		let result = run_profile(&adapter, &profile, 3).await.expect("benchmark run succeeds");

		assert_eq!(result.adapter, "weftdb");
		assert_eq!(result.profile, "interpolation-heavy-irregular");
		assert_eq!(result.workload, "upsample_interpolate");
		assert_eq!(result.reps, 3);
		assert_eq!(result.latency.count, 3);
		// The raw samples behind the summary are kept, and the summary is recomputable from them.
		assert_eq!(LatencyStats::from_samples(&result.samples_ns), result.latency);
		// The same seed is the same answer, digest for digest, and the store-backed adapter's
		// answer is the in-memory one's.
		let digest = result.correctness.result_sha256.clone().expect("an interpolation result is hashed");
		assert_eq!(run_profile(&adapter, &profile, 1).await.expect("rerun").correctness.result_sha256.as_deref(), Some(digest.as_str()));
		assert_eq!(run_profile(&StoredWeftAdapter::new(), &profile, 1).await.expect("stored run").correctness.result_sha256.as_deref(), Some(digest.as_str()));

		// The WeftDB path must produce a non-empty, finite, correctly-sized grid.
		assert!(result.dataset.output_points > 0, "interpolation produced no points");
		assert!(result.correctness.values_finite, "interpolated values must be finite");
		assert!(result.correctness.passed(), "correctness must pass: {:?}", result.correctness);
		assert!(result.is_publishable(), "result should be publishable");
		assert!(result.throughput_points_per_sec > 0.0, "throughput must be positive");

		// A synthetic profile has a known ground truth, so the run must carry
		// finite accuracy metrics scored over the whole grid.
		let acc = result.accuracy.expect("synthetic run must carry accuracy metrics");
		assert_eq!(acc.count, result.dataset.output_points, "accuracy must score the whole output grid");
		assert!(acc.rmse.is_finite() && acc.mae.is_finite() && acc.max_abs_error.is_finite() && acc.bias.is_finite(), "accuracy metrics must be finite: {acc:?}");
		assert!(acc.max_abs_error >= acc.rmse - 1e-9 && acc.rmse >= acc.mae - 1e-9, "metric invariants must hold: {acc:?}");

		// The run must carry an end-to-end timing breakdown whose spans are
		// internally consistent: the operation under test is non-zero, dataset
		// generation plus the measured calls never exceed the whole-run span, and
		// the measured span equals the sum of the per-rep latencies.
		let timing = result.timing;
		assert!(timing.measured_ns > 0, "measured span must be non-zero");
		assert!(timing.end_to_end_ns >= timing.dataset_generation_ns + timing.measured_ns, "end-to-end span must cover dataset generation + measured work: {timing:?}");
		// `measured_ns` is the raw sum of samples; `mean_ns * count` reconstructs
		// it up to integer-division rounding (the dropped remainder is `< count`),
		// so the two must agree within `count` nanoseconds.
		let reconstructed = result.latency.mean_ns * result.latency.count as u64;
		let drift = timing.measured_ns.abs_diff(reconstructed);
		assert!(drift < result.latency.count as u64 + 1, "measured_ns must match summed per-rep latency within rounding: measured={} reconstructed={} drift={}", timing.measured_ns, reconstructed, drift);

		// The run must carry reproducible bootstrap CIs, each properly ordered.
		let cis = result.latency_ci.as_ref().expect("run must populate latency CIs");
		assert_eq!(cis.resamples, BootstrapConfig::default().resamples);
		for ci in [&cis.mean, &cis.p50, &cis.p95, &cis.p99] {
			assert!(ci.lower_ns <= ci.point_ns && ci.point_ns <= ci.upper_ns, "CI must bracket its point estimate: {ci:?}");
		}

		// Result schema must round-trip through JSON for artifact storage. The
		// exact (integer/string) fields are compared directly; the derived
		// `throughput_points_per_sec` is compared with a tolerance because a
		// real-world `f64` can shift by a ULP across a decimal JSON round-trip.
		let json = serde_json::to_string(&result).expect("serialize result");
		let back: BenchResult = serde_json::from_str(&json).expect("deserialize result");
		assert_eq!(result.schema_version, back.schema_version);
		assert_eq!(result.profile, back.profile);
		assert_eq!(result.adapter, back.adapter);
		assert_eq!(result.reps, back.reps);
		assert_eq!(result.dataset, back.dataset);
		assert_eq!(result.latency, back.latency);
		assert_eq!(result.latency_ci, back.latency_ci);
		assert_eq!(result.timing, back.timing);
		assert_eq!(result.correctness, back.correctness);
		// The integer `count` must match exactly; the `f64` metrics are compared with
		// a tolerance because a real-world `f64` can shift by a ULP across a decimal
		// JSON round-trip (same reason `throughput` is compared loosely below).
		let (ra, ba) = (result.accuracy.expect("synthetic run has accuracy"), back.accuracy.expect("round-trip keeps accuracy"));
		assert_eq!(ra.count, ba.count, "accuracy point count must survive the round-trip");
		for (a, b, name) in [(ra.rmse, ba.rmse, "rmse"), (ra.mae, ba.mae, "mae"), (ra.max_abs_error, ba.max_abs_error, "max"), (ra.bias, ba.bias, "bias")] {
			assert!((a - b).abs() < 1e-9, "accuracy.{name} must survive the round-trip within tolerance: {a} vs {b}");
		}
		let throughput_drift = (result.throughput_points_per_sec - back.throughput_points_per_sec).abs();
		assert!(throughput_drift < 1e-6, "throughput must survive round-trip within tolerance, drifted {throughput_drift}");
	}

	#[tokio::test]
	async fn run_result_persists_as_a_json_report_artifact() {
		use crate::report::{default_filename, BenchReport, RunMetadata};

		let profile = InterpolationProfile::interpolation_heavy_irregular();
		let adapter = WeftAdapter::new();
		let result = run_profile(&adapter, &profile, 3).await.expect("benchmark run succeeds");

		let metadata = RunMetadata::capture("2026-06-06T00:00:00+00:00".to_string());
		let report = BenchReport::with_results(metadata, vec![result]);
		assert!(report.is_publishable(), "a passing WeftDB run yields a publishable report");

		// Persist the artifact to a unique temp path and read it straight back, so
		// the whole run -> report -> disk -> parse path is exercised end to end.
		let mut path = std::env::temp_dir();
		path.push(format!("weft-bench-e2e-{}", std::process::id()));
		path.push(default_filename(&report.results[0].profile, &report.results[0].adapter));

		report.write_json(&path).expect("write report artifact");
		let raw = std::fs::read_to_string(&path).expect("read report artifact");
		let back: BenchReport = serde_json::from_str(&raw).expect("parse report artifact");
		assert_eq!(back.results.len(), 1);
		assert_eq!(back.results[0].adapter, "weftdb");
		assert!(back.is_publishable());

		let _ = std::fs::remove_dir_all(path.parent().unwrap_or(&path));
	}

	#[tokio::test]
	async fn weft_adapter_runs_a_line_protocol_sourced_profile() {
		// A TSBS-style ILP payload: irregular, out-of-order, second-precision stamps
		// spanning ten minutes. Driving it through `from_line_protocol` must produce
		// a result indistinguishable in shape from the synthetic flagship run — same
		// harness, same correctness gate, same reporting — just a different source.
		let payload = "\
cpu,host=h0 usage=10.0 0\n\
cpu,host=h0 usage=14.5 180\n\
cpu,host=h0 usage=12.0 60\n\
cpu,host=h0 usage=11.5 240\n\
cpu,host=h0 usage=13.0 120\n\
cpu,host=h0 usage=15.5 360\n\
cpu,host=h0 usage=16.0 480\n\
cpu,host=h0 usage=14.0 600\n";
		let profile = InterpolationProfile::from_line_protocol("tsbs-cpu-usage", payload, "usage", TimestampPrecision::Seconds, splimes::Spline::Cubic, splimes::Resolution::Minutes).expect("payload builds a profile");

		let adapter = WeftAdapter::new();
		let result = run_profile(&adapter, &profile, 3).await.expect("ILP-sourced benchmark run succeeds");

		assert_eq!(result.adapter, "weftdb");
		assert_eq!(result.profile, "tsbs-cpu-usage");
		assert_eq!(result.workload, "upsample_interpolate");
		assert_eq!(result.dataset.input_points, 8, "all eight ILP records reach the harness");
		assert_eq!(result.dataset.seed, 0, "a line-protocol source carries no synthetic seed");

		// The full correctness gate must pass on real-sourced data exactly as it does
		// on synthetic data: a non-empty, correctly-sized, finite interpolated grid.
		assert!(result.dataset.output_points > 0, "interpolation produced no points");
		assert!(result.correctness.passed(), "correctness must pass: {:?}", result.correctness);
		assert!(result.is_publishable(), "an ILP-sourced run should be publishable");
		assert!(result.throughput_points_per_sec > 0.0, "throughput must be positive");
		assert!(result.timing.measured_ns > 0, "measured span must be non-zero");
		assert!(result.accuracy.is_none(), "a line-protocol source has no ground truth, so no accuracy");
	}

	#[tokio::test]
	async fn measure_accuracy_scores_every_reconstruction_against_ground_truth() {
		let profile = InterpolationProfile::interpolation_heavy_irregular();
		let expected = grid_timestamps(profile.start(), profile.end(), profile.resolution).len();

		// Every in-process reconstruction method must yield finite, grid-aligned
		// accuracy metrics obeying the universal error-statistic invariants
		// (max >= rmse >= mae >= 0, |bias| <= mae). We do not assert one method
		// beats another: with seeded noise that ordering is a real result to
		// report, not a property to bake into a test.
		let weftdb = measure_accuracy(&WeftAdapter::new(), &profile).await.expect("weftdb accuracy");
		let linear = measure_accuracy(&BaselineLinearAdapter::new(), &profile).await.expect("linear accuracy");
		let locf = measure_accuracy(&ForwardFillAdapter::new(), &profile).await.expect("forward-fill accuracy");

		for (label, m) in [("weftdb", weftdb), ("linear", linear), ("forward-fill", locf)] {
			assert_eq!(m.count, expected, "{label}: accuracy must score the whole grid");
			assert!(m.rmse.is_finite() && m.mae.is_finite() && m.max_abs_error.is_finite() && m.bias.is_finite(), "{label}: metrics must be finite: {m:?}");
			assert!(m.max_abs_error >= m.rmse - 1e-9, "{label}: max {} >= rmse {}", m.max_abs_error, m.rmse);
			assert!(m.rmse >= m.mae - 1e-9, "{label}: rmse {} >= mae {}", m.rmse, m.mae);
			assert!(m.mae >= 0.0, "{label}: mae must be non-negative");
			assert!(m.bias.abs() <= m.mae + 1e-9, "{label}: |bias| {} <= mae {}", m.bias.abs(), m.mae);
		}
	}

	#[tokio::test]
	async fn noise_free_data_reconstructs_far_more_accurately_than_noisy() {
		// Same seed and geometry, only the noise amplitude differs. Measurement noise
		// is error no reconstruction can remove, so the clean run must score strictly
		// better — and a well-sampled smooth signal should reconstruct with low RMSE.
		// This is the regime where WeftDB's spline path is meant to shine.
		let clean = InterpolationProfile::synthetic("clean", SyntheticParams { seed: 7, noise_amplitude: 0.0, ..SyntheticParams::default() });
		let noisy = InterpolationProfile::synthetic("noisy", SyntheticParams { seed: 7, noise_amplitude: 2.0, ..SyntheticParams::default() });

		let clean_acc = measure_accuracy(&WeftAdapter::new(), &clean).await.expect("clean accuracy");
		let noisy_acc = measure_accuracy(&WeftAdapter::new(), &noisy).await.expect("noisy accuracy");

		assert!(clean_acc.rmse < noisy_acc.rmse, "clean data must reconstruct more accurately than noisy: clean {} vs noisy {}", clean_acc.rmse, noisy_acc.rmse);
		assert!(clean_acc.rmse < 1.5, "cubic should recover a noise-free smooth signal with low error, got rmse {}", clean_acc.rmse);
	}

	#[tokio::test]
	async fn measure_accuracy_rejects_a_line_protocol_profile() {
		// A real-world ILP source has no analytic ground truth to score against.
		let payload = "cpu,host=h0 usage=10.0 0\ncpu,host=h0 usage=12.0 120\n";
		let profile = InterpolationProfile::from_line_protocol("tsbs-cpu", payload, "usage", TimestampPrecision::Seconds, splimes::Spline::Cubic, splimes::Resolution::Minutes).expect("valid payload");
		let err = measure_accuracy(&WeftAdapter::new(), &profile).await.expect_err("no ground truth must error");
		assert!(err.downcast_ref::<AccuracyError>().is_some_and(|e| *e == AccuracyError::NoGroundTruth), "expected NoGroundTruth, got {err:?}");
	}

	#[tokio::test]
	async fn run_profile_records_the_signal_shape_and_accuracy_for_every_shape() {
		// The full runner must thread each selectable ground-truth shape through to
		// the artifact (`dataset.signal_shape`) and still score accuracy against it.
		// This locks the end-to-end path the unit tests only cover piecewise.
		for shape in [SignalShape::MultiSine, SignalShape::Sawtooth, SignalShape::Step, SignalShape::DampedSine] {
			let profile = InterpolationProfile::synthetic("shape-sweep", SyntheticParams { signal_shape: shape, noise_amplitude: 0.0, ..SyntheticParams::default() });
			let result = run_profile(&WeftAdapter::new(), &profile, 3).await.expect("run completes");

			assert_eq!(result.dataset.signal_shape, Some(shape), "the artifact must record the generated shape");
			assert!(result.correctness.passed(), "{shape:?}: correctness must pass: {:?}", result.correctness);
			let accuracy = result.accuracy.expect("a synthetic run carries accuracy");
			assert!(accuracy.rmse.is_finite() && accuracy.mae.is_finite() && accuracy.max_abs_error.is_finite() && accuracy.bias.is_finite(), "{shape:?}: accuracy metrics must be finite: {accuracy:?}");
			assert!(accuracy.count > 0, "{shape:?}: accuracy must score the grid");
		}
	}

	#[tokio::test]
	async fn zero_reps_is_rejected() {
		let profile = InterpolationProfile::interpolation_heavy_irregular();
		let adapter = WeftAdapter::new();
		let err = run_profile(&adapter, &profile, 0).await;
		assert!(err.is_err(), "zero reps must be rejected");
	}

	#[tokio::test]
	async fn every_run_records_the_adapters_own_report() {
		// v1 — the interface with no report — is retired (EVI-8B), so there is no
		// path through the harness that can produce a result of unknown
		// provenance: each adapter's own report is what lands in the artifact.
		let profile = InterpolationProfile::interpolation_heavy_irregular();
		let weft = WeftAdapter::new();
		let linear_baseline = BaselineLinearAdapter::new();
		let forward_fill = ForwardFillAdapter::new();
		let stored = StoredWeftAdapter::new();
		let adapters: [(&str, &dyn SystemAdapter); 4] = [("weftdb", &weft), ("baseline-linear", &linear_baseline), ("baseline-forward-fill", &forward_fill), ("weftdb-stored", &stored)];
		for (label, adapter) in adapters {
			let own_report = adapter.adapter_info();
			let result = run_profile(adapter, &profile, 2).await.expect("every adapter completes the same profile");
			assert_eq!(result.adapter_info, Some(own_report), "{label}: the recorded report is the adapter's own report");
			assert_eq!(result.adapter_info.as_ref().expect("recorded").interface_version, 2, "{label}: reports are made under interface v2");
			assert_eq!(result.schema_version, SCHEMA_VERSION, "{label}: one report schema for every adapter");
			assert!(result.correctness.passed(), "{label}: reporting must not change the measurement: {:?}", result.correctness);
		}
		// The stored adapter's temporary store goes as soon as the comparison is done.
		drop(stored);
	}

	/// What each adapter *claims* about the requested spline, checked against what
	/// it *does*: the same dataset reconstructed under two different splines must
	/// come out different when the adapter honours the request and identical when
	/// it discards it. A report that flattered the adapter would fail here.
	#[tokio::test]
	async fn reported_spline_honour_matches_the_output_the_adapter_produces() {
		let profile = InterpolationProfile::interpolation_heavy_irregular();
		let (start, end, resolution) = (profile.start(), profile.end(), profile.resolution);
		let dataset = profile.generate();

		let weft = WeftAdapter::new();
		let linear_baseline = BaselineLinearAdapter::new();
		let forward_fill = ForwardFillAdapter::new();
		let stored = StoredWeftAdapter::new();
		let adapters: [(&str, &dyn SystemAdapter); 4] = [("weftdb", &weft), ("baseline-linear", &linear_baseline), ("baseline-forward-fill", &forward_fill), ("weftdb-stored", &stored)];
		for (label, adapter) in adapters {
			let info = adapter.adapter_info();
			adapter.prepare(&dataset).await.expect("prepares");
			let mut linear_input = dataset.clone();
			let linear = adapter.interpolate_range(&mut linear_input, start, end, resolution, splimes::Spline::Linear).await.expect("linear reconstruction");
			let mut cubic_input = dataset.clone();
			let cubic = adapter.interpolate_range(&mut cubic_input, start, end, resolution, splimes::Spline::Cubic).await.expect("cubic reconstruction");
			let differs = linear.len() != cubic.len() || linear.iter().zip(cubic.iter()).any(|(a, b)| a.value != b.value);

			assert_eq!(differs, info.honours_requested_spline, "{label}: reports honours_requested_spline={}, but the two splines {} on this dataset", info.honours_requested_spline, if differs { "produced different grids" } else { "produced the same grid" });
		}
		drop(stored);
	}
}
