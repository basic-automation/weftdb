# CHRONO Inventory: `chrono` v0.4 Dependency Assessment

**Issue:** #791  
**Date:** 2026-11-22  
**Commit audited:** `3ff1796`

## 1. Dependency Graph

### 1.1 Workspace definition

```toml
# Cargo.toml:54
chrono = { version = "0.4", features = ["serde"] }
```

The workspace enables the `serde` feature unconditionally, making it available to every member that uses the workspace `chrono`.

### 1.2 Workspace members that depend on `chrono`

| Crate              | Declared dependency                                                          |
|--------------------|------------------------------------------------------------------------------|
| weftdb             | `{ workspace = true, features = ["serde"] }`                                |
| weft-bench         | `{ workspace = true, features = ["serde"] }`                                |
| weft-orchestration | `{ workspace = true, features = ["serde"] }`                                |
| weft-server        | `{ workspace = true, features = ["serde"] }`                                |
| weft-reduce        | `{ workspace = true }` (no feature overrides, inherits workspace `serde`)   |
| weft-client        | `{ workspace = true }` (published crate, serde available from workspace)    |
| weft-line-protocol | `{ workspace = true }` (published crate)                                    |
| weft-tui           | `{ workspace = true }` (published crate)                                    |
| weft-xbench        | `{ version = "0.4", features = ["serde"] }` (non-workspace, standalone)     |

**9 crates** declare a `chrono` dependency. `weft-xbench` does not use the workspace definition and repeats the version and features.

### 1.3 Crates that do NOT depend on `chrono`

- **`weft-physical-type`** — the in-repo integer-timestamp layer. Defines `TimeUnit`, `DeltaColumn`, `DeltaOfDeltaColumn`, all codecs (delta, delta-of-delta, RLE, bitpack, gorilla, FOR, blocked bitpack, DFOR, transpose bitpack), checkpointed index, and arithmetic-stride detection. All arithmetic is pure `i64` over epoch ticks in the declared unit. No chrono dependency at all.

- `compat` — has a single file (`compat/v010/weftdb/examples/gen_legacy_fixture.rs`) that uses chrono, but only as a transitive dev-dependency of the old crate path; not a direct consumer.

### 1.4 Transitiveness

No crate re-exports chrono types transitively — every direct consumer lists it in its own `[dependencies]`. `weft-client` (published as `weftdb_client`) exposes `chrono::DateTime<chrono::Utc>` in its public `types.rs`, making chrono a *de facto* public dependency of that crate even though it is not `pub use`'d separately.

---

## 2. Public API Surface

Chrono types appear in the public signatures of **three published-crate boundaries** and **two internal-crate boundaries**.

### 2.1 `weft-client` (published) — `weft-client/src/types.rs`

```rust
ComputePoint          { pub timestamp: DateTime<Utc>, pub value: f64 }
Interpolate           { pub start: Option<DateTime<Utc>>, pub end: Option<DateTime<Utc>> }
OutputPoint           { pub timestamp: DateTime<Utc> }
Interpolated          { /* answer structs with Option<DateTime<Utc>> */ }
InterpolatedPoint     { pub instant: DateTime<Utc> }
Downsample            { pub start: Option<DateTime<Utc>>, pub end: Option<DateTime<Utc>> }
Bucket                { pub timestamp: DateTime<Utc> }
InterpolatePointBody<'a> { pub instant: DateTime<Utc> }
```

`weft-client/src/client.rs:424`:
```rust
pub async fn interpolate_point(
    &self, points: &[ComputePoint], instant: chrono::DateTime<chrono::Utc>, spline: Spline
) -> Result<InterpolatedPoint>
```

Any replacement of chrono in `DateTime<Utc>` would break this crate's API. The compute endpoints map directly to HTTP/JSON serialization (RFC 3339 strings).

### 2.2 `weftdb` (published as `weftdb`) — internal types re-exported via `pub use types::*`

