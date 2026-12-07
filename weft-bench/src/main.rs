//! `weft-bench` — the command-line runner for Weft-Bench.
//!
//! Up to now the line-protocol → interpolation path existed only at the library
//! level: [`weft_bench::InterpolationProfile::from_line_protocol`] could turn a
//! TSBS / `InfluxDB`-Line-Protocol payload into a workload, but nothing on disk
//! could *run* it. This binary closes that loop — it reads a `.lp` file, drives
//! the chosen numeric field through the same WeftDB interpolation harness, correctness
//! gate, and reporting as every other Weft-Bench run, and persists the result as a
//! durable `reports/json/` artifact (the "keep raw results" rule).
//!
//! ```text
//! weft-bench --input data.lp --field usage \
//!           --precision s --spline cubic --resolution minutes --reps 10
//! ```
//!
//! Before an interpolation run (line protocol or `--synthetic`) it calibrates the
//! engine's backends once, as `weft-server` does at startup, so the numbers are the
//! ones the server would produce on this machine; `--no-gpu-calibrate` skips it. The
//! calibration and the `Backend::Auto` thresholds it set are printed and recorded in
//! the report beside the hardware.
//!
//! It deliberately stays dependency-free (hand-rolled arg parsing, no `clap`):
//! `weft-bench` is a leaf crate and the CLI surface is small, so the parser lives
//! here as a pure, unit-tested function rather than pulling a new dependency into
//! the workspace.

#![recursion_limit = "1024"]
#![forbid(clippy::pedantic, clippy::nursery, clippy::all)]
#![allow(clippy::multiple_crate_versions)]

use std::{
	path::{Path, PathBuf}, process::ExitCode, time::{Duration, Instant, SystemTime}
};

use splimes::{Resolution, Spline};
use weft_bench::{
	engine, load_csv_corpus, load_uci_corpus, manifest::{Problem, RunManifest}, report::{default_filename, default_html_filename}, run_analytics_pipeline, run_compressed_query, run_compression, run_compression_on, run_downsample, run_downsample_on, run_fan_out, run_gap_fill, run_gap_fill_on, run_ingest_growth, run_ingest_on, run_ingest_online, run_point_lookup, run_point_lookup_on, run_profile, run_range_fetch, run_range_fetch_on, run_sparse, scale::ScalePreset, sparse::{SparseParams, SparseProfile}, Aggregation, AnalyticsParams, BaselineLinearAdapter, BenchReport, BenchResult, CalibrationStatus, CompressedQueryParams, CompressionParams, CompressionProfile, CorpusRun, DownsampleParams, DownsampleProfile, EngineMetadata, FanOutParams, ForwardFillAdapter, GapFillParams, GapFillProfile, IngestProfile, InterpolationProfile, LookupMode, OnlineParams, PointLookupParams, PointLookupProfile, RangeFetchParams, RangeFetchProfile, RunMetadata, SignalShape, StoredWeftAdapter, SyntheticParams, TimestampPrecision, ValueShape, WeftAdapter, DEFAULT_INGEST_BATCH_ROWS, DEFAULT_UCI_COLUMN
};

/// Program name used in usage / error output.
const PROG: &str = "weft-bench";

use weft_bench::clock::rfc3339_now;

fn main() -> ExitCode {
	let args: Vec<String> = std::env::args().skip(1).collect();
	if args.first().map(String::as_str) == Some(weft_bench::failure::CHILD_COMMAND) {
		// A failure test's child: it does its work until the harness kills it.
		let outcome = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(anyhow::Error::from).and_then(|rt| rt.block_on(weft_bench::failure::child(&args[1..])));
		return match outcome {
			Ok(()) => ExitCode::SUCCESS,
			Err(e) => {
				eprintln!("{PROG} {}: {e:#}", weft_bench::failure::CHILD_COMMAND);
				ExitCode::FAILURE
			}
		};
	}
	if args.first().map(String::as_str) == Some(weft_bench::gpu_economics::CHILD_COMMAND) {
		// A GPU-economics child: one cold start or the no-adapter check, one result line.
		return match weft_bench::gpu_economics::child(&args[1..]) {
			Ok(()) => ExitCode::SUCCESS,
			Err(e) => {
				eprintln!("{PROG} {}: {e:#}", weft_bench::gpu_economics::CHILD_COMMAND);
				ExitCode::FAILURE
			}
		};
	}
	let command = match Cli::from_args(std::env::args().skip(1)) {
		Ok(c) => c,
		Err(e) => {
			eprintln!("{PROG}: {e}\n");
			eprint!("{USAGE}");
			return ExitCode::FAILURE;
		}
	};

	let cli = match command {
		Command::Help => {
			print!("{USAGE}");
			return ExitCode::SUCCESS;
		}
		Command::Run(cli) => *cli,
		Command::Verify { manifest, accept_advisories } => return verify_manifest(&manifest, accept_advisories),
		Command::Combine { runs, out, no_manifest } => return combine_runs(&runs, &out, no_manifest),
		Command::Sweep { knob, values, out_dir, args } => return sweep_runs(&knob, &values, &out_dir, &args),
		Command::Export { report, format, out } => return export_report(&report, format, out.as_deref()),
		Command::Compare { baseline, candidate, threshold_pct, ignore_provenance, strict, json, markdown } => return compare_runs(&baseline, &candidate, threshold_pct, ignore_provenance, strict, json.as_deref(), markdown.as_deref()),
		Command::SoakRun { name, seed, duration_secs, ticks, window_ticks, out_dir, report, honesty } => {
			return run_soak(&name, seed, duration_secs, ticks, window_ticks, &SoakOutput { out_dir, report, honesty });
		}
		Command::SoakCompare { previous, current, markdown, json } => return compare_soak(&previous, &current, markdown.as_deref(), json.as_deref()),
	};

	// A multi-threaded runtime is unnecessary for a single sequential run; a
	// current-thread runtime keeps the binary lean and startup cheap.
	let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
		Ok(rt) => rt,
		Err(e) => {
			eprintln!("{PROG}: failed to start async runtime: {e}");
			return ExitCode::FAILURE;
		}
	};

	match runtime.block_on(run(cli)) {
		Ok(exit) => exit,
		Err(e) => {
			eprintln!("{PROG}: {e:#}");
			ExitCode::FAILURE
		}
	}
}

/// Calibrate the interpolation backends as `weft-server` does at startup (unless
/// `--no-gpu-calibrate`), print what was found, and return it for the report.
///
/// Runs on tokio's blocking pool, off the async runtime: the calibration is blocking and
/// takes several seconds. Like the server, a panicking calibration does not stop the
/// run; it leaves splimes' defaults, and the report says so.
async fn calibrate_engine(enabled: bool) -> EngineMetadata {
	if enabled {
		println!("engine: calibrating the interpolation backends, as weft-server does at startup (several seconds; --no-gpu-calibrate skips it)");
	}
	let engine = tokio::task::spawn_blocking(move || if enabled { engine::calibrate() } else { EngineMetadata::uncalibrated() }).await.unwrap_or_else(|err| EngineMetadata::new(CalibrationStatus::Failed, None, Some(format!("calibration aborted: {err}")), splimes::auto_thresholds()));
	println!("engine: {}; {}", engine.describe_calibration(), engine.describe_thresholds());
	if let Some(gpu) = engine.describe_gpu() {
		println!("engine: GPU {gpu}");
	}
	engine
}

/// Load the dataset, run the selected workload, and persist the report.
async fn run(cli: Cli) -> anyhow::Result<ExitCode> {
	// The point-lookup workload is a parallel path: it seals a columnar segment from
	// a seeded corpus and times WeftDB's streaming point read, so it builds its own
	// report and shares the persist/summarize tail rather than the interpolation
	// profile plumbing.
	if cli.mode == InputMode::PointLookup {
		return run_point_lookup_workload(&cli);
	}
	if cli.mode == InputMode::RangeFetch {
		return run_range_fetch_workload(&cli);
	}
	if cli.mode == InputMode::Compression {
		return run_compression_workload(&cli);
	}
	if cli.mode == InputMode::Downsample {
		return run_downsample_workload(&cli);
	}
	if cli.mode == InputMode::GapFill {
		return run_gap_fill_workload(&cli);
	}
	if cli.mode == InputMode::Sparse {
		return run_sparse_workload(&cli);
	}
	if cli.mode == InputMode::GpuMemory {
		return run_gpu_memory_workload(&cli);
	}
	if cli.mode == InputMode::GpuEconomics {
		return run_gpu_economics_workload(&cli);
	}
	if cli.mode == InputMode::Ingest {
		return run_ingest_workload(&cli).await;
	}
	if cli.mode == InputMode::FanOut {
		return run_fan_out_workload(&cli).await;
	}

	// Build the profile from whichever input mode was selected. Synthetic mode
	// carries a known analytic ground truth, so its report will also include
	// accuracy metrics; line-protocol mode does not.
	let profile = if cli.mode == InputMode::Synthetic {
		let profile_name = cli.name.clone().unwrap_or_else(|| "interpolation-heavy-irregular".to_string());
		let params = SyntheticParams { seed: cli.seed, input_points: cli.points, missingness_fraction: cli.missingness, jitter_fraction: cli.jitter, noise_amplitude: cli.noise, signal_shape: cli.shape, spline: cli.spline, resolution: cli.resolution, value_decimals: cli.decimals };
		InterpolationProfile::synthetic(profile_name, params)
	} else {
		// Validated in `from_args`: line-protocol mode always carries input + field.
		let input = cli.input.as_ref().expect("line-protocol mode has an input path");
		let field = cli.field.as_ref().expect("line-protocol mode has a field");
		let payload = std::fs::read_to_string(input).map_err(|e| anyhow::anyhow!("cannot read input file {}: {e}", input.display()))?;
		let profile_name = cli.name.clone().unwrap_or_else(|| derive_profile_name(input));
		InterpolationProfile::from_line_protocol(profile_name, &payload, field, cli.precision, cli.spline, cli.resolution).map_err(|e| anyhow::anyhow!("cannot build a profile from {}: {e}", input.display()))?
	};

	// Calibrate before anything is timed, once the input has loaded (so a bad input fails
	// at once). Only the interpolation workloads run splimes, so only they calibrate.
	let engine = calibrate_engine(cli.switches.gpu_calibrate).await;

	// WeftDB is always run; under `--compare` the full portable-baseline suite runs
	// too — linear (fair-protocol class C) and forward-fill/LOCF (class B, the
	// in-process mirror of native TSDB `FILL(previous)`) — so the report carries a
	// real multi-system comparison rather than a lone number.
	let mut results: Vec<BenchResult> = Vec::with_capacity(1 + usize::from(cli.switches.stored) + if cli.switches.compare { 2 } else { 0 });
	// Every adapter here reports itself, so each result carries the capability and
	// provenance of the thing that produced it — including the one fact that
	// separates WeftDB from the baselines: whether the requested spline was run.
	let weft_result = run_profile(&WeftAdapter::new(), &profile, cli.reps).await.map_err(|e| anyhow::anyhow!("WeftDB benchmark run failed: {e}"))?;
	results.push(weft_result);
	// `--stored`: the same profile served from a `SegmentStore` (sealed before timing), so
	// the gap to the line above is the cost of interpolating on read from storage.
	if cli.switches.stored {
		let stored = run_profile(&StoredWeftAdapter::new(), &profile, cli.reps).await.map_err(|e| anyhow::anyhow!("stored WeftDB benchmark run failed: {e}"))?;
		results.push(stored);
	}
	if cli.switches.compare {
		let linear = run_profile(&BaselineLinearAdapter::new(), &profile, cli.reps).await.map_err(|e| anyhow::anyhow!("linear baseline run failed: {e}"))?;
		results.push(linear);
		let forward_fill = run_profile(&ForwardFillAdapter::new(), &profile, cli.reps).await.map_err(|e| anyhow::anyhow!("forward-fill baseline run failed: {e}"))?;
		results.push(forward_fill);
	}

	let metadata = RunMetadata::capture(rfc3339_now()).with_engine(Some(engine));
	let report = BenchReport::with_results(metadata, results);
	finish(&cli, &report)
}

/// Run the point-lookup workload: build a seeded [`PointLookupProfile`] from the
/// point-lookup CLI knobs, seal a columnar segment, time WeftDB's streaming point read
/// (`read_segment_point` / `read_segment_points`), and persist the report.
///
/// This is the storage-backed sibling of the interpolation path — it has no
/// analytic ground truth (a lookup returns the stored value), so the report carries
/// no accuracy, only latency, throughput, and the north-star storage estimate.
fn run_point_lookup_workload(cli: &Cli) -> anyhow::Result<ExitCode> {
	let profile_name = cli.name.clone().unwrap_or_else(|| if cli.corpus_switches.irregular { "point-lookup-irregular".to_string() } else { "point-lookup-regular".to_string() });
	let params = PointLookupParams { seed: cli.seed, point_count: cli.pl_rows, query_count: cli.pl_queries, regular: !cli.corpus_switches.irregular, absent_fraction: cli.pl_absent, mode: cli.pl_mode, rows_per_page: cli.pl_rows_per_page };
	let profile = PointLookupProfile::new(profile_name, params);
	let result = if let Some(path) = &cli.csv.point_lookup {
		// A real corpus: the same lookup engine, queries drawn from the loaded timestamps.
		let load_start = std::time::Instant::now();
		let (timestamps, values) = load_csv_corpus(path, cli.csv.value_column, cli.csv.skip_rows, cli.pl_rows)?;
		let generation_ns = u64::try_from(load_start.elapsed().as_nanos()).unwrap_or(u64::MAX);
		run_point_lookup_on(&profile, &timestamps, &values, weft_physical_type::TimeUnit::Seconds, generation_ns, cli.reps)
	} else {
		run_point_lookup(&profile, cli.reps)
	}
	.map_err(|e| anyhow::anyhow!("point-lookup benchmark run failed: {e}"))?;
	let metadata = RunMetadata::capture(rfc3339_now());
	let report = BenchReport::with_results(metadata, vec![result]);
	finish(cli, &report)
}

/// Run the range-fetch workload: build a seeded [`RangeFetchProfile`] from the
/// range-fetch CLI knobs, seal a columnar segment, time WeftDB's windowed range read
/// (`read_segment_range`), and persist the report.
///
/// Like the point-lookup workload it is storage-backed with no analytic ground
/// truth (a range read materializes stored rows), so the report carries latency,
/// throughput, and the storage estimate but no accuracy.
fn run_range_fetch_workload(cli: &Cli) -> anyhow::Result<ExitCode> {
	let profile_name = cli.name.clone().unwrap_or_else(|| if cli.corpus_switches.irregular { "range-fetch-irregular".to_string() } else { "range-fetch-regular".to_string() });
	let params = RangeFetchParams { seed: cli.seed, point_count: cli.rf_rows, window_rows: cli.rf_window, window_count: cli.rf_windows, regular: !cli.corpus_switches.irregular, rows_per_page: cli.rf_rows_per_page };
	let profile = RangeFetchProfile::new(profile_name, params);
	let result = if let Some(path) = &cli.csv.range_fetch {
		// A real corpus: the same windowed-read engine, windows drawn from the loaded timestamps.
		let load_start = std::time::Instant::now();
		let (timestamps, values) = load_csv_corpus(path, cli.csv.value_column, cli.csv.skip_rows, cli.rf_rows)?;
		let generation_ns = u64::try_from(load_start.elapsed().as_nanos()).unwrap_or(u64::MAX);
		run_range_fetch_on(&profile, &timestamps, &values, weft_physical_type::TimeUnit::Seconds, generation_ns, cli.reps)
	} else {
		run_range_fetch(&profile, cli.reps)
	}
	.map_err(|e| anyhow::anyhow!("range-fetch benchmark run failed: {e}"))?;
	let metadata = RunMetadata::capture(rfc3339_now());
	let report = BenchReport::with_results(metadata, vec![result]);
	finish(cli, &report)
}

/// Run the compression workload: build a seeded [`CompressionProfile`] from the
/// compression CLI knobs, seal a columnar segment, time a full decode, and persist
/// the report (headline: realized bytes/point + compression ratio + decode
/// throughput). No analytic ground truth — correctness is an exact decode round-trip.
fn run_compression_workload(cli: &Cli) -> anyhow::Result<ExitCode> {
	if let Some(path) = &cli.csv.compression {
		// A real corpus: same workload, loaded rows instead of a seeded shape.
		let load_start = std::time::Instant::now();
		let (timestamps, values) = load_csv_corpus(path, cli.csv.value_column, cli.csv.skip_rows, cli.comp_rows)?;
		let generation_ns = u64::try_from(load_start.elapsed().as_nanos()).unwrap_or(u64::MAX);
		let profile_name = cli.name.clone().unwrap_or_else(|| format!("compression-csv-{}", path.file_stem().map_or_else(|| "corpus".into(), |s| s.to_string_lossy())));
		let run = CorpusRun { name: &profile_name, seed: 0, unit: weft_physical_type::TimeUnit::Seconds, generation_ns };
		let result = run_compression_on(&run, &timestamps, &values, cli.reps).map_err(|e| anyhow::anyhow!("compression benchmark run failed: {e}"))?;
		let metadata = RunMetadata::capture(rfc3339_now());
		let report = BenchReport::with_results(metadata, vec![result]);
		return finish(cli, &report);
	}
	let profile_name = cli.name.clone().unwrap_or_else(|| format!("compression-{}", cli.comp_shape.as_str()));
	let params = CompressionParams { seed: cli.seed, point_count: cli.comp_rows, regular: !cli.corpus_switches.irregular, value_shape: cli.comp_shape };
	let profile = CompressionProfile::new(profile_name, params);
	let result = run_compression(&profile, cli.reps).map_err(|e| anyhow::anyhow!("compression benchmark run failed: {e}"))?;
	let metadata = RunMetadata::capture(rfc3339_now());
	let report = BenchReport::with_results(metadata, vec![result]);
	finish(cli, &report)
}

/// Run the downsample workload: build a seeded [`DownsampleProfile`] from the
/// downsample CLI knobs, generate a dense series, and time WeftDB's canonical reduction
/// (`weft-reduce`) into grid-aligned buckets. No analytic ground truth — correctness
/// is that the reduction is total (the bucket counts sum to the input size).
fn run_downsample_workload(cli: &Cli) -> anyhow::Result<ExitCode> {
	let profile_name = profile_name(cli, "downsample");
	// A preset sizes the series, but only where the caller left the knob at its default: an
	// explicit --ds-points is a measurement choice, not an omission.
	let params = DownsampleParams { seed: cli.seed, point_count: cli.ds_points, input_stride_secs: cli.ds_stride, bucket_resolution: cli.ds_bucket, aggregations: cli.ds_aggs.clone(), parallel_chunks: cli.ds_parallel, value_decimals: cli.ds_decimals, scaled: cli.corpus_switches.ds_scaled };
	let profile = DownsampleProfile::new(profile_name, params);
	let result = if let Some(path) = &cli.csv.downsample {
		// A real series: the same reduction engine over loaded rows (epoch seconds, exact decimals).
		let load_start = std::time::Instant::now();
		let (timestamps, values) = load_csv_corpus(path, cli.csv.value_column, cli.csv.skip_rows, cli.ds_points)?;
		let points = timestamps.iter().zip(values).map(|(&t, value)| chrono::DateTime::from_timestamp(t, 0).map(|timestamp| splimes::Point { timestamp, value }).ok_or_else(|| anyhow::anyhow!("epoch {t} is out of range"))).collect::<anyhow::Result<Vec<_>>>()?;
		let generation_ns = u64::try_from(load_start.elapsed().as_nanos()).unwrap_or(u64::MAX);
		run_downsample_on(&profile, &points, generation_ns, cli.reps)
	} else {
		run_downsample(&profile, cli.reps)
	}
	.map_err(|e| anyhow::anyhow!("downsample benchmark run failed: {e}"))?;
	let metadata = RunMetadata::capture(rfc3339_now());
	let report = BenchReport::with_results(metadata, vec![result]);
	finish(cli, &report)
}

/// Run the gap-fill workload: generate a seeded series with outages, then time the
/// bucketed query that reduces it and fills the empty buckets (`weft_reduce::fill`),
/// scoring the filled buckets against the generator's clean signal.
fn run_gap_fill_workload(cli: &Cli) -> anyhow::Result<ExitCode> {
	let profile_name = profile_name(cli, "gap-fill");
	// A preset sizes the series, but only where the caller left the knob at its default: an
	// explicit --gf-points is a measurement choice, not an omission.
	let profile = GapFillProfile::new(profile_name, GapFillParams { seed: cli.seed, ..cli.gap_fill.clone() });
	let result = if let Some(path) = &cli.csv.gap_fill {
		// A real series: the same outages cut from loaded rows, scored against the real values.
		let load_start = std::time::Instant::now();
		let (timestamps, values) = load_csv_corpus(path, cli.csv.value_column, cli.csv.skip_rows, cli.gap_fill.point_count)?;
		let series = timestamps.iter().zip(values).map(|(&t, value)| chrono::DateTime::from_timestamp(t, 0).map(|timestamp| splimes::Point { timestamp, value }).ok_or_else(|| anyhow::anyhow!("epoch {t} is out of range"))).collect::<anyhow::Result<Vec<_>>>()?;
		let corpus = profile.cut(series)?;
		run_gap_fill_on(&profile, &corpus, u64::try_from(load_start.elapsed().as_nanos()).unwrap_or(u64::MAX), cli.reps)
	} else {
		run_gap_fill(&profile, cli.reps)
	}
	.map_err(|e| anyhow::anyhow!("gap-fill benchmark run failed: {e}"))?;
	let metadata = RunMetadata::capture(rfc3339_now());
	let report = BenchReport::with_results(metadata, vec![result]);
	finish(cli, &report)
}

/// The profile name a run is filed under: `--name` wins, otherwise the workload's own name with
/// the `--scale` preset appended when one was given.
///
/// The suffix is the point: `compare` matches runs by profile name, so a gap-fill at 3 300 points
/// and one at 486 660 would otherwise be filed as the same measurement and scored as a regression.
/// Workloads a preset does not size carry no suffix, because there is nothing there to record.
fn profile_name(cli: &Cli, workload: &str) -> String {
	cli.name.clone().unwrap_or_else(|| cli.scale.map_or_else(|| workload.to_string(), |preset| format!("{workload}-{}", preset.as_str())))
}

/// Run the block-missingness workload: generate the seeded (series x block) grid and time the
/// block-aligned scan over it.
fn run_sparse_workload(cli: &Cli) -> anyhow::Result<ExitCode> {
	// The generated name carries the grid, because that is what the report records as the shape
	// of a run: two runs named `sparse` with different densities are not the same measurement,
	// and `compare` would happily match them. `--name` still overrides.
	let profile_name = cli.name.clone().unwrap_or_else(|| {
		let grid = format!("sparse-{}x{}x{}-d{}", cli.sparse.series.max(1), cli.sparse.blocks.max(1), cli.sparse.rows_per_block.max(1), cli.sparse.density_percent.clamp(1, 100));
		match cli.scale {
			Some(preset) => format!("{grid}-{}", preset.as_str()),
			None => grid,
		}
	});
	let profile = SparseProfile::new(profile_name, &SparseParams { seed: cli.seed, ..cli.sparse.clone() });
	println!("grid   : {} series x {} blocks of {} rows, {}% present", profile.params.series, profile.params.blocks, profile.params.rows_per_block, profile.params.density_percent);
	let result = run_sparse(&profile, cli.reps).map_err(|e| anyhow::anyhow!("block-missingness benchmark run failed: {e}"))?;
	println!("holes  : {:.1}% of the grid's values absent; {} block aggregates per scan", result.dataset.missingness_fraction * 100.0, result.dataset.output_points);
	let metadata = RunMetadata::capture(rfc3339_now());
	let report = BenchReport::with_results(metadata, vec![result]);
	finish(cli, &report)
}

/// Run the GPU memory-stability workload: start the GPU with the requested pool cap, run the
/// rounds of mixed-size GPU interpolations, and report the pool's behaviour.
fn run_gpu_memory_workload(cli: &Cli) -> anyhow::Result<ExitCode> {
	let profile_name = cli.name.clone().unwrap_or_else(|| "gpu-memory".to_string());
	let profile = weft_bench::gpu_memory::GpuMemoryProfile::new(profile_name, weft_bench::gpu_memory::GpuMemoryParams { seed: cli.seed, ..cli.gpu_memory.clone() });
	let engine = weft_bench::gpu_memory::start_gpu(&profile)?;
	println!("engine: GPU {}", engine.describe_gpu().unwrap_or_default());
	let result = weft_bench::gpu_memory::run_gpu_memory(&profile).map_err(|e| anyhow::anyhow!("gpu-memory benchmark run failed: {e}"))?;
	if let Some(pool) = &result.gpu_pool {
		println!("gpu pool: cap {} MiB; created {} ({} after round 1), reused {}, evicted {}; idle peak {} MiB (round 1) / {} MiB (later), final {} MiB; stable: {}", pool.max_pool_bytes >> 20, pool.created, pool.created_after_first_round, pool.reused, pool.evicted, pool.peak_idle_bytes_first_round >> 20, pool.peak_idle_bytes_later >> 20, pool.final_idle_bytes >> 20, pool.stable);
		if let Some(d) = &pool.device_memory {
			println!("device memory: {} rounds in {} s, {} samples; allocated peak {} MiB (round 1) / {} MiB (later), final {} MiB allocated / {} MiB reserved; growth (leak): {}", pool.rounds, d.elapsed_secs, d.samples, d.peak_allocated_bytes_first_round >> 20, d.peak_allocated_bytes_later >> 20, d.final_allocated_bytes >> 20, d.final_reserved_bytes >> 20, d.allocated_growth);
			for t in &d.smi {
				println!("nvidia-smi gpu {}: {} samples, memory.used trend {:?} MiB; growth: {}", t.gpu_index, t.samples, t.memory_used_trend_mib, t.growth);
			}
		}
	}
	let metadata = RunMetadata::capture(rfc3339_now()).with_engine(Some(engine));
	let report = BenchReport::with_results(metadata, vec![result]);
	finish(cli, &report)
}

/// Run the GPU economics workload (roadmap 5.5): the cold-start and no-adapter children first,
/// then start the GPU here and run the fallback and contention lanes, one report per lane.
fn run_gpu_economics_workload(cli: &Cli) -> anyhow::Result<ExitCode> {
	use weft_bench::gpu_economics as ge;
	let profile_name = cli.name.clone().unwrap_or_else(|| "gpu-economics".to_string());
	let profile = ge::GpuEconomicsProfile::new(profile_name, ge::GpuEconomicsParams { seed: cli.seed, ..cli.gpu_economics.clone() });
	let ms = |ns: u64| std::time::Duration::from_nanos(ns).as_secs_f64() * 1e3;
	let mut code = ExitCode::SUCCESS;
	let mut write = |metadata: &RunMetadata, result: BenchResult| -> anyhow::Result<()> {
		println!("economics {:<36}: {:>5} samples  p50 {:>10.3} ms p95 {:>10.3} ms p99 {:>10.3} ms  {:>14.0} pts/s  {}", result.profile, result.reps, ms(result.latency.p50_ns), ms(result.latency.p95_ns), ms(result.latency.p99_ns), result.throughput_points_per_sec, if result.correctness.passed() { "PASS" } else { "FAIL" });
		if finish(cli, &BenchReport::with_results(metadata.clone(), vec![result]))? != ExitCode::SUCCESS {
			code = ExitCode::FAILURE;
		}
		Ok(())
	};
	let baseline = ge::sample_baseline(&profile.params);
	let exe = std::env::current_exe().map_err(|e| anyhow::anyhow!("cannot find this executable for the child processes: {e}"))?;
	let child_metadata = RunMetadata::capture(rfc3339_now());
	ge::run_child_lanes(&profile, &exe, |r| write(&child_metadata, r))?;
	let engine = match ge::start_gpu() {
		Ok(engine) => {
			println!("engine: GPU {}", engine.describe_gpu().unwrap_or_default());
			Some(engine)
		}
		Err(e) => {
			eprintln!("gpu-economics: GPU lanes skipped: {e}");
			None
		}
	};
	let metadata = RunMetadata::capture(rfc3339_now()).with_engine(engine.clone());
	ge::run_in_process_lanes(&profile, engine.is_some(), &baseline, |r| write(&metadata, r)).map_err(|e| anyhow::anyhow!("gpu-economics run failed: {e}"))?;
	Ok(code)
}

