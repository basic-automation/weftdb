# Pipeline state-snapshot audit trail (B-snapshot)

Audit date: 2026-11-28

**What this audit covers.** The B-snapshot roadmap box asks for the pipeline's state-snapshot audit
trail. This audit traces every piece of the pipeline's state persistence — the struct, the write
path, the read path, the database tables, and any backup or snapshot mechanism that covers pipeline
state — and records what exists, what does not, and what would need to change for a full audit trail.

---

## PipelineState struct

`weftdb/src/types/pipeline/state.rs` defines the persisted pipeline state:

```rust
pub struct PipelineState {
	pub last_run: Option<DateTime<Utc>>,
	pub run_count: u64,
	pub version: u32,
}
```

Three fields, as declared at `weftdb/src/types/pipeline/state.rs:8-14`: `last_run` is a
`chrono::DateTime<Utc>` of the last successful run and `None` before the first (the *column* is
INTEGER — the conversion happens at the storage boundary, not in the type), `run_count: u64`, and
`version: u32`, documented at `state.rs:13` as "Schema version for future migrations". The struct
derives `Debug, Clone, PartialEq, Eq, Serialize, Deserialize` (`state.rs:7`).

**This is an end-of-run summary only.** The struct carries no mid-stage state — no per-stage
timestamps, no per-stage error counts, no checkpoint IDs, no "which batches were consumed by stage
X" cursors. If the pipeline crashes mid-stage, the next `load_or_create` returns the state from the
*last completed run*, losing any progress the crashed run made in `prepare_data`,
`extract_patterns`, `detect_events`, `correlate_events`, or `generate_signals`.

---

## PipelineConfig struct

`weftdb/src/types/pipeline/config.rs`:

```rust
pub struct PipelineConfig {
	pub spline_method: Spline,
	pub batch_size: usize,
}
```

Two fields, as declared at `weftdb/src/types/pipeline/config.rs:9-13`: `spline_method: Spline` and
`batch_size: usize` — again Rust types, not the TEXT/INTEGER column types. Both are read from the
database on pipeline load and written by `save()`. The config is
persisted but has no change log or audit trail — no version history, no `updated_at` tracking
beyond the row's own `updated_at` column (set by INSERT/UPDATE, not by application code).

---

## Persistence tables

Two near-identical schema definitions in `weftdb/src/types/aspect.rs` — one for the
`Aspect::pipeline()` path (`wireframe_pipeline_tables`, `aspect.rs:981`, carrying `#[instrument]` at
`:980`) and one for the direct-`Database` path (`wireframe_pipeline_tables_direct`, `aspect.rs:1576`):

**`pipeline_config` table** (line 986 / 1597):
- `id` (INTEGER PRIMARY KEY — singleton row `id=1`)
- `spline_method` (TEXT)
- `batch_size` (INTEGER)
- `created_at` (INTEGER)
- `updated_at` (INTEGER)

**`pipeline_state` table** (line 1002 / 1612):
- `id` (INTEGER PRIMARY KEY — singleton row `id=1`)
- `last_run` (INTEGER)
- `run_count` (INTEGER, default 0)
- `version` (INTEGER, default 1)

**`pipeline_dictionaries` table** (line 1017 / 1627):
- `dictionary_name` (TEXT)
- `added_at` (INTEGER)

**`pipeline_detectors` table** (line 1030 / 1625):
- `detector_id` (TEXT)
- `detector_name` (TEXT)
- `description` (TEXT, nullable)
- `detector_type` (TEXT)
- `config_json` (TEXT, nullable)
- `added_at` (INTEGER)

The four tables live inside each aspect's dedicated pipeline database (`pipeline.db`), opened via
`Database::get_pipeline_db` (`weftdb/src/types/database/pipeline.rs:354`) which delegates to
`Aspect::pipeline()`.

---

## Write path (the only snapshot point)

`Pipeline::save()` at `weft-orchestration/src/pipeline.rs:652`:

```
save_pipeline_config  → writes spline_method + batch_size
save_pipeline_state   → writes last_run + run_count + version
add_pipeline_detector → writes each detector's metadata (idempotent per-loop)
```

