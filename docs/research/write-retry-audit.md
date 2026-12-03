# Audit: Write retry, size-tiered selector & interpolation window extension

**Date:** 2026-12-02, citations re-verified 2026-12-02. Re-verified again 2026-12-02 against origin/main `636ce2a8` during the re-merge (no cited file changed since the branch base `4ba9bae`; the B-resilience line sits at ROADMAP.md:214 in the merged tree). **Branch:** `loop/bres-audit` at commit `3932230` (origin/main). Every cited line was read from `git show origin/main:<path>` and confirmed to match the original audit (the intervening commit #981 only touched `weft-bench/src/main.rs` and documentation files outside our citation set).
**Scope:** ROADMAP.md:214 `B-resilience` — three clauses: write retry, size-tiered write selector, interpolation window extension. This audit covers all crates (`weftdb`, `weft-orchestration`, `weft-server`, SDKs).

---

## Method

### Grep across all crates

```
$ git -C /mnt/deepmem/wt/bresaudit grep -n -i "backoff\|retry\|attempts\|retriable\|MAX_RETRIES\|max_attempts" origin/main -- 'weftdb/src'
```
279 matching lines across 26 files under `weftdb/src` — see the site table below. The match count is a grep-line count, not a site count: most matches are the word `retry` inside the same few retry loops and their log messages, so the table lists the distinct sites rather than every match.

```
$ git -C /mnt/deepmem/wt/bresaudit grep -n -i "backoff\|retry\|attempts\|retriable\|MAX_RETRIES\|max_attempts" origin/main -- 'weft-orchestration/src'
```
**(empty)** — zero retry/backoff sites exist in `weft-orchestration/src`.

```
$ git -C /mnt/deepmem/wt/bresaudit grep -n -i "backoff\|retry\|attempts" origin/main -- 'weft-server/src'
```
84 matching lines, all HTTP-level: `Retry-After` headers from `ApiError`, admission-control overloads, decode-breaker retries. No write-side client retry loop lives in `weft-server/src` — the server delegates to the library's ingest path which terminates in `weftdb`.

```
$ git -C /mnt/deepmem/wt/bresaudit grep -n -i "backoff\|retry\|attempts" origin/main -- '*.py'
```
14 matching lines across 3 files — `clients/python/weftdb/client.py`, `clients/python/weftdb/errors.py`, `clients/python/tests/test_client.py`. An earlier version of this line claimed "1 hit" and excluded `:!sdk/typescript* :!sdk/python*`; both exclusion paths match nothing in this repository (there is no top-level `sdk/` — the SDKs live under `clients/`), so the grep's real output is what is quoted here.

Substantive claim, unchanged and verified at `clients/python/weftdb/client.py:153-154`: the Python client retries read overloads with a `Retry-After` and explicitly **does not** retry writes.

---

## Site table: retry/backoff sites in weftdb (pager, queue, index, and MVCC layers) plus weft-server HTTP-level Retry-After sites

| # | File | Line(s) | Enclosing function | What triggers a retry | Max attempts | Backoff shape | Jitter | Total budget | Bounded? | Error classes not retried |
|---|------|---------|--------------------|----------------------|-------------|---------------|--------|-------------|----------|--------------------------|
| 1 | `weftdb/src/types/database/connection.rs` | 70-89 | `begin_concurrent` | Turso transient error on `BEGIN CONCURRENT` | 100 | Exponential (10ms × 2^attempt, capped at 500ms) | Yes, `0..base/2` | ~30 seconds (comment) | Yes | Non-transient Turso errors |
| 2 | `weftdb/src/types/database/connection.rs` | 151-166 | `begin_immediate` | Turso transient error on `BEGIN IMMEDIATE` | 100 | Exponential (10ms × 2^attempt, capped at 500ms) | Yes, `0..base/2` | ~30 seconds | Yes | Non-transient Turso errors |
| 3 | `weftdb/src/types/database/inputs.rs` | 127-143 | `retry_queue_write` | MVCC write-write conflict, `BusySnapshot`, stale snapshot (transient MVCC error) | 10 (`QUEUE_WRITE_ATTEMPTS`) | Doubling 20ms → 500ms (`queue_write_backoff`) | Yes, `0..=base/2` | ~3 seconds (comment at `:17`) | Yes | Non-transient errors, persistent schema errors |
| 4 | `weftdb/src/types/database/inputs.rs` | 3144-3158 | `retry_once_if_transient` | Transient MVCC error (write-write conflict or stale snapshot) on dictionary registration | 2 (once + one retry) | Single fixed random delay, `fastrand::u64(RETRY_DELAY_MS)` | Yes, random within the range | 10–50ms | Yes | Non-transient errors |
| 5 | `weftdb/src/types/database/outputs.rs` | 18, 579-601, 604-630 | constants + `fetch_measurements_for_range`, `fetch_measurements_for_chunk` | MVCC errors during concurrent compression | 3 (`MAX_MVCC_RETRIES`) | Exponential, base 50ms (`MVCC_RETRY_BASE_DELAY_MS`) | Not explicit | ~350ms (1 + 2 + 4 × 50ms) | Yes | Non-transient errors |
| 6 | `weftdb/src/types/index_txn.rs` | 479-498 (`run_while` retry loop), 799-802 (`backoff`), 81 (`MAX_RETRIES`), 18-20 (module doc) | `run_while`, `backoff` | MVCC conflict (`Busy`, `BusySnapshot`, write-write conflict) before COMMIT, only while `may_retry()` holds | 5 (`MAX_RETRIES`, `:81`) | Doubling 20ms → 320ms (`10_u64 << retry.min(5)`) | Yes, `0..=base/2` | sub-second | Yes | `Conflict` (precondition failed), `Definite`, `Ambiguous` (COMMIT error) |
| 7 | `weftdb/src/types/error.rs` | 49 | `Error::TransientMvccError` variant | Marker variant tagged by the retry loop; errors without this tag never retry | — | — | — | — | — | All non-`TransientMvccError` variants |
| 8 | `weftdb/src/types/aspect.rs` | 451 | `get_subject_name` | Read-only query — simple retry/backoff (no explicit transaction) | 1 (fall-through only) | None (no explicit retry loop visible; the comment describes a retry pattern on the query response) | — | — | N/A | Any error that the query returns permanently |
| 9 | `weftdb/src/types/database/inputs.rs` | 2829-2844 | `enqueue_retrying` | MVCC write-write conflict with another write to the same queue entries | 10 (`QUEUE_WRITE_ATTEMPTS` via `retry_queue_write`) | Doubling 20ms → 500ms | Yes | ~3 seconds | Yes | Non-transient |
| 10 | `weftdb/src/types/database/inputs.rs` | 3481–3510 | `delete_all_queue_entries` | MVCC write-write conflict during queue pruning | 10 (`QUEUE_WRITE_ATTEMPTS`) | Doubling 20ms → 500ms (`queue_write_backoff`) | Yes, random within range | ~3 seconds per chunk | Yes | Non-transient errors |
| 11 | `weftdb/src/types/backup.rs` | 849 (doc comment only) | `restore` | Doc comment: `clear the root before retrying` after a partial restore | — | — | — | — | — | — |
| 12 | `weft-server/src` (various) | — | HTTP handlers | `503 overloaded`, `409 busy`, decode breaker, admission control | 1 (returns error to client) | None (client receives `Retry-After` header) | — | Per `Retry-After` value (operator-set or computed) | Yes | Semantic errors (not overload/busy) |
| 13 | `weftdb/src/types/database/mod.rs` | 906-935 (`wait_for_database_release`; `MAX_ATTEMPTS` at `:907`, `DELAY_MS` at `:908`, loop at `:913`) | `wait_for_database_release` | `metadata.db` still held by another process after close | 50 (`MAX_ATTEMPTS`, comment: "5 seconds total") | Fixed 100ms (`DELAY_MS`) | No | ~5 seconds, then a `warn!` and the close proceeds | Yes | Errors that are not "still held" |
| 14 | `weftdb/src/types/database/mod.rs` | 938-960 | `connect_with_retry` | `turso_db.connect()` fails with an I/O error / "unexpected end of file" (file locked by another application) or any other connect error | Caller-supplied (`attempts`/`max_attempts` parameters) | Fixed: 2s for the lock-shaped errors, 200ms otherwise | No | Caller's attempt count × the fixed delay | Yes | Permanent connect failure after `max_attempts` → `Error::DatabaseError` |
| 15 | `weftdb/src/types/reaper.rs` | 398-401 (`sweep_frames` deferral arm), 444-446 (`retry_later`) | `sweep_frames` / `retry_later` | Frame unlink hits a busy file or a Windows sharing/lock violation | Unbounded — the frame is pushed to `swept.deferred` and reaped on the next sweep pass | None (next sweep tick) | No | Unbounded across passes; the journal row keeps it re-discoverable | Yes (bounded per pass) | Errors outside `retry_later`'s busy/lock rules → `swept.failed`, journal row stays |

### Sites in detail

**Site 1** (`begin_concurrent`, `connection.rs:70-89`): The pager transaction retry loop. Transient errors on `BEGIN CONCURRENT` retry up to 100 times with exponential backoff (10ms × 2^attempt capped at 500ms) plus jitter (`fastrand::u64(0..base/2)`). Comment states "~30 seconds total with backoff". Every 10th attempt is logged at debug level; final failure is an `error!` log and `anyhow` error.

**Site 2** (`begin_immediate`, `connection.rs:151-166`): Identical structure to site 1 but for `BEGIN IMMEDIATE` (DDL path). 100 attempts, same exponential backoff and jitter.

**Site 3** (`retry_queue_write`, `inputs.rs:127-143`): The queue-write transaction retry loop. Retries on transient MVCC errors only (`is_transient_mvcc_error`). `QUEUE_WRITE_ATTEMPTS=10`. Backoff per `queue_write_backoff(attempt)` which doubles from 20ms to 500ms with jitter. Total ~3 seconds per the module-level comment at `:17`.

**Site 4** (`retry_once_if_transient`, `inputs.rs:3144-3158`): Used for dictionary registration — retries exactly once after a random 10–50ms delay (`fastrand::u64(RETRY_DELAY_MS)`) on a transient MVCC error. The call sites are the dictionary-registration paths (`:3203`, `:3219`, `:3229`; a further call site at `:1579`). The earlier draft cited `inputs.rs:144-150`, which is `batch_bounds` — that citation was wrong and is corrected here.

**Site 6** (`index_txn.rs:479-498` + `:799-802`): `run_while` is the retry loop — it counts attempts, retries only when `error.kind == TxnErrorKind::Retryable` **and** the caller's `may_retry()` still holds, and gives up past `MAX_RETRIES` (5, `:81`). The backoff shape is a single hardcoded function, not caller-dependent: `backoff(retry)` at `:799-801` sleeps `10_u64 << retry.min(5)` plus `fastrand::u64(0..=base / 2)` — doubling from 20ms to at most 320ms with up to half again of jitter. The module doc (`:18-20`) classifies `Busy`, `BusySnapshot`, and write-write conflicts as retryable (nothing written). `Conflict` (precondition failed) is not retried — another writer got there first. `Ambiguous` (COMMIT error) means the transaction may be durable; the store write-poisons itself.

**Sites 13–14** (`mod.rs:906-935`, `mod.rs:938-960`): connection-lifecycle retries, declared on the `DatabaseStructure` trait (`weftdb/src/types/database/traits/database_structure.rs:76`, `:79`). `wait_for_database_release` waits up to 50 × 100ms for `metadata.db` to become deletable after a close, then warns and proceeds; `connect_with_retry` re-opens a connection on an I/O or truncated-file error (2s apart — the "locked by another application (like DB Browser)" case) or 200ms apart for other connect errors, with the attempt ceiling supplied by the caller. These are not write-path retries; they are listed because the audit's Method grep reaches them and the table should not silently omit them.

**Site 15** (`reaper.rs:398-401`, `:444-446`): deferred retry, not a retry loop. A frame whose unlink fails with a busy-file or Windows sharing-violation error is pushed to `swept.deferred` and reaped on a later sweep pass — the D-S8 amendment in the release plan says such a frame is not an error. Because it re-discovers the frame from the journal row, the retry is unbounded across passes but bounded within one pass; everything else goes to `swept.failed` with the journal row left in place.

**Site 5** (`outputs.rs:20`): Compression-time MVCC retries — `MAX_MVCC_RETRIES=3`, `MVCC_RETRY_BASE_DELAY_MS=50` for exponential backoff during concurrent compression.

**Site 6** (`index_txn.rs:18-20`): The `IndexTxn` module documentation classifies `Busy`, `BusySnapshot`, and write-write conflicts as retryable (nothing written). `Conflict` (precondition failed) is not retried — another writer got there first. `Ambiguous` (COMMIT error) means the transaction may be durable; the store write-poisons itself.

**Site 7** (`error.rs:49`): `TransientMvccError` is the explicit `#[error("Transient MVCC error (retryable): {0}")]` variant, the marker every retry loop checks for.

**Site 8** (`aspect.rs:451`): Comment "Read-only query with simple retry/backoff". The query itself has no explicit retry loop; the retry refers to the parent context which may re-issue the read on a fresh connection.

### Sites found beyond the initial six-site list

The original audit listed six sites. The comprehensive grep found the original six in `connection.rs`, `inputs.rs`, `error.rs`, and `aspect.rs`. Additional retry sites that were added to the table:
- **`inputs.rs:2829-2844`** (`enqueue_retrying`): wraps `retry_queue_write` for queue entry enqueues with `QUEUE_WRITE_ATTEMPTS=10`.
- **`inputs.rs:3481-3510`** (`delete_all_queue_entries`): pruning unread queues — per-chunk deletes retry on MVCC conflict up to `QUEUE_WRITE_ATTEMPTS` times.
- **`outputs.rs:579-601, 604-630`**: `fetch_measurements_for_range` and `fetch_measurements_for_chunk` both have explicit MVCC retry loops (MAX_MVCC_RETRIES=3, exponential backoff from 50ms), not just the constant definitions at line 18. The table was updated to cite the actual retry loops.
- **`weftdb/src/types/backup.rs:849`**: doc comment about retrying after final fsync of `root`. Included for completeness (doc only, not a code retry).

### No retry in `weft-orchestration/src`

The grep for `backoff\|retry\|attempts\|retriable\|MAX_RETRIES\|max_attempts` returned zero results in `weft-orchestration/src`. Orchestration tasks do not retry writes; they submit them to the store (which has the retry loops above) and handle failures by reporting them upward.

---

## Verdict

### 1. Write retry — **implemented** (at the pager/queue-write layer, not at the HTTP client level)

Write retry exists at every layer of the write path inside `weftdb`:

| Layer | Retry present? | Where | Details |
|-------|---------------|-------|---------|
| Pager transaction (`BEGIN CONCURRENT`, `BEGIN IMMEDIATE`) | Yes | `connection.rs:70-89`, `:151-166` | 100 attempts, exponential backoff with jitter, ~30s budget |
| Queue write transaction | Yes | `inputs.rs:127-143` | `retry_queue_write` — 10 attempts, MVCC-conflict-only, ~3s budget |
| Dictionary registration | Yes | `inputs.rs:3144-3158` | `retry_once_if_transient` — 1 retry, 10–50ms random delay |
| Index transaction (segment index) | Yes | `index_txn.rs:479-498`, `:799-802` | `run_while` + `backoff` — up to `MAX_RETRIES` = 5, doubling 20ms → 320ms with jitter |
| Close: file release / connect | Yes | `mod.rs:906-935`, `mod.rs:938-960` | 50 × 100ms wait for `metadata.db`; caller-capped connect retries at 2s / 200ms |
| Frame reaping | Yes (deferred) | `reaper.rs:398-401` | Busy/locked frames are deferred to the next sweep pass rather than failed |
| HTTP ingest (client-side retry) | **No** | `weft-server/src/ingest.rs` | Server returns `Retry-After`; client is expected to replay with idempotency key |
| Orchestration task retry | **No** | `weft-orchestration/src` | Zero retry/backoff sites |

The Python SDK explicitly documents that writes are never retried by the client (`client.py:153-154`). Every other write-side retry lives inside `weftdb`'s own pager, queue, and index transaction layers. The roadmap's "write retry" clause is **satisfied** at the library/database layer.

### 2. Size-tiered write selector — **absent**

No mechanism selects a different write path, encoding, frame target, or concurrency limit based on batch size, segment size, or series cardinality.

| Check point | Evidence |
|------------|----------|
| Four HTTP ingest routes | Each calls its own inner handler (ingest.rs:888, 1087, 1263, 1365); all four build the same `IngestTarget`; no tier exists |
| `SegmentStore::ingest` | Single entry point at `weftdb/src/types/segment_store/seal.rs:658`; no size-tier dispatch |
| Frame target | `MAX_ENCODED_FRAME_BYTES = 128 MiB` (`weftdb/src/types/ingest.rs:53`), no per-tier override |
| Chunking | `chunk_ingest_rows` (`segment_store.rs:1200`) splits by timestamp boundaries when encoded > frame target, not by batch size or series count |
| Compaction | `reconcile_overlaps`, `squash_aspect_to_target_rows` — no per-size strategy |
| Server-level ceilings | `IngestConfig.body_bytes`, `inflight_bytes`, `rows`, `decoded_bytes`, `body_timeout_secs` — same limits for every batch; no small-batch fast path |
| Env overrides | None of the `WEFT_SEGMENT_*` or `WEFT_INGEST_*` env vars selects a size class |
| Public-surface note | Issue #238 freezes any new public API item. A size-tiered selector that adds **store-global** fields to `SegmentStoreOptions` (a `#[non_exhaustive]` struct that already carries `max_maintenance_output_bytes` at `weftdb/src/types/segment_store.rs:490` and `max_maintenance_segment_bytes` at `:500`) would be additive under the freeze. A **per-write** hint is not: `IngestBatch` (`weftdb/src/types/ingest.rs:94`) is not `#[non_exhaustive]`, unlike `IngestPhase` (`:64`) and `IngestReceipt` (`:197`), and a new `SegmentStore` method or `WriteTier` enum is a new public item. The `IngestConfig` row above is a `weft-server` type (`weft-server/src/ingest.rs:144`, `DEFAULT_MAX_INGEST_BYTES` 256 MiB at `:122`) that `weftdb` cannot see. |

**Verdict: genuinely missing.** The roadmap line cannot be ticked for this clause.

### 3. Interpolation window extension — **partially bounded (two caps), but no adaptive extension**

| Property | Current state |
|----------|--------------|
| Output grid cap | `WEFT_MAX_INTERPOLATE_POINTS` (default 10,000,000), checked **before** the read at `stored_interpolate.rs:178-190` via `interpolator.run_f64(&[], &[], from, to)` — `422 result_too_large` with `limit` |
| Knot cap | `MAX_KNOTS = 4 << 20` (~4M), checked inside `stored_window_capped` at `interpolate_range.rs:243-246` — `422 result_too_large` with `limit` |
| Margin validation | None — no bounds check on the `margin` field at `stored_interpolate.rs:174`. Neither `SegmentStoreOptions` nor `ReadLimits` carry an interpolation-specific knot bound |
| Margin already widens the read | `weftdb/src/types/interpolate_range.rs:239` reads `[start - margin, end + margin]`, so `TooManyRows`/`NoSample` (`:241-248`) are reported over the widened window, and a request whose data lies outside it yields `PointKind::Extrapolated` rather than no signal — the existing test `the_margin_turns_an_edge_extrapolation_into_an_interpolation` (`weftdb/src/types/interpolate_range.rs:393`) pins both halves |
| Adaptive/density-based extension | Absent — no mechanism widens the margin when stored density is low |
| Retry on `TooManyRows` or `NoSample` | Absent — `StoredWindowError` variants at `interpolate_range.rs:190-214` have no retry trigger |
| Public-surface note | `SegmentStore::interpolate_range` and `interpolate_range_f64` are `pub` methods, frozen under issue #238 |

The current behaviour: **no density-adaptive extension, and the read is bounded by two caps that fire after the rows are fetched**:

1. The output grid is sized and capped by `InterpolateConfig::max_output_points` (`WEFT_MAX_INTERPOLATE_POINTS`, default 10M) — checked **before** any stored rows are read at `stored_interpolate.rs:178-190`. This prevents allocating an oversized output.
2. The stored knot count is capped by `MAX_KNOTS` (4M) — checked **during** the read inside `stored_window_capped` at `interpolate_range.rs:243-246`. This prevents allocating an oversized knot buffer.

The residual exposure: the database scan that fetches the rows for the window happens *before* the `TooManyRows` check. If the window covers many sparse pages, the I/O cost is paid before the refusal. A true "extension" mechanism would adapt the margin to match the available density, avoiding both the scan cost and the error.

**Verdict: the two caps exist (output before read, knots during read), but no adaptive extension. Not tickable for the "extension" clause.**

---

## Follow-up issues

| Issue | Title | Labels |
|-------|-------|--------|
| [#984](https://github.com/basic-automation/weftdb/issues/984) | Size-tiered write selector | `enhancement`, `roadmap` |
| [#985](https://github.com/basic-automation/weftdb/issues/985) | Interpolation window extension (density-adaptive margin) | `enhancement`, `roadmap` |

**Freeze note, corrected 2026-12-02.** The draft closing claim here — that neither issue touches the public API surface in a breaking way — was too broad, and it is the reason both issues are now parked under Needs human rather than sliced (see the 2026-12-02 entry "#984 and #985 parked under Needs human" in `DECISIONS.md`). A store-global ceiling on `#[non_exhaustive] SegmentStoreOptions` is additive and freeze-compatible, but it is not the per-write selector #984 names; and #985's nearest-outside-knot-plus-recorded-distance needs a response field in a published `weftd-protocol` shape, which the compat gate rejects while #238 holds.