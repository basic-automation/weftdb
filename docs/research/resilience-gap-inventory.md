# Resilience-gap inventory — Phase 22 B

## Scope

This file audits the two never-audited sub-items of the Phase 22 B resilience roadmap line:

1. **Size-tiered write selector** — a write path that chooses a different encoding, frame target,
   or concurrency limit based on the batch size, segment size, or series cardinality.  
2. **Interpolation window extension** — any mechanism that widens the interpolation window beyond
   the caller-supplied margin when the stored density is low, to avoid a
   `StoredWindowError::TooManyRows` or `NoSample` error.

Write retry is already covered by `docs/research/client-poll-retry-register-audit.md` and
issue #361; this file does not re-audit it.

---

## 1  Size-tiered write selector

### 1.1  Claim

> The write path contains no size-tiered selection.

**Status: confirmed.** Every write batch passes through the same entry points, frame target,
and concurrency bounds regardless of batch size, segment size, or series cardinality.

### 1.2  Code paths audited

| Path | File | Line | Behaviour |
|------|------|------|-----------|
| HTTP write entry | `weft-server/src/ingest.rs:865, 1069, 1245, 1350` | The four routes (`ingest_points`, `ingest_csv`, `ingest_ilp`, `ingest_parquet`) do **not** share one core: each calls its own inner handler — `ingest_points_inner` (called :888, defined :933), `ingest_csv_inner` (:1087, :1100), `ingest_ilp_inner` (:1263, :1274), `ingest_parquet_inner` (:1365, :1376). All four build the same `IngestTarget { store, metrics, audit, aspect, headers, limits }`. |
| Client write methods | `weft-client/src/client.rs:580-614` | `write_points` → `POST /api/v1/storage/{aspect}/points`; `write_ilp` → same with ILP body; `write_csv` → `POST /api/v1/storage/{aspect}/csv`; `write_parquet` → `POST /api/v1/storage/{aspect}/parquet`. No tier parameter exists on any route. |
| Server-side limits | `weft-server/src/ingest.rs:144-150` (struct), :63-138 (env-var names and defaults) | `IngestConfig` — five private fields (`body_bytes`, `inflight_bytes`, `rows`, `decoded_bytes`, `body_timeout_secs`), read once at startup and carried on the router state. There is no type named `IngestLimits`. |
| Ingest core (points route only) | `weft-server/src/ingest.rs:933` | `ingest_points_inner` — validates schema, applies limits, calls `SegmentStore::ingest`. The csv/ilp/parquet inner handlers (:1100, :1274, :1376) decode their own body form before the same store call, so a change to limit enforcement has to be made in four places unless factored first. |
| SegmentStore ingest | `weftdb/src/types/segment_store/seal.rs:658` | `SegmentStore::ingest` — single entry point; validates groups, lengths, domain, fingerprint; calls `encode_ingest_chunk`. |
| Frame target | `weftdb/src/types/ingest.rs:53` | `MAX_ENCODED_FRAME_BYTES = 128 * 1024 * 1024` — a single `pub const u64`, no per-tier override. |
| Chunking | `weftdb/src/types/segment_store.rs:1200` | `chunk_ingest_rows` — splits by timestamp boundaries when encoded frame exceeds frame target. Not size-tiered; does not consult batch size or series count. |
| Merge/compaction | `weftdb/src/types/segment_store/maint.rs` | `reconcile_overlaps` (:1400), `reconcile_overlaps_with_policy` (:1440), `squash_aspect_to_target_rows` (:1932), `squash_all_to_target_rows` (:2028). None choose a different strategy per segment size tier. `segment_store.rs` itself holds only the tests that exercise them (:5176, :5272), not the definitions. |
| SegmentStoreOptions | `weftdb/src/types/segment_store.rs:418-508` | `max_series_per_aspect`, `max_downsample_buckets`, `max_point_batch`, `max_maintenance_output_bytes`, `max_maintenance_segment_bytes`. These are hard bounds that refuse work, not tier selectors. |

### 1.3  Existing per-batch ceilings

All five ceilings are fields of `IngestConfig` (`weft-server/src/ingest.rs:144-150`), built from the env-var names and default constants at `weft-server/src/ingest.rs:63-138`. Every batch is tested
against the same limits; there is no small-batch fast path or large-batch back-pressure lane.

What a selector would need is partly there already: the whole `IngestConfig` is handed to every
route inside `IngestTarget` (`limits` field, set at `weft-server/src/ingest.rs:888`, :1087, :1263,
:1365), so tier thresholds need no new plumbing. What is missing is a tier threshold, a strategy
enum, and a size measurement at the point where a strategy would be chosen — the decode and seal
calls sit **outside** `IngestTarget` construction, in each route's own inner handler.