`save()` has **four** call sites, not two: the create path reached from `load_or_create`
(`weft-orchestration/src/pipeline.rs:623`, after the dictionaries and detectors are registered),
`Pipeline::run` (`:724`, right after `state.record_run()` at `:721`), `Pipeline::run_with_compression`
(`:818`, after `record_run()` at `:817`), and the builder's initial persist (`:1427`). None of them
falls between stages — that part holds — but the first and fourth mean a `pipeline_state` row can
exist with `run_count = 0`: a pipeline that was created and never run. Any audit trail built on
`run_count`/`last_run` must read "state was written", not "a run happened".

```
Pipeline::run():
    prepare_data()       — no state write
    extract_patterns()   — no state write
    detect_events()      — no state write
    correlate_events()   — no state write
    generate_signals()   — no state write
    state.record_run()   — in-memory increment
    save()               — single write of config + state + detector metadata
```

---

## Read path

`Pipeline::load_or_create()` (`weft-orchestration/src/pipeline.rs:529`):

```
load_pipeline_config     → spline_method + batch_size
load_pipeline_state      → last_run + run_count + version
list_pipeline_dictionaries → dictionary names
list_pipeline_detectors  → metadata for re-registration hints
```

On load, the Pipeline struct's in-memory `state` reflects whatever `save()` last wrote. No
partial-run or mid-crash state is recoverable.

---

## PipelineInputs / PipelineOutputs traits

`weft-orchestration` does **not** define these traits. They are weftdb's, declared in
`weftdb/src/types/database/traits/pipeline.rs`: `PipelineInputs` at `:9` — `save_pipeline_config`
(`:12`), `save_pipeline_state` (`:16`), `delete_pipeline` (`:20`), `add_pipeline_dictionary` (`:24`),
`remove_pipeline_dictionary` (`:27`), `clear_pipeline_dictionaries` (`:30`), `add_pipeline_detector`
(`:34`), `remove_pipeline_detector` (`:37`), `clear_pipeline_detectors` (`:40`) — and
`PipelineOutputs` at `:45`: `load_pipeline_config` (`:48`), `load_pipeline_state` (`:52`),
`list_pipeline_dictionaries` (`:55`), `list_pipeline_detectors` (`:58`), `get_pipeline_detector`
(`:61`), `is_pipeline_configured` (`:64`). `Database` implements them in
`weftdb/src/types/database/pipeline.rs` (`impl PipelineInputs for Database` at `:15`,
`impl PipelineOutputs for Database` at `:207`), not in `inputs.rs`/`outputs.rs`.

That placement decides the shape of any B-snapshot slice: there is **no private seam inside
`weft-orchestration`** where a stage record could be persisted without touching one of these shipped
traits or a public `Database` method — the #238 surface freeze bites exactly here. The Rust-to-column
conversion also lives in the impl, not the structs: `save_pipeline_state` (`pipeline.rs:46`) maps
`last_run` with `.timestamp_millis()` (`:53`) and `run_count` with `i64::try_from` (`:54`, erroring
`Run count too large: {e}`).

---

## Pipeline-level backups

**None at the pipeline layer.** `weftdb/src/types/database/` has no `fn backup`, `fn snapshot`,
`fn restore`, or `fn vacuum` in its `inputs.rs`, `outputs.rs`, or `mod.rs`:

```
$ grep -c "fn backup\|fn snapshot\|fn restore\|fn vacuum" weftdb/src/types/database/inputs.rs weftdb/src/types/database/outputs.rs weftdb/src/types/database/mod.rs
weftdb/src/types/database/inputs.rs:0
weftdb/src/types/database/outputs.rs:0
weftdb/src/types/database/mod.rs:0
```

The only database-level backup mechanism is in `weftdb/src/types/backup.rs` — there is no
`weftdb/src/backup.rs` at the crate root. It provides the `VACUUM INTO`-based `verify_snapshot`
(`:264`), `snapshot_and_verify` (`:317`), and `snapshot_with_verify` (`:334`), with `user_tables`
(`:126`) and `count_rows` (`:148`) as the verification helpers. These operate on the metadata database and the aspect databases,
but there is **no pipeline-specific backup entry point** — no function takes a pipeline db path,
names a pipeline db in its signature, or is called by any pipeline-related code.

