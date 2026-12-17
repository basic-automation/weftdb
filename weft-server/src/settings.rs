//! Every environment variable the WeftDB workspace reads, in one registry (1.0 plan
//! PAC-5a).
//!
//! Before this, configuration was a pile of `env::var` calls, one per reader, each with
//! its own idea of what a bad value means. The failure that matters is the quiet one:
//! `WEFT_BACKUP_DIRS=/backups` (one letter too many) is a perfectly good environment
//! variable as far as the process is concerned, and the server backs up nowhere and says
//! nothing. A registry turns that into a start-up message, because the name is the thing
//! an operator types by hand.
//!
//! Two rules, both checked by tests below:
//!
//! 1. **Every variable any crate in the workspace reads is in [`VARS`]** — a new
//!    `env::var("WEFT_…")` anywhere in a crate's `src/` fails CI until it is registered,
//!    and a registry entry nobody reads fails too.
//! 2. **Each entry carries a [`Tier`]**, so "can this change?" has an answer in the
//!    registry rather than in someone's memory: `Stable` is part of the 1.0 promise
//!    (renaming, retyping or removing one is a breaking change), `Tuning` may change its
//!    default or its accepted shape in a minor release, `Experimental` may disappear with
//!    a CHANGELOG note, and `Test` is the plan's allowlist: a test harness's own channel,
//!    never configuration.
//!
//! PAC-5b (strict configuration) and PAC-5c (one read path) build on this registry rather
//! than replacing it: the read sites still read their own variable today, and this module
//! is the source of truth for what the surface *is*. Decision 1(d) is the direction that
//! ends — the library stops reading `WEFT_*` and takes options from here.

/// The scanning helpers below are tests, not startup code: the registry itself reads no
/// file, and the coverage net is only ever run by `cargo test`.
#[cfg(test)]
use std::{
	collections::BTreeSet, path::{Path, PathBuf}
};

/// How much a variable is promised, and therefore what it costs to change it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
	/// Part of the 1.0 surface. Renaming, retyping or removing it is a breaking change:
	/// it needs a deprecation cycle, a CHANGELOG entry and a documented migration.
	Stable,
	/// Supported, and the name stays, but its default or its accepted shape may change in
	/// a minor release. Most store and daemon knobs live here, because their values are
	/// deployment-specific and the numbers are still moving.
	Tuning,
	/// May be renamed or removed with only a CHANGELOG note. This is where a knob whose
	/// benefit is unproven, or whose code path is behind a cargo feature, sits until it
	/// earns `Tuning`.
	Experimental,
	/// Not configuration. A test harness's private channel to the child process it
	/// spawns, or a switch a test suite reads. Setting one on a real server does nothing
	/// useful, so [`warnings_for`] says so. This is the plan's "test allowlist".
	Test,
}

impl Tier {
	/// The tier's name as it reads in a message or a documentation table.
	#[must_use]
	pub const fn label(self) -> &'static str {
		match self {
			Self::Stable => "stable",
			Self::Tuning => "tuning",
			Self::Experimental => "experimental",
			Self::Test => "test",
		}
	}
}

/// One environment variable: what it is for, what it accepts, what happens when it is
/// unset, who reads it, and how much it is promised.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VarSpec {
	/// The variable's exact name, as the operator types it.
	pub name: &'static str,
	/// How much it is promised ([`Tier`]).
	pub tier: Tier,
	/// One sentence on what setting it changes, in the operator's terms.
	pub summary: &'static str,
	/// What a valid value looks like.
	pub accepts: &'static str,
	/// What happens when it is unset, empty, or (where the reader defaults rather than
	/// failing) wrong. `"-"` when there is no fallback worth naming.
	pub default: &'static str,
	/// Where the read lives today, as `crate/path`. PAC-5c moves reads; this field says
	/// what has moved and what has not.
	pub read_by: &'static str,
}