| Ceiling | Default | Override env var | File:line |
|---------|---------|-----------------|-----------|
| Body byte ceiling | 256 MiB | `WEFT_MAX_INGEST_BYTES` | `weft-server/src/ingest.rs:73` (env var), :122 (`DEFAULT_MAX_INGEST_BYTES`) |
| Enqueued inflight bytes | 256 MiB | `WEFT_INGEST_MAX_INFLIGHT_BYTES` | `weft-server/src/ingest.rs:83` (env var); no separate default constant — `IngestConfig::default` reuses `DEFAULT_MAX_INGEST_BYTES` at :122, per the comment at :152-156 ("an in-flight budget of the same 256 MiB") |
| Row ceiling | 10 million | `WEFT_MAX_INGEST_ROWS` | `weft-server/src/ingest.rs:92` (env var), :130 (`DEFAULT_MAX_INGEST_ROWS`) |
| Decoded byte ceiling | 1 GiB | `WEFT_MAX_INGEST_DECODED_BYTES` | `weft-server/src/ingest.rs:100` (env var), :138 (`DEFAULT_MAX_INGEST_DECODED_BYTES`) |
| Body timeout | 300 s | `WEFT_INGEST_BODY_TIMEOUT_SECS` | `weft-server/src/ingest.rs:110` (env var), :118 (`DEFAULT_INGEST_BODY_TIMEOUT_SECS`) |

### 1.4  Why absent

A size-tiered selector was assumed unnecessary in the 1.0 design because all writes share one
frame target (128 MiB) and the server-level ceilings already bound worst-case memory. The
project has no use case yet that demands different encoding or concurrency for small versus
large batches.

### 1.5  Gap assessment

- **Small-write overhead.** A 1-row batch pays the same validation and encode pipeline as a
  10M-row batch. With server-side row ceiling at 10 M, the common case for client libraries
  that buffer locally may frequently be small (hundreds of rows), but there is no lightweight
  path.
- **No concurrency back-pressure per size class.** A flood of large batches can exhaust the
  inflight budget and starve small writes equally. A size-aware dispatcher could reserve
  inflight capacity for small batches.
- **No segment-size-aware compaction strategy.** Compaction (`squash_aspect_to_target_rows`,
  `reconcile_overlaps`) applies the same algorithm regardless of segment size. A very large
  segment could be excluded from merge to keep per-merge I/O bounded—but the ROB-20
  `max_maintenance_output_bytes` and `max_maintenance_segment_bytes` bounds exist and already
  cap that risk.

### 1.6  Related existing work

- `max_maintenance_output_bytes` (`weftdb/src/types/segment_store.rs:490`) / `max_maintenance_segment_bytes` (`weftdb/src/types/segment_store.rs:500`), each with a rationale comment block above it (:482-489, :491-499)
  — per-merge memory budgets, not per-batch size selection. Seven store scalars are
  environment-driven (`from_env` at `weftdb/src/types/segment_store.rs:628-629`): the series
  cap, the two maintenance byte budgets, the maintenance op deadline, row expiry, mmap reads,
  and the disk-space reserve
  (`WEFT_MAX_SERIES_PER_ASPECT`, `WEFT_MAINTENANCE_MAX_OUTPUT_BYTES`,
  `WEFT_MAINTENANCE_MAX_SEGMENT_BYTES`, `WEFT_MAINTENANCE_MAX_OP_SECONDS`, `WEFT_ROW_TTL`,
  `WEFT_SEGMENT_MMAP_READS`, `WEFT_DISK_RESERVE_BYTES`) — see the name comments at
  `weftdb/src/types/segment_store.rs:510, 518, 526, 534, 573` and the field doc comments at
  `:473` (`WEFT_DISK_RESERVE_BYTES`) and `:614-616`.
  `max_downsample_buckets`/`max_point_batch` (:454, :461) have **no** environment override,
  and separate policy structs read env of their own (`CheckpointPolicy::from_env` at `:167-169`
  reads `WEFT_SEGMENT_CHECKPOINT_STRIDE`/`_MIN_ROWS`/`_MAX_CODEC_OVERHEAD`, `:232` reads
  `WEFT_SEGMENT_TRANSPOSED_MAX_OVERHEAD`, `WEFT_ON_AMBIGUOUS_COMMIT` at `:401`), none of which
  selects a write size class.
- Issue #238 (public-surface freeze) covers any new public API items.

---

## 2  Interpolation window extension

### 2.1  Claim