/// Run the ingest workload: load one column of a UCI household-power file,
/// ingest it into a fresh `SegmentStore` in batches, and persist the report.
/// The load time is charged to setup (never to latency); the aspect name is
/// the column name lowercased, because the store refuses uppercase in a new
/// aspect name, and the aspect is declared as an exact scaled-integer column
/// at the loader's measured decimal scale (see [`weft_bench::ingest`]).
async fn run_ingest_workload(cli: &Cli) -> anyhow::Result<ExitCode> {
	let uci_path = cli.uci.as_ref().expect("ingest mode requires --uci");
	let load_start = std::time::Instant::now();
	let corpus = load_uci_corpus(uci_path, &cli.uci_column, cli.ingest_rows).map_err(|e| anyhow::anyhow!("cannot load UCI corpus {}: {e:#}", uci_path.display()))?;
	let generation_ns = u64::try_from(load_start.elapsed().as_nanos()).unwrap_or(u64::MAX);
	println!("uci      : {} rows loaded from {} (column {}, {} rows seen, {} missing, scale {})", corpus.values.len(), uci_path.display(), corpus.column, corpus.rows_seen, corpus.rows_missing, corpus.decimal_scale);
	let aspect = cli.uci_column.to_ascii_lowercase();
	let profile_name = cli.name.clone().unwrap_or_else(|| format!("ingest-{aspect}"));
	let profile = IngestProfile::new(profile_name, aspect, cli.ingest_batch);
	if !cli.ingest_growth.is_empty() {
		// One report per checkpoint, written as the stage ends, as every other workload writes one
		// result per file: `compare` matches runs by profile name, a manifest grades one result's
		// measures, and a curve stopped short keeps the stages it finished.
		let metadata = RunMetadata::capture(rfc3339_now());
		let mut code = ExitCode::SUCCESS;
		run_ingest_growth(&profile, weft_bench::ingest::LaneCorpus { timestamps: &corpus.timestamps, values: &corpus.values, value_scale: corpus.decimal_scale, missingness_fraction: corpus.missingness_fraction(), generation_ns }, &cli.ingest_growth, |result| {
			if let Some(g) = &result.growth {
				println!("growth   : {:>14} rows  {:>12.0} rows/s  batch p50 {:>9.3} ms p99 {:>9.3} ms  {:>8} segments  {:.3} B/pt  {}", g.rows_total, result.throughput_points_per_sec, std::time::Duration::from_nanos(result.latency.p50_ns).as_secs_f64() * 1e3, std::time::Duration::from_nanos(result.latency.p99_ns).as_secs_f64() * 1e3, g.segments, g.bytes_per_point, if result.correctness.passed() { "PASS" } else { "FAIL" });
			}
			if finish(cli, &BenchReport::with_results(metadata.clone(), vec![result]))? != ExitCode::SUCCESS {
				code = ExitCode::FAILURE;
			}
			Ok(())
		})
		.await
		.map_err(|e| anyhow::anyhow!("ingest growth run failed: {e}"))?;
		return Ok(code);
	}
	if cli.ingest_online > 0 {
		let params = OnlineParams { rows: cli.ingest_online_rows.unwrap_or(corpus.values.len() as u64), readers: cli.ingest_online, window_rows: cli.ingest_online_window, seed: cli.seed };
		let result = run_ingest_online(&profile, &corpus.timestamps, &corpus.values, corpus.decimal_scale, corpus.missingness_fraction(), generation_ns, params).await.map_err(|e| anyhow::anyhow!("online ingest run failed: {e}"))?;
		if let Some(o) = &result.online {
			let ms = |ns: u64| std::time::Duration::from_nanos(ns).as_secs_f64() * 1e3;
			println!("online   : {} rows, {} readers x {}-row windows", o.rows, o.readers, o.window_rows);
			println!("ingest   : {:>12.0} rows/s alone  {:>12.0} rows/s with queries", o.ingest_alone_rows_per_sec, result.throughput_points_per_sec);
			println!("queries  : during ingest {:>8} (p50 {:>8.3} ms p99 {:>8.3} ms)  idle {:>8} (p50 {:>8.3} ms p99 {:>8.3} ms)  {} mismatched, {} failed", result.reps, ms(result.latency.p50_ns), ms(result.latency.p99_ns), o.idle_queries, ms(o.idle_p50_ns), ms(o.idle_p99_ns), o.mismatched_queries, o.failed_queries);
			if let Some(error) = &o.first_error {
				println!("first failure: {error}");
			}
		}
		return finish(cli, &BenchReport::with_results(RunMetadata::capture(rfc3339_now()), vec![result]));
	}
	if cli.compressed_query > 0 {
		let params = CompressedQueryParams { rows: cli.compressed_query_rows.unwrap_or(corpus.values.len() as u64), queries: cli.compressed_query, seed: cli.seed, compact_to: cli.compressed_query_compact };
		let metadata = RunMetadata::capture(rfc3339_now());
		let ms = |ns: u64| std::time::Duration::from_nanos(ns).as_secs_f64() * 1e3;
		let mut code = ExitCode::SUCCESS;
		run_compressed_query(&profile, weft_bench::ingest::LaneCorpus { timestamps: &corpus.timestamps, values: &corpus.values, value_scale: corpus.decimal_scale, missingness_fraction: corpus.missingness_fraction(), generation_ns }, params, |result| {
			if let Some(q) = &result.compressed_query {
				println!("cq {:>4}  : {:>9} rows/window  in-store p50 {:>9.3} ms p99 {:>9.3} ms  decode p50 {:>9.3} ms p99 {:>9.3} ms  {:>6.2}x  {:>7} segments  {:.3} B/pt  {}", q.window, q.window_rows, ms(result.latency.p50_ns), ms(result.latency.p99_ns), ms(q.decode_p50_ns), ms(q.decode_p99_ns), q.speedup_p50, q.segments, q.bytes_per_point, if result.correctness.passed() { "PASS" } else { "FAIL" });
			}
			if finish(cli, &BenchReport::with_results(metadata.clone(), vec![result]))? != ExitCode::SUCCESS {
				code = ExitCode::FAILURE;
			}
			Ok(())
		})
		.await
		.map_err(|e| anyhow::anyhow!("compressed-query run failed: {e}"))?;
		return Ok(code);
	}
	if cli.corpus_switches.crash_matrix {
		return run_crash_matrix(cli, &profile, &corpus).await;
	}
	if !cli.failure.is_empty() {
		return run_failures(cli, &profile, &corpus).await;
	}
	if cli.query_mix > 0 {
		let params = weft_bench::QueryMixParams { rows: cli.query_mix_rows.unwrap_or(corpus.values.len() as u64), ops: cli.query_mix, range_rows: cli.query_mix_range, weights: cli.query_mix_weights, seed: cli.seed };
		let metadata = RunMetadata::capture(rfc3339_now());
		let mut code = ExitCode::SUCCESS;
		weft_bench::run_query_mix(&profile, weft_bench::ingest::LaneCorpus { timestamps: &corpus.timestamps, values: &corpus.values, value_scale: corpus.decimal_scale, missingness_fraction: corpus.missingness_fraction(), generation_ns }, params, |result| {
			let ms = |ns: u64| std::time::Duration::from_nanos(ns).as_secs_f64() * 1e3;
			println!("mix {:<24}: {:>8} ops  {:>12} rows  p50 {:>9.3} ms p99 {:>9.3} ms  {}", result.profile, result.reps, result.dataset.output_points, ms(result.latency.p50_ns), ms(result.latency.p99_ns), if result.correctness.passed() { "PASS" } else { "FAIL" });
			// One report per lane, as the compressed-query run writes one per window size.
			if finish(cli, &BenchReport::with_results(metadata.clone(), vec![result]))? != ExitCode::SUCCESS {
				code = ExitCode::FAILURE;
			}
			Ok(())
		})
		.await
		.map_err(|e| anyhow::anyhow!("query-mix run failed: {e}"))?;
		return Ok(code);
	}
	if let Some(rows) = cli.analytics_rows {
		let rows = usize::try_from(rows)?.min(corpus.values.len());
		let params = AnalyticsParams { rows, tail_rows: cli.analytics_tail.map_or(rows / 10, |t| usize::try_from(t).unwrap_or(usize::MAX)), batch_size: cli.analytics_batch, reps: cli.reps };
		let result = run_analytics_pipeline(&profile, &corpus.timestamps, &corpus.values, corpus.missingness_fraction(), generation_ns, params).await.map_err(|e| anyhow::anyhow!("analytics pipeline run failed: {e}"))?;
		if let Some(a) = &result.analytics {
			let ms = |ns: u64| std::time::Duration::from_nanos(ns).as_secs_f64() * 1e3;
			println!("analytics: {} rows ({} held back for the incremental run), batch {}, {} reps", a.rows, a.tail_rows, a.batch_size, result.reps);
			println!("stages   : capture {:.1} ms  prepare {:.1} ms  patterns {:.1} ms  events {:.1} ms  correlate {:.1} ms  signals {:.1} ms  incremental {:.1} ms", ms(a.capture_ns), ms(a.prepare_ns), ms(a.patterns_ns), ms(a.events_ns), ms(a.correlate_ns), ms(a.signals_ns), ms(a.incremental_ns));
			println!("outputs  : {} patterns, {} signals; peaks {}/{} valleys {}/{} (found/expected)", a.patterns, a.signals, a.peaks_found, a.peaks_expected, a.valleys_found, a.valleys_expected);
		}
		return finish(cli, &BenchReport::with_results(RunMetadata::capture(rfc3339_now()), vec![result]));
	}
	let result = run_ingest_on(&profile, &corpus.timestamps, &corpus.values, corpus.decimal_scale, corpus.missingness_fraction(), generation_ns, cli.reps).await.map_err(|e| anyhow::anyhow!("ingest benchmark run failed: {e}"))?;
	let metadata = RunMetadata::capture(rfc3339_now());
	let report = BenchReport::with_results(metadata, vec![result]);
	finish(cli, &report)
}

/// Run the fan-out workload: measure the cost of reading across many tagged series.
async fn run_fan_out_workload(cli: &Cli) -> anyhow::Result<ExitCode> {
	let steps: Vec<usize> = cli.fo_series_steps.split(',').map(|s| s.trim().parse::<usize>().map_err(|_| anyhow::anyhow!("--fo-series-steps must be comma-separated integers, got {cli:?}"))).collect::<Result<Vec<_>, _>>()?;
	anyhow::ensure!(!steps.is_empty(), "at least one series-count step is required");
	let params = FanOutParams { seed: cli.seed, series_steps: steps, rows_per_series: cli.fo_rows_per_series, read_window_ns: cli.fo_read_window_secs * 1_000_000_000 };
	let results = run_fan_out(&params, cli.reps).await?;
	let metadata = RunMetadata::capture(rfc3339_now());
	let report = BenchReport::with_results(metadata, results);
	finish(cli, &report)
}

/// Run the crash matrix (D-S21, SOA-9 `crash_kill9`): every failure test at
/// every matrix seed, one report per cell, its profile naming the failure and
/// the seed. One report each, as `--failure` and the query mix write, because
/// a run manifest grades one result: several results in one report repeat
/// every measure name, and the manifest refuses that. The exit is the matrix's
/// verdict — non-zero when any cell's gate failed — so a scripted caller gates
/// on the exit code, and the per-cell lines below are the matrix itself, not a
/// summary of it.
async fn run_crash_matrix(cli: &Cli, profile: &IngestProfile, corpus: &weft_bench::UciCorpus) -> anyhow::Result<ExitCode> {
	let uci = cli.uci.clone().ok_or_else(|| anyhow::anyhow!("--crash-matrix needs --uci"))?;
	let params = weft_bench::failure::FailureParams { uci, column: cli.uci_column.clone(), corpus_rows: cli.ingest_rows, rows: cli.failure_rows, tagged_rows: cli.failure_tagged_rows, reps: cli.failure_reps, compact_to: cli.failure_compact_to, kill_within: std::time::Duration::from_millis(cli.failure_kill_within_ms), seed: cli.seed, exe: std::env::current_exe()? };
	let seeds: Vec<u64> = (0..cli.crash_matrix_seeds as u64).map(|offset| cli.seed.wrapping_add(offset)).collect();
	let metadata = RunMetadata::capture(rfc3339_now());
	let cells = weft_bench::crash_matrix::run_matrix(profile, &corpus.timestamps, &corpus.values, corpus.decimal_scale, &params, &seeds).await.map_err(|e| anyhow::anyhow!("crash matrix failed to run: {e:#}"))?;
	let ms = |ns: u64| std::time::Duration::from_nanos(ns).as_secs_f64() * 1e3;
	for cell in &cells {
		println!("crash-matrix {:<16} seed {}: {} reps  reopen p50 {:>9.3} ms max {:>9.3} ms  {}", cell.failure.as_str(), cell.seed, cell.result.reps, ms(cell.result.latency.p50_ns), ms(cell.result.latency.max_ns), if cell.passed() { "PASS" } else { "FAIL" });
	}
	let mut code = ExitCode::SUCCESS;
	for cell in cells {
		let mut result = cell.result;
		result.profile = format!("{}-seed{}", result.profile, cell.seed);
		if finish(cli, &BenchReport::with_results(metadata.clone(), vec![result]))? != ExitCode::SUCCESS {
			code = ExitCode::FAILURE;
		}
	}
	Ok(code)
}

/// Persist a completed report (JSON, and optionally HTML) and print the summary,
/// returning the process exit code. Shared by every workload path so a write
/// failure always surfaces as a non-zero exit and the summary/artifact layout is
/// identical regardless of workload.
/// `--failure`: each failure test in turn, one report each (#147).
async fn run_failures(cli: &Cli, profile: &IngestProfile, corpus: &weft_bench::UciCorpus) -> anyhow::Result<ExitCode> {
	let uci = cli.uci.clone().ok_or_else(|| anyhow::anyhow!("--failure needs --uci"))?;
	let params = weft_bench::failure::FailureParams { uci, column: cli.uci_column.clone(), corpus_rows: cli.ingest_rows, rows: cli.failure_rows, tagged_rows: cli.failure_tagged_rows, reps: cli.failure_reps, compact_to: cli.failure_compact_to, kill_within: std::time::Duration::from_millis(cli.failure_kill_within_ms), seed: cli.seed, exe: std::env::current_exe()? };
	let metadata = RunMetadata::capture(rfc3339_now());
	let mut code = ExitCode::SUCCESS;
	for &failure in &cli.failure {
		let result = weft_bench::failure::run_failure(failure, profile, &corpus.timestamps, &corpus.values, corpus.decimal_scale, &params).await.map_err(|e| anyhow::anyhow!("failure test {} failed to run: {e:#}", failure.as_str()))?;
		let ms = |ns: u64| std::time::Duration::from_nanos(ns).as_secs_f64() * 1e3;
		println!("failure {:<16}: {} reps  reopen p50 {:>9.3} ms max {:>9.3} ms  {}", failure.as_str(), result.reps, ms(result.latency.p50_ns), ms(result.latency.max_ns), if result.correctness.passed() { "PASS" } else { "FAIL" });
		if finish(cli, &BenchReport::with_results(metadata.clone(), vec![result]))? != ExitCode::SUCCESS {
			code = ExitCode::FAILURE;
		}
	}
	Ok(code)
}