/// Every variable the workspace reads, sorted by name.
///
/// The `every_environment_name_the_workspace_reads_is_registered` test walks every crate's
/// `src/` and fails if a name is read without being listed here, or listed without being
/// read, so this list cannot drift from the code it describes.
pub const VARS: &[VarSpec] = &[
	VarSpec { name: "OTEL_EXPORTER_OTLP_ENDPOINT", tier: Tier::Stable, summary: "Export every request's spans to an OpenTelemetry collector over OTLP/gRPC, beside the normal log output.", accepts: "a collector endpoint, e.g. `http://localhost:4317`; userinfo is allowed (collector basic auth) and is redacted from everything the server prints (SEC-10)", default: "unset: no exporter and no network dependency; `fmt` logging only", read_by: "weft-server/startup/hooks.rs" },
	VarSpec { name: "SKIP_SLOW_TESTS", tier: Tier::Test, summary: "Skips the slow orchestration scenarios. No shipped binary reads it.", accepts: "any value means skip", default: "unset: the slow scenarios run", read_by: "weft-orchestration/lib.rs (test bodies)" },
	VarSpec { name: "WEFT_ADMIN_ADDR", tier: Tier::Tuning, summary: "Also bind a second, probe-only listener here: `/health` and `/ready`, and no other path on the server answers.", accepts: "a `host:port` socket address, e.g. `127.0.0.1:9090`; an unparseable value stops the server from starting", default: "unset: no second listener — the probes stay on `WEFT_SERVER_ADDR`", read_by: "weft-server/startup/config.rs" },
	VarSpec { name: "WEFT_ALLOW_ANY_HOST", tier: Tier::Stable, summary: "Turns off the loopback `Host`/`Origin` guard so a local reverse proxy may forward a different `Host`, or a browser UI a non-loopback `Origin`.", accepts: "unset or `0` keeps the guard on; any other value turns it off", default: "unset: loopback-only guard (a non-loopback bind is unguarded, which is why it must stay off untrusted networks)", read_by: "weft-server/host_guard.rs, read in startup/config.rs" },
	VarSpec { name: "WEFT_ALLOW_PLAINTEXT", tier: Tier::Stable, summary: "Explicitly opts in to unencrypted traffic on a non-loopback bind, with a mounted keys file: the C8 acknowledgement that plaintext is a deployment choice, never a default (SEC-5).", accepts: "`1`/`true`/`yes`/`on` (any case) opts in; unset, `0` or anything else does not", default: "unset: a non-loopback plaintext bind without TLS or `WEFT_AUTH=disabled` is refused at startup", read_by: "weft-server/tls.rs, read in startup/config.rs" },
	VarSpec { name: "WEFT_AUDIT_FILE", tier: Tier::Stable, summary: "The fsynced append-only JSONL audit log (SEC-9, decision 8): an attempt and an outcome record per admin or mutating operation, fail-closed on `audit_unavailable`, plus `weft_audit` events from committed ingests, auth denials and daemon supervision.", accepts: "a file path; the parent directory is created when absent, and a file that cannot be opened or ends in a torn record stops the server from starting", default: "unset: `<store root>/audit.jsonl` when `WEFT_SEGMENT_STORE_ROOT` is set, else `./weft-audit.jsonl`", read_by: "weft-server/audit.rs (the name itself is `weft_server::AUDIT_FILE_ENV`), read in startup/state.rs" },
	VarSpec { name: "WEFT_AUTH", tier: Tier::Stable, summary: "The authentication mode (SEC-6). `keys` turns Bearer API-key authentication on and requires a mounted keys file; `disabled` turns auth explicitly off — the gateway deployment's opt-in, which carries any non-loopback bind (C8, decision 7; SEC-8's exposure matrix).", accepts: "`keys` or `disabled` (any case); any other value stops the server from starting", default: "unset: authentication is on when `WEFT_KEYS_FILE` names a mounted keys file, and off when none is mounted", read_by: "weft-server/auth.rs (the name itself is `weft_server::tls::AUTH_ENV`), read in startup/config.rs" },
	VarSpec { name: "WEFT_BACKUP_DIR", tier: Tier::Stable, summary: "Where control-plane backups are written — by the scheduled daemon and by `POST /api/v1/storage/backup` into one place.", accepts: "a directory path (absolute, or relative to the process's working directory)", default: "`<store root>/backups`", read_by: "weft-server/backup_routes.rs, startup/daemons.rs" },
	VarSpec { name: "WEFT_BACKUP_INTERVAL_SECS", tier: Tier::Tuning, summary: "How often the backup daemon writes a verified `VACUUM INTO` snapshot of the four control-plane databases.", accepts: "a whole number of seconds; `0` disables the daemon", default: "unset or `0`: no scheduled backups", read_by: "weft-server/startup/daemons.rs" },
	VarSpec { name: "WEFT_BACKUP_KEEP", tier: Tier::Tuning, summary: "How many daemon-generated snapshots to keep: after each backup the oldest beyond this many are removed. A hand-taken `?label=` snapshot is never a prune candidate.", accepts: "a whole number of snapshots", default: "unset: retain every generated snapshot (packaged deployments set 3)", read_by: "weft-server/startup/daemons.rs" },
	VarSpec { name: "WEFT_BENCH_BACKUP_DIR", tier: Tier::Test, summary: "Where the backup-cost benchmark builds and backs up the store it measures, so a bench run can point at scratch space. No shipped binary reads it.", accepts: "a directory path", default: "unset: the benchmark uses its own temporary directory", read_by: "weftdb/benches/backup_cost.rs" },
	VarSpec { name: "WEFT_BENCH_INTERPOLATE_POINTS", tier: Tier::Test, summary: "How many output points the interpolation wire benchmark asks for, so a smoke run can shrink it. No shipped binary reads it.", accepts: "a whole number of at least 2", default: "1,000,000 (also when unparsable or below 2)", read_by: "weft-server/benches/interpolate_wire.rs" },
	VarSpec { name: "WEFT_BENCH_RUNS_DIR", tier: Tier::Experimental, summary: "The directory of weft-bench run manifests (`*.manifest.json`) that `GET /bench/runs` lists and `GET /bench/runs/{id}` serves by the SHA-256 of the manifest's bytes. Searched four levels deep, symlinks not followed; the routes need the metrics scope.", accepts: "a directory path; it is read per request, so a directory that cannot be read answers `500` rather than stopping the server", default: "unset: both routes answer `503 unconfigured`", read_by: "weft-server/bench_runs.rs (the name itself is `weft_server::BENCH_RUNS_DIR_ENV`), read in startup/state.rs" },
	VarSpec { name: "WEFT_BTC_CSV", tier: Tier::Test, summary: "The BTC one-minute CSV a compression or decimal benchmark measures against, for the runs that use the real corpus rather than generated data.", accepts: "a path to a CSV file", default: "`database/datasets/btc_1min.csv` beside the workspace", read_by: "weft-physical-type/benches, weft-reduce/benches" },
	VarSpec { name: "WEFT_CACHE_MAX_MB", tier: Tier::Tuning, summary: "The byte budget of each open database's read cache: pattern lists with their occurrence logs, measurement and event lists. Each store first drops expired entries, then the least recently used ones until the new value fits; a value heavier than the whole budget is not cached and is reread from disk on the next read, so a dictionary that keeps growing no longer stays resident in full.", accepts: "a whole number of MiB", default: "256 (`DEFAULT_CACHE_MAX_MB` in cache.rs); a malformed value uses 256", read_by: "weftdb/types/cache.rs (`CACHE_MAX_BYTES`)" },
	VarSpec { name: "WEFT_COMPACT_TARGET_ROWS", tier: Tier::Tuning, summary: "The size-aware compaction pass of the maintenance scheduler: each aspect's segments coalesce toward this many rows per segment instead of folding into one.", accepts: "a positive whole number of rows", default: "65,536 (`DEFAULT_COMPACT_TARGET_ROWS` in startup/daemons.rs) — compaction is on by default (ROB-19); a non-numeric value stops the server from starting", read_by: "weft-server/startup/daemons.rs" },
	VarSpec { name: "WEFT_CONN_CACHE_KIB", tier: Tier::Tuning, summary: "The page cache WeftDB gives each Turso connection it opens, in KiB (`PRAGMA cache_size`). Turso 0.8.1 gives every connection its own 2000-page cache (8 MB at 4 KiB pages), and WeftDB keeps idle connections per database file and role, so the default cache multiplied across hundreds of files; a smaller one only rereads pages the OS page cache usually still holds.", accepts: "a whole number of KiB; Turso keeps at least 200 pages whatever is asked", default: "2048 (`DEFAULT_CONN_CACHE_KIB` in conn_pool.rs); a malformed value uses 2048", read_by: "weftdb/types/database/conn_pool.rs (`CONN_CACHE_KIB`)" },
	VarSpec { name: "WEFT_DATA_AUDIT", tier: Tier::Tuning, summary: "Each captured measurement and each correlation insert or update also writes a row to the metadata `transactions` audit log. That log is never pruned and the metadata database holds its rows in memory, so a long-running ingest grows without bound with it on.", accepts: "`1`/`true`/`yes`/`on`, any case, turns it on; anything else is off", default: "unset: off; schema, subject and batch events are always logged", read_by: "weftdb/types/database/inputs.rs (`measurement_audit_enabled`)" },
	VarSpec { name: "WEFT_DATA_DIR", tier: Tier::Stable, summary: "The database's data directory: where a `Database`'s store directories live, and where `weft-tui` writes its log.", accepts: "a directory path", default: "`~/.weftdb/data`", read_by: "weftdb/types/database/config.rs, weft-tui/main.rs" },
	VarSpec { name: "WEFT_DB_IDLE_CLOSE_SECS", tier: Tier::Tuning, summary: "How long a legacy store file (an aspect's measurements, batches, events, correlations, pipeline or dictionary database) may go unused before its handle is closed. Each open file holds a fixed ~3 MB Turso buffer arena, so a store with hundreds of files otherwise keeps gigabytes resident. `metadata.db` files are never closed.", accepts: "a whole number of seconds; `0` keeps every file open", default: "300; a malformed value warns and uses 300", read_by: "weftdb/types/database/mod.rs (`idle_close_after`)" },
	VarSpec { name: "WEFT_DB_NEW_CRASH_CHILD", tier: Tier::Test, summary: "Marks the child process the database-new crash test spawns, so the parent can tell its deliberate crash from a real one.", accepts: "a stage name from the test's own list", default: "unset", read_by: "weftdb/tests/db_tests.rs (test child)" },
	VarSpec { name: "WEFT_DECODE_BREAKER_COOLDOWN_SECS", tier: Tier::Tuning, summary: "How long a tripped per-aspect decode circuit breaker (ROB-22) leaves its aspect out of background decode retries before one trial decode is allowed; a failed trial trips it again for a fresh cooldown.", accepts: "a whole number of seconds", default: "300 s (`DEFAULT_DECODE_BREAKER_COOLDOWN` in weftdb)", read_by: "weftdb/types/segment_store.rs (`MaintenanceBreaker::decode_from_env`)" },
	VarSpec { name: "WEFT_DECODE_BREAKER_FAILURES", tier: Tier::Tuning, summary: "How many consecutive decode failures for an aspect trip the decode circuit breaker (ROB-22): background decode retries then skip that aspect until the cooldown (`WEFT_DECODE_BREAKER_COOLDOWN_SECS`) passes. A single transient I/O blip must not skip a whole tick, but repeated attempts at the same damaged frame should stop the retry loop.", accepts: "a whole number of failed decodes; `0` disables the breaker", default: "3 (`DEFAULT_DECODE_BREAKER_FAILURES` in weftdb)", read_by: "weftdb/types/segment_store.rs (`MaintenanceBreaker::decode_from_env`)" },
	VarSpec { name: "WEFT_DISK_RESERVE_BYTES", tier: Tier::Tuning, summary: "The bytes every ingest or seal must leave available on the store's filesystem (ROB-17): a write that would leave less is refused `507 insufficient_storage` before any frame is written. `GET /api/v1/storage/headroom` and the `weft_disk_*` gauges on `/metrics` report the margin.", accepts: "a non-negative whole number of bytes; `0` turns the guard off", default: "268,435,456 (256 MiB, `DEFAULT_DISK_RESERVE_BYTES` in weftdb); a malformed value stops the server from starting", read_by: "weftdb/types/segment_store.rs (`SegmentStoreOptions::from_env`), read in store_open.rs" },
	VarSpec { name: "WEFT_ENOSPC_CHILD_ROOT", tier: Tier::Test, summary: "The scratch directory an ENOSPC integration test hands to the server process it spawns, so the child writes on the same filesystem whose free space the parent filled.", accepts: "an absolute path the parent created", default: "unset — the test skips the case", read_by: "weft-server/tests/enospc_real_fs.rs (test child)" },
	VarSpec { name: "WEFT_EXTRACTED_BATCH_RETENTION_SECS", tier: Tier::Tuning, summary: "How long the queue remembers that a pattern extraction already consumed a batch, which is how long a re-ingested batch is recognised as a duplicate.", accepts: "a positive whole number of seconds", default: "48 h (172800 s); anything else warns and keeps the default", read_by: "weftdb/types/database/inputs.rs" },
	VarSpec { name: "WEFT_FAULT", tier: Tier::Test, summary: "Arms durable fault points so a test can make a commit, an fsync or a swap fail at a chosen step. Not configuration: it exists to make crashes testable.", accepts: "a comma-separated list of `<point>:abort` or `<point>:err`, e.g. `S-frame-synced:abort`", default: "unset: no fault armed (the points are not even compiled without the `fault-injection` feature)", read_by: "weftdb/types/durable/fault.rs" },
	VarSpec { name: "WEFT_FAULT_TEST_CHILD", tier: Tier::Test, summary: "Marks the child process a fault-injection test spawns, so its parent can tell a deliberate abort from a real crash.", accepts: "any value", default: "unset", read_by: "weftdb/types/durable/fault.rs" },
	VarSpec { name: "WEFT_FLIGHT_ADDR", tier: Tier::Experimental, summary: "Turns on the read-only Arrow Flight listener (gRPC, HTTP/2) beside the HTTP serve path: `DoGet`, `GetFlightInfo`, `GetSchema` and `ListFlights` over the stored range and value-band reads, with the same keys and `read` scope as the HTTP range routes.", accepts: "a loopback socket address, e.g. `127.0.0.1:8815`; a non-loopback address stops the server from starting (the listener is plaintext)", default: "unset: no Flight listener", read_by: "weft-server/flight.rs (the name itself is `weft_server::flight::FLIGHT_ADDR_ENV`), read in startup/config.rs" },
	VarSpec { name: "WEFT_GPU_ADAPTER", tier: Tier::Experimental, summary: "The one GPU adapter splimes opens (Phase 5, 5.7), from the adapters `splimes::gpu_adapters()` lists.", accepts: "a whole number (the adapter's index), `api:<api>` (first adapter on that graphics API), or `name:<text>`/any other text (first adapter whose name contains it, ignoring case); a blank `api:`/`name:`, or an adapter together with `WEFT_GPU_DEVICES=all` or a list, stops the server from starting", default: "unset: splimes' own choice (`WGPU_ADAPTER_NAME`, else the high-performance adapter)", read_by: "weft-server/gpu.rs, read in startup/config.rs" },
	VarSpec { name: "WEFT_GPU_BACKEND", tier: Tier::Experimental, summary: "Which compute backend the interpolation endpoints run on (ROB-16): `auto` lets splimes choose per grid size against the calibrated thresholds, `cpu` and `parallel` pin the CPU, and `gpu` pins the GPU and surfaces its failures as errors instead of falling back.", accepts: "`auto`, `cpu`, `parallel` or `gpu` (case-insensitive)", default: "auto; anything else stops the server from starting", read_by: "weft-server/interpolate.rs, read in startup/config.rs" },
	VarSpec { name: "WEFT_GPU_CALIBRATE", tier: Tier::Experimental, summary: "Whether the server times the interpolation backends at startup — GPU, rayon pool, single core — to find where each overtakes the others.", accepts: "`0`/`false`/`no`/`off` skips; `force` also calibrates a software adapter (llvmpipe, lavapipe, WARP); anything else calibrates a real GPU", default: "auto: calibrate when a real GPU is present", read_by: "weft-server/gpu.rs, read in startup/daemons.rs" },
	VarSpec { name: "WEFT_GPU_DEVICES", tier: Tier::Experimental, summary: "How many GPU devices splimes opens and spreads interpolation over (Phase 5, 5.7); `/metrics` reports each one. splimes measured several devices slower than one on a discrete-plus-integrated machine, so it is opt-in.", accepts: "`one`, `all` (every hardware adapter), or a comma-separated list of `WEFT_GPU_ADAPTER`-style selectors opened in that order; anything else stops the server from starting", default: "unset: one device, as before", read_by: "weft-server/gpu.rs, read in startup/config.rs" },
	VarSpec { name: "WEFT_HEADER_READ_TIMEOUT_SECS", tier: Tier::Tuning, summary: "How long a peer may take to deliver a complete request header block before the connection is closed (SEC-4's header deadline, pre-auth).", accepts: "a positive whole number of seconds", default: "30 s (`DEFAULT_HEADER_READ_TIMEOUT` in serve.rs)", read_by: "weft-server/serve.rs, read in startup/config.rs" },
	VarSpec { name: "WEFT_IDLE_HANDLE_SWEEP_SECS", tier: Tier::Tuning, summary: "How often the periodic maintenance tick closes cached database handles that have been idle at least this long (B-conncache / #872). Every tick calls `close_idle_databases(after)` which drops the process-wide Turso handle and its ~3 MB buffer arena per unused file. Independent of `WEFT_DB_IDLE_CLOSE_SECS` which drives the on-demand auto-sweep.", accepts: "a whole number of seconds; `0` disables the sweep", default: "300 (300 s; `0` disables the sweep)", read_by: "weft-server/startup/daemons.rs" },
	VarSpec { name: "WEFT_INGEST_BODY_TIMEOUT_SECS", tier: Tier::Tuning, summary: "The total deadline one ingest body gets to arrive within (ROB-18): the two-phase `IngestBody` extractor reads the whole body against this one clock, not a per-chunk idle bound, and a body that misses it is refused `408 body_timeout` — a slow-drip sender cannot hold its phase-1 disk reservation open indefinitely.", accepts: "a positive whole number of seconds", default: "300 s (`DEFAULT_INGEST_BODY_TIMEOUT_SECS` in ingest.rs)", read_by: "weft-server/ingest.rs, read in startup/config.rs" },
	VarSpec { name: "WEFT_INGEST_MAX_INFLIGHT_BYTES", tier: Tier::Tuning, summary: "The ingest routes' in-flight byte budget (D-S14): the registry's gate charges each ingest request's `Content-Length` against it, and a request that would push the total past the budget is refused `503 overloaded` with `Retry-After` instead of queueing behind the ingests already running.", accepts: "a positive whole number of bytes", default: "256 MiB — one maximum-size body in flight", read_by: "weft-server/ingest.rs, read in startup/config.rs" },
	VarSpec { name: "WEFT_JBC_REPS", tier: Tier::Test, summary: "How many timed repetitions the json_body_cost bench runs after one untimed warm-up.", accepts: "a positive whole number of repetitions", default: "20; a value below 1 is clamped to 1", read_by: "weft-server/benches/json_body_cost.rs" },
	VarSpec { name: "WEFT_JBC_VALUES", tier: Tier::Test, summary: "How many float values the json_body_cost bench puts in the request body it times.", accepts: "a whole number of values", default: "100,000 (`DEFAULT_VALUES`)", read_by: "weft-server/benches/json_body_cost.rs" },
	VarSpec { name: "WEFT_KEEP_ALIVE_TIMEOUT_SECS", tier: Tier::Tuning, summary: "How long a connection may make no read progress before it is closed: the keep-alive idle bound between requests (SEC-4, pre-auth).", accepts: "a positive whole number of seconds", default: "30 s (`DEFAULT_KEEP_ALIVE_TIMEOUT` in serve.rs)", read_by: "weft-server/serve.rs, read in startup/config.rs" },
	VarSpec { name: "WEFT_KEYS_FILE", tier: Tier::Stable, summary: "The API keys file, mounted into the deployment (the Docker image mounts one): a JSON document of key ids, frozen roles and SHA-256 key hashes that SEC-6 enforces (`weft-server keygen` writes its entries). SEC-5's plaintext gate also reads its presence.", accepts: "a path to a keys file in the SEC-6 format (see weft-server/auth.rs); a file that cannot be parsed stops the server from starting", default: "unset: no keys file — authentication is off (and `WEFT_AUTH=keys` then refuses to start), proxied requests are refused while it is off, and a non-loopback bind refuses to start without keys or `WEFT_AUTH=disabled`, TLS included (SEC-8's exposure matrix)", read_by: "weft-server/auth.rs and tls.rs, read in startup/config.rs" },
	VarSpec { name: "WEFT_LEGACY_CONSUMER_CRASH_CHILD", tier: Tier::Test, summary: "Names the stage the legacy-queue consumer crash child dies at, so the crash matrices can arm one point per child.", accepts: "a stage name from the test's own list", default: "unset", read_by: "weft-orchestration/tests/legacy_queue_crash.rs (test child)" },
	VarSpec { name: "WEFT_LEGACY_DEFAULT_STORAGE", tier: Tier::Tuning, summary: "Makes every newly created legacy aspect seal-backed (D-S19): its measurements are sealed into the aspect's Storage-v2 segment store instead of its rows-mode `measurements.db`. The choice is made at aspect creation and never switched afterwards.", accepts: "exactly `rows` for the per-aspect `measurements.db`; `segments` asks for the seal store and means the same as leaving it unset", default: "unset: new legacy aspects are seal-backed (#768 flipped this); set `rows` to keep the historical shape", read_by: "weftdb/types/legacy_seal.rs" },
	VarSpec { name: "WEFT_LEGACY_INGEST_CRASH_CHILD", tier: Tier::Test, summary: "Names the stage the legacy-queue ingest crash child dies at — the other half of the same crash matrix.", accepts: "a stage name from the test's own list", default: "unset", read_by: "weft-orchestration/tests/legacy_queue_crash.rs (test child)" },
	VarSpec { name: "WEFT_MAINTENANCE_BREAKER_COOLDOWN_SECS", tier: Tier::Tuning, summary: "How long a tripped per-aspect maintenance circuit breaker (ROB-19) leaves its aspect out of store-wide maintenance sweeps before one trial pass is allowed; a failed trial trips it again for a fresh cooldown.", accepts: "a whole number of seconds", default: "300 s (`DEFAULT_MAINTENANCE_BREAKER_COOLDOWN` in weftdb)", read_by: "weftdb/types/segment_store.rs (`MaintenanceBreaker::from_env`)" },
	VarSpec { name: "WEFT_MAINTENANCE_BREAKER_FAILURES", tier: Tier::Tuning, summary: "How many consecutive failed store-wide maintenance sweep passes trip an aspect's circuit breaker (ROB-19): sweeps then skip that aspect until the cooldown (`WEFT_MAINTENANCE_BREAKER_COOLDOWN_SECS`) passes, while every other aspect is maintained as usual. Per-aspect maintenance endpoints are never gated.", accepts: "a whole number of failed passes; `0` disables the breaker", default: "3 (`DEFAULT_MAINTENANCE_BREAKER_FAILURES` in weftdb)", read_by: "weftdb/types/segment_store.rs (`MaintenanceBreaker::from_env`)" },
	VarSpec { name: "WEFT_MAINTENANCE_MAX_OP_SECONDS", tier: Tier::Experimental, summary: "The wall-clock budget for one store-wide maintenance sweep (ROB-20 G5): when the deadline has passed before processing the next component, swap group, or series, the sweep stops, marks itself cancelled, and reports what it accomplished so far.", accepts: "a positive whole number of seconds; unset or `0` leaves the sweep unbounded", default: "unset: unbounded, so a sweep runs exactly as it did before ROB-20 G5", read_by: "weftdb/types/segment_store.rs (`SegmentStoreOptions::from_env`), checked in maint.rs (`maintenance_deadline`)" },
	VarSpec { name: "WEFT_MAINTENANCE_MAX_OUTPUT_BYTES", tier: Tier::Experimental, summary: "The bytes one maintenance operation may plan to fold (ROB-20): an overlapping group whose segments total more than this is refused before the group is read, because reading it is the memory spike the budget exists to bound. A refused pass writes nothing and the aspect keeps the segments it had, so raising the budget and re-running is the operator's move.", accepts: "a positive whole number of bytes; unset, `0`, or a malformed value leaves the pass unbudgeted", default: "unset: unbudgeted, so a store keeps folding groups of any size exactly as it did before ROB-20", read_by: "weftdb/types/segment_store.rs (`SegmentStoreOptions::from_env`), read in store_open.rs" },
	VarSpec { name: "WEFT_MAINTENANCE_MAX_SEGMENT_BYTES", tier: Tier::Experimental, summary: "The largest segment frame a maintenance fold may leave behind (ROB-20): when the output a fold would write is estimated above this, that output is re-cut at timestamp boundaries, into at most as many frames as the fold replaced, so the aspect gains several bounded segments instead of one very large one. Nothing is refused and no read changes: the same rows end up split across more segments. Only a fold of two or more segments is cut, so a segment a single seal already wrote stays as it is.", accepts: "a positive whole number of bytes; unset, `0`, or a malformed value leaves folding uncut", default: "unset: no re-cutting, so a fold leaves exactly the frames it left before ROB-20 G4", read_by: "weftdb/types/segment_store.rs (`SegmentStoreOptions::from_env`), read in store_open.rs" },
	VarSpec { name: "WEFT_MAX_AT_MULTI_INSTANTS", tier: Tier::Tuning, summary: "The most instants one `/api/v1/storage/{aspect}/at-multi` request may name; a request naming more is refused `422 result_too_large` with the limit before its read is admitted (ROB-12).", accepts: "a positive whole number of instants", default: "10,000 (`MAX_AT_MULTI_INSTANTS` in read_limits.rs); anything else stops the server from starting", read_by: "weft-server/read_limits.rs, read in startup/config.rs" },
	VarSpec { name: "WEFT_MAX_CONNECTIONS", tier: Tier::Tuning, summary: "The most connections the serve path holds at once; a connection beyond the cap waits in the listen backlog, unread, until one in service closes (SEC-4, pre-auth).", accepts: "a positive whole number of connections", default: "half the process's `RLIMIT_NOFILE` soft limit, clamped to 16..=65,536 (1,024 when the limit cannot be read)", read_by: "weft-server/serve.rs, read in startup/config.rs" },
	VarSpec { name: "WEFT_MAX_DOWNSAMPLE_BUCKETS", tier: Tier::Tuning, summary: "The most buckets one `/api/v1/storage/{aspect}/downsample*` response may hold, counted on the request's own window where both bounds are named and on the response otherwise; over it `422 result_too_large` with the limit (ROB-12).", accepts: "a positive whole number of buckets", default: "1,000,000 (`MAX_DOWNSAMPLE_BUCKETS` in read_limits.rs); anything else stops the server from starting", read_by: "weft-server/read_limits.rs, read in startup/config.rs" },
	VarSpec { name: "WEFT_MAX_INGEST_BYTES", tier: Tier::Tuning, summary: "The one body cap for the four ingest routes (plan C11, D-S14): a body over it is refused `413 payload_too_large` with the limit. No other route takes this cap.", accepts: "a positive whole number of bytes", default: "256 MiB (`DEFAULT_MAX_INGEST_BYTES` in ingest.rs)", read_by: "weft-server/ingest.rs, read in startup/config.rs" },
	VarSpec { name: "WEFT_MAX_INGEST_DECODED_BYTES", tier: Tier::Tuning, summary: "The ceiling on what a body becomes once decoded (ROB-7): the four ingest routes size the timestamps and value columns their body turns into and refuse `413 payload_too_large` over it. The body cap cannot do this job because a compressed Parquet body of a few megabytes decodes to columns of almost any size.", accepts: "a positive whole number of bytes", default: "1 GiB (`DEFAULT_MAX_INGEST_DECODED_BYTES` in ingest.rs) — four times the body cap, so a compressed body can expand without outrunning the node", read_by: "weft-server/ingest.rs, read in startup/config.rs" },
	VarSpec { name: "WEFT_MAX_INGEST_ROWS", tier: Tier::Tuning, summary: "The row ceiling for one ingest request (ROB-7): a body that decodes to more rows than this is refused `413 too_many_rows` with the limit, before any segment is written. A batch over it is a sender's job to split.", accepts: "a positive whole number of rows", default: "10,000,000 rows (`DEFAULT_MAX_INGEST_ROWS` in ingest.rs) — a 240 MB seal, the same order as the body cap", read_by: "weft-server/ingest.rs, read in startup/config.rs" },
	VarSpec { name: "WEFT_MAX_INTERPOLATE_POINTS", tier: Tier::Tuning, summary: "The cap on how many output points one `/api/v1/interpolate*` request may produce.", accepts: "a positive whole number of points", default: "10,000,000 (`MAX_INTERPOLATE_OUTPUT_POINTS`); anything else stops the server from starting", read_by: "weft-server/interpolate.rs, read in startup/config.rs" },
	VarSpec { name: "WEFT_MAX_PAGE_ROWS", tier: Tier::Tuning, summary: "The ceiling on a page of the paginated `/points` and `/value-points` reads — a named `limit`/`take` over it is refused `422 result_too_large`, and a read that names no page size gets 10,000 rows and pages with `next_cursor` (ROB-12).", accepts: "a positive whole number of rows", default: "100,000 (`MAX_PAGE_ROWS` in read_limits.rs); anything else stops the server from starting", read_by: "weft-server/read_limits.rs, read in startup/config.rs" },
	VarSpec { name: "WEFT_MAX_READ_ROWS", tier: Tier::Tuning, summary: "The most rows one stored read or export may return — the whole window a `/points`, `/value-points`, `/range*` or `/value-range*` request asks the server to materialize; over it `422 result_too_large` with the limit (ROB-12).", accepts: "a positive whole number of rows", default: "5,000,000 (`MAX_READ_ROWS` in read_limits.rs); anything else stops the server from starting", read_by: "weft-server/read_limits.rs, read in startup/config.rs" },
	VarSpec { name: "WEFT_MAX_SERIES_PER_ASPECT", tier: Tier::Tuning, summary: "The most tagged series one aspect may register (TAG-7, TAG-11): an ingest that would register one more is refused `400 series_limit`; series already registered stay writable, and the untagged series 0 does not count.", accepts: "a positive whole number of series", default: "100,000 (`DEFAULT_MAX_SERIES_PER_ASPECT` in weftdb); a malformed value stops the server from starting", read_by: "weftdb/types/segment_store.rs (`SegmentStoreOptions::from_env`), read in store_open.rs" },
	VarSpec { name: "WEFT_MEMORY_BUDGET_BYTES", tier: Tier::Experimental, summary: "The operator's memory budget, applied as the lower target (capped by the cgroup limit at `/sys/fs/cgroup`). The server accounts bytes against it, but the refusal is wired in cut 2 — in this cut, reading the limit and holding it in server state is all that happens.", accepts: "a non-negative whole number of bytes; `0`, `max`, whitespace-only or unset means no budget", default: "unset: no budget (unbounded)", read_by: "weft-server/memory_budget.rs" },
	VarSpec { name: "WEFT_METADATA_CACHE_KIB", tier: Tier::Tuning, summary: "The page cache WeftDB gives each Turso connection to a store's root catalog (`metadata.db`), in KiB (`PRAGMA cache_size`). The catalog holds every aspect's unbatched queue and the batch consumer walks it per aspect on every run; with the per-file `WEFT_CONN_CACHE_KIB` cache that walk did not fit and every run reread the file (about 24 times the reads over a 72-hour soak), while one file's larger cache costs little memory.", accepts: "a whole number of KiB; Turso keeps at least 200 pages whatever is asked", default: "8192 (`DEFAULT_METADATA_CACHE_KIB` in conn_pool.rs); a malformed value uses 8192", read_by: "weftdb/types/database/conn_pool.rs (`METADATA_CACHE_KIB`)" },
	VarSpec { name: "WEFT_MULTISERIES_CRASH_CHILD", tier: Tier::Test, summary: "Set only in the child process the multi-series crash cell spawns: the marker that tells the child it is that child, so the parent can tell the cell's deliberate abort from a real crash.", accepts: "the marker string the test itself sets (`1`); any other non-empty value means the same to the child", default: "unset: the process is the parent of the cell, not its child", read_by: "weftdb/tests/multiseries_crash.rs (`CHILD_ENV`, read by the test child)" },
	VarSpec { name: "WEFT_MVCC_CHECKPOINT_BYTES", tier: Tier::Tuning, summary: "The MVCC log size at which a commit checkpoints its database into the main file. Turso holds every row version still in a database's `-log` in memory, so a process with many small stores that never reach the threshold grows without bound; a small threshold keeps that memory flat.", accepts: "a whole number of bytes; `-1` turns auto-checkpoint off", default: "64 KiB (`DEFAULT_MVCC_CHECKPOINT_BYTES` in weftdb; Turso's own default is 4.12 MB)", read_by: "weftdb/types/database/connection.rs (`configure_database_for_mvcc`)" },
	VarSpec { name: "WEFT_ON_AMBIGUOUS_COMMIT", tier: Tier::Stable, summary: "What the server does once its store is write-poisoned by an ambiguous COMMIT: keep serving, or exit and let a supervisor restart into the recovery that settles the commit.", accepts: "`poison` (or unset) keeps serving; `exit` exits with status 70", default: "serve; an unknown value stops the server from starting (PAC-5b strict configuration)", read_by: "weft-server/store_open.rs (the name itself is `weftdb::AMBIGUOUS_COMMIT_ENV`)" },
	VarSpec { name: "WEFT_POOL_MAX_IDLE", tier: Tier::Tuning, summary: "How many idle Turso connections WeftDB keeps per database file and role (legacy transactions, control-plane writers, control-plane readers) for the next transaction to reuse. Turso 0.8.1 leaks about 600 B every time a connection that ran a write transaction is dropped, so reusing connections is what keeps a capture-heavy process flat; each idle connection that has written holds about 77 KB (about 2 MB on a host with transparent huge pages unless the binary opts out).", accepts: "a whole number of connections; `0` turns pooling off, and `1` is raised to 2 (one idle connection sent concurrent transactions on a file to cold connections: about 30 times the reads in the fanctl soak)", default: "4 (`DEFAULT_MAX_IDLE` in conn_pool.rs); a malformed value uses 4", read_by: "weftdb/types/database/conn_pool.rs (`MAX_IDLE`)" },
	VarSpec { name: "WEFT_QUERY_MAX_INFLIGHT", tier: Tier::Tuning, summary: "The query admission class's in-flight cap (ROB-10, Admission I): at most this many read and stateless-compute requests run at once through the registry's gate, and one beyond the cap is refused `503 overloaded` with `Retry-After` instead of queueing behind them. Probes are never shed, writes are charged against `WEFT_INGEST_MAX_INFLIGHT_BYTES`, and maintenance is admitted one at a time.", accepts: "a positive whole number of requests", default: "128 (`DEFAULT_QUERY_MAX_INFLIGHT` in admission.rs); anything else stops the server from starting", read_by: "weft-server/admission.rs, read in startup/config.rs" },
	VarSpec { name: "WEFT_READ_TIMEOUT_SECS", tier: Tier::Tuning, summary: "How long the server will keep waiting for one stored read — a range, a point lookup, a multi-instant lookup or a downsample — before it answers `504 query_timeout` (ROB-12). The ceiling bounds the wait, not the work: the read already handed to a blocking thread runs to completion, which is what keeps the memory ceiling true.", accepts: "a positive whole number of seconds", default: "30 (`DEFAULT_READ_TIMEOUT_SECS` in read_limits.rs); anything else stops the server from starting", read_by: "weft-server/read_limits.rs, read in startup/config.rs" },
	VarSpec { name: "WEFT_RECONCILE_HOT_COLD", tier: Tier::Tuning, summary: "Reconcile sweep mode: sweep every aspect's cold segments each tick and defer only the hot tail, instead of the all-or-nothing threshold sweep.", accepts: "`1`/`true`/`yes`/`on` (case-insensitive)", default: "unset or falsey: threshold sweep", read_by: "weft-server/startup/daemons.rs" },
	VarSpec { name: "WEFT_RECONCILE_INTERVAL_SECS", tier: Tier::Tuning, summary: "How often the maintenance scheduler (the reconcile daemon) sweeps for out-of-order segments — and, with the other `WEFT_RECONCILE_*` settings, for overlaps, squash and compaction.", accepts: "a whole number of seconds; `0` disables the scheduler", default: "60 s (`DEFAULT_MAINTENANCE_INTERVAL_SECS` in startup/daemons.rs) — the scheduler is on by default (ROB-19); `0` disables it; a non-numeric value stops the server from starting", read_by: "weft-server/startup/daemons.rs" },
	VarSpec { name: "WEFT_RECONCILE_MAX_SPLITS", tier: Tier::Tuning, summary: "Adds a squash pass to the reconcile daemon: any aspect holding more than this many segments is folded into one, bounding split-path fragmentation.", accepts: "a positive whole number of segments", default: "unset: no squash pass", read_by: "weft-server/startup/daemons.rs" },
	VarSpec { name: "WEFT_RECONCILE_OVERLAPS", tier: Tier::Tuning, summary: "Adds the cross-segment overlap merge to the reconcile daemon, for late data that re-entered an already-covered window. Independent of the intra-segment sweep.", accepts: "`1`/`true`/`yes`/`on` (case-insensitive)", default: "unset or falsey: no overlap merge", read_by: "weft-server/startup/daemons.rs" },
	VarSpec { name: "WEFT_RECONCILE_SPLIT_MIN_BYTES", tier: Tier::Tuning, summary: "The floor under which the overlap merge rewrites a component outright instead of splitting its cold prefix off.", accepts: "a whole number of bytes", default: "50 MiB", read_by: "weft-server/startup/daemons.rs" },
	VarSpec { name: "WEFT_RECONCILE_THRESHOLD", tier: Tier::Tuning, summary: "How many out-of-order segments an aspect must hold before the threshold sweep reconciles it.", accepts: "a non-negative whole number of segments", default: "1 — any aspect with at least one out-of-order segment; a non-numeric value stops the server from starting", read_by: "weft-server/startup/daemons.rs" },
	VarSpec { name: "WEFT_REQUIRE_GPU", tier: Tier::Test, summary: "Makes a Weft-Bench run fail instead of skipping when no usable GPU is present.", accepts: "any value", default: "unset: a missing GPU skips the GPU cases", read_by: "weft-bench/gpu_memory.rs" },
	VarSpec { name: "WEFT_RESTORE_BASE_DIR", tier: Tier::Stable, summary: "Where `POST /api/v1/storage/restore/into` publishes restored backups. Each restore lands in a subdirectory `<base>/<name>` whose `name` the caller picks.", accepts: "a directory path (absolute, or relative to the process's working directory)", default: "the parent directory of `WEFT_SEGMENT_STORE_ROOT` (the live store's own parent, so a restored root sits beside the live one)", read_by: "weft-server/backup_routes.rs" },
	VarSpec { name: "WEFT_ROW_TTL", tier: Tier::Experimental, summary: "The store-side row-level TTL as a duration with an explicit time unit (#799). A row whose age exceeds the TTL is expired and hidden from reads, and the expiry sweep counts it; `purge_expired` drops whole segments every row of which falls below the cutoff. One value now means one real span for every aspect: it is written with an optional suffix (`ns`, `us`, `ms`, `s`) and converted once per aspect into that aspect's own time unit.", accepts: "a positive whole number with an optional unit suffix — `90s`, `250ms`, `500us`, `2ns`; a bare number is seconds; unset, `0`, empty or unparseable gives NoExpiry", default: "unset: NoExpiry — every row is always visible, exactly as before the variable existed", read_by: "weftdb/types/segment_store.rs (`SegmentStoreOptions::from_env`)" },
	VarSpec { name: "WEFT_SEGMENT_CHECKPOINT_MAX_CODEC_OVERHEAD", tier: Tier::Tuning, summary: "The ceiling on the timestamp-codec override a checkpointed frame may pay, as blocked bytes over best-codec bytes — the gate that stops a column whose shape does not benefit from checkpoints being bloated for a lookup win.", accepts: "a finite number at or above 1.0 (`1.0` = only when free)", default: "1.25 (`DEFAULT_CHECKPOINT_MAX_CODEC_OVERHEAD`)", read_by: "weftdb/types/segment_store.rs (`CheckpointPolicy::from_env`)" },
	VarSpec { name: "WEFT_SEGMENT_CHECKPOINT_MIN_ROWS", tier: Tier::Tuning, summary: "The segment row floor below which no checkpoint index is written: a small segment decodes trivially, so indexing it is pure cost.", accepts: "a positive whole number of rows", default: "8,192 (`DEFAULT_CHECKPOINT_MIN_ROWS`)", read_by: "weftdb/types/segment_store.rs (`CheckpointPolicy::from_env`)" },
	VarSpec { name: "WEFT_SEGMENT_CHECKPOINT_STRIDE", tier: Tier::Tuning, summary: "Turns on the checkpoint index inside a frame — one entry every this many rows — trading about 0.4% more bytes for a bounded timestamp scan.", accepts: "a positive whole number of rows (~1024 measured the sweet spot)", default: "unset or `0`: no checkpoint index; the frames WeftDB has always written", read_by: "weftdb/types/segment_store.rs (`CheckpointPolicy::from_env`)" },
	VarSpec { name: "WEFT_SEGMENT_MMAP_READS", tier: Tier::Experimental, summary: "Range reads (and so the interpolation routes and the GPU path) memory-map their sealed `.weftseg` frames instead of reading each into a heap buffer (roadmap Phase 5, memory-mapped GPU I/O). The rows are the same; whether it is faster is what the end-to-end interpolation bench measures. A frame truncated by another process while mapped can stop the server with `SIGBUS`, which is why it is opt-in, and it needs a build with the `mmap-reads` cargo feature.", accepts: "on (`on`/`1`/`true`/`yes`) or off (`off`/`0`/`false`/`no`), any case; any other value stops the server from starting", default: "unset: off, the buffered read; a build without the feature warns once and ignores it", read_by: "weftdb/types/segment_store.rs (`SegmentStoreOptions::from_env`), read in store_open.rs" },
	VarSpec { name: "WEFT_SEGMENT_PARTIAL_BASE", tier: Tier::Tuning, summary: "Materializes a partial rollup sidecar per segment at this resolution, so a coarse read of a fine segment skips the fine rows.", accepts: "one resolution token — `seconds`, `minutes`, `hours`, …", default: "unset or unparseable: no sidecar", read_by: "weftdb/types/partial_sidecar.rs (`PartialSidecarPolicy::from_env`)" },
	VarSpec { name: "WEFT_SEGMENT_PARTIAL_MIN_ROWS", tier: Tier::Tuning, summary: "The segment row floor below which no partial sidecar is written.", accepts: "a positive whole number of rows", default: "4,096 (`DEFAULT_PARTIAL_SIDECAR_MIN_ROWS`)", read_by: "weftdb/types/partial_sidecar.rs (`PartialSidecarPolicy::from_env`)" },
	VarSpec { name: "WEFT_SEGMENT_PARTIAL_TIERS", tier: Tier::Tuning, summary: "The coarser rollup tiers to materialize beside the base, fine to coarse, so an unbounded read pays one level each instead of re-materializing.", accepts: "a comma-separated list of resolution tokens, e.g. `hours,days`; unparseable entries are dropped", default: "unset: base only", read_by: "weftdb/types/partial_sidecar.rs (`PartialSidecarPolicy::from_env`)" },
	VarSpec { name: "WEFT_SEGMENT_STORE_ROOT", tier: Tier::Stable, summary: "Opens the columnar segment store rooted at this directory, which is what makes the `/api/v1/storage/...` endpoints live at all.", accepts: "a directory path; the Storage v2 layout is created there if absent", default: "unset: no store — the stateless interpolate/downsample API only, and `503` on storage reads", read_by: "weft-server/startup/state.rs" },
	VarSpec { name: "WEFT_SEGMENT_TRANSPOSED_MAX_OVERHEAD", tier: Tier::Experimental, summary: "Writes a sealed segment's value column in the bit-sliced (bit-plane-major) codec when it costs no more than this ratio over the size-selected codec. The decode-latency win that motivated it did not survive the word-wise linear unpack, and the codec sits behind the `bitsliced-codec` cargo feature, so this is the clearest candidate for removal.", accepts: "a finite number above 0 (`1.0` = only when free)", default: "unset: the ordinary size-selected codec; a build without the feature warns once and ignores it", read_by: "weftdb/types/segment_store.rs (`TransposedPolicy::from_env`)" },
	VarSpec { name: "WEFT_SERVER_ADDR", tier: Tier::Stable, summary: "The address and port `weft-server` binds.", accepts: "a `host:port` socket address, e.g. `0.0.0.0:9000`", default: "`127.0.0.1:8080`; an unparseable value stops the server from starting", read_by: "weft-server/startup/config.rs" },
	VarSpec { name: "WEFT_SERVER_BIN", tier: Tier::Test, summary: "Points the weftdb-client live contract tests at a server binary to run, so the client is tested against a real server instead of skipped. No shipped binary reads it.", accepts: "a path to a weft-server binary", default: "unset, or naming no file: the live contract tests pass without running", read_by: "weft-client/tests/live.rs" },
	VarSpec { name: "WEFT_SHUTDOWN_GRACE_SECS", tier: Tier::Tuning, summary: "The shutdown grace (plan C9, wired by D-S14): how long the serve path lets live connections finish after the shutdown signal before the remainder are aborted and startup proceeds to the task drain and the store's shutdown.", accepts: "a positive whole number of seconds", default: "5 s (`SHUTDOWN_DRAIN` in serve.rs)", read_by: "weft-server/serve.rs, read in startup/config.rs" },
	VarSpec { name: "WEFT_SIZE_TIERED_WRITES", tier: Tier::Experimental, summary: "Turns on the size-tiered write frame selector (#984): an ingest batch is classified by its rows, bytes and aspect cardinality, and each class picks its own encoded-frame target instead of every batch aiming at one large frame. The rows are the same either way; what changes is how much of a batch is held in memory before a frame is sealed.", accepts: "on (`on`/`1`/`true`/`yes`) or off (`off`/`0`/`false`/`no`), any case, surrounding space ignored; any other value reads as off", default: "unset: off, so every batch keeps the frame target it was given before #984", read_by: "weftdb/types/segment_store.rs (`SegmentStoreOptions::from_env`, `size_tiered_writes_from`)" },
	VarSpec { name: "WEFT_SI_KNOTS", tier: Tier::Test, summary: "The window sizes, in stored samples, the stored-interpolation benchmark runs. No shipped binary reads it.", accepts: "comma-separated whole numbers; entries that do not parse are skipped", default: "`10000,100000`", read_by: "weft-server/benches/stored_interpolate.rs" },
	VarSpec { name: "WEFT_SI_REPS", tier: Tier::Test, summary: "Timed repetitions per case in the stored-interpolation benchmark, after one untimed warm-up. No shipped binary reads it.", accepts: "a positive whole number", default: "20 (also when unparsable)", read_by: "weft-server/benches/stored_interpolate.rs" },
	VarSpec { name: "WEFT_SI_ROWS", tier: Tier::Test, summary: "How many samples the stored-interpolation benchmark stores before it reads. No shipped binary reads it.", accepts: "a positive whole number", default: "1048576 (also when unparsable)", read_by: "weft-server/benches/stored_interpolate.rs" },
	VarSpec { name: "WEFT_STORE_DATABASE", tier: Tier::Tuning, summary: "Which database inside the store root the storage endpoints read and write. A Storage v2 root holds several databases, so this says whose declared aspects and rows a request sees — the container half of the store's scope.", accepts: "a database name, e.g. `default` or `v010_legacy`", default: "`default`, the database `weftdb::SegmentStore::open` uses, so a store written before this variable existed keeps opening the same way", read_by: "weft-server/store_open.rs" },
	VarSpec { name: "WEFT_STORE_SCOPE_PIN", tier: Tier::Tuning, summary: "Whether the server refuses to serve a store root that records a different `(database, subject)` scope than the two `WEFT_STORE_*` variables name (FRE-12b). Serving a scope the store does not hold looks like an empty database and then quietly fills a phantom one, so the refusal is the default.", accepts: crate::store_open::SCOPE_PIN_VALUES, default: "on: a mismatched scope stops the server from starting with status 65 and a message naming both scopes; `off` serves the configured scope anyway, for a deployment that really does hold several scopes in one root", read_by: "weft-server/store_open.rs (`ScopePin::from_env`), read in startup/state.rs" },
	VarSpec { name: "WEFT_STORE_SUBJECT", tier: Tier::Tuning, summary: "Which subject inside the store's database the storage endpoints read and write: the namespace the aspect catalog is keyed by, and the one `weft-server import-rows-mode` writes a migrated series into.", accepts: "a subject name", default: "`default`, the subject `weftdb::SegmentStore::open` uses", read_by: "weft-server/store_open.rs" },
	VarSpec { name: "WEFT_SUSPECT_FRAME_POLICY", tier: Tier::Tuning, summary: "The server's policy for what happens to a frame whose decode fails in the background (ROB-22): whether to skip the frame silently, quarantine it under its C5 class, or propagate the decode error to the caller (the behaviour before ROB-22). The policy governs both background maintenance passes and interactive requests, except that an interactive read must always surface missing data loudly.", accepts: "`skip`, `quarantine` or `fail` (case-insensitive); anything else stops the server from starting", default: "`quarantine` — a suspect frame is quarantined under its C5 class, the same outcome as a corrupt frame for the first ROB-22 deployment, so the policy is an opt-in relaxation towards `skip` or a tightening towards `fail`", read_by: "weftdb/types/segment_store.rs (`SegmentStoreOptions::from_env`), read in store_open.rs" },
	VarSpec { name: "WEFT_TEST_AMBIGUOUS_CHILD_ROOT", tier: Tier::Test, summary: "Set only in the child process the ambiguous-COMMIT test spawns: the store root it opens.", accepts: "a directory path", default: "unset", read_by: "weftdb/types/segment_store.rs (test child)" },
	VarSpec { name: "WEFT_TEST_AUDIT_FULL_CHILD", tier: Tier::Test, summary: "Marks the child process the audit write-failure test spawns, in which a file-size rlimit of zero makes the audit log's writes fail so its poisoned-failure latching is exercised. No shipped binary reads it.", accepts: "any value", default: "unset: the parent test spawns the child instead of running the scenario", read_by: "weft-server/audit.rs (test child)" },
	VarSpec { name: "WEFT_TEST_AUDIT_REFUSAL_CHILD", tier: Tier::Test, summary: "Marks the child process the audit fail-closed test spawns, in which a file-size rlimit of zero makes the audit log's writes fail so the `503 audit_unavailable` refusal is exercised over HTTP. No shipped binary reads it.", accepts: "any value", default: "unset: the parent test spawns the child instead of running the scenario", read_by: "weft-server/tests/audit_log.rs (test child)" },
	VarSpec { name: "WEFT_TEST_GLOBAL_POISON_CHILD_ROOT", tier: Tier::Test, summary: "Set only in the child process the process-wide-poison test spawns: the store root it opens.", accepts: "a directory path", default: "unset", read_by: "weftdb/types/segment_store.rs (test child)" },
	VarSpec { name: "WEFT_TEST_KEEP_CONFLICT_CHILD_ROOT", tier: Tier::Test, summary: "Set only in the child process whose skip-identical reconcile has its kept row changed under it: the store root it opens.", accepts: "a directory path", default: "unset", read_by: "weftdb/types/segment_store/swap_tests.rs (test child)" },
	VarSpec { name: "WEFT_TEST_OPEN_CHILD_ROOT", tier: Tier::Test, summary: "Set only in the child process the open-recovery test spawns: the store root it opens.", accepts: "a directory path", default: "unset", read_by: "weftdb/types/segment_store.rs (test child)" },
	VarSpec { name: "WEFT_TEST_ORPHAN_CHILD_ROOT", tier: Tier::Test, summary: "Set only in the child process that seals a frame and crashes before its commit: the store root it opens.", accepts: "a directory path", default: "unset", read_by: "weftdb/types/segment_store.rs (test child)" },
	VarSpec { name: "WEFT_TEST_PANIC_CHILD_MODE", tier: Tier::Test, summary: "Names which half of the control-plane panic test the child process is exercising, so its parent can tell a deliberate abort from a real crash. No shipped binary reads it.", accepts: "`inside` panics while the control-plane write scope is held; `outside` panics in an ordinary task", default: "unset: the child returns and the test binary exits 0", read_by: "weft-server/tests/control_plane_panic.rs (test child)" },
	VarSpec { name: "WEFT_TEST_POISON_EXIT_CHILD_ROOT", tier: Tier::Test, summary: "Set only in the child `weft-server` the poison-exit test re-invokes: the store root it opens, so the parent can point the child at the poisoned store.", accepts: "a directory path", default: "unset", read_by: "weft-server/tests/poison_exit.rs (test child)" },
	VarSpec { name: "WEFT_TEST_RACE_CHILD_ROOT", tier: Tier::Test, summary: "Set only in the child process that reconciles while a squash races it: the store root it opens.", accepts: "a directory path", default: "unset", read_by: "weftdb/types/segment_store.rs (test child)" },
	VarSpec { name: "WEFT_TEST_ROB21_ABORT_CHILD_ROOT", tier: Tier::Test, summary: "Set only in the child process that drops a store-wide sweep mid-swap: the store root it opens.", accepts: "a directory path", default: "unset", read_by: "weftdb/types/segment_store/cancel_tests.rs (test child)" },
	VarSpec { name: "WEFT_TEST_S8_CONFLICT_CHILD_ROOT", tier: Tier::Test, summary: "Set only in the child process whose reconcile is merged by a racing squash: the store root it opens.", accepts: "a directory path", default: "unset", read_by: "weftdb/types/segment_store/swap_tests.rs (test child)" },
	VarSpec { name: "WEFT_TEST_S8_SPLIT_RACE_ROOT", tier: Tier::Test, summary: "Set only in the child process whose split races a newer segment's commit: the store root it opens.", accepts: "a directory path", default: "unset", read_by: "weftdb/types/segment_store/swap_tests.rs (test child)" },
	VarSpec { name: "WEFT_TEST_S9_DROPPED_SWAP_DIR", tier: Tier::Test, summary: "Set only in the child process that drops a swap and leaves its outputs to the reaper: the directory it works in.", accepts: "a directory path", default: "unset", read_by: "weftdb/types/segment_store/swap_tests.rs (test child)" },
	VarSpec { name: "WEFT_TEST_S9_SQUASH_RACE_DIR", tier: Tier::Test, summary: "Set only in the child process that seals against a racing two-member squash: the directory it works in.", accepts: "a directory path", default: "unset", read_by: "weftdb/types/segment_store/swap_tests.rs (test child)" },
	VarSpec { name: "WEFT_TEST_S9_SUFFIX_RACE_DIR", tier: Tier::Test, summary: "Set only in the child process racing an overlap split's suffix against a later seal: the directory it works in.", accepts: "a directory path", default: "unset", read_by: "weftdb/types/segment_store/swap_tests.rs (test child)" },
	VarSpec { name: "WEFT_TEST_SWAP_MATRIX", tier: Tier::Test, summary: "Names which cell of the swap/crash matrix a child process runs, so each cell arms its faults in its own process.", accepts: "a `<mode>:<op>` spec", default: "unset", read_by: "weftdb/types/segment_store/swap_tests.rs (test child)" },
	VarSpec { name: "WEFT_TEST_SWAP_MATRIX_DIR", tier: Tier::Test, summary: "The work directory handed to the swap-matrix child named by `WEFT_TEST_SWAP_MATRIX`.", accepts: "a directory path", default: "unset", read_by: "weftdb/types/segment_store/swap_tests.rs (test child)" },
	VarSpec { name: "WEFT_TEST_TAG_SEAL_CRASH_ROOT", tier: Tier::Test, summary: "The store root handed to the tagged-seal crash child that `a_power_cut_between_tagged_frames_leaves_no_catalog_row_without_rows` starts.", accepts: "a directory path", default: "unset", read_by: "weftdb/types/segment_store/tag_seal_tests.rs (test child)" },
	VarSpec { name: "WEFT_TEST_TXN_CHILD_INDEX", tier: Tier::Test, summary: "Set only in the child process that dies inside an `IndexTxn`: the index database it opens.", accepts: "a file path", default: "unset", read_by: "weftdb/types/index_txn.rs (test child)" },
	VarSpec { name: "WEFT_TLS_CERT_FILE", tier: Tier::Stable, summary: "The PEM certificate chain the TLS listener presents (SEC-5). Set with `WEFT_TLS_KEY_FILE`; naming one without the other stops the server from starting.", accepts: "a path to a PEM file holding the certificate chain", default: "unset: no TLS — the listener is plaintext and the C8 gate applies", read_by: "weft-server/tls.rs, read in startup/config.rs" },
	VarSpec { name: "WEFT_TLS_KEY_FILE", tier: Tier::Stable, summary: "The PEM private key matching `WEFT_TLS_CERT_FILE` (SEC-5). Never logged, never served; read once at startup.", accepts: "a path to a PEM file holding the private key", default: "unset: no TLS — the listener is plaintext and the C8 gate applies", read_by: "weft-server/tls.rs, read in startup/config.rs" },
	VarSpec { name: "WEFT_UNREAD_PRUNE_SECS", tier: Tier::Tuning, summary: "How often a long-running ingest prunes the queue entries of aspects no pipeline reads, so their backlog does not grow without bound.", accepts: "a positive whole number of seconds", default: "3600 (`UNREAD_QUEUE_PRUNE_EVERY` in inputs.rs); unset, zero or malformed uses 3600", read_by: "weftdb/types/database/inputs.rs (`unread_queue_prune_every`)" },
	VarSpec { name: "WEFT_UPDATE_GOLDENS", tier: Tier::Test, summary: "Re-record the committed byte goldens from what this build writes, instead of failing when the bytes differ. No shipped binary reads it.", accepts: "any value means rewrite the fixture file", default: "unset: a golden test compares bytes and fails on a difference", read_by: "weft-physical-type/tests/golden/harness.rs, weftdb/tests/golden_sidecar.rs" },
	VarSpec { name: "WEFT_VERBOSE", tier: Tier::Test, summary: "Not WeftDB's own: it is `splimes`' verbose-logging switch. WeftDB's benchmarks clear it so a dependency's chatter cannot distort the timings they are measuring.", accepts: "any value turns the dependency's verbose output on", default: "unset (and deliberately removed at the top of the benchmarks that care about timings)", read_by: "weftdb/benches (cleared); read by the splimes dependency" },
	VarSpec { name: "WEFT_WHOLE_SAVE_SECS", tier: Tier::Test, summary: "How long the ignored turso#12714 dictionary test (`concurrent_dictionary_saves_are_read_whole_under_load`) keeps its 16 writers and 8 readers running, so a soak can run it for longer. No shipped binary reads it.", accepts: "a whole number of seconds", default: "60 s (also when unparsable)", read_by: "weftdb/types/database/outputs.rs (test bodies)" },
	VarSpec { name: "WEFT_WIDEN_BENCH_POINTS", tier: Tier::Test, summary: "How many points the JSON widening benchmark converts, so a smoke run can shrink it. No shipped binary reads it.", accepts: "a positive whole number", default: "500000 (also when unparsable)", read_by: "weft-server/benches/json_widening.rs" },
	VarSpec { name: "WEFT_WORKER_THREADS", tier: Tier::Tuning, summary: "The worker-thread count of the tokio runtime the binary builds (ROB-11, Admission II's runtime-builder side): the pool Admission I's class budgets spend, sized beside them. The runtime is shut down with plan C9's `shutdown_timeout` (5 s) whatever this is set to.", accepts: "a positive whole number of threads", default: "unset: one worker per available core (the runtime's own default)", read_by: "weft-server/runtime.rs, read in main.rs before the runtime is built" },
	VarSpec { name: "WEFT_WRITE_STALL_TIMEOUT_SECS", tier: Tier::Tuning, summary: "How long a connection's writes may make no progress (a peer that stopped reading) before the connection is closed (SEC-4, pre-auth).", accepts: "a positive whole number of seconds", default: "10 s (`DEFAULT_WRITE_STALL_TIMEOUT` in serve.rs)", read_by: "weft-server/serve.rs, read in startup/config.rs" },
	VarSpec { name: "WEFT_XBENCH_CLICKHOUSE", tier: Tier::Test, summary: "Points the cross-engine benchmark's live ClickHouse test at a server, so the ClickHouse arms are checked against WeftDB's reference. No shipped binary reads it.", accepts: "a ClickHouse HTTP endpoint, e.g. `http://127.0.0.1:8123`", default: "unset: the live test returns without checking anything", read_by: "weft-xbench/lib.rs (test body)" },
	VarSpec { name: "WEFT_XBENCH_INFLUXDB3", tier: Tier::Test, summary: "Points the cross-engine benchmark's live InfluxDB 3 test at a server, so the InfluxDB 3 arm is checked against WeftDB's reference. No shipped binary reads it.", accepts: "an InfluxDB 3 HTTP endpoint, e.g. `http://127.0.0.1:8181`", default: "unset: the live test returns without checking anything", read_by: "weft-xbench/lib.rs (test body)" },
	VarSpec { name: "WEFT_XBENCH_IOTDB", tier: Tier::Test, summary: "Points the cross-engine benchmark's live IoTDB test at a server's REST service, so the IoTDB arm is checked against WeftDB's reference. No shipped binary reads it.", accepts: "an Apache IoTDB REST service, e.g. `http://127.0.0.1:18080` (user `root`, password `root`)", default: "unset: the live test returns without checking anything", read_by: "weft-xbench/lib.rs (test body)" },
	VarSpec { name: "WEFT_XBENCH_QUESTDB", tier: Tier::Test, summary: "Points the cross-engine benchmark's live QuestDB test at a server, so the QuestDB arms are checked against WeftDB's reference. No shipped binary reads it.", accepts: "a QuestDB server's `host:port`, e.g. `127.0.0.1:9000` (QWP and HTTP share it)", default: "unset: the live test returns without checking anything", read_by: "weft-xbench/lib.rs (test body)" },
	VarSpec { name: "WEFT_XBENCH_TIMESCALE", tier: Tier::Test, summary: "Points the cross-engine benchmark's live TimescaleDB test at a server, so the TimescaleDB arms are checked against WeftDB's reference. No shipped binary reads it.", accepts: "a PostgreSQL connection string for a server with the timescaledb extension, e.g. `postgresql://postgres:<password>@127.0.0.1:5432/xbench`", default: "unset: the live test returns without checking anything", read_by: "weft-xbench/lib.rs (test body)" },
];