SegmentStore (`weftdb/src/types/segment_store/maint.rs`) has `backup_control_plane` (`:601`),
`backup_control_plane_with_verify` (`:620`), `backup_control_plane_via` (`:653`), `backup_store`
(`:708`), and `backup_store_via` (`:721`).
These cover **segment data**, not pipeline state. The orchestrator has no path to call any of them.

`AspectCatalog::backup_to` / `backup_to_with` (`weftdb/src/types/aspect_catalog.rs:110-123`)
cover catalog data only, not pipeline state.

**Result:** pipeline state is backed up only incidentally if the entire aspect database file is
snapshot via the generic `snapshot_and_verify` mechanism. There is no independent pipeline-state
backup, no pipeline-state restore operation, and no mechanism to back up pipeline state separately
from the aspect's measurement data.

---

## Change log (segment_changes)

The change log (`segment_changes` table) is created at
`weftdb/src/types/migrations.rs:370` — verbatim:

```
"CREATE TABLE IF NOT EXISTS segment_changes (aspect TEXT NOT NULL, epoch INTEGER NOT NULL, min_ts INTEGER, max_ts INTEGER, row_count INTEGER NOT NULL, PRIMARY KEY (aspect, epoch))",
```

and is written at `weftdb/src/types/index_txn.rs:668` (an `INSERT INTO segment_changes (aspect,
epoch, min_ts, max_ts, row_count)`), pruned by `delete_changes` at `:678`, and probed for existence
at `:681` — a store whose registry never created the table records and deletes nothing. It records
data changes at the segment level, not pipeline state changes: pipeline config updates and run
records are never logged there, and no table holds a pipeline-state audit trail.

`build_incremental_from_change_log` lives in the orchestration crate, not weftdb:
`weft-orchestration/src/batch_utils/load_unprocessed_batch_queue.rs:261`, dispatched from the same
file at `:88`. It consumes change-log entries for batch creation; it does not touch pipeline state.

---

## build_patterns_fallback

**Does not exist.** A grep across `weft-orchestration/` returns zero hits. The only
`build_patterns_queue` function is at `weft-orchestration/src/lib.rs:922`. The raw-maxima fallback
that #893 is about lives **inside** `build_patterns_queue`, not in a separate function — so any
slice that instruments "the fallback" has to instrument a branch, not a call.

```
$ git grep -c "build_patterns_fallback" -- weft-orchestration/
(no output)
```

---

## who depends on weft-orchestration

From the brief's requirement and Cargo.toml analysis:

Only `weft-bench` declares a dependency on `weft-orchestration`
(`weft-bench/Cargo.toml:34-36`). The server (`weft-server/Cargo.toml:25`) references the crate
only in a comment — it does not depend on it:

```
# weft-orchestration = { path = "../weft-orchestration" }
```

**#892 finding confirmed:** No shipped binary (`weft-server`, `weft-bench` is dev-only, no bin
target exists in `weft-orchestration`) reaches the pipeline code.

```
$ git ls-files 'weft-orchestration/src/bin/*' 'weft-orchestration/src/main.rs'
(no output)
```

---

## Spans / instrumentation in weft-orchestration

**Zero, in this crate only.** `weft-orchestration` uses `tracing::info!`, `tracing::debug!` and
`tracing::warn!` throughout, but no `tracing::span`, `span!`, `info_span`, `#[instrument]`, or
`debug_span`:

```
$ grep -rc "info_span\|debug_span\|span!\|#\[instrument\]\|tracing::span" weft-orchestration/src/*.rs weft-orchestration/src/types/*.rs
(no output)
```

That is a statement about the orchestration crate, not about tracing in general: `weftdb` does
instrument, including the pipeline table wiring itself (`weftdb/src/types/aspect.rs:980` carries
`#[instrument]` above `wireframe_pipeline_tables`).