fn finish(cli: &Cli, report: &BenchReport) -> anyhow::Result<ExitCode> {
	// The artifact name tags every adapter in the report (e.g. `weftdb+baseline-linear`)
	// so a comparison and a solo run never collide on disk.
	let adapter_tag = report.results.iter().map(|r| r.adapter.as_str()).collect::<Vec<_>>().join("+");

	// Persist before printing so a write failure surfaces as a non-zero exit even
	// if the summary already streamed.
	let out_path = cli.out_dir.join(default_filename(&report.results[0].profile, &adapter_tag));
	report.write_json(&out_path).map_err(|e| anyhow::anyhow!("cannot write report to {}: {e}", out_path.display()))?;

	// Optionally also emit a human-readable HTML view of the same results,
	// co-located with the JSON artifact (same stem, `.html`).
	let html_path = if cli.outputs.html {
		let path = cli.out_dir.join(default_html_filename(&report.results[0].profile, &adapter_tag));
		report.write_html(&path).map_err(|e| anyhow::anyhow!("cannot write HTML report to {}: {e}", path.display()))?;
		Some(path)
	} else {
		None
	};

	// And optionally the flat results table (same stem, `.parquet`), one row per result.
	let parquet_path = if cli.outputs.parquet {
		let path = out_path.with_extension("parquet");
		weft_bench::parquet_report::write_parquet(report, &path)?;
		Some(path)
	} else {
		None
	};

	// And any other surfaces (same stem, `.md`, `.csv`, `.prom`).
	let mut export_paths = Vec::new();
	for &format in &cli.exports {
		let path = out_path.with_extension(format.extension());
		std::fs::write(&path, weft_bench::export::render(report, format)).map_err(|e| anyhow::anyhow!("cannot write {}: {e}", path.display()))?;
		export_paths.push(path);
	}

	// The manifest is written last so it can hash the report as it now sits on disk, and refused
	// rather than saved if it does not verify against what was just written.
	let manifest_path = if cli.outputs.manifest {
		let path = manifest_path_for(&out_path);
		let command_line: Vec<String> = std::env::args().collect();
		let manifest = RunManifest::capture(report, &out_path, &command_line, &cli.labels, cli.claim.as_deref()).map_err(|e| anyhow::anyhow!("cannot capture a run manifest for {}: {e}", out_path.display()))?;
		manifest.write_to(&path).map_err(|e| anyhow::anyhow!("cannot write run manifest to {}: {e}", path.display()))?;
		Some(path)
	} else {
		None
	};

	print_summary(report, &out_path);
	if let Some(path) = &manifest_path {
		println!("  run manifest : {}", path.display());
		if let Ok(id) = weft_bench::manifest::run_id(path) {
			println!("  run id       : {id}");
		}
	}
	if let Some(path) = &html_path {
		println!("  html report  : {}", path.display());
	}
	for path in &export_paths {
		println!("  also written : {}", path.display());
	}
	if let Some(path) = &parquet_path {
		println!("  parquet table: {}", path.display());
	}

	// The run is honest about its own verdict: a correctness failure is a non-zero
	// exit so a CI / scripted caller can gate on it.
	Ok(if report.is_publishable() { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

/// The manifest path for a report: same directory, same stem, `.manifest.json`.
///
/// The report's own name is `<profile>__<adapters>.json`, so the manifest's stem strip in
/// [`RunManifest::report_path`] recovers the report from either file alone.
/// Run the benchmark once per knob value, each in `out_dir/<knob>=<value>`, then write the curves
/// to `out_dir/sweep.json` and `sweep.md`. Exits non-zero if a run failed or a result failed its gate.
fn sweep_runs(knob: &str, values: &[String], out_dir: &Path, args: &[String]) -> ExitCode {
	let result = (|| -> anyhow::Result<ExitCode> {
		let exe = std::env::current_exe()?;
		let mut runs = Vec::with_capacity(values.len());
		let mut code = ExitCode::SUCCESS;
		for value in values {
			let dir = out_dir.join(format!("{}={value}", knob.trim_start_matches('-')));
			std::fs::create_dir_all(&dir)?;
			let mut command = std::process::Command::new(&exe);
			command.args(args).arg("--out-dir").arg(&dir);
			if knob == weft_bench::sweep::THREADS_KNOB {
				command.env("RAYON_NUM_THREADS", value);
			} else {
				command.arg(knob).arg(value);
			}
			eprintln!("{PROG}: sweep {knob}={value} -> {}", dir.display());
			if !command.status()?.success() {
				eprintln!("{PROG}: sweep {knob}={value}: the run failed; its results, if any, are still laid out");
				code = ExitCode::FAILURE;
			}
			let mut reports = Vec::new();
			let mut paths: Vec<PathBuf> = std::fs::read_dir(&dir)?.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.extension().is_some_and(|x| x == "json") && !p.to_string_lossy().ends_with(".manifest.json")).collect();
			paths.sort();
			for path in paths {
				reports.push(serde_json::from_slice::<BenchReport>(&std::fs::read(&path)?).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?);
			}
			runs.push((value.clone(), reports));
		}
		let sweep = weft_bench::sweep::Sweep::from_runs(knob, args, &runs);
		std::fs::write(out_dir.join("sweep.json"), serde_json::to_vec_pretty(&sweep)?)?;
		std::fs::write(out_dir.join("sweep.md"), sweep.to_markdown())?;
		for curve in &sweep.curves {
			println!("{:<40} knee {}", format!("{} ({})", curve.profile, curve.workload), curve.knee.as_deref().unwrap_or("none in range"));
		}
		println!("sweep: {}", out_dir.join("sweep.md").display());
		Ok(if sweep.all_passed() { code } else { ExitCode::FAILURE })
	})();
	result.unwrap_or_else(|e| {
		eprintln!("{PROG}: sweep failed: {e:#}");
		ExitCode::FAILURE
	})
}

/// Render the report at `path` as `format`, to `out` or standard output.
fn export_report(path: &Path, format: weft_bench::export::Format, out: Option<&Path>) -> ExitCode {
	let result = (|| -> anyhow::Result<()> {
		let report: BenchReport = serde_json::from_slice(&std::fs::read(path)?).map_err(|e| anyhow::anyhow!("{} is not a weft-bench report: {e}", path.display()))?;
		let text = weft_bench::export::render(&report, format);
		match out {
			Some(out) => std::fs::write(out, text)?,
			None => print!("{text}"),
		}
		Ok(())
	})();
	result.map_or_else(
		|e| {
			eprintln!("{PROG}: export failed: {e:#}");
			ExitCode::FAILURE
		},
		|()| ExitCode::SUCCESS,
	)
}

fn manifest_path_for(report_path: &Path) -> PathBuf {
	let stem = report_path.file_stem().map_or_else(|| "run".to_string(), |stem| stem.to_string_lossy().into_owned());
	report_path.with_file_name(format!("{stem}.manifest.json"))
}

/// `weft-bench combine`: pool separate runs into one report, then manifest it.
///
/// Unless `no_manifest`, every run must have a manifest beside it that verifies apart from
/// advisories, and all of them must name this binary's own clean source revision: the combined
/// manifest is captured by this binary, so it may only vouch for runs this build produced.
fn combine_runs(runs: &[PathBuf], out: &Path, no_manifest: bool) -> ExitCode {
	let result = (|| -> anyhow::Result<ExitCode> {
		if !no_manifest {
			let build = weft_bench::manifest::BuildFacts::capture();
			let this = build.git_sha().filter(|_| build.git_dirty() == Some(false)).ok_or_else(|| anyhow::anyhow!("this binary records no clean source revision, so it cannot vouch for the runs (pass --no-manifest for runs that back no claim)"))?;
			for run in runs {
				let path = manifest_path_for(run);
				let manifest = RunManifest::read(&path).map_err(|e| anyhow::anyhow!("run {} has no readable manifest at {}: {e}", run.display(), path.display()))?;
				let verdict = manifest.verify(&path);
				if let Some(defect) = verdict.defects().first() {
					anyhow::bail!("the manifest of run {} does not verify: {defect}", run.display());
				}
				anyhow::ensure!(manifest.sources.git_sha.as_deref() == Some(this) && manifest.sources.git_dirty == Some(false), "run {} was built from {}{}, this binary from {this}: rerun it with this build", run.display(), manifest.sources.git_sha.as_deref().unwrap_or("an unrecorded revision"), if manifest.sources.git_dirty == Some(false) { "" } else { " (modified)" });
			}
		}
		let combined = weft_bench::combine::combine(&weft_bench::combine::read_reports(runs)?)?;
		combined.write_json(out).map_err(|e| anyhow::anyhow!("cannot write the combined report to {}: {e}", out.display()))?;
		let manifest_path = if no_manifest {
			None
		} else {
			let path = manifest_path_for(out);
			let command_line: Vec<String> = std::env::args().collect();
			let manifest = RunManifest::capture(&combined, out, &command_line, &[], None).map_err(|e| anyhow::anyhow!("cannot capture a manifest for {}: {e}", out.display()))?;
			manifest.write_to(&path).map_err(|e| anyhow::anyhow!("cannot write the combined manifest to {}: {e}", path.display()))?;
			Some(path)
		};
		print_summary(&combined, out);
		for result in &combined.results {
			if let Some(between) = &result.between_run {
				println!("  {} / {}: {} runs, p50 {} ms, spread {:.1}%{}", result.profile, result.adapter, between.runs, between.run_p50_ns.iter().map(|ns| format!("{:.3}", ms(*ns))).collect::<Vec<_>>().join(" / "), between.p50_spread * 100.0, if between.digests_agree { "" } else { ", ANSWERS DIFFER" });
			}
		}
		if let Some(path) = manifest_path {
			println!("  run manifest : {}", path.display());
			if let Ok(id) = weft_bench::manifest::run_id(&path) {
				println!("  run id       : {id}");
			}
		}
		Ok(if combined.is_publishable() { ExitCode::SUCCESS } else { ExitCode::FAILURE })
	})();
	result.unwrap_or_else(|error| {
		eprintln!("{PROG}: {error:#}");
		ExitCode::FAILURE
	})
}

/// `weft-bench verify`: re-check a manifest against the report it points at.
///
/// Exits non-zero when the manifest does not verify, and prints every problem rather than the
/// first — a gate that reports one problem per run turns a review into a loop. `--accept-advisories`
/// tolerates the two problems that describe the tree the binary was built from (no recorded
/// revision, a modified tree) instead of the record itself, which is what a development run wants.
fn verify_manifest(path: &Path, accept_advisories: bool) -> ExitCode {
	let manifest = match RunManifest::read(path) {
		Ok(manifest) => manifest,
		Err(error) => {
			eprintln!("{PROG}: {error}");
			return ExitCode::FAILURE;
		}
	};
	let verdict = manifest.verify(path);
	let shown: Vec<&Problem> = if accept_advisories { verdict.problems.iter().filter(|problem| problem.is_defect()).collect() } else { verdict.problems.iter().collect() };
	println!("manifest   : {}", path.display());
	println!("run        : {} @ {}", manifest.sources.git_sha.as_deref().unwrap_or("source unrecorded"), manifest.generated_at);
	println!("toolchain  : rustc {} / {} / opt-level {}", manifest.provenance.build.rustc.as_deref().unwrap_or("?"), manifest.provenance.build.target.as_deref().unwrap_or("?"), manifest.provenance.build.opt_level.as_deref().unwrap_or("?"));
	println!("report     : {} ({} bytes, sha256 {})", manifest.sources.report, manifest.sources.report_bytes, &manifest.sources.report_sha256[..manifest.sources.report_sha256.len().min(12)]);
	println!("grade      : {} results, {} publishable, {} reference-grade measures", manifest.grade.result_count, manifest.grade.publishable_count, manifest.grade.measures.len());
	if let Some(claim) = &manifest.claim {
		println!("claim      : {claim}");
	}
	if shown.is_empty() {
		println!("verdict    : VERIFIED ({} headline measures)", manifest.grade.measures.iter().filter(|measure| measure.headline).count());
		return ExitCode::SUCCESS;
	}
	println!("verdict    : NOT VERIFIED ({} problem(s))", shown.len());
	for problem in &shown {
		println!("  - {problem}");
	}
	if accept_advisories && shown.len() != verdict.problems.len() {
		println!("  ({} advisory problem(s) accepted by --accept-advisories)", verdict.problems.len() - shown.len());
	}
	ExitCode::FAILURE
}

/// Compare two stored benchmark reports and exit non-zero when the candidate regressed.
///
/// The exit code is the whole point for a nightly job: `0` means nothing got measurably worse,
/// `1` means it did (under `--strict`, including a move that is beyond the threshold but still
/// inside the noise). A refusal to compare at all is also a failure, because a nightly that
/// silently compared nothing would report success forever.
fn compare_runs(baseline: &Path, candidate: &Path, threshold_pct: f64, ignore_provenance: bool, strict: bool, json: Option<&Path>, markdown: Option<&Path>) -> ExitCode {
	let (Some(baseline_report), Some(candidate_report)) = (read_report_or_fail(baseline), read_report_or_fail(candidate)) else {
		return ExitCode::FAILURE;
	};
	let comparison = match weft_bench::compare::compare_reports(&baseline_report, &candidate_report, threshold_pct, ignore_provenance) {
		Ok(comparison) => comparison,
		Err(error) => {
			eprintln!("{PROG}: {error}");
			return ExitCode::FAILURE;
		}
	};
	println!("baseline   : {}", baseline.display());
	println!("candidate  : {}", candidate.display());
	println!("threshold  : {}% and disjoint bootstrap intervals", weft_bench::compare::format_pct(threshold_pct));
	println!("tally      : {}", comparison.tally());
	for workload in &comparison.workloads {
		if workload.verdict == weft_bench::compare::Verdict::Flat {
			continue;
		}
		println!("  {} -> {}", workload.key, workload.verdict);
		for metric in &workload.metrics {
			if metric.verdict == weft_bench::compare::Verdict::Flat {
				continue;
			}
			println!("    {:<26} {:>14.0} -> {:<14.0} {:+7.1}%  {:<13} {}", metric.metric, metric.baseline, metric.candidate, metric.change_pct, weft_bench::compare::noise_label(metric.noise), metric.verdict);
		}
	}
	for key in &comparison.only_in_baseline {
		println!("  only in baseline : {key}");
	}
	for key in &comparison.only_in_candidate {
		println!("  only in candidate: {key}");
	}
	if let Some(path) = json {
		if let Err(error) = std::fs::write(path, comparison.to_json().expect("a comparison always serialises")) {
			eprintln!("{PROG}: cannot write the verdict to {}: {error}", path.display());
			return ExitCode::FAILURE;
		}
		println!("verdict    : {}", path.display());
	}
	// Same verdict, same numbers, for a job summary or a notes page. Written from the same
	// `Comparison`, so the table and the exit code cannot disagree.
	if let Some(path) = markdown {
		if let Err(error) = std::fs::write(path, comparison.to_markdown()) {
			eprintln!("{PROG}: cannot write the verdict to {}: {error}", path.display());
			return ExitCode::FAILURE;
		}
		println!("verdict    : {}", path.display());
	}
	if comparison.workloads.is_empty() {
		// Name the real problem: the gate failed because it compared nothing, not because a
		// number moved. Renamed workloads, a changed shape and a changed seed all look like this.
		println!("verdict    : NO WORKLOADS PAIRED ({} baseline, {} candidate result(s))", comparison.workloads.len() + comparison.only_in_baseline.len(), comparison.workloads.len() + comparison.only_in_candidate.len());
		return ExitCode::FAILURE;
	}
	if comparison.failed(strict) {
		println!("verdict    : REGRESSED");
		return ExitCode::FAILURE;
	}
	println!("verdict    : OK");
	ExitCode::SUCCESS
}

// -------------------------------------------------------------------------
// Soak-run subcommand
// -------------------------------------------------------------------------

/// Parse `weft-bench soak-run --name <NAME> --seed <SEED> --duration-secs <N>`
/// `--ticks <N> --window-ticks <N> --out-dir <DIR> --report <PATH> --honesty <PATH>`.
fn parse_soak_run_args(args: impl IntoIterator<Item = String>) -> Result<Command, String> {
	let (mut name, mut seed, mut duration_secs, mut ticks, mut window_ticks) = (None, None, None, None, None);
	let (mut out_dir, mut report, mut honesty) = (None, None, None);
	let mut tokens = args.into_iter();
	while let Some(token) = tokens.next() {
		match token.as_str() {
			"-h" | "--help" => return Ok(Command::Help),
			"--name" => name = Some(tokens.next().ok_or("--name needs a value")?),
			"--seed" => {
				let val = tokens.next().ok_or("--seed needs a value")?;
				seed = Some(parse_seed(&val)?);
			}
			"--duration-secs" => {
				let val = tokens.next().ok_or("--duration-secs needs a value")?;
				duration_secs = Some(val.parse::<u64>().map_err(|_| format!("--duration-secs: expected a number, got `{val}`"))?);
			}
			"--ticks" => {
				let val = tokens.next().ok_or("--ticks needs a value")?;
				ticks = Some(val.parse::<u64>().map_err(|_| format!("--ticks: expected a number, got `{val}`"))?);
			}
			"--window-ticks" => {
				let val = tokens.next().ok_or("--window-ticks needs a value")?;
				window_ticks = Some(val.parse::<u64>().map_err(|_| format!("--window-ticks: expected a number, got `{val}`"))?);
			}
			"--out-dir" => out_dir = Some(PathBuf::from(tokens.next().ok_or("--out-dir needs a path")?)),
			"--report" => report = Some(PathBuf::from(tokens.next().ok_or("--report needs a path")?)),
			"--honesty" => honesty = Some(PathBuf::from(tokens.next().ok_or("--honesty needs a path")?)),
			other => return Err(format!("unknown flag `{other}` for `soak-run`")),
		}
	}
	let name = name.ok_or("soak-run needs --name")?;
	let seed = seed.ok_or("soak-run needs --seed")?;
	let duration_secs = duration_secs.ok_or("soak-run needs --duration-secs")?;
	let ticks = ticks.ok_or("soak-run needs --ticks")?;
	let window_ticks = window_ticks.ok_or("soak-run needs --window-ticks")?;
	let out_dir = out_dir.ok_or("soak-run needs --out-dir")?;
	let report = report.ok_or("soak-run needs --report")?;
	let honesty = honesty.ok_or("soak-run needs --honesty")?;
	Ok(Command::SoakRun { name, seed, duration_secs, ticks, window_ticks, out_dir, report, honesty })
}

/// Parse `weft-bench soak-compare <PREVIOUS.json> <CURRENT.json>`.
fn parse_soak_compare_args(args: impl IntoIterator<Item = String>) -> Result<Command, String> {
	let (mut previous, mut current): (Option<PathBuf>, Option<PathBuf>) = (None, None);
	let (mut markdown, mut json): (Option<PathBuf>, Option<PathBuf>) = (None, None);
	let mut tokens = args.into_iter();
	while let Some(token) = tokens.next() {
		match token.as_str() {
			"-h" | "--help" => return Ok(Command::Help),
			"--markdown" => markdown = Some(PathBuf::from(tokens.next().ok_or("--markdown needs a path")?)),
			"--json" => json = Some(PathBuf::from(tokens.next().ok_or("--json needs a path")?)),
			other if other.starts_with('-') => return Err(format!("unknown flag `{other}` for `soak-compare`")),
			other => {
				if previous.is_none() {
					previous = Some(PathBuf::from(other));
				} else if current.is_none() {
					current = Some(PathBuf::from(other));
				} else {
					return Err(format!("unexpected argument `{other}`; soak-compare takes two report paths"));
				}
			}
		}
	}
	let (Some(previous), Some(current)) = (previous, current) else {
		return Err("soak-compare needs two report paths: soak-compare <PREVIOUS.json> <CURRENT.json>".to_string());
	};
	Ok(Command::SoakCompare { previous, current, markdown, json })
}

/// Where a soak run writes its three artefacts.
///
/// Grouped into a single argument rather than kept as three parameters: the eight-parameter form of
/// [`run_soak`] tripped `clippy::too_many_arguments`, and the three paths are never meaningful apart
/// — a run that writes a report but no honesty section is not a run this tool recognises.
struct SoakOutput {
	/// Directory created if absent, and the location the two files are written under.
	out_dir: PathBuf,
	/// The machine-readable [`SoakReport`](weft_bench::soak_report::SoakReport).
	report: PathBuf,
	/// The honesty section, written beside the report.
	honesty: PathBuf,
}

/// Deadline at which tick `tick` (0-based) of a paced soak starts (SOA-17B):
/// `start + tick * (duration_secs / ticks)`, so ticks are spread evenly over
/// the planned duration — tick 0 at `start`, the last tick one interval
/// before the planned end. The caller sleeps only the remaining time and
/// never sleeps past a deadline a slow tick already passed (see
/// [`sleep_until`]). Computed in integer nanoseconds so no float cast is
/// needed (this binary forbids `clippy::pedantic`, which denies them).
fn soak_tick_deadline(start: Instant, duration_secs: u64, ticks: u64, tick: u64) -> Instant {
	debug_assert!(ticks > 0, "a paced soak needs at least one tick");
	let nanos = u128::from(duration_secs) * 1_000_000_000 * u128::from(tick) / u128::from(ticks);
	start + Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

/// Sleep until `deadline`, or return immediately when it already passed
/// (SOA-17B). A slow tick never makes a later tick sleep backwards: the run
/// falls behind its schedule instead of compounding the delay.
fn sleep_until(deadline: Instant) {
	let now = Instant::now();
	if deadline > now {
		std::thread::sleep(deadline - now);
	}
}

/// Run a time-boxed soak and produce a `SoakReport`.
fn run_soak(name: &str, seed: u64, duration_secs: u64, ticks: u64, _window_ticks: u64, output: &SoakOutput) -> ExitCode {
	let config = match weft_bench::soak::SoakConfig::new(name.to_string(), "nightly profile".to_string(), seed, duration_secs) {
		Ok(c) => c,
		Err(e) => {
			eprintln!("{PROG}: soak-run: failed to create config: {e:#}");
			return ExitCode::FAILURE;
		}
	};
	let metadata = weft_bench::report::RunMetadata::capture(rfc3339_now());
	let mut harness = weft_bench::soak::SoakHarness::new(config, metadata);
	if let Err(e) = harness.start() {
		eprintln!("{PROG}: soak-run: failed to start harness: {e:#}");
		return ExitCode::FAILURE;
	}
	// Pace the ticks to the clock (SOA-17B): before this slice the loop ran
	// `ticks` bare counter increments with no sleep, so a "~10 h" soak
	// (36000 s / 36000 ticks) finished in about a second and carried no
	// endurance coverage. Each tick now starts at its scheduled instant,
	// one `duration_secs / ticks` interval apart; a slow tick is never
	// followed by a catch-up sleep. The loop then sleeps out the remainder
	// of the planned duration (the last tick starts one interval before the
	// end), so the run occupies the full duration and the elapsed
	// wall-clock the harness records at `finish` covers it. The TTL lane
	// below runs after that sleep, so it only adds to the elapsed time.
	let start = Instant::now();
	for tick in 0..ticks {
		sleep_until(soak_tick_deadline(start, duration_secs, ticks, tick));
		if let Err(e) = harness.record_step() {
			eprintln!("{PROG}: soak-run: step failed: {e:#}");
			return ExitCode::FAILURE;
		}
	}
	if ticks > 0 {
		sleep_until(start + Duration::from_secs(duration_secs));
	}

	// Drive the TTL lane (SOA-15, part 2): open a temp store with a configured TTL,
	// ingest rows that straddle the expiry cutoff, run sweep + purge, and record
	// the outcome on the verdict.
	let ttl_secs = 3600u64;
	let now_ns = match SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
		Ok(d) => d.as_nanos().try_into().unwrap_or(i64::MAX),
		Err(e) => {
			eprintln!("{PROG}: soak-run: clock error before TTL lane: {e:#}");
			return ExitCode::FAILURE;
		}
	};
	// `run_soak` is synchronous and runs before `main`'s own runtime exists, so the
	// lane gets a current-thread runtime here: the same sync-to-async bridge `main`
	// uses for the failure-matrix child. Calling an `async fn` without `block_on`
	// would build a future and drop it, and the lane would never run.
	let ttl_verdict = match tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(anyhow::Error::from).and_then(|rt| rt.block_on(weft_bench::soak_ttl::run_ttl_lane(ttl_secs, now_ns))) {
		Ok(v) => v,
		Err(e) => {
			eprintln!("{PROG}: soak-run: TTL lane failed: {e:#}");
			return ExitCode::FAILURE;
		}
	};
	if let Err(e) = harness.record_ttl_verdict(ttl_verdict) {
		eprintln!("{PROG}: soak-run: failed to record TTL verdict: {e:#}");
		return ExitCode::FAILURE;
	}

	if let Err(e) = harness.finish() {
		eprintln!("{PROG}: soak-run: failed to finish harness: {e:#}");
		return ExitCode::FAILURE;
	}
	let run = harness.run_record();

	// Build the report
	let report_data = weft_bench::soak_report::SoakReport::evaluate(
		run,
		run.oracle.as_ref(),
		run.derived.as_ref(),
		run.backup.as_ref(),
		None,       // contamination
		None,       // flush_check
		Vec::new(), // hook_windows
		ticks,
		ticks * 4, // progress_new_sealed
		1,
		1,
		1,
		1, // min floors at default
	);

	// Write report JSON
	let json = match report_data.to_json() {
		Ok(j) => j,
		Err(e) => {
			eprintln!("{PROG}: soak-run: failed to serialize report: {e:#}");
			return ExitCode::FAILURE;
		}
	};
	if let Err(e) = std::fs::create_dir_all(&output.out_dir) {
		eprintln!("{PROG}: soak-run: failed to create output directory: {e:#}");
		return ExitCode::FAILURE;
	}
	if let Err(e) = std::fs::write(&output.report, &json) {
		eprintln!("{PROG}: soak-run: failed to write report: {e:#}");
		return ExitCode::FAILURE;
	}
	println!("{}: soak report written to {}", PROG, output.report.display());

	// Write honesty section
	if let Err(e) = std::fs::write(&output.honesty, &report_data.honesty) {
		eprintln!("{PROG}: soak-run: failed to write honesty section: {e:#}");
		return ExitCode::FAILURE;
	}
	println!("{}: honesty section written to {}", PROG, output.honesty.display());

	println!("{}: soak-run complete: {} ticks, overall outcome: {:?}", PROG, ticks, report_data.slo.outcome);

	ExitCode::SUCCESS
}

/// Compare two soak reports and produce a `SoakComparison`.
fn compare_soak(previous: &Path, current: &Path, markdown: Option<&Path>, json: Option<&Path>) -> ExitCode {
	fn read_soak_report(path: &Path) -> Option<weft_bench::soak_report::SoakReport> {
		let data = match std::fs::read_to_string(path) {
			Ok(d) => d,
			Err(e) => {
				eprintln!("{PROG}: cannot read soak report {}: {e}", path.display());
				return None;
			}
		};
		match serde_json::from_str(&data) {
			Ok(report) => Some(report),
			Err(e) => {
				eprintln!("{PROG}: cannot parse soak report {}: {e}", path.display());
				None
			}
		}
	}

	let (Some(prev_report), Some(curr_report)) = (read_soak_report(previous), read_soak_report(current)) else {
		return ExitCode::FAILURE;
	};

	let comparison = weft_bench::soak_compare::compare_soak_reports(&prev_report, &curr_report, weft_bench::soak_compare::DEFAULT_METRIC_TOLERANCES);

	println!("previous    : {}", previous.display());
	println!("current     : {}", current.display());
	println!("regression  : {}", if comparison.has_regression { "YES" } else { "no" });
	println!("drift warns : {}", if comparison.has_drift_warning { "yes" } else { "no" });
	println!("summary     : {}", comparison.summary);

	if comparison.has_regression {
		println!("Regressed rules:");
		for rc in &comparison.rule_changes {
			if rc.change == weft_bench::soak_compare::OutcomeChange::PassToFail {
				println!("  {} ({:?} -> {:?})", rc.rule_id, rc.previous, rc.current);
			}
		}
	}

	if let Some(path) = json {
		if let Err(e) = std::fs::write(path, serde_json::to_string_pretty(&comparison).expect("a comparison always serialises")) {
			eprintln!("{PROG}: cannot write the verdict to {}: {e}", path.display());
			return ExitCode::FAILURE;
		}
		println!("verdict    : {}", path.display());
	}
	if let Some(path) = markdown {
		if let Err(e) = std::fs::write(path, comparison.to_markdown()) {
			eprintln!("{PROG}: cannot write the verdict to {}: {e}", path.display());
			return ExitCode::FAILURE;
		}
		println!("verdict    : {}", path.display());
	}

	if comparison.has_regression {
		eprintln!("{PROG}: SOAK COMPARISON: regression detected — a rule that previously passed now fails");
		return ExitCode::FAILURE;
	}
	// A refused comparison is not a clean pass. Rule outcomes were still checked
	// (that is why a regression above outranks this), but no drift figure exists,
	// and the soak nightly ends its comparison step with this exit code: exiting
	// success here would print "OK" over the absence of a check.
	if let Some(refusal) = comparison.refusal() {
		eprintln!("{PROG}: SOAK COMPARISON: metric drift was not compared — {}; rule outcomes above still stand", refusal.message());
		return ExitCode::FAILURE;
	}
	println!("{PROG}: soak-compare: OK");
	ExitCode::SUCCESS
}

fn read_report_or_fail(path: &Path) -> Option<weft_bench::report::BenchReport> {
	match weft_bench::compare::read_report(path) {
		Ok(report) => Some(report),
		Err(error) => {
			eprintln!("{PROG}: {error}");
			None
		}
	}
}

/// Print a concise human-readable summary of a report, one block per adapter.
fn print_summary(report: &BenchReport, out_path: &std::path::Path) {
	println!("Weft-Bench run complete");
	let first = &report.results[0];
	println!("  profile      : {}", first.profile);
	println!("  workload     : {}", first.workload);
	// Surface the captured CPU model when available (the full hardware block —
	// cores, RAM — lands in the artifact and the HTML report).
	if let Some(cpu) = &report.metadata.cpu_model {
		println!("  cpu          : {cpu}");
	}
	// How the interpolation backends were chosen (interpolation workloads only).
	if let Some(engine) = &report.metadata.engine {
		println!("  engine       : {}; {}", engine.describe_calibration(), engine.describe_thresholds());
		if let Some(gpu) = engine.describe_gpu() {
			println!("  gpu          : {gpu}");
		}
	}
	// Synthetic runs record which analytic ground-truth shape was generated; a
	// line-protocol run has none, so the line is skipped.
	if let Some(shape) = first.dataset.signal_shape {
		println!("  signal shape : {shape:?}");
	}
	println!("  reps         : {}", first.reps);
	for r in &report.results {
		let l = &r.latency;
		println!("  --- {} ---", r.adapter);
		println!("    input points : {}", r.dataset.input_points);
		println!("    output points: {}", r.dataset.output_points);
		println!("    latency (ms) : p50={:.3} p95={:.3} p99={:.3} mean={:.3}", ms(l.p50_ns), ms(l.p95_ns), ms(l.p99_ns), ms(l.mean_ns));
		if let Some(split) = &r.cold_warm {
			let ratio = split.first_rep_ratio().map_or_else(String::new, |x| format!(" ({x:.2}x the warm p50)"));
			println!("    first rep    : {:.3} ms{ratio}; warm p50={:.3} over {} reps", ms(split.first_rep_ns), ms(split.warm.p50_ns), split.warm.count);
		}
		println!("    throughput   : {:.0} points/sec", r.throughput_points_per_sec);
		println!("    correctness  : {}", if r.correctness.passed() { "PASS" } else { "FAIL" });
		// Accuracy is present only for a synthetic profile (known ground truth);
		// a line-protocol source has none, so the line is simply skipped.
		if let Some(a) = &r.accuracy {
			println!("    accuracy     : rmse={:.4} mae={:.4} max={:.4} bias={:+.4}", a.rmse, a.mae, a.max_abs_error, a.bias);
		}
		// Storage is the north-star cost term (and the compression workload's headline):
		// the realized value codec, the value-column compression ratio (realized /
		// naive fixed-width), and total bytes/point. Present once the run estimates it.
		if let Some(s) = &r.storage {
			let ratio = if s.estimated_value_bytes > 0 { weft_bench::num::usize_to_f64(s.realized_value_bytes) / weft_bench::num::usize_to_f64(s.estimated_value_bytes) } else { 1.0 };
			println!("    storage      : codec={}{} ratio={ratio:.3} val={:.2} total={:.2} B/pt", s.value_codec, if s.is_exact { "" } else { "*" }, s.bytes_per_point, s.total_bytes_per_point);
		}
	}
	// When the run carries accuracy (synthetic mode), name the quality winner so a
	// comparison report answers "which method recovered the signal best?" at a glance.
	if let Some(best) = report.most_accurate() {
		if let Some(a) = &best.accuracy {
			println!("  most accurate: {} (rmse={:.4})", best.adapter, a.rmse);
		}
	}
	println!("  publishable  : {}", if report.is_publishable() { "yes" } else { "no" });
	println!("  report       : {}", out_path.display());
}

/// Nanoseconds rendered as fractional milliseconds for display.
fn ms(ns: u64) -> f64 {
	weft_bench::num::u64_to_f64(ns) / 1e6
}

/// Derive a profile name from the input file stem, e.g. `cpu-usage.lp` →
/// `cpu-usage`. Falls back to `line-protocol` when the path has no usable stem.
fn derive_profile_name(input: &std::path::Path) -> String {
	input.file_stem().and_then(|s| s.to_str()).map_or_else(|| "line-protocol".to_string(), ToString::to_string)
}

/// The real-corpus CSV knobs shared by the storage workloads: one optional CSV file per
/// workload, plus the value column and head skip they share (see `load_csv_corpus`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct CsvKnobs {
	/// `--comp-csv`: compression workload corpus (`--comp-rows` caps it).
	compression: Option<PathBuf>,
	/// `--pl-csv`: point-lookup corpus (`--pl-rows` caps it).
	point_lookup: Option<PathBuf>,
	/// `--rf-csv`: range-fetch corpus (`--rf-rows` caps it).
	range_fetch: Option<PathBuf>,
	/// `--ds-csv`: downsample series (`--ds-points` caps it).
	downsample: Option<PathBuf>,
	/// `--gf-csv`: gap-fill series to cut outages from (`--gf-points` caps it).
	gap_fill: Option<PathBuf>,
	/// `--csv-value-col`: 0-based column holding the value.
	value_column: usize,
	/// `--csv-skip`: data rows skipped after the header.
	skip_rows: usize,
}

impl Default for CsvKnobs {
	fn default() -> Self {
		Self { compression: None, point_lookup: None, range_fetch: None, downsample: None, gap_fill: None, value_column: 1, skip_rows: 0 }
	}
}

impl CsvKnobs {
	/// Every flag this group owns.
	const FLAGS: [&'static str; 7] = ["--comp-csv", "--pl-csv", "--rf-csv", "--ds-csv", "--gf-csv", "--csv-value-col", "--csv-skip"];

	/// Apply one of [`Self::FLAGS`] with its value.
	fn set(&mut self, flag: &str, value: String) -> Result<(), String> {
		match flag {
			"--comp-csv" => self.compression = Some(PathBuf::from(value)),
			"--pl-csv" => self.point_lookup = Some(PathBuf::from(value)),
			"--rf-csv" => self.range_fetch = Some(PathBuf::from(value)),
			"--ds-csv" => self.downsample = Some(PathBuf::from(value)),
			"--gf-csv" => self.gap_fill = Some(PathBuf::from(value)),
			"--csv-value-col" => self.value_column = value.parse().map_err(|_| "invalid --csv-value-col (expected a 0-based column index)".to_string())?,
			"--csv-skip" => self.skip_rows = value.parse().map_err(|_| "invalid --csv-skip (expected a row count)".to_string())?,
			other => return Err(format!("unknown CSV flag `{other}`")),
		}
		Ok(())
	}
}

/// The parsed, validated run configuration.
///
/// The input source is exactly one of two modes: a line-protocol file
/// (`input` + `field`) or the seeded `synthetic` generator. Synthetic mode is the
/// only one with a known analytic ground truth, so it is the only one that yields
/// accuracy metrics.
// One field per on/off command-line flag; an enum per flag would only rename them.
#[derive(Debug, Clone, PartialEq)]
struct Cli {
	/// Path to the `.lp` / TSBS line-protocol input file (line-protocol mode).
	input: Option<PathBuf>,
	/// Numeric field to project onto the interpolated series (line-protocol mode).
	field: Option<String>,
	/// Which input mode / workload was selected.
	mode: InputMode,
	/// Compression mode: rows sealed into the segment (the stored corpus size).
	comp_rows: usize,
	/// Compression mode: the value-column shape (which codec regime to exercise).
	comp_shape: ValueShape,
	/// The real-corpus CSV knobs shared by the storage workloads (`--comp-csv`, `--pl-csv`,
	/// `--rf-csv`, `--ds-csv`, `--csv-value-col`, `--csv-skip`).
	csv: CsvKnobs,
	/// Downsample mode: input sample count.
	ds_points: usize,
	/// Downsample mode: input sample spacing, in seconds.
	ds_stride: i64,
	/// Downsample mode: bucket resolution the series is reduced to.
	ds_bucket: Resolution,
	/// Downsample mode: the reductions computed per bucket.
	ds_aggs: Vec<Aggregation>,
	/// Reduce in this many parallel chunks (partial reductions merged); 1 = serial.
	ds_parallel: usize,
	/// Downsample mode: decimal places of the generated values; `None` = the exact
	/// binary expansion (`--ds-decimals full`).
	ds_decimals: Option<u32>,
	/// Gap-fill mode: the workload knobs (the seed comes from `--seed`).
	gap_fill: GapFillParams,
	/// Block-missingness mode: the workload knobs (the seed comes from `--seed`).
	sparse: SparseParams,
	/// Size preset from `--scale`; `None` leaves every size knob exactly as given.
	scale: Option<ScalePreset>,
	/// GPU-memory mode: the workload knobs (the seed comes from `--seed`).
	gpu_memory: weft_bench::gpu_memory::GpuMemoryParams,
	/// GPU-economics mode: the workload knobs (the seed comes from `--seed`).
	gpu_economics: weft_bench::gpu_economics::GpuEconomicsParams,
	/// Ingest mode: UCI household-power file to load (`--uci`, required).
	uci: Option<PathBuf>,
	/// Ingest mode: UCI column to project (`--uci-column`).
	uci_column: String,
	/// Ingest mode: data rows examined at most (`--ingest-rows`).
	ingest_rows: usize,
	/// Ingest mode: rows sealed per batch (`--ingest-batch`).
	ingest_batch: usize,
	/// Ingest mode: the growth curve's checkpoints (`--ingest-growth`); empty for a plain ingest.
	ingest_growth: Vec<u64>,
	/// Ingest mode: reader tasks querying while the corpus is sealed (`--ingest-online`); 0 for none.
	ingest_online: usize,
	/// Ingest mode: rows the online run seals (`--ingest-online-rows`); `None` for the corpus once.
	ingest_online_rows: Option<u64>,
	/// Ingest mode: rows per online query (`--ingest-online-window`).
	ingest_online_window: usize,
	/// Ingest mode: queries per window size of a compressed-query run (`--compressed-query`); 0 for none.
	compressed_query: usize,
	/// Ingest mode: rows the compressed-query store holds (`--compressed-query-rows`); `None` for the corpus once.
	compressed_query_rows: Option<u64>,
	/// Ingest mode: compact the compressed-query store to segments of this many rows and ask again
	/// (`--compressed-query-compact`); `None` for no compaction.
	compressed_query_compact: Option<u64>,
	/// Ingest mode: the failure tests to run (`--failure NAME|all`); empty for none.
	failure: Vec<weft_bench::failure::Failure>,
	/// Ingest mode: rows each failure rep's store is fed (`--failure-rows`).
	failure_rows: u64,
	/// Ingest mode: rows each series of a tagged failure test's store is fed
	/// (`--failure-tagged-rows`); `None` for `failure_rows`.
	failure_tagged_rows: Option<u64>,
	/// Ingest mode: failures injected per test (`--failure-reps`).
	failure_reps: usize,
	/// Ingest mode: rows a failure test's compaction coalesces toward (`--failure-compact-to`).
	failure_compact_to: u64,
	/// Ingest mode: upper bound of the seeded delay before a compaction is killed (`--failure-kill-within-ms`).
	failure_kill_within_ms: u64,
	/// Ingest mode: seeds the crash matrix runs, derived from `--seed` (`--crash-matrix-seeds`).
	crash_matrix_seeds: usize,
	/// Ingest mode: operations in a seeded query mix (`--query-mix`); 0 for none.
	query_mix: usize,
	/// Ingest mode: rows the query-mix store starts with (`--query-mix-rows`); `None` for the corpus once.
	query_mix_rows: Option<u64>,
	/// Ingest mode: rows a query-mix range scan reads (`--query-mix-range`).
	query_mix_range: u64,
	/// Ingest mode: the query mix's lane weights (`--query-mix-weights`).
	query_mix_weights: weft_bench::LaneWeights,
	/// Ingest mode: corpus rows an analytics-pipeline run ends with (`--analytics-pipeline`); `None` for none.
	analytics_rows: Option<u64>,
	/// Ingest mode: rows the analytics run holds back for its incremental run (`--analytics-tail`); `None` for a tenth.
	analytics_tail: Option<u64>,
	/// Ingest mode: the analytics pipeline's batch size (`--analytics-batch`).
	analytics_batch: usize,
	/// Point-lookup mode: rows sealed into the segment (the stored corpus size).
	pl_rows: usize,
	/// Point-lookup mode: instants resolved per timed rep (the query batch size).
	pl_queries: usize,
	/// Point-lookup mode: fraction of the query batch made deliberately off-grid.
	pl_absent: f64,
	/// Point-lookup mode: how the query batch is issued (single reads vs one batch).
	pl_mode: LookupMode,
	/// Point-lookup mode: rows per page (`0` = single-block; `>0` = paged segment).
	pl_rows_per_page: usize,
	/// Range-fetch mode: rows sealed into the segment (the stored corpus size).
	rf_rows: usize,
	/// Range-fetch mode: rows spanned by each fetched window (the selectivity).
	rf_window: usize,
	/// Range-fetch mode: number of windows fetched per timed rep.
	rf_windows: usize,
	/// Range-fetch mode: rows per page (`0` = single-block; `>0` = paged segment).
	rf_rows_per_page: usize,
	/// Fan-out mode: series-count ladder rungs as comma-separated integers.
	fo_series_steps: String,
	/// Fan-out mode: rows ingested into each series.
	fo_rows_per_series: usize,
	/// Fan-out mode: read window in seconds (converted to ns internally).
	fo_read_window_secs: i64,
	/// Synthetic generator seed (published for reproducibility).
	seed: u64,
	/// Synthetic post-missingness target sample count.
	points: usize,
	/// Synthetic missingness fraction (`0.0..=1.0`).
	missingness: f64,
	/// Synthetic timestamp jitter fraction (`0.0..=1.0`).
	jitter: f64,
	/// Synthetic additive-noise amplitude (`>= 0`; `0` puts samples on truth).
	noise: f64,
	/// Synthetic mode: decimal places of the generated samples; `None` = exact expansion.
	decimals: Option<u32>,
	/// Analytic shape of the synthetic ground-truth signal.
	shape: SignalShape,
	/// Timestamp precision of the input file.
	precision: TimestampPrecision,
	/// Spline method requested of the adapter.
	spline: Spline,
	/// Output grid resolution.
	resolution: Resolution,
	/// Number of timed repetitions.
	reps: usize,
	/// Directory the JSON report is written under.
	out_dir: PathBuf,
	/// Optional explicit profile name (defaults to the input file stem).
	name: Option<String>,
	/// Also write these surfaces beside the JSON artifact (`--markdown-report`, `--csv-report`, `--prom`).
	exports: Vec<weft_bench::export::Format>,
	/// The claim id this run is evidence for, recorded in the manifest (`--claim`).
	claim: Option<String>,
	/// Operator labels from repeated `--label name=value`, recorded in the manifest.
	labels: Vec<(String, String)>,
	/// The report artifacts written beside the JSON (`--html`, `--parquet`, and the manifest `--no-manifest` turns off).
	outputs: ReportOutputs,
	/// How the run is performed (`--compare`, `--stored`, `--no-gpu-calibrate`).
	switches: RunSwitches,
	/// Corpus and run-shape switches (`--ds-scaled`, `--irregular`, `--crash-matrix`).
	corpus_switches: CorpusSwitches,
}

/// The report artifacts written beside the JSON (`--html`, `--parquet`, and the manifest `--no-manifest` turns off).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReportOutputs {
	/// Also write a human-readable HTML report alongside the JSON artifact.
	html: bool,
	/// Also write the flat Parquet results table beside the JSON artifact.
	parquet: bool,
	/// Also write a run manifest beside the report (`--no-manifest` turns it off). The manifest is
	/// the provenance record a published benchmark claim points at (1.0 plan EVI-3).
	manifest: bool,
}

/// How the run is performed (`--compare`, `--stored`, `--no-gpu-calibrate`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RunSwitches {
	/// Also run the portable baseline suite (linear + forward-fill) and emit a
	/// comparison report.
	compare: bool,
	/// Also run the stored WeftDB adapter: the same reconstruction read back from a
	/// `SegmentStore` the dataset is sealed into before timing.
	stored: bool,
	/// Calibrate the interpolation backends before an interpolation run, as
	/// `weft-server` does at startup (`--no-gpu-calibrate` turns it off).
	gpu_calibrate: bool,
}