/// How far a misspelled name may be from a registered one and still be called a typo.
///
/// Two edits: enough for `WEFT_BACKUP_DIRS` (one letter), `WEFT_BUCKUP_DIR` (one letter),
/// `WEFT_RECONCIL_INTERVAL_SECS` (one letter) and `WEFT_ON_AMBIGUOUS_COMMIT` (one letter);
/// far enough that an unrelated `WEFT_` variable from another program is not mistaken for
/// ours, because a wrong suggestion is worse than none.
const MAX_SUGGEST_DISTANCE: usize = 2;

/// The name prefixes the project owns, lowercased because the comparison is
/// case-insensitive: a `weft_server_addr` in a systemd unit is a mistake worth naming, and
/// the environment on Windows is not case-sensitive anyway.
///
/// An unknown name outside them is somebody else's variable — the environment also holds
/// `PATH`, `RUST_LOG` and every other program's settings, and a server that comments on
/// those stops being usable anywhere else.
const OUR_PREFIXES: &[&str] = &["weft_"];

/// Look up one variable by its exact name.
///
/// [`VARS`] is sorted by name, so this binary-searches instead of carrying a map that
/// could disagree with the list.
#[must_use]
pub fn spec(name: &str) -> Option<&'static VarSpec> {
	VARS.binary_search_by(|spec| spec.name.as_bytes().cmp(name.as_bytes())).ok().map(|index| &VARS[index])
}