> No window extension mechanism exists: the caller supplies the margin, and the read uses
> `[start − margin, end + margin]` as-is. There is no extrapolation, no density-based extension,
> and no fallback retry with a wider window.

**Status: confirmed.**

### 2.2  Code paths audited

| Component | File | Line | Behaviour |
|-----------|------|------|-----------|
| Core interpolation (f64) | `weftdb/src/types/interpolate_range.rs:287` | `interpolate_range_f64` — reads `[start − margin, end + margin]` via the private `stored_window` helper (:229) and its capped variant `stored_window_capped` (:234). |
| Core interpolation (BigDecimal) | `weftdb/src/types/interpolate_range.rs:264` | `interpolate_range` — same code path, operating on `BigDecimal` values. |
| Stored window | `weftdb/src/types/interpolate_range.rs:169-178` | Private struct (no `pub`) `StoredWindow` with `from`, `to`, `unit`, `timestamps`, `values`. The window is exactly what the caller's start/end plus caller's margin produce. |
| Margin default (HTTP) | `weft-server/src/stored_interpolate.rs:174` | `let margin = params.margin.unwrap_or_else(|| end.saturating_sub(start));` — the margin defaults to `end − start`. The applied margin is echoed back to the caller at :101-102. The margin is a caller-supplied value, not an adaptive extension. |
| MAX_KNOTS | `weftdb/src/types/interpolate_range.rs:184` | `MAX_KNOTS = 4 << 20` (≈4 million). A wider window is refused: `StoredWindowError::TooManyRows`. |
| StoredWindowError | `weftdb/src/types/interpolate_range.rs:190-214` | Two variants: `TooManyRows` (:193, window exceeds `MAX_KNOTS` rows) and `NoSample` (:206, window has no non-null value). Neither triggers a retry. |
| Window cap enforcement | `weftdb/src/types/interpolate_range.rs:243, 246` | `stored_window_capped` is the single place that raises both errors; the row limit arrives as a `max_rows` parameter, so a per-store override would be a parameter at this one call site. |
| HTTP routes | `compat/openapi/weftdb.json:12800, 13039, 13279, 13518` | `GET /api/v1/storage/{aspect}/interpolate` (:12800), `.arrow` (:13039), `.csv` (:13279), `.parquet` (:13518) — all accept `start`, `end`, optional `margin`. There is **no** `GET /api/v1/storage/{aspect}/interpolate.ilp` route: the `/api/v1/interpolate/ilp…` compute-endpoint entries (:5574, :5814, :6055, :6295) emit an ILP body for a caller-supplied series, not a stored-window read. The `.arrow`, `.csv` and `.parquet` suffixes each have a storage-read counterpart, but `.ilp` does not, so a client that wants the interpolated result serialised as ILP falls back to JSON and converts. |
| Server interpolate routes | `compat/openapi/weftdb.json:4994+` | `POST /api/v1/interpolate` — request body carries `margin`. |
| Module doc | `weftdb/src/types/interpolate_range.rs:11-17` | States the margin rule ("a caller that wants a wider capture band … passes its own margin") and why (the spline "sees the samples just outside the requested range, rather than extrapolating into it from the edges"). The input cap is documented at :19-22. |
| Server-side window cap | `weftdb/src/types/segment_store.rs:418-508` | `SegmentStoreOptions` carries no cap on an interpolation read window. Its only read-size bounds are `max_downsample_buckets` (:454) and `max_point_batch` (:461), and neither has an environment override. The interpolation `margin` field (`weft-server/src/stored_interpolate.rs:87`) is validated for nothing, so `MAX_KNOTS` is the second brake on how much a `GET …/interpolate` request makes the server read; the first brake is the output-grid cap (`WEFT_MAX_INTERPOLATE_POINTS`, checked before any stored rows are fetched — see `stored_interpolate.rs:178-190`). The residual exposure is the scan work performed before `TooManyRows` fires. Erratum added 2026-12-02 by `docs/research/write-retry-audit.md`. |
| HTTP read caps elsewhere | `weft-server/src/read_limits.rs:56-78, 84-105` | Every other read path **does** have named caps: `DEFAULT_PAGE_ROWS` 10 000, `MAX_PAGE_ROWS` 100 000 (`WEFT_MAX_PAGE_ROWS`), `MAX_READ_ROWS` 5 000 000 (`WEFT_MAX_READ_ROWS`), `MAX_DOWNSAMPLE_BUCKETS` 1 000 000 (`WEFT_MAX_DOWNSAMPLE_BUCKETS`), `MAX_AT_MULTI_INSTANTS` 10 000 (`WEFT_MAX_AT_MULTI_INSTANTS`), `DEFAULT_READ_TIMEOUT` 30 s (`WEFT_READ_TIMEOUT_SECS`), carried on `ReadLimits` with a 422 `result_too_large` / 504 `query_timeout` contract (:35-39) and an `ESTIMATED_BYTES_PER_ROW = 64` memory reservation basis (:54). Interpolation is the one read path outside that scheme. |
| Maintenance-side size knobs | `weftdb/src/types/segment_store.rs:490, 500, 507` | `max_maintenance_output_bytes` (env `WEFT_MAINTENANCE_MAX_OUTPUT_BYTES`, doc block :482-489), `max_maintenance_segment_bytes` (env `WEFT_MAINTENANCE_MAX_SEGMENT_BYTES`, doc block :491-499), `max_maintenance_op_seconds` (:501-507, env `WEFT_MAINTENANCE_MAX_OP_SECONDS`, parsed by `maintenance_op_seconds_from` at :573-579 and read in `from_env` at :629). `None` is the library default for all three, i.e. unbudgeted unless the operator opts in. |