/// Corpus and run-shape switches (`--ds-scaled`, `--irregular`, `--crash-matrix`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CorpusSwitches {
	/// Downsample mode: time the integer-native path (`--ds-scaled`).
	ds_scaled: bool,
	/// Storage-workload knob (point-lookup / range-fetch): jittered (irregular)
	/// timestamps instead of a constant-stride regular corpus.
	irregular: bool,
	/// Ingest mode: run the crash matrix (D-S21/SOA-9) instead of one failure test (`--crash-matrix`).
	crash_matrix: bool,
}

/// Which input mode / workload a run drives. Exactly one is selected per
/// invocation (enforced in [`Cli::from_args`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputMode {
	/// Interpolate a numeric field from a line-protocol / TSBS file.
	LineProtocol,
	/// Interpolate the seeded synthetic generator (carries a known ground truth).
	Synthetic,
	/// The storage-backed point-lookup workload (seals a segment, times the read).
	PointLookup,
	/// The storage-backed range-fetch workload (seals a segment, times windowed reads).
	RangeFetch,
	/// The storage-backed compression workload (seals a segment, times a full decode).
	Compression,
	/// The downsample workload (reduces a generated series into grid-aligned buckets).
	Downsample,
	/// The gap-fill workload (a bucketed query that fills the buckets outages left empty).
	GapFill,
	/// The block-missingness workload (a wide table where whole blocks are absent).
	Sparse,
	/// The GPU memory-stability workload (repeated mixed-size GPU interpolations).
	GpuMemory,
	/// The GPU economics workload (cold start, CPU fallback, contention, utilization).
	GpuEconomics,
	/// The ingest workload (EVI-6): load a UCI household-power column and seal
	/// it into a fresh `SegmentStore` in batches, gated on an exact read-back.
	Ingest,
	/// The fan-out workload: measure the cost of reading across many tagged series.
	FanOut,
}

/// What the parsed command line asks the program to do.
#[derive(Debug, Clone, PartialEq)]
enum Command {
	/// Print usage and exit successfully.
	Help,
	/// Run a benchmark with the given configuration. Boxed because [`Cli`] is large
	/// relative to the unit `Help` variant.
	Run(Box<Cli>),
	/// Run a time-boxed soak exercise and produce a `SoakReport`.
	SoakRun { name: String, seed: u64, duration_secs: u64, ticks: u64, window_ticks: u64, out_dir: PathBuf, report: PathBuf, honesty: PathBuf },
	/// Compare two soak reports and produce a `SoakComparison`.
	SoakCompare { previous: PathBuf, current: PathBuf, markdown: Option<PathBuf>, json: Option<PathBuf> },
	/// Verify a run manifest against the report it points at.
	Verify {
		/// The manifest file to check.
		manifest: PathBuf,
		/// Exit zero for a manifest whose only problems are about the tree it was built from
		/// (no recorded revision, a modified tree) rather than about the record itself.
		accept_advisories: bool,
	},
	/// Pool separate runs of one benchmark into one report.
	Combine {
		/// The runs' reports, in run order.
		runs: Vec<PathBuf>,
		/// Where the combined report goes; its manifest goes beside it.
		out: PathBuf,
		/// Skip the provenance check and the combined manifest, for runs that will never back a
		/// claim.
		no_manifest: bool,
	},
	/// Render a stored report as Markdown, CSV or Prometheus text.
	Export {
		/// The report.
		report: PathBuf,
		/// The surface.
		format: weft_bench::export::Format,
		/// Where it goes; standard output when `None`.
		out: Option<PathBuf>,
	},
	/// Run one benchmark once per value of a knob and lay the results out as curves.
	Sweep {
		/// The flag (or `threads`) varied.
		knob: String,
		/// Its values, in order.
		values: Vec<String>,
		/// Where each value's run and the sweep summary go.
		out_dir: PathBuf,
		/// The run's own arguments.
		args: Vec<String>,
	},
	/// Decide whether one saved run is slower than another.
	Compare {
		/// The stored report the candidate is measured against.
		baseline: PathBuf,
		/// The stored report to check.
		candidate: PathBuf,
		/// Percentage a metric must worsen by before the comparison calls it anything.
		threshold_pct: f64,
		/// Compare across operating systems and architectures, with the difference recorded as a
		/// note instead of a refusal.
		ignore_provenance: bool,
		/// Fail on a move that is beyond the threshold but not separated from the noise.
		strict: bool,
		/// Write the machine-readable verdict here instead of only printing the table.
		json: Option<PathBuf>,
		/// Write the same verdict as a markdown table, for a job summary or a notes page.
		markdown: Option<PathBuf>,
	},
}

impl Cli {
	/// Parse a benchmark invocation from raw CLI arguments (already stripped of
	/// the program name).
	///
	/// Accepts both `--key value` and `--key=value` forms. `--input` and
	/// `--field` are required; everything else has a sensible default. Returns
	/// [`Command::Help`] for `-h` / `--help`.
	///
	/// # Errors
	///
	/// Returns a human-readable message for an unknown flag, a flag missing its
	/// value, a malformed enum/number value, or a missing required argument.
	fn from_args(args: impl IntoIterator<Item = String>) -> Result<Command, String> {
		// Subcommands are the first token, and `verify` takes no benchmark flags at all: a
		// verification must be expressible without any of the run's knobs, because the thing being
		// checked is a finished artifact and not a configuration.
		let mut tokens = args.into_iter().peekable();
		if tokens.peek().is_some_and(|token| token == "verify") {
			tokens.next();
			return parse_verify_args(tokens);
		}
		if tokens.peek().is_some_and(|token| token == "compare") {
			tokens.next();
			return parse_compare_args(tokens);
		}
		if tokens.peek().is_some_and(|token| token == "combine") {
			tokens.next();
			return parse_combine_args(tokens);
		}
		if tokens.peek().is_some_and(|token| token == "export") {
			tokens.next();
			let args: Vec<String> = tokens.collect();
			return match &args[..] {
				[report, flag, format] if flag == "--format" => Ok(Command::Export { report: PathBuf::from(report), format: weft_bench::export::Format::parse(format).ok_or_else(|| format!("export --format {format:?}: one of md, csv, prom"))?, out: None }),
				[report, flag, format, out_flag, out] if flag == "--format" && out_flag == "--out" => Ok(Command::Export { report: PathBuf::from(report), format: weft_bench::export::Format::parse(format).ok_or_else(|| format!("export --format {format:?}: one of md, csv, prom"))?, out: Some(PathBuf::from(out)) }),
				_ => Err("usage: weft-bench export REPORT.json --format md|csv|prom [--out FILE]".to_string()),
			};
		}
		if tokens.peek().is_some_and(|token| token == "sweep") {
			tokens.next();
			return parse_sweep_args(tokens);
		}
		if tokens.peek().is_some_and(|token| token == "soak-run") {
			tokens.next();
			return parse_soak_run_args(tokens);
		}
		if tokens.peek().is_some_and(|token| token == "soak-compare") {
			tokens.next();
			return parse_soak_compare_args(tokens);
		}
		Self::parse_run(tokens)
	}

	/// The defaults every run flag starts from, before the arguments are applied.
	fn defaults() -> Self {
		// Synthetic-knob defaults come from the flagship knob set so the CLI never
		// hardcodes a second copy of those constants.
		let defaults = SyntheticParams::default();
		// Storage-workload knob defaults come from the flagship profiles so the CLI
		// never hardcodes a second copy of those constants.
		let pl_defaults = PointLookupParams::default();
		let rf_defaults = RangeFetchParams::default();
		let comp_defaults = CompressionParams::default();
		let ds_defaults = DownsampleParams::default();
		Self {
			outputs: ReportOutputs { html: false, parquet: false, manifest: true },
			switches: RunSwitches { compare: false, stored: false, gpu_calibrate: true },
			corpus_switches: CorpusSwitches { ds_scaled: false, irregular: false, crash_matrix: false },
			input: None,
			field: None,
			mode: InputMode::LineProtocol,
			comp_rows: comp_defaults.point_count,
			comp_shape: comp_defaults.value_shape,
			csv: CsvKnobs::default(),
			ds_points: ds_defaults.point_count,
			ds_stride: ds_defaults.input_stride_secs,
			ds_bucket: ds_defaults.bucket_resolution,
			ds_aggs: ds_defaults.aggregations,
			ds_parallel: ds_defaults.parallel_chunks.max(1),
			ds_decimals: ds_defaults.value_decimals,
			gap_fill: GapFillParams::default(),
			sparse: SparseParams::default(),
			scale: None,
			gpu_memory: weft_bench::gpu_memory::GpuMemoryParams::default(),
			gpu_economics: weft_bench::gpu_economics::GpuEconomicsParams::default(),
			uci: None,
			uci_column: DEFAULT_UCI_COLUMN.to_string(),
			ingest_rows: usize::MAX,
			ingest_batch: DEFAULT_INGEST_BATCH_ROWS,
			ingest_growth: Vec::new(),
			ingest_online: 0,
			ingest_online_rows: None,
			ingest_online_window: 1_440,
			compressed_query: 0,
			compressed_query_rows: None,
			compressed_query_compact: None,
			failure: Vec::new(),
			failure_rows: 1_000_000,
			failure_tagged_rows: None,
			failure_reps: 5,
			failure_compact_to: 65_536,
			failure_kill_within_ms: 2_000,
			crash_matrix_seeds: 3,
			query_mix: 0,
			query_mix_rows: None,
			query_mix_range: 1_440,
			query_mix_weights: weft_bench::LaneWeights::default(),
			analytics_rows: None,
			analytics_tail: None,
			analytics_batch: 1_440,
			pl_rows: pl_defaults.point_count,
			pl_queries: pl_defaults.query_count,
			pl_absent: pl_defaults.absent_fraction,
			pl_mode: pl_defaults.mode,
			pl_rows_per_page: pl_defaults.rows_per_page,
			rf_rows: rf_defaults.point_count,
			rf_window: rf_defaults.window_rows,
			rf_windows: rf_defaults.window_count,
			rf_rows_per_page: rf_defaults.rows_per_page,
			fo_series_steps: "1,10,100,1000".to_string(),
			fo_rows_per_series: 1_000,
			fo_read_window_secs: 1_000,
			seed: defaults.seed,
			points: defaults.input_points,
			missingness: defaults.missingness_fraction,
			jitter: defaults.jitter_fraction,
			noise: defaults.noise_amplitude,
			decimals: defaults.value_decimals,
			shape: defaults.signal_shape,
			precision: TimestampPrecision::Nanoseconds,
			spline: Spline::Cubic,
			resolution: Resolution::Seconds,
			reps: 10,
			out_dir: PathBuf::from("reports").join("json"),
			name: None,
			exports: Vec::new(),
			claim: None,
			labels: Vec::new(),
		}
	}

	/// Parse the flags of a benchmark run (no subcommand).
	fn parse_run(args: impl IntoIterator<Item = String>) -> Result<Command, String> {
		let mut cli = Self::defaults();
		// The workload-mode flags given; exactly one may be (`select_workload_mode`).
		let mut modes = Vec::new();
		let mut iter = args.into_iter();
		while let Some(token) = iter.next() {
			// Split `--key=value` once; otherwise treat the next token as the value.
			let (key, inline) = match token.split_once('=') {
				Some((k, v)) => (k.to_string(), Some(v.to_string())),
				None => (token.clone(), None),
			};

			// A small helper to obtain the value for a flag, preferring an inline
			// `=value` and otherwise consuming the next token.
			let mut take_value = |k: &str| -> Result<String, String> {
				if let Some(v) = inline.clone() {
					return Ok(v);
				}
				iter.next().ok_or_else(|| format!("flag `{k}` requires a value"))
			};

			if let Some(command) = cli.apply_flag(&key, &mut modes, &mut take_value)? {
				return Ok(command);
			}
		}
		cli.finish(&modes)
	}

	/// Apply one flag (or the bare input path); `Some` when the flag is a command of its own.
	fn apply_flag(&mut self, key: &str, modes: &mut Vec<InputMode>, take_value: &mut impl FnMut(&str) -> Result<String, String>) -> Result<Option<Command>, String> {
		match key {
			"-h" | "--help" => return Ok(Some(Command::Help)),
			"-i" | "--input" => self.input = Some(PathBuf::from(take_value(key)?)),
			"-f" | "--field" => self.field = Some(take_value(key)?),
			"-s" | "--synthetic" => modes.push(InputMode::Synthetic),
			"-p" | "--point-lookup" => modes.push(InputMode::PointLookup),
			"-r" | "--range-fetch" => modes.push(InputMode::RangeFetch),
			"-z" | "--compression" => modes.push(InputMode::Compression),
			"--comp-rows" => self.comp_rows = parse_points_count(&take_value(key)?)?,
			"--comp-shape" => self.comp_shape = parse_value_shape(&take_value(key)?)?,
			flag if CsvKnobs::FLAGS.contains(&flag) => self.csv.set(flag, take_value(key)?)?,
			"-d" | "--downsample" => modes.push(InputMode::Downsample),
			"-g" | "--gap-fill" => modes.push(InputMode::GapFill),
			flag if GAP_FILL_FLAGS.contains(&flag) => set_gap_fill_knob(&mut self.gap_fill, flag, &take_value(key)?)?,
			"--sparse" => modes.push(InputMode::Sparse),
			flag if SPARSE_FLAGS.contains(&flag) => set_sparse_knob(&mut self.sparse, flag, &take_value(key)?)?,
			"--scale" => self.scale = Some(ScalePreset::parse(&take_value(key)?).ok_or_else(|| format!("--scale must name a preset ({})", ScalePreset::names()))?),
			"--gpu-memory" => modes.push(InputMode::GpuMemory),
			"--gpu-economics" => modes.push(InputMode::GpuEconomics),
			flag if GPU_ECONOMICS_FLAGS.contains(&flag) => set_gpu_economics_knob(&mut self.gpu_economics, flag, &take_value(key)?)?,
			"--fan-out" => modes.push(InputMode::FanOut),
			"--ingest" => modes.push(InputMode::Ingest),
			"--uci" => self.uci = Some(PathBuf::from(take_value(key)?)),
			"--uci-column" => self.uci_column = take_value(key)?,
			"--ingest-rows" => self.ingest_rows = parse_points_count(&take_value(key)?)?,
			"--ingest-batch" => self.ingest_batch = parse_points_count(&take_value(key)?)?.max(1),
			"--ingest-growth" => self.ingest_growth = parse_growth_checkpoints(&take_value(key)?)?,
			"--ingest-online" => self.ingest_online = parse_positive(key, &take_value(key)?)?,
			"--ingest-online-rows" => self.ingest_online_rows = Some(parse_growth_checkpoints(&take_value(key)?).map_err(|_| "--ingest-online-rows needs one row count of at least 2 (e.g. 100M)".to_string()).and_then(|v| if v.len() == 1 { Ok(v[0]) } else { Err("--ingest-online-rows takes one row count".to_string()) })?),
			"--ingest-online-window" => self.ingest_online_window = parse_positive(key, &take_value(key)?)?,
			"--analytics-pipeline" => self.analytics_rows = Some(parse_growth_checkpoints(&take_value(key)?).map_err(|_| "--analytics-pipeline needs one row count of at least 2 (e.g. 100k)".to_string()).and_then(|v| if v.len() == 1 { Ok(v[0]) } else { Err("--analytics-pipeline takes one row count".to_string()) })?),
			"--analytics-tail" => self.analytics_tail = Some(take_value(key)?.parse::<u64>().map_err(|_| "--analytics-tail needs a row count".to_string())?),
			"--analytics-batch" => self.analytics_batch = parse_positive(key, &take_value(key)?)?,
			"--compressed-query" => self.compressed_query = parse_positive(key, &take_value(key)?)?,
			"--compressed-query-compact" => self.compressed_query_compact = Some(parse_positive(key, &take_value(key)?)? as u64),
			"--failure" => {
				let which = take_value(key)?;
				self.failure = if which == "all" { weft_bench::failure::Failure::ALL.to_vec() } else { vec![weft_bench::failure::Failure::parse(&which).ok_or_else(|| format!("--failure: {which:?} is not kill-ingest, kill-compaction, corrupt-segment or all"))?] };
			}
			"--failure-rows" => self.failure_rows = parse_growth_checkpoints(&take_value(key)?).map_err(|_| "--failure-rows needs one row count of at least 2 (e.g. 1M)".to_string()).and_then(|v| if v.len() == 1 { Ok(v[0]) } else { Err("--failure-rows takes one row count".to_string()) })?,
			"--failure-tagged-rows" => self.failure_tagged_rows = Some(parse_growth_checkpoints(&take_value(key)?).map_err(|_| "--failure-tagged-rows needs one row count of at least 2 (e.g. 334k)".to_string()).and_then(|v| if v.len() == 1 { Ok(v[0]) } else { Err("--failure-tagged-rows takes one row count".to_string()) })?),
			"--failure-reps" => self.failure_reps = parse_positive(key, &take_value(key)?)?,
			"--failure-compact-to" => self.failure_compact_to = parse_positive(key, &take_value(key)?)? as u64,
			"--failure-kill-within-ms" => self.failure_kill_within_ms = parse_positive(key, &take_value(key)?)? as u64,
			"--crash-matrix" => self.corpus_switches.crash_matrix = true,
			"--crash-matrix-seeds" => self.crash_matrix_seeds = parse_positive(key, &take_value(key)?)?,
			"--query-mix" => self.query_mix = parse_positive(key, &take_value(key)?)?,
			"--query-mix-rows" => self.query_mix_rows = Some(parse_growth_checkpoints(&take_value(key)?).map_err(|_| "--query-mix-rows needs one row count of at least 2 (e.g. 10M)".to_string()).and_then(|v| if v.len() == 1 { Ok(v[0]) } else { Err("--query-mix-rows takes one row count".to_string()) })?),
			"--query-mix-range" => self.query_mix_range = parse_positive(key, &take_value(key)?)? as u64,
			"--query-mix-weights" => self.query_mix_weights = parse_lane_weights(&take_value(key)?)?,
			"--compressed-query-rows" => self.compressed_query_rows = Some(parse_growth_checkpoints(&take_value(key)?).map_err(|_| "--compressed-query-rows needs one row count of at least 2 (e.g. 100M)".to_string()).and_then(|v| if v.len() == 1 { Ok(v[0]) } else { Err("--compressed-query-rows takes one row count".to_string()) })?),
			flag if GPU_MEMORY_FLAGS.contains(&flag) => set_gpu_memory_knob(&mut self.gpu_memory, flag, &take_value(key)?)?,
			_ => return self.apply_knob(key, take_value),
		}
		Ok(None)
	}

	/// The rest of [`apply_flag`](Self::apply_flag): the knobs of the later flag groups.
	fn apply_knob(&mut self, key: &str, take_value: &mut impl FnMut(&str) -> Result<String, String>) -> Result<Option<Command>, String> {
		match key {
			"--ds-points" => self.ds_points = parse_points_count(&take_value(key)?)?,
			"--ds-stride" => self.ds_stride = parse_stride_secs(&take_value(key)?)?,
			"--ds-bucket" => self.ds_bucket = parse_resolution(&take_value(key)?)?,
			"--ds-aggs" => self.ds_aggs = parse_aggregations(&take_value(key)?)?,
			"--ds-parallel" => self.ds_parallel = take_value(key)?.parse::<usize>().map_err(|_| "--ds-parallel must be a positive integer".to_string())?.max(1),
			"--ds-decimals" => self.ds_decimals = parse_value_decimals(&take_value(key)?)?,
			"--irregular" | "--pl-irregular" | "--rf-irregular" => self.corpus_switches.irregular = true,
			"--pl-rows" => self.pl_rows = parse_points_count(&take_value(key)?)?,
			"--pl-queries" => self.pl_queries = parse_query_count(&take_value(key)?)?,
			"--pl-absent" => self.pl_absent = parse_fraction(&take_value(key)?, "pl-absent")?,
			"--pl-mode" => self.pl_mode = parse_lookup_mode(&take_value(key)?)?,
			"--pl-rows-per-page" => self.pl_rows_per_page = parse_rows_per_page(&take_value(key)?)?,
			"--rf-rows" => self.rf_rows = parse_points_count(&take_value(key)?)?,
			"--rf-window" => self.rf_window = parse_query_count(&take_value(key)?)?,
			"--rf-windows" => self.rf_windows = parse_query_count(&take_value(key)?)?,
			"--rf-rows-per-page" => self.rf_rows_per_page = parse_rows_per_page(&take_value(key)?)?,
			"--fo-series-steps" => self.fo_series_steps = take_value(key)?,
			"--fo-rows" => self.fo_rows_per_series = parse_points_count(&take_value(key)?)?,
			"--fo-window-secs" => self.fo_read_window_secs = take_value(key)?.parse::<i64>().map_err(|_| "--fo-window-secs must be an integer (seconds)".to_string())?,
			"--seed" => self.seed = parse_seed(&take_value(key)?)?,
			"--points" => self.points = parse_points_count(&take_value(key)?)?,
			"--missingness" => self.missingness = parse_fraction(&take_value(key)?, "missingness")?,
			"--jitter" => self.jitter = parse_fraction(&take_value(key)?, "jitter")?,
			"--noise" => self.noise = parse_noise(&take_value(key)?)?,
			"--decimals" => self.decimals = parse_value_decimals(&take_value(key)?)?,
			"--shape" => self.shape = parse_shape(&take_value(key)?)?,
			"--precision" => self.precision = parse_precision(&take_value(key)?)?,
			"--spline" => self.spline = parse_spline(&take_value(key)?)?,
			"--resolution" => self.resolution = parse_resolution(&take_value(key)?)?,
			"--reps" => self.reps = parse_reps(&take_value(key)?)?,
			"--out-dir" => self.out_dir = PathBuf::from(take_value(key)?),
			"--name" => self.name = Some(take_value(key)?),
			"-c" | "--compare" => self.switches.compare = true,
			"--stored" => self.switches.stored = true,
			"--html" => self.outputs.html = true,
			"--markdown-report" => self.exports.push(weft_bench::export::Format::Markdown),
			"--csv-report" => self.exports.push(weft_bench::export::Format::Csv),
			"--prom" => self.exports.push(weft_bench::export::Format::Prometheus),
			"--parquet" => self.outputs.parquet = true,
			"--ds-scaled" => self.corpus_switches.ds_scaled = true,
			"--no-gpu-calibrate" => self.switches.gpu_calibrate = false,
			"--no-manifest" => self.outputs.manifest = false,
			"--claim" => self.claim = Some(take_value(key)?),
			"--label" => self.labels.push(parse_label(&take_value(key)?)?),
			other if other.starts_with('-') => return Err(format!("unknown flag `{other}`")),
			// A bare positional is taken as the input path if one is not set yet.
			other => {
				if self.input.is_some() {
					return Err(format!("unexpected argument `{other}`"));
				}
				self.input = Some(PathBuf::from(other));
			}
		}
		Ok(None)
	}