/// Every registered variable, sorted by name. PAC-5d generates the configuration
/// documentation from this.
/// Every registered variable, in registry order.
///
/// PAC-5d (generated configuration docs) walks this; so does anything that wants the
/// surface rather than one name.
#[must_use = "the registry is the whole configuration surface; walking it is the point"]
pub fn vars() -> impl Iterator<Item = &'static VarSpec> {
	VARS.iter()
}

/// The registered name closest to `name`, when one is close enough to be the spelling the
/// operator meant.
///
/// Case-insensitive, at most `MAX_SUGGEST_DISTANCE` edits apart, the nearest
/// one if several are equally close.
#[must_use]
pub fn suggest(name: &str) -> Option<&'static str> {
	let misspelled = name.to_ascii_lowercase();
	VARS.iter().map(|spec| (edit_distance(&misspelled, &spec.name.to_ascii_lowercase(), MAX_SUGGEST_DISTANCE), spec.name)).filter(|(distance, _)| *distance <= MAX_SUGGEST_DISTANCE).min_by_key(|(distance, _)| *distance).map(|(_, name)| name)
}

/// One line per environment entry the operator should hear about, in the order the
/// environment lists them:
///
/// - a name in WeftDB's namespace that the registry does not know — with the nearest
///   registered spelling when there is one, because a mistyped variable is silently
///   ignored and that is the most expensive kind of configuration bug; the name is matched
///   case-insensitively, so `weft_backup_dir` is reported too;
/// - a `Test`-tier channel set on a real process, which does nothing useful and usually
///   means a harness's environment leaked into a deployment.
///
/// Unset variables, and variables outside the `WEFT_` namespace the project owns, are not
/// commented on.
#[must_use]
pub fn warnings_for(entries: impl IntoIterator<Item = (String, String)>) -> Vec<String> {
	let mut warnings = Vec::new();
	for (name, _) in entries {
		let known = spec(&name);
		if let Some(spec) = known {
			if spec.tier == Tier::Test {
				warnings.push(format!("{} is a test-harness channel (read by {}), not configuration: it should not be set on a real server", name, spec.read_by));
			}
			continue;
		}
		if !OUR_PREFIXES.iter().any(|prefix| name.to_ascii_lowercase().starts_with(prefix)) {
			continue;
		}
		match suggest(&name) {
			Some(suggestion) => warnings.push(format!("{name} is not a WeftDB variable; did you mean {suggestion}? Setting {name} changes nothing")),
			None => warnings.push(format!("{name} is not a WeftDB variable — no setting of it changes anything, and nothing in this build reads it")),
		}
	}
	warnings
}