```rust
InputMeasurement  { pub timestamp: chrono::DateTime<Utc> }    // weftdb/src/types/input_measurement.rs
Measurement       { pub timestamp: chrono::DateTime<Utc> }    // weftdb/src/types/measurement.rs
Event             { pub fn duration(&self) -> chrono::Duration }
```

`weftdb/src/types/aspect.rs` public methods:
```rust
pub async fn mark_dirty_region(        &mut self, region_start: chrono::DateTime<chrono::Utc>, ...)
pub async fn clear_dirty_regions(      &mut self, before: chrono::DateTime<chrono::Utc>)
pub async fn get_compressed_range_containing(&mut self, timestamp: chrono::DateTime<chrono::Utc>)
```

`weftdb/src/types/compression/mod.rs:257`:
```rust
pub fn calculate_tier_aggressiveness(data_age: chrono::Duration, ...) -> f64
```

### 2.3 `weft-orchestration` (not published)

`weft-orchestration/src/lib.rs:1389`:
```rust
pub async fn filter_expired_signals(
    database: &Database, aspect_id: &AspectId, current_time: Option<chrono::DateTime<chrono::Utc>>
) -> Result<()>
```

---

## 3. Usage Classification

All source files counted from `rg -cn 'chrono::' --type rust`. Total: **~272 lines** across **~100 source files** (excluding generated/compat).

### 3.1 By type imported

| Chrono type            | Occurrences | Purpose                                                    |
|------------------------|-------------|------------------------------------------------------------|
| `Utc`                  | ~90         | Timezone marker; `Utc::now()` for clock reads (37 sites)  |
| `Duration`             | ~78         | Window arithmetic, tier thresholds, time-step calculations |
| `DateTime`             | ~68         | Public API struct fields, internal metadata timestamps     |
| `TimeZone`             | ~12         | `.with_ymd_and_hms()`, `.from_utc_datetime()` in tests    |
| `TimeDelta`            | ~5          | Width arithmetic in server interpolation, reduce scaling   |
| `SecondsFormat`        | ~2          | RFC 3339 formatting options (`Nanos`, `Millis`, `Secs`)   |
| `Datelike`             | ~2          | Date-component extraction (TUI, orchestration)             |
| `NaiveDateTime`        | ~1          | TUI display                                                |
| `Timelike`             | (implicit)  | TUI clock display                                          |

### 3.2 By operation category

| Category                       | Count | Key crates                          |
|--------------------------------|-------|-------------------------------------|
| **Clock reads (`Utc::now`)**   | 51 (32 under `src/`, 19 under `tests/`/`benches/`/`examples/`) | weftdb (24), weft-orchestration (16), weft-server (8) |
| **Duration arithmetic**        | ~77   | weftdb (compression, outputs), orchestration, detectors |
| **Instant timestamp**          | ~68   | weftdb (input_measurement, measurement, aspect, database/inputs) |
| **RFC 3339 formatting**        | ~40   | weft-bench (main, manifest, e2e), weft-reduce, weft-server, weft-xbench |
| **RFC 3339 parsing**           | ~4    | weft-client types, weft-reduce, live tests |
| **Timezone conversion**        | ~12   | Tests, interpolation endpoints   |
| **Date component extraction**  | ~2    | TUI, orchestration Datelike      |

### 3.3 By crate

| Crate             | Source files | Total `chrono::` lines | Primary use                     |
|-------------------|-------------|------------------------|---------------------------------|
| weftdb            | ~46         | ~150                   | `Utc::now()`, Duration, DateTime |
| weft-orchestration| ~12         | ~54                    | Duration, DateTime, utc clocks  |
| weft-bench        | ~20         | ~26                    | Metadata timestamps, formatting |
| weft-server       | ~9          | ~17                    | Interpolation/reduce arithmetic |
| weft-reduce       | ~6          | ~9                     | Bucket arithmetic, tests        |
| weft-xbench       | ~6          | ~6                     | Metadata, formatting            |
| weft-client       | ~3          | ~3                     | Public type definitions         |
| weft-tui          | ~2          | ~5                     | Display formatting              |
| weft-line-protocol| ~1          | ~1                     | Timestamp offset (minor)        |
| compat/v010       | ~1          | ~1                     | Legacy fixture generation       |