	/// Settle the workload mode from the mode flags given, then check the flags against it.
	fn finish(mut self, modes: &[InputMode]) -> Result<Command, String> {
		// Exactly one workload mode may be selected; the rest default to line protocol.
		self.mode = select_workload_mode(&[(modes.contains(&InputMode::Synthetic), InputMode::Synthetic), (modes.contains(&InputMode::PointLookup), InputMode::PointLookup), (modes.contains(&InputMode::RangeFetch), InputMode::RangeFetch), (modes.contains(&InputMode::Compression), InputMode::Compression), (modes.contains(&InputMode::Downsample), InputMode::Downsample), (modes.contains(&InputMode::GapFill), InputMode::GapFill), (modes.contains(&InputMode::Sparse), InputMode::Sparse), (modes.contains(&InputMode::GpuMemory), InputMode::GpuMemory), (modes.contains(&InputMode::GpuEconomics), InputMode::GpuEconomics), (modes.contains(&InputMode::Ingest), InputMode::Ingest), (modes.contains(&InputMode::FanOut), InputMode::FanOut)])?;
		if let Some(preset) = self.scale {
			apply_scale_preset(preset, &mut self.ds_points, &mut self.gap_fill, &mut self.sparse);
		}
		validate_mode(self.mode, self.input.as_ref(), self.field.as_deref(), self.switches.compare, self.switches.gpu_calibrate)?;
		if let Some(mode_flag) = self_generating_mode_flag(self.mode).filter(|_| self.switches.stored) {
			return Err(format!("`--stored` has no meaning in `{mode_flag}` mode"));
		}
		self.check_ingest_combinations()?;
		Ok(Command::Run(Box::new(self)))
	}

	/// Refuse the `--ingest` sub-run flags given without `--ingest`, or combined with a run they exclude.
	fn check_ingest_combinations(&self) -> Result<(), String> {
		if self.mode == InputMode::Ingest && self.uci.is_none() {
			return Err("`--ingest` requires `--uci <household_power_consumption.txt>`".to_string());
		}
		if !self.ingest_growth.is_empty() && self.mode != InputMode::Ingest {
			return Err("`--ingest-growth` needs `--ingest`".to_string());
		}
		if (self.ingest_online > 0 || self.ingest_online_rows.is_some()) && self.mode != InputMode::Ingest {
			return Err("`--ingest-online` needs `--ingest`".to_string());
		}
		if self.ingest_online_rows.is_some() && self.ingest_online == 0 {
			return Err("`--ingest-online-rows` needs `--ingest-online <READERS>`".to_string());
		}
		if self.ingest_online > 0 && !self.ingest_growth.is_empty() {
			return Err("`--ingest-online` and `--ingest-growth` are separate runs".to_string());
		}
		if (self.compressed_query > 0 || self.compressed_query_rows.is_some()) && self.mode != InputMode::Ingest {
			return Err("`--compressed-query` needs `--ingest`".to_string());
		}
		if self.compressed_query_compact.is_some() && self.compressed_query == 0 {
			return Err("`--compressed-query-compact` needs `--compressed-query <QUERIES>`".to_string());
		}
		if self.compressed_query_rows.is_some() && self.compressed_query == 0 {
			return Err("`--compressed-query-rows` needs `--compressed-query <QUERIES>`".to_string());
		}
		if (self.analytics_rows.is_some() || self.analytics_tail.is_some()) && self.mode != InputMode::Ingest {
			return Err("`--analytics-pipeline` needs `--ingest`".to_string());
		}
		if self.analytics_tail.is_some() && self.analytics_rows.is_none() {
			return Err("`--analytics-tail` needs `--analytics-pipeline <ROWS>`".to_string());
		}
		if self.analytics_rows.is_some() && (self.compressed_query > 0 || self.ingest_online > 0 || !self.ingest_growth.is_empty()) {
			return Err("`--analytics-pipeline` is a run of its own".to_string());
		}
		if !self.failure.is_empty() && (self.mode != InputMode::Ingest || self.query_mix > 0 || self.compressed_query > 0 || self.ingest_online > 0 || !self.ingest_growth.is_empty() || self.analytics_rows.is_some()) {
			return Err("`--failure` needs `--ingest` and is a run of its own".to_string());
		}
		if self.corpus_switches.crash_matrix {
			if !self.failure.is_empty() {
				return Err("`--crash-matrix` runs every failure test; do not combine it with `--failure`".to_string());
			}
			if self.mode != InputMode::Ingest || self.query_mix > 0 || self.compressed_query > 0 || self.ingest_online > 0 || !self.ingest_growth.is_empty() || self.analytics_rows.is_some() {
				return Err("`--crash-matrix` needs `--ingest` and is a run of its own".to_string());
			}
		}
		if self.query_mix_rows.is_some() && self.query_mix == 0 {
			return Err("`--query-mix-rows` needs `--query-mix <OPS>`".to_string());
		}
		if self.query_mix > 0 && (self.mode != InputMode::Ingest || self.compressed_query > 0 || self.ingest_online > 0 || !self.ingest_growth.is_empty() || self.analytics_rows.is_some()) {
			return Err("`--query-mix` needs `--ingest` and is a run of its own".to_string());
		}
		if self.compressed_query > 0 && (self.ingest_online > 0 || !self.ingest_growth.is_empty()) {
			return Err("`--compressed-query` is a run of its own, apart from `--ingest-online` and `--ingest-growth`".to_string());
		}
		Ok(())
	}
}

/// Parse the arguments of `weft-bench combine --out <FILE.json> [--no-manifest] <RUN.json>...`.
fn parse_combine_args(args: impl IntoIterator<Item = String>) -> Result<Command, String> {
	let mut args = args.into_iter();
	let (mut runs, mut out, mut no_manifest) = (Vec::new(), None, false);
	while let Some(token) = args.next() {
		match token.as_str() {
			"--out" => out = Some(PathBuf::from(args.next().ok_or("--out needs a path")?)),
			"--no-manifest" => no_manifest = true,
			"-h" | "--help" => return Ok(Command::Help),
			other if other.starts_with('-') => return Err(format!("unknown flag `{other}` for `combine`")),
			other => runs.push(PathBuf::from(other)),
		}
	}
	if runs.len() < 2 {
		return Err("combine needs at least two runs: weft-bench combine --out <FILE.json> <RUN.json> <RUN.json>...".to_string());
	}
	Ok(Command::Combine { runs, out: out.ok_or("combine needs --out <FILE.json>")?, no_manifest })
}

/// Parse `weft-bench sweep KNOB=v1,v2,… [--out-dir DIR] -- RUN ARGS…`.
fn parse_sweep_args(args: impl IntoIterator<Item = String>) -> Result<Command, String> {
	let mut args = args.into_iter();
	let (mut spec, mut out_dir) = (None, PathBuf::from("reports/sweep"));
	for token in args.by_ref() {
		match token.as_str() {
			"--" => break,
			"-h" | "--help" => return Ok(Command::Help),
			_ if token.starts_with("--out-dir=") => out_dir = PathBuf::from(&token["--out-dir=".len()..]),
			_ if spec.is_none() => spec = Some(token),
			other => return Err(format!("sweep: unexpected `{other}` before `--`")),
		}
	}
	let (knob, values) = weft_bench::sweep::parse_spec(&spec.ok_or("sweep needs KNOB=v1,v2,…: weft-bench sweep --ingest-batch=1k,64k -- --ingest --uci FILE")?)?;
	let args: Vec<String> = args.collect();
	if args.iter().any(|a| a == &knob || a.starts_with(&format!("{knob}="))) {
		return Err(format!("sweep: the run arguments already set {knob}"));
	}
	if args.iter().any(|a| a == "--out-dir" || a.starts_with("--out-dir=")) {
		return Err("sweep: give --out-dir=DIR before `--`; each value's run goes in a directory of its own under it".to_string());
	}
	// The run's own parser checks its arguments now, with each value, rather than after a long run.
	for value in &values {
		let mut trial = args.clone();
		if knob != weft_bench::sweep::THREADS_KNOB {
			trial.extend([knob.clone(), value.clone()]);
		}
		match Cli::from_args(trial) {
			Ok(Command::Run(_)) => {}
			Ok(_) => return Err("sweep: the run arguments must be a benchmark run".to_string()),
			Err(e) => return Err(format!("sweep {knob}={value}: {e}")),
		}
	}
	Ok(Command::Sweep { knob, values, out_dir, args })
}

/// Parse the arguments of `weft-bench verify <MANIFEST> [--accept-advisories]`.
fn parse_verify_args(args: impl IntoIterator<Item = String>) -> Result<Command, String> {
	let mut manifest: Option<PathBuf> = None;
	let mut accept_advisories = false;
	for token in args {
		match token.as_str() {
			"--accept-advisories" => accept_advisories = true,
			"-h" | "--help" => return Ok(Command::Help),
			other if other.starts_with('-') => return Err(format!("unknown flag `{other}` for `verify`")),
			other => {
				if manifest.is_some() {
					return Err(format!("unexpected argument `{other}`; `verify` takes one manifest path"));
				}
				manifest = Some(PathBuf::from(other));
			}
		}
	}
	Ok(Command::Verify { manifest: manifest.ok_or("verify needs a manifest path: weft-bench verify <MANIFEST>")?, accept_advisories })
}

/// Parse the arguments of
/// `weft-bench compare <BASELINE.json> <CANDIDATE.json> [--threshold N] [--ignore-provenance] [--strict] [--json PATH] [--markdown PATH]`.
fn parse_compare_args(args: impl IntoIterator<Item = String>) -> Result<Command, String> {
	let (mut baseline, mut candidate): (Option<PathBuf>, Option<PathBuf>) = (None, None);
	let (mut json, mut markdown): (Option<PathBuf>, Option<PathBuf>) = (None, None);
	let (mut threshold_pct, mut ignore_provenance, mut strict) = (weft_bench::compare::DEFAULT_THRESHOLD_PCT, false, false);
	// Flags and positional paths interleave, so a value-taking flag keeps its argument here rather
	// than in a second pass over the tokens.
	let mut tokens = args.into_iter();
	let mut pending: Option<&'static str> = None;
	while let Some(token) = tokens.next() {
		if let Some(flag) = pending.take() {
			let value = token.parse::<f64>().map_err(|_| format!("`{flag}` wants a percentage, got `{token}`"))?;
			if !value.is_finite() || value <= 0.0 || value > 100.0 {
				return Err(format!("`{flag}` wants a percentage above 0 and at most 100, got `{token}`"));
			}
			threshold_pct = value;
			continue;
		}
		match token.as_str() {
			"--threshold" => pending = Some("--threshold"),
			"--ignore-provenance" => ignore_provenance = true,
			"--strict" => strict = true,
			"--json" => {
				let path = tokens.next().ok_or("`--json` wants a path")?;
				json = Some(PathBuf::from(path));
			}
			"--markdown" => {
				let path = tokens.next().ok_or("`--markdown` wants a path")?;
				markdown = Some(PathBuf::from(path));
			}
			"-h" | "--help" => return Ok(Command::Help),
			other if other.starts_with('-') => return Err(format!("unknown flag `{other}` for `compare`")),
			other => {
				if baseline.is_none() {
					baseline = Some(PathBuf::from(other));
				} else if candidate.is_none() {
					candidate = Some(PathBuf::from(other));
				} else {
					return Err(format!("unexpected argument `{other}`; `compare` takes a baseline and a candidate path"));
				}
			}
		}
	}
	if pending.is_some() {
		return Err("`--threshold` wants a percentage".to_string());
	}
	let (Some(baseline), Some(candidate)) = (baseline, candidate) else {
		return Err("compare needs two reports: weft-bench compare <BASELINE.json> <CANDIDATE.json>".to_string());
	};
	Ok(Command::Compare { baseline, candidate, threshold_pct, ignore_provenance, strict, json, markdown })
}

/// Parse one `--label name=value` into a pair, rejecting an empty name.
fn parse_label(token: &str) -> Result<(String, String), String> {
	let (name, value) = token.split_once('=').ok_or_else(|| format!("--label wants name=value, got `{token}`"))?;
	if name.trim().is_empty() {
		return Err(format!("--label needs a non-empty name, got `{token}`"));
	}
	Ok((name.trim().to_string(), value.to_string()))
}

/// Select the single workload mode from the `(flag_set, mode)` candidates, defaulting
/// to line protocol when none is set and rejecting more than one.
fn select_workload_mode(candidates: &[(bool, InputMode)]) -> Result<InputMode, String> {
	let selected: Vec<InputMode> = candidates.iter().filter(|(set, _)| *set).map(|(_, m)| *m).collect();
	if selected.len() > 1 {
		return Err("only one workload mode may be given (--synthetic / --point-lookup / --range-fetch / --compression / --downsample / --gap-fill / --sparse / --gpu-memory / --gpu-economics / --ingest)".to_string());
	}
	Ok(selected.first().copied().unwrap_or(InputMode::LineProtocol))
}

/// The flag name for a self-generating workload mode — one that produces its own
/// corpus and so rejects every external-input flag (`--input`/`--field`) and
/// `--compare` — or `None` for line protocol and synthetic (whose validation differs).
const fn self_generating_mode_flag(mode: InputMode) -> Option<&'static str> {
	match mode {
		InputMode::PointLookup => Some("--point-lookup"),
		InputMode::RangeFetch => Some("--range-fetch"),
		InputMode::Compression => Some("--compression"),
		InputMode::Downsample => Some("--downsample"),
		InputMode::GapFill => Some("--gap-fill"),
		InputMode::Sparse => Some("--sparse"),
		InputMode::GpuMemory => Some("--gpu-memory"),
		InputMode::GpuEconomics => Some("--gpu-economics"),
		InputMode::Ingest => Some("--ingest"),
		InputMode::FanOut => Some("--fan-out"),
		InputMode::LineProtocol | InputMode::Synthetic => None,
	}
}

/// Validate the selected [`InputMode`] against the input flags, rejecting every
/// conflicting combination.
///
/// The storage workloads (point-lookup, range-fetch, compression) seal their own
/// corpus, so they reject every interpolation input flag (and `--compare` and
/// `--no-gpu-calibrate`, which have no meaning for them: they never interpolate, so
/// they never calibrate); synthetic mode generates its own data, so an input file or
/// `--field` projection is a conflict; line-protocol mode requires both `--input` and
/// `--field`. The "exactly one workload mode" check is the caller's, which keeps this
/// free of the mode-selector booleans.
fn validate_mode(mode: InputMode, input: Option<&PathBuf>, field: Option<&str>, compare: bool, gpu_calibrate: bool) -> Result<(), String> {
	if let Some(mode_flag) = self_generating_mode_flag(mode) {
		if input.is_some() {
			return Err(format!("`{mode_flag}` cannot be combined with an input file"));
		}
		if field.is_some() {
			return Err(format!("`--field` has no meaning in `{mode_flag}` mode"));
		}
		if compare {
			return Err(format!("`--compare` has no meaning in `{mode_flag}` mode"));
		}
		if !gpu_calibrate {
			return Err(format!("`--no-gpu-calibrate` has no meaning in `{mode_flag}` mode (it does not interpolate, so it never calibrates)"));
		}
		return Ok(());
	}
	match mode {
		InputMode::Synthetic => {
			if input.is_some() {
				return Err("`--synthetic` cannot be combined with an input file".to_string());
			}
			if field.is_some() {
				return Err("`--field` has no meaning in `--synthetic` mode".to_string());
			}
		}
		InputMode::LineProtocol => {
			if input.is_none() {
				return Err("missing required `--input <file.lp>` (or pass `--synthetic` / `--point-lookup` / `--range-fetch` / `--compression` / `--downsample` / `--ingest`)".to_string());
			}
			if field.is_none() {
				return Err("missing required `--field <name>`".to_string());
			}
		}
		InputMode::PointLookup | InputMode::RangeFetch | InputMode::Compression | InputMode::Downsample | InputMode::GapFill | InputMode::Sparse | InputMode::GpuMemory | InputMode::GpuEconomics | InputMode::Ingest | InputMode::FanOut => unreachable!("handled by self_generating_mode_flag above"),
	}
	Ok(())
}

/// Parse a timestamp-precision token (`ns`/`us`/`ms`/`s` and long forms).
fn parse_precision(s: &str) -> Result<TimestampPrecision, String> {
	match s.to_ascii_lowercase().as_str() {
		"ns" | "nanoseconds" | "nanos" => Ok(TimestampPrecision::Nanoseconds),
		"us" | "µs" | "microseconds" | "micros" => Ok(TimestampPrecision::Microseconds),
		"ms" | "milliseconds" | "millis" => Ok(TimestampPrecision::Milliseconds),
		"s" | "sec" | "secs" | "seconds" => Ok(TimestampPrecision::Seconds),
		other => Err(format!("invalid precision `{other}` (expected ns|us|ms|s)")),
	}
}

/// Parse a spline token. `polynomial`/`poly` accepts an optional `:<degree>`
/// suffix (e.g. `poly:4`); without one it defaults to degree 3. The degree must be one
/// splimes accepts (1 to [`splimes::MAX_POLYNOMIAL_DEGREE`]), so a bad one is an argument
/// error rather than a failed run.
fn parse_spline(s: &str) -> Result<Spline, String> {
	let lower = s.to_ascii_lowercase();
	if let Some(rest) = lower.strip_prefix("polynomial").or_else(|| lower.strip_prefix("poly")) {
		let degree = if rest.is_empty() {
			3
		} else {
			let digits = rest.strip_prefix(':').unwrap_or(rest);
			digits.parse::<usize>().map_err(|_| format!("invalid polynomial degree in `{s}`"))?
		};
		let spline = Spline::Polynomial(degree, None);
		spline.validate().map_err(|e| format!("invalid --spline `{s}`: {e}"))?;
		return Ok(spline);
	}
	match lower.as_str() {
		"linear" => Ok(Spline::Linear),
		"quadratic" | "quad" => Ok(Spline::Quadratic),
		"cubic" => Ok(Spline::Cubic),
		other => Err(format!("invalid spline `{other}` (expected linear|quadratic|cubic|poly[:N])")),
	}
}

/// Parse an output-grid resolution token.
fn parse_resolution(s: &str) -> Result<Resolution, String> {
	match s.to_ascii_lowercase().as_str() {
		"ns" | "nanoseconds" => Ok(Resolution::Nanoseconds),
		"us" | "µs" | "microseconds" => Ok(Resolution::Microseconds),
		"ms" | "milliseconds" => Ok(Resolution::Milliseconds),
		"s" | "sec" | "secs" | "seconds" => Ok(Resolution::Seconds),
		"m" | "min" | "mins" | "minutes" => Ok(Resolution::Minutes),
		"h" | "hour" | "hours" => Ok(Resolution::Hours),
		"d" | "day" | "days" => Ok(Resolution::Days),
		"w" | "week" | "weeks" => Ok(Resolution::Weeks),
		"mo" | "month" | "months" => Ok(Resolution::Months),
		"y" | "year" | "years" => Ok(Resolution::Years),
		other => Err(format!("invalid resolution `{other}` (expected ns|us|ms|s|m|h|d|w|mo|y)")),
	}
}

/// Parse the repetition count, rejecting zero (the harness requires `reps > 0`).
fn parse_reps(s: &str) -> Result<usize, String> {
	let n = s.parse::<usize>().map_err(|_| format!("invalid --reps `{s}` (expected a positive integer)"))?;
	if n == 0 {
		return Err("--reps must be > 0".to_string());
	}
	Ok(n)
}

/// Parse a synthetic seed, accepting either a decimal or a `0x`-prefixed hex
/// literal (seeds are often published in hex).
fn parse_seed(s: &str) -> Result<u64, String> {
	let parsed = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).map_or_else(|| s.parse::<u64>(), |hex| u64::from_str_radix(hex, 16));
	parsed.map_err(|_| format!("invalid --seed `{s}` (expected a u64, decimal or 0x-hex)"))
}

/// Parse a synthetic sample count, requiring at least two points (a spline needs
/// two points to interpolate between).
fn parse_points_count(s: &str) -> Result<usize, String> {
	let n = s.parse::<usize>().map_err(|_| format!("invalid --points `{s}` (expected a positive integer)"))?;
	if n < 2 {
		return Err("--points must be >= 2".to_string());
	}
	Ok(n)
}

/// Parse a count flag that must be at least 1.
/// `INGEST,POINT,RANGE`: the query mix's relative lane weights, at least one above zero.
fn parse_lane_weights(s: &str) -> Result<weft_bench::LaneWeights, String> {
	let parts: Vec<u32> = s.split(',').map(|w| w.trim().parse::<u32>()).collect::<Result<_, _>>().map_err(|e| format!("--query-mix-weights: {e}"))?;
	match parts[..] {
		[ingest, point_lookup, range_scan] if ingest + point_lookup + range_scan > 0 => Ok(weft_bench::LaneWeights { ingest, point_lookup, range_scan }),
		_ => Err("--query-mix-weights takes INGEST,POINT,RANGE weights, not all zero (e.g. 60,20,20)".to_string()),
	}
}

fn parse_positive(flag: &str, s: &str) -> Result<usize, String> {
	s.parse::<usize>().ok().filter(|&n| n > 0).ok_or_else(|| format!("invalid {flag} `{s}` (expected a positive integer)"))
}

/// Parse `--ingest-growth`'s checkpoints: comma-separated row counts, each optionally suffixed
/// `k`, `M` or `B`, at least 2 and strictly rising.
fn parse_growth_checkpoints(s: &str) -> Result<Vec<u64>, String> {
	let checkpoints = s
		.split(',')
		.map(|item| {
			let item = item.trim();
			let (digits, scale) = match item.char_indices().last() {
				Some((at, 'k' | 'K')) => (&item[..at], 1_000),
				Some((at, 'M')) => (&item[..at], 1_000_000),
				Some((at, 'B')) => (&item[..at], 1_000_000_000),
				_ => (item, 1),
			};
			digits.parse::<u64>().ok().and_then(|n| n.checked_mul(scale)).ok_or_else(|| format!("invalid --ingest-growth checkpoint `{item}` (expected e.g. 1M,10M,100M,1B)"))
		})
		.collect::<Result<Vec<u64>, String>>()?;
	if checkpoints[0] < 2 || checkpoints.windows(2).any(|w| w[0] >= w[1]) {
		return Err("--ingest-growth checkpoints must be at least 2 and strictly rising".to_string());
	}
	Ok(checkpoints)
}

/// Parse the point-lookup query-batch size, requiring at least one instant.
fn parse_query_count(s: &str) -> Result<usize, String> {
	let n = s.parse::<usize>().map_err(|_| format!("invalid --pl-queries `{s}` (expected a positive integer)"))?;
	if n == 0 {
		return Err("--pl-queries must be >= 1".to_string());
	}
	Ok(n)
}

/// Parse a rows-per-page value for the storage workloads. `0` (single-block) is
/// allowed; any positive count seals a paged segment.
fn parse_rows_per_page(s: &str) -> Result<usize, String> {
	s.parse::<usize>().map_err(|_| format!("invalid --*-rows-per-page `{s}` (expected a non-negative integer; 0 = single-block)"))
}

/// Parse a comma-separated list of downsample aggregation tokens (e.g.
/// `min,max,p99`) into reductions, rejecting an unknown token or an empty list.
fn parse_aggregations(s: &str) -> Result<Vec<Aggregation>, String> {
	let aggs: Vec<Aggregation> = s.split(',').map(str::trim).filter(|t| !t.is_empty()).map(|t| Aggregation::from_token(t).ok_or_else(|| format!("invalid --ds-aggs token `{t}` (use min/max/avg/sum/first/last/p50/p90/p95/p99/twa/twa_linear/twa_bucket_end/sketch_p50/sketch_p90/sketch_p95/sketch_p99)"))).collect::<Result<_, _>>()?;
	if aggs.is_empty() {
		return Err("--ds-aggs must name at least one reduction".to_string());
	}
	Ok(aggs)
}

/// Parse a downsample input-stride value (seconds between samples, `>= 1`).
fn parse_stride_secs(s: &str) -> Result<i64, String> {
	let n = s.parse::<i64>().map_err(|_| format!("invalid --ds-stride `{s}` (expected a positive integer of seconds)"))?;
	if n < 1 {
		return Err("--ds-stride must be >= 1".to_string());
	}
	Ok(n)
}

/// Expand a `--scale` preset into the size knobs the caller left at their default.
///
/// A preset is shorthand for numbers, not an override: a knob the caller typed is kept even
/// where the preset would have chosen differently, because the preset cannot know what they
/// were holding constant. A knob left at its default is what the preset fills.
fn apply_scale_preset(preset: ScalePreset, ds_points: &mut usize, gap_fill: &mut GapFillParams, sparse: &mut SparseParams) {
	if *ds_points == DownsampleParams::default().point_count {
		*ds_points = preset.point_count();
	}
	if gap_fill.point_count == GapFillParams::default().point_count {
		gap_fill.point_count = preset.point_count();
	}
	// Series first, then blocks: the block count is what is left of the budget once the series
	// count is settled, so it has to be derived from the grid as it now stands.
	if sparse.series == SparseParams::default().series {
		sparse.series = preset.sparse(sparse).series;
	}
	if sparse.blocks == SparseParams::default().blocks {
		sparse.blocks = preset.sparse(sparse).blocks;
	}
}

/// The block-missingness workload's knob flags, each taking one value ([`set_sparse_knob`]).
const SPARSE_FLAGS: [&str; 4] = ["--sp-series", "--sp-blocks", "--sp-rows", "--sp-density"];

/// Re-attribute a shared parser's error to the flag the person actually typed.
///
/// The size knobs share [`parse_points_count`], whose message names `--points`; someone typing
/// `--sp-rows 0` has to be told which flag they got wrong.
fn rename_flag(message: &str, flag: &str) -> String {
	message.replace("--points", flag)
}

/// Apply one block-missingness knob (`flag` from [`SPARSE_FLAGS`]) to `params`.
fn set_sparse_knob(params: &mut SparseParams, flag: &str, value: &str) -> Result<(), String> {
	match flag {
		"--sp-series" => params.series = parse_points_count(value).map_err(|e| rename_flag(&e, flag))?,
		"--sp-blocks" => params.blocks = parse_points_count(value).map_err(|e| rename_flag(&e, flag))?,
		"--sp-rows" => params.rows_per_block = parse_points_count(value).map_err(|e| rename_flag(&e, flag))?,
		"--sp-density" => params.density_percent = value.parse::<u32>().ok().filter(|p| (1..=100).contains(p)).ok_or_else(|| "--sp-density must be a whole percent in 1..=100".to_string())?,
		other => return Err(format!("unrecognised block-missingness flag `{other}`")),
	}
	Ok(())
}