/// [`warnings_for`] over this process's actual environment.
#[must_use]
pub fn warnings_from_env() -> Vec<String> {
	warnings_for(std::env::vars_os().filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?))))
}

/// Print what the environment got wrong, once, at startup.
///
/// It runs before the store is opened, so a mistyped name is the first thing an operator
/// reads rather than a behaviour they deduce from a log line three screens down. It never
/// fails startup: an unknown variable is a warning, not a decision. The server's startup
/// does not call this any more — PAC-5b made the surface strict ([`strict_errors_from_env`]
/// refuses, exit [`CONFIG_EXIT_CODE`]); this remains for callers that only want the report.
pub fn report() {
	for warning in warnings_from_env() {
		eprintln!("weft-server: {warning}");
	}
}

/// The `EX_CONFIG` exit status (plan C7): invalid configuration or an unsupported
/// deployment, including filesystem refusals.
pub const CONFIG_EXIT_CODE: i32 = 78;

/// The `EX_DATAERR`-class exit status (plan C7).
///
/// The store needs operator action — a layout or `min_write_layout` newer than this binary,
/// an unreadable `STORE_FORMAT`, a scope mismatch, an incomplete restore, or frames without a
/// control plane.
pub const STORE_EXIT_CODE: i32 = 65;

/// The exit status (plan C7) for a store root already locked by another process.
pub const ROOT_LOCKED_EXIT_CODE: i32 = 75;