### 2.3  Public-surface note

`SegmentStore::interpolate_range` and `interpolate_range_f64` are `pub` methods, so any new
extension mechanism that touches the public API is surface-frozen under issue #238.

### 2.4  Why absent

The interpolation implementation assumes the caller knows the data density and supplies an
appropriate margin. Once `TooManyRows` is hit, the caller is expected to narrow the margin or
split the request. No adaptive widening exists because the spline quality would degrade as the
window widens (the spline is local), and unbounded widening could exhaust the `MAX_KNOTS`
budget without guaranteeing a result.

One asymmetry the audit surfaced: the widening knob (`margin`) is unbounded while the read cap
(`MAX_KNOTS`) is a `pub` constant that no caller can override, so the only protection against a request that asks the
server to read a very wide window is that constant. That is a gap independent of whether any
adaptive extension ever lands — see slice 3.9.

> **Erratum (2026-12-02, `docs/research/write-retry-audit.md`):** The sentence above is
> incomplete. A second cap (`WEFT_MAX_INTERPOLATE_POINTS`, default 10 000 000, checked at
> `stored_interpolate.rs:178-190` before any stored rows are fetched) already exists, so there
> are **two** brakes, not one. The residual exposure is the scan work performed before the
> `TooManyRows` refusal when the knot cap fires.

### 2.5  Gap assessment

- **No density-based margin.** If stored density is 1 row/hour and the query window is
  1 day, the caller would need to supply a `margin` of days to get enough knots for the
  spline. The error message in `StoredWindowError` tells the caller to "narrow the window
  or the margin", which is the opposite of what a sparse dataset needs.
- **No fallback retry.** `TooManyRows` and `NoSample` are terminal errors. There is no
  retry-with-wider-window or retry-with-narrower-margin loop.
- **No extrapolation.** Requesting `[start, end]` where no stored rows exist outside the
  window yields `NoSample` with no fallback to nearest-neighbour or constant extrapolation.
- **`MAX_KNOTS` is a single constant.** It is `pub` but not overridable by env var or
  option. (`interpolate_range::MAX_KNOTS`, line 184). The DECISIONS.md line 3546 notes this
  as an open point—drop it, turn it into an option, or keep it pub.
- **No storage-route `.ilp` output.** The other three storage-route output formats (`.arrow`,
  `.csv`, `.parquet`) each have a `GET /api/v1/storage/{aspect}/interpolate.*` endpoint
  (`compat/openapi/weftdb.json:13039, 13279, 13518`), but there is no
  `interpolate.ilp` variant. Clients that want ILP-formatted stored-interpolation results
  must read the JSON response and convert.

### 2.6  Related existing work

- Issue #238 (public-surface freeze) covers any new public API on `SegmentStore`.

---

## 3  Candidate slices

All slices assume `origin/main` as base. No slice touches a `routine/*` or `loop/*` branch.
No slice touches `weft-server/src/reconcile_daemon.rs`. No slice builds or runs `cargo`.

### 3.1  Add a small-batch fast path in the ingest body parser (size-tiered write selector)

> Revised after review: the four ingest routes do **not** share one inner handler —
> `ingest_points_inner` :933, `ingest_csv_inner` :1100, `ingest_ilp_inner` :1274,
> `ingest_parquet_inner` :1376 — so a fast path added inside one covers a quarter of the write
> path. The `IngestConfig` already reaches all four, so the missing piece is the threshold and the
> measurement, not the config plumbing.