/// The gap-fill workload's knob flags, each taking one value ([`set_gap_fill_knob`]).
const GAP_FILL_FLAGS: [&str; 7] = ["--gf-points", "--gf-stride", "--gf-bucket", "--gf-outage", "--gf-outage-len", "--gf-fill", "--gf-agg"];

/// Apply one gap-fill knob (`flag` from [`GAP_FILL_FLAGS`]) to `params`.
fn set_gap_fill_knob(params: &mut GapFillParams, flag: &str, value: &str) -> Result<(), String> {
	match flag {
		"--gf-points" => params.point_count = parse_points_count(value)?,
		"--gf-stride" => params.input_stride_secs = parse_stride_secs(value)?,
		"--gf-bucket" => params.bucket_resolution = parse_resolution(value)?,
		"--gf-outage" => params.outage_percent = value.parse::<u32>().ok().filter(|p| *p <= 90).ok_or_else(|| "--gf-outage must be a whole percent in 0..=90".to_string())?,
		"--gf-outage-len" => params.mean_outage_buckets = value.parse::<u32>().ok().filter(|n| *n >= 1).ok_or_else(|| "--gf-outage-len must be a positive whole number of buckets".to_string())?,
		"--gf-fill" => params.method = weft_reduce::Fill::from_token(value).ok_or_else(|| format!("invalid --gf-fill `{value}` (use linear|cubic|quadratic|prev|null|<decimal>)"))?,
		"--gf-agg" => params.aggregation = Aggregation::from_token(value).ok_or_else(|| format!("invalid --gf-agg `{value}`"))?,
		_ => unreachable!("only GAP_FILL_FLAGS are dispatched here"),
	}
	Ok(())
}

/// The GPU-memory workload's knob flags, each taking one value ([`set_gpu_memory_knob`]).
const GPU_MEMORY_FLAGS: [&str; 6] = ["--gm-rounds", "--gm-sizes", "--gm-knots", "--gm-pool-mib", "--gm-soak-secs", "--gm-smi-ms"];

/// Apply one GPU-memory knob (`flag` from [`GPU_MEMORY_FLAGS`]) to `params`.
fn set_gpu_memory_knob(params: &mut weft_bench::gpu_memory::GpuMemoryParams, flag: &str, value: &str) -> Result<(), String> {
	let positive = |name: &str, v: &str| v.parse::<usize>().ok().filter(|n| *n >= 1).ok_or_else(|| format!("{name} must be a positive whole number"));
	match flag {
		"--gm-rounds" => params.rounds = positive("--gm-rounds", value)?,
		"--gm-knots" => params.knots = positive("--gm-knots", value)?.max(2),
		"--gm-sizes" => params.sizes = value.split(',').map(|v| positive("--gm-sizes", v.trim()).map(|n| n.max(2))).collect::<Result<_, _>>()?,
		"--gm-pool-mib" => params.pool_mib = Some(value.parse::<u64>().map_err(|_| "--gm-pool-mib must be a whole number of MiB".to_string())?),
		"--gm-soak-secs" => params.soak_secs = Some(u64::try_from(positive("--gm-soak-secs", value)?).unwrap_or(u64::MAX)),
		"--gm-smi-ms" => params.smi_interval_ms = value.parse::<u64>().map_err(|_| "--gm-smi-ms must be a whole number of milliseconds".to_string())?,
		_ => unreachable!("only GPU_MEMORY_FLAGS are dispatched here"),
	}
	Ok(())
}

/// The GPU-economics workload's knob flags, each taking one value ([`set_gpu_economics_knob`]).
const GPU_ECONOMICS_FLAGS: [&str; 10] = ["--ge-points", "--ge-knots", "--ge-calls", "--ge-lanes", "--ge-concurrency", "--ge-calls-per-caller", "--ge-contention", "--ge-cold-spawns", "--ge-no-adapter", "--ge-smi-ms"];

/// Apply one GPU-economics knob (`flag` from [`GPU_ECONOMICS_FLAGS`]) to `params`.
fn set_gpu_economics_knob(params: &mut weft_bench::gpu_economics::GpuEconomicsParams, flag: &str, value: &str) -> Result<(), String> {
	use weft_bench::gpu_economics::Lane;
	let positive = |v: &str| v.trim().parse::<usize>().ok().filter(|n| *n >= 1).ok_or_else(|| format!("{flag} must be a positive whole number"));
	let lanes = |v: &str| v.split(',').map(|l| Lane::parse(l.trim()).ok_or_else(|| format!("{flag}: {:?} is not cpu, parallel, gpu-f64, gpu-f32 or auto", l.trim()))).collect::<Result<Vec<_>, _>>();
	match flag {
		"--ge-points" => params.points = positive(value)?.max(2),
		"--ge-knots" => params.knots = positive(value)?.max(2),
		"--ge-calls" => params.calls = positive(value)?,
		"--ge-lanes" => params.lanes = lanes(value)?,
		"--ge-concurrency" => params.concurrency = value.split(',').map(positive).collect::<Result<_, _>>()?,
		"--ge-calls-per-caller" => params.calls_per_caller = positive(value)?,
		"--ge-contention" => params.contention = lanes(value)?,
		"--ge-cold-spawns" => params.cold_spawns = value.parse().map_err(|_| "--ge-cold-spawns must be a whole number (0 skips the cold-start lanes)".to_string())?,
		"--ge-no-adapter" => {
			params.no_adapter = match value {
				"on" => true,
				"off" => false,
				_ => return Err("--ge-no-adapter must be on or off".to_string()),
			};
		}
		"--ge-smi-ms" => params.smi_interval_ms = value.parse().map_err(|_| "--ge-smi-ms must be a whole number of milliseconds (0 turns sampling off)".to_string())?,
		_ => unreachable!("only GPU_ECONOMICS_FLAGS are dispatched here"),
	}
	Ok(())
}

/// Parse a `--ds-decimals` value: a place count in `0..=MAX_VALUE_DECIMALS`, or `full`.
fn parse_value_decimals(s: &str) -> Result<Option<u32>, String> {
	if s.eq_ignore_ascii_case("full") {
		return Ok(None);
	}
	match s.parse::<u32>() {
		Ok(places) if places <= weft_bench::downsample::MAX_VALUE_DECIMALS => Ok(Some(places)),
		_ => Err(format!("invalid decimal places `{s}` (expected 0..={} or `full`)", weft_bench::downsample::MAX_VALUE_DECIMALS)),
	}
}

/// Parse a compression value-shape token (`clustered` | `trending` | `jitter`).
fn parse_value_shape(s: &str) -> Result<ValueShape, String> {
	match s.to_ascii_lowercase().as_str() {
		"clustered" | "cluster" | "for" => Ok(ValueShape::Clustered),
		"trending" | "trend" | "counter" => Ok(ValueShape::Trending),
		"jitter" | "jittery" | "noise" => Ok(ValueShape::Jitter),
		other => Err(format!("invalid --comp-shape `{other}` (expected clustered|trending|jitter)")),
	}
}

/// Parse a point-lookup issue mode token (`single` | `batch`).
fn parse_lookup_mode(s: &str) -> Result<LookupMode, String> {
	match s.to_ascii_lowercase().as_str() {
		"single" | "singles" | "one" => Ok(LookupMode::Single),
		"batch" | "batched" => Ok(LookupMode::Batch),
		other => Err(format!("invalid --pl-mode `{other}` (expected single|batch)")),
	}
}

/// Parse a fraction in `[0.0, 1.0]` for `--missingness` / `--jitter`.
fn parse_fraction(s: &str, flag: &str) -> Result<f64, String> {
	let v = s.parse::<f64>().map_err(|_| format!("invalid --{flag} `{s}` (expected a number in [0, 1])"))?;
	if !(0.0..=1.0).contains(&v) {
		return Err(format!("--{flag} must be in [0, 1], got {v}"));
	}
	Ok(v)
}

/// Parse the `--noise` amplitude: any finite, non-negative number (`0` puts every
/// synthetic sample exactly on the analytic ground truth).
fn parse_noise(s: &str) -> Result<f64, String> {
	let v = s.parse::<f64>().map_err(|_| format!("invalid --noise `{s}` (expected a non-negative number)"))?;
	if !v.is_finite() || v < 0.0 {
		return Err(format!("--noise must be finite and >= 0, got {v}"));
	}
	Ok(v)
}

/// Parse a synthetic signal-shape token (case-insensitive). Selects the analytic
/// ground-truth curve the generator samples in `--synthetic` mode.
fn parse_shape(s: &str) -> Result<SignalShape, String> {
	match s.to_ascii_lowercase().replace(['-', '_'], "").as_str() {
		"multisine" | "sine" | "sines" => Ok(SignalShape::MultiSine),
		"sawtooth" | "saw" | "ramp" => Ok(SignalShape::Sawtooth),
		"step" | "square" => Ok(SignalShape::Step),
		"dampedsine" | "damped" | "decay" => Ok(SignalShape::DampedSine),
		other => Err(format!("invalid shape `{other}` (expected multisine|sawtooth|step|dampedsine)")),
	}
}

/// Usage text shown for `--help` and on a parse error.
const USAGE: &str = "\
weft-bench — run a WeftDB interpolation benchmark over a line-protocol file or the
seeded synthetic generator

USAGE:
    weft-bench --input <FILE.lp> --field <NAME> [OPTIONS]
    weft-bench <FILE.lp> --field <NAME> [OPTIONS]
    weft-bench --synthetic [OPTIONS]
    weft-bench --point-lookup [POINT-LOOKUP OPTIONS]
    weft-bench --range-fetch [RANGE-FETCH OPTIONS]
    weft-bench --compression [COMPRESSION OPTIONS]
    weft-bench --downsample [DOWNSAMPLE OPTIONS]
    weft-bench --gap-fill [GAP-FILL OPTIONS]
    weft-bench --sparse [BLOCK-MISSINGNESS OPTIONS]
    weft-bench --gpu-memory [GPU-MEMORY OPTIONS]
    weft-bench --gpu-economics [GPU-ECONOMICS OPTIONS]
    weft-bench --ingest --uci <FILE.txt> [INGEST OPTIONS]
    weft-bench --fan-out [FAN-OUT OPTIONS]
    weft-bench verify <RUN.manifest.json> [--accept-advisories]
    weft-bench combine --out <FILE.json> [--no-manifest] <RUN.json> <RUN.json>...
    weft-bench compare <BASELINE.json> <CANDIDATE.json> [COMPARE OPTIONS]

INPUT MODE (choose one):
    -i, --input <FILE>       Line-protocol input file (.lp / TSBS payload)
    -f, --field <NAME>       Numeric field to interpolate (with --input)
    -s, --synthetic          Generate a seeded synthetic series instead. Only this
                             mode has a known ground truth, so only it reports
                             accuracy (RMSE/MAE/max-error/bias).
    -p, --point-lookup       Run the storage-backed point-lookup workload instead of
                             interpolation: seal a seeded columnar segment and time
                             WeftDB's streaming point read (p50/p95/p99 + bytes/point).
                             No ground truth, so no accuracy — the streaming read is
                             gated against the full-decode value.
    -r, --range-fetch        Run the storage-backed range-fetch workload: seal a
                             seeded columnar segment and time WeftDB's windowed range
                             read (only the rows in each window are decoded). Gated
                             against a full decode filtered to the window.
    -z, --compression        Run the storage-backed compression workload: seal a
                             seeded columnar segment and report realized bytes/point,
                             the value-column compression ratio, and decode throughput
                             (time a full decode). Gated on an exact round-trip.
    -d, --downsample         Run the downsample (aggregation) workload: generate a
                             dense series and time WeftDB's canonical reduction (min/max/
                             avg/sum/first/last) into grid-aligned buckets. Gated on
                             the reduction being total (bucket counts sum to input).
    -g, --gap-fill           Run the gap-fill workload (TSM-Bench Q5's shape, SAMPLE BY
                             ... FILL(LINEAR)): cut outages from a seeded series, then
                             time reduce + fill of every empty bucket. Gated on a dense
                             grid whose synthesized buckets are exactly the outages;
                             scores the filled values against the clean signal.
    --sparse                 Run the block-missingness workload: a seeded grid of series x
                             blocks of rows whose cells are individually present or absent,
                             held as one nullable column, and timed as a block-aligned mean
                             scan over the present cells. Reports the share of the grid that
                             turned out to be holes, so a presence bitmap has a before number.
    --fan-out                Run the fan-out workload: measure the cost of reading across
                             many tagged series. Opens a fresh SegmentStore, ingests a
                             seeded multi-series corpus (one aspect, one physical-type),
                             then reads every series at each rung of a series-count ladder
                             (default 1, 10, 100, 1000). Gated on exact row-count per series.

STORAGE-WORKLOAD OPTIONS (with --point-lookup or --range-fetch):
        --irregular          Jittered timestamps (decode + search/filter) instead of
                             the constant-stride regular (closed-form) corpus

POINT-LOOKUP OPTIONS (with --point-lookup):
        --pl-rows <N>        Rows sealed into the segment (>=2)     [default: 20000]
        --pl-csv <FILE>      Look up in a REAL corpus instead of the generated one
                             (same CSV rules as --comp-csv; --pl-rows caps it,
                             --csv-value-col / --csv-skip apply)
        --pl-queries <N>     Instants resolved per rep (>=1)           [default: 128]
        --pl-absent <F>      Off-grid-miss fraction in [0, 1]          [default: 0.25]
        --pl-mode <M>        Issue mode: single|batch                [default: batch]
                             (batch amortizes the timestamp decode across the batch)
        --pl-rows-per-page <N>  Rows/page; 0 = single-block, >0 = paged  [default: 0]
                             (a paged segment exercises the page-pruning read path)

RANGE-FETCH OPTIONS (with --range-fetch):
        --rf-csv <FILE>      Fetch windows from a REAL corpus instead of the generated
                             one (same CSV rules as --comp-csv; --rf-rows caps it)
        --rf-rows <N>        Rows sealed into the segment (>=2)     [default: 20000]
        --rf-window <N>      Rows spanned by each fetched window (>=1)  [default: 100]
        --rf-windows <N>     Windows fetched per rep (>=1)              [default: 32]
        --rf-rows-per-page <N>  Rows/page; 0 = single-block, >0 = paged  [default: 0]
                             (a paged segment exercises the page-skipping range read)

COMPRESSION OPTIONS (with --compression):
        --comp-rows <N>      Rows sealed into the segment (>=2)     [default: 20000]
        --comp-shape <S>     Value shape: clustered|trending|jitter
                             (each exercises a different codec) [default: clustered]
        --comp-csv <FILE>    Measure a REAL corpus instead of a shape: CSV whose first
                             field is an epoch in seconds (a header line is skipped);
                             values are read as exact decimal text. --comp-rows caps it.
        --csv-value-col <N>  0-based CSV column holding the value (with --comp-csv /
                             --pl-csv / --rf-csv / --ds-csv)          [default: 1]
        --csv-skip <N>       Data rows skipped first (skip a degenerate head) [default: 0]

DOWNSAMPLE OPTIONS (with --downsample):
        --ds-points <N>      Input sample count (>=2)              [default: 60000]
        --ds-csv <FILE>      Reduce a REAL series instead of the generated one (same
                             CSV rules as --comp-csv; --ds-points caps it)
        --ds-parallel <N>    Reduce in N parallel chunks (partials merged);
                             the merged result is identical to serial [default: 1]
        --ds-decimals <N>    Decimal places of the generated values (0..=12), or
                             `full` for the f64 signal's exact binary expansion (the
                             generator before 2026-10-09)               [default: 2]
        --ds-scaled          Time the integer-native path the stored-range downsample
                             takes (reduce_partial_scaled over one ScaledI64 column),
                             gated on equalling the BigDecimal reduce
        --ds-stride <N>      Seconds between input samples (>=1)        [default: 1]
        --ds-bucket <R>      Bucket resolution: s|m|h|d|w|mo|y     [default: minutes]
        --ds-aggs <LIST>     Reductions, comma-separated: min,max,avg,sum,first,
                             last,p50,p90,p95,p99          [default: min,max,avg,
                             sum,first,last]

SIZE PRESETS (any workload; --sparse, --gap-fill and --downsample take the sizes):
        --scale <NAME>       tiny | small | medium | large: a named table size (65 536 to
                             16 777 216 values) and sample count (1 hour to 1 month at one
                             sample per second). A preset fills a size knob still at its
                             default and leaves one you set alone; the preset name goes into
                             the profile name, so two grid sizes are never compared as one run.

BLOCK-MISSINGNESS OPTIONS (with --sparse; seeded by --seed):
        --sp-series <N>      Series (columns) in the table (>=1)        [default: 16]
        --sp-blocks <N>      Blocks per series (>=1)                   [default: 256]
        --sp-rows <N>        Rows in a block (>=1)                     [default: 128]
        --sp-density <PCT>   Share of (series x block) cells present,
                             1..=100                                   [default: 20]

GAP-FILL OPTIONS (with --gap-fill; seeded by --seed):
        --gf-points <N>      Samples generated before outages (>=2)  [default: 86400]
        --gf-stride <N>      Seconds between samples (>=1)              [default: 1]
        --gf-bucket <R>      Bucket resolution: s|m|h|d|w|mo|y     [default: minutes]
        --gf-outage <PCT>    Share of interior buckets lost to outages, 0..=90
                                                                       [default: 20]
        --gf-outage-len <N>  Mean outage length in buckets (>=1)        [default: 5]
        --gf-fill <M>        Fill: linear|cubic|quadratic|prev|null|<decimal>
                             (cubic/quadratic: a splimes spline) [default: linear]
        --gf-agg <A>         Reduction per bucket, scored on filled buckets
                                                                      [default: avg]
        --gf-csv <FILE>      Cut the outages from a REAL series instead (same CSV
                             rules as --comp-csv; --gf-points caps it); filled
                             buckets are scored against the real values removed

INGEST OPTIONS (with --ingest):
        --uci <FILE>         UCI household-power file (household_power_consumption.txt,
                             semicolon-separated, Date;Time;... header, `?` = missing)
                             [required]
        --uci-column <NAME>  Column to ingest [default: Global_active_power]
        --ingest-rows <N>    Data rows examined at most (missing rows inside the cap
                             are dropped, so fewer rows may load) [default: all]
        --ingest-batch <N>   Rows sealed per batch into the SegmentStore [default: 1024]
                             (each rep ingests into a fresh store; only the seals are
                             timed; correctness is an exact read-back of every row)
        --ingest-growth <LIST>
                             Growth curve instead: one store ingests the corpus, laid end
                             to end, up to each checkpoint in turn (e.g. 1M,10M,100M,1B;
                             k/M/B suffixes), one result per stage with its per-batch
                             seal latency; gated on the store's row count, time span and
                             segment order and an exact read-back of both ends (--reps
                             does not apply)
        --ingest-online <READERS>
                             Online ingest + query instead: seal the corpus once alone,
                             then again while READERS tasks query it without pause (half
                             at the newest sealed row, half anywhere in what is sealed),
                             then rerun those queries on the finished store; every query
                             is compared exactly with the corpus. Latency is the queries
                             during the ingest; the baselines go in `online` (--seed
                             picks the windows; --reps does not apply)
        --ingest-online-rows <N>
                             Rows the online run seals, the corpus laid end to end
                             (k/M/B suffixes) [default: the corpus once]
        --ingest-online-window <ROWS>
                             Rows per online query [default: 1440, one day of minutes]
        --compressed-query <QUERIES>
                             Compressed query instead: seal the corpus once, then per
                             window size (1h, 1d, 1w, 30d, 1y of minutes) run QUERIES
                             seeded windows both in the store (`downsample_range`) and
                             by decoding then reducing; the two must agree exactly.
                             One report per window size; latency is the in-store path,
                             the baseline goes in `compressed_query` (--seed picks the
                             windows; --reps does not apply)
        --compressed-query-rows <N>
                             Rows the compressed-query store holds, the corpus laid end
                             to end (k/M/B suffixes) [default: the corpus once]
        --compressed-query-compact <ROWS>
                             Then compact the store to segments of ROWS rows and ask
                             the same windows again, as `-compacted` results that must
                             answer exactly as before (post-compaction reads)
        --failure <kill-ingest|kill-ingest-tagged|kill-compaction|kill-compaction-tagged|corrupt-segment|corrupt-segment-tagged|all>
                             Failure tests instead: a child process (this binary) seals
                             the corpus, or compacts a store of it, and is SIGKILLed at
                             a seeded point; or one seeded byte of a closed store's
                             segment is flipped. The reopened store must hold every
                             acknowledged row exactly and never serve a wrong value.
                             One report per test; latency is the reopen time
        --failure-rows <N>   Rows each rep's store is fed [default: 1M]
        --failure-tagged-rows <N>
                             Rows each series of a tagged test's store is fed; the
                             tagged tests write 3 series, so a third of
                             --failure-rows matches the untagged tests' work
                             [default: --failure-rows]
        --failure-reps <N>   Failures per test [default: 5]
        --failure-compact-to <ROWS>
                             Segment rows the killed compaction aims at [default: 65536]
        --failure-kill-within-ms <MS>
                             The compaction is killed a seeded 0..MS ms in [default: 2000]
        --crash-matrix       Crash matrix instead (D-S21, SOA-9 crash_kill9): every
                             failure test at every matrix seed, one report holding
                             every cell; the run fails if any cell fails
        --crash-matrix-seeds <N>
                             Seeds per failure, derived from --seed [default: 3]
        --query-mix <OPS>
                             Seeded query mix instead: seal the corpus, then run OPS
                             operations whose lanes (ingest a batch, look up a point,
                             scan a range) are drawn from --seed as the soak harness
                             draws them; every read is checked exactly. One report
                             per lane
        --query-mix-rows <N>
                             Rows the store starts with (k/M/B suffixes)
                             [default: the corpus once]
        --query-mix-range <ROWS>
                             Rows per range scan [default: 1440, one day of minutes]
        --query-mix-weights <INGEST,POINT,RANGE>
                             Relative lane weights [default: 60,20,20, the soak mix]
        --analytics-pipeline <ROWS>
                             Analytics pipeline instead: per rep, a fresh legacy database
                             under WEFT_DATA_DIR (required) captures the corpus' first
                             ROWS minus the tail, runs weft-orchestration's Pipeline
                             stage by stage, captures the tail and runs it again; the
                             peak and valley detectors must match a reference from the
                             raw rows. Latency is the first run (--reps fresh databases)
        --analytics-tail <ROWS>
                             Rows held back for the incremental run [default: a tenth]
        --analytics-batch <N>
                             The pipeline's batch size, in minutes [default: 1440]

FAN-OUT OPTIONS (with --fan-out; seeded by --seed):
        --fo-series-steps <LIST>
                             Series-count ladder rungs, comma-separated integers
                                                  [default: 1,10,100,1000]
        --fo-rows <N>       Rows ingested into each series (>=1)      [default: 1000]
        --fo-window-secs <N>
                             Read window in seconds                      [default: 1000]