### 3.3.1 Verified clock-read census (2026-12-03, re-measured at `f85ddee`)

An earlier draft of this document (and issue #889) put the clock-read count at 37 with weftdb at 25 and
weft-bench at 10. That figure is not reproducible and is superseded. The table below was produced by
`grep -rn --include='*.rs' 'Utc::now' <crate> | wc -l` per crate, counting every occurrence of the token
(including `Utc::now` passed as a function reference, and including doc comments that show the call):

| Crate | `Utc::now` total | under `src/` | `tests/` + `benches/` + `examples/` |
|-------|-----------------|--------------|--------------------------------------|
| weftdb | 24 | 9 | 15 |
| weft-orchestration | 16 | 12 | 4 |
| weft-server | 8 | 8 | 0 |
| weft-bench | 1 | 1 | 0 |
| weft-xbench | 1 | 1 | 0 |
| weft-tui | 1 | 1 | 0 |
| weft-reduce, weft-client, weft-line-protocol, weft-physical-type | 0 | 0 | 0 |
| **total** | **51** | **32** | **19** |

Three corrections follow from it:

- **weft-server's 8 are all production**, and none of them looks like a call: they are `Utc::now` passed as
  a function reference into `map_or_else` / `unwrap_or_else` as the fallback when a request omits its
  window — `weft-server/src/downsample.rs:242,243,674,675` and `weft-server/src/interpolate.rs:441,442,884,885`.
  A census that greps for `Utc::now()` with parentheses misses every one of them.
- **Phase A is already partly done in `weft-bench`**: the ~21 `RunMetadata::capture(…)` call sites at
  `weft-bench/src/main.rs` (for example `:210`, `:236`, `:262`) already read `SystemTime::now()` and only
  use chrono as the RFC 3339 *formatter*. That crate's remaining chrono use is formatting, not clock
  reading, so a "migrate weft-bench's clocks" slice would be re-doing finished work; what is left there is
  collapsing the duplicated `DateTime::<Utc>::from_timestamp_millis(…)` expression into one helper.
- **`weft-xbench` declares chrono directly, not through the workspace**: `weft-xbench/Cargo.toml:23` is
  `chrono = { version = "0.4", features = ["serde"] }` while every other crate uses
  `chrono = { workspace = true, … }`. Phase D's "delete the workspace entry" step would leave that crate
  building against its own pinned chrono, so its `Cargo.toml` has to be part of the purge.

### 3.4 Serde feature usage

The `serde` feature is enabled in the workspace default and explicitly by 4 crates (weftdb, weft-bench, weft-orchestration, weft-server). However, a `grep` for `chrono.*serde` / `serde.*chrono` across all `.rs` files returns zero direct derive or attribute usage — chrono's serde feature is used *indirectly* when `DateTime<Utc>` fields are `#[derive(Serialize, Deserialize)]` on enclosing structs (e.g., `ComputePoint`, `OutputPoint` in `weft-client/src/types.rs`). The feature enables chrono's built-in `Serialize`/`Deserialize` impls so that `#[serde(flatten)]`, `#[serde(skip_serializing_if)]`, and `#[serde(default)]` on DateTime fields compile without manual impls.

---

## 4. Existing In-Repo Time Types

### 4.1 `weft-physical-type` — the stored-timestamp layer

**File:** `weft-physical-type/src/timestamp.rs` (single file, ~2,800 lines of production + tests)

**Types defined:**

```rust
pub enum TimeUnit { Seconds, Millis, Micros, Nanos }
pub struct DeltaColumn { pub first: i64, pub unit: TimeUnit, pub deltas: Vec<i64> }
pub struct DeltaOfDeltaColumn { pub first: i64, pub first_delta: Option<i64>, pub dods: Vec<i64>, pub unit: TimeUnit }
pub struct DodCheckpoints { pub stride: usize, pub points: Vec<(usize, i64)>, pub rows: usize }
```

**Codecs implemented (all pure i64, no chrono dependency):**
- Delta (first + varint deltas)
- Delta-of-delta (first + first-delta + varint second-differences)
- RLE (run-length encoding over second-differences)
- Bitpack (fixed-width zigzag-bitpacked second-differences)
- Per-block adaptive bitpack (mixed-magnitude streams)
- FOR (Frame-Of-Reference, per-block min-subtract + bitpack)
- DFOR (Decimal-FOR, per-block exponent factoring + FOR)
- Gorilla-style (one-bit-per-zero, bounded bucket codes)
- Transpose bitpack (SIMD-friendly tiled transposition, behind `bitsliced-codec` feature)
- Delta-FOR (FOR over first-order deltas, wins on random intervals)
- Common-multiple factoring (reduced precision for regular sub-multiple ticks)

**Methods:**
- `encode_delta` / `decode_delta`
- `encode_delta_of_delta` / `decode_delta_of_delta`
- `best_estimated_bytes` / `best_encoding_name` (min-selector over the 5 shipped codecs)
- `first_order_deltas()`, `arithmetic_stride()`, `checkpoints()`, `search_sorted()`
- Per-codec byte estimators and round-trip encode/decode for advisory codecs (FOR, DFOR, Gorilla, transpose)

**Current usage:** `weft-physical-type` is used by `weftdb`'s segment store for on-disk timestamp encoding and by `weft-line-protocol` for type conversion. It is **never used** where `chrono::DateTime<Utc>` or `chrono::Duration` is consumed — those are in the in-memory API layer, the orchestration layer, and benchmarks.

### 4.2 Gap: midpoint, window, and layout arithmetic

`weft-physical-type` operates only on columns of stored epoch integers. It has no concept of:
- Duration algebra (add/subtract/compare durations to instants)
- Window/bucket midpoint computation
- Clock reading (`now()`)

These are the function groups that `chrono::Duration` and `DateTime<Utc>` provide in the current codebase and that no in-repo type replaces today.

---

## 5. Migration Feasibility Assessment

### 5.1 Replaceable with low effort

| Pattern | Occurrences | Replacement | Risk |
|---------|-------------|-------------|------|
| `Utc::now()` → `SystemTime::now()` | 37 | `std::time::SystemTime::now().duration_since(UNIX_EPOCH)` | Low — pure clock read, no semantic change |
| `Duration::seconds(n)` / `Duration::days(n)` | ~60% of Duration uses | Simple `i64` nanoseconds or a newtype `TimeDelta` | Low-Medium — no overflow risk but many call sites |
| `to_rfc3339()` | ~10 | `DateTime::<Utc>::from(instant).to_rfc3339()` still needs chrono |
| `NaiveDateTime`, `Datelike`, `Timelike` | ~4 | Replace with custom formatting or `chrono`-free rendering | Low — confined to TUI |

### 5.2 High effort — public API boundary

The major migration blockers:

1. **`DateTime<Utc>` in published API types** (weft-client, weftdb). Removing chrono from `ComputePoint`, `InputMeasurement`, `Measurement`, and the interpolate/downsample request structs would be a **semver-breaking change**. Any replacement type would need:
   - `Serialize` + `Deserialize` for RFC 3339
   - `Copy` (current `DateTime<Utc>` is not `Copy`; a newtype over `i64` + `TimeUnit` could be)
   - Interop with the existing integer-timestamp segment store

2. **Duration arithmetic in orchestration** (weft-orchestration, 54 lines). The detector and batch-utility code chains `Duration::seconds()`, `.num_seconds()`, `.checked_add()`, `.max()`/`.min()` operations. A newtype wrapping `i64` nanoseconds would preserve most expressions but the transition touches ~77 call sites.

3. **Server-side TimeDelta** (weft-server). The three explicit `chrono::TimeDelta::` call sites
   (`weft-server/src/interpolate.rs:1440,1442,1445`) are all inside test modules. Production code obtains a
   `TimeDelta` only implicitly, by subtracting `DateTime<Utc>` values for the interpolation window (for
   example the `margin = end - start` default in `weft-server/src/stored_interpolate.rs`). A replacement
   therefore has to cover the implicit window arithmetic, not five named call sites.

### 5.3 Recommended migration order

1. **Phase A — Clock read replacement (low-hanging fruit):** 32 `Utc::now` sites live under a `src/` tree (51 including `tests/`, `benches/` and `examples/`; see §3.3.1). Replace them with `std::time::SystemTime::now()`, keeping chrono as the RFC 3339 formatter wherever the value is rendered. This removes the largest single chrono feature-group without touching any public API. It is **partly done already**: `weft-bench`'s run-metadata timestamps and `weftdb`'s `fn now_ms() -> i64` (`weftdb/src/types/segment_store.rs`) already read `SystemTime`, and weftdb has only 9 `Utc::now` sites left under `src/` — the largest remaining block is `weft-server`'s 8 window-fallback reads, which are function references (`map_or_else(Utc::now, …)`), not calls.

2. **Phase B — Duration newtype (internal crates):** Introduce a `weft-physical-type::TimeDelta` (or similar) that wraps `i64` nanoseconds and provides arithmetic ops. Migrate weftdb (non-public), weft-orchestration, weft-server, weft-reduce internal Duration uses. Keep `chrono::Duration` in published API structs (Event) until the next breaking release.

    **Phase B status (2026-12-05).** Phase B splits into three steps with distinct blockers.
    B1 is the `TimeDelta` type itself, a chrono-free i128-nanosecond newtype in `weft-physical-type`
    (see Risk 4); merged as `6995687` (PR #994, 2026-12-05). No `weftdb` call site uses it yet.
    B2 is the `weftdb` call sites. What the public-surface freeze (#238) actually pins is **two**
    public items typed `chrono::Duration` — `Event::duration` at `weftdb/src/types/event.rs:116`
    and `calculate_tier_aggressiveness` at `weftdb/src/types/compression/mod.rs:257` — plus the
    on-disk `duration_serde` at `weftdb/src/types/compression/config.rs:201-225`. Four more
    `Duration` items are often assumed to be chrono-typed and are not: `STAGING_SWEEP_AGE` at
    `weftdb/src/types/backup.rs:470` (that file imports no chrono at all) and
    `DEFAULT_MAINTENANCE_WAIT`, `DEFAULT_MAINTENANCE_BREAKER_COOLDOWN`,
    `DEFAULT_DECODE_BREAKER_COOLDOWN` at `weftdb/src/types/segment_store.rs:806,877,889` — they are
    `std::time::Duration` (`use std::time::{Duration, Instant}` at `:81`), so migrating them is
    already chrono-free and is not blocked by the freeze. Internal `weftdb` duration arithmetic
    (compression tiers, `analyze_range`, maintenance sweeps) is the rest of B2 and is not frozen.
    B3 is the remaining call sites outside weftdb (the bulk of the ~77 Duration uses, §3.2),
    e.g. `weft-orchestration/src/lib.rs:837-840` where `chrono::Duration::hours|days|seconds|minutes`
    is built from a runtime `i64`; `Duration::days(n)` would panic past 106,751 days if converted to
    a `TimeDelta::days(n)` call, but chrono's own Duration does not, so a replacement must saturate.
    Risk 4 already records the i128 sizing and the existing workarounds at
    `weftdb/src/types/signal.rs`, `weftdb/src/types/database/outputs.rs`, and
    `weft-orchestration/src/lib.rs`.

3. **Phase C — Instant newtype (internal + published boundary):** Define `weftdb::Instant` as a newtype over `i64` (epoch milliseconds). Replace `DateTime<Utc>` in weftdb's internal signatures and public API types (`InputMeasurement`, `Measurement`, aspect methods). This is semver-breaking and must be scheduled for the next major version of both `weftdb` and `weftdb-client`.

4. **Phase D — Purge `chrono` from workspaces:** After Phases A–C no crate uses chrono types in non-test code, remove the workspace dependency and each crate's individual dependency. The `chrono = "0.4"` workspace entry at `Cargo.toml:54` is deleted. The test-only uses in `weftdb/tests/`, `weft-bench/benches/`, etc. can either migrate to the new types or remain as `[dev-dependencies]`.

### 5.4 Estimated effort

| Phase | Files touched | New type surface | Breaking? | Effort |
|-------|---------------|------------------|-----------|--------|
| A | ~10 (database/inputs.rs, lib.rs, orchestration/src/lib.rs) | None | No | 1–2 days |
| B | ~25 (orchestration, weftdb compression/outputs/server) | `TimeDelta` in weft-physical-type | B2 partly frozen by #238: 2 public items + `duration_serde` | 3–5 days; B1 merged as `6995687` |
| C | ~20 (weftdb types, weft-client types.rs) | `Instant` in weftdb or weft-physical-type | Yes (semver major) | 5–10 days |
| D | Workspace + 9 Cargo.toml | — | No | 1 hour |

---

## 6. Risks and Open Questions

1. **Serde round-trip contract.** The compute endpoints serialize `DateTime<Utc>` as RFC 3339 strings. A custom `Instant` newtype must produce byte-for-byte identical serialization (including sub-second precision, trailing `Z`, and zero-trim behaviour) to avoid breaking stored-query consumers and benchmark reproducibility. The `chrono` `serde` feature's default format is `"1970-01-01T00:00:00Z"` with whole seconds emitting no fractional part; an equivalent custom serializer is required.

2. **weft-client publish cadence.** `weftdb-client` is already published at v0.1.1. A pre-1.0 semver-compatible release can change API types as long as the version bump is minor. However, the interpolate/downsample endpoint bodies are defined by the server, not the client — a migration requires coordinated server+client changes.

3. **weftdb's public surface is large.** The `pub use types::*` in `weftdb/src/lib.rs` re-exports every public type from the `types` module that contains chrono. Replacing those types is a single coordinated change but must be tested for downstream consumers.

4. **`chrono::Duration` does not have a nanosecond `i64` inside it.** It is a normalised pair — `secs: i64`
   plus `nanos: i32` — so its span is about ±292 billion years, while an `i64`-nanosecond replacement caps at
   **292.4 years**. `DateTime<Utc>` itself reaches only about ±262,000 years, so the pair is not merely
   academic: a caller can ask for a span that an `i64`-ns newtype cannot hold. `weft-physical-type::TimeDelta`
   under #888 (PR #994) is sized in `i128` nanoseconds rather than `i64` for exactly this reason, and
   three sites already work around
   the ceiling: `units_between` in `weftdb/src/types/signal.rs` computes in `i128`, `analyze_range` in
   `weftdb/src/types/database/outputs.rs` writes
   `total_duration.num_nanoseconds().unwrap_or(i64::MAX)`, and `weft-orchestration/src/lib.rs` builds
   `chrono::Duration` values from runtime `i64` magnitudes. Chrono's coarse accessors truncate **toward
   zero** (`Duration::hours(-25).num_days() == -1`) and **panic** past their own product range
   (`TimeDelta::days(106_752)`), where chrono does neither; the replacement must match the truncation and
   saturate instead of panicking.

5. **TimeZone operations are test-only or rare.** The 12 `TimeZone` uses are primarily in test helpers (`.with_ymd_and_hms()`) and the interpolation/downsample endpoint's UTC construction. These can remain behind a `#[cfg(test)]` chrono dependency if desired.

6. **`compat` directory** — `compat/v010/weftdb` is a fixed snapshot of an old crate surface. It should keep its chrono dependency as-is and not be migrated (its purpose is to produce test fixtures for the legacy binary format).
---

## 7. Phase A close-out census (8604217, 2026-12-05)

**Phase A is complete: there is no chrono wall-clock read left in shipping code.** Issue #889 was
closed as completed on this evidence rather than implemented, and the census below is the record.

Method: `git grep -nE 'Utc::now|Local::now' 8604217 -- '*.rs'` → **48 matches in 22 files**, every match
classified by a scripted pass that (a) brace-matches to the nearest enclosing `#[cfg(test)]` module,
(b) attributes a whole file to tests when it is only included under `#[cfg(test)]`, (c) applies path
rules for `/tests/`, `/benches/`, `/examples/`, and (d) treats a line whose first token is `//`, `///`,
`//!` or `#` as documentation. Parenthesis-free grep, per §3.3.1's warning about function references.

| bucket | matches |
| --- | --- |
| **production code** | **0** |
| unit tests (inline `#[cfg(test)]` modules) | 15 |
| whole files included only under `#[cfg(test)]` | 2 |
| integration tests (`*/tests/`) | 16 |
| doc comments and doc examples | 12 |
| examples (`*/examples/`) | 2 |
| benches (`*/benches/`) | 1 |

The `(b)` rule matters: `weft-orchestration/src/lib.rs:446-449` declares `mod memory_test;` and
`mod pattern_fix_test;` **under `#[cfg(test)]`**, and a first pass that only looked at `mod x {` blocks
miscounted `weft-orchestration/src/pattern_fix_test.rs:10` as a production read.

**Superseded numbers in this document** — all true when §3 was written, all finished since: §3.1's
"`Utc::now()` for clock reads (37 sites)", §3.2's "**Clock reads (`Utc::now`)** 51 (32 under `src/`,
19 under `tests/`/`benches/`/`examples/`)", and §6 item 1's Phase A plan ("32 `Utc::now` sites live under
a `src/` tree … the largest remaining block is `weft-server`'s 8 window-fallback reads"). Those 8 reads
are now `weft-server/src/clock.rs` (`#1001`, `#1003`), whose `now_utc() -> DateTime<Utc>` wraps
`DateTime::<Utc>::from(SystemTime::now())` and carries a test that it agrees with `chrono::Utc::now()`
within 100 ms. `weft-bench/src/clock.rs:11` and `weft-tui/src/ui.rs:914` go through `SystemTime` too.

**What is still open is not clock reads.**

Corrected current counts, measured the same way: **18 `Utc::now()` call sites remain repo-wide** — 16
under `*/tests/` and 2 examples — and **0 in production**. Counted by the §3.3.1 classification pass
(brace-matched `#[cfg(test)]`, doc lines excluded). The wider **pattern**
`Utc::now|Utc::today|Local::now|Instant::now|SystemTime::now`, counted raw with
`git grep -cE … -- '*.rs' | awk -F: '{s+=$NF}END{print s+0}'`, returns **394 matches across 96 files**
as of this measurement (401 across 97 once `weft-server/src/clock.rs`'s own comment is on `main`); that
figure is a ceiling, not a call count, because it also matches doc comments (22 of them) and bare
function references. The split by what the *call* is, each column measured with its own pattern:

| what the call is | matches | where |
| --- | --- | --- |
| `Instant::now()` — monotonic | 261 | `weft-bench` harnesses (45 each in `bin/cold_open_matrix.rs` and `bin/phase14_cold_open_matrix.rs`, 32 in `src/matrix.rs`), `weft-server` daemons (32 in `reconcile_daemon.rs`, 16 in `query.rs`), and test deadlines (`weftdb/tests/coordinated_shutdown.rs` 30, `weftdb/tests/wal_wear.rs` 19) |
| `SystemTime::now()` — epoch | 81 | 33 in `weftdb/src` (28 in `database/mod.rs`, 4 in `backup.rs`), `weftdb/tests/query_bench_load.rs` 4, the rest scattered |
| `Utc::now()` — chrono clock read | 47 | of which **18** are the §3.3.1 classification: 16 in `*/tests/`, 2 in examples, **0 production**; the other 29 are doc comments, doc examples and prose |
| *residual*: bare references, `DateTime::<Utc>::from(…)`, prose | 6 | e.g. `weft-server/src/backup_daemon.rs:355` passes `SystemTime::now` as a clock function and `weftdb/src/types/database/conn_pool.rs:135` does `LazyLock::new(std::time::Instant::now)` — parenthesis-free reads §3.3.1 warns about |

The 2 example sites are `weft-orchestration/examples/fanctl_soak.rs:394`
(`let start = Utc::now() - total;`, `total = Duration::seconds((o.hours * 3600.0) as i64)`) and
`weftdb/examples/capture_rss.rs:37` (`let start = chrono::Utc::now() - chrono::Duration::seconds(rows);`).
Both subtract a `chrono::Duration` from the clock read, so they are **not convertible** by Phase A alone:
the arithmetic is Phase B (`#888) wearing a clock-read costume. (An earlier version of this section cited
`weftdb/examples/query_examples.rs`, `soa_demo.rs`, `benchmark_quick.rs` and `custom_pipeline.rs`; none of
those four files exists in this repository at any revision — they were confabulated paths, corrected here
after a fresh-context review disproved them.)

`weft-orchestration`'s clock reads are **16, not 5** — all 16 are in `#[cfg(test)]` code (`lib.rs` test
module plus the `mod memory_test;` / `mod pattern_fix_test;` files §3.2 counted as production). Its
`DateTime<Utc>` surface is Phase C (#890): `weft-orchestration/src/sync/ingest.rs:129,144,153`
(`pub fn to_iso8601(&self) -> String`, `pub fn from_iso8601(s: &str) -> Result<DateTime<Utc>>`, and a
`DateTime<Utc>` field) and `weft-orchestration/src/pipeline.rs:2725`
(`query_probability(&self, &EventID, &SignalType, DateTime<Utc>)`), whose doc example at
`pipeline.rs:406` still writes `Utc::now()`.

**The reason those 18 are not scheduled yet:** the test and example sites build `DateTime<Utc>` values for APIs that still *take* `DateTime<Utc>`. Converting them now would be cosmetic; they move when Phase C (#890) moves the public type. That is the difference between Phase A being finished and the dependency being gone.
 Monotonic and epoch reads — `Instant::now()`,
`SystemTime::now()` — are **401 raw pattern matches across 97 files** on current `main` (261 + 81 calls,
plus the doc and reference residual above), concentrated in `weft-bench`'s harnesses, the `weft-server`
daemons and test deadlines: that is Phase C (#890). `chrono::Duration` arithmetic inside `weftdb` is
Phase B (#888) — **107 matches across 21 files** by the same raw count, the largest Phase B block.
Phase D (#891, dropping the dependency) stays blocked because `chrono` is pulled in transitively by
`turso_core` 0.8.1 and `arrow-array`/`parquet` **60.2.0** (moved from 60.0.0 by #1027) regardless of what
our own code does.

**Operational lesson, recorded because it cost a slice that never existed:** #889's remaining-site list
named `weftdb/src/sync/peer.rs`, `weft-xbench/src/seed_log.rs` and `weftdb/tests/experiment_matrix_fuzz.rs`.
None of the three is on `8604217` (`git cat-file -e` fails for all three) and none contains a `chrono`
token; the brief written from that list would have sent a worker to edit files that are not there.
Verify every site list with `git cat-file -e` / `git grep` against the current `origin/main` before
writing any brief, and do not send a git command's stderr to `/dev/null` when the absence of a match is
the finding.