/// The `EX_USAGE` exit status (plan C7): the command line itself is wrong —
/// an unknown command, an unknown option, or a missing value — so nothing
/// was attempted.
///
/// The operator CLI ([`crate::cli`]) owns this class: a
/// subcommand's own parse errors exit with it, and so does a first word
/// that names no command at all.
pub const USAGE_EXIT_CODE: i32 = 2;

/// The exit status (plan C7) for an unexpected error: the failure no other
/// row of the table names.
///
/// It is what the runtime's own error report (the
/// `fn main() -> anyhow::Result<()>` return) exits with, so a caller only
/// sees it when no phase classified the failure first.
pub const UNEXPECTED_EXIT_CODE: i32 = 1;

/// Variables whose registry `accepts` shape is a non-negative whole number. A value
/// outside that shape was, before PAC-5b, refused by some readers and silently
/// defaulted by others; strict validation refuses it wherever it appears.
const NON_NEGATIVE_INTS: &[&str] = &["WEFT_BACKUP_INTERVAL_SECS", "WEFT_BACKUP_KEEP", "WEFT_DECODE_BREAKER_COOLDOWN_SECS", "WEFT_DECODE_BREAKER_FAILURES", "WEFT_DISK_RESERVE_BYTES", "WEFT_IDLE_HANDLE_SWEEP_SECS", "WEFT_MAINTENANCE_BREAKER_COOLDOWN_SECS", "WEFT_MAINTENANCE_BREAKER_FAILURES", "WEFT_RECONCILE_INTERVAL_SECS", "WEFT_RECONCILE_THRESHOLD", "WEFT_RECONCILE_SPLIT_MIN_BYTES", "WEFT_SEGMENT_CHECKPOINT_STRIDE"];

/// Variables whose registry `accepts` shape is a positive whole number.
const POSITIVE_INTS: &[&str] = &["WEFT_COMPACT_TARGET_ROWS", "WEFT_EXTRACTED_BATCH_RETENTION_SECS", "WEFT_HEADER_READ_TIMEOUT_SECS", "WEFT_INGEST_BODY_TIMEOUT_SECS", "WEFT_INGEST_MAX_INFLIGHT_BYTES", "WEFT_KEEP_ALIVE_TIMEOUT_SECS", "WEFT_MAX_CONNECTIONS", "WEFT_MAX_INGEST_BYTES", "WEFT_MAX_INGEST_DECODED_BYTES", "WEFT_MAX_INGEST_ROWS", "WEFT_MAX_INTERPOLATE_POINTS", "WEFT_MAX_SERIES_PER_ASPECT", "WEFT_QUERY_MAX_INFLIGHT", "WEFT_RECONCILE_MAX_SPLITS", "WEFT_SEGMENT_CHECKPOINT_MIN_ROWS", "WEFT_SEGMENT_PARTIAL_MIN_ROWS", "WEFT_SHUTDOWN_GRACE_SECS", "WEFT_WORKER_THREADS", "WEFT_WRITE_STALL_TIMEOUT_SECS"];