- **Crate:** `weft-server` (ingest body parsing in `ingest.rs`)
- **Size:** S
- **Depends on:** nothing
- **New public surface:** **no** — all new code is private to the HTTP handler module
- **Description:** Before `ingest_points_inner` validates the full schema, check `IngestBody` byte
  length. If below a threshold (e.g. 1 KiB), skip the decoded-byte budget check and the
  inflight-bytes wait. The logic is fully private; no new env var if the threshold is a
  `pub const` or a hardcoded constant. Surface-frozen? **No** (no new route or JSON schema
  item).
- **Owner-gated issues:** none
- **Evidence needed:** `weft-server/src/ingest.rs:144-150` for the `IngestConfig` fields and
  :63-138 for the env-var/const pattern; the four route call sites at :888, :1087, :1263, :1365
  and their handlers at :933, :1100, :1274, :1376 — a fast path added only to
  `ingest_points_inner` covers one route of four.

### 3.2  Expose a `max_knots` override on `SegmentStoreOptions` (interpolation window)

> Revised after review: the row limit is already a **parameter** of `stored_window_capped`
> (`weftdb/src/types/interpolate_range.rs:234`, used at :243/:246), so the freeze-free half of this
> slice is threading a per-store value to that one call site. What stays frozen is widening
> `MAX_KNOTS` (:184, `pub` but not configurable) into anything a caller can name.

- **Crate:** `weftdb`
- **Size:** S
- **Depends on:** nothing
- **New public surface:** **yes** — `SegmentStoreOptions` is `pub` and adding a field is a
  public-struct change. Blocked by #238.
- **Description:** Add an `Option<usize>` field `max_interpolation_knots` to
  `SegmentStoreOptions`. When `None` (default), use `MAX_KNOTS` as today. When set, use the
  option's value. The interpolation read path (`interpolate_range.rs`) already checks
  `MAX_KNOTS` at line 184; the slice plumbs the option through to that check.
- **Owner-gated issues:** #238 (surface freeze)
- **Evidence needed:** `weftdb/src/types/interpolate_range.rs:184` for the constant, :234-243
  for where the cap is applied (`stored_window_capped(… max_rows …)`); and
  `weftdb/src/types/segment_store.rs:418` for `SegmentStoreOptions`.

### 3.3  Add density-guided margin estimation on the server side (interpolation window)

- **Crate:** `weft-server` (`weft-server/src/stored_interpolate.rs`)
- **Size:** M
- **Depends on:** nothing public-surface (server-side only)
- **New public surface:** **no** — all logic is in the HTTP handler module, private
- **Description:** Before calling `SegmentStore::interpolate_range`, probe stored density by
  calling `aspect_stats` (or a new cheap row-count query). If the density in
  `[start, end]` is below a threshold (say, <10 knots per unit of `end − start`), widen the
  margin proportionally so the spline gets at least a minimum number of knots, up to a
  server-configured ceiling. Return the adjusted margin as a response header for
  observability. No new env var if the threshold is a `pub const`.
- **Owner-gated issues:** #892 (density estimation), #863 (probe-like queries)
- **Evidence needed:** `weft-server/src/stored_interpolate.rs:174` for the margin default and
  :87 for the request field; `weftdb/src/types/interpolate_range.rs:264, 287` for the two core
  calls; `weft-server/src/ingest.rs:63-138` for the server-side env-var config pattern.

### 3.4  Add a `/api/v1/storage/{aspect}/interpolate?minimum_knots` query parameter (interpolation window)

- **Crate:** `weft-server` (`weft-server/src/stored_interpolate.rs`)
- **Size:** S
- **Depends on:** 3.3 (the probe mechanism), but can be independent as a margin-multiplier
- **New public surface:** **yes** — new query parameter on a stable route. Blocked by #238.
- **Description:** Allow the caller to set a minimum number of knots the interpolation should
  target. When the stored rows in `[start − margin, end + margin]` would fall below this,
  the server widens the margin (up to a server ceiling) to try to hit the minimum. The
  parameter is `minimum_knots` with a max of `MAX_KNOTS`.
- **Owner-gated issues:** #238 (surface freeze), #873 (query-parameter schema decision),
  #867 (route changes)
- **Evidence needed:** `weft-server/src/stored_interpolate.rs:87` (`pub margin: Option<i64>`
  request field) and :174 (default); `weftdb/src/types/interpolate_range.rs:184` for
  `MAX_KNOTS`; `compat/openapi/weftdb.json:12800` for the route.

### 3.5  Add a `WEFT_INGEST_SMALL_BATCH_BYTES` env var to gate the small-batch fast path (size-tiered write selector)

