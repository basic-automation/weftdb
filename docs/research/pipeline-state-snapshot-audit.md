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
    pub last_run:  Option<i64>,
    pub run_count: i64,
    pub version:   i64,
}
```

Three fields: `last_run` (epoch millis of the most recent run, `None` before first run), `run_count`
(tick count), `version` (schema version, default 1). The struct derives `Serialize`/`Deserialize`
via serde.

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
    pub spline_method: String,
    pub batch_size:    i64,
}
```

Two fields, both read from the database on pipeline load and written by `save()`. The config is
persisted but has no change log or audit trail — no version history, no `updated_at` tracking
beyond the row's own `updated_at` column (set by INSERT/UPDATE, not by application code).

---

## Persistence tables

Two identical schema definitions in `weftdb/src/types/aspect.rs` — one for the `Aspect::pipeline()`
path (`wireframe_pipeline_tables`, line 980) and one for the direct-Database path
(`wireframe_pipeline_tables_direct`, line 1581):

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

**`pipeline_detectors` table** (line 1030 / 1640):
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

`save()` is called **only** at the end of `Pipeline::run()` (line 734) and
`Pipeline::run_with_compression()` (line 802). It is never called mid-stage.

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

`Pipeline::load_or_create()` (`weft-orchestration/src/pipeline.rs:439+`):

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

`weft-orchestration/src/pipeline.rs`:

- `PipelineInputs` (line 16+): `save_pipeline_config`, `save_pipeline_state`, `delete_pipeline`,
  `add_pipeline_dictionary`, `remove_pipeline_dictionary`, `add_pipeline_detector`,
  `remove_pipeline_detector`, `clear_pipeline_detectors`.
- `PipelineOutputs` (line 207+): `load_pipeline_config`, `load_pipeline_state`,
  `list_pipeline_dictionaries`, `list_pipeline_detectors`.

`Database` implements both traits through `weftdb/src/types/database/inputs.rs` and
`weftdb/src/types/database/outputs.rs`.

---

## Pipeline-level backups

**None.** The Database layer (`weftdb/src/types/database/`) has zero `fn backup`, `fn snapshot`,
`fn restore`, or `fn vacuum` functions in `inputs.rs`, `outputs.rs`, or `mod.rs`:

```
$ git grep -c "fn backup\|fn snapshot\|fn restore\|fn vacuum" -- weftdb/src/types/database/
inputs.rs:   0
outputs.rs:  0
mod.rs:      0
```

The only database-level backup mechanism is in `weftdb/src/backup.rs`, which provides
`VACUUM INTO`-based `snapshot_and_verify` (line 317), `verify_snapshot` (line 264), and
`snapshot_with_verify` (line 343). These operate on the metadata database and the aspect databases,
but there is **no pipeline-specific backup entry point** — no function takes a pipeline db path,
names a pipeline db in its signature, or is called by any pipeline-related code.

SegmentStore (`weftdb/src/segment/maint.rs:601+`) has `backup_control_plane`,
`backup_control_plane_with_verify`, `backup_control_plane_via`, `backup_store`, `backup_store_via`.
These cover **segment data**, not pipeline state. The orchestrator has no path to call any of them.

`AspectCatalog::backup_to` / `backup_to_with` (`weftdb/src/types/aspect_catalog.rs:110-123`)
cover catalog data only, not pipeline state.

**Result:** pipeline state is backed up only incidentally if the entire aspect database file is
snapshot via the generic `snapshot_and_verify` mechanism. There is no independent pipeline-state
backup, no pipeline-state restore operation, and no mechanism to back up pipeline state separately
from the aspect's measurement data.

---

## Change log (segment_changes)

The change log (`segment_changes` table, created in `weftdb/src/types/migrations.rs:370`,
written in `weftdb/src/database/index_txn.rs:668`) records data changes at the segment level,
not pipeline state changes. Pipeline state changes (config updates, run records) are never logged
to the change log. There is no pipeline-state audit log in any table.

`build_incremental_from_change_log` (`weftdb/src/types/batches/load_unprocessed_batch_queue.rs:261`)
consumes change log entries for batch creation; it does not touch pipeline state.

---

## build_patterns_fallback

**Does not exist.** A grep across `weft-orchestration/` returns zero hits. The only
`build_patterns_queue` function is at `weft-orchestration/src/lib.rs:922`. The fallback path
mentioned in the per-point-analysis audit (#892) references `build_patterns_queue`'s own fallback
code, not a separate function.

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

**Zero.** The crate uses `tracing::info!`, `tracing::debug!`, `tracing::warn!` throughout, but
no `tracing::span`, `span!`, `info_span`, `#[instrument]`, or `debug_span`:

```
$ git grep -c "tracing::span\(\)\|span!\|info_span\|#\[instrument\]\|debug_span" weft-orchestration/src/
(no output)
```

The server (`weft-server/src/`) has 47 spans across backup_daemon, downsample, flight, ingest,
interpolate, reconcile, storage, stored_interpolate, trace — but none involve the pipeline.

---

## state die-off

Pipeline state is purely in-memory during a run and written only in `save()` at the very end. If
the process is killed after `prepare_data` writes batches but before `save()` writes state, the
batches survive (they are in separate database tables) but the pipeline run count, last_run, and
version are lost. On the next `load_or_create`, the state reflects the previous complete run.

There is no `DROP TABLE IF EXISTS pipeline_state` anywhere, so state is never explicitly deleted or
reset by normal operation.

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
| No shipped binary reaches the crate | Pipeline code is exercised only by tests and benchmarks; no production route calls it | High (see #892 — pipeline functionality is untestable in production) |

---

## Open boxes upstream

- ROADMAP.md line 333: `B-snapshot` stays open — the audit trail described in this document
  exists now, but the box's requirement (a *persisted* audit trail, not an audit of the current
  code) would need the gaps above addressed.
- The "orchestration drives Database, shipped handlers drive SegmentStore" split (#892) is
  undecided; wiring pipeline triggers into the server needs an owner decision.