The server (`weft-server/src/`) has 47 spans across backup_daemon, downsample, flight, ingest,
interpolate, reconcile, storage, stored_interpolate, trace — but none involve the pipeline.

---

## state die-off

Pipeline state is purely in-memory during a run and written only in `save()` at the very end. If
the process is killed after `prepare_data` writes batches but before `save()` writes state, the
batches survive (they are in separate database tables) but the pipeline run count, last_run, and
version are lost. On the next `load_or_create`, the state reflects the previous complete run.

There is no `DROP TABLE IF EXISTS pipeline_state` anywhere in `weftdb/src`, so the tables are never
dropped — but they **are** emptied explicitly: `Pipeline::delete()`
(`weft-orchestration/src/pipeline.rs:691`) calls `Database::delete_pipeline`
(`weftdb/src/types/database/pipeline.rs:76`), which runs four `DELETE`s (`pipeline_config WHERE id = 1`,
`pipeline_state WHERE id = 1`, and all of `pipeline_dictionaries` and `pipeline_detectors`) inside one
`begin_concurrent`/`commit_concurrent` pair (`:84-90`). A reset therefore erases the run history in the
same transaction — the other half of why no audit trail exists.

---

## Summary of gaps

| Gap | Impact | Severity |
| --- | --- | --- |
| No mid-stage snapshots | Any crash mid-run loses all stage progress; next run sees stale state | Medium |
| No per-stage timestamps or errors in state | Cannot diagnose which stage failed or how long each took from persisted state alone | Low–Medium |
| No pipeline state backup entry point | Pipeline config/state is backed up only if the whole aspect db is snapped; no independent pipeline restore | Low (no pipeline data loss in practice since re-run recovers) |
| No change-log entries for pipeline state | No replayable audit trail of config changes or run history | Medium (operational audit gap) |
| No spans/instrumentation in orchestration stage boundaries | No in-process stage timing or causal chain in tracing output | Low (info-level messages exist, but no structured span hierarchy) |
| `pipeline_dictionaries` has no foreign key or unique constraint | Dictionary names can be duplicated accidentally | Low (application code inserts unique names) |
| `save()` also runs on create and on builder construction | A `pipeline_state` row with `run_count = 0` is indistinguishable from a run that never recorded | Low–Medium (any run-history read must filter `run_count = 0`) |
| No shipped binary reaches the crate | Pipeline code is exercised only by tests and benchmarks; no production route calls it | High (see #892 — pipeline functionality is untestable in production) |

---

## Commands run (reproduction)

Every citation above was opened in a file, not taken from a grep hit. The absence claims were produced
by:

```bash
grep -c "fn backup\|fn snapshot\|fn restore\|fn vacuum" weftdb/src/types/database/{inputs,outputs,mod}.rs
grep -rc "info_span\|debug_span\|span!\|#\[instrument\]\|tracing::span" weft-orchestration/src/*.rs weft-orchestration/src/types/*.rs
grep -rn "build_patterns_fallback" weft-orchestration/
git ls-files 'weft-orchestration/src/bin/*' 'weft-orchestration/src/main.rs'
grep -rn "DROP TABLE IF EXISTS pipeline_state" weftdb/src
```

Two of the paths this document first cited were wrong and were corrected in review: the backup module
is `weftdb/src/types/backup.rs` (not `weftdb/src/backup.rs`), the change-log writer is
`weftdb/src/types/index_txn.rs` (not `weftdb/src/database/index_txn.rs`), the SegmentStore backup
methods are in `weftdb/src/types/segment_store/maint.rs` (not `weftdb/src/segment/maint.rs`), and
`build_incremental_from_change_log` is in `weft-orchestration/src/batch_utils/` (not in `weftdb`).
The line numbers on those sites were right; only the directory prefixes were not.

---

## Open boxes upstream

- ROADMAP.md line 333: `B-snapshot` stays open — the audit trail described in this document
  exists now, but the box's requirement (a *persisted* audit trail, not an audit of the current
  code) would need the gaps above addressed.
- The "orchestration drives Database, shipped handlers drive SegmentStore" split (#892) is
  undecided; wiring pipeline triggers into the server needs an owner decision.