- **Crate:** `weft-server`
- **Size:** S
- **Depends on:** 3.1 (the fast-path logic)
- **New public surface:** **no** — env vars are not public surface
- **Description:** Promote 3.1's hardcoded threshold to an env var
  `WEFT_INGEST_SMALL_BATCH_BYTES` (default 1024). When the body is at or below that many
  bytes, skip the inflight-bytes wait and the decoded-byte budget check. This lets operators
  tune the fast path without a recompile.
- **Owner-gated issues:** none
- **Evidence needed:** `weft-server/src/ingest.rs:83-138` for the env-var pattern.

### 3.6  Add a retry-with-wider-margin loop inside `interpolate_range_f64` (interpolation window)

> Revised after review: an adaptive or caller-supplied margin is currently unbounded, so a bound on
> the read window (slice 3.9) should land before or with any widening loop.

### 3.9  Bound the interpolation read window independent of `MAX_KNOTS` (interpolation window)

- **Goal:** reject an interpolation request whose requested window is beyond what the store will
  read, instead of relying on the `pub` but non-configurable `MAX_KNOTS` constant to refuse it after the read is
  planned.
- **Crate:** `weftdb` (`segment_store.rs`, `interpolate_range.rs`); the server handler
  (`weft-server/src/stored_interpolate.rs:87, 174`) needs no change.
- **Size:** `S` — a validated range check on the existing path.
- **Depends on:** none; it should precede slice 3.3 (server-chosen margins) and slice 3.6 (wider-margin retry), both of which widen the window.
- **Surface flag:** a new field on `SegmentStoreOptions` is public and frozen under #238. A version
  that reuses the existing maintenance byte budgets as the bound, with no new field, is
  surface-free. Whether an unbounded read window needs bounding at all is an owner call about
  acceptable worst-case memory per request, not a loop decision.
- **Pattern to copy:** the HTTP layer already solves this shape for every other read —
  `ReadLimits` (`weft-server/src/read_limits.rs:84-105`) with named caps, environment overrides
  (:70-78), a 422 `result_too_large` refusal that names the limit and the number that crossed it
  (:35-39, :256), and `ESTIMATED_BYTES_PER_ROW = 64` as the memory-reservation basis (:54).
  Interpolation is the only read path with no place in that scheme, so the cheapest form of this
  slice is to give it one rather than to invent a second mechanism. Adding a named cap to
  `ReadLimits` is a configuration-schema entry, so it is frozen under #238; bounding the read
  inside the library with the existing `max_rows` parameter is not.
- **Evidence needed:** `weftdb/src/types/interpolate_range.rs:234-246` for where the cap is applied
  today; `weftdb/src/types/segment_store.rs:454, 461, 490, 500, 507` for the caps that do exist;
  `weft-server/src/stored_interpolate.rs:87` for the unvalidated margin field.

- **Crate:** `weftdb`
- **Size:** M
- **Depends on:** nothing — fully internal to `interpolate_range_f64`
- **New public surface:** **no** — the retry is a loop inside an existing private function
- **Description:** On `TooManyRows`, double the margin and retry once. On `NoSample`, widen
  the margin to `end − start` (if not already) and retry once. Both retries log a warning and
  return the new margin in a result-extension field (e.g. `interpolated_margin`). The retry
  is bounded to one attempt to avoid unbounded loops.
- **Owner-gated issues:** #238 (if the result-extension leaks into a pub struct), #951
  (retry-loops that could affect correctness)
- **Evidence needed:** `weftdb/src/types/interpolate_range.rs:287` for the function body, :229
  and :234 for the window helpers it would retry; `StoredWindowError` at :190-214 (raised only
  from `stored_window_capped`, :243 and :246).

### 3.7  Add a compaction-tier selector based on segment byte size (size-tiered write selector)

- **Crate:** `weftdb` (`weftdb/src/types/segment_store/maint.rs`: merge/compaction paths)
- **Size:** L
- **Depends on:** nothing
- **New public surface:** **yes** — `SegmentStoreOptions` field, or a new method on
  `SegmentStore`. Blocked by #238.
- **Description:** When `reconcile_overlaps` or `squash_aspect_to_target_rows` runs, classify
  segments by byte size: small (< 1 MiB), medium (1 MiB–64 MiB), large (> 64 MiB). Use a
  different merge policy per tier: small segments get full rewrites, medium segments get
  bleed-merge (existing behaviour), large segments are excluded from merge unless they overlap.
  This emulates the "small-segment full-rewrite" behaviour already present in
  `reconcile_overlaps_default_policy_full_rewrites_small_segments` (test at
  `weftdb/src/types/segment_store.rs:5272`).
- **Owner-gated issues:** #238 (surface freeze), #827 (compaction policy), #873
  (design-decision gating)