GPU-MEMORY OPTIONS (with --gpu-memory; needs a hardware GPU; seeded by --seed):
        --gm-rounds <N>      Rounds; each calls every size once       [default: 20]
        --gm-sizes <LIST>    Output points per call, comma-separated
                                               [default: 16384,1048576,4194304]
        --gm-knots <N>       Input knots per call                    [default: 1000]
        --gm-pool-mib <N>    Start the GPU with this pool cap  [default: splimes' 512]
        --gm-soak-secs <N>   Keep running rounds (at least --gm-rounds) for N seconds;
                             device memory is sampled after every call, and steady
                             growth after round 1 fails the run as a leak
        --gm-smi-ms <N>      nvidia-smi memory.used cross-check interval; 0 = off
                                                                    [default: 1000]

GPU-ECONOMICS OPTIONS (with --gpu-economics; GPU lanes skip without a GPU; seeded by --seed):
        --ge-points <N>      Output points per call                [default: 1048576]
        --ge-knots <N>       Input knots per call                    [default: 10000]
        --ge-calls <N>       Timed calls per fallback lane             [default: 30]
        --ge-lanes <LIST>    Fallback lanes: cpu,parallel,gpu-f64,gpu-f32,auto
                                                                   [default: all five]
        --ge-concurrency <LIST>
                             Concurrent callers per step        [default: 1,2,4,8,16]
        --ge-calls-per-caller <N>
                             Calls per contention caller               [default: 10]
        --ge-contention <LIST>
                             Contention lanes                   [default: gpu-f64,cpu]
        --ge-cold-spawns <N> Child processes per cold-start mode; 0 skips [default: 5]
        --ge-no-adapter <on|off>
                             Run the hidden-driver child            [default: on]
        --ge-smi-ms <N>      nvidia-smi sampling interval; 0 is off   [default: 100]

SYNTHETIC OPTIONS (with --synthetic):
        --seed <N>           Generator seed, decimal or 0x-hex     [default: flagship]
        --points <N>         Sample count (>=2)                    [default: 480]
        --missingness <F>    Gap fraction in [0, 1]                [default: 0.20]
        --jitter <F>         Timestamp jitter fraction in [0, 1]   [default: 0.60]
        --noise <F>          Sample noise amplitude (>=0; 0=clean) [default: 2.0]
        --decimals <N>       Round samples to N decimal places (0..=12) or `full`;
                             set it for throughput runs, since ~50-digit inputs
                             interpolate ~2x slower at scale        [default: full]
        --shape <S>          Ground-truth signal: multisine|sawtooth|step|
                             dampedsine                       [default: multisine]

OPTIONS:
        --precision <P>      Timestamp precision: ns|us|ms|s         [default: ns]
        --spline <S>         Spline: linear|quadratic|cubic|poly[:N], N in 1..=8
                                                                [default: cubic]
        --resolution <R>     Output grid: ns|us|ms|s|m|h|d|w|mo|y    [default: s]
        --reps <N>           Timed repetitions (>0)                  [default: 10]
        --out-dir <DIR>      Report output directory          [default: reports/json]
        --name <NAME>        Profile name      [default: input stem / flagship name]
    -c, --compare            Also run the portable baseline suite (linear +
                             forward-fill) for comparison
        --stored             Also run the stored WeftDB adapter: the dataset is
                             sealed into a SegmentStore before timing and each
                             rep interpolates on read from it
        --html               Also write a human-readable HTML report alongside
                             the JSON artifact
        --markdown-report    Also write the results as a Markdown table (.md)
        --csv-report         Also write the results as CSV (.csv)
        --prom               Also write the results as Prometheus text (.prom), for a
                             node-exporter textfile collector or a Pushgateway and the
                             Grafana dashboard in bench/grafana/
        --parquet            Also write the results as a flat Parquet table (one
                             row per result) beside the JSON, for DuckDB/Polars/
                             Grafana queries across many runs
        --no-manifest        Don't write the run manifest beside the report. By default every run
                             also writes <report-stem>.manifest.json: the provenance record
                             (toolchain, build profile, hardware, allow-listed environment, sha256
                             of the report) that a published benchmark claim points at. Capture
                             refuses to write a manifest it cannot verify.
        --claim <ID>         Record this run as evidence for claim <ID> in the manifest
        --label <N>=<V>      Operator label recorded in the manifest; repeat for more than one
        --no-gpu-calibrate   Don't calibrate the interpolation backends first. By
                             default an interpolation run calls splimes::calibrate()
                             once (several seconds), as weft-server does at startup,
                             so Backend::Auto uses the GPU and rayon where they are
                             faster on this machine; the calibration and thresholds
                             are printed and recorded in the report
    -h, --help               Print this help

VERIFY:
    weft-bench verify <MANIFEST>
        Re-check a run manifest: every required provenance field is present, nothing in it still
        looks like a credential, the report it points at exists and hashes to the sha256 recorded
        at capture, and its measure set is usable. Prints every problem it finds and exits non-zero.
        A manifest with no recorded source revision, or compiled from a modified tree, is reported
        as not verified: those two are about the tree rather than the record, so --accept-advisories
        tolerates them (useful for a development run that will never back a claim).

COMBINE:
    weft-bench combine --out <FILE.json> <RUN.json> <RUN.json>...
        Pool separate runs of one benchmark (the same results over the same datasets on the same
        machine, each written by schema v28 or later) into one report. Each result keeps every
        run's raw samples, and its intervals are drawn runs-first, so they include the spread
        between runs that one run's own intervals cannot see; `between_run` records each run's
        p50 and the spread. A run that answered differently (result_sha256) fails correctness.
        Every run's manifest must verify and name this binary's clean revision, and the combined
        report gets a manifest of its own. Exits non-zero unless the combined report is publishable.
        --out FILE.json      Where the combined report goes (required)
        --no-manifest        Skip the provenance check and the manifest (development runs)

EXPORT:
    weft-bench export <REPORT.json> --format md|csv|prom [--out FILE]
        Render a stored report (a combined one included) as a Markdown table, CSV, or Prometheus
        text exposition, to FILE or standard output. Every row carries its gate.

SWEEP:
    weft-bench sweep KNOB=v1,v2,... [--out-dir=DIR] -- <RUN ARGS>...
        Run the benchmark once per value of KNOB, a run flag (--ingest-batch, --ingest-online,
        --points, --sp-series, ...) or `threads` (the worker pool, RAYON_NUM_THREADS). Each
        value's report and manifest go in DIR/<knob>=<value>; DIR/sweep.json and sweep.md lay
        every result out as a curve and name its knee, the first value past which a step gains
        less than 10% throughput. Exits non-zero if a run or a gate failed.
        --out-dir=DIR        Where the runs and the summary go [default: reports/sweep]

COMPARE:
    weft-bench compare <BASELINE.json> <CANDIDATE.json>
        Decide whether the candidate run is materially slower than the baseline. Workloads pair
        by profile, adapter, workload and dataset shape; a measure counts as a regression only
        when it worsens by more than --threshold AND the two runs' bootstrap intervals do not
        overlap. A move beyond the threshold whose intervals still overlap is reported as
        suspicious and does not fail the gate unless --strict is given. Measures with no
        interval to begin with (throughput, size, ratio, count) can only ever be suspicious.
        Refuses to compare across operating systems or architectures unless --ignore-provenance
        is given, and treats comparing nothing at all as a failure, because a renamed workload
        would otherwise report success. Exits non-zero on a regression or a refusal.
        --threshold N        Percentage above 0 and at most 100 (default 10)
        --ignore-provenance  Compare across platforms, recording the difference as a note
        --strict             Also fail on a suspicious move that is still inside the noise
        --json PATH          Write the machine-readable verdict
        --markdown PATH      Write the same verdict as a markdown table

The report is written as <out-dir>/<profile>__<adapters>.json (e.g.
`__weftdb.json`, or `__weftdb+baseline-linear+baseline-forward-fill.json` under
--compare) beside `<profile>__<adapters>.manifest.json`, and the process exits
non-zero if any run's correctness gate does not pass.
";

#[cfg(test)]
mod tests {
	use super::*;

	fn run_cli(args: &[&str]) -> Result<Command, String> {
		Cli::from_args(args.iter().map(ToString::to_string))
	}

	#[test]
	fn ingest_online_takes_readers_rows_and_a_window_and_stands_alone() {
		let cli = expect_run(&["--ingest", "--uci", "u.txt", "--ingest-online", "4", "--ingest-online-rows", "100M", "--ingest-online-window", "60"]);
		assert_eq!((cli.ingest_online, cli.ingest_online_rows, cli.ingest_online_window), (4, Some(100_000_000), 60));
		let plain = expect_run(&["--ingest", "--uci", "u.txt"]);
		assert_eq!((plain.ingest_online, plain.ingest_online_rows, plain.ingest_online_window), (0, None, 1_440));
		for bad in [&["--ingest-online", "0"][..], &["--ingest-online", "2", "--ingest-online-rows", "1M,2M"][..], &["--ingest-online", "2", "--ingest-online-window", "0"][..], &["--ingest-online-rows", "1M"][..], &["--ingest-online", "2", "--ingest-growth", "1M,2M"][..]] {
			let args: Vec<&str> = ["--ingest", "--uci", "u.txt"].into_iter().chain(bad.iter().copied()).collect();
			assert!(run_cli(&args).is_err(), "{bad:?}");
		}
		assert!(run_cli(&["--gap-fill", "--ingest-online", "2"]).unwrap_err().contains("needs `--ingest`"));
	}

	#[test]
	fn analytics_pipeline_takes_rows_a_tail_and_a_batch_and_stands_alone() {
		let cli = expect_run(&["--ingest", "--uci", "u.txt", "--analytics-pipeline", "100k", "--analytics-tail", "500", "--analytics-batch", "60"]);
		assert_eq!((cli.analytics_rows, cli.analytics_tail, cli.analytics_batch), (Some(100_000), Some(500), 60));
		let plain = expect_run(&["--ingest", "--uci", "u.txt"]);
		assert_eq!((plain.analytics_rows, plain.analytics_tail, plain.analytics_batch), (None, None, 1_440));
		for bad in [&["--analytics-tail", "5"][..], &["--analytics-pipeline", "1k", "--analytics-batch", "0"][..], &["--analytics-pipeline", "1k", "--compressed-query", "2"][..], &["--analytics-pipeline", "1k", "--ingest-online", "2"][..]] {
			let args: Vec<&str> = ["--ingest", "--uci", "u.txt"].into_iter().chain(bad.iter().copied()).collect();
			assert!(run_cli(&args).is_err(), "{bad:?}");
		}
		assert!(run_cli(&["--gap-fill", "--analytics-pipeline", "1k"]).unwrap_err().contains("needs `--ingest`"));
	}

	#[test]
	fn failure_takes_a_test_or_all_and_stands_alone() {
		let cli = expect_run(&["--ingest", "--uci", "u.txt", "--failure", "all", "--failure-rows", "2M", "--failure-reps", "3"]);
		assert_eq!((cli.failure.len(), cli.failure_rows, cli.failure_tagged_rows, cli.failure_reps), (6, 2_000_000, None, 3));
		assert_eq!(expect_run(&["--ingest", "--uci", "u.txt", "--failure", "all", "--failure-tagged-rows", "334k"]).failure_tagged_rows, Some(334_000));
		assert_eq!(expect_run(&["--ingest", "--uci", "u.txt", "--failure", "kill-ingest"]).failure, [weft_bench::failure::Failure::KillIngest]);
		assert_eq!(expect_run(&["--ingest", "--uci", "u.txt", "--failure", "kill-ingest-tagged"]).failure, [weft_bench::failure::Failure::KillIngestTagged]);
		assert_eq!(expect_run(&["--ingest", "--uci", "u.txt", "--failure", "kill-compaction-tagged"]).failure, [weft_bench::failure::Failure::KillCompactionTagged]);
		assert_eq!(expect_run(&["--ingest", "--uci", "u.txt", "--failure", "corrupt-segment-tagged"]).failure, [weft_bench::failure::Failure::CorruptSegmentTagged]);
		for bad in [&["--ingest", "--uci", "u.txt", "--failure", "power-loss"][..], &["--failure", "kill-ingest"][..], &["--ingest", "--uci", "u.txt", "--failure", "all", "--query-mix", "3"][..], &["--ingest", "--uci", "u.txt", "--failure", "all", "--failure-tagged-rows", "1"][..], &["--ingest", "--uci", "u.txt", "--failure", "all", "--failure-tagged-rows", "1,2"][..]] {
			assert!(run_cli(bad).is_err(), "{bad:?}");
		}
	}

	#[test]
	fn crash_matrix_stands_alone_and_takes_a_seed_count() {
		let cli = expect_run(&["--ingest", "--uci", "u.txt", "--crash-matrix", "--crash-matrix-seeds", "5"]);
		assert_eq!((cli.corpus_switches.crash_matrix, cli.crash_matrix_seeds), (true, 5));
		assert_eq!(expect_run(&["--ingest", "--uci", "u.txt", "--crash-matrix"]).crash_matrix_seeds, 3);
		for bad in [&["--ingest", "--uci", "u.txt", "--crash-matrix", "--failure", "all"][..], &["--crash-matrix"][..], &["--ingest", "--uci", "u.txt", "--crash-matrix", "--query-mix", "3"][..]] {
			assert!(run_cli(bad).is_err(), "{bad:?}");
		}
	}

	#[test]
	fn query_mix_takes_ops_rows_range_and_weights_and_stands_alone() {
		let cli = expect_run(&["--ingest", "--uci", "u.txt", "--query-mix", "500", "--query-mix-rows", "1M", "--query-mix-range", "60", "--query-mix-weights", "0,1,3"]);
		assert_eq!((cli.query_mix, cli.query_mix_rows, cli.query_mix_range), (500, Some(1_000_000), 60));
		assert_eq!(cli.query_mix_weights, weft_bench::LaneWeights { ingest: 0, point_lookup: 1, range_scan: 3 });
		for bad in [&["--ingest", "--query-mix-weights", "0,0,0"][..], &["--ingest", "--query-mix-weights", "1,2"][..], &["--ingest", "--query-mix-rows", "1M"][..], &["--query-mix", "5"][..], &["--ingest", "--query-mix", "5", "--compressed-query", "2"][..]] {
			assert!(run_cli(bad).is_err(), "{bad:?}");
		}
	}

	#[test]
	fn compressed_query_takes_queries_and_rows_and_stands_alone() {
		let cli = expect_run(&["--ingest", "--uci", "u.txt", "--compressed-query", "200", "--compressed-query-rows", "100M"]);
		assert_eq!((cli.compressed_query, cli.compressed_query_rows), (200, Some(100_000_000)));
		assert_eq!(expect_run(&["--ingest", "--uci", "u.txt", "--compressed-query", "2", "--compressed-query-compact", "1000000"]).compressed_query_compact, Some(1_000_000));
		assert!(run_cli(&["--ingest", "--uci", "u.txt", "--compressed-query-compact", "1000000"]).is_err());
		let plain = expect_run(&["--ingest", "--uci", "u.txt"]);
		assert_eq!((plain.compressed_query, plain.compressed_query_rows), (0, None));
		for bad in [&["--compressed-query", "0"][..], &["--compressed-query", "2", "--compressed-query-rows", "1M,2M"][..], &["--compressed-query-rows", "1M"][..], &["--compressed-query", "2", "--ingest-online", "2"][..], &["--compressed-query", "2", "--ingest-growth", "1M,2M"][..]] {
			let args: Vec<&str> = ["--ingest", "--uci", "u.txt"].into_iter().chain(bad.iter().copied()).collect();
			assert!(run_cli(&args).is_err(), "{bad:?}");
		}
		assert!(run_cli(&["--gap-fill", "--compressed-query", "2"]).unwrap_err().contains("needs `--ingest`"));
	}

	#[test]
	fn ingest_growth_takes_rising_checkpoints_with_suffixes_and_needs_ingest() {
		let cli = expect_run(&["--ingest", "--uci", "u.txt", "--ingest-growth", "1M,10M,100M,1B"]);
		assert_eq!(cli.ingest_growth, [1_000_000, 10_000_000, 100_000_000, 1_000_000_000]);
		assert_eq!(expect_run(&["--ingest", "--uci", "u.txt", "--ingest-growth", "5k, 20000"]).ingest_growth, [5_000, 20_000]);
		assert_eq!(expect_run(&["--ingest", "--uci", "u.txt"]).ingest_growth, Vec::<u64>::new());
		for bad in ["10M,1M", "1M,1M", "1", "x", "1M,", "99999999999B"] {
			assert!(run_cli(&["--ingest", "--uci", "u.txt", "--ingest-growth", bad]).is_err(), "{bad}");
		}
		assert!(run_cli(&["--gap-fill", "--ingest-growth", "1M"]).unwrap_err().contains("needs `--ingest`"));
	}

	fn expect_run(args: &[&str]) -> Cli {
		match run_cli(args).expect("args should parse") {
			Command::Run(cli) => *cli,
			Command::Help => panic!("expected a run, got help"),
			Command::Verify { .. } => panic!("expected a run, got verify"),
			Command::Compare { .. } => panic!("expected a run, got compare"),
			Command::Combine { .. } => panic!("expected a run, got combine"),
			Command::Sweep { .. } => panic!("expected a run, got sweep"),
			Command::Export { .. } => panic!("expected a run, got export"),
			Command::SoakRun { .. } => panic!("expected a run, got soak-run"),
			Command::SoakCompare { .. } => panic!("expected a run, got soak-compare"),
		}
	}

	#[test]
	fn a_run_records_a_manifest_unless_told_otherwise() {
		let cli = expect_run(&["--synthetic"]);
		assert!(cli.outputs.manifest, "the manifest is on by default: provenance is the default, not an extra step");
		assert_eq!(cli.claim, None);
		assert_eq!(cli.labels, [] as [(std::string::String, std::string::String); 0]);
		let cli = expect_run(&["--synthetic", "--no-manifest"]);
		assert!(!cli.outputs.manifest);
	}

	#[test]
	fn claim_and_labels_parse_and_repeat() {
		let cli = expect_run(&["--synthetic", "--claim=EVI-3", "--label", "operator=ci", "--label", "nightly=true"]);
		assert_eq!(cli.claim.as_deref(), Some("EVI-3"));
		assert_eq!(cli.labels, vec![("operator".to_string(), "ci".to_string()), ("nightly".to_string(), "true".to_string())]);
		assert_eq!(run_cli(&["--synthetic", "--label", "oops"]).unwrap_err(), "--label wants name=value, got `oops`");
		assert_eq!(run_cli(&["--synthetic", "--label", "=value"]).unwrap_err(), "--label needs a non-empty name, got `=value`");
	}

	#[test]
	fn verify_subcommand_takes_one_manifest_and_one_flag() {
		match run_cli(&["verify", "reports/json/run.manifest.json"]).expect("verify parses") {
			Command::Verify { manifest, accept_advisories } => {
				assert_eq!(manifest, PathBuf::from("reports/json/run.manifest.json"));
				assert!(!accept_advisories);
			}
			other => panic!("expected verify, got {other:?}"),
		}
		match run_cli(&["verify", "a.json", "--accept-advisories"]).expect("advisory flag parses") {
			Command::Verify { accept_advisories, .. } => assert!(accept_advisories),
			other => panic!("expected verify, got {other:?}"),
		}
		assert_eq!(run_cli(&["verify"]).unwrap_err(), "verify needs a manifest path: weft-bench verify <MANIFEST>");
		match run_cli(&["combine", "--out", "all.json", "r1.json", "r2.json", "--no-manifest"]).expect("combine parses") {
			Command::Combine { runs, out, no_manifest } => assert_eq!((runs, out, no_manifest), (vec![PathBuf::from("r1.json"), PathBuf::from("r2.json")], PathBuf::from("all.json"), true)),
			_ => panic!("not a combine"),
		}
		assert!(run_cli(&["combine", "--out", "all.json", "r1.json"]).unwrap_err().starts_with("combine needs at least two runs"));
		assert!(matches!(run_cli(&["export", "r.json", "--format", "prom"]), Ok(Command::Export { format: weft_bench::export::Format::Prometheus, out: None, .. })));
		assert!(matches!(run_cli(&["export", "r.json", "--format", "csv", "--out", "r.csv"]), Ok(Command::Export { out: Some(_), .. })));
		assert!(run_cli(&["export", "r.json", "--format", "xml"]).is_err());
		assert_eq!(expect_run(&["-s", "--prom", "--csv-report"]).exports, [weft_bench::export::Format::Prometheus, weft_bench::export::Format::Csv]);
		assert_eq!(run_cli(&["combine", "r1.json", "r2.json"]).unwrap_err(), "combine needs --out <FILE.json>");
		match run_cli(&["sweep", "--ingest-batch=1024,65536", "--out-dir=sw", "--", "--ingest", "--uci", "u.txt"]).expect("sweep parses") {
			Command::Sweep { knob, values, out_dir, args } => assert_eq!((knob.as_str(), values, out_dir, args), ("--ingest-batch", vec!["1024".to_string(), "65536".to_string()], PathBuf::from("sw"), vec!["--ingest".to_string(), "--uci".to_string(), "u.txt".to_string()])),
			_ => panic!("not a sweep"),
		}
		assert!(matches!(run_cli(&["sweep", "threads=1,2", "--", "--synthetic"]), Ok(Command::Sweep { .. })));
		for bad in [&["sweep", "--", "--synthetic"][..], &["sweep", "--ingest-batch=1k,64k", "--", "--ingest", "--ingest-batch", "8"][..], &["sweep", "--reps=0,3", "--", "--synthetic"][..], &["sweep", "--points=1,2", "--", "--synthetic", "--out-dir", "x"][..], &["sweep", "--ingest-batch=1k,64k", "--", "verify", "m.json"][..]] {
			assert!(run_cli(bad).is_err(), "{bad:?}");
		}
		assert_eq!(run_cli(&["verify", "a.json", "b.json"]).unwrap_err(), "unexpected argument `b.json`; `verify` takes one manifest path");
		assert_eq!(run_cli(&["verify", "a.json", "--reps", "3"]).unwrap_err(), "unknown flag `--reps` for `verify`");
	}

	#[test]
	fn a_bare_word_after_verify_is_not_treated_as_an_input_file() {
		// A positional is the input path for a run, so `verify` must be claimed before that rule.
		let cli = expect_run(&["data.lp", "--field", "usage"]);
		assert_eq!(cli.input, Some(PathBuf::from("data.lp")));
	}

	#[test]
	fn the_manifest_sits_beside_its_report_with_the_same_stem() {
		// `RunManifest::report_path` recovers the report from the manifest's stem, which only works
		// while this naming rule holds.
		assert_eq!(manifest_path_for(Path::new("reports/json/heavy__weftdb.json")), PathBuf::from("reports/json/heavy__weftdb.manifest.json"));
	}

	#[test]
	fn parses_required_flags_with_defaults() {
		let cli = expect_run(&["--input", "data.lp", "--field", "usage"]);
		assert_eq!(cli.input, Some(PathBuf::from("data.lp")));
		assert_eq!(cli.field, Some("usage".to_string()));
		assert_eq!(cli.mode, InputMode::LineProtocol, "line-protocol is the default mode");
		assert_eq!(cli.precision, TimestampPrecision::Nanoseconds);
		assert_eq!(cli.spline, Spline::Cubic);
		assert_eq!(cli.resolution, Resolution::Seconds);
		assert_eq!(cli.reps, 10);
		assert_eq!(cli.out_dir, PathBuf::from("reports").join("json"));
		assert_eq!(cli.name, None);
		assert!(!cli.switches.compare, "comparison is off unless requested");
	}

	#[test]
	fn synthetic_mode_needs_no_input_and_carries_knob_defaults() {
		let cli = expect_run(&["--synthetic"]);
		assert_eq!(cli.mode, InputMode::Synthetic);
		assert_eq!(cli.input, None);
		assert_eq!(cli.field, None);
		// Knob defaults mirror the flagship profile.
		let flagship = InterpolationProfile::interpolation_heavy_irregular();
		assert_eq!(cli.seed, flagship.seed);
		assert_eq!(cli.points, flagship.input_points);
		assert!((cli.missingness - flagship.missingness_fraction).abs() < f64::EPSILON);
		assert!((cli.jitter - flagship.jitter_fraction).abs() < f64::EPSILON);
		assert!((cli.noise - flagship.noise_amplitude).abs() < f64::EPSILON);
	}

	#[test]
	fn synthetic_knobs_parse_including_hex_seed() {
		let cli = expect_run(&["-s", "--seed", "0xBEEF", "--points", "120", "--missingness", "0.1", "--jitter", "0.0"]);
		assert_eq!(cli.mode, InputMode::Synthetic);
		assert_eq!(cli.seed, 0xBEEF);
		assert_eq!(cli.points, 120);
		assert!((cli.missingness - 0.1).abs() < 1e-12);
		assert!((cli.jitter - 0.0).abs() < f64::EPSILON);
	}

	/// The `soak-run` subcommand parser returns `Command::SoakRun`; pull the seed
	/// out of it. Kept separate from `expect_run`, which rejects that command.
	fn soak_seed(args: &[&str]) -> u64 {
		// `soak-run` requires `--name`, `--seed`, `--duration-secs`, `--ticks`,
		// `--window-ticks`, `--out-dir`, `--report` and `--honesty` (all of them;
		// none falls back to a default), and the tests below only exercise the
		// `--seed` argument, so supply the rest here rather than repeating them
		// at every call site.
		let mut full: Vec<&str> = vec!["soak-run", "--name", "seed-977", "--ticks", "10", "--duration-secs", "60", "--window-ticks", "10", "--out-dir", "out", "--report", "report.json", "--honesty", "honesty.json"];
		full.extend(args.iter().copied());
		match run_cli(&full).expect("soak-run args should parse") {
			Command::SoakRun { seed, .. } => seed,
			other => panic!("expected soak-run, got {other:?}"),
		}
	}

	#[test]
	fn soak_run_seed_accepts_decimal_and_hex_forms() {
		// The two parser paths must agree on the forms they accept: the main
		// parser has always taken decimal and 0x-hex, and the soak-run parser
		// now goes through the same helper (issue #977).
		assert_eq!(soak_seed(&["--name", "t", "--seed", "255", "--duration-secs", "60"]), 255);
		assert_eq!(soak_seed(&["--name", "t", "--seed", "0xff", "--duration-secs", "60"]), 255);
		assert_eq!(soak_seed(&["--name", "t", "--seed", "0xFF", "--duration-secs", "60"]), 255);
		assert_eq!(expect_run(&["-s", "--seed", "0xff"]).seed, soak_seed(&["--name", "t", "--seed", "0xff", "--duration-secs", "60"]));
	}

	#[test]
	fn soak_run_seed_rejects_values_the_main_parser_also_rejects() {
		for bad in ["deadbeef", "-1", "abc", ""] {
			let err = run_cli(&["soak-run", "--name", "t", "--seed", bad, "--duration-secs", "60"]).unwrap_err();
			assert!(err.contains("--seed"), "`{bad}` must name the flag, got `{err}`");
			let main_err = run_cli(&["-s", "--seed", bad]).unwrap_err();
			assert!(main_err.contains("--seed"), "main parser must also reject `{bad}`");
		}
	}

	#[test]
	fn soak_tick_deadlines_spread_evenly_over_the_planned_duration() {
		let start = Instant::now();
		// The nightly shape: 900 s / 900 ticks is one tick per second.
		assert_eq!(soak_tick_deadline(start, 900, 900, 0), start, "tick 0 starts at the run start");
		assert_eq!(soak_tick_deadline(start, 900, 900, 1) - start, Duration::from_secs(1), "tick 1 is one interval in");
		assert_eq!(soak_tick_deadline(start, 900, 900, 899) - start, Duration::from_secs(899), "the last tick starts one interval before the planned end");
		// The calibration shape: 36000 s / 36000 ticks, same one-second grid.
		assert_eq!(soak_tick_deadline(start, 36000, 36000, 36000 - 1) - start, Duration::from_secs(35999));
		// A non-unit interval spreads the same way (10 s over 4 ticks).
		assert_eq!(soak_tick_deadline(start, 10, 4, 2) - start, Duration::from_millis(5000));
		// Deadlines are monotonic: a slow tick never moves a later tick earlier.
		let mut prev = start;
		for tick in 0..900 {
			let deadline = soak_tick_deadline(start, 900, 900, tick);
			assert!(deadline >= prev, "deadline for tick {tick} must not precede the previous deadline");
			prev = deadline;
		}
	}

	#[test]
	fn sleep_until_returns_immediately_for_a_passed_deadline() {
		let past = Instant::now().checked_sub(Duration::from_secs(1)).expect("a second ago must be representable");
		let before = Instant::now();
		sleep_until(past);
		assert!(before.elapsed() < Duration::from_millis(100), "a passed deadline must not sleep");
	}

	#[test]
	fn point_lookup_mode_needs_no_input_and_carries_knob_defaults() {
		let cli = expect_run(&["--point-lookup"]);
		assert_eq!(cli.mode, InputMode::PointLookup);
		assert_eq!(cli.input, None);
		assert_eq!(cli.field, None);
		// Knob defaults mirror the flagship point-lookup profile.
		let pl = PointLookupParams::default();
		assert_eq!(cli.pl_rows, pl.point_count);
		assert_eq!(cli.pl_queries, pl.query_count);
		assert!(!cli.corpus_switches.irregular, "regular (closed-form) is the default corpus");
		assert!((cli.pl_absent - pl.absent_fraction).abs() < f64::EPSILON);
		assert_eq!(cli.pl_mode, pl.mode);
	}

	#[test]
	fn point_lookup_knobs_parse_including_mode_and_irregular() {
		let cli = expect_run(&["-p", "--pl-rows", "5000", "--pl-queries", "256", "--irregular", "--pl-absent", "0.5", "--pl-mode", "single"]);
		assert_eq!(cli.mode, InputMode::PointLookup);
		assert_eq!(cli.pl_rows, 5_000);
		assert_eq!(cli.pl_queries, 256);
		assert!(cli.corpus_switches.irregular);
		assert!((cli.pl_absent - 0.5).abs() < 1e-12);
		assert_eq!(cli.pl_mode, LookupMode::Single, "single mode parsed");
	}

	#[test]
	fn range_fetch_mode_needs_no_input_and_carries_knob_defaults() {
		let cli = expect_run(&["--range-fetch"]);
		assert_eq!(cli.mode, InputMode::RangeFetch);
		assert_eq!(cli.input, None);
		assert_eq!(cli.field, None);
		let rf = RangeFetchParams::default();
		assert_eq!(cli.rf_rows, rf.point_count);
		assert_eq!(cli.rf_window, rf.window_rows);
		assert_eq!(cli.rf_windows, rf.window_count);
		assert!(!cli.corpus_switches.irregular, "regular is the default corpus");
	}

	#[test]
	fn range_fetch_knobs_parse() {
		let cli = expect_run(&["-r", "--rf-rows", "8000", "--rf-window", "250", "--rf-windows", "48", "--irregular"]);
		assert_eq!(cli.mode, InputMode::RangeFetch);
		assert_eq!(cli.rf_rows, 8_000);
		assert_eq!(cli.rf_window, 250);
		assert_eq!(cli.rf_windows, 48);
		assert!(cli.corpus_switches.irregular);
	}

	#[test]
	fn rows_per_page_parses_zero_and_positive_for_both_storage_workloads() {
		// The default is single-block (0) for both.
		let pl = PointLookupParams::default();
		let rf = RangeFetchParams::default();
		assert_eq!(expect_run(&["-p"]).pl_rows_per_page, pl.rows_per_page);
		assert_eq!(expect_run(&["-r"]).rf_rows_per_page, rf.rows_per_page);
		// A positive value seals a paged segment; 0 is explicitly allowed.
		assert_eq!(expect_run(&["-p", "--pl-rows-per-page", "512"]).pl_rows_per_page, 512);
		assert_eq!(expect_run(&["-r", "--rf-rows-per-page", "1024"]).rf_rows_per_page, 1_024);
		assert_eq!(expect_run(&["-p", "--pl-rows-per-page", "0"]).pl_rows_per_page, 0);
		assert!(run_cli(&["-p", "--pl-rows-per-page", "-1"]).unwrap_err().contains("rows-per-page"));
	}

	#[test]
	fn range_fetch_conflicts_are_rejected() {
		assert!(run_cli(&["--range-fetch", "--point-lookup"]).unwrap_err().contains("only one workload mode"));
		assert!(run_cli(&["--range-fetch", "--synthetic"]).unwrap_err().contains("only one workload mode"));
		assert!(run_cli(&["--range-fetch", "--input", "x.lp"]).unwrap_err().contains("cannot be combined with an input file"));
		assert!(run_cli(&["--range-fetch", "--compare"]).unwrap_err().contains("`--compare` has no meaning"));
	}

	#[test]
	fn gpu_economics_mode_parses_its_knobs() {
		use weft_bench::gpu_economics::Lane;
		let cli = expect_run(&["--gpu-economics"]);
		assert_eq!(cli.mode, InputMode::GpuEconomics);
		assert_eq!(cli.gpu_economics, weft_bench::gpu_economics::GpuEconomicsParams::default());
		let cli = expect_run(&["--gpu-economics", "--ge-points", "65536", "--ge-knots", "50", "--ge-calls", "3", "--ge-lanes", "cpu, gpu-f32", "--ge-concurrency", "1,4", "--ge-calls-per-caller", "2", "--ge-contention", "parallel", "--ge-cold-spawns", "0", "--ge-no-adapter", "off", "--ge-smi-ms", "0"]);
		let p = &cli.gpu_economics;
		assert_eq!((p.points, p.knots, p.calls, p.calls_per_caller, p.cold_spawns, p.no_adapter, p.smi_interval_ms), (65_536, 50, 3, 2, 0, false, 0));
		assert_eq!((p.lanes.clone(), p.contention.clone(), p.concurrency.clone()), (vec![Lane::Cpu, Lane::GpuF32], vec![Lane::Parallel], vec![1, 4]));
		assert!(run_cli(&["--gpu-economics", "--ge-lanes", "tpu"]).unwrap_err().contains("--ge-lanes"));
		assert!(run_cli(&["--gpu-economics", "--ge-concurrency", "0"]).unwrap_err().contains("--ge-concurrency"));
		assert!(run_cli(&["--gpu-economics", "--ge-no-adapter", "yes"]).unwrap_err().contains("--ge-no-adapter"));
		assert!(run_cli(&["--gpu-economics", "--gpu-memory"]).unwrap_err().contains("only one workload mode"));
	}

	#[test]
	fn gpu_memory_mode_parses_its_knobs() {
		let cli = expect_run(&["--gpu-memory"]);
		assert_eq!(cli.mode, InputMode::GpuMemory);
		assert_eq!(cli.gpu_memory, weft_bench::gpu_memory::GpuMemoryParams::default());
		let cli = expect_run(&["--gpu-memory", "--gm-rounds", "5", "--gm-sizes", "1024, 65536", "--gm-knots", "50", "--gm-pool-mib", "32"]);
		assert_eq!((cli.gpu_memory.rounds, cli.gpu_memory.sizes.clone(), cli.gpu_memory.knots, cli.gpu_memory.pool_mib), (5, vec![1_024, 65_536], 50, Some(32)));
		assert!(run_cli(&["--gpu-memory", "--gm-sizes", "10,x"]).unwrap_err().contains("--gm-sizes"));
		assert!(run_cli(&["--gpu-memory", "--gm-rounds", "0"]).unwrap_err().contains("--gm-rounds"));
		let cli = expect_run(&["--gpu-memory", "--gm-soak-secs", "1800", "--gm-smi-ms", "0"]);
		assert_eq!((cli.gpu_memory.soak_secs, cli.gpu_memory.smi_interval_ms), (Some(1_800), 0));
		assert!(run_cli(&["--gpu-memory", "--gm-soak-secs", "0"]).unwrap_err().contains("--gm-soak-secs"));
		assert!(run_cli(&["--gpu-memory", "--gm-smi-ms", "x"]).unwrap_err().contains("--gm-smi-ms"));
		assert!(run_cli(&["--gpu-memory", "-g"]).unwrap_err().contains("only one workload mode"));
	}

	#[test]
	fn gap_fill_mode_parses_its_knobs_and_rejects_bad_ones() {
		let cli = expect_run(&["--gap-fill"]);
		assert_eq!(cli.mode, InputMode::GapFill);
		assert_eq!(cli.gap_fill, GapFillParams::default());
		let cli = expect_run(&["-g", "--gf-points", "7200", "--gf-bucket", "s", "--gf-outage", "35", "--gf-outage-len", "3", "--gf-fill", "prev", "--gf-agg", "max", "--gf-stride", "2"]);
		let expected = GapFillParams { point_count: 7_200, input_stride_secs: 2, bucket_resolution: Resolution::Seconds, outage_percent: 35, mean_outage_buckets: 3, method: weft_reduce::Fill::Previous, aggregation: Aggregation::Max, ..GapFillParams::default() };
		assert_eq!(cli.gap_fill, expected);
		assert_eq!(expect_run(&["-g", "--gf-csv", "x.csv"]).csv.gap_fill, Some(PathBuf::from("x.csv")));
		assert_eq!(expect_run(&["-g", "--gf-fill", "0.5"]).gap_fill.method, weft_reduce::Fill::Value("0.5".parse().unwrap()));
		assert!(run_cli(&["-g", "--gf-outage", "95"]).unwrap_err().contains("--gf-outage"));
		assert!(run_cli(&["-g", "--gf-outage-len", "0"]).unwrap_err().contains("--gf-outage-len"));
		assert!(run_cli(&["-g", "--gf-fill", "nearest"]).unwrap_err().contains("invalid --gf-fill"));
		assert!(run_cli(&["-g", "--downsample"]).unwrap_err().contains("only one workload mode"));
		assert!(run_cli(&["-g", "--compare"]).unwrap_err().contains("`--compare` has no meaning in `--gap-fill` mode"));
	}

	#[test]
	fn downsample_mode_parses_with_knob_defaults_and_conflicts_rejected() {
		let cli = expect_run(&["--downsample"]);
		assert_eq!(cli.mode, InputMode::Downsample);
		let ds = DownsampleParams::default();
		assert_eq!(cli.ds_points, ds.point_count);
		assert_eq!(cli.ds_stride, ds.input_stride_secs);
		assert_eq!(cli.ds_bucket, ds.bucket_resolution);
		// Knobs parse, including the bucket resolution.
		let cli = expect_run(&["-d", "--ds-points", "5000", "--ds-stride", "5", "--ds-bucket", "h"]);
		assert_eq!(cli.ds_points, 5_000);
		assert_eq!(cli.ds_stride, 5);
		assert_eq!(cli.ds_bucket, Resolution::Hours);
		assert!(run_cli(&["-d", "--ds-stride", "0"]).unwrap_err().contains("--ds-stride must be >= 1"));
		// Generated values default to two places; `full` restores the pre-2026-10 generator.
		assert_eq!(cli.ds_decimals, Some(2));
		assert_eq!(expect_run(&["-d", "--ds-decimals", "4"]).ds_decimals, Some(4));
		assert_eq!(expect_run(&["-d", "--ds-decimals", "full"]).ds_decimals, None);
		assert!(run_cli(&["-d", "--ds-decimals", "13"]).unwrap_err().contains("invalid decimal places"));
		assert_eq!(expect_run(&["-s"]).decimals, None, "synthetic samples keep their exact expansion by default");
		assert_eq!(expect_run(&["-s", "--decimals", "2"]).decimals, Some(2));
		assert!(!expect_run(&["-d"]).corpus_switches.ds_scaled);
		assert!(expect_run(&["-d", "--ds-scaled"]).corpus_switches.ds_scaled);
		// Aggregations parse from a comma list (including percentiles) and reject unknowns.
		assert_eq!(cli.ds_aggs, Aggregation::ALL.to_vec(), "default is the six streaming reductions");
		assert_eq!(expect_run(&["-d", "--ds-aggs", "min,max,p99"]).ds_aggs, vec![Aggregation::Min, Aggregation::Max, Aggregation::P99]);
		assert!(run_cli(&["-d", "--ds-aggs", "min,bogus"]).unwrap_err().contains("invalid --ds-aggs token"));
		assert!(run_cli(&["-d", "--ds-aggs", " "]).unwrap_err().contains("at least one reduction"));
		// Conflicts: another mode, an input file, and --compare.
		assert!(run_cli(&["--downsample", "--compression"]).unwrap_err().contains("only one workload mode"));
		assert!(run_cli(&["--downsample", "--input", "x.lp"]).unwrap_err().contains("cannot be combined with an input file"));
		assert!(run_cli(&["--downsample", "--compare"]).unwrap_err().contains("`--compare` has no meaning"));
	}

	#[test]
	fn compression_mode_parses_with_knob_defaults_and_conflicts_rejected() {
		let cli = expect_run(&["--compression"]);
		assert_eq!(cli.mode, InputMode::Compression);
		let comp = CompressionParams::default();
		assert_eq!(cli.comp_rows, comp.point_count);
		assert_eq!(cli.comp_shape, comp.value_shape);
		// Knobs parse, including every shape alias.
		let cli = expect_run(&["-z", "--comp-rows", "7000", "--comp-shape", "trending"]);
		assert_eq!(cli.comp_rows, 7_000);
		assert_eq!(cli.comp_shape, ValueShape::Trending);
		assert_eq!(expect_run(&["-z", "--comp-shape", "jitter"]).comp_shape, ValueShape::Jitter);
		assert!(run_cli(&["-z", "--comp-shape", "triangle"]).unwrap_err().contains("invalid --comp-shape"));
		// A real corpus: path, value column and skip parse; bad numbers are rejected.
		let cli = expect_run(&["-z", "--comp-csv", "btc.csv", "--csv-value-col", "4", "--csv-skip", "3000000"]);
		assert_eq!((cli.csv.compression.as_deref(), cli.csv.value_column, cli.csv.skip_rows), (Some(std::path::Path::new("btc.csv")), 4, 3_000_000));
		assert_eq!(expect_run(&["-z"]).csv, CsvKnobs::default());
		assert!(run_cli(&["-z", "--comp-csv", "x.csv", "--csv-value-col", "four"]).unwrap_err().contains("invalid --csv-value-col"));
		assert_eq!(expect_run(&["-p", "--pl-csv", "btc.csv"]).csv.point_lookup.as_deref(), Some(std::path::Path::new("btc.csv")));
		assert_eq!(expect_run(&["-r", "--rf-csv", "btc.csv"]).csv.range_fetch.as_deref(), Some(std::path::Path::new("btc.csv")));
		assert_eq!(expect_run(&["-d", "--ds-csv", "btc.csv"]).csv.downsample.as_deref(), Some(std::path::Path::new("btc.csv")));
		// Conflicts: another mode, an input file, and --compare.
		assert!(run_cli(&["--compression", "--synthetic"]).unwrap_err().contains("only one workload mode"));
		assert!(run_cli(&["--compression", "--input", "x.lp"]).unwrap_err().contains("cannot be combined with an input file"));
		assert!(run_cli(&["--compression", "--compare"]).unwrap_err().contains("`--compare` has no meaning"));
	}

	#[test]
	fn range_fetch_knob_bounds_are_enforced() {
		assert!(run_cli(&["-r", "--rf-rows", "1"]).unwrap_err().contains(">= 2"));
		assert!(run_cli(&["-r", "--rf-window", "0"]).unwrap_err().contains(">= 1"));
		assert!(run_cli(&["-r", "--rf-windows", "0"]).unwrap_err().contains(">= 1"));
	}

	#[test]
	fn point_lookup_mode_flag_parses_single_and_batch() {
		assert_eq!(expect_run(&["-p", "--pl-mode", "single"]).pl_mode, LookupMode::Single);
		assert_eq!(expect_run(&["-p", "--pl-mode", "batch"]).pl_mode, LookupMode::Batch);
		assert_eq!(expect_run(&["-p", "--pl-mode=Batch"]).pl_mode, LookupMode::Batch);
		assert!(run_cli(&["-p", "--pl-mode", "triple"]).unwrap_err().contains("invalid --pl-mode"));
	}

	#[test]
	fn point_lookup_conflicts_are_rejected() {
		assert!(run_cli(&["--point-lookup", "--synthetic"]).unwrap_err().contains("only one workload mode"));
		assert!(run_cli(&["--point-lookup", "--input", "x.lp"]).unwrap_err().contains("cannot be combined with an input file"));
		assert!(run_cli(&["--point-lookup", "--field", "v"]).unwrap_err().contains("no meaning"));
		assert!(run_cli(&["--point-lookup", "--compare"]).unwrap_err().contains("`--compare` has no meaning"));
	}

	#[test]
	fn point_lookup_knob_bounds_are_enforced() {
		assert!(run_cli(&["-p", "--pl-rows", "1"]).unwrap_err().contains(">= 2"));
		assert!(run_cli(&["-p", "--pl-queries", "0"]).unwrap_err().contains(">= 1"));
		assert!(run_cli(&["-p", "--pl-absent", "1.5"]).unwrap_err().contains("[0, 1]"));
	}

	#[test]
	fn synthetic_conflicts_with_input_and_field_are_rejected() {
		assert!(run_cli(&["--synthetic", "--input", "x.lp"]).unwrap_err().contains("cannot be combined"));
		assert!(run_cli(&["--synthetic", "data.lp"]).unwrap_err().contains("cannot be combined"));
		assert!(run_cli(&["--synthetic", "--field", "v"]).unwrap_err().contains("no meaning"));
	}

	#[test]
	fn synthetic_knob_bounds_are_enforced() {
		assert!(run_cli(&["-s", "--points", "1"]).unwrap_err().contains(">= 2"));
		assert!(run_cli(&["-s", "--missingness", "1.5"]).unwrap_err().contains("[0, 1]"));
		assert!(run_cli(&["-s", "--jitter", "-0.1"]).unwrap_err().contains("[0, 1]"));
		assert!(run_cli(&["-s", "--seed", "notanumber"]).unwrap_err().contains("--seed"));
		assert!(run_cli(&["-s", "--noise", "-1"]).unwrap_err().contains("--noise"));
	}

	#[test]
	fn noise_knob_accepts_zero_and_amplitudes_above_one() {
		// Unlike the [0, 1] fractions, noise is an unbounded non-negative amplitude.
		assert!((expect_run(&["-s", "--noise", "0"]).noise - 0.0).abs() < f64::EPSILON);
		assert!((expect_run(&["-s", "--noise", "5.5"]).noise - 5.5).abs() < 1e-12);
	}

	#[test]
	fn shape_defaults_to_multisine_and_parses_every_form() {
		// Default mirrors the flagship signal.
		assert_eq!(expect_run(&["-s"]).shape, SignalShape::MultiSine);
		// Each variant's canonical token and an alias, case- and separator-insensitive.
		assert_eq!(expect_run(&["-s", "--shape", "multisine"]).shape, SignalShape::MultiSine);
		assert_eq!(expect_run(&["-s", "--shape", "Sawtooth"]).shape, SignalShape::Sawtooth);
		assert_eq!(expect_run(&["-s", "--shape=saw"]).shape, SignalShape::Sawtooth);
		assert_eq!(expect_run(&["-s", "--shape", "step"]).shape, SignalShape::Step);
		assert_eq!(expect_run(&["-s", "--shape", "damped-sine"]).shape, SignalShape::DampedSine);
		assert_eq!(expect_run(&["-s", "--shape", "DECAY"]).shape, SignalShape::DampedSine);
	}

	#[test]
	fn an_unknown_shape_is_rejected() {
		assert!(run_cli(&["-s", "--shape", "triangle"]).unwrap_err().contains("invalid shape"));
	}

	#[test]
	fn compare_flag_is_parsed_in_both_forms() {
		assert!(expect_run(&["data.lp", "-f", "v", "--compare"]).switches.compare);
		assert!(expect_run(&["data.lp", "-f", "v", "-c"]).switches.compare);
		assert!(!expect_run(&["data.lp", "-f", "v"]).switches.compare);
	}

	#[test]
	fn stored_flag_is_parsed_for_interpolation_and_refused_elsewhere() {
		assert!(expect_run(&["data.lp", "-f", "v", "--stored"]).switches.stored);
		assert!(expect_run(&["-s", "--stored"]).switches.stored);
		assert!(!expect_run(&["-s"]).switches.stored);
		assert!(run_cli(&["--range-fetch", "--stored"]).unwrap_err().contains("`--stored` has no meaning"));
	}

	#[test]
	fn html_flag_is_off_by_default_and_parsed_when_present() {
		assert!(!expect_run(&["data.lp", "-f", "v"]).outputs.html, "html is off unless requested");
		assert!(expect_run(&["data.lp", "-f", "v", "--html"]).outputs.html);
		assert!(expect_run(&["-s", "--html"]).outputs.html);
		assert!(!expect_run(&["-s"]).outputs.parquet, "parquet is off unless requested");
		assert!(expect_run(&["-g", "--parquet"]).outputs.parquet);
	}

	/// `--sparse` is its own workload mode, with grid knobs of its own.
	#[test]
	fn sparse_mode_takes_grid_knobs() {
		let cli = expect_run(&["--sparse"]);
		assert_eq!(cli.mode, InputMode::Sparse);
		assert_eq!(cli.sparse, SparseParams::default());
		assert_eq!(cli.scale, None, "no preset means every knob stays exactly as given");
		let cli = expect_run(&["--sparse", "--sp-series", "4", "--sp-blocks", "64", "--sp-rows", "32", "--sp-density", "80"]);
		assert_eq!((cli.sparse.series, cli.sparse.blocks, cli.sparse.rows_per_block, cli.sparse.density_percent), (4, 64, 32, 80));
		for bad in [["--sp-density", "0"], ["--sp-density", "101"], ["--sp-series", "0"], ["--sp-density", "abc"], ["--sp-rows", "-3"]] {
			assert!(run_cli(&["--sparse", bad[0], bad[1]]).unwrap_err().contains("--sp-"), "{bad:?} should be refused");
		}
		// A self-generated mode: it takes no input file and has nothing to compare against.
		assert!(run_cli(&["--sparse", "--input", "x.lp"]).unwrap_err().contains("cannot be combined with an input file"));
		assert!(run_cli(&["--sparse", "--gap-fill"]).unwrap_err().contains("only one workload mode"));
	}

	/// A preset goes into the profile name of the workloads it sizes, so two sizes are two
	/// measurements to `compare`, and `--name` still wins.
	#[test]
	fn scale_preset_names_the_profile_it_sized() {
		let tiny = expect_run(&["--gap-fill", "--scale", "tiny"]);
		assert_eq!(profile_name(&tiny, "gap-fill"), "gap-fill-tiny");
		let downsampled = expect_run(&["--downsample", "--scale", "medium"]);
		assert_eq!(profile_name(&downsampled, "downsample"), "downsample-medium");
		let unscaled = expect_run(&["--gap-fill"]);
		assert_eq!(profile_name(&unscaled, "gap-fill"), "gap-fill", "no preset means no suffix");
		let named = expect_run(&["--gap-fill", "--scale", "tiny", "--name", "tuesday"]);
		assert_eq!(profile_name(&named, "gap-fill"), "tuesday");
	}

	/// `--scale` fills the size knobs left at their default and leaves the rest alone.
	#[test]
	fn scale_preset_expands_to_the_size_knobs() {
		assert!(run_cli(&["--sparse", "--scale", "huge"]).unwrap_err().contains("--scale"));
		for preset in ScalePreset::all() {
			let cli = expect_run(&["--sparse", "--scale", preset.as_str()]);
			assert_eq!(cli.scale, Some(preset), "names are case-insensitive");
			let expected = preset.sparse(&SparseParams::default());
			assert_eq!((cli.sparse.series, cli.sparse.blocks), (expected.series, expected.blocks), "{} sizes the grid", preset.as_str());
			assert_eq!(cli.sparse.rows_per_block, SparseParams::default().rows_per_block, "the preset does not choose the block size");
			assert_eq!(expect_run(&["--gap-fill", "--scale", preset.as_str()]).gap_fill.point_count, preset.point_count());
			assert_eq!(expect_run(&["--downsample", "--scale", preset.as_str()]).ds_points, preset.point_count());
		}
		// A knob the caller typed survives the preset.
		let cli = expect_run(&["--sparse", "--scale", "large", "--sp-blocks", "7"]);
		assert_eq!(cli.sparse.blocks, 7, "a named block count is a measurement choice, not an omission");
		let cli = expect_run(&["--gap-fill", "--scale", "large", "--gf-points", "1000"]);
		assert_eq!(cli.gap_fill.point_count, 1000);
	}
	#[test]
	fn accepts_short_flags_and_positional_input() {
		let cli = expect_run(&["data.lp", "-f", "usage"]);
		assert_eq!(cli.input, Some(PathBuf::from("data.lp")));
		assert_eq!(cli.field, Some("usage".to_string()));

		let cli = expect_run(&["-i", "x.lp", "-f", "v"]);
		assert_eq!(cli.input, Some(PathBuf::from("x.lp")));
	}

	#[test]
	fn accepts_key_equals_value_form() {
		let cli = expect_run(&["--input=data.lp", "--field=usage", "--reps=25", "--spline=linear"]);
		assert_eq!(cli.input, Some(PathBuf::from("data.lp")));
		assert_eq!(cli.field, Some("usage".to_string()));
		assert_eq!(cli.reps, 25);
		assert_eq!(cli.spline, Spline::Linear);
	}

	#[test]
	fn parses_every_precision_form() {
		for (tok, want) in [("ns", TimestampPrecision::Nanoseconds), ("US", TimestampPrecision::Microseconds), ("ms", TimestampPrecision::Milliseconds), ("seconds", TimestampPrecision::Seconds)] {
			assert_eq!(parse_precision(tok).unwrap(), want, "precision {tok}");
		}
		assert!(parse_precision("fortnights").is_err());
	}

	#[test]
	fn parses_spline_forms_including_polynomial() {
		assert_eq!(parse_spline("Linear").unwrap(), Spline::Linear);
		assert_eq!(parse_spline("quad").unwrap(), Spline::Quadratic);
		assert_eq!(parse_spline("cubic").unwrap(), Spline::Cubic);
		assert_eq!(parse_spline("poly").unwrap(), Spline::Polynomial(3, None));
		assert_eq!(parse_spline("poly:5").unwrap(), Spline::Polynomial(5, None));
		assert_eq!(parse_spline("polynomial:2").unwrap(), Spline::Polynomial(2, None));
		assert!(parse_spline("poly:x").is_err());
		assert!(parse_spline("bezier").is_err());
	}

	#[test]
	fn polynomial_degree_is_validated_at_argument_parsing() {
		// splimes accepts degrees 1 to 8; anything else is an argument error naming the
		// limit, not a run that fails in the engine.
		assert_eq!(parse_spline("poly:1").unwrap(), Spline::Polynomial(1, None));
		assert_eq!(parse_spline("poly:8").unwrap(), Spline::Polynomial(8, None));
		for bad in ["poly:0", "poly:9", "polynomial:100"] {
			let err = parse_spline(bad).expect_err(bad);
			assert!(err.contains(&format!("invalid --spline `{bad}`")) && err.contains("must be between 1 and 8"), "{bad}: {err}");
		}
		let err = run_cli(&["--synthetic", "--spline", "poly:9"]).unwrap_err();
		assert!(err.contains("must be between 1 and 8"), "{err}");
	}

	#[test]
	fn gpu_calibration_is_on_by_default_and_can_be_turned_off() {
		assert!(expect_run(&["--synthetic"]).switches.gpu_calibrate, "an interpolation run calibrates by default");
		assert!(!expect_run(&["--synthetic", "--no-gpu-calibrate"]).switches.gpu_calibrate);
		assert!(!expect_run(&["--input", "data.lp", "--field", "usage", "--no-gpu-calibrate"]).switches.gpu_calibrate);
		// The storage workloads never interpolate, so they never calibrate and reject the flag.
		for mode in ["--point-lookup", "--range-fetch", "--compression", "--downsample"] {
			let err = run_cli(&[mode, "--no-gpu-calibrate"]).unwrap_err();
			assert!(err.contains("`--no-gpu-calibrate` has no meaning"), "{mode}: {err}");
		}
	}

	#[test]
	fn parses_resolution_forms() {
		assert_eq!(parse_resolution("m").unwrap(), Resolution::Minutes);
		assert_eq!(parse_resolution("minutes").unwrap(), Resolution::Minutes);
		assert_eq!(parse_resolution("S").unwrap(), Resolution::Seconds);
		assert_eq!(parse_resolution("mo").unwrap(), Resolution::Months);
		assert_eq!(parse_resolution("days").unwrap(), Resolution::Days);
		assert!(parse_resolution("eons").is_err());
	}

	#[test]
	fn help_flag_short_circuits() {
		assert_eq!(run_cli(&["--help"]).unwrap(), Command::Help);
		assert_eq!(run_cli(&["-h", "--input", "x"]).unwrap(), Command::Help);
	}

	#[test]
	fn missing_required_arguments_error() {
		assert!(run_cli(&["--field", "usage"]).unwrap_err().contains("--input"));
		assert!(run_cli(&["--input", "data.lp"]).unwrap_err().contains("--field"));
	}

	#[test]
	fn rejects_unknown_flag_and_zero_reps_and_dangling_value() {
		assert!(run_cli(&["--bogus", "x"]).unwrap_err().contains("unknown flag"));
		assert!(run_cli(&["--input", "d.lp", "--field", "v", "--reps", "0"]).unwrap_err().contains("> 0"));
		assert!(run_cli(&["--input"]).unwrap_err().contains("requires a value"));
	}

	#[test]
	fn second_positional_is_rejected() {
		let err = run_cli(&["a.lp", "b.lp", "--field", "v"]).unwrap_err();
		assert!(err.contains("unexpected argument"), "got: {err}");
	}

	#[test]
	fn derive_profile_name_uses_file_stem() {
		assert_eq!(derive_profile_name(std::path::Path::new("cpu-usage.lp")), "cpu-usage");
		assert_eq!(derive_profile_name(std::path::Path::new("/data/sensors/temp.lp")), "temp");
	}

	#[test]
	fn compare_subcommand_takes_two_reports_and_five_flags() {
		match run_cli(&["compare", "old.json", "new.json"]).expect("compare parses") {
			Command::Compare { baseline, candidate, threshold_pct, ignore_provenance, strict, json, markdown } => {
				assert_eq!(baseline, PathBuf::from("old.json"));
				assert_eq!(candidate, PathBuf::from("new.json"));
				assert_eq!(threshold_pct, weft_bench::compare::DEFAULT_THRESHOLD_PCT);
				assert!(!ignore_provenance, "cross-platform comparison stays refused by default");
				assert!(!strict, "a suspicious move does not gate by default");
				assert!(json.is_none() && markdown.is_none());
			}
			other => panic!("expected compare, got {other:?}"),
		}
		match run_cli(&["compare", "a.json", "b.json", "--threshold", "2.5", "--strict", "--ignore-provenance", "--json", "v.json", "--markdown", "v.md"]).expect("every compare flag parses") {
			Command::Compare { threshold_pct, strict, ignore_provenance, json, markdown, .. } => {
				assert_eq!(threshold_pct, 2.5);
				assert!(strict && ignore_provenance);
				assert_eq!(json, Some(PathBuf::from("v.json")));
				assert_eq!(markdown, Some(PathBuf::from("v.md")));
			}
			other => panic!("expected compare, got {other:?}"),
		}
	}

	#[test]
	fn compare_arguments_are_validated_before_the_gate_runs() {
		// Each of these would otherwise be a nightly that reports success having compared
		// nothing, or that compares against a threshold that was never parsed.
		assert!(run_cli(&["compare", "only-one.json"]).unwrap_err().contains("needs two reports"));
		assert!(run_cli(&["compare", "a.json", "b.json", "c.json"]).unwrap_err().contains("unexpected argument"));
		assert!(run_cli(&["compare", "a.json", "b.json", "--threshold", "0"]).unwrap_err().contains("percentage"));
		assert!(run_cli(&["compare", "a.json", "b.json", "--threshold", "nonsense"]).unwrap_err().contains("percentage"));
		assert!(run_cli(&["compare", "a.json", "b.json", "--threshold"]).unwrap_err().contains("percentage"));
		assert!(run_cli(&["compare", "a.json", "b.json", "--markdown"]).unwrap_err().contains("wants a path"));
		assert!(run_cli(&["compare", "a.json", "b.json", "--reps", "3"]).unwrap_err().contains("unknown flag"));
	}
}