/// One line per *value* the operator should hear about, in the order the environment
/// lists them.
///
/// A registered numeric variable holding a value outside the shape its
/// registry entry accepts, or a closed enum whose reader used to warn and keep serving
/// (`WEFT_ON_AMBIGUOUS_COMMIT`:
///
/// `poison` or `exit`; `WEFT_STORE_SCOPE_PIN`: on or off).
/// Variables whose readers define open shapes (paths, endpoints, truthy flags where
/// anything else is simply "off") are not judged here — their own startup phase refuses
/// what it cannot use.
#[must_use]
pub fn value_errors_for(entries: impl IntoIterator<Item = (String, String)>) -> Vec<String> {
	let mut errors = Vec::new();
	for (name, value) in entries {
		let trimmed = value.trim();
		if NON_NEGATIVE_INTS.contains(&name.as_str()) {
			if trimmed.parse::<u64>().is_err() {
				errors.push(format!("{name}={value:?} is not a non-negative whole number, which is the only shape it accepts"));
			}
		} else if POSITIVE_INTS.contains(&name.as_str()) {
			if trimmed.parse::<u64>().ok().as_ref().is_none_or(|n| *n == 0) {
				errors.push(format!("{name}={value:?} is not a positive whole number, which is the only shape it accepts"));
			}
		} else if name == "WEFT_SEGMENT_CHECKPOINT_MAX_CODEC_OVERHEAD" {
			if trimmed.parse::<f64>().ok().as_ref().is_none_or(|n| !(n.is_finite() && *n >= 1.0)) {
				errors.push(format!("{name}={value:?} is not a finite number at or above 1.0, which is the only shape it accepts"));
			}
		} else if name == "WEFT_SEGMENT_TRANSPOSED_MAX_OVERHEAD" {
			if trimmed.parse::<f64>().ok().as_ref().is_none_or(|n| !(n.is_finite() && *n > 0.0)) {
				errors.push(format!("{name}={value:?} is not a finite number above 0, which is the only shape it accepts"));
			}
		} else if name == "WEFT_SEGMENT_MMAP_READS" || name == "WEFT_STORE_SCOPE_PIN" {
			if crate::store_open::ScopePin::parse_strict(trimmed).is_none() {
				errors.push(format!("{name}={value:?} is neither on (`on`/`1`/`true`/`yes`) nor off (`off`/`0`/`false`/`no`), the only values it accepts"));
			}
		} else if name == "WEFT_SUSPECT_FRAME_POLICY" && !(trimmed.is_empty() || trimmed.eq_ignore_ascii_case("skip") || trimmed.eq_ignore_ascii_case("quarantine") || trimmed.eq_ignore_ascii_case("fail")) {
			errors.push(format!("{name}={value:?} is neither `skip`, `quarantine` nor `fail`, the only values it accepts"));
		} else if name == "WEFT_ON_AMBIGUOUS_COMMIT" && !(trimmed.is_empty() || trimmed.eq_ignore_ascii_case("poison") || trimmed.eq_ignore_ascii_case("exit")) {
			errors.push(format!("{name}={value:?} is neither `poison` nor `exit`, the only values it accepts"));
		}
	}
	errors
}

/// Every reason strict server configuration (PAC-5b).
///
/// Refuses this environment: the name problems [`warnings_for`] reports (an unknown `WEFT_`
/// name, a `Test`-tier channel set on a real server) plus the value problems
/// [`value_errors_for`] reports.
///
/// An empty result is a configuration the server will start with; anything
/// else is refused before any phase reads a setting, with exit [`CONFIG_EXIT_CODE`].
#[must_use]
pub fn strict_errors_for(entries: Vec<(String, String)>) -> Vec<String> {
	let mut errors = warnings_for(entries.iter().cloned());
	errors.extend(value_errors_for(entries));
	errors
}

/// [`strict_errors_for`] over this process's actual environment.
#[must_use]
pub fn strict_errors_from_env() -> Vec<String> {
	strict_errors_for(std::env::vars_os().filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?))).collect())
}

/// The Levenshtein distance between two names, both already lowercased, stopping as soon
/// as the distance provably exceeds `stop` (every caller only asks "close enough?").
fn edit_distance(a: &str, b: &str, stop: usize) -> usize {
	let (a, b) = (a.as_bytes(), b.as_bytes());
	// Names differ in length by more than the threshold: no number of edits within it
	// turns one into the other, and that is the cheapest test there is.
	if a.len().abs_diff(b.len()) > stop {
		return stop + 1;
	}
	let mut previous: Vec<usize> = (0..=b.len()).collect();
	let mut current: Vec<usize> = vec![0; b.len() + 1];
	for (row, letter_a) in a.iter().enumerate() {
		current[0] = row + 1;
		let mut row_minimum = current[0];
		for (column, letter_b) in b.iter().enumerate() {
			let substitution = previous[column] + usize::from(letter_a != letter_b);
			current[column + 1] = substitution.min(previous[column + 1] + 1).min(current[column] + 1);
			row_minimum = row_minimum.min(current[column + 1]);
		}
		// The best any later row can reach is this row's minimum, so once that is past
		// the threshold the answer is already "too far".
		if row_minimum > stop {
			return stop + 1;
		}
		std::mem::swap(&mut previous, &mut current);
	}
	previous[b.len()]
}

/// The names of the crates the registry must cover, asserted separately so a crate renamed
/// out of the walk cannot quietly shrink the net.
#[cfg(test)]
const COVERAGE_CRATES: &[&str] = &["weftdb", "weft-server", "weft-tui", "weft-bench", "weft-orchestration"];

/// Names of directories never walked: build output, VCS metadata, the vendored v0.1.0
/// sources under `compat/` (byte-exact from the tag, so their `env::var` calls are not
/// ours to register), and prose or scripts, which read no environment.
#[cfg(test)]
const SKIP_DIRS: &[&str] = &["target", ".git", "compat", "docs", "scripts", "fixtures", "node_modules"];

/// Workspace files that quote environment names which must *not* be registered: the
/// misspellings used as fixtures for the warning itself, and another program's variables.
/// They sit outside the net because their literals are the disease, not the symptom.
#[cfg(test)]
const FIXTURE_FILES: &[&str] = &["src/settings.rs", "tests/config_warnings.rs"];

/// Every `WEFT_`/`TEST_`/`SKIP_`/`OTEL_`-prefixed name that appears as a string literal in
/// any workspace crate's source, comment lines excluded.
///
/// This is the registry's coverage net: a literal is how a name reaches `env::var`, so the
/// set of literals is the set of names the code can actually ask for.
#[cfg(test)]
fn env_names_in_workspace() -> BTreeSet<String> {
	let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("weft-server sits in the workspace root").to_path_buf();
	let fixtures: Vec<PathBuf> = FIXTURE_FILES.iter().map(|file| Path::new(env!("CARGO_MANIFEST_DIR")).join(file)).collect();
	let mut found = BTreeSet::new();
	let mut directories = vec![root];
	while let Some(directory) = directories.pop() {
		let Ok(entries) = std::fs::read_dir(&directory) else { continue };
		for entry in entries.flatten() {
			let path = entry.path();
			let name = entry.file_name().to_string_lossy().into_owned();
			if SKIP_DIRS.iter().any(|skip| *skip == name) || name.starts_with('.') || fixtures.contains(&path) {
				continue;
			}
			if path.is_file() {
				if path.extension().is_some_and(|extension| extension == "rs") {
					found.extend(env_names_in_source(&std::fs::read_to_string(&path).unwrap_or_default()));
				}
			} else {
				directories.push(path);
			}
		}
	}
	found
}

/// The environment-name literals on one source file's code lines.
///
/// A name counts when it is a whole string literal (so `"WEFT_BACKUP_DIR is set"` is not
/// one) and starts with a prefix the project or OpenTelemetry owns. Comment lines are
/// skipped: they document names rather than read them, and a design note about a variable
/// that does not exist yet must not force a registry entry.
#[cfg(test)]
fn env_names_in_source(source: &str) -> BTreeSet<String> {
	const PREFIXES: &[&str] = &["WEFT_", "TEST_", "SKIP_", "OTEL_"];
	let mut found = BTreeSet::new();
	for line in source.lines() {
		let code = line.trim_start();
		if code.starts_with("//") || code.starts_with("/*") || code.starts_with('*') {
			continue;
		}
		// Quoted segments alternate: splitting on `"` yields text, literal, text, literal…
		for candidate in code.split('"').skip(1).step_by(2) {
			if candidate.len() >= 6 && candidate.chars().all(|letter| letter.is_ascii_uppercase() || letter == '_' || letter.is_ascii_digit()) && PREFIXES.iter().any(|prefix| candidate.starts_with(prefix)) {
				found.insert(candidate.to_string());
			}
		}
	}
	found
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A registry that is not sorted cannot be binary-searched, and one with a name that
	/// reads differently in two places is not a registry.
	#[test]
	fn the_registry_is_sorted_and_fully_described() {
		let mut previous: Option<&'static VarSpec> = None;
		for spec in VARS {
			if let Some(previous) = previous {
				assert!(previous.name < spec.name, "{} follows {}, so the list is not sorted and spec()'s binary search is wrong", spec.name, previous.name);
			}
			previous = Some(spec);
			assert!(spec.name.len() >= 5 && spec.name.chars().all(|letter| letter.is_ascii_uppercase() || letter == '_' || letter.is_ascii_digit()), "{:?} is not a variable name", spec.name);
			for (field, value) in [("summary", spec.summary), ("accepts", spec.accepts), ("default", spec.default), ("read_by", spec.read_by)] {
				assert!(!value.trim().is_empty(), "{} describes its {field} as empty", spec.name);
			}
		}
		assert_eq!(VARS.len(), 130, "the registry's size is asserted so an entry added or dropped is a deliberate act");
	}

	/// The registry's whole point: it cannot drift from the code. A name read but not
	/// registered means an operator's typo of it is silent; a name registered but not read
	/// means the documentation promises something the build does not do.
	#[test]
	fn every_environment_name_the_workspace_reads_is_registered() {
		let read = env_names_in_workspace();
		let registered: BTreeSet<String> = VARS.iter().map(|spec| spec.name.to_string()).collect();
		let unregistered: Vec<&str> = read.iter().map(String::as_str).filter(|name| spec(name).is_none()).collect();
		let unread: Vec<&str> = registered.iter().map(String::as_str).filter(|name| !read.contains(*name)).collect();
		assert!(unregistered.is_empty(), "{unregistered:?} are read from the environment by some crate but are not in settings::VARS — add a VarSpec (pick a tier, say what it accepts and what happens unset)");
		assert!(unread.is_empty(), "{unread:?} are in settings::VARS but no crate reads them any more — remove the entry, or the documentation promises a variable this build ignores");
	}

	/// A crate renamed or moved out of the walk would quietly shrink the net above, so the
	/// crates it claims to cover are asserted to be there.
	#[test]
	fn the_coverage_walk_sees_every_crate_it_claims() {
		let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("weft-server sits in the workspace root");
		for crate_name in COVERAGE_CRATES {
			assert!(root.join(crate_name).join("src").is_dir(), "{crate_name}/src is not where the registry's coverage walk expects it — update COVERAGE_CRATES rather than let the net shrink");
		}
	}

	/// Tiers are not decoration: `Test` is the plan's allowlist and `Stable` is the part of
	/// the 1.0 promise named in decision 4 ("stable environment variables"). Both sets are
	/// written out here, so moving a name between tiers is a deliberate, reviewable act
	/// rather than a silent edit in a long list.
	#[test]
	fn the_tiers_are_the_explicit_choice_they_claim() {
		let stable: Vec<&str> = VARS.iter().filter(|spec| spec.tier == Tier::Stable).map(|spec| spec.name).collect();
		assert_eq!(stable, ["OTEL_EXPORTER_OTLP_ENDPOINT", "WEFT_ALLOW_ANY_HOST", "WEFT_ALLOW_PLAINTEXT", "WEFT_AUDIT_FILE", "WEFT_AUTH", "WEFT_BACKUP_DIR", "WEFT_DATA_DIR", "WEFT_KEYS_FILE", "WEFT_ON_AMBIGUOUS_COMMIT", "WEFT_RESTORE_BASE_DIR", "WEFT_SEGMENT_STORE_ROOT", "WEFT_SERVER_ADDR", "WEFT_TLS_CERT_FILE", "WEFT_TLS_KEY_FILE"], "the stable surface is what 1.0 promises; adding to it costs a deprecation cycle later");
		let experimental: Vec<&str> = VARS.iter().filter(|spec| spec.tier == Tier::Experimental).map(|spec| spec.name).collect();
		assert_eq!(experimental, ["WEFT_BENCH_RUNS_DIR", "WEFT_FLIGHT_ADDR", "WEFT_GPU_ADAPTER", "WEFT_GPU_BACKEND", "WEFT_GPU_CALIBRATE", "WEFT_GPU_DEVICES", "WEFT_MAINTENANCE_MAX_OP_SECONDS", "WEFT_MAINTENANCE_MAX_OUTPUT_BYTES", "WEFT_MAINTENANCE_MAX_SEGMENT_BYTES", "WEFT_MEMORY_BUDGET_BYTES", "WEFT_ROW_TTL", "WEFT_SEGMENT_MMAP_READS", "WEFT_SEGMENT_TRANSPOSED_MAX_OVERHEAD", "WEFT_SIZE_TIERED_WRITES"], "two surfaces outside the 1.0 freeze (the bench-run routes and the Flight listener), and fourteen knobs whose benefit is unproven (GPU adapter, backend pin and multi-device selection, GPU calibration's thresholds, memory-mapped range reads, a codec the measurements retired, a maintenance output budget and a segment ceiling no measurement has sized yet, a wall-clock budget for the sweep itself, a row TTL whose expression in the aspect's time unit is still untuned, and the memory budget no enforcement has turned on yet)");
		let harness: BTreeSet<&str> = VARS.iter().filter(|spec| spec.tier == Tier::Test).map(|spec| spec.name).collect();
		let allowlist: BTreeSet<&str> = ["SKIP_SLOW_TESTS", "WEFT_FAULT", "WEFT_FAULT_TEST_CHILD", "WEFT_REQUIRE_GPU", "WEFT_SERVER_BIN", "WEFT_TEST_AMBIGUOUS_CHILD_ROOT", "WEFT_TEST_AUDIT_FULL_CHILD", "WEFT_TEST_AUDIT_REFUSAL_CHILD", "WEFT_TEST_GLOBAL_POISON_CHILD_ROOT", "WEFT_TEST_KEEP_CONFLICT_CHILD_ROOT", "WEFT_TEST_OPEN_CHILD_ROOT", "WEFT_TEST_ORPHAN_CHILD_ROOT", "WEFT_TEST_PANIC_CHILD_MODE", "WEFT_TEST_POISON_EXIT_CHILD_ROOT", "WEFT_TEST_RACE_CHILD_ROOT", "WEFT_TEST_ROB21_ABORT_CHILD_ROOT", "WEFT_TEST_S8_CONFLICT_CHILD_ROOT", "WEFT_TEST_S8_SPLIT_RACE_ROOT", "WEFT_TEST_S9_DROPPED_SWAP_DIR", "WEFT_TEST_S9_SQUASH_RACE_DIR", "WEFT_TEST_S9_SUFFIX_RACE_DIR", "WEFT_TEST_SWAP_MATRIX", "WEFT_TEST_SWAP_MATRIX_DIR", "WEFT_TEST_TAG_SEAL_CRASH_ROOT", "WEFT_TEST_TXN_CHILD_INDEX", "WEFT_BENCH_BACKUP_DIR", "WEFT_BTC_CSV", "WEFT_DB_NEW_CRASH_CHILD", "WEFT_ENOSPC_CHILD_ROOT", "WEFT_LEGACY_CONSUMER_CRASH_CHILD", "WEFT_LEGACY_INGEST_CRASH_CHILD", "WEFT_MULTISERIES_CRASH_CHILD", "WEFT_UPDATE_GOLDENS", "WEFT_VERBOSE", "WEFT_XBENCH_CLICKHOUSE", "WEFT_XBENCH_INFLUXDB3", "WEFT_XBENCH_IOTDB", "WEFT_XBENCH_QUESTDB", "WEFT_XBENCH_TIMESCALE", "WEFT_BENCH_INTERPOLATE_POINTS", "WEFT_JBC_REPS", "WEFT_JBC_VALUES", "WEFT_SI_KNOTS", "WEFT_SI_REPS", "WEFT_SI_ROWS", "WEFT_WHOLE_SAVE_SECS", "WEFT_WIDEN_BENCH_POINTS"].into_iter().collect();
		assert_eq!(harness, allowlist, "the Test tier is the plan's allowlist: a channel a test harness sets for the child it spawns, and nothing else may sit in it");
		assert_eq!(VARS.iter().filter(|spec| spec.tier == Tier::Tuning).count(), VARS.len() - stable.len() - experimental.len() - allowlist.len(), "every remaining name is Tuning: a knob whose value is deployment-specific and whose number is still moving");
	}

	/// The failure this module exists for: a name one edit away from a real one, which the
	/// process otherwise ignores completely.
	#[test]
	fn a_misspelled_variable_is_named_with_the_nearest_spelling() {
		for (misspelled, intended) in [("WEFT_BACKUP_DIRS", "WEFT_BACKUP_DIR"), ("WEFT_BUCKUP_DIR", "WEFT_BACKUP_DIR"), ("WEFT_BACKUP_INTERVEL_SECS", "WEFT_BACKUP_INTERVAL_SECS"), ("WEFT_RECONCIL_INTERVAL_SECS", "WEFT_RECONCILE_INTERVAL_SECS"), ("WEFT_ON_AMBIGUOUS_COMIT", "WEFT_ON_AMBIGUOUS_COMMIT"), ("WEFT_SERVER_ADDRA", "WEFT_SERVER_ADDR"), ("weft_server_addr", "WEFT_SERVER_ADDR")] {
			assert_eq!(suggest(misspelled), Some(intended), "{misspelled} should be recognised as {intended}");
			let warnings = warnings_for([(misspelled.to_string(), "1".to_string())]);
			assert_eq!(warnings.len(), 1, "{misspelled} is one warning");
			assert!(warnings[0].contains(intended), "{} names the spelling it meant", warnings[0]);
		}
	}

	/// …and the suggestion bar is not so loose that an unrelated `WEFT_` variable from
	/// another program is reported as ours.
	#[test]
	fn an_unrelated_variable_is_not_mistaken_for_a_typo() {
		assert_eq!(suggest("WEFT_LOG_LEVEL"), None, "no registered name is within two edits, so guessing would be worse than saying nothing");
		let warnings = warnings_for([("WEFT_LOG_LEVEL".to_string(), "debug".to_string())]);
		assert_eq!(warnings.len(), 1);
		assert!(!warnings[0].contains("did you mean"), "{} must not guess", warnings[0]);
	}

	/// The environment holds other programs' variables too. Commenting on those would make
	/// the server unusable anywhere else, so only WeftDB's namespace is ever mentioned.
	#[test]
	fn somebody_elses_variable_says_nothing() {
		assert!(warnings_for([("PATH".to_string(), "/usr/bin".to_string()), ("RUST_LOG".to_string(), "info".to_string()), ("TEST_HOST".to_string(), "127.0.0.1".to_string()), ("SKIP_LOCK_CHECK".to_string(), "1".to_string())]).is_empty(), "none of these is ours to comment on");
	}

	/// PAC-5b strictness: the name problems and the value problems are both refusals,
	/// and a correctly shaped value is not one.
	#[test]
	fn strict_errors_cover_bad_names_and_bad_values() {
		assert_eq!(strict_errors_for(vec![("WEFT_BACKUP_KEEP".into(), "3".into()), ("WEFT_ON_AMBIGUOUS_COMMIT".into(), " EXIT ".into()), ("WEFT_STORE_SCOPE_PIN".into(), " OFF ".into()), ("WEFT_SEGMENT_CHECKPOINT_MAX_CODEC_OVERHEAD".into(), "1.25".into())]), [] as [std::string::String; 0]);
		for (name, value) in [("WEFT_BACKUP_KEEP", "-1"), ("WEFT_BACKUP_KEEP", "three"), ("WEFT_MAX_INTERPOLATE_POINTS", "0"), ("WEFT_SEGMENT_CHECKPOINT_MAX_CODEC_OVERHEAD", "0.5"), ("WEFT_SEGMENT_TRANSPOSED_MAX_OVERHEAD", "0"), ("WEFT_ON_AMBIGUOUS_COMMIT", "nonsense"), ("WEFT_STORE_SCOPE_PIN", "maybe")] {
			let errors = strict_errors_for(vec![(name.into(), value.into())]);
			assert_eq!(errors.len(), 1, "{name}={value}: {errors:?}");
			assert!(errors[0].starts_with(name), "{errors:?}");
		}
		assert_eq!(strict_errors_for(vec![("WEFT_LOG_LEVEL".into(), "debug".into())]).len(), 1, "an unknown name is a strict error too");
		// SEC-8: the packaging track's `WEFT_ALLOW_INSECURE_BIND` is
		// dropped for `WEFT_AUTH=disabled` (§3) — it is not registered,
		// so setting it refuses the start as an unknown name rather
		// than silently weakening the exposure matrix.
		assert_eq!(strict_errors_for(vec![("WEFT_ALLOW_INSECURE_BIND".into(), "1".into())]).len(), 1, "the dropped bind opt-in is refused, not honoured");
	}

	/// A registered name set correctly is silent — no noise about a configured server — and
	/// a test harness's channel set on a real process is not.
	#[test]
	fn a_configured_environment_is_silent_and_a_harness_channel_is_not() {
		let configured = [("WEFT_SERVER_ADDR", "0.0.0.0:9000"), ("WEFT_BACKUP_KEEP", "3"), ("WEFT_ON_AMBIGUOUS_COMMIT", "exit"), ("WEFT_SEGMENT_STORE_ROOT", "/var/lib/weftdb"), ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://localhost:4317")];
		assert!(warnings_for(configured.map(|(name, value)| (name.to_string(), value.to_string()))).is_empty(), "every one of these is registered and in force: a server that is configured correctly must print nothing");
		let warnings = warnings_for([("WEFT_FAULT".to_string(), "S-frame-synced:abort".to_string())]);
		assert_eq!(warnings.len(), 1);
		assert!(warnings[0].contains("test-harness channel"), "{} says what WEFT_FAULT is", warnings[0]);
	}

	#[test]
	fn spec_answers_for_every_registered_name_and_nothing_else() {
		for entry in vars() {
			assert_eq!(spec(entry.name).map(|found| found.name), Some(entry.name), "{} looks itself up", entry.name);
		}
		assert!(spec("WEFT_NOT_A_REAL_VARIABLE").is_none());
		assert!(spec("weft_server_addr").is_none(), "the environment is case-sensitive; a lowercase name is not the same variable");
	}

	#[test]
	fn edit_distance_measures_typos_and_stops_early() {
		assert_eq!(edit_distance("weft_backup_dir", "weft_backup_dirs", 2), 1);
		assert_eq!(edit_distance("weft_backup_dir", "weft_buckup_dir", 2), 1);
		assert_eq!(edit_distance("weft_backup_dir", "weft_backup_dir", 2), 0);
		assert_eq!(edit_distance("weft_backup_dir", "weft_server_addr", 2), 3, "a genuinely different name");
		assert_eq!(edit_distance("weft_backup_dir", "otel_exporter_otlp_endpoint", 2), 3, "the early stop reports past-the-threshold, not the exact distance");
	}

	/// The scan itself, so a coverage failure is never ambiguous about which end broke.
	#[test]
	fn the_source_scan_finds_literals_and_ignores_prose() {
		let names = env_names_in_source("let root = std::env::var(\"WEFT_SEGMENT_STORE_ROOT\").ok();\n\t/// documents `WEFT_MENTIONED_IN_PROSE_ONLY`\n\t// \"WEFT_IN_A_COMMENT\"\n\tlet corpus = \"BTCUSD\";\n\tlet built = format!(\"WEFT_CONSTRUCTED_{name}\");\n\tassert!(stderr.contains(\"WEFT_ON_AMBIGUOUS_COMMIT=exit\"), \"it says why\");\n");
		assert_eq!(names.into_iter().collect::<Vec<_>>(), ["WEFT_SEGMENT_STORE_ROOT"], "a literal in code counts; prose, comments, a corpus name, a constructed name and a sentence that merely quotes a name do not");
	}

	/// Smoke: reading the real environment cannot fail the server's startup.
	#[test]
	fn reporting_on_the_real_environment_cannot_panic() {
		let _ = warnings_from_env();
		report();
	}
}