- **Evidence needed:** `weftdb/src/types/segment_store.rs:418-508` for `SegmentStoreOptions`;
  `weftdb/src/types/segment_store.rs:5272` and :5176 for the existing small-segment and pair-merge
  tests; `weftdb/src/types/segment_store/maint.rs:1400` (`reconcile_overlaps`), :1440
  (`reconcile_overlaps_with_policy` — the policy hook a tier selector would hang on), :1932
  (`squash_aspect_to_target_rows`), :2028 (`squash_all_to_target_rows`) for the definitions.

### 3.8  Add an `ingest-tier` request header (size-tiered write selector)

- **Crate:** `weft-server` (ingest routes)
- **Size:** S
- **Depends on:** nothing
- **New public surface:** **yes** — new header on existing routes. Blocked by #238.
- **Description:** Accept an optional `X-Weft-Ingest-Tier` header (`realtime` | `batch` |
  `bulk`). `realtime` skips the inflight-bytes wait and the row ceiling; `batch` uses current
  behaviour; `bulk` uses a higher row ceiling (10× default, 100 M) and longer body timeout
  (1500 s). The header is advisory; the server validates it and clamps to safe values.
- **Owner-gated issues:** #238 (surface freeze), #867 (route changes), #915 (header schema
  decisions)
- **Evidence needed:** `weft-server/src/ingest.rs:63-138` for the limits pattern; the four route
  entry points at `weft-server/src/ingest.rs:865, 1069, 1245, 1350` and their per-format handlers
  at :933, :1100, :1274, :1376.

### 3.10  Add a `GET /api/v1/storage/{aspect}/interpolate.ilp` route (interpolation window — missing output format)

- **Crate:** `weft-server` (`compat/openapi/weftdb.json`, `stored_interpolate.rs`)
- **Size:** S
- **Depends on:** nothing — the four list-format routes are a pattern to follow
- **New public surface:** **yes** — a new route and its OpenAPI schema. Blocked by #238.
- **Description:** Add a storage-route ILP output variant for stored interpolation results,
  matching the pattern of `GET /api/v1/storage/{aspect}/interpolate.arrow`, `.csv`, and
  `.parquet`. The compute endpoint `/api/v1/interpolate/ilp` exists (`:5574`), but its
  storage-route counterpart is absent (`compat/openapi/weftdb.json` has no
  `/api/v1/storage/{aspect}/interpolate.ilp` — the only `interpolate.ilp` entries at
  `:5574, 5814, 6055, 6295` are all under `/api/v1/interpolate/`, not `/api/v1/storage/`).
  A client that needs an ILP-formatted stored interpolation today reads the JSON response
  and converts itself.
- **Owner-gated issues:** #238 (surface freeze), #867 (route changes)
- **Evidence needed:** `compat/openapi/weftdb.json:12800` (storage interpolate base route),
  `:13039` (`.arrow`), `:13279` (`.csv`), `:13518` (`.parquet`); compute ILP routes at
  `:5574` (`/api/v1/interpolate/ilp`), `:5814`, `:6055`, `:6295`.

---

## 4  Links to related documents

- Write retry audit: `docs/research/client-poll-retry-register-audit.md`
- Write retry issue: #361
- Surface-freeze issue: #238
- Owner-gated issues: #892, #863, #867, #827, #873, #951, #915
- ROADMAP.md Phase 22 B resilience line
- Existing resilience docs in `docs/research/` (client-poll retry, back-pressure, ID‑collision,
  per-point-analysis wiring)

---

## 5  Summary

| Sub-item | Gap | Risk | Existing work | Candidate slices |
|----------|-----|------|---------------|------------------|
| Size-tiered write selector | No size-class distinction in write path. Every batch pays full validation and encode regardless of size. | Small-batch overhead; no back-pressure per class. | Inflight budget, row ceiling, decoded-byte cap (all uniform). | 3.1 (S, no freeze), 3.5 (S, no freeze), 3.7 (L, frozen), 3.8 (S, frozen) |
| Interpolation window extension | No adaptive margin, no density probe, no retry. `TooManyRows`/`NoSample` are terminal. | Sparse datasets cannot get a meaningful interpolation; operators must guess margins. | `MAX_KNOTS` constant, margin defaults to `end − start`. | 3.2 (S, frozen), 3.3 (M, no freeze), 3.4 (S, frozen), 3.6 (M, partial freeze), 3.9 (S, partial freeze), 3.10 (S, frozen) |

---

## 6  Citation verification

**Base commit:** `origin/main` at `1779484`.  
**Method:** Every `file:line` citation was opened with

```sh
git show origin/main:<path> | cat -n | sed -n '<from>,<to>p'
```

and the sentence carrying it compared against the actual lines. A citation counted as wrong when it
pointed at the wrong line, landed inside a comment or doc block instead of the item named, named a
type or field that does not exist, was ambiguous (a bare filename matching several crates), or
claimed an env var or cap did not exist when it does.

### Counts

| Metric | Value |
|--------|-------|
| Distinct citations checked | 44 |
| Correct (no change needed) | 31 |
| Corrected during review (PR #956 drafts) | 13 |
| Corrected in this fix round | 3 |
| Unresolved or out-of-range | 0 |

### Corrections applied during the PR draft review (before this fix round)

| § | What was wrong | Correction |
|---|----------------|------------|
| 1.2, 1.3, 1.4 | Claimed four ingest routes share one inner handler `ingest_points_inner` | Each route has its own — `ingest_points_inner` (`ingest.rs:933`), `ingest_csv_inner` (`:1100`), `ingest_ilp_inner` (`:1274`), `ingest_parquet_inner` (`:1376`) |
| 1.2, 1.3 | Named type `IngestLimits` that does not exist | Real type is `IngestConfig` at `ingest.rs:144-150` |
| 1.2 | Called merge/compaction definitions at `segment_store.rs` | Definitions live in `segment_store/maint.rs` (`:1400`, `:1440`, `:1932`, `:2028`); `segment_store.rs` holds the tests (`:5176`, `:5272`) |
| 2.2 | Claimed `StoredWindow` at wrong line range | `StoredWindow` is a private struct at `interpolate_range.rs:169-178` |
| 2.2 | Claimed `max_maintenance_*` line ranges imprecisely | Fixed to `segment_store.rs:490, 500, 507` |
| 2.2 | Invented a storage-route `interpolate.ilp` entry | `compat/openapi/weftdb.json` has no storage-route `interpolate.ilp`; the `/api/v1/interpolate/ilp` entries at `:5574, 5814, 6055, 6295` are compute endpoints |
| Various | Five bare-filename citations (`ingest.rs`, `interpolate_range.rs`, `segment_store.rs`, etc.) | Resolved to full crate-qualified paths |

### Corrections applied in this fix round

| § | What was wrong | Correction |
|---|----------------|------------|
| 1.3 table | Points-route `IngestTarget` construction said `:895` | Actual line is `:888` (the `IngestTarget` is passed inline in `ingest_points_inner(IngestTarget { ... })`) |
| 1.6 | Counted "four" env-driven store knobs and claimed `max_maintenance_op_seconds` has "no environment override" | Five store knobs are env-driven including `WEFT_MAINTENANCE_MAX_OP_SECONDS`, read at `segment_store.rs:629`'s `from_env` call |
| 2.2, 2.5, new §3.10 | Missing the storage-route `interpolate.ilp` gap | Added to §2.2 table note, §2.5 gap bullet, and §3.10 as a frozen candidate slice |

### Corrections applied after the round-2 review

| § | What was wrong | Correction |
|---|----------------|------------|
| 2.2 | Table row still said `max_maintenance_op_seconds` had "no env override found" after §1.6 was corrected | It has `WEFT_MAINTENANCE_MAX_OP_SECONDS`: parsed by `maintenance_op_seconds_from` at `weftdb/src/types/segment_store.rs:573-579` and read in `from_env` at `:629`. The narrower claim that `max_downsample_buckets` (:454) and `max_point_batch` (:461) have no environment override stands — `from_env` leaves both at their `DEFAULT_*` constants |
| 2.4, 3.2, 3.9 | Called `MAX_KNOTS` a **private** constant, contradicting §2.5 | `pub const MAX_KNOTS: usize = 4 << 20;` at `weftdb/src/types/interpolate_range.rs:184` is public; `DECISIONS.md` (entry "EVI-10A: `MAX_KNOTS` stays a `pub` const") records the decision to keep it a const rather than an option, so the accurate description is *public but not configurable*, not private |

### Corrections that change a slice's scope

- **§1.2, §3.1, §3.8:** a size-tiered fast path added inside `ingest_points_inner` covers one
  route of four, not the whole write path. Drafted as S; remains S but with one-quarter coverage.
- **§2.2, §3.2:** `MAX_KNOTS` (`:184`) and `StoredWindow` (`:169-178`) are different items; the cap
  is enforced in exactly one place — `stored_window_capped` (`:234-243`), which already takes
  `max_rows` as a parameter. The surface-freeze-free form of the slice is narrower than drafted:
  plumb a per-store value to that one call site, which is a `SegmentStoreOptions` field (frozen).