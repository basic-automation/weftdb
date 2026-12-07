# WeftDB reference

The full reference: every endpoint, configuration variable, on-disk format, codec and
benchmark. For an introduction, start with the [README](../README.md).


**The time-series database for data that wasn't sampled on a clean grid.**

[![Release](https://img.shields.io/github/v/release/basic-automation/weftdb?include_prereleases)](https://github.com/basic-automation/weftdb/releases)
[![CI](https://github.com/basic-automation/weftdb/actions/workflows/ci.yml/badge.svg)](https://github.com/basic-automation/weftdb/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-blue.svg)](#license)
![Rust](https://img.shields.io/badge/Rust-1.95%2B-orange.svg)
![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-blue.svg)
![Status](https://img.shields.io/badge/status-pre--beta-orange.svg)

Most time-series databases assume your data arrives on a regular cadence. Real data
often doesn't. Sensors drop out. Markets trade in bursts. Devices batch-upload after
hours offline. When you ask those databases for a value between two samples, you get
a gap, a `NULL`, or a `0` — and the work of reconstructing the signal lands in your
application code.

WeftDB puts that reconstruction **in the database**. Ask for any resolution you like
and it returns a continuous series, interpolated with the spline method you choose,
where **every point is labelled** `raw`, `interpolated`, or `extrapolated` — so a
synthetic value is never silently mistaken for an observed one.

```bash
curl -s -X POST http://127.0.0.1:8080/api/v1/interpolate \
  -H 'content-type: application/json' \
  -d '{"spline":"linear","resolution":"seconds",
       "points":[{"timestamp":"1970-01-01T00:00:00Z","value":0.0},
                 {"timestamp":"1970-01-01T00:01:00Z","value":60.0}]}'
```

Two samples a minute apart come back as 61 labelled, per-second points — the two
observed endpoints marked `raw`, the 59 between them `interpolated`.

---

## Contents

**Start here** · [Why WeftDB](#why-weftdb) · [Quickstart](#quickstart) · [Is WeftDB right for you?](#is-weftdb-right-for-you) · [Project status](#project-status)

**Use it** · [What you get](#what-you-get) · [HTTP API](#http-api) · [Migrate a 0.1.x tree](#migrating-a-01x-data-directory) · [Configuration](#configuration) · [Operations](operations.md) · [Rust library](#rust-library) · [Terminal UI](#terminal-ui)

**Understand it** · [Performance](#performance) · [How it works](#how-it-works) · [Benchmarking](#benchmarking) · [Development](#development)

---

## Why WeftDB

**Interpolation is a first-class query, not post-processing.** Resampling, gap
filling and upsampling run next to the data, over typed columnar segments, on one CPU
thread, the rayon pool or — once calibrated — the GPU, chosen by grid size, not in a
client loop pulling raw rows across the wire.

**Precision is declared, never silently lost.** Values are logically
[`BigDecimal`](https://docs.rs/bigdecimal). Each aspect declares a physical encoding
(`F64`, `F32`, `ScaledI64`, `ScaledI128`, `Decimal128`, `BigDecimalText`) and an
error bound. A value the encoding cannot represent within that bound is **rejected**,
not quietly rounded. If you are storing money or calibrated instrument readings, this
is the difference between a database you can audit and one you can't.

**Synthetic data is always marked as synthetic.** Every reconstructed point carries
its provenance. Downstream code can filter, weight or refuse interpolated values on
purpose instead of by accident.

**Claims come with benchmarks.** Every performance number in this document links to
the harness that produced it, and the harness ships in the repo so you can re-run it
on your hardware. Where WeftDB doesn't win, this README says so.

---

## Quickstart

**Prerequisites:** Rust **1.95 or newer** on stable. A GPU with a `wgpu` backend
(Vulkan / Metal / DX12) is optional — without one the engine runs on the CPU
(one thread or the rayon pool) automatically.

```bash
cargo build --release
```

Prefer not to build from source? Each
[GitHub release](https://github.com/basic-automation/weftdb/releases), from v0.1.0 on,
carries pre-built `weft-server`, `weft-tui` and `weft-bench` archives for Linux (x86_64
and aarch64), macOS (x86_64 and Apple silicon) and Windows (x86_64), and a `SHA256SUMS`
file to check them with `sha256sum -c SHA256SUMS`. The Linux binaries are built in the
manylinux glibc 2.28 baseline image, so they need glibc 2.28 or newer — RHEL 8 and Debian 10
era hosts — and the release job reads that floor back out of each artifact rather than
trusting the build machine. (Releases up to and including v0.1.0 were built on Ubuntu 24.04
instead, so those archives need glibc 2.34 for `weft-server` and `weft-bench` and 2.39 for
`weft-tui`.) The macOS and Windows binaries are not signed, so Gatekeeper
and SmartScreen will warn before running them. Read the release's known limitations
(v0.2.0's are in its
[changelog](https://github.com/basic-automation/weftdb/blob/v0.2.0/CHANGELOG.md#known-limitations))
before you run it.

### 1. Start the server

```bash
WEFT_SEGMENT_STORE_ROOT=./store cargo run --release -p weft-server
# weft-server v0.2.1 listening on http://127.0.0.1:8080
```

`WEFT_SEGMENT_STORE_ROOT` is what enables the persistent `/storage` endpoints;
without it the compute endpoints still work statelessly.

### 2. Interpolate without storing anything

The compute endpoints take points in the request, so you can evaluate WeftDB
before committing any data to it:

```bash
curl -s -X POST http://127.0.0.1:8080/api/v1/interpolate \
  -H 'content-type: application/json' \
  -d '{"spline":"cubic","resolution":"seconds",
       "points":[{"timestamp":"1970-01-01T00:00:00Z","value":0.0},
                 {"timestamp":"1970-01-01T00:00:30Z","value":30.0},
                 {"timestamp":"1970-01-01T00:01:00Z","value":60.0}]}'
```

Already have InfluxDB Line Protocol? Point it at the ILP sibling instead:

```bash
printf 'cpu,host=a load=0 1000000000\ncpu,host=a load=60 1000000060\n' | \
  curl -s -X POST \
    'http://127.0.0.1:8080/api/v1/interpolate/ilp?field=load&precision=s&spline=linear&resolution=seconds' \
    -H 'content-type: text/plain' --data-binary @-
```

### 3. Store a series and query it back

Declare the aspect's schema once — this is where you choose precision:

```bash
curl -s -X POST http://127.0.0.1:8080/api/v1/storage/aspects \
  -H 'content-type: application/json' \
  -d '{"name":"price","physical_type":"scaled_i64","scale":2,
       "value_tolerance":"0","timestamp_unit":"millis"}'
```

`scale: 2` with `value_tolerance: "0"` means *exactly two decimal places, no rounding
permitted* — a third decimal is rejected at ingest rather than silently truncated.

```bash
# ingest
curl -s -X POST http://127.0.0.1:8080/api/v1/storage/price/points \
  -H 'content-type: application/json' \
  -d '{"points":[{"timestamp":1000,"value":"1.25"},
                 {"timestamp":2000,"value":"2.50"},
                 {"timestamp":3000,"value":"3.75"}]}'

# read the range back (start/end are required, in the aspect's declared unit)
curl -s 'http://127.0.0.1:8080/api/v1/storage/price/points?start=0&end=9999&limit=10'

# read one instant
curl -s 'http://127.0.0.1:8080/api/v1/storage/price/at?t=2000'

# bucket it
curl -s 'http://127.0.0.1:8080/api/v1/storage/price/downsample?resolution=seconds&agg=avg,max,p95'
```

Every read surface also speaks **CSV, Arrow IPC and Parquet** — append `.csv`,
`.arrow` or `.parquet`, or use the `…/range.parquet` variants, and pipe straight into
pandas, Polars or DuckDB.

---

## Is WeftDB right for you?

Being honest about this saves you an evaluation. [`HONESTY.md`](../HONESTY.md) has the longer
version, with the measured losses, how every benchmark figure is produced and checked, and what
"exact" does and does not cover.

### A good fit

- **Irregular or gappy series** where you need values *between* the samples —
  sensor networks with dropouts, market data, batch-uploaded device telemetry.
- **Resampling and gap filling as a hot path**, run often enough that doing it in
  application code is costing you real latency or CPU.
- **Values where precision is not negotiable** — prices, billing quantities,
  calibrated scientific readings — and a silent `f64` round-trip is unacceptable.
- **Workloads that care which points are real**, because a synthetic value would
  otherwise contaminate an alert, a model, or an invoice.
- **Point lookups and narrow windows** over large columnar segments, which WeftDB
  optimises specifically (see [Performance](#performance)).

### A poor fit — today

- **You need a mature, hardened production database.** WeftDB's security layer is new and
  has not been reviewed: it serves TLS and enforces API keys with six fixed roles, but keys are
  reloaded on SIGHUP without a restart, an fsynced audit log records every admin and mutating
  operation (fail-closed), and a
  loopback bind with no keys file — the default — is unauthenticated. See
  [`SECURITY.md`](../SECURITY.md).
- **Generic OLAP over wide tables.** WeftDB is not competing with ClickHouse or
  DuckDB on broad analytical scans, and doesn't claim to.
- **Regular, evenly-sampled data with no gaps.** If interpolation isn't your
  problem, WeftDB's core advantage doesn't apply and a conventional TSDB is the
  simpler choice.
- **Per-measurement tags / labels.** Not implemented yet, so tag-based filtering
  and multi-dimensional grouping aren't available.
- **High-cardinality dimensional slicing** in the Prometheus sense — that's not
  the shape of WeftDB's data model.
- **Managed hosting.** There is none; you run it yourself.

---

## Project status

**Pre-beta. Expect sharp edges.** WeftDB is an engineering-grade codebase — over
1,000 tests pass, the storage format is CRC-checksummed and versioned, and the
benchmarks are real and reproducible — but it has not been hardened for production
deployment.

**v0.2.1 is the latest pre-beta release**: pre-built binaries on the
[GitHub release](https://github.com/basic-automation/weftdb/releases/tag/v0.2.1), and the
seven library crates on crates.io at 0.2.0. It closes roadmap Phase 1, the benchmark suite. Its
[known limitations](https://github.com/basic-automation/weftdb/blob/v0.2.0/CHANGELOG.md#known-limitations)
include a security layer that is new and not yet reviewed, unfinished crash consistency, and a one-way store
upgrade from v0.1.0. [v0.1.0](https://github.com/basic-automation/weftdb/releases/tag/v0.1.0)
stays the baseline that upgrade, rollback and compatibility checks run against (see [`UPGRADING.md`](../UPGRADING.md)).

| Area | State |
|---|---|
| Storage engine, interpolation, HTTP API, Arrow/Parquet | Working, tested, benchmarked |
| Backup & restore (control plane) | Working, with verification and a rehearsal drill |
| Observability — Prometheus metrics, OpenTelemetry traces | Working |
| Crash consistency — power-loss durability, crash-safe maintenance | In progress ([design](https://basicautomation.io/projects/weftdb/docs/crash-consistency)) |
| Security — TLS, API-key auth with roles, audit logs | Working, including SIGHUP key reload and the fsynced fail-closed audit log; not yet reviewed |
| Pre-built binaries (Linux, macOS, Windows) | Released: v0.1.0 and v0.2.1, on GitHub |
| Library crates on crates.io | Published: `weft-physical-type`, `weft-reduce`, `weft-line-protocol`, `weft-arrow`, `weftdb`, `weft-arrow-store`, `weft-orchestration`, `weftdb-client` |
| Packaging — Docker | Image build and container smoke test in CI (not published to a registry yet) |
| Packaging — Helm | Not started |
| Client SDKs | Rust: [`weftdb-client`](../weft-client) (on crates.io; the `weft-client` name belongs to an unrelated crate). R: [`clients/r`](../clients/r) (not on CRAN). Python: in the repository ([`clients/python`](../clients/python), not on PyPI yet). TypeScript: not started |
| Per-measurement tags | Not started |

The full work queue lives in [`ROADMAP.md`](../ROADMAP.md). It is the single source of
truth for status and priorities, and it records negative results alongside wins.

See [`docs/stability.md`](stability.md) for the stability and versioning policy — what
is stable, what is experimental, and what is not yet guaranteed for code and data.

---

## What you get

### Query

- **Interpolation on read** — reconstruct any series onto any grid from nanoseconds
  to years, with Linear / Quadratic / Cubic / Polynomial splines. The engine picks
  single-threaded CPU, parallel (Rayon) or — once calibrated — GPU by grid size, and
  degrades the method gracefully (Cubic → Quadratic → Linear) when data is too sparse
  to support it.
- **Provenance on every point** — `raw`, `interpolated` or `extrapolated`.
- **Downsampling** into epoch-aligned buckets: `min`/`max`/`avg`/`sum`/`first`/`last`,
  exact nearest-rank `p50`/`p90`/`p95`/`p99`, three **time-weighted averages** (LOCF
  for change-only sensors, trapezoidal for continuous signals, and an LOCF variant
  that carries the last sample to the bucket's end), plus **bounded-error
  `sketch_p*`** percentiles that are mergeable and cost a fixed amount of memory per
  bucket however many samples land in it.
- **Point and range reads** that skip work: a point lookup on a regular column is
  resolved in closed form without materialising timestamps at all.

### Store

- **Typed columnar segments (`.weftseg`)** — written once, never rewritten: maintenance
  (reconcile, split, overlap merge, squash, compaction) writes its output to new frames,
  fsyncs them, and swaps them for its inputs in one control-plane transaction, so a
  crash leaves either the inputs or the outputs, and a replaced frame is deleted only
  once no read can still be using it. CRC-checksummed, page-indexed, with per-segment
  and per-page min/max statistics for data skipping and a null/quality column.
- **Compression that adapts per column** — timestamps pick among delta-of-delta,
  RLE, Gorilla, fixed and per-block bit-packing; values pick among varint,
  bit-packing, per-block adaptive packing, frame-of-reference and an opt-in delta
  cascade. The codec each column actually used is reported, and `bytes/point` is the
  **realized** figure, not an estimate.
- **Late and out-of-order data** — detected, counted, and reconciled within a segment or
  across segments with last-writer-wins semantics, on demand or by background sweep.
- **Backup and restore** of the control plane, with two verification modes (one safe
  under concurrent writes) and a **non-destructive restore drill** so you can answer
  "is my backup actually restorable?" without risking the live store.

### Integrate

- **HTTP API** with JSON, CSV, Arrow IPC, Parquet and InfluxDB Line Protocol in and
  out — so TSBS/Influx/QuestDB-shaped writers work unchanged, and results land
  directly in Arrow-native tooling.
- **Prometheus `/metrics`** with latency histograms, plus a live p50/p95/p99 profile
  endpoint and **OpenTelemetry** trace export.
- **Python client** ([`clients/python`](../clients/python)) — every HTTP route from Python,
  lossless `Decimal` values on the storage paths, and Arrow/Parquet answers as `pyarrow`
  tables.
- **R client** ([`clients/r`](../clients/r)) — stored windows and server-side downsamples
  as Arrow tables in R, and data frames written as Parquet.
- **Grafana** (experimental) — chart stored aspects through the community JSON datasource,
  with each panel's buckets reduced in the store.
- **Arrow Flight** (experimental, read-only) — stream a stored window or value band as
  Arrow record batches to `pyarrow.flight` or any Flight client.
- **Rust client** ([`weftdb-client`](../weft-client)) — every HTTP route from async Rust,
  lossless `BigDecimal` values on the storage paths, cursor-following streams, and
  optional Arrow `RecordBatch` decoding.
- **Rust libraries** — use the engine, the storage layer or the reductions directly,
  without the server.
- **Terminal UI** for importing CSV, browsing and plotting aspects, and running
  compression interactively.

---

## Performance

Every number below was measured by a benchmark in this repo. Where a row names a **Source:**
path, that is the bench the figure came from and you can re-run it; the run artifacts themselves
(the manifest and result JSON of schema v24) are not committed, so a figure with no source line is
a *dated local measurement*, not a claim you can reproduce from a clone. Which proof each figure carries is machine-checked, not asserted in prose:
[`bench/claims.json`](../bench/claims.json) is the per-figure registry and
[`tools/check_claims.py`](../tools/check_claims.py) runs it in CI, so a figure with no entry, or an
entry whose text or source path has drifted, fails the build. The rules those numbers were produced
under — harness, hardware class, repetitions, rounding, and what disqualifies a measurement — are
in [the performance methodology](methodology.md), and the same lint fails the build if this document
stops linking it: a figure you can re-run but cannot judge is only half auditable. The exception is any figure measured on
the real BTC corpus: that input is a local file the repository does not ship (see
[Ingest](#ingest)), so those figures cannot be reproduced from a clone at all. All were measured on
one developer workstation — treat them as *shape*, not as a specification for your hardware.

### Reads WeftDB optimises specifically

| Operation | WeftDB | Naive full decode | Gain |
|---|---|---|---|
| Point lookup, 100k-row segment | **56 µs** | 2.60 ms | ~46× |
| Point lookup, paged frame | **33 µs** | 279 µs | ~8.5× |
| Batch of 64 instants (one pass vs 64 single lookups) | **67 µs** | 3.57 ms | ~54× |
| 100-row window over 100k rows | **58 µs** | 2.73 ms | ~47× |

*Source: [`weft-physical-type/benches/pointread.rs`](../weft-physical-type/benches/pointread.rs), <!-- claim:pointread-2026-10-08 -->
re-measured 2026-10-08 after the word-wise bit reads and the slicing-by-16 frame CRC.
`source: weft-physical-type/benches/pointread.rs; command: cargo bench -p weft-physical-type --bench pointread; dataset: generated; measured: 2026-10-08; reproducible_from_clone: yes`*
The wins come from skipping the value column entirely until a specific row is needed,
and from resolving regular timestamp columns in closed form.

#### Fan-out (tagged series reads)

Reading across many tagged series from a `SegmentStore` (each series read separately, 1000 rows
per series, 10 reps):

| Series count | Wall time (p50) | Throughput |
|---|---|---|
| 1 | **1.667 ms** | 599,714 pts/s |
| 10 | **6.416 ms** | 1,558,535 pts/s |
| 100 | **35.811 ms** | 2,792,471 pts/s |
| 1000 | **600.215 ms** | 1,666,069 pts/s |

*Source: [`weft-bench/src/fan_out.rs`](../weft-bench/src/fan_out.rs), <!-- claim:fan-out-2026-12-02 -->
measured 2026-12-02 on AMD Ryzen 9 7950X3D (16 cores, 124 GB RAM), release profile (fat LTO,
codegen-units=1), toolchain +1.99.0. Corpus: generated, seed=0x000F_01DA_70FF, 1000 rows per
series, 10 reps.
`command: nice -n 19 ./target/release/weft-bench --fan-out; dataset: generated (1000 rows/series, seed 0x000F_01DA_70FF); measured: 2026-12-02; reproducible_from_clone: yes`*
This is a cost curve for our own engine, not a race against another vendor. The fan-out arm
opens a fresh `SegmentStore`, ingests the seeded multi-series corpus, then reads every series
at each rung, gated on exact row count per series.

### Ingest

Sealing **1M rows** of a real 1-minute financial series into a columnar segment:
**4.57 s — 218,963 rows/sec at 4.22 bytes/point.**

> *This figure predates the six-field provenance rule: its source and command are
> not recoverable from the repository (no bench file or reproduction command is
> recorded). It must be re-measured before being repeated (see
> [`docs/claims-audit.md`](claims-audit.md)).*

That corpus (`database/datasets/btc_1min.csv`, a BTC/USD one-minute series) is a local,
gitignored file, **not distributed with this repository** and not required to build or test —
the suite skips the tests that use it when it is absent, and so do the benches that load it by
default. Every "real BTC" figure in this README comes from it, so none of them can be reproduced <!-- claim:ingest-real-btc -->
from a clone. Whether those numbers are cleared for publication or retired is an open item with
counsel before 1.0 ([1.0 plan, Appendix B](https://basicautomation.io/projects/weftdb/docs/release-plan#appendix-b-human-only-tasks)).
The ingest figure is quoted anyway because a *synthetic* generator materially flatters the
result: on the same workload the generated corpus reports **1.71 bytes/point against the real
4.22**, roughly 2.5× too optimistic. Storage numbers measured on generated data are not reported
as results.

### Reductions

At 500k two-decimal points, hour buckets, correctness-gated
([`weft-bench --downsample`](../weft-bench); re-measured 2026-10-09 on the two-decimal generator, full <!-- claim:reductions-2026-10-09 -->
table under [Compute endpoints](#compute-endpoints)): `avg` takes **4.5 ms (118M points/sec)**;
time-weighted average costs about 5.7× that. Exact `p99` takes **23.5 ms** and the approximate
`sketch_p99` about the same (**18.8 ms**), on real BTC closes too; what the sketch buys is bounded
memory per bucket and mergeability, within its 1% bound.

### Where it doesn't pay off

A deliberately-kept honest result: the **bit-sliced (transposed) value codec** once
measured ~5.7× faster than the linear bit-unpack at the kernel level, but only because
the linear decoder tested one bit at a time. Once that decoder moved to word-wise reads,
the linear layout unpacked *faster* (1.09 vs 1.95 ms per 1 Mi values,
[`benches/bitunpack.rs`](../weft-physical-type/benches/bitunpack.rs)). End to end, the
bit-sliced layout costs +0.08% bytes and reads no faster than the linear codec
([`benches/transposed_read.rs`](../weft-physical-type/benches/transposed_read.rs)), so it
ships **off by default** (and is now behind the `bitsliced-codec` build feature, pending
patent review). A kernel speedup measured against a weak baseline is not a result, and
this README would rather say so than quote the 5.7×.

Exact decimals are not free yet either. Hourly `avg` over 1M real BTC closes (the local corpus
described under [Ingest](#ingest), not in the repository), all three paths proven to produce the
same buckets:

| path | time | vs `f64` |
|---|---|---|
| `f64` loop (lossy baseline) | 2.06 ms | 1× |
| `weft_reduce::reduce_scaled` (exact, on the stored `ScaledI64` mantissas) | **4.26 ms** | ~2.1× |
| `weft_reduce::reduce` (exact, `BigDecimal` points; integer arithmetic inside since 2026-10-09) | 21.0 ms | ~10× |

(Re-measured 2026-10-11 on a heavily loaded box (load average ~200, not pinned), each ratio taken <!-- claim:exact-decimals-2026-10-11 -->
against the `f64` loop in the same criterion run. `reduce_scaled` ran 4.26 and 4.61 ms against `f64`
2.06 and 2.07 ms, i.e. 2.1–2.2×; in the same conditions before that day's change it ran 6.50 and
7.78 ms against 2.08 and 2.54 ms, ~3.1×. The change: the integer accumulator closes time-ordered
buckets into a `Vec` instead of inserting each into a map, builds a bucket's `sum` decimal only when
`sum` is asked for, and sizes the output once. On 2026-10-09 `reduce_scaled` measured 8.99 ms <!-- claim:reduce-scaled-2026-10-09 -->
(criterion pinned to one core, median of nine alternating runs) and on 2026-10-08 13.52 ms. `reduce`
ran 24.1 ms (`f64` 2.08 ms) before the same change reached its points path, 21.0 ms (`f64` 2.09 ms)
after; it was 52.6–53.0 ms before it took the integer path for points that fit, and 60.04 ms on
2026-10-08.)

QuestDB [documents ~2×](https://questdb.com/docs/query/datatypes/decimal/) for its `DECIMAL`; the
integer path is now about level with that on this reduction (a ratio against each engine's own
`DOUBLE`/`f64`, not a cross-engine timing), while the `BigDecimal`-points path still costs ~10×. Before this work the shipped path measured 100.65 ms <!-- claim:decimal-path-before -->
(~43×). Three changes closed most of the gap: integer
accumulation; computing each bucket's `avg` by integer long division that reproduces
`bigdecimal`'s quotient digit for digit; and, for an average that never terminates (most of
them), producing its 100 digits with one `BigUint` multiplication and one division by the
count instead of a digit loop. Per sealed 1M-row segment (decode + six reductions), the
stored-range downsample went from 127.6 ms to 59.7 ms. The server's `GET
/api/v1/storage/{aspect}/downsample` takes the integer path for one-scale `ScaledI64` segments for
every reduction (exact percentiles and time-weighted averages collect their samples from the stored
mantissas, ~1.4× faster per segment for `avg,p99,twa` than before, 2026-10-09)
([`weft-reduce/benches/decimal_tax.rs`](../weft-reduce/benches/decimal_tax.rs), load average ~11).

Three more results from 2026-10-09 where the obvious answer was wrong:

- **The GPU is not the fastest way to interpolate stored data.** Reconstructing ~1M one-second
  points from 100k stored knots end to end (`SegmentStore::interpolate_range_f64`) takes 14.1–16.3
  ms on rayon and 17.0–29.8 ms on the RTX 4070 Ti SUPER; with `BigDecimal` output both spend most
  of their time building a decimal per point
  ([`weftdb/benches/interpolate_range.rs`](../weftdb/benches/interpolate_range.rs)).
- **A spline gap fill is less accurate than a straight line on prices.** On real BTC closes a
  cubic fill's MAE is $55.34 against linear's $49.27 (hourly buckets). On real buoy temperature
  and pressure the spline wins on short outages (~2 h) and loses on day-long ones, with up to 1.9×
  linear's RMSE (`weft-bench --gap-fill --gf-fill cubic`, see [Benchmarking](#benchmarking)).
- **The approximate percentile is not faster than the exact one.** `sketch_p99` once measured
  ~2.6× faster than exact `p99`, but only on the old generator's ~50-digit values; on real-shaped
  decimals the two run level (see [Compute endpoints](#compute-endpoints)).

---

## HTTP API

`weft-server` is the `axum` HTTP surface — Weft-Bench, TSBS-style harnesses, Grafana
and SDKs all drive the engine through it. It carries no vendor-specific dependencies.

**The OpenAPI document is generated from the code.** Every path, method, scope,
admission class and tier comes from the real [`RouteTable`] the router serves. The
committed spec lives at [`compat/openapi/weftdb.json`](../compat/openapi/weftdb.json)
and is checked by the drift gate (`generated_spec_matches_committed_file`) in CI.
Regenerate it at any time:

```bash
weft-server openapi --out compat/openapi/weftdb.json
```

See the [Quickstart](#quickstart) to start it.

Bind address defaults to `127.0.0.1:8080` (`WEFT_SERVER_ADDR` overrides). Setting
`WEFT_SEGMENT_STORE_ROOT` opens a Storage v2 segment store and enables the
`/storage` endpoints (without it they answer `503`, and `GET /ready` reports the
`segment_store` dependency). A store root belongs to one server at a time: the server
holds the root's `LOCK` file while it runs, and a second server pointed at the same
root exits at startup with an error naming the first one's pid and host.

The root's `STORE_FORMAT` file records the store's layout and the oldest layouts a
WeftDB must know to read and to write it (plain JSON; see `weftdb::StoreFormat`), and
`segment_index.db`'s `store_meta` table keeps a copy. The server reads the marker before
it opens any database (a root without one, the copy, before it writes anything), and
refuses a store a newer WeftDB wrote (`IncompatibleLayout`) without changing anything
but `LOCK` and `LOCK.holder`. A store written before the marker existed is layout 1 and
is upgraded in place on first open, through the registered migrations
(`store_migrations` in `segment_index.db` lists those applied); its frames are not
rewritten. A layout-1 store whose index records a frame outside `segments/` (possible
only through the aspect-name traversal of earlier builds) is refused with
`UnsafeLegacyPath`, naming the aspects, before any migration applies or a marker is
written, and nothing is moved: drop or re-seal those aspects with the build that wrote
them first.

While bound to a loopback address, the server only answers requests addressed to a
loopback host: `Host` must be `localhost`, an address in `127.0.0.0/8` or `[::1]`
(anything else is a `403`), and a state-changing request whose `Origin` is not a
loopback origin is a `403`. That keeps web pages from non-loopback origins, open in a
local browser, from driving the server; a page served by another local web server (any
loopback origin, on any port) is still trusted unless authentication is on (`WEFT_KEYS_FILE`,
see [Authentication and TLS](#authentication-and-tls)). Clients that
send no `Origin`, like `curl`, are unaffected. `/health` and `/ready` follow the same
rule, so a health probe must send a loopback `Host` such as `localhost` or `127.0.0.1`,
as every HTTP/1.1 client does; an HTTP/1.0 probe that sends no `Host` gets a `403`, so
configure it to send one or set `WEFT_ALLOW_ANY_HOST=1`. Behind a local reverse
proxy that forwards a different `Host`, set `WEFT_ALLOW_ANY_HOST=1`; a proxy that keeps
`Host: 127.0.0.1` but forwards the `Origin` of a browser UI served from a non-loopback
origin needs it too, or that UI's state-changing requests get a `403`. A non-loopback
bind is not guarded by `Host`/`Origin`; instead it refuses to start without a keys file
(`WEFT_KEYS_FILE`), unless `WEFT_AUTH=disabled` says a gateway in front authenticates. A
non-loopback plaintext bind with keys also needs `WEFT_ALLOW_PLAINTEXT=1`.

### Authentication and TLS

Mint a key with `weft-server keygen --id grafana --role reader --keys-file api-keys.json`: it
prints the key once and appends only its SHA-256 hash (the file is created `0600`). Point
`WEFT_KEYS_FILE` at that file and send the key as `Authorization: Bearer weft_…`. Roles are
cumulative: `reader` (reads and compute), `writer` (+ ingest), `declarer` (+ schema
declarations), `maintainer` (+ maintenance and `/metrics`), `admin` (+ backup and restore
drills). With auth on, only `/health` and `/ready` answer without a key; otherwise the answers
are `401` (no key, or an unknown one), `403` (role too low) and `400 credentials_in_query` (a
key in the URL). `WEFT_AUTH=keys` requires the file, `WEFT_AUTH=disabled` turns auth off
explicitly, and unset means on exactly when a keys file is mounted. While auth is off
implicitly, a request carrying `Forwarded`/`X-Forwarded-*` is refused
`403 proxied_request_requires_auth`. Keys reload on SIGHUP without a restart. Every admin
or mutating operation is recorded in the fsynced append-only audit log — an attempt record
before it runs and an outcome record after, failing closed with `503 audit_unavailable`
when the log cannot be written — and committed ingests, auth denials and daemon panics land
there as `weft_audit` events. `WEFT_AUDIT_FILE` names the file; unset, it is
`<store root>/audit.jsonl`, or `./weft-audit.jsonl` with no store configured.

Set `WEFT_TLS_CERT_FILE` and `WEFT_TLS_KEY_FILE` (a PEM chain and key) to serve TLS
(HTTP/1.1). Naming only one is a startup error. TLS is not authentication: a non-loopback bind
still needs keys.

### Admission and overload

Requests are admitted by class. Probes are never shed. Reads and compute are capped at
`WEFT_QUERY_MAX_INFLIGHT` (beyond it, `503 overloaded` with `Retry-After`). Writes are charged
by body size against `WEFT_INGEST_MAX_INFLIGHT_BYTES`. Maintenance and backup run one at a
time (`409 busy`). The budgets are spent by the process runtime, which the binary builds
explicitly: `WEFT_WORKER_THREADS` sizes its worker pool (unset: one worker per available
core), and the runtime is shut down with a 5-second `shutdown_timeout` once serving, the
task drain and the store's shutdown have finished.

### Service endpoints

| Method & path | Purpose |
|---------------|---------|
| `GET /health` | Liveness. |
| `GET /ready` | Readiness, including the segment-store dependency check. With a store, `poisoned` / `restart_required` report that a segment-index COMMIT failed in a way that may still have committed, so the store refuses writes until the server restarts (reads keep working, and `ready` stays `true`); `poison_reason` says which transaction and error. `disk_refusing` is `true` while the disk guard refuses every ingest and seal (`507 insufficient_storage`; ROB-17) — reads keep working, so `ready` stays `true`, and the byte counts are on `GET /api/v1/storage/headroom`. **Platform note:** the guard measures the filesystem holding the store — `statvfs` on Unix, `GetDiskFreeSpaceExW` on Windows — so `disk_refusing` means the same thing on both; where the OS cannot describe free space it stays `false` and the guard never refuses. |
| `GET /metrics` | Prometheus text exposition — request/error/output counters, ingest counters (`weft_ingest_*`), maintenance-sweep counters (`weft_maintenance_*`: sweeps run, sweeps cancelled, breaker trips, aspects skipped tripped or busy), and **latency histograms** for the compute and storage-ingest paths. |
| `GET /api/v1/version` | **Build and store identity** (FRE-12b). `build` — OS, architecture, libc (`gnu`/`musl`), pointer width, and whether this is a debug or a release build (`debug_assertions`, which is the difference between a slow box and a fast one); plus the target triple the binary was **built** for, the `rustc` that produced it and the commit it came from (with `git_dirty` when that tree carried an uncommitted change), all four captured at compile time because a released box has no toolchain and no checkout to ask. `store` — the store UUID `/ready` also reports, the durability class, the layout numbers (`layout_version`, `min_read_layout`, `min_write_layout`, `last_written_layout`) beside `supported_layout` for this build, plus `writable_by_this_build`, `report_only` and `incompatible_store`; null fields when `WEFT_SEGMENT_STORE_ROOT` is unset. `scope_pin` — the `(database, subject)` this process serves, the one the store's own `STORE_FORMAT` records, whether they agree, and whether `WEFT_STORE_SCOPE_PIN` enforces it. `exit_codes` — the process's whole exit-status table, so a supervisor can look the number it just saw up without shell access. Answered from process state alone: no store read, so it answers while a store is being refused. **It takes a key where one is mounted** (read scope, like every `/api/v1` route): it names layout numbers, the store UUID and the served scope, so it is not part of the anonymous probe surface — `/ready` remains the keyless answer for service, version and store UUID. |
| `GET /debug/profile/current` | Live p50/p95/p99 latency snapshot per instrumented path. |
| `GET /bench/runs` | *Experimental.* The benchmark runs under `WEFT_BENCH_RUNS_DIR`, newest first: run id, path, `schema_version`, `generated_at`, `claim`. `metrics` scope. |
| `GET /bench/runs/{id}` | *Experimental.* One run's EVI-3 manifest, byte for byte; the id is the manifest's SHA-256 (64 lower-case hex), so the response is immutable and carries it as its `ETag`. `404 run_not_found` when no manifest hashes to it. `metrics` scope. |

### Compute endpoints

The flagship interpolation-on-read path and its reduction counterpart. Each
accepts JSON points or an InfluxDB-Line-Protocol body, and each returns **JSON,
CSV, Arrow IPC, or Parquet**:

| Endpoint | Purpose |
|----------|---------|
| `POST /api/v1/interpolate` | Reconstruct an irregular series onto a regular grid (`spline` = `linear` \| `quadratic` \| `cubic` \| polynomial; `resolution` = `nanoseconds`..`years`). Every output point carries a `kind` — `raw` / `interpolated` / `extrapolated` (the open `ValueKind` vocabulary; the tokens are unchanged) — and the envelope names the compute `backend` that produced the values (`cpu` / `parallel` / `gpu`) and whether `auto` fell back from the GPU (`gpu_fallback`). A grid of more than 10,000,000 points (`MAX_INTERPOLATE_OUTPUT_POINTS`, or `WEFT_MAX_INTERPOLATE_POINTS`) is refused with `422 result_too_large` before anything is computed; split larger ranges across requests. The response's `spline` is the method that ran: with fewer distinct timestamps than the requested method needs (cubic 4, quadratic 3, polynomial degree + 1) it is the simpler method splimes stepped down to. |
| `POST /api/v1/interpolate/point` | Evaluate the reconstructed signal at a single instant, labelled raw/interpolated/extrapolated. |
| `POST /api/v1/downsample` | Reduce samples into epoch-grid-aligned buckets — `min`/`max`/`avg`/`sum`/`first`/`last`, nearest-rank percentiles `p50`/`p90`/`p95`/`p99`, the three **time-weighted averages** (`twa`, LOCF dwell-weighting, for change-only sensors; `twa_linear`, trapezoidal `Σ½(vᵢ+vᵢ₊₁)Δtᵢ/ΣΔtᵢ`, for irregularly-sampled continuous signals; `twa_bucket_end`, LOCF that additionally carries the bucket's last sample to its grid end — `twa` gives that sample no weight, so a sensor reporting `0` then `100` a minute into an hour bucket reads `twa`=0 but `twa_bucket_end`=98.33), and the **approximate `sketch_p50`/`p90`/`p95`/`p99`** (see below); all reductions computed in `BigDecimal` by the shared [`weft-reduce`](../weft-reduce) crate. Aliases: `median`→`p50`, `time_weighted_avg`/`twa_locf`→`twa`, `time_weighted_avg_linear`→`twa_linear`, `twa_locf_end`→`twa_bucket_end`, `sketch_median`→`sketch_p50`. Only non-empty buckets are emitted, unless the body names a **`fill`** (`null`, `prev`/`locf`, `linear`, `quadratic`, `cubic`, or a constant): then every grid step between the bounds is emitted, a synthesized one with `count: 0` (so it is never passed off as measured), a reduction its method leaves without a value missing from the JSON, an empty CSV cell and an Arrow/Parquet null, and a grid of more than 10M buckets refused with `400`. A **`width`** (`5s`, `15m`, `6h`) buckets by a whole number of steps instead of `resolution`'s one, epoch-aligned, every reduction exact (the unit's buckets merged); `resolution` then reports it (`"5 seconds"`). The ILP sibling takes both as `?fill=` and `?resolution=15m`. The JSON body's `aggregations` reads the same spellings through the same parser as `?agg=`, exact-case: every name is lowercase, as in a response, so a name in the response can be sent back unchanged. `Min` or `MEDIAN` is a `400` that names the token. The bare lowercase names (`twalinear`, `sketchp99`) are still accepted. |
| `POST /api/v1/{interpolate,downsample}/ilp` | The same, fed an ILP `text/plain` body (the TSBS/InfluxDB/QuestDB wire format); `field`, `precision` (`ns`/`us`/`ms`/`s`), and the compute knobs are query parameters. `interpolation=` is accepted as an alias for `spline=` (the canonical `spline` wins if both are given). |
| `POST /api/v1/{interpolate,downsample}/{csv,arrow,parquet}` and `…/ilp/{csv,arrow,parquet}` | The same computations with CSV (`text/csv`), Arrow IPC stream, or Parquet output — so a harness feeding line protocol pulls results in any of the four formats. |

**What the reductions cost.** Measured on the shipped harness (500k points at 1 s, 5 reps, hour
buckets, correctness PASS throughout — `weft-bench --downsample --ds-points 500000 --ds-bucket h
--ds-aggs <agg> --ds-decimals <2|full>`; 2026-10-09, load average ~12–14, both generators back to
back). Since 2026-10-09 the generator rounds its values to two decimal places, like the prices in the
real corpus (`--ds-decimals`, default 2). Before, it kept each float's exact binary expansion (~50
significant digits, now `--ds-decimals full`), which made every `BigDecimal` operation expensive and
the published figures a pessimistic bound. The check: on 1M points, hourly `avg,p99,twa`, the
two-decimal generator (60 s stride) reduces at **5.10M points/sec**, **real** BTC/USD one-minute
closes at **4.49M points/sec** (`--ds-csv database/datasets/btc_1min.csv --csv-value-col 4 --csv-skip
3000000`, the local corpus described under [Ingest](#ingest), not distributed with the repository),
and the old generator at **0.61M points/sec**, 7.3× slower than real data:

| reduction | p50 (two decimals) | throughput | p50 (`full`, the pre-2026-10 generator) | throughput | note |
|---|---|---|---|---|---|
| `avg` | 4.46 ms | 118,238,781 points/sec | 187.5 ms | 2,686,264 points/sec | the streaming baseline — no bucket materialized |
| `twa` | 25.44 ms | 16,659,311 points/sec | 240.8 ms | 2,045,708 points/sec | 5.7× the streaming cost: dwell-weighting needs the time-ordered samples |
| `twa_bucket_end` | 24.40 ms | 17,340,324 points/sec | 241.4 ms | 2,045,536 points/sec | within noise of `twa` — one extra weight, effectively free |
| `twa_linear` | 68.76 ms | 6,919,376 points/sec | 313.5 ms | 1,578,596 points/sec | 2.7× `twa`: an extra `BigDecimal` add + divide per interval for the trapezoidal mean |
| `p99` (exact) | 23.46 ms | 20,871,526 points/sec | 391.0 ms | 1,271,820 points/sec | collects each bucket and selects the rank in linear time |
| `sketch_p99` | 18.79 ms | 25,871,740 points/sec | 280.1 ms | 1,785,661 points/sec | streams into a DDSketch; see below |

(Re-measured 2026-10-09 after `reduce` started taking the integer path for values that fit <!-- claim:serve-reduce-2026-10-09 -->
`i64` mantissas at a common scale; the two-decimal series does, the `full` one does not. The
same day's earlier figures, before that change: `avg` 14.4 ms, `twa` 49.0, `twa_linear` 99.3,
`p99` 31.5 (57.9 before the selection change), `sketch_p99` 30.3 (59.7 before the `f64` fast
path).)

These time `weft_reduce::reduce` over `BigDecimal` points, the path `POST /api/v1/downsample` takes.
Since 2026-10-09 `reduce` itself compares and sums on integers whenever every value fits an `i64`
mantissa at the series' largest scale, with a result identical in value and representation
(min, max, first, last and collected samples are the original values; each bucket's sum carries its
own largest scale); on 1M real BTC closes, hourly `avg` went from 52.4 to 21.6–22.3 ms, `sketch_p99` <!-- claim:serve-avg-before-after -->
from 71.0 to 42.3–42.9 ms (35.4–36.2 ms once the sketch also skips the logarithm for a value in the
previous value's bucket) and `avg,p99,twa` from 171.4 to 141.3–142.9 ms (two runs each). A stored
`ScaledI64` aspect goes further, straight from the stored mantissas (`reduce_partial_scaled`, see
[Where it doesn't pay off](#where-it-doesnt-pay-off) for the decimal tax), which `--ds-scaled` times on
the same series, gated on an identical result (10 reps, load average ~24): hourly `avg` over the 500k
two-decimal points **0.58 ms**, over 1M real BTC closes **6.4 ms**; the six streaming reductions <!-- claim:interp-latency -->
7.6 ms, `sketch_p99` 22.3 ms (17.9–18.9 ms with the bucket cache, three runs at load average ~33)
and `avg,p99,twa` 109.0 ms on the real series (`weft-bench --downsample --ds-scaled …`).

Since 2026-10-11 the time-weighted averages run on integers too: `twa`, `twa_linear` and
`twa_bucket_end` over samples whose mantissas fit `i64` at scales up to 17 (mixed scales included,
as decimal text has them) reproduce the `BigDecimal` loop's result digit for digit and scale for
scale, and only the rest take the `BigDecimal` loop. On the same 1M real closes, hourly (17,477
buckets), against the morning's build in alternating runs at load average ~210, all PASS:
`avg,p99,twa` 150 → 55–58 ms on points and 119 → 38 ms on stored mantissas (`--ds-scaled`);
`twa_linear` 223–229 → 71–82 ms and 160–170 → 42–54 ms. The gain is mostly the per-bucket
100-digit division, so it shrinks with fewer, larger buckets: on the 500k-point table series above
(139 hourly buckets) `twa` and `twa_bucket_end` run level (22–25 ms both builds) and `twa_linear`
78 → 53 ms.

**Exact vs sketch percentiles — which to ask for.** The `p50`/`p90`/`p95`/`p99` reductions are
*exact* nearest-rank: they return an actual observed `BigDecimal` from the bucket, but they
materialize and sort the whole bucket, and two buckets' results cannot be combined. The
`sketch_p50`/`p90`/`p95`/`p99` reductions instead stream every value into a
[DDSketch](https://dl.acm.org/doi/10.14778/3352063.3352135) — a **1% relative-error** bound
(`weft_reduce::SKETCH_ALPHA`), **bounded memory** regardless of bucket size (values fold in as they
arrive; `SKETCH_MAX_BINS` caps the store absolutely), and an **exactly mergeable** structure, so a
p99 can be computed over a large or streaming bucket. **Speed is not the reason to choose it.** On the
shipped harness (10 reps, correctness PASS, 2026-10-09) the two run level: p50 **21.3 ms** exact vs
**18.8 ms** sketch on two-decimal values (500k points, hourly), and **43.4 ms** vs **41.2 ms** on 1M
real BTC closes (hourly), where values carry up to eight decimal places (`weft-bench --downsample
--ds-aggs p99` vs `--ds-aggs sketch_p99`, with `--ds-csv` for the real series). The exact percentile selects its rank in linear time over borrowed
values, cloning only the result. The sketch converts a value with at most 15–16 significant digits
and at most 22 decimal places to `f64` by one division, which is provably the same `f64` as
`bigdecimal`'s `to_f64` (tested bit for bit); before that change `sketch_p99` took 63.8 ms here. The
~2.6× sketch advantage once quoted (327 vs 852 ms) was measured on the old generator's ~50-digit <!-- claim:sketch-claim-corrected -->
values, when the exact path also cloned and fully sorted every bucket.

The approximation is **declared, never silent** — WeftDB's precision principle. The sketch shares the
exact percentiles' **nearest-rank convention** (`⌈q·n⌉`), so `sketch_p*` and `p*` name the same
sample at *every* bucket size and the sketch is always within the 1% bound of the exact answer —
the two are substitutable. (DDSketch's reference rank is `⌊q·(n-1)⌋`, which on a small bucket picks
a different sample; WeftDB deliberately does not inherit that.) The exact percentiles remain the
default and cost nothing on a small bucket, so prefer them there; reach for a sketch when a bucket
is too large to materialize or the result must merge.

```sh
curl -s -X POST http://127.0.0.1:8080/api/v1/interpolate \
  -H 'content-type: application/json' \
  -d '{
        "spline": "linear",
        "resolution": "seconds",
        "points": [
          { "timestamp": "1970-01-01T00:00:00Z", "value": 0.0 },
          { "timestamp": "1970-01-01T00:01:00Z", "value": 60.0 }
        ]
      }'
```

```sh
printf 'cpu,host=a load=0 1000000000\ncpu,host=a load=60 1000000060\n' | \
  curl -s -X POST \
    'http://127.0.0.1:8080/api/v1/interpolate/ilp?field=load&precision=s&spline=linear&resolution=seconds' \
    -H 'content-type: text/plain' --data-binary @-
```

Malformed payloads, unknown tokens, fewer than two usable points, or a zero-span
series return `400`. Every refusal, on every route, has one JSON shape:
`{"error": "<sentence>", "code": "<stable code>", "request_id": "<id>"}`, plus `details`,
`limit` or `committed` where they apply; `request_id` matches the `x-request-id` header.
Match on `code`, not on the sentence. A `5xx` names only its condition; the cause goes to the
server log.

**Numeric boundary:** the compute endpoints' wire values are `f64` — the
documented transport boundary (the logical `BigDecimal` is narrowed only at the
HTTP edge, and the columnar value columns are honestly typed `Float64` — no false
precision). The **storage** endpoints below are lossless.

### Storage endpoints (Storage v2 over HTTP)

Catalog management, ingest, and stored-range reads against the `.weftseg` segment
store. The no-silent-downcast guarantee holds end to end: a value unrepresentable
under the declared encoding/tolerance is rejected `422 value_not_representable` (with
`details.max_abs_error` and `details.tolerance`); a batch that is itself malformed stays `400`.

| Endpoint | Purpose |
|----------|---------|
| `POST /api/v1/storage/aspects` | **Declare** an aspect's schema — physical encoding, value tolerance, timestamp unit. Declarations are immutable once made: re-declaring the identical schema is a no-op, widening the value encoding to `bigdecimal_text` (tolerance and unit unchanged) is accepted, and any other re-declaration is a `409 schema_conflict`. A `scale` is required for `scaled_i64`/`scaled_i128` and refused for every other encoding. An optional `upsert_keys` list (Phase 4.6) names `"timestamp"` exactly once plus tag keys, for example `["timestamp", "host"]`: every ingested row's tags must then fall inside those keys (a tag outside them is `400 invalid_tag`, `details.tag` naming it, `details.reason` `not an upsert key`), so two writes at one timestamp with the same keyed tags are one row, the newer winning. Omitted, the identity is the timestamp and the full tag set, as before. The keys take part in the declaration's equality: re-declaring with other keys, or without them where they were declared, is a `409 schema_conflict`. A list without `timestamp`, or with a key outside the tag grammar, is a `400`. The declare response and `GET /api/v1/storage/{aspect}/schema` carry `upsert_keys` (`"timestamp"` first) when the aspect declares them; `GET …/aspects` leaves it out. `value` is never an upsert key, and dedup cannot be turned off. The name also names the aspect's files on disk, so it must be at most 160 bytes with no `/`, `\`, control characters, bidirectional controls, line separators or invisible formatting characters (the zero-width joiner and non-joiner are allowed), leading `.`, trailing `.` or space, and must not be a Windows device name (`CON`, `NUL`, `COM1`, …, also with an extension or a `:` suffix, as in `nul:x`); a server running on Windows also refuses `<`, `>`, `:`, `"`, `|`, `?` and `*`. Anything else is a `400`. |
| `GET /api/v1/storage/aspects` · `…/{aspect}/schema` · `…/catalog` | List declared schemas; read one aspect's schema (the full declaration, the fixed-point `scale` included); report the store's `(database, subject)` scope + registered hierarchy. |
| `POST /api/v1/storage/{aspect}/points` | Ingest a JSON batch (dense or nullable; single-block or paged via `rows_per_page`). Set `require_sorted` to reject an out-of-order batch (`400`, naming the first backwards row) instead of sealing it. Every ingest response reports `time_sorted` (whether the sealed segment stored in monotonic order). A `NaN` or infinite value is a `400 not_finite`, never a null — see [ingest limits](#ingest-limits). |
| `POST /api/v1/storage/{aspect}/{ilp,parquet,csv}` | Ingest an ILP payload, a Parquet file, or CSV rows into a declared aspect — all sealing through the same schema-enforced path, and all honouring `require_sorted` (query param) + reporting `time_sorted`. All four formats refuse a `NaN` or infinite value the same way (`400 not_finite`) and share the two size ceilings in [ingest limits](#ingest-limits). |
| Tags on ingest (TAG-11) · `"tags"` (JSON) · `?tag.<key>=<value>` (CSV, Parquet) · `?measurement=` (ILP, **required**) | Each ingest request writes **one series**. JSON: an optional `"tags": {"host": "a"}` object; absent, `null` or `{}` is the untagged series. CSV and Parquet: `tag.<key>=<value>` query parameters (no `tag.*` parameter is the untagged series; `tag_match` is a read option and is `400 bad_request` here). ILP: `measurement=` selects the records sealed (others are skipped) and their own tags name the series; records of that measurement carrying `field` with two different tag sets are `400 ambiguous_series` — split the payload per series. A repeated key (in the JSON object or the query), a reserved `__` key, an empty value, more than 16 tags, or a key or value outside the tag grammar is `400 invalid_tag` (`details.tag` names the key). An ingest that would register a new series beyond `WEFT_MAX_SERIES_PER_ASPECT` is `400 series_limit`; series already registered stay writable and the untagged series never counts. Every ingest response carries `series_id` (`0` untagged; otherwise the id the aspect's catalog assigned when the series was first written) and `tags` (`{}` untagged). Read a tagged series back with the `tag.*` selector below. |
| `GET /api/v1/storage/{aspect}/range` · `…/value-range` | Stream a stored time window / value band as **Arrow IPC** (`application/vnd.apache.arrow.stream`). A window wider than `WEFT_MAX_READ_ROWS` is `422 result_too_large`. |
| `GET …/range.parquet` · `…/value-range.parquet` | The same windows as **Parquet** files. |
| `GET …/range.csv` · `…/value-range.csv` | The same windows as **CSV** (lossless decimal-text values; empty field = null). |
| `GET /api/v1/storage/{aspect}/points` · `…/value-points` | Lossless JSON reads with declarative pagination — `offset`/`limit` (+ `take` and 1-based `page` aliases), with `total`/`count`/`offset` in the body. A read naming **no** page size gets 10,000 rows (or `WEFT_MAX_PAGE_ROWS`, if the operator set it lower), not the whole window, and `limit` is capped: over `WEFT_MAX_PAGE_ROWS` (the page) or `WEFT_MAX_READ_ROWS` (the window) is `422 result_too_large` naming the limit. For stable forward iteration the body also carries an opaque **`next_cursor`** while rows remain; a client re-issues with `?cursor=<token>` (supersedes `offset`/`page`; malformed → `400`) until it is absent. |
| `GET /api/v1/storage/{aspect}/at?t=` | **Single-instant point lookup**: the present value at exactly `t` (lossless decimal text) or a `found:false` miss. An **order-signal-driven read planner** resolves each candidate segment with its persisted `time_sorted` flag — binary search on a sorted segment, linear scan only on an out-of-order one — after pruning the index to the files spanning `t`. |
| `GET /api/v1/storage/{aspect}/at-multi?t=,,` | **Batch point lookup**: a comma-separated list of instants — at most `WEFT_MAX_AT_MULTI_INSTANTS`, over it `422 result_too_large` before a segment opens — resolved in one pass (`points:[{timestamp,value,found}]` in query order). The index is pruned once by the batch's whole span and each segment's timestamp column decoded once for the whole batch, so `N` instants sharing a segment cost one decode, not `N`. |
| `GET /api/v1/storage/{aspect}/interpolate?start=&end=&resolution=&spline=&margin=` | **Interpolation on read over stored data** — the same splimes reconstruction as `POST /api/v1/interpolate` (above), but over the aspect's **persisted samples** instead of a request-supplied series. `start`/`end` (required, inclusive, in the aspect's declared unit) bound a regular grid at `resolution` (default `minutes`) anchored at `start`; `spline` is `linear`, `quadratic` or `cubic` (default). The knots are the stored samples in `[start − margin, end + margin]`, so a spline near either edge sees the samples just outside the window; `margin` (aspect units, ≥ 0) defaults to `end − start`. Each point carries its `kind` (`raw`, `interpolated`, `extrapolated`). Values are `f64` (the library's `interpolate_range_f64`; a `raw` point is the stored value rounded to the nearest `f64`); timestamps are RFC 3339 in JSON/CSV and nanosecond epochs in Arrow/Parquet. Bounded: a grid over `WEFT_MAX_INTERPOLATE_POINTS` (default 10M) is refused before any read, and a read window over 4 Mi stored rows (`weftdb::interpolate_range::MAX_KNOTS`), both `422 result_too_large` with `limit`; a window with no stored sample is `400`. The JSON body also reports the `backend` splimes ran on (`Auto` picks the GPU only above the startup calibration's measured thresholds). `…/interpolate.csv` · `…/interpolate.arrow` · `…/interpolate.parquet` serve the same series in the compute endpoints' layouts. `read` scope. Traced as an `interpolate.range` span. |
| `GET`·`POST /api/v1/storage/{aspect}/downsample?start=&end=&resolution=&agg=` | **Stored-range downsample** — the same reduction set as `POST /api/v1/downsample` (above), but over the aspect's **persisted segments** instead of a request-supplied series, so a client aggregates a large stored range without fetching it. **Bounded memory**: the index is pruned by time and each surviving segment folds into its own mergeable partial reduction, merged once — only one segment's rows are ever resident, so a range far larger than RAM reduces, and with a `sketch_p*` the per-bucket state is bounded too. Omitted bounds span all stored history. The grid is capped at `WEFT_MAX_DOWNSAMPLE_BUCKETS` buckets (`422 result_too_large`) — counted from the request's own bounds when it names both, from the grid actually produced otherwise. `?fill=` and a width as `?resolution=` (`15m`) work as on the compute endpoint; a fill's grid runs between the given bounds, or the stored data's first and last buckets without them. `…/downsample.csv` · `…/downsample.arrow` · `…/downsample.parquet` serve the identical reduction in the compute endpoints' columnar formats. Traced as a `downsample.range` stage span. The pruned segments are reduced **concurrently**: measured **4.69× faster** than the sequential fold (16 segments over 200k rows, 39.88 ms → 8.50 ms; `sketch_p99` 49.49 ms → 9.42 ms, **5.25×**) — see [`weftdb/benches/downsample_range.rs`](../weftdb/benches/downsample_range.rs). A single pruned segment takes an inline fast path (concurrency there costs more than it buys). **Materialized partials (opt-in):** with `WEFT_SEGMENT_PARTIAL_BASE` set, each segment carries a `.weftpart` partial-reduction sidecar written at seal (a sealed segment is immutable, so its partial never goes stale), and a downsample of the bounded reductions (`min`/`max`/`avg`/`sum`/`first`/`last` + `sketch_p*`) **merges the stored partials instead of decoding the value column** — measured **3.2× faster** (16 segments / 200k rows, 8.39 ms → 2.60 ms, non-overlapping CIs) and re-keyed to any coarser nesting resolution (minutes→hours→days) with no decode. **Rollup tiers (opt-in):** `WEFT_SEGMENT_PARTIAL_TIERS` materializes coarser tiers beside the base (e.g. `hours,days`), each re-keyed from the tier below, so a coarse query folds the coarsest matching tier instead of the whole fine base — the in-storage analogue of TimescaleDB's hierarchical continuous aggregates. Measured **~1.16×** on a DAY query over a MINUTES base (16 segments / 200k rows, 7.30 ms → 6.30 ms, non-overlapping CIs). The win **grows with the base-bucket count per segment**, and that scaling is now measured rather than asserted: holding rows and segments fixed while widening the sample stride (so only the base buckets per segment change) gives **1.15× at ~208 base buckets → 1.27× at ~3125 → 1.38× at ~12500** (`bench_tiered_span`). Honest read: the win is real and climbs, but a ~60× increase in base buckets buys only 1.15×→1.38×, so the elided re-key is not the dominant cost and the tiers' extra `.weftpart` bytes should be weighed against it — see [`weftdb/benches/downsample_range.rs`](../weftdb/benches/downsample_range.rs). A reconcile/split/squash regenerates the sidecar (tiers and all) so the acceleration survives a rewrite. |
| `?tag.<key>=<value>` · `?tag_match=subset` on every stored read above (`range`, `points`, `value-range`, `value-points`, `at`, `at-multi`, `downsample`, in every format) | **Series selector** (TAG-10). Each read targets exactly one series of the aspect. With no `tag.*` parameter it reads the untagged series, as before. `tag.host=a&tag.dc=x` reads the series whose tags are exactly `{host=a, dc=x}`; `tag_match=subset` relaxes that to any series carrying those tags (others allowed); `tag.<key>=` with an empty value requires the tag to be absent. A selector that matches no series reads empty (`200`); one that matches two or more is `400 ambiguous_series`. A repeated `tag.<key>`, a key or value outside the tag grammar, a reserved `__` key, or more than 16 matchers is `400 invalid_tag` (with `details.tag`, or `details: {count, limit}` for too many matchers); any other unknown parameter is still `400 bad_request`. The JSON bodies (`points`, `value-points`, `at`, `at-multi`, `downsample`) carry `tags`: `{}` for the untagged series, the series' tags for a tagged one, `null` when nothing matched. A `cursor` is not bound to the selector yet (ROB-15). |

> **Which read answers "the current value"?** A **time** read (`/range`, `/points`, `at`, `at-multi`) answers each instant once with its newest value across overlapping sealed segments (last-writer-wins). A **value-band** read (`/value-range`, `/value-range.csv`, `/value-range.parquet`, `/value-points`, and Arrow Flight `Read::Value`) is a **raw scan**: it returns every stored row whose value is in `[lo,hi]` in segment-seal then in-segment order and does **not** fold overlapping segments, so an instant a later write superseded still appears once per superseded copy. Point/time-range reads answer "the current value"; the value band answers "all raw observations."

| `POST /api/v1/storage/{aspect}/reconcile` | **Reconciliation pass** (`mode` in the response). Default (intra-segment): rewrite every out-of-order segment of the aspect into a time-sorted one in place. `?threshold=N` gates it on `unsorted_segments >= N` (QuestDB-style split-count trigger). `?hot_cold=true` reconciles cold segments but defers the hot tail until the backlog reaches the threshold. `?overlaps=true` instead runs the **cross-segment overlap merge** (newer-wins) — `reconciled` is then the number of segments merged away, and `?split_min_bytes=N` makes that merge **split-not-rewrite** (carve off a dominant cold prefix instead of rewriting the whole component). Returns `triggered`/`reconciled`/`cold_reconciled`/`hot_reconciled` and the post-pass `unsorted_segments` + `overlapping_segments`. Maintenance operations on one aspect take turns: while another one holds the aspect (a daemon pass), the request waits up to 30 s, then answers **`409 Conflict`** without touching the aspect; retry. Only one maintenance or backup request runs at a time across the server: a second one arriving meanwhile is refused at once with `409 busy` and `Retry-After`. With `WEFT_MAINTENANCE_MAX_OUTPUT_BYTES` set (ROB-20), an overlaps merge whose segments total more than that ceiling is refused **before the group is read**: `503 over_budget` with `details.budget_bytes` and `details.planned_bytes`, no `Retry-After`, nothing written and the aspect keeping the segments it had — the same call fails identically until the ceiling moves, so the way through it is `?split_min_bytes=N` (split-not-rewrite) or a larger ceiling. |
| `POST /api/v1/storage/{aspect}/squash` | **Squash** the aspect's segments into one (newer-wins), bounding split-path fragmentation. `?max_segments=N` gates it (squash only when the count exceeds `N`). Returns `triggered`/`removed`/`segment_count`. Waits for a busy aspect and answers `409` as `reconcile` does. |
| `POST /api/v1/storage/{aspect}/compact?target_rows=N` | **Size-targeted compaction** — coalesce the aspect's segments toward ~`N` rows per segment (leaving already-large segments untouched), holding fragmentation near the read-optimal size rather than folding to one (which `squash` does). Motivated by the `downsample_range` knee (one giant segment reads slower than several mid-sized ones). `target_rows` is required (absent → `400`). Returns `removed`/`segment_count`. The manual counterpart of the `WEFT_COMPACT_TARGET_ROWS` daemon pass. Waits for a busy aspect and answers `409` as `reconcile` does. |
| `POST /api/v1/storage/{aspect}/split?segment=N&at=E` | **Manual segment split** — carve a segment at a timestamp boundary into a prefix (original id) and a suffix (fresh id). Rows strictly before `at` stay in the prefix; rows at or after `at` become the suffix. Returns `split` (whether a new segment was created) and `suffix_id` (absent when the split was a no-op because every row fell on one side of the boundary). Needs the `maintain` scope. |
| `POST /api/v1/storage/reconcile` | **Store-wide reconciliation sweep** across every declared aspect: threshold (default), `?hot_cold=true`, or `?overlaps=true` (+ `?split_min_bytes=N` for split-not-rewrite). Returns `mode`, `aspects_scanned` / `aspects_reconciled` / `segments_reconciled` (+ cold/hot split), the post-sweep store-wide `unsorted_segments` + `overlapping_segments`, and **`failed`**: a `[{aspect, error}]` list of the aspects whose pass failed (empty on a clean sweep), plus **`tripped`**: the aspects the sweep did not attempt because their per-aspect maintenance circuit breaker is tripped (ROB-19; see `WEFT_MAINTENANCE_BREAKER_FAILURES`). A failing aspect (e.g. a torn or truncated frame) no longer aborts the sweep: every other aspect is still swept and the response is `200`, so check `failed` to tell a partial sweep from a clean one (earlier versions returned `500` at the first failing aspect and left every aspect after it in name order unswept). A maintenance output-budget refusal (`WEFT_MAINTENANCE_MAX_OUTPUT_BYTES`, ROB-20) reaches this route the same way — as one aspect's `failed` entry carrying the byte counts in its error text, not as the sweep's status; the status form (`503 over_budget`) is what the per-aspect route answers. Only an unreadable aspect list is still a `500`. An aspect another maintenance operation holds is waited for (30 s in all, across the sweep); if some are still held then, the others are swept and the answer is **`409 Conflict`** naming the held ones. (The background daemon never waits: it skips a busy aspect until its next tick.) The manual counterpart to the background reconcile daemon (`WEFT_RECONCILE_INTERVAL_SECS` / `WEFT_RECONCILE_THRESHOLD` / `WEFT_RECONCILE_HOT_COLD` / `WEFT_RECONCILE_OVERLAPS` / `WEFT_RECONCILE_SPLIT_MIN_BYTES` / `WEFT_RECONCILE_MAX_SPLITS`). |
| `POST /api/v1/storage/backup` | **Online control-plane backup** (Phase 7.4) — snapshot the store's four control-plane DBs (`segment_index`/`metadata`/`aspect_catalog`/`catalog`) to fresh files via Turso's stable `VACUUM INTO`. Lands in `<base>/<label>` where `<base>` is `WEFT_BACKUP_DIR` or `<store_root>/backups` and `<label>` is a traversal-guarded `?label=` (`[A-Za-z0-9][A-Za-z0-9._-]{0,99}`: 1 to 100 letters, digits, `.`, `_` or `-`, starting with a letter or digit and not ending with `.`) or, without one, a generated `manual-<unix_millis>`. The `backup-<digits>` form is reserved for the backup daemon (retention counts and prunes exactly those names), so a `?label=` in that form is a `400`, and no snapshot taken through this endpoint is ever pruned by retention. **`?verify=source\|snapshot`** picks the verification: `source` (the default) cross-checks each copy's user-table set + row counts against the live control plane — the strongest check, but it assumes a **quiescent** store; `snapshot` verifies each copy on its own terms (it reopens and **fully scans every row of every table**) without re-reading the source, which is what an **online** backup taken while ingest continues needs. An unknown token → `400`. Returns per-DB `{name, tables, rows, bytes}` + `total_rows`/`total_bytes` + the `verify` mode that ran + `duration_ms` for the snapshot and its verification (EVI-25). The backup is built in a `.partial-*` directory beside its label and appears under the label, with a `MANIFEST.json`, only once complete and durable. A label outside that grammar → `400` (the grammar also keeps out `.partial-*`, `.deleting-*` and `.restore-drill-*`, the names of unfinished backups, prunes and drills); an existing target dir → `409` with `"code": "already_exists"`; no store → `503`. Control plane only — the `.weftseg` measurement frames are not part of this backup (hard-constraint #3). |
| `POST /api/v1/storage/fsck` · `GET …/quarantine[?aspect=]` · `POST …/quarantine/purge-expired` · `POST …/quarantine/{aspect}/{id}/{gen}/release` · `…/purge` | **Recovery and quarantine.** Startup recovery sets damaged frames aside under `segments/quarantine/` instead of serving them; `fsck` runs the same pass on demand. `quarantine` lists the records (one aspect with `?aspect=`), `release` puts a quarantined segment back into reads as recorded, `purge` deletes one record and its file, and `purge-expired` removes corrupt records past their TTL (suspect records are purged only by hand). An unknown record is a `404`. Needs the `maintainer` role when auth is on. |
| `POST /api/v1/storage/restore/drill?label=<backup>` | **Restore drill** (Phase 7.4) — rehearse restoring a backup *on a running server*, so an operator can answer "is my backup actually restorable?" without risking anything. Restores the named backup into a throwaway directory beside the backups, verifies every restored database at its destination (it opens, and every row of every table reads), returns per-DB `{name, tables, rows, bytes}` + `total_rows`/`total_bytes`/`restorable` + `duration_ms` for the rehearsal restore (EVI-25), then deletes the rehearsal copy (`cleanup_error` says why, if it could not; it is `null` otherwise). **Non-destructive by construction** — it cannot touch the live store, and restoring *over* a live control plane is deliberately not offered (the library primitive refuses to clobber; pointing `WEFT_SEGMENT_STORE_ROOT` at a restored copy is a deployment decision, not an HTTP call). Unknown backup → `404`; a label outside the backup label grammar (so also traversal and the staging names `.partial-*`, `.deleting-*`, `.restore-drill-*`) → `400`, while a daemon snapshot's `backup-<digits>` is accepted, since a drill only reads it; a rehearsal directory already taken by a drill started in the same millisecond → `409` with `"code": "already_exists"` (retry; nothing was restored or removed); a backup that will not restore → `500` carrying the failure, which is a failed drill rather than a server bug. |
| `GET /api/v1/storage/{aspect}/stats` · `…/storage/stats` | Materialized per-aspect and store-wide rollups, including the realized **bytes/point** (the north-star cost term), an `unsorted_segments` order-health count (segments that would force a linear scan on a point lookup), and an `overlapping_segments` count (time-overlapping segments — the cross-segment order-health signal, computed by an index scan). Rollup fields are served from the control plane without opening a segment. |
| `GET /api/v1/storage/{aspect}/series` | **Resolve a series selector** (B-REST-4, #881): the `tag.<key>=<value>` matchers plus `tag_match=exact\|subset` pick exactly one series, and the answer carries its `series_id` and stored `tags`. A selector matching nothing answers `200` with `series_id: null` and `tags: null` — the absence of a series is not an error; a selector matching two or more is the `400 ambiguous_series` every other selector-bearing read can return. Use it before a write to learn whether a series already exists, and to read back the tags of an id you already hold. Reuses the same selector grammar as the stored reads (at most 16 matchers; a repeated key is `400 invalid_tag`). |
| `GET /api/v1/storage/headroom` *(experimental, `metrics` scope)* | **Disk headroom** (ROB-17): `total_bytes` and `available_bytes` of the filesystem holding the store, the `reserve_bytes` every ingest or seal must leave (`WEFT_DISK_RESERVE_BYTES`), `writable_bytes` (available minus reserve, floored at 0) and `refusing` (the guard refuses every write now). The same numbers are the `weft_disk_total_bytes`, `weft_disk_available_bytes`, `weft_disk_reserve_bytes` and `weft_disk_writable_bytes` gauges on `/metrics`, with `weft_disk_guard_refusing` (`1` while every write is refused). An ingest or seal that would leave less than the reserve is refused `507 insufficient_storage` before any frame is written, and is not recorded against its `Idempotency-Key`, so the same request succeeds once there is room. Maintenance (compaction, reconciliation) is not guarded: it is how a store gets space back. |

Every stored read is bounded (ROB-12, decision 12), so a mistaken request shape costs a
refusal instead of a scan of the whole store:

| Ceiling | Default | What it bounds |
|---------|---------|----------------|
| `WEFT_MAX_PAGE_ROWS` | 100,000 rows | one `limit`/`take` on `…/points` and `…/value-points`. A paginated read naming **no** page size gets **10,000** rows and continues with `next_cursor` — the default is part of the API contract, so a client that wants a whole window pages instead of asking for it. Lowering this ceiling caps that default too; it cannot raise it. |
| `WEFT_MAX_READ_ROWS` | 5,000,000 rows | the whole window one `…/points`, `…/value-points`, `…/range*` or `…/value-range*` request asks the server to materialize. Paging is not a way around it: the store materializes the window a read names, ceiling or no ceiling, so reading past a window this wide means raising the ceiling. |
| `WEFT_MAX_DOWNSAMPLE_BUCKETS` | 1,000,000 buckets | one `…/downsample*` response — refused from the request's own bounds when it names both, since a window naming neither is as wide as the stored history and its grid is only known once produced. |
| `WEFT_MAX_AT_MULTI_INSTANTS` | 10,000 instants | one `…/at-multi` batch, counted on the parsed list before any segment opens. |
| `WEFT_READ_TIMEOUT_SECS` | 30 s | how long the server waits for one stored read before `504 query_timeout`. It bounds the **wait**, not the work: a read already handed to a blocking thread runs to completion, which is what makes the row ceilings honest rather than illusory. |

Over a row, bucket or instant ceiling the answer is **`422 result_too_large`** carrying
`"limit"`; a read whose wait expires is **`504 query_timeout`**. The five are read once at
startup, and a non-positive or unparsable value stops the server from starting with a message
naming the variable. `GET /ready` and `GET /health` are never bounded.

#### Ingest limits

A WeftDB value is an exact decimal, so `NaN` and `±Infinity` have no representation to store. Before ROB-7 two of the four formats quietly dropped them anyway: a Parquet body's `Float64` column turned them into nulls on decode, and an ILP line carrying `temp=NaN` was skipped while the response still answered `rows: 1`. Both are refusals now:

| Format | A non-finite value |
| --- | --- |
| JSON | `"value": "NaN"` (or `inf`, `+Infinity`, case-insensitive) → `400 not_finite` |
| CSV | the same text in a value cell → `400 not_finite`; an **empty** cell stays a null, which is legal |
| ILP | `temp=NaN`, `temp=-inf` → `400 not_finite`, naming the line — the line is no longer skipped |
| Parquet | a `Float64`/`Float32` column holding `NaN`/`±Inf`, or a text column spelling it → `400 not_finite`, naming the row and column |

Two size ceilings bound what one body can become, both enforced on what the parser produced rather than on the bytes it arrived in — a body cap cannot bound what a compressed Parquet file expands to, and a row count cannot bound what those rows weigh when the decimals are wide:

| Name | Default | Refusal |
| --- | --- | --- |
| `WEFT_MAX_INGEST_ROWS` | 10,000,000 rows | `413 too_many_rows`, naming both numbers |
| `WEFT_MAX_INGEST_DECODED_BYTES` | 1 GiB | `413 payload_too_large`, naming both numbers |
| `WEFT_INGEST_BODY_TIMEOUT_SECS` | 300 s | `408 body_timeout` |

The byte ceiling counts the decoded timestamp and value columns (a 16-byte slot per timestamp and per value, plus the mantissa bytes the non-null decimals actually need), so it moves with the width of the data rather than its encoding. Both are read once at startup; `0` is refused at startup the way the body cap is, because a zero ceiling would refuse every body. A body that trips one of the three existing ingest guards answers as before: `413 payload_too_large` for the per-request body cap (`WEFT_MAX_INGEST_BYTES`), `503 overloaded` for the in-flight byte budget (`WEFT_INGEST_MAX_INFLIGHT_BYTES`).

Every ingest body is taken by the two-phase `IngestBody` extractor (ROB-18). Phase 1 reserves before a body byte is read: a declared `Content-Length` over the body cap is refused `413` up front, and the disk guard (`WEFT_DISK_RESERVE_BYTES`) must admit the reserved weight — the declared length, or the body cap when none is declared — or the answer is `507 insufficient_storage` and the body is never read. Phase 2 reads the whole body against one total deadline (`WEFT_INGEST_BODY_TIMEOUT_SECS`, not a per-chunk idle bound), and once the body is decoded the reservation is topped up to the decoded weight above: the guard must admit what the decoded columns weigh before anything is sealed, which is the check a compressed Parquet body's phase-1 reservation cannot make. The store's seal-time disk guard still runs on the frame actually written.

### Grafana (experimental)

`weft-server` answers Grafana's community **JSON datasource** (`simpod-json-datasource`)
under `/api/v1/grafana`, so a dashboard charts stored aspects with the reduction computed in
the store, not in Grafana:

| Method & path | Purpose |
|---------------|---------|
| `GET /api/v1/grafana` | The datasource's "Save & test": `{"status": "ok"}`. |
| `POST /api/v1/grafana/metrics` | The metric picker: one entry per declared aspect (filtered by the typed `metric` text), with the reduction offered as the `agg` payload option. |
| `POST /api/v1/grafana/query` | One series per visible target: the aspect's stored downsample over the panel's `range`, bucketed at its `intervalMs` (widened so it never exceeds `maxDataPoints`, or 11,000), as `datapoints: [[value, epoch_ms], …]`. The target's `agg` payload picks one reduction (default `avg`; any single stored-downsample token, aliases such as `median` included, e.g. `max`, `p95`, `twa`), or `count` for the rows in each bucket. The width is sent in the coarsest unit that divides it (`10m`, not `600000ms`). Empty buckets are left out, which Grafana draws as gaps. At most 64 visible targets per query. |

All three need the `read` scope. Values are the reduction's `f64`, as the JSON downsample
route answers them; exact decimal reads stay on the storage routes. Provision the datasource
with [`packaging/grafana/weftdb-datasource.yaml`](../packaging/grafana/weftdb-datasource.yaml)
(base URL `http://<server>/api/v1/grafana`, a reader key as the `Authorization` header). A
target naming no declared aspect is `404 aspect_not_found`, and Grafana shows that message on
the panel. The dashboard over `weft-bench`'s Prometheus output is a separate thing, in
`bench/grafana/`.

### Arrow Flight (experimental)

With `WEFT_FLIGHT_ADDR` set (loopback only, e.g. `127.0.0.1:8815`), `weft-server` also
serves **Arrow Flight** over gRPC beside the HTTP listener, so an Arrow client streams a
stored window as record batches instead of one HTTP body. It is **read-only**:

| Flight call | What it does |
|-------------|--------------|
| `DoGet(ticket)` | The rows a ticket names, as the same typed record batch `GET …/range` and `…/value-range` encode. |
| `GetFlightInfo(descriptor)` · `GetSchema(descriptor)` | The schema (read from an empty window, so no rows are decoded) and one endpoint whose ticket is the descriptor's read. |
| `ListFlights` | One flight per declared aspect: descriptor path `[aspect]`, ticket for its whole time range. |
| `DoPut` · `DoExchange` · `DoAction` · `Handshake` | `UNIMPLEMENTED`: writes go through the HTTP ingest routes. |

A ticket (or a descriptor's `cmd`) is JSON: `{"aspect":"price","start":0,"end":9999}` for a
time window, `{"aspect":"price","lo":"1.5","hi":"2"}` for a value band (decimal text). A
descriptor `path` of one aspect name is that aspect's whole range. From Python:

```python
import json, pyarrow.flight as flight
client = flight.connect("grpc://127.0.0.1:8815")
ticket = flight.Ticket(json.dumps({"aspect": "price", "start": 0, "end": 9999}))
table = client.do_get(ticket).read_all()   # with keys: flight.FlightCallOptions(headers=[(b"authorization", b"Bearer weft_…")])
```

With a keys file mounted every call needs `authorization: Bearer <key>` metadata whose role
grants the `read` scope, and a refusal is an `auth_denied` audit event. Each call takes a
permit from a query gate sized by `WEFT_QUERY_MAX_INFLIGHT`; a full gate is `UNAVAILABLE`.
Refusals keep the HTTP envelope's code: the status message reads `<code>: <message>` and the
`x-weft-error-code` metadata carries the code (`aspect_not_found` is `NOT_FOUND`, `bad_request`
`INVALID_ARGUMENT`, `forbidden` `PERMISSION_DENIED`). The listener is plaintext, which is why
a non-loopback address refuses the start; reach it remotely through an authenticated tunnel or
a TLS-terminating proxy. On shutdown it stops with the server's other tasks, giving open
streams 5 s, before the store closes. Flight SQL is not served: it needs the SQL surface
(DataFusion), which is later on the roadmap.

### Metrics

`GET /metrics` renders Prometheus text exposition (v0.0.4): shared
`weft_interpolate_*` / `weft_downsample_*` counters across each endpoint family,
`weft_ingest_*` counters (requests/errors/rows/segments) on the ingest paths,
`weft_reconcile_*` counters (`_passes_total` / `_segments_reconciled_total`) over the
out-of-order reconciliation passes (manual, store-wide, and the background daemon —
threshold-held calls excluded) plus `_failed_passes_total`, the per-aspect passes a
store-wide sweep (daemon tick or `POST /api/v1/storage/reconcile`) skipped after an
error (the daemon also logs one `WARN` line per failed aspect), `weft_maintenance_*`
counters over the sweeps themselves (ROB-21: `_sweeps_total` — every sweep that ran
to a summary, quiet ones included, so the scheduler's liveness is countable —
`_sweeps_cancelled_total`, `_breaker_trips_total` for the trip events, and
`_aspects_tripped_total` / `_aspects_busy_total` for the aspects a sweep skipped),
`weft_backup_*` counters (`_snapshots_total` / `_bytes_written_total` / `_failures_total`) over the
online control-plane
backups, plus the `_last_success_seconds` gauge (unix seconds of the most recent
verified snapshot, `0` when none has been recorded yet — the daemon seeds it from
the newest snapshot on disk at start, so a restart does not read as "no backup
ever"), and latency histograms over the compute and seal paths — including
`weft_backup_duration_seconds` over each completed, verified backup snapshot
(manual endpoint and daemon tick alike), which is the backup-duration half of
the RTO inputs EVI-25 records.
`GET /debug/profile/current` serves the same timing data as a live p50/p95/p99
snapshot.

### Backup & restore

The control plane (the catalog, per-aspect schema, segment index and metadata
rollup databases) has an online backup, two verification modes, an unattended
daemon, and a restore. Per the storage boundary this covers the **control plane
only** — the `.weftseg` measurement frames are not part of a snapshot.

- **Online snapshot.** `POST /api/v1/storage/backup` copies all four databases
  with Turso's `VACUUM INTO` while the store stays fully usable, and verifies
  every copy before returning (see the endpoint catalog above for the parameters).
- **Two verifications, because "verified" means different things under load.**
  `?verify=source` (default) cross-checks each copy against the live control plane
  — the strongest check, valid while the store is **quiescent**. `?verify=snapshot`
  never re-reads the source; it reopens each copy and fully scans every row of
  every table, so it is correct while writers are committing. A snapshot-only
  backup taken with six concurrent ingests in flight returns `200` with the
  concurrent seals visible in the copy.
- **A backup directory holds exactly its four databases and a `MANIFEST.json`.**
  Verifying a snapshot reopens it, which leaves zero-byte `-wal` / `-log` journal
  sidecars beside the copy; these are swept after every verification, in both
  modes. Only a sidecar that is *exactly* zero bytes is removed — a non-empty `-wal`
  holds un-checkpointed frames, which is data, and is never touched. Verification
  also requires each database's own tables, so an empty file never passes.
- **A backup appears only once it is complete and durable.** It is built in a
  `.partial-{label}-{nonce}/` directory; each database is verified and fsynced, the
  manifest (format, creation time, each file's size, tables and rows) is written and
  fsynced, and the directory is fsynced, renamed to its label, and the parent
  fsynced. A backup that fails with an error before the rename removes its build
  directory again; a crash there leaves the `.partial-*` directory, which is never
  counted or restored, and which the backup daemon's sweep removes (where the
  daemon is not enabled, remove it by hand). Once renamed, only the parent's fsync
  is left: if that fails, the call reports an error (`500` over HTTP) although the
  complete backup is already under its label, so a retry with the same label is
  refused (`409`). The next backup's fsync of the same parent makes it durable.
- **What a snapshot costs is dominated by the filesystem, not by the vacuum.**
  Benchmarked in [`weftdb/benches/backup_cost.rs`](../weftdb/benches/backup_cost.rs):
  on `tmpfs` a whole four-database backup-and-verify runs in **8.62 ms** at one
  aspect, **6.18 ms** at 16 and **16.79 ms** at 128 (snapshot verification;
  source verification is within noise of those), so the vacuum's own work is
  milliseconds and scales with control-plane rows rather than being a fixed
  per-database floor. On a real disk it is orders of magnitude slower, because
  Turso's `VACUUM INTO` fsyncs the destination and runs a TRUNCATE checkpoint
  before returning. On this project's btrfs volume (load average ~12) the
  background daemon's ticks landed 3.0–4.5 s apart at a 2 s configured interval. <!-- claim:backup-daemon-ticks -->
  That spacing was measured before EVI-18, under tokio's default `Burst`
  catch-up: a tick fired late only when the one before it outlasted the interval,
  so each snapshot and its prune took that long, and they ran back to back. Since
  EVI-18 the daemon's ticking is catch-up-free (`MissedTickBehavior::Skip`): a
  snapshot that outlasts the interval delays the next tick to the following period
  boundary instead of running snapshots back to back to catch up, so the daemon
  takes at most one snapshot per interval however far behind it fell. **Set `WEFT_BACKUP_INTERVAL_SECS` from what your storage
  can sustain, not from how much data you have**; point `WEFT_BENCH_BACKUP_DIR`
  at your own volume to measure it.

  > *The tmpfs figures above predate the six-field provenance rule: their measured
  > date and reproduction command are not recoverable from the repository. They
  > must be re-measured before being repeated
  > (see [`docs/claims-audit.md`](claims-audit.md)).*
- **Unattended backups with retention.** Set `WEFT_BACKUP_INTERVAL_SECS` to run a
  background daemon that snapshots into a fresh `backup-<unix_millis>` directory
  each tick (verifying `snapshot`-only, since it backs up a live store), and
  `WEFT_BACKUP_KEEP` to retain only the newest N. Retention is deliberately narrow:
  it only ever removes daemon-**generated** `backup-<digits>` directories, a form
  the API refuses to create (a directory you rename into it by hand is treated as
  generated and can be pruned, as it always could), so a snapshot you took
  through the API (`?label=nightly`, or an unlabelled `manual-<unix_millis>`) is
  never a prune candidate and never counts toward N, and
  it runs only after a *successful* snapshot, so a run of failures cannot prune
  your last good backup away. It counts only complete backups (a manifest, or all
  four databases from before manifests), and renames a pruned backup to
  `.deleting-*` before removing its files, so an interrupted prune never leaves a
  half-removed backup. A `backup-<digits>` directory stamped more than 24 h
  past the clock, or past the directory's own modification time, did not come from
  the daemon: retention neither counts nor removes it, and logs a warning each time
  it sees it. The modification-time check keeps such a directory ignored after the
  clock catches up with its stamp, as long as the directory is left unmodified and the
  filesystem reports modification times; remove it by hand when the warning appears.
  At start and on every tick the daemon removes `.partial-*`, `.deleting-*` and
  `.restore-drill-*` entries untouched for an hour. Both paths record
  `weft_backup_*` metrics.
- **Restore, with a drill.** `weftdb::restore_control_plane(backup_dir, root)`
  puts a snapshot back into a store root and verifies each restored file **at its
  destination** — what matters is that the file the store will open actually
  reads. It refuses an incomplete backup directory (or one whose files no longer
  match its manifest, or one with a staging name) and refuses to overwrite an
  existing control plane, pre-flighting both across all four files before writing
  anything, so a rejected restore leaves nothing behind. Each file is copied to
  `<name>.tmp`, fsynced and verified; only once all four verify are they renamed
  into place, one after another, and the root fsynced. A failure before the
  renames leaves only `.tmp` files, which a retry replaces; one part-way through
  them leaves some databases in place, which a retry refuses to overwrite, so clear
  the root first. Restoring beside the
  original `segments/` frames reconstitutes a working store: the round-trip test
  reopens the restored root and reads its measurements back.
- **Restore on the command line.** `weft-server restore <BACKUP> --into <NEW_ROOT>`
  is the offline half of the same route, for the case a running server cannot serve you:
  the store is gone, or you want the restored tree in hand before anything reads it. It
  reads the backup's `MANIFEST.json` and picks the leg — a whole-store backup (a
  `segments/` directory of frames beside the four databases, under a whole-store manifest)
  restores through `weftdb::restore_store`, a control-plane backup through
  `restore_control_plane` — so the one command covers both kinds, and it
  refuses a destination that exists rather than overwriting a live root. Pass `--adopt`
  and it opens the new root once, which is what acts on the restore-intent marker a
  whole-store restore publishes: the frames are adopted now, in the foreground, instead of
  at whatever open first serves them. `--database` and `--subject` name the scope that
  open uses and go with `--adopt`; without it the command opens nothing, so the adoption
  waits for the first open, which is also fine — it is idempotent. It prints the per-file
  table, rows and bytes it verified, the store UUID the whole-store backup carried, and
  what the adoption pass found; `--json` is the same document for a script. The report
  also records the two durations an RTO statement is built from: `duration_ms` for the
  restore itself (copy plus verification) and, with `--adopt`, `adoption.duration_ms`
  for the recovery open that follows it — the same restore duration the live-server
  drill reports as its own `duration_ms`, and the backup duration the manual backup
  response reports as its own `duration_ms` and the `weft_backup_duration_seconds`
  histogram aggregates. Documenting RPO/RTO from these inputs is EVI-19's job, not
  this slice's; this slice only makes the inputs exist and be recorded. A refusal is
  an exit code, not a stack trace: `78` for the command line itself (no destination, an
  existing one, a scope flag with nothing to open), `65` for a directory that is not a
  backup this build can verify — empty, a staging name that never finished, a pre-manifest
  backup with nothing to check checksums against, or a manifest naming a store format this
  build cannot read.
- **Drills on a live server.** `POST /api/v1/storage/restore/drill?label=` rehearses
  a restore of the named backup into a throwaway directory, verifies it, reports
  `restorable`, and cleans up — non-destructive by construction, so the question
  "is my backup actually restorable?" can be asked of production. Restoring *over*
  a live control plane is not offered: that is a deployment decision (point
  `WEFT_SEGMENT_STORE_ROOT` at a restored copy and restart), not an HTTP call.

---

## Migrating a 0.1.x data directory

A 0.1.x data directory is not a Storage v2 store. It kept one SQLite database per aspect
(`<database>/<subject>/<aspect>/measurements.db`, timestamps in milliseconds) under a
`<database>/<subject>/` tree, with the ingest queue, pattern stores and compression
dictionaries beside them and a `metadata.db` catalog on top. WeftDB reads such a tree as it
is — `weftdb::rows_mode` — and refuses to open it as a store (`UnsafeLegacyPath`, as
[above](#http-api)), so carrying one forward is an explicit step, one run per subject:

```console
$ weft-server import-rows-mode compat/fixtures/v0.1.0/legacy/v010_legacy --subject plant --store /tmp/store
read compat/fixtures/v0.1.0/legacy/v010_legacy as 0.1.x database "v010_legacy", subject "plant" (millis)
  flow: 80 row(s) into 1 segment(s) in f32, 1767225600000..1767231540000 millis
  price: 237 row(s) into 1 segment(s) in f32, 0..4070900000000 millis
  temp: 54 row(s) into 1 segment(s) in f32, 1767225600000..1767232680000 millis
  stays behind: metadata.db — the 0.1.x catalog: its aspect rows cross into the store's metadata.db (migration 0003_fre14_legacy_catalog); its transaction log and host paths stay behind, because 1.0 does not replay 0.1.x's log and the import record is the transaction this migration records.
  stays behind 21 file(s): 0.1.x kept its ingestion, pipeline, correlation and pattern state
    beside the rows; the readable leg reads only `measurements.db`, and 1.0 leaves those
    subsystems behind.
      plant/flow/correlations.db, plant/flow/patterns.db, … and 16 more (`--json` lists every one)
imported 371 row(s) into 3 segment(s) at 2026-10-27T07:41:02Z
serve it with WEFT_SEGMENT_STORE_ROOT set and WEFT_STORE_DATABASE=v010_legacy WEFT_STORE_SUBJECT=plant
```

That transcript is reproducible from a clone: the tree it reads is the v0.1.0 compatibility
fixture, committed read-only.

- **The tree is never written.** The run opens each `measurements.db` read-only, so a backup
  stays a backup and the same tree can be read into another store later.
- **The store takes the tree's own name.** The database defaults to the tree's directory name
  and the subject to `--subject`, so the migrated aspects read back under the names the tree
  used. Point the server at them with `WEFT_STORE_DATABASE` and `WEFT_STORE_SUBJECT` (both in
  [Configuration](#configuration)); leaving them unset opens the `default` scope, which is
  what a fresh store uses.
- **Instants cross unchanged.** 0.1.x's rows-mode path stamped milliseconds, and they stay
  milliseconds in the aspect's declaration. An aspect already declared in another unit is
  refused, both schemas printed, rather than silently rescaled.
- **A tree is read once.** The store keeps a record of the run (source, rows per aspect,
  chosen encoding, what stayed behind) and a second run against the same tree refuses: the
  rows-mode read cannot tell its own earlier rows apart from the tree's, so it would quietly
  double them.
- `--json` prints the record instead of the summary, for a migration script that has to check
  what moved. `--database` renames the database, `--rows-per-segment` sizes the sealed
  segments.

---

## Configuration

WeftDB is configured primarily through environment variables; for the
recovery-point and recovery-time objectives these settings produce, see
[RPO/RTO](RPO-RTO.md).

| Variable | Used by | Purpose | Default |
|----------|---------|---------|---------|
| `WEFT_DATA_DIR` | `weftdb`, `weft-tui` | Root directory for database files **and** the TUI log (`weft-tui.log`). | portable per-user default (see below) |
| `WEFT_EXTRACTED_BATCH_RETENTION_SECS` | `weftdb` | How long (seconds) a legacy aspect remembers the batches pattern extraction consumed, so the incremental build does not queue them again. Each extraction deletes older records, keeping about one row per resolution step of this period. Set it above the longest interval between pipeline runs of an aspect plus the longest ingest call; a non-positive or unparsable value keeps the default. | `172800` (48 hours) |
| `WEFT_SERVER_ADDR` | `weft-server` | HTTP bind address. | `127.0.0.1:8080` |
| `WEFT_ALLOW_ANY_HOST` | `weft-server` | Truthy (`1`/`true`/`yes`/`on`) → turn off the loopback request guard. On a loopback bind the server otherwise answers only requests whose `Host` is `localhost`, `127.0.0.0/8` or `[::1]` (`403 host_not_allowed` otherwise) and refuses state-changing requests from non-loopback web origins (`403`). Set it behind a local reverse proxy that forwards a different `Host`, or one that forwards the non-loopback `Origin` of a browser UI it fronts. A non-loopback bind is never guarded. | unset (guarded on a loopback bind) |
| `WEFT_GPU_BACKEND` | `weft-server` | Which compute backend the interpolation endpoints run on (ROB-16). `auto` (the default) lets splimes choose per grid size against the calibrated thresholds; `cpu` pins the serial kernel, `parallel` the rayon pool, and `gpu` pins the GPU — an explicit `gpu` surfaces GPU failures as request errors instead of falling back to the CPU. Read once at startup; any other value stops the server from starting with a message naming the variable. Every response names the backend that actually ran (`backend`, plus `gpu_fallback` when `auto` tried the GPU and fell back), and `/metrics` counts requests per backend and output points per provenance `kind`. |
| `WEFT_GPU_CALIBRATE` | `weft-server` | Startup calibration. By default, once the listener is bound, the server runs `splimes::calibrate()` once in the background on a blocking thread: it starts the GPU if there is one, times the single-thread, rayon and GPU backends on grids up to 16 Mi points (several seconds, a few hundred MB), and sets where `Backend::Auto` switches between them. Requests are served from the start and interpolate on the CPU with splimes' default thresholds until it finishes. A CPU/software adapter (llvmpipe, lavapipe, WARP) is not calibrated, with a log line saying why; `force` calibrates it anyway. `0` (or `false`/`no`/`off`) skips calibration. It logs the adapter (or why there is none) and the thresholds, and never fails startup; skipped or failed, interpolation stays on the CPU with splimes' defaults. | unset (calibrate, except a software adapter) |
| `WEFT_GPU_ADAPTER` | `weft-server` | Which GPU adapter splimes opens (Phase 5, 5.7). A whole number is an index into `splimes::gpu_adapters()`; `api:<api>` picks the first adapter on that graphics API (`vulkan`, `metal`, `dx12`, `gl`); `name:<text>`, or any other text, the first adapter whose name contains it, ignoring case. It takes precedence over `WGPU_ADAPTER_NAME`; a selector that matches nothing leaves the GPU unavailable (interpolation stays on the CPU, and the calibration log line says why). Read once at startup; a blank `api:`/`name:`, or an adapter together with `WEFT_GPU_DEVICES=all` or a list, stops the server from starting (exit 78). Experimental. | unset (splimes' own choice) |
| `WEFT_GPU_DEVICES` | `weft-server` | How many GPU devices splimes opens (Phase 5, 5.7): `one`, `all` (every hardware adapter, software rasterisers left out unless there is nothing else), or a comma-separated list of `WEFT_GPU_ADAPTER`-style selectors opened in that order. With more than one, each call goes to the least-busy device, large calls are split across them, and a lost device is skipped from then on. Each open device is reported on `/metrics` (`weft_gpu_device_info`, `weft_gpu_device_calls_total`, `weft_gpu_device_chunks_total`, `weft_gpu_device_in_flight`, `weft_gpu_device_lost`, `weft_gpu_device_pool_idle_bytes`, labelled `device="<index>"`) once the GPU has started. Opt-in: splimes' measurement on an RTX 4070 Ti SUPER plus an integrated GPU found several devices slower than one. Anything else stops the server from starting (exit 78). Experimental. | unset (one device) |
| `WEFT_MAX_INTERPOLATE_POINTS` | `weft-server` | The most output points one `/api/v1/interpolate*` request may produce; a larger grid is a `422 result_too_large` naming its size and the limit, refused before anything is allocated. A positive integer, read once at startup; anything else (including `0`) stops the server from starting with a message naming the variable. | `10000000` |
| `WEFT_MAX_PAGE_ROWS` | `weft-server` | Ceiling on a page of the paginated `…/points` / `…/value-points` reads; a named `limit`/`take` over it is `422 result_too_large`. A read naming no page size gets 10,000 rows (ROB-12). | `100000` |
| `WEFT_MAX_READ_ROWS` | `weft-server` | Ceiling on the rows one stored read or export may return — the whole window a range or points request names; over it `422 result_too_large` (ROB-12). | `5000000` |
| `WEFT_MAX_DOWNSAMPLE_BUCKETS` | `weft-server` | Ceiling on the buckets one `…/downsample*` response holds; over it `422 result_too_large` (ROB-12). | `1000000` |
| `WEFT_MAX_AT_MULTI_INSTANTS` | `weft-server` | Ceiling on the instants one `…/at-multi` batch may name, counted before the read is admitted (ROB-12). | `10000` |
| `WEFT_READ_TIMEOUT_SECS` | `weft-server` | How long the server waits for one stored read before `504 query_timeout`. The deadline bounds the wait, not the work already handed to a blocking thread (ROB-12). | `30` |
| `WEFT_MAX_SERIES_PER_ASPECT` | `weft-server` | The most tagged series one aspect may register; an ingest that would register one more is a `400 series_limit`. Series already registered stay writable, and the untagged series does not count. A positive integer, read once at startup; anything else (including `0`) stops the server from starting with a message naming the variable. | `100000` |
| `WEFT_DISK_RESERVE_BYTES` | `weft-server` | Bytes every ingest or seal must leave available on the store's filesystem (ROB-17); a write that would leave less is `507 insufficient_storage`, with nothing written. `0` turns the guard off. A non-negative integer, read once at startup; anything else stops the server from starting. | `268435456` (256 MiB) |
| `WEFT_SEGMENT_STORE_ROOT` | `weft-server` | Root of the Storage v2 segment store; enables the `/storage` endpoints. | unset (storage endpoints answer `503`) |
| `WEFT_STORE_DATABASE` | `weft-server` | Which database inside the store root the storage endpoints read and write. | `default` |
| `WEFT_STORE_SUBJECT` | `weft-server` | Which subject inside that database the storage endpoints read and write. | `default` |
| `WEFT_STORE_SCOPE_PIN` | `weft-server` | Whether the server refuses to start when the scope `WEFT_STORE_DATABASE`/`WEFT_STORE_SUBJECT` names is not the scope the store root's own `STORE_FORMAT` marker records (FRE-12b). A store root holds many `(database, subject)` namespaces, and serving the wrong one does not fail — it answers with an empty namespace, which reads like data loss. Refused, the message names both scopes, the root, and the three ways out (fix either variable, point `WEFT_SEGMENT_STORE_ROOT` at the root you mean, or turn the pin off), and the process exits `65`, the operator-action class. A root with no marker yet has no recorded scope to disagree with, and a root whose marker was lost is rebuilt from `store_meta` — which mirrors no scope — so its first open records the scope it came with and every later pin measures against that. `on`/`1`/`true`/`yes` keep it on, `off`/`0`/`false`/`no` turn it off (any case); anything else stops the server from starting with a message naming the variable (exit `78`). | `on` (enforced) |
| `WEFT_ON_AMBIGUOUS_COMMIT` | `weft-server` | What the server does once its segment store is write-poisoned (after a COMMIT that may or may not have committed): `poison` keeps serving, refusing every write until the server restarts while reads keep working and `GET /ready` reports `poisoned`; `exit` logs and exits with status 70, for a supervisor that restarts the server. The restart's open settles the transaction either way. Read once, at startup; the `weftdb` library never reads it and never exits the process. | unset (`poison`) |
| `WEFT_RECONCILE_INTERVAL_SECS` | `weft-server` | Background maintenance scheduler (reconcile daemon) sweep interval in seconds; `0` disables it. On by default (ROB-19, decision 17). | `60` |
| `WEFT_RECONCILE_THRESHOLD` | `weft-server` | `unsorted_segments` backlog an aspect must reach before the daemon reconciles it. | `1` |
| `WEFT_RECONCILE_HOT_COLD` | `weft-server` | Truthy → the daemon reconciles cold segments each tick and defers the hot tail until the threshold. | unset (all-or-nothing) |
| `WEFT_RECONCILE_OVERLAPS` | `weft-server` | Truthy → each daemon tick also merges cross-segment time-overlap groups. | unset (disabled) |
| `WEFT_RECONCILE_SPLIT_MIN_BYTES` | `weft-server` | Split-not-rewrite floor (bytes) for the daemon's overlap merge; a dominant cold prefix clearing it is split off rather than rewritten. | unset (default 50 MiB floor → full-rewrite) |
| `WEFT_RECONCILE_MAX_SPLITS` | `weft-server` | Segment-count cap; each tick also squashes every aspect over it into one segment (bounds split-path fragmentation). | unset (no squash) |
| `WEFT_COMPACT_TARGET_ROWS` | `weft-server` | Target segment size in **rows** for the scheduler's size-aware compaction pass; each tick coalesces every aspect's segments toward ~this many rows per segment (leaving already-large segments alone), holding fragmentation near the read-optimal size instead of folding to one (`WEFT_RECONCILE_MAX_SPLITS`). Motivated by the `downsample_range` knee (one giant segment reads slower than several mid-sized ones). On by default (ROB-19). | `65536` |
| `WEFT_MAINTENANCE_BREAKER_FAILURES` | `weftdb` | Consecutive failed store-wide maintenance sweep passes that trip an aspect's per-aspect circuit breaker (ROB-19): sweeps then skip that aspect (listed as `tripped` in the sweep and in `POST /api/v1/storage/reconcile` responses) until the cooldown passes, while every other aspect is maintained as usual. Per-aspect maintenance endpoints are never gated. `0` disables the breaker. | `3` |
| `WEFT_MAINTENANCE_BREAKER_COOLDOWN_SECS` | `weftdb` | How long a tripped maintenance circuit breaker leaves its aspect out of store-wide sweeps before one trial pass is allowed; a failed trial trips it again for a fresh cooldown, a successful one closes it. | `300` |
| `WEFT_BACKUP_DIR` | `weft-server` | Directory each control-plane backup is written under — shared by the manual `POST …/storage/backup` endpoint and the background backup daemon, so hand-taken and automatic snapshots live together. | `<store_root>/backups` |
| `WEFT_BACKUP_INTERVAL_SECS` | `weft-server` | Background control-plane backup daemon interval in seconds; `0`/unset disables it. Each tick writes a verified snapshot into a fresh `backup-<unix_millis>` directory, using the concurrent-write-safe `snapshot` verification (it backs up a live store). Needs a segment store configured. | unset (disabled) |
| `WEFT_BACKUP_KEEP` | `weft-server` | How many **daemon-generated** snapshots to retain; after each successful backup the oldest `backup-<digits>` directories beyond this many are removed. Only daemon-generated names are ever counted or pruned — a snapshot taken through `POST …/storage/backup` (a `?label=` one, or an unlabelled `manual-<unix_millis>` one) is never a candidate — and a generated-looking directory stamped more than 24 h past the clock or past its own modification time is ignored (not counted, not removed, logged as a warning; remove it by hand). | unset (retain everything) |
| `WEFT_FLIGHT_ADDR` | `weft-server` | *Experimental.* Turns on the read-only Arrow Flight listener (gRPC) at this address: `DoGet`, `GetFlightInfo`, `GetSchema` and `ListFlights` over the stored range and value-band reads, with the HTTP range routes' keys and `read` scope. Loopback only; a non-loopback address refuses the start (exit 78). See [Arrow Flight](#arrow-flight-experimental). | unset (no Flight listener) |
| `WEFT_BENCH_RUNS_DIR` | `weft-server` | *Experimental.* Directory of `weft-bench` run manifests (`*.manifest.json`, searched four levels deep, symlinks not followed). `GET /bench/runs` lists them and `GET /bench/runs/{id}` serves one byte for byte, where the id is the SHA-256 of the manifest file (`weft-bench` prints it as `run id`). Both routes need the `metrics` scope. | unset (both routes answer `503 unconfigured`) |
| `BTC_TEST_MAX_ROWS` / `BTC_TEST_FULL` | `weftdb` (tests) | Row cap for the bounded, hermetic default run of `test_create_btc_1min_database` (into a temp data dir), or `BTC_TEST_FULL=1` for the historical whole-corpus load into the shared data dir. | `5000` / unset |
| `WEFT_SEGMENT_CHECKPOINT_STRIDE` | `weft-server` | Rows between entries of the sealed **timestamp checkpoint index** — trades a little size for much faster point lookups on **sorted, irregular** columns (~3.45× single-block; see the checkpointed-frames feature above). Applies only where it pays: sorted + irregular + at least `WEFT_SEGMENT_CHECKPOINT_MIN_ROWS` rows. ~1024 is the sweet spot (stride barely moves speed but does move size). | unset (no index; frames byte-for-byte as before) |
| `WEFT_SEGMENT_CHECKPOINT_MIN_ROWS` | `weft-server` | Row floor below which a segment is never checkpointed (a small column decodes trivially, so an index would be pure cost). | `8192` |
| `WEFT_SEGMENT_CHECKPOINT_MAX_CODEC_OVERHEAD` | `weft-server` | Ceiling on the timestamp-codec override a checkpointed seal will accept (`blocked / best` bytes; `1.0` = only when free). A checkpointed frame must use the range-decodable per-block codec, which is ~free where that codec already wins but **~3.5× on a Gorilla-shaped and ~14× on an RLE-shaped column** — this refuses those seals rather than silently bloating them. | `1.25` |
| `WEFT_SEGMENT_TRANSPOSED_MAX_OVERHEAD` | `weft-server` | Ceiling on the size overhead the **bit-sliced (transposed) value codec** may pay against the size-selected codec (`transposed / best` bytes; `1.0` = only when free, and a value **below 1.0 is meaningful** — the bit-sliced layout can be a strict size win, since it pays one width header per 1024-value tile where the blocked codec pays one per 64 values). Stores the value column bit-plane-major. Measured byte-neutral end to end on a 1M-row column and no faster to read than the linear codec (see [Where it doesn't pay off](#where-it-doesnt-pay-off)), so it is off by default. **Needs a build with the `bitsliced-codec` feature**; any other build ignores the variable and logs a warning. | unset (no transposed codec; frames byte-for-byte as before) |
| `WEFT_SEGMENT_MMAP_READS` | `weft-server` | *Experimental.* Range reads — and so the interpolation routes and their GPU path — **memory-map** each overlapping sealed `.weftseg` frame and decode from the mapping, instead of reading the whole file into a heap buffer first (roadmap Phase 5, memory-mapped GPU I/O). The rows returned are identical. The decoded knots are still copied into the columns splimes uploads: frames are compressed, so no stored column can go to the GPU as is. A frame truncated by another process while it is mapped can stop the server with `SIGBUS`, which is why it is opt-in. **Needs a build with the `mmap-reads` feature**; any other build ignores the variable and logs a warning. `on`/`1`/`true`/`yes` or `off`/`0`/`false`/`no`; anything else stops the server from starting. | unset (off: buffered reads) |
| `WEFT_SEGMENT_PARTIAL_BASE` | `weft-server` | Resolution token (`seconds`/`minutes`/`hours`/…) at which each sealed segment materializes a **partial-reduction `.weftpart` sidecar** — a stored mergeable partial of the bounded reductions. A stored-range downsample of those reductions then **merges the sidecars instead of decoding the value column** (measured **3.2×**), re-keyed to any coarser nesting resolution. A sealed segment is immutable, so the sidecar never goes stale; a rewrite (reconcile/split/squash) regenerates it. | unset (no sidecar; `downsample_range` decodes as before) |
| `WEFT_SEGMENT_PARTIAL_MIN_ROWS` | `weft-server` | Row floor below which a segment gets no partial sidecar (a tiny segment's partial saves too little decode to be worth the extra file). | `4096` |
| `WEFT_SEGMENT_PARTIAL_TIERS` | `weft-server` | Comma-separated fine→coarse rollup resolutions (e.g. `hours,days`) materialized **beside** the `WEFT_SEGMENT_PARTIAL_BASE` partial, each re-keyed from the tier below (up to four kept; a finer/non-nesting entry is skipped). A coarse stored-range downsample then folds the coarsest matching tier instead of re-keying the whole fine base (measured **~1.16×** on a DAY query over a MINUTES base). No effect unless `WEFT_SEGMENT_PARTIAL_BASE` is set. | unset (base-only sidecar) |
| `WEFT_TLS_CERT_FILE` / `WEFT_TLS_KEY_FILE` | `weft-server` | PEM chain and key, read once at startup. Naming one without the other stops startup. | unset (plaintext) |
| `WEFT_KEYS_FILE` | `weft-server` | The API keys file (`weft-server keygen` writes it). Turns on Bearer auth. | unset (auth off) |
| `WEFT_AUTH` | `weft-server` | `keys` requires the keys file; `disabled` turns auth off explicitly (a gateway in front authenticates). | on exactly when a keys file is mounted |
| `WEFT_ALLOW_PLAINTEXT` | `weft-server` | Allows a non-loopback plaintext bind, with keys. | unset (refused) |
| `WEFT_QUERY_MAX_INFLIGHT` | `weft-server` | Concurrent read and compute requests; past it, `503 overloaded`. | 128 |
| `WEFT_WORKER_THREADS` | `weft-server` | Worker threads in the process runtime the admitted requests run on. | unset (one per available core) |
| `WEFT_INGEST_MAX_INFLIGHT_BYTES` | `weft-server` | Byte budget across in-flight writes. | 256 MiB |
| `WEFT_INGEST_BODY_TIMEOUT_SECS` | `weft-server` | The total deadline one ingest body gets to arrive within; past it, `408 body_timeout`. | 300 s |
| `WEFT_MAX_INGEST_BYTES` | `weft-server` | Per-request ingest body cap (`413`). | 256 MiB |
| `WEFT_MAX_INGEST_ROWS` | `weft-server` | How many rows one ingest body may decode to, in any format. Past it, `413 too_many_rows` naming the row count, the limit, and the way to shrink the batch. | 10,000,000 rows |
| `WEFT_MAX_INGEST_DECODED_BYTES` | `weft-server` | The decoded size of one ingest body — its timestamp and value columns counted as they will sit in memory, not the bytes that arrived. Past it, `413 payload_too_large`. This is the ceiling a compressed Parquet body cannot inflate past. | 1 GiB |
| `WEFT_MAX_CONNECTIONS` | `weft-server` | Connection cap. | half of `RLIMIT_NOFILE`, clamped to 16..65,536 |
| `WEFT_HEADER_READ_TIMEOUT_SECS` / `WEFT_KEEP_ALIVE_TIMEOUT_SECS` / `WEFT_WRITE_STALL_TIMEOUT_SECS` | `weft-server` | Connection deadlines, enforced before authentication. | 30 / 30 / 10 s |
| `WEFT_SHUTDOWN_GRACE_SECS` | `weft-server` | How long connections may finish after SIGTERM. | 5 s |
| `WEFT_LEGACY_DEFAULT_STORAGE` | `weft-server` | `rows` keeps a new legacy aspect in the per-aspect `measurements.db`. Unset is seal-backed. | seal-backed |
| `RUST_LOG` | all | [`tracing`](https://docs.rs/tracing) filter. On `weft-server` it drives a per-request root span (`request{method,path,request_id}`, echoed as `x-request-id`) that every per-stage span nests under, each with busy/idle timing: the compute paths (`interpolate.parse`/`compute`/`serialize` under `interpolate.engine`, `downsample.parse`/`reduce`); the **storage read** paths (`storage.{range,value_range,point}.read` + `.serialize`, with a `format` field over JSON/CSV/Arrow/Parquet); the **ingest** paths (`storage.ingest.parse`/`normalize`/`seal` for ILP/CSV/JSON, and `storage.ingest.parquet` for the Parquet decode+seal); the background **reconcile daemon** (`reconcile.tick{kind,…,aspects,segments}`); and the **control-plane writes** on the seal path (`control_plane.index.insert{aspect,id,rows_changed}`, `control_plane.index.delete{…}`, `control_plane.metadata.put{aspect,rows_changed}`), whose `rows_changed` is libSQL's own affected-row count (`Statement::n_change()`) rather than an inference — so a trace shows whether a catalog write actually changed anything. | `weft_tui=debug,database=debug,info` |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | `weft-server` | When set (e.g. `http://localhost:4317`), export tracing spans to an OpenTelemetry collector over **OTLP/gRPC** in addition to the `RUST_LOG` `fmt` output. Unset → no exporter, no network dependency; a misconfigured/absent collector never blocks startup. `scripts/verify-otlp.sh` verifies delivery end-to-end against a local Jaeger container (starting one if needed). | unset (export disabled) |
| `SKIP_SLOW_TESTS` | tests | Set to `1` to skip long-running tests. | unset |

`weft-server` checks its environment before anything else: an unrecognised `WEFT_*` name (a
typo such as `WEFT_BACKUP_DIRS`) or an unparseable value stops it with exit status `78`.

The `WEFT_SEGMENT_*` variables configure the store `weft-server` opens; the server maps
them to `weftdb::SegmentStoreOptions`. A program embedding `weftdb` gets them only by
asking: `SegmentStore::open` uses `SegmentStoreOptions::default()` (every one of them
unset), and `SegmentStore::open_with_options(root, SegmentStoreOptions::from_env())`
reads them as the server does.

The database root directory is resolved in this order:

1. `WEFT_DATA_DIR`, if set — the test suites are handed their fixture directory
   through this variable too (PAC-6 removed the test-only `TEST_DATA_DIR` override);
2. otherwise a **portable, per-user default** — `~/.weftdb/data` (falling back to the
   platform data directory + `weftdb`, e.g. `%APPDATA%\weftdb` on Windows, if the home
   directory cannot be determined).

No paths are hard-coded: data lands in a writable, machine-independent location out
of the box, and setting `WEFT_DATA_DIR` relocates both the databases and the TUI log
together. The resolution functions are exported as `weftdb::data_dir()` (resolved)
and `weftdb::default_data_dir()` (the raw default).

The `splimes` crate also exposes build features:

| Feature | Effect |
|---------|--------|
| `gpu` *(default)* | The `wgpu` backend. Without it, interpolation always runs on the CPU. |
| `serde` *(default)* | `Serialize`/`Deserialize` for `Point`, `PointKind`, `Resolution` and `Spline`. |
| `tokio` | `Interpolator::run_async`, which runs an interpolation on tokio's blocking pool. WeftDB enables it: every async caller (the `weftdb` read and compression paths, `weft-server`, the bench adapter) interpolates off the async workers. |

No WeftDB library crate turns `gpu` on: `weft-server` and `weft-bench` enable it themselves. A
program that depends on `weftdb` and wants the GPU backend adds
`splimes = { version = "1", features = ["gpu"] }`, and chooses its own global allocator.

The GPU is started at runtime, not at build time: `weft-server` calibrates it in the
background at startup (`WEFT_GPU_CALIBRATE`, above), and an embedding program calls
`splimes::calibrate()` or `splimes::prewarm_gpu()` itself.

WeftDB's own build features are all **off by default**, sit **outside the 1.0 semver
promise**, and are **pending patent review**. A default build reads every segment written
under the default configuration (`WEFT_SEGMENT_TRANSPOSED_MAX_OVERHEAD` unset). A segment
written with that variable set, as builds from before v0.1.0 did whenever it was set, needs
`bitsliced-codec`. The release binaries are built without either feature, except that
`weft-bench` enables `experimental-codecs`.

| Feature | Crate(s) | Effect |
|---------|----------|--------|
| `bitsliced-codec` | `weft-physical-type`, forwarded by `weftdb` and `weft-server` | Compiles in the opt-in bit-sliced value codec, so `WEFT_SEGMENT_TRANSPOSED_MAX_OVERHEAD` takes effect. Without it, a segment written with the codec fails to read with an error naming the feature. |
| `mmap-reads` | `weftdb`, forwarded by `weft-server` and `weft-bench` | Compiles in memory-mapped range reads (one `unsafe` call, `memmap2::Mmap::map`, with its safety argument in `weftdb/src/types/segment_store/mapped.rs`), so `WEFT_SEGMENT_MMAP_READS` / `SegmentStoreOptions::mmap_reads` take effect, and `weft-e2e-interp --mmap-reads` can run. Without it the setting is accepted and reads stay buffered. |
| `experimental-codecs` | `weft-physical-type` (enabled by `weft-bench`) | Advisory codecs never written to disk: Gorilla-XOR, Chimp, Chimp128 and Elf for `f64`, and the Sprintz FIRE timestamp forecaster. Benchmark what-ifs only. |

### Running in a container

The server image is built by `packaging/docker/Dockerfile`, and there is one wrapper for it:

```bash
scripts/packaging/build-image.sh --smoke   # build the image, then run the smoke test on it
```

It tags the result `weftdb:git-<12 hex of HEAD>` — `weftdb:dirty-<12 hex>` from a dirty tree — so
a container built from uncommitted sources cannot be mistaken for one built from a commit.
Nothing is published to a registry yet: what CI produces (`.github/workflows/container.yml`) is a
built and smoke-tested image, not an image you can pull.

The image is a server, not a shell. It compiles in the same `manylinux_2_28` baseline as the
release binaries, so the container inherits the release's glibc 2.28 floor, and it runs on
`debian:12-slim` with nothing installed at build time — no HTTP client, no package-manager state.
The licences the release archives carry are in `/usr/share/doc/weftdb`. The process runs as uid
10001, `/var/lib/weftdb` is its volume, `8080/tcp` is its port, and its health check asks `/ready`
from inside the container.

To start it you need a keys file, because the image binds `0.0.0.0:8080` and a non-loopback bind
with no keys is refused at startup (see [Authentication and
TLS](#authentication-and-tls)): a container that exits at once with status `78` is telling you that.

```bash
mkdir -p weft-keys weft-data && sudo chown -R 10001:10001 weft-keys weft-data
docker run --rm -v "$PWD/weft-keys:/keys" weftdb:git-abcdef123456 \
    keygen --id grafana --role reader --keys-file /keys/api-keys.json   # prints the key once
docker run -d --name weftdb \
    --publish 127.0.0.1:8080:8080 \
    --volume "$PWD/weft-data:/var/lib/weftdb" \
    --volume "$PWD/weft-keys:/run/weftdb:ro" \
    --env WEFT_KEYS_FILE=/run/weftdb/api-keys.json \
    weftdb:git-abcdef123456
```

`WEFT_KEYS_FILE` names a JSON keys file that the server reads at startup and reloads whenever it
is sent `SIGHUP` (SEC-7; `docker kill --signal=HUP weftdb` for the container above), so a new,
removed or re-roled key takes effect without restarting; a malformed edit is refused and the
keys in force stay. The store root defaults to
`/var/lib/weftdb/store` and the scheduled backups to `/var/lib/weftdb/backups`, both inside the
volume. Every other setting is an environment variable from the table above, and the registry is
strict: a name it does not recognise stops the container at startup (`78`) instead of ignoring it,
and a store it cannot open exits `65`. Both are the statuses the binary returns outside a
container too, so a supervisor reads one vocabulary.

Three things to know before this fronts a workload:

- **The published port is your firewall.** The server binds `0.0.0.0` inside its own network
  namespace, which is what makes it reachable at all; `--publish 127.0.0.1:8080:8080` keeps it off
  your LAN. A bare `--publish 8080:8080` puts an authenticated but plaintext server on every
  interface of the host.
- **A bind mount must already be writable by uid 10001.** A named volume inherits the image's
  directory ownership; a bind mount inherits yours, and the store's first act is to probe the root
  for write access.
- **The health check cannot speak TLS.** With `WEFT_TLS_CERT_FILE` and `WEFT_TLS_KEY_FILE` set the
  listener serves TLS only, and the built-in probe speaks plain HTTP, so such a container reads
  unhealthy while serving perfectly. Disable it (`--no-healthcheck`, or Compose
  `healthcheck: {disable: true}`) and gate traffic on your own probe; the follow-up that fixes this
  properly is recorded against PAC-9.

`scripts/packaging/smoke-container.sh <IMAGE>` is what CI runs, and it is runnable by hand: it
mints keys inside the image, checks that a keys-less non-loopback bind refuses to start, waits for
the container to become healthy, walks the exposure matrix through the published port
(anonymous probes, `401` without a key, `403` with the wrong role, `2xx` with the right one),
declares and ingests a measurement into the volume as uid 10001, restarts the container and reads
the same row back, and re-checks the glibc floor out of the finished image.

---

## Rust library

WeftDB can be used directly as a set of libraries. They are not on crates.io yet
(releases ship binaries only), so depend on them from this repository, pinned to a
release tag. `splimes`, the interpolation engine, is on crates.io:

```toml
[dependencies]
# the database: capture, query, interpolate
weftdb = { git = "https://github.com/basic-automation/weftdb", tag = "v0.2.0" }
# the analytics pipeline
weft-orchestration = { git = "https://github.com/basic-automation/weftdb", tag = "v0.2.0" }
# the interpolation engine on its own
splimes = "1"
```

| Crate | Depend on it when you want |
|-------|----------------------------|
| [`weftdb`](../weftdb) | The database — capture measurements, query and interpolate stored series. |
| [`splimes`](https://crates.io/crates/splimes) | Spline interpolation over irregular series, standalone. No database. |
| [`weft-orchestration`](../weft-orchestration) | The batching → patterns → events → correlation → signals pipeline. |
| [`weft-physical-type`](../weft-physical-type) | Declared numeric encodings and the `.weftseg` columnar format. |
| [`weft-reduce`](../weft-reduce) | Downsampling reductions over an epoch-aligned bucket grid. |
| [`weft-line-protocol`](../weft-line-protocol) | To parse InfluxDB Line Protocol without an InfluxDB client. |
| [`weft-arrow`](../weft-arrow) | Segments as Apache Arrow `RecordBatch`, Arrow IPC or Parquet. |
| [`weft-arrow-store`](../weft-arrow-store) | A stored range read straight into an Arrow `RecordBatch`. |

`weft-server`, `weft-tui` and `weft-bench` are binaries rather than libraries, so they
are not published to crates.io — take them from the archives on a
[GitHub release](https://github.com/basic-automation/weftdb/releases) or build them
from this repository.

The examples below are illustrative — run `cargo doc --open` for the authoritative,
version-matched API.

### Capture Measurements

```rust,ignore
use weftdb::{Database, DatasetId, InputMeasurement, Resolution};
use bigdecimal::BigDecimal;
use std::str::FromStr;
use chrono::{TimeZone, Utc};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let db = Database::new("my_sensors").await?;
    let sensor = db.observe_subject("temperature_sensor_001").await?;
    let temp = db.track_aspect(&sensor.id(), "ambient_temp", &Resolution::Seconds, None).await?;

    let measurements = vec![
        InputMeasurement::new(Utc.with_ymd_and_hms(2024, 1, 1, 12, 0, 0).unwrap(), BigDecimal::from_str("22.5")?),
        InputMeasurement::new(Utc.with_ymd_and_hms(2024, 1, 1, 12, 1, 0).unwrap(), BigDecimal::from_str("22.8")?),
    ];
    db.batch_capture_measurements(temp.id(), DatasetId::new(), measurements).await?;
    Ok(())
}
```

### Query & Interpolate

```rust,ignore
use weftdb::{Database, Resolution, Spline};
use chrono::{TimeZone, Utc};
use futures::StreamExt;

let db = Database::existing("my_sensors").await?;

// Interpolated point at a specific time:
let point = db.analyze_point(&aspect_id, query_time, &Resolution::Seconds, &Spline::Linear).await?;

// Streamed, interpolated range:
let mut stream = db.analyze_range(&aspect_id, start, end, Resolution::Seconds, Spline::Linear).await?;
while let Some(result) = stream.next().await {
    let p = result?;
    println!("{}: {}", p.timestamp, p.value);
}
```

### Run an Analytics Pipeline

```rust,ignore
use weft_orchestration::Pipeline;
use weftdb::Database;
use splimes::Spline;

let database = Database::existing("PlantTelemetry").await?;
// ... resolve `aspect_id` for the "outlet_pressure" aspect of pump-station-3 ...

let mut pipeline = Pipeline::builder(database.clone(), aspect_id)
    .spline_method(Spline::Linear)
    .batch_size(24)                              // 24-hour batches
    .add_dictionary("daily", "Daily patterns", constraints)
    .with_monthly_increase_detector(0.05)        // 5% monthly increase
    .with_peak_detector("Pressure Peaks")
    .build()
    .await?;

pipeline.run().await?;                            // full pipeline (incremental)
println!("Signals generated: {}", pipeline.signals().len());
```

For finer control, the individual steps — `prepare_data`, `extract_patterns`,
`detect_events`, `correlate_events`, `generate_signals` — can be called directly.

---

## Terminal UI

`weft-tui` is the interactive way to explore WeftDB (the HTTP server is the primary
commercial surface; the TUI serves demos and debugging). Launch it with
`cargo run --release -p weft-tui`. It is a stateful, keyboard-driven application that
walks you through:

- **Database / Subject / Aspect creation** — with name validation and resolution
  selection (`+`/`-` to step through resolutions from nanoseconds to years).
- **CSV import** — point it at a CSV file and watch live loading progress
  (rows loaded / scanned).
- **Browsing** — select an existing database, subject, and aspect.
- **Plotting** — visualize an aspect's series directly in the terminal.
- **Compression** — choose a mode (time-based, size-based, or combined), configure
  tiers/targets/aggressiveness in a form, and monitor a live compression dashboard
  (phase, tier progress, aggressiveness, compression ratio) plus last-run stats.

Logs are written to `weft-tui.log` (see `WEFT_DATA_DIR`), and the last 50 log lines
are also shown in-app.

---

## How it works

The parts below are reference material — you do not need them to use WeftDB.

### Architecture

```text
┌──────────────────────────────┐  ┌──────────────────────────────────────┐
│           weft-tui            │  │              weft-server               │
│  Ratatui terminal UI (app)   │  │  axum HTTP API: interpolate ·         │
│  create DB · import · plot   │  │  downsample · storage ingest/query ·  │
│  · compress                  │  │  catalog · /metrics · /debug/profile  │
└──────────────┬───────────────┘  └──────┬───────────────────┬───────────┘
               │ uses                     │ uses              │ columnar I/O
               ▼                          ▼                   ▼
┌──────────────────────────────┐   ┌────────────────────────────────────┐
│    weft-orchestration    │   │   weft-arrow / weft-arrow-store      │
│  batch → patterns → events   │   │   Arrow IPC + Parquet interchange  │
│  → correlations → signals    │   └──────────────────┬─────────────────┘
└───────────────┬──────────────┘                      │
                ▼                                     ▼
┌─────────────────────────────────────────────────────────────────────┐
│                              database                                │
│   Turso/libSQL control plane (catalog · metadata · segment index)   │
│   + typed columnar `.weftseg` segment store (measurement hot path)   │
│   Subject/Aspect/Measurement · Patterns · Events · Compression      │
└───────────────┬─────────────────────────────────────┬───────────────┘
                │ physical types + segments           │ numerics
                ▼                                     ▼
┌──────────────────────────────┐   ┌──────────────────────────────────┐
│      weft-physical-type       │   │             splimes              │
│  encodings · schemas ·       │   │   Spline interpolation engine    │
│  timestamp codecs · .weftseg  │   │  CPU · Rayon · GPU (calibrated)  │
└──────────────────────────────┘   └──────────────────────────────────┘
```

`weft-bench` drives the whole stack from outside through the same public APIs a
customer would use; `weft-line-protocol` is the shared ILP dialect between the
harness and the server. Dependencies flow downward; the `arrow-*` tree lives only
in the `weft-arrow*` leaf crates.

---

### Data Model

WeftDB organizes data hierarchically. Each level maps to a directory or database file
on disk, so an aspect's storage is fully self-contained.

| Concept | Description | Example |
|---------|-------------|---------|
| **Database** | Top-level container for all data. | `Crypto`, `my_sensors` |
| **Subject** | A logical entity being observed. | `pump-station-3`, `temperature_sensor_001` |
| **Aspect** | A specific measurement type of a subject, with its own resolution, declared physical encoding, and (optional) compression config. | `open`, `ambient_temp` |
| **Measurement** | A timestamped, arbitrary-precision value. | `(2024-01-01T12:00Z, 22.5)` |

#### On-Disk Layout

```text
{data_dir}/
└── {database_name}/
    ├── metadata.db                  # database metadata
    └── {subject_name}/
        └── {aspect_name}/
            ├── measurements.db        # raw measurements
            ├── unprocessed_batches.db # batching queue
            ├── processed_batches.db
            ├── patterns.db            # extracted patterns
            ├── events.db              # detected events
            ├── correlations.db        # pattern↔event links
            ├── pipeline.db            # persisted pipeline config & state
            └── dictionaries/
                └── {dictionary_name}.db
```

The **Storage v2 segment store** (see
[Physical Types & Columnar Storage](#physical-types--columnar-storage)) adds, per
store root: `STORE_FORMAT` (the layout marker), `LOCK`, `catalog.db` and
`aspect_catalog.db` (hierarchy and declared schemas), `segment_index.db` (the
prune-before-open segment index, which also holds the per-aspect rollups), `metadata.db`,
`segments/*.weftseg` (the typed columnar measurement files) and `segments/quarantine/`
(frames recovery set aside).

Higher-level analytics types build on this foundation:

| Type | Purpose |
|------|---------|
| **Batch** | A group of measurements processed together. |
| **Pattern** | An extracted recurring shape, with the occurrences where it appears. |
| **Dictionary** | A collection of patterns sharing similarity constraints. |
| **Event** | A detected occurrence with one or more *manifestations* (time spans). |
| **Correlation** | A link between a pattern and an event. |
| **Signal** | A probability-weighted prediction derived from a correlation. |

---

### Interpolation Engine

`splimes` is the numerical heart of WeftDB. Given a set of `Point`s and a target time
range + resolution, it produces an interpolated series using one of four spline
methods, choosing the execution backend automatically, and labels every output point
`Raw`, `Interpolated` or `Extrapolated` (`PointKind`). It interpolates **and
extrapolates** — single-instant lookups and full ranges — on the CPU (one thread or
rayon's pool) and the GPU. WeftDB depends on splimes 1.0; its own
[migration guide](https://github.com/basic-automation/splimes/blob/main/MIGRATING.md)
lists what changed from 0.1.

#### Spline Methods

| Method | Min. points | Notes |
|--------|-------------|-------|
| `Linear` | 2 | Straight-line interpolation. |
| `Quadratic` | 3 | Second-degree. |
| `Cubic` | 4 | Smooth third-degree splines. |
| `Polynomial(degree, bounds_factor)` | degree + 1 | Degree 1–8, with optional bounds damping of the extrapolation. |

If a method needs more distinct points than are available, splimes **steps down**
automatically (`Cubic → Quadratic → Linear`; `Polynomial(d) → Polynomial(n − 1)`),
never upgrading beyond what you requested, and reports the method it used.

#### Backend Selection

Every call is synchronous; `Backend::Auto` (the default) picks the backend by output
grid size, using `AutoThresholds`:

| Grid size | Backend |
|-----------|---------|
| below `parallel_min_points` (default 64 Ki) | **CPU**, the calling thread |
| from `parallel_min_points` | **Parallel**, rayon's pool |
| from `gpu_min_points` (default *never*), once the GPU has been started | **GPU** ([`wgpu`](https://wgpu.rs/) compute shaders), falling back to rayon if it fails |

`Auto` never starts the GPU itself. `splimes::calibrate()` starts it, times every
backend on this machine and sets the thresholds to the measured crossovers;
`weft-server` runs it once in the background at startup, skipping a CPU/software
adapter (`WEFT_GPU_CALIBRATE=0` skips it, `force` calibrates any adapter). Otherwise:

- `splimes::prewarm_gpu()` starts the GPU and returns its `GpuInfo` (adapter, API,
  device type, driver, `f64` support); then set thresholds with
  `splimes::set_auto_thresholds`.
- `splimes::configure_gpu(GpuConfig)` — before the GPU's first use — sizes its
  buffer pool and per-dispatch chunk (`max_pool_bytes`, `chunk_points`, `low_power`;
  presets `GpuConfig::minimal()`, `low_memory()`, `DEFAULT`, `high_performance()`).
  Calling it after the GPU has started is an `Error::GpuAlreadyConfigured`, never a
  silent no-op; `splimes::gpu_config()` reports what is in force.
- `splimes::gpu_pool_stats()` returns the buffer pool's counters once the GPU is up.
- The GPU computes in `f64` where the adapter supports it; `f32` must be asked for
  (`Interpolator::gpu_precision(Precision::F32)`).

```rust,ignore
use splimes::{Interpolator, Resolution, Spline};

// Backend::Auto picks the backend by grid size; from async code, run it off the
// executor (`run_async` needs the `tokio` feature):
let series = Interpolator::new(Spline::Cubic, Resolution::Seconds).run_async(points, start, end).await?;
for (timestamp, value, kind) in series.iter() {
    // kind: PointKind::Raw | Interpolated | Extrapolated
}
```

---

### Physical Types & Columnar Storage

WeftDB's storage hot path is its own typed columnar format; Turso/libSQL serves as
the **control plane** (catalog, metadata, segment index, pipeline state) and never
holds bulk measurements. `BigDecimal` remains the logical/API type everywhere.

#### Physical type system (`weft-physical-type`)

- **Six numeric encodings** — `F64`, `F32`, `ScaledI64`, `ScaledI128`,
  `Decimal128`, `BigDecimalText` — each declaring storage width, hot-path/GPU
  eligibility, and conversion behavior. Every `encode` reports an explicit
  **`Exactness`** (exact / lossy-with-measured-residual); `to_logical` is always
  available.
- **No silent downcast, enforced** — `AspectSchema` declares, per aspect, the
  physical encoding, a permitted per-value error bound, and the timestamp unit.
  Sealing a segment under a declared schema **errors** (`SealError::Encode` /
  `SealError::ToleranceExceeded`) rather than losing precision beyond the
  declared bound. Over HTTP this surfaces as a `422 value_not_representable` — never a downcast.
- **Advisory encoding selection** — `recommend_encoding` picks the narrowest safe
  encoding within a tolerance, and columnar estimators report expected
  **bytes/point** (the north-star cost term) before anything is written.
- **Timestamp codecs** — integer-epoch timestamps (`TimeUnit` =
  seconds/millis/micros/nanos) with lossless **delta** and **delta-of-delta**
  transforms and **five** interchangeable second-difference codecs — per-value
  zig-zag + LEB128 **varint**, **RLE**, **fixed-width bit-packing**, a
  **Gorilla-style variable-length** codec, and **per-block adaptive (dynamic)
  bit-packing** — chosen per column by a smallest-wins selector. Each wins a different
  regime: bit-packing on regular/small-jitter series, RLE on long constant runs, Gorilla
  on **scattered single jitter** (isolated moderate spikes among regular intervals, where
  RLE cannot form runs and bit-packing must widen every value), and per-block adaptive
  bit-packing on a **mixed-magnitude** stream (a contiguous wide region among narrow runs,
  where a single global width overpays — 184 B vs 384–961 B for the other codecs on a
  256-value mixed corpus). A regular 1000-point column packs to ~12 bytes total.
- **Value-column codecs** — a value column is stored under its schema-declared physical
  encoding, and a **`ScaledI64`** column additionally chooses, via a self-describing
  selector byte, between a per-value zig-zag **varint**, **fixed-width bit-packing** of its
  mantissas, **per-block adaptive (blocked) bit-packing**, and **per-block
  Frame-of-Reference (FOR)** packing — bit-packing a regular scaled series (e.g. a
  2-decimal price ramp) to **37% below** the varint, the blocked codec confining a wide
  burst to the blocks it spans on a **mixed-magnitude** column, and FOR (subtract each
  block's minimum, pack the *unsigned* residual to the block's range — the standard
  FastLanes/ALP move) collapsing values **clustered at a high base** (a sensor reading
  near a fixed offset: mantissas near 1e9 store **88% below** the bit-packed
  alternative). Each codec is chosen only when strictly smallest, so a regular column is
  byte-for-byte unchanged; the realized figure is reported as
  `StorageEstimate.realized_value_bytes` / `value_codec`. The timestamp column keeps an
  *advisory* FOR estimate (`for_estimated_bytes`) — second differences are near-zero, so
  FOR rarely wins there. Every linear bit-packed codec decodes with a word-wise field read
  (one unaligned load and a shift/mask per value), so 1 Mi mantissas unpack in **1.09 ms**
  (fixed width) / **1.83 ms** (per-block)
  ([`weft-physical-type/benches/bitunpack.rs`](../weft-physical-type/benches/bitunpack.rs)), and
  1 Mi real BTC closes stored under FOR at scale 8 decode to floats in **1.66 ms**
  ([`weft-physical-type/benches/alp_vs_f64_codecs.rs`](../weft-physical-type/benches/alp_vs_f64_codecs.rs)).
- **Two-level delta cascade (opt-in)** — a **trending** `ScaledI64` column (a counter or
  monotone sensor whose magnitude every single-level codec pays for) is additionally
  compressible by a *cascade*: delta-transform the mantissas, then pack the differences with
  the smallest inner packer (varint / bit-pack / blocked / FOR / RLE). It is realized on disk
  as the `VAL_CODEC_DELTA_CASCADE` codec-chain descriptor (`write_value_column_cascading`,
  read back by the ordinary reader) and surfaced advisory-first in the bench
  (`StorageEstimate.advisory_delta_cascade_value_bytes`, schema v15). It is **opt-in** — the
  cascade beats even FOR broadly, so folding it into the default selector is a headline change
  held for owner sign-off; the default codec choice is unchanged.
- **Bit-sliced (transposed) value codec (opt-in, `bitsliced-codec` build feature)** —
  `VAL_CODEC_TRANSPOSED` stores a
  `ScaledI64` column's mantissas **bit-plane-major** in 1024-value tiles, so the decoder rebuilds
  eight lanes per plane byte with branch-free table spreads and a tile's width header drops the
  empty high bit-planes of a small-magnitude column. The decode kernel is checked against an
  external yardstick, the published `fastlanes` crate, at equal bit width
  ([`weft-physical-type/benches/fastlanes_yardstick.rs`](../weft-physical-type/benches/fastlanes_yardstick.rs),
  1 Mi values): WeftDB's decoder takes **0.78 / 1.50 / 2.32 ms** at widths 3 / 10 / 20 against
  `fastlanes`' **0.33 ms** — still **2.4–7× behind**, and that gap is an open roadmap item, not a
  design choice. It carries its **own** size function (`transposed_value_bytes`) and selector
  entry (`best_value_codec_transposed(max_overhead)`) rather than reusing the blocked figure, is
  random-access capable (so it does not regress the streaming point read), and is requested through
  `FrameOptions` / `Segment::write_to_with` or, from a deployment, `WEFT_SEGMENT_TRANSPOSED_MAX_OVERHEAD`.
  **Honest result: no read-path win over the linear codec.** Measured on a 1M-row zero-straddling
  column ([`weft-physical-type/benches/transposed_read.rs`](../weft-physical-type/benches/transposed_read.rs),
  2026-10-08, transposed vs linear): frame bytes **+0.08%** (1,251,057 vs 1,250,076), full decode
  **7.81 ms vs 6.87 ms**; with the slicing-by-16 frame CRC, windowed 1000-row range **638 µs vs
  632 µs** and single point read **820 µs vs 805 µs**. So the layout is byte-neutral and no faster
  (slightly slower) on reads; it stays **opt-in** and the
  default codec choice is unchanged.
  Note the codec is chosen only when a *strict* size win or within the caller's overhead ceiling —
  the ceiling may legitimately be set below 1.0, because per-tile widths with one header per 1024
  values can beat both a global width and the blocked codec's one-header-per-64. It is a
  bit-sliced layout, not the FastLanes layout (which keeps each value's bits together), and it
  is compiled only with the `bitsliced-codec` feature, pending patent review; without it the
  writer never selects it and reading a segment that uses it fails with an error naming the
  feature.
- **Block-level random access** — the fixed-layout value codecs support decoding a single value
  (or a sub-range) without materializing the whole column: `weftseg::read_value_at(bytes, i)`
  reads only the block covering row `i` (skipping earlier blocks by their headers) for the
  blocked/FOR codecs, reads bit `i * width` directly for the fixed-width bit-pack codec, and decodes
  only the covering tile for the bit-sliced codec — the point-lookup / late-materialization lever.
  `weftseg::read_value_range(bytes, start, len)` is its **windowed** sibling: every fixed-layout codec
  locates a value by walking its block/tile headers from the start of the stream, so resolving a
  window one value at a time re-walks that chain per row. The range read does the decode **once**,
  which is what keeps a windowed read on the 1024-value-tile bit-sliced layout from costing a whole tile
  decode per row. `weftseg::read_segment_point(bytes, t)`
  wires this up to the framed single-block segment — it skips the value block by its framing,
  decodes only the timestamps to find the row, and unpacks the one covering value block — so a
  point lookup **never materializes the value column** on a per-block codec (equal to a full
  decode + `value_at` for every frame; the non-block codecs fall back to that). `read_paged_segment_point`
  does the same for a paged frame, first pruning pages on their indexed min/max timestamp so only
  the surviving page is touched. A **regular (constant-stride) timestamp column** is resolved in
  closed form — `ts[i] = first + i*step`, so the row for an instant is `O(1)` with no timestamp
  materialization at all. Measured **~46× faster** point lookup on a 100k-row single-block FOR
  segment (56 µs vs 2.60 ms) and **~8.5× faster** on the paged frame (33 µs vs 279 µs), with the
  closed-form timestamp path a further **~3.4×** over an irregular column (56 µs vs 188 µs), identical
  bytes on disk ([`weft-physical-type/benches/pointread.rs`](../weft-physical-type/benches/pointread.rs)).
- **Checkpointed frames — sublinear point lookup on an *irregular* sorted column** *(opt-in;
  `write_segment_checkpointed` / `write_paged_segment_checkpointed`)*. The closed form above only
  serves a *regular* column; an irregular one has no closed form, so a probe had to decode the whole
  delta-of-delta timestamp stream. A checkpointed frame persists a sparse `(row, timestamp, delta)`
  index every `stride` rows next to a range-decodable per-block dod stream, so a probe binary-searches
  the index and decodes **only the blocks it walks** — the timestamp column is never materialized.
  Measured **~3.45× faster** point reads on a 100k-row sorted-irregular frame (352.94 ms → 102.42 ms
  for 64 probes) for **+0.41% frame bytes** at stride 1024; a *paged* frame gains only **~1.14×**
  (68.70 → 60.41 ms), because page pruning already bounds its decode to `rows_per_page`
  ([`weft-physical-type/benches/dodsearch.rs`](../weft-physical-type/benches/dodsearch.rs)). The codec tag
  is **additive** — every previously written frame still reads, with no format-version bump — and a
  checkpointed frame is byte-for-byte equivalent in behaviour to a plain one on every read.
  **Opt in** by setting `WEFT_SEGMENT_CHECKPOINT_STRIDE` (see the configuration table). The seal path
  then writes the index only where it genuinely pays, on three counts: the column is **sorted and
  irregular** (a *regular* one already resolves `O(1)` closed-form, an out-of-order one cannot be
  binary-searched), it has at least `WEFT_SEGMENT_CHECKPOINT_MIN_ROWS` rows, and the **codec override
  is affordable** — a checkpointed frame must use the range-decodable per-block codec, which costs
  ~3.5× on a Gorilla-shaped column and ~14× on an RLE-shaped one, so those are refused rather than
  bloated (`WEFT_SEGMENT_CHECKPOINT_MAX_CODEC_OVERHEAD`). It is **off by default**, so an unconfigured
  store's bytes/point are unchanged; making it the default is an open roadmap decision.
- **Realized headline bytes/point** — every headline bytes/point figure
  (`Segment::bytes_per_point`, `StorageEstimate.bytes_per_point` /
  `total_bytes_per_point`, the bench HTML `val B/pt`) reports the codec **actually
  written to disk**, not a fixed-width estimate (bench schema v10). The naive
  `len * width` figure is retained beside it (`Segment::logical_value_bytes`,
  `StorageEstimate.estimated_value_bytes`) as the uncompressed baseline, so
  `realized / logical` reads directly as the storage compression ratio.

#### Segment store (`.weftseg` + `weftdb::SegmentStore`)

- **Sealed, checksummed segments** — a `Segment` binds a typed value column and a
  delta-of-delta timestamp column with min/max timestamp/value stats, row/null
  counts, and a format version. The on-disk frame is hand-rolled, versioned, and
  **CRC-32-verified before parse**, so a corrupt or truncated file fails fast.
- **Multi-codec timestamps** — the timestamp block writes its second-difference
  stream under whichever of **five** codecs is smallest — fixed-width **bit-packing**,
  per-value zig-zag **varint**, **RLE**, **Gorilla** variable-length, or **per-block
  adaptive (dynamic) bit-packing** — chosen by a self-describing selector byte the reader
  dispatches on, routed through the single source of truth so the reported codec name
  always matches the bytes on disk. A regular series packs to a handful of bytes on disk
  (a 1000-point regular block stores in <20 bytes), so the bytes/point saving is
  *realized*, not just estimated. The **value block** carries its own codec selector too,
  so a `ScaledI64` column stores its mantissas under whichever of **varint**, **fixed-width
  bit-packing**, **per-block adaptive (blocked) bit-packing**, or **per-block
  Frame-of-Reference (FOR)** packing is smallest on disk.
- **Order semantics** — every segment records whether its timestamps are monotonic
  (`time_sorted`). Ingest can *enforce* order (`require_sorted` rejects an
  out-of-order batch rather than sealing it), and the per-aspect/store rollups carry
  an `unsorted_segments` count so out-of-order data is visible before it costs a
  point-lookup scan.
- **Order-signal read planner** — a single-instant point lookup
  (`SegmentStore::read_point`) prunes the index to the segments spanning the instant
  and resolves each with its persisted `time_sorted` flag: a sorted segment is
  **binary-searched**, an out-of-order one linear-scanned (the only sound search on
  unsorted timestamps). Both frame kinds resolve through the **streaming point read**
  (`weftseg::read_segment_point` / `read_paged_segment_point`, below) — no value-column
  materialization on a per-block codec, and a paged frame **prunes pages on their indexed
  min/max timestamp without decoding a column byte** before touching the one surviving page.
  `SegmentStore::read_points` resolves a **batch** of instants in one pass — the index is pruned
  once and each segment's timestamp column decoded once for the whole batch, so `N` instants
  sharing a segment cost one decode, not `N` (**~54× faster** for 64 instants on a 100k-row FOR
  frame than 64 single lookups — 67 µs vs 3.57 ms,
  [`weft-physical-type/benches/pointread.rs`](../weft-physical-type/benches/pointread.rs)).
- **Intra-segment reconciliation** — `SegmentStore::reconcile_segment`/`reconcile_aspect`
  rewrite an out-of-order segment into a sorted one in place (stable sort by
  timestamp, re-sealed at the same id, frame kind preserved), so it drops out of the
  `unsorted_segments` count and its point lookups binary-search.
- **Threshold-triggered reconciliation** — the `unsorted_segments` backlog drives a
  QuestDB-style trigger so the rewrite is paid only once out-of-order data is worth
  compacting, never on every late row: `reconcile_aspect_if_unsorted_exceeds` gates a
  single-aspect pass on the backlog, `reconcile_all_over_threshold` sweeps every
  declared aspect over the threshold, and a background timer daemon
  (`WEFT_RECONCILE_INTERVAL_SECS` / `WEFT_RECONCILE_THRESHOLD`) runs the sweep
  unattended. A threshold of 0 clamps to 1 (any out-of-order segment). Passes and the
  segments they rewrite are counted in `weft_reconcile_*` metrics; the sweeps
  themselves — runs, cancellations, breaker trips, tripped/busy skips — are
  counted in `weft_maintenance_*` metrics (ROB-21).
- **Hot/cold reconciliation** — `reconcile_aspect_hot_cold`/`reconcile_all_hot_cold`
  reconcile every *cold* (sealed) out-of-order segment on each pass but defer the
  *hot tail* (the most-recently-sealed segment) until the backlog reaches the
  threshold, so the actively-appended segment is not rewritten on every tick —
  QuestDB's "squash non-active partitions each commit, defer the active one" policy.
  Enabled on the daemon with `WEFT_RECONCILE_HOT_COLD` and on the reconcile endpoints
  with `?hot_cold=true`.
- **Cross-segment overlap signal** — a *sorted* segment whose time window a
  later-sealed segment re-enters (late data landing in an already-covered window) is
  not counted by `unsorted_segments`; `SegmentIndex::overlapping_count` reports these
  time-**overlapping** segments as a distinct `overlapping_segments` order-health
  count in the per-aspect and store-wide rollups.
- **Cross-segment overlap merge** — `SegmentStore::reconcile_overlaps`/`reconcile_all_overlaps`
  collapse each connected group of time-overlapping segments into one time-sorted
  segment, folding members oldest→newest with **newer-wins** (last-writer-wins /
  upsert) dedup on shared timestamps — the same answer a point lookup already gives
  across overlaps, and QuestDB's `DEDUP UPSERT` "last write wins on the designated
  timestamp" semantics. Drives `overlapping_segments` to zero; exposed on the reconcile
  endpoints with `?overlaps=true` and as a background daemon sweep
  (`WEFT_RECONCILE_OVERLAPS`).
- **Skip-identical merge** — when an overlap group's fold is exactly its lowest-id
  member's own rows (a replayed batch, say) and that member is time-sorted, the merge
  writes no frame: it keeps that member's row as it is, under the same version
  precondition a rewrite takes, and only deletes the others. Values are compared in
  their plain form, scale included, so `5.0` replaying `5` is still rewritten.
- **Split-not-rewrite merge** — `SegmentStore::split_segment` carves a sorted segment
  at a boundary into a cold prefix (kept id) + hot suffix (new id), and
  `reconcile_overlaps_with_policy` consults a size-based `SplitPolicy`: when an overlap
  component's cold prefix clears a byte floor **and** outweighs its hot suffix, only the
  suffix is merged and the large cold prefix is left untouched, so later late arrivals
  re-entering the hot window never rewrite it — QuestDB's partition-split write-amp
  bound. The default `reconcile_overlaps` keeps QuestDB's 50 MiB floor (small components
  full-rewrite); a floor is selectable with `?split_min_bytes=` on the per-aspect and
  store-wide reconcile endpoints and `WEFT_RECONCILE_SPLIT_MIN_BYTES` on the daemon.
- **Squash** — `SegmentStore::squash_aspect`/`squash_aspect_if_exceeds`/
  `squash_all_over_threshold` fold an aspect's segments back into one (newer-wins),
  bounding the fragmentation repeated split carve-offs create — QuestDB's
  `max.splits` squash trigger. Exposed as `POST …/{aspect}/squash?max_segments=` and on
  the daemon with `WEFT_RECONCILE_MAX_SPLITS` (squash aspects over the cap each tick,
  after the overlap merge that accumulates the splits).
- **Null/quality column** — a per-row presence bitmap (zero bytes for fully dense
  columns) makes gaps real: present values are stored densely and reconstructed
  as `None` on read.
- **Paged segments** — rows partition into fixed-height pages, each independently
  encoded with its **own stats**, behind a per-page index table: a reader prunes
  pages on min/max time/value **without touching a column byte** and seeks
  straight to the pages it needs.
- **Data skipping** — segment-level and page-level pruning by time, by value
  band, and by **quality** (segments/pages that overlap a window but hold only
  nulls there are skipped). A **range read over a regular (constant-stride)
  block-coded segment** goes further — `read_segment_range` computes the row
  window in closed form and unpacks only the present values inside it, so a
  selective range decodes ~`window` values, not the whole segment (**~47× faster**
  for a 100-row window over a 100k-row FOR frame — 58 µs vs 2.73 ms,
  [`weft-physical-type/benches/pointread.rs`](../weft-physical-type/benches/pointread.rs)).
- **Control plane** — `SegmentIndexStore` persists one descriptor per sealed
  segment in libSQL and answers range queries with SQL pruning;
  `CatalogStore`/`AspectCatalog` register the database → subject → aspect
  hierarchy with declared schemas (declare once, seal by lookup — an undeclared
  aspect is refused, not guessed); per-aspect rollups, kept in `segment_index.db` and
  written in the same transaction as the seal, make aspect-wide stats (including realized **bytes/point**) an O(1) read, always
  re-derivable from the segment index.

#### Arrow & Parquet interchange (`weft-arrow`, `weft-arrow-store`)

- **Lossless Arrow batches** — sealed segments and stored reads convert to/from
  Apache Arrow `RecordBatch`es: a lossless text form, plus a **typed fast path**
  (`F64 → Float64`, `F32 → Float32`, scaled integers → **exact `Decimal128`**).
  Paged segments stream one batch per page.
- **Wire formats** — Arrow **IPC stream** bytes and **Parquet** files (embedding
  the Arrow schema so WeftDB's time-unit/encoding metadata survives), both
  directions: export a stored range, or ingest a Parquet file into a declared
  aspect under the full no-silent-downcast guarantee.
- **Lean core preserved** — the `arrow-*`/`parquet` dependency tree lives only in
  these leaf crates; `splimes`/`weftdb`/`weft-physical-type` stay arrow-free.

---

### The Analytics Pipeline

The `weft-orchestration` crate provides a fluent **`Pipeline`** API. Each aspect
has exactly one pipeline, persisted to its `pipeline.db`, so runs are incremental
and conflict-free. A pipeline can host multiple dictionaries and multiple detectors.

```text
 Measurements ─▶ Batches ─▶ Processed Batches
                                   │
                                   ▼
                          Dictionaries (1..N)        Event Detectors (1..N)
                          extract patterns           peaks · valleys ·
                                   │                  thresholds · monthly · …
                                   ▼                          │
                               Patterns ───── correlate ──────┤
                                                              ▼
                                  Events ─▶ Correlations ─▶ Signals
                                                              │
                                                              ▼
                                          query_probability(event, time)
```

**Built-in event detectors** (in `weft_orchestration::detectors`):

| Detector | Description |
|----------|-------------|
| `detect_monthly_increase` | Months where the value rises ≥ a threshold start-to-end. |
| `detect_peaks` / `detect_all_peaks` | Global / all local maxima. |
| `detect_valleys` / `detect_all_valleys` | Global / all local minima. |
| `detect_threshold_crossing_up` / `_down` | Upward / downward threshold crossings. |
| `detect_drawdown` | Significant value drops. |

You can also register **custom detectors** with the `event_detector_fn!` macro, and
run pipelines across many aspects in parallel with `run_all_pipelines` /
`run_subject_pipelines`.

---

### Dataset Compression

Long-running deployments accumulate huge volumes of raw measurements. The
compression module (`weftdb::compression`) reduces storage while preserving the
shape of the data, configured per-aspect via `CompressionConfig`:

- **Time-based** — recent data within a "pure" window (e.g. the last 7 years) stays
  uncompressed; older data is progressively compressed across configurable **tiers**
  with `Linear`, `Exponential`, or `Custom` aggressiveness scaling.
- **Size-based** — compress until total storage fits within a target (e.g. 10 GB),
  hitting the oldest data hardest. Takes precedence over time-based.

Compression works by interpolating to a coarser resolution and applying
slope-change simplification to drop redundant points. Newly inserted data inside a
compressed range marks a **dirty region** for targeted re-compression. Progress is
reported live (phase, tier, aggressiveness, time range) — surfaced in the TUI.

```rust,ignore
use weftdb::{CompressionConfig, TimeBasedCompressionConfig};

let config = CompressionConfig::time_based(
    TimeBasedCompressionConfig::default_seven_years()
);
let aspect = db.track_aspect(&subject_id, "temperature", &Resolution::Hours, Some(config)).await?;
let summary = aspect.compress(&db).await?;
```

---

## Benchmarking

Weft-Bench (`weft-bench`) is WeftDB's reproducible, correctness-gated benchmark
harness — both an internal engineering suite and a public, customer-runnable
diagnostic. Every number it emits ships with the dataset seed, the workload
profile, and a correctness verdict.

> Policy: *WeftDB benchmarks guide real engineering decisions, not synthetic wins.*
> A latency number is only publishable when its correctness check passes.

What it does today:

- **Seeded workload profiles** — the flagship `interpolation-heavy-irregular`
  profile generates an irregularly-spaced, gap-containing series
  (`ChaCha8Rng`, published seed → byte-for-byte reproducible). The underlying
  analytic signal is shape-selectable (`MultiSine` | `Sawtooth` | `Step` |
  `DampedSine`) and doubles as the accuracy ground truth. By default each sample keeps
  its float's exact binary expansion (~50 significant digits), so a zero-noise sample sits
  exactly on the ground truth; `--decimals N` rounds samples to N places instead, which is
  what throughput runs should use: on 100k samples (86,401-point output, 20 reps, PASS,
  2026-10-09) the exact-expansion series interpolates in p50 **51.0 ms** against **25.5 ms** at
  two decimals, because splimes converts every input to `f64` and long decimals take
  `bigdecimal`'s slow conversion path (`weft-bench --synthetic --points 100000 --decimals
  <2|full> --no-gpu-calibrate --reps 20`; three runs each, 50.4–53.7 vs 24.6–25.8 ms).
- **Storage, read & aggregation workloads** — beside the flagship interpolation
  run, four parallel workloads exercise WeftDB's own hot paths, each with its own
  correctness gate and p50/p95/p99 latency: **`point_lookup`** (`--point-lookup`)
  seals a `.weftseg` segment and times the streaming point read
  (`read_segment_point`/`read_segment_points`, single or batch, single-block or
  paged via `--pl-rows-per-page`, regular closed-form vs irregular), gated against
  the full-decode value — also over a real corpus with `--pl-csv` (1M real BTC closes:
  a 128-instant batch at p50 **2.43 ms** single-block vs **0.90 ms** paged at 8,192 rows/page,
  `weft-bench --point-lookup --pl-csv database/datasets/btc_1min.csv --csv-value-col 4
  --csv-skip 3000000 --pl-rows 1000000 --pl-queries 128 [--pl-rows-per-page 8192] --reps 50`);
  **`range_fetch`** (`--range-fetch`, real corpus via `--rf-csv`: 32 × 100-row windows over 1M
  real BTC closes at p50 **60.8 ms** single-block vs **17.8 ms** paged) times the windowed
  range read; **`compression`** (`--compression`) reports realized bytes/point, the
  value-column compression ratio, and decode throughput, gated on an exact
  round-trip — over a seeded shape, or a **real corpus** with `--comp-csv <FILE>`
  (`--csv-value-col`, `--csv-skip`; values read as exact decimal text; `--pl-csv` does the same for `point_lookup`). On 1M real
  BTC/USD one-minute closes (rows 3M onward of `btc_1min.csv`) it measures **4.22 B/point
  realized** (`scaled_for`, exact), full-decode **20.8M points/sec** (p50 52.7 ms, 5 reps),
  and an advisory decimal-exponent FOR footprint of **1.70 B/point**
  (`weft-bench --compression --comp-csv database/datasets/btc_1min.csv --csv-value-col 4
  --csv-skip 3000000 --comp-rows 1000000 --reps 5`); and **`downsample`** (`--downsample`) times WeftDB's canonical
  [`weft-reduce`](../weft-reduce) reduction into grid-aligned buckets with a
  `--ds-aggs` selector over `min`/`max`/`avg`/`sum`/`first`/`last`/`p50`…`p99`/`twa`/`twa_linear`/`twa_bucket_end`/`sketch_p50`…`sketch_p99`.
  `--ds-parallel <N>` reduces in N chunks via mergeable partial reductions (identical
  buckets to serial, asserted by test) — measured **14.7× at 64 chunks** on a quiet 16-core box
  (441.2 ms → 30.1 ms, 1,134,659 → 16,921,104 points/sec, `--ds-aggs sketch_p99`, 500k points,
  5 reps, correctness PASS); a re-run on 2026-10-08 at load average ~19 measured 327.3 → 48.5 ms
  (6.7×).
  The real-corpus figures in this bullet come from `btc_1min.csv`, a local file not distributed
  with the repository (see [Ingest](#ingest)); point `--pl-csv` / `--rf-csv` / `--comp-csv` /
  `--ds-csv` at a CSV of your own to run the same workloads on real data. **Do not quote the
  generated storage corpora as performance figures: they flatter WeftDB.** Measured back to back
  on 2026-10-11 at 1M rows (load average ~210): the generators seal at 0.53–0.92 B/point against
  4.22 for real closes, and the reads run faster in proportion: a 128-instant point batch 0.66 vs
  1.58 ms single-block and 0.51 vs 0.75 ms paged, 32 × 100-row windows 17.7 vs 48.1 ms and 9.0 vs
  14.8 ms. Full-decode throughput is the exception (~22M points/sec for every shape and the real
  series). The downsample generator errs the other way (see above).
  The underlying point/range read speedups are quantified at the codec layer in
  [`weft-physical-type/benches/pointread.rs`](../weft-physical-type/benches/pointread.rs).
- **Gap fill** (`--gap-fill`) — the shape of TSM-Bench's interpolation query Q5
  (`SAMPLE BY … FILL(LINEAR)`): a seeded series loses whole outages (runs of buckets,
  `--gf-outage` percent of them, `--gf-outage-len` buckets on average), and the timed query
  reduces what is left and fills every empty bucket with `weft_reduce::fill`
  (`--gf-fill linear|prev|null|<decimal>`). It is gated on a dense grid whose synthesized
  (`count == 0`) buckets are exactly the outages, and it **scores the filled values** against
  the mean of the generator's noise-free signal under each outage bucket. One day of one-second
  samples into minute buckets (70,020 surviving samples, 1,440 buckets, 273 filled; 10 reps,
  PASS, 2026-10-09, load average ~15): `linear` p50 **4.70 ms**, RMSE **0.87** (max error 2.54);
  `prev` 3.73 ms, RMSE 6.36; the constant `50` 4.69 ms, RMSE 13.72; `null` 3.51 ms (nothing to
  score). At 1M generated samples (809,920 surviving, 16,667 buckets) a linear fill takes
  62.4 ms against 63.5 ms for `null`, so the fill itself is lost in the reduction's noise
  (`weft-bench --gap-fill [--gf-points 1000000] --gf-fill <M> --reps 10`). `--gf-csv <FILE>` cuts
  the same outages from a **real** series and scores the fills against the real values removed;
  the series' own empty buckets are filled too but not scored. On 1M real BTC/USD one-minute
  closes (2017-09-14 to 2019-08-10, mean $7,336; hourly buckets, 3,168 of 16,667 hours cut;
  10 reps, PASS): `linear` p50 **57.2 ms**, MAE **$49.27** (0.67% of the mean), RMSE $91.77, worst
  $957.18; `prev` MAE $76.45, RMSE $147.23; `null` 55.1 ms (`--gf-csv database/datasets/btc_1min.csv
  --csv-value-col 4 --csv-skip 3000000 --gf-points 1000000 --gf-bucket h`; the local corpus
  described under [Ingest](#ingest), not distributed with the repository). `--gf-fill cubic` /
  `quadratic` fill with a splimes spline through the bucket values instead (`Fill::Spline`).
  That is **not a general win, and the default stays `linear`**: on the smooth generated signal a
  cubic fill cuts RMSE **7.5×** (0.115 vs 0.865), but on real BTC closes, which move close to a
  random walk, linear is more accurate — hourly MAE $49.27 linear vs $55.34 cubic vs $61.32
  quadratic, and at one-minute buckets (187,421 filled minutes, outages averaging three) $6.79
  vs $8.37 — while the spline costs ~14% more time (64.8 vs 56.7 ms hourly; 10 reps,
  2026-10-09, load average ~6). On real smooth physical signals the answer depends on the outage. NOAA NDBC buoys 41008, 44013 and 46042, 2022–2024, give nine 10-minute series (water temperature, air temperature, pressure; 72k–154k readings each). Each was cut to hourly buckets with 20% lost to outages, under five outage placements per outage length (540 runs, all PASS). With outages averaging **2 hours**, cubic has lower RMSE than linear on 7 of 9 series, most on pressure (0.78–0.84× linear's RMSE, all five placements). At **6 hours** it is lower on 4 of 9. At **24 hours** linear is lower on 8 of 9, and cubic's RMSE is up to 1.9× linear's, most likely because a spline through a day-long hole overshoots the daily cycle. The spline costs ~15% more time (median p50 23.5 vs 20.4 ms). Reach for the spline on smooth physical signals with short gaps, not on prices or long outages (`scripts/bench/ndbc_to_csv.py` builds the corpus; `weft-bench --gap-fill --gf-csv <corpus> --gf-bucket h --gf-outage-len 2 --gf-fill cubic`).
  Q5's literal 5-second buckets are expressible since bucket widths landed (`width: "5s"`, or
  `?resolution=5s` on the downsample endpoints); the `--gap-fill` workload itself still buckets
  by one unit (`--gf-bucket`).
- **Sparse block scans** (`--sparse`) — the input a presence bitmap is supposed to pay for. A
  seeded grid of `--sp-series` series × `--sp-blocks` blocks of `--sp-rows` rows (default 16 ×
  256 × 128) is cut open cell by cell: each (series, block) cell survives with probability
  `--sp-density` percent (default 20), and the result is held as one nullable f64 column per
  series — an Arrow buffer plus its validity bitmap, so a hole is a hole in a column rather than
  an `Option` in a `Vec`. The timed operation is the block-aligned mean scan: a pass per column
  that has to look at every block, present or not, because nothing in the column yet says which
  blocks hold values. It is gated cell by cell against the generator's own per-cell means.
  The report records the grid and the **observed** missingness rather than the requested density,
  because the two are not the same number — a coin flip per cell lands where it lands — and a
  published figure has to name what was actually absent from the table it measured.
  `--scale tiny|small|medium|large` sets the size knobs of the sized workloads (`--sparse`,
  `--gap-fill`, `--downsample`), filling only the knobs left at their default, and writes the
  preset into the profile name so a 32-series grid is never compared against a 64-series one as
  though they were one run.
- **Ingest and its growth curve** (`--ingest --uci FILE`) — seals one UCI household-power
  column into a fresh `SegmentStore` in `--ingest-batch` rows (default 1,024) and gates on an
  exact read-back of every row. `--ingest-growth 1M,10M,100M,1B` grows one store through those
  checkpoints instead (#145), laying the real corpus end to end in time rather than generating
  values (the generated ingest corpus flatters WeftDB; see ROADMAP, *Benchmark hygiene*). Each
  stage reports its seal throughput, per-batch p50/p99 and the segments and bytes the store then
  holds (schema v24 `growth`), and is gated on the store's row count, time span and segment
  order plus an exact read-back of the first and last 65,536 rows; each checkpoint is written as
  its own report and manifest as soon as it passes. Measured 2026-11-01 (`Global_active_power`,
  2,049,280 rows per copy): with **65,536-row batches** ingest holds **3.9M rows/s** to 10M,
  3.8M at 100M and **3.2M at 1B** (15,616 segments), batch p99 18 → 27 ms, 1.34 B/pt throughout;
  with the default **1,024-row batches** it falls from 141k rows/s at 1M to 107k at 100M (97,693
  segments), batch p99 8.9 → 17.0 ms, 1.41 B/pt. Small batches cost more as segments pile up:
  a stopped 1B attempt at 1,024 rows was down to about 40k rows/s near 400k segments (counted
  from the store's files, not a gated result). Batch your writes, or compact.
- **Online ingest + query** (`--ingest --ingest-online READERS`, #145) — seals the corpus (laid
  end to end to `--ingest-online-rows`) once with nothing else running, then again while
  READERS tasks query it without pause: half the queries end at the newest sealed row, half
  start anywhere in what is sealed, each `--ingest-online-window` rows (default 1,440, a day of
  minutes) and each compared exactly with the corpus. The same queries then rerun on the
  finished store. A read the store refuses is counted and fails the gate (schema v25 `online`).
  Measured 2026-11-01 over 100M rows in **65,536-row batches**: ingest holds 6.4M rows/s with
  one reader and drops to 6.1M with four and 5.6M with eight; query p50 is 1.0–1.8 ms during
  the ingest and **2.9–5.1 ms on the finished store**, every query exact. That the finished
  store is the slower one is a finding: a 1,440-row read costs about **1.8 µs per segment the
  store holds** (p50 0.53 ms at 157 segments, 1.43 ms at 781, 2.89 ms at 1,562), because the
  time prune walks the index from the oldest segment. At **1,024-row batches** (10M rows) reads
  during the ingest are **refused with `database is locked`**: one reader was refused 4,567 times
  while 2,848 reads were answered, four readers 16,452 times against 10,314 (a refused read
  returns at once and is asked again, so these count attempts, not a share of reads); the
  segment index's connections set no busy timeout. Both are engine fixes, tracked
  apart from the bench. (This workload runs on a multi-threaded runtime of its own, so its
  ingest rates are not comparable with the growth curve's single-threaded ones.)
- **Compressed query** (`--ingest --compressed-query QUERIES`, #145) — seals the corpus once,
  then per window size (1h, 1d, 1w, 30d, 1y of minutes) runs seeded windows two ways: reduced
  inside the store (`downsample_range`: min, max, avg, sum, first, last per hour) and decoded
  first (`read_time_range`, then the same reduction). The two answers must be equal and account
  for every row, or the size fails its gate; one report per size (schema v26). On UCI
  (2026-11-01, 200 queries per size, all exact) the in-store path wins only once a window spans
  many rows: at 64k-row batches and 100M rows (1,561 segments, 1.34 B/pt) it is 2.5× faster for
  a year (12.7 vs 31.9 ms p50) and 1.3× for 30 days, but even for an hour (60 rows) both take
  ~2.9 ms — the per-segment prune cost above, not the decode, sets the floor (0.59 ms at 156
  segments, 8.4 ms at 9,769 from 1,024-row batches).
- **Both read findings above are fixed** (#145 engine slice): the time prune now seeks the time
  index between `start − widest span` and `end` instead of walking every segment, and reads wait
  out a lock instead of failing. Rerun on UCI: the 1,024-batch online runs pass with **0 refused
  reads** and query p50 2.9 → 0.16 ms; at 64k batches and 100M rows idle p50 is 2.9 → 0.38 ms
  (one reader) and 5.1 → 0.52 ms (eight); a compressed query of an hour at 9,769 segments is
  8.4 → 0.13 ms, and the in-store reduction now wins from a week (1.8×) to a year (3.0–3.4×).
- **Analytics pipeline** (`--ingest --analytics-pipeline ROWS`, #145) — captures the corpus'
  first rows into a legacy minute-resolution aspect (`WEFT_DATA_DIR` must point at scratch
  space), holds back a tail (`--analytics-tail`, default a tenth), and times the orchestration
  pipeline's first run stage by stage — prepare (`--analytics-batch` rows per batch), patterns,
  events, correlate, signals — then the incremental `run()` after the tail lands. The gate: the
  peak and valley detectors must report exactly the global extremes the raw rows hold, in every
  rep (schema v27 `analytics`). On UCI at 60-row batches (2026-11-02, all exact):

  | rows (reps) | prepare | patterns | events | correlate | signals | incremental | signals out |
  |---:|---:|---:|---:|---:|---:|---:|---:|
  | 10k (3) | 82 s | 9.1 s | 0.12 s | 0.56 s | 1.4 s | 30 s | 9,549 |
  | 30k (3) | 394 s | 58 s | 0.38 s | 2.2 s | 4.3 s | 149 s | 119,055 |
  | 100k (1) | 1,290 s | 518 s | 6.5 s | 8.7 s | 16 s | 225 s | 226,506 |

  Preparation dominates and grows faster than the rows (×4.8 for ×3, then ×3.3 for ×3.3), and
  pattern extraction faster still (×6.4, then ×8.9). The pattern and signal counts move a little
  between runs (6–8 patterns at 30k); the extremes the gate checks do not. Building it found two
  engine faults, both fixed: opening a legacy `Database` read every process in `/proc` (event
  detection on 3k rows 0.9 s → 21 ms), and past 50,000 points `analyze_range` resampled off its
  step grid, which at 100k rows moved the detected peak 400 s.
- **Vendor-neutral adapters** — every system is driven through the
  `SystemAdapter` trait: the WeftDB reference adapter (splimes' `Interpolator` on `Backend::Auto`),
  a precision-aware **portable linear baseline** (fair-protocol class C), and a
  **forward-fill/LOCF baseline** (class B — the in-process mirror of
  `FILL(previous)` / `locf()`).
- **Quality beside speed** — reconstructions are scored against the analytic
  ground truth: **RMSE / MAE / max-error / bias**. Honest finding, surfaced not
  hidden: on smooth `multisine` (and `step`) WeftDB's cubic leads on RMSE, but on
  `sawtooth` the portable linear baseline out-accuracies the cubic, which
  overshoots sharp discontinuities.
- **Fair-protocol statistics** — p50/p95/p99 + min/max/mean/stddev with
  **seeded bootstrap confidence intervals** (mean, stddev, p50, p95, p99; the maximum has none,
  since a resample's maximum can only fall), and an end-to-end timing breakdown
  proving the latency distribution times only the adapter call, never setup. Every result keeps
  its **raw samples** (`samples_ns`, schema v28; `weft-xbench` reports v5 do the same), so the
  summary can be recomputed and runs pooled. `weft-bench verify` refuses a short test — p50 under
  a minute — resting on fewer than **10 timed samples** (`--accept-advisories` lets it through,
  as it does a dirty tree); `weft-xbench` now defaults to `--reps 10`.
- **Result digests** — every result carries `correctness.result_sha256`, a SHA-256 over its
  canonical output (one `key,value` row per output row, decimals normalized), so two runs, two
  builds or two adapters can be shown to give the *same* answer, not just the same count: the
  in-memory and store-backed interpolation adapters hash identically. Read-heavy workloads hash
  what they checked (the verified windows, every query's buckets); the online workload's
  concurrent reads and the GPU pool's discarded outputs carry none. A storage estimate whose
  recorded error exceeds the tolerance it was selected against is no longer publishable.
- **Several runs per report** (`weft-bench combine --out FILE <RUN.json>...`) — a run's own
  intervals bound where *that run's* median sits, not where the next one's will. Three
  `--synthetic --reps 20` runs of one build on one machine (2026-11-02) had p50s of 11.2, 7.9 and
  8.8 ms, and `compare` called run 1 against run 2 a **+41.9% regression with separated
  intervals**. `combine` pools the runs' raw samples and redraws each interval runs-first (a
  two-level bootstrap), so the spread between runs is inside it (here 7.9–11.2 ms), and records
  each run's p50 and the spread (`between_run`). Two combined reports of the same build then
  compared clean. A run whose result digest differs fails the combined result; every run's
  manifest must verify and name the combining binary's clean revision, and the combined report
  gets its own manifest.
- **Saturation sweeps** (`weft-bench sweep KNOB=v1,v2,… [--out-dir=DIR] -- RUN ARGS`) — one
  setting says how fast a run was there, not where it stops getting faster. The sweep runs the
  benchmark once per value of any run flag (`--ingest-batch`, `--ingest-online`, `--points`,
  `--sp-series`, …) or of the worker pool (`threads`, via `RAYON_NUM_THREADS`), each value's
  report and manifest in `DIR/<knob>=<value>`, and lays every result out as a curve in
  `sweep.json` and `sweep.md`, naming its knee: the first value past which a step buys under 10%
  more throughput. On UCI (2026-11-02), 2M-row ingest went 109k → 493k → 1.56M → 3.19M → 4.57M
  rows/s from 1,024- to 262,144-row batches: no knee in range.
- **Seeded query mix** (`--ingest --query-mix OPS`) — the soak harness's lane model replayed
  against one store: each operation ingests a batch, looks up a point or scans a range, its lane
  drawn from the seed and its index (`--query-mix-weights INGEST,POINT,RANGE`, 60,20,20 by
  default), so a published seed regenerates the exact sequence. Reads are checked exactly against
  the corpus and each lane is a report of its own, digest included.
- **Post-compaction reads** (`--compressed-query-compact ROWS`) — after the compressed-query
  windows, the store is compacted to ROWS-row segments and the same windows asked again as
  `-compacted` results, each gated on answering exactly as before. On 10M UCI rows sealed in
  1,024-row batches the squash to 65,536-row segments (9,769 → 153 segments, 1.414 → 1.341
  B/pt) took **694 s** on 2026-11-02 under load and 361 s on a quiet machine, nearly all of it
  one keyed `segment_index` delete per merged segment under Turso's MVCC. Since #507 a group's
  rows go in one guarded delete and the squash takes **31–43 s** (2026-11-03, three runs).
  Every window answers identically. The index is checkpointed after a squash, without which
  every later read walked the deleted rows' versions (an hour's p50 2.2 ms), and a merge's
  output is paged at 4,096 rows, so a small window skips the pages it does not touch instead
  of decoding a 65k-row value column from its start (an hour 0.50 ms single-block). With both,
  an hour went 0.18 → 0.25 ms, a day 0.25 → 0.30 ms and 30 days held (1.51 → 1.50 ms), while
  the year window got faster (13.8 → 11.3 ms); the store went 1.414 → 1.357 B/pt, where
  single-block output gave 1.341 (2026-11-03).
- **Failure tests** (`--ingest --failure kill-ingest|kill-ingest-tagged|kill-compaction|kill-compaction-tagged|corrupt-segment|corrupt-segment-tagged|all`) — a
  benchmark of a healthy store says nothing about the one a crash leaves. A child process (this
  binary) seals the corpus, or compacts a store of it, and is killed with `SIGKILL` at a seeded
  point; or one seeded byte of a closed store's segment is flipped. The reopened store must hold
  every acknowledged row exactly, at most the batch in flight beyond them, and set a damaged
  segment aside rather than serve it: open-time recovery quarantined the frame for every one of
  143 byte positions flipped in a probe. `kill-ingest-tagged` (TAG-12) kills the child while it
  ingests every batch into three tagged series of one aspect (`host=s0..s2`, each holding
  different values) through the tagged ingest path: each series must hold exactly its own
  acknowledged rows, only the series in flight may hold one batch more, and every series must
  then resume and finish whole. `kill-compaction-tagged` kills a compaction of those three series
  (sealed batch by batch, so their segments interleave): every series must still hold all of its
  rows exactly, `fsck` must quarantine nothing, and a rerun of the compaction must keep them exact.
  `corrupt-segment-tagged` flips a byte in a store of those three series: every row a series still
  serves must be its own right value, and because a segment belongs to one series, at most one
  series may lose rows. `--failure-rows` sizes every test's store; `--failure-tagged-rows N` feeds
  each series of a tagged test `N` rows instead (default: `--failure-rows` per series, so a tagged
  test does three times the work of its untagged twin).
  Each test is one report; its latency is the reopen time, and its `input_points` are the rows it
  fed across every series.
- **Crash matrix** (`--ingest --crash-matrix`, `scripts/crash-matrix.sh`, `.github/workflows/crash-matrix.yml`) — the subprocess SIGKILL soak as one judged matrix (D-S21, SOA-9 `crash_kill9`): every failure test at every matrix seed (3 seeds by default, `--crash-matrix-seeds`), one report holding every cell, and the run fails if any cell fails. The script adds the fault-injection crash matrix (`weftdb`'s swap-point matrix, the orchestration legacy-queue crash test, the server's poisoned-ready test) and stages the report through EVI-4's artifact pipeline as the `bench-report` artifact. The script feeds each series of a tagged cell a third of `--rows` (rounded up; `--tagged-rows` overrides it), so every tagged cell does its untagged twin's total work (#979). The matrix claims process-crash durability only: a kill soak cannot see a missing fsync, so the privileged power-loss validation stays an owner task.
- **More report surfaces** (`--markdown-report`, `--csv-report`, `--prom`, or
  `weft-bench export REPORT.json --format md|csv|prom`) — the same results as a Markdown table, CSV
  and Prometheus text, every row with its gate. `bench/grafana/weft-bench.json` is a dashboard over
  the Prometheus text, which hides no failing gate behind a fast number.
- **Three interpolation classes** (`weft-xbench`, report v7) — each engine is asked for the grid
  three ways where it can be: its native fill (class A), the linear reconstruction in its SQL
  (class B) and every knot fetched into the Rust client and interpolated there (class C). Most
  native fills answer a different question — TimescaleDB, QuestDB, InfluxDB 3 and IoTDB average the
  knots per bucket and draw lines between the averages without extrapolating, and ClickHouse's
  `INTERPOLATE` carries the last value forward — so class A is gated on the grid's shape and
  reported with its unfilled instants, its distance from the line and its RMSE, not raced. B and C
  are timed against WeftDB, each class with its own verdict. Where an engine picks among join
  strategies, each is run and published (`clickhouse-double-merge`, `questdb-double-linear`).
- **Cross-engine runs, pooled and pinned** (`weft-xbench`, report v6) — each gate carries an
  `answer_sha256` of its arm's answer, so separate runs of one arm can be shown to agree;
  `weft-xbench combine RUN.json… --out DIR` pools runs as `weft-bench combine` does, and the
  rendered report calls a win or a loss only where the pooled intervals separate *and* every
  run's median falls the same way. A report of a single run says so. The run manifest records the
  input files' and binary's SHA-256 and, with `--container ENGINE=NAME`, each engine container's
  image digest, command line and environment, with secret-looking variables redacted.
- **Storage estimate** — each result carries a `StorageEstimate` (recommended
  encoding + value/timestamp/total **bytes/point**) computed by
  `weft-physical-type` over the actual columns. It also surfaces **advisory
  potential-saving** estimates for codecs not yet realized on disk: the best-of
  f64 value codec (Gorilla / Chimp / **Chimp128** XOR, `advisory_best_f64_bytes` /
  `_codec`) for a lossy `F64` column, and the **Sprintz FIRE** forecaster's
  footprint on the timestamp column (`advisory_fire_timestamp_bytes`), and the
  **decimal-exponent FOR** value codec (`advisory_dfor_value_bytes`, schema v17,
  present only when it beats the realized codec — e.g. a `ScaledI64` column whose
  scale is forced by a few high-precision values; real BTC closes measure 13.58 vs
  33.74 bits/value in
  [`weft-physical-type/benches/alp_vs_f64_codecs.rs`](../weft-physical-type/benches/alp_vs_f64_codecs.rs)),
  plus two timestamp-column what-ifs (schema v18), each present only when it beats the
  realized codec: `advisory_common_multiple_timestamp_bytes` (the GCD of the deltas
  factored out — millisecond-precise instants stored in microseconds measure 20 → 10
  bits/value in
  [`weft-physical-type/benches/timestamp_vs_pco.rs`](../weft-physical-type/benches/timestamp_vs_pco.rs))
  and `advisory_delta_for_timestamp_bytes` (first-order deltas under per-block FOR, for
  independent random intervals: 20.0 → 19.4 bits/value)
  — each a *what-if* number the adopt-or-drop decision reads, never a realized
  headline claim. The f64 codecs and FIRE live behind `weft-physical-type`'s
  `experimental-codecs` feature, which only `weft-bench` enables.
- **Reports** — a `BenchReport` JSON artifact (run metadata + a best-effort
  hardware probe: CPU model, cores, RAM, and the kind/file system/mount of the disk under the working directory) under `reports/json/`, plus a
  self-contained **HTML** view (`--html`) with the most-accurate row highlighted, and a flat
  **Parquet** results table (`--parquet`, same stem): one row per result with the run metadata
  repeated (machine, GPU and driver, workload, latency percentiles, throughput, timing,
  correctness, nullable accuracy and storage columns), so a directory of runs reads as one
  dataset in DuckDB, Polars or Grafana.
- **GPU memory stability** (`--gpu-memory`, needs a hardware GPU) — rounds of GPU
  interpolations (`Backend::Gpu`, cubic, `f64`) at mixed output sizes (`--gm-sizes`, default
  16 Ki, 1 Mi and 4 Mi points, seeded order), sampling splimes' buffer-pool statistics after
  every call; gated on full finite grids, idle pool bytes never over the cap, and no idle-byte
  growth after the first round. The report's `gpu_pool` block (schema v22) records the cap and
  the buffer sets created, reused and evicted. On the RTX 4070 Ti SUPER (driver 610.57.04; 20
  rounds, 60 calls, 2026-10-09): with splimes' default 512 MiB pool, **2 buffer sets created in
  all, none after the first round, 58 reuses, 0 evictions**, idle bytes steady at 112 MiB, p50
  8.29 ms per call, 152M output points/sec; with `--gm-pool-mib 32`, 20 evictions and 19
  re-creations (the 4 Mi-point set churns every round) at an unchanged p50 of 7.96 ms, so on
  this GPU eviction churn costs nothing measurable next to the kernels.
- **First rep apart from the rest** — every result with two or more reps records its first
  timed rep separately from the warm ones (`cold_warm`, schema v21; printed as `first rep`
  and in the Parquet table), while `latency` still covers every rep. It is first-in-process,
  not OS-cold (the data is already in memory). Measured 2026-10-09 (release, default knobs
  unless noted): interpolation (100k two-decimal samples) 1.00× the warm p50, downsample (500k,
  hourly `avg`) 0.99×, range fetch 1.04×, gap fill 1.13×, point lookup 1.30×, and
  **compression 4.93×** (1.198 vs 0.243 ms), so that workload's p95 over 10 reps is its first
  decode.
- **The engine the server runs** — an interpolation run first calls
  `splimes::calibrate()` once, as `weft-server` does at startup (skipping a
  CPU/software adapter the same way), so `Backend::Auto` uses rayon and the GPU
  where they are faster on this machine. The calibration, GPU, its driver version and
  the thresholds are printed and recorded in the report's `metadata.engine` (schema v16;
  `gpu_driver` since v20);
  `--no-gpu-calibrate` skips it and records splimes' defaults. There is no
  counterpart to the server's `WEFT_GPU_CALIBRATE=force`: on a software adapter the
  bench always skips calibration, so there it cannot reproduce a server started with
  `force`.
- **ILP / TSBS input** — a `.lp` / TSBS file drives the same harness, correctness
  gate, and reporting via the shared `weft-line-protocol` parser.

```sh
# Benchmark a line-protocol file, WeftDB vs the portable baselines, JSON + HTML report:
cargo run -p weft-bench -- \
    --input data.lp --field usage --spline cubic --resolution minutes --compare --html

# Seeded synthetic mode — the only mode with a known ground truth, so it also scores accuracy:
cargo run -p weft-bench -- \
    --synthetic --points 300 --noise 0 --shape sawtooth \
    --spline cubic --resolution minutes --reps 5 --compare

# Storage/read/aggregation workloads over WeftDB's own hot paths:
cargo run -p weft-bench -- --point-lookup --pl-rows 100000 --pl-queries 128 --reps 50
cargo run -p weft-bench -- --range-fetch --rf-window 100 --rf-windows 32 --reps 30
cargo run -p weft-bench -- --compression --comp-shape clustered --reps 20
cargo run --release -p weft-bench -- --compression --comp-csv database/datasets/btc_1min.csv --csv-value-col 4 --csv-skip 3000000 --comp-rows 1000000 --reps 5
cargo run -p weft-bench -- --downsample --ds-bucket m --ds-aggs min,max,p99,twa --reps 20
```

The process exits non-zero when any result's correctness gate fails, so scripted
callers can gate on it.

### Cross-engine benchmark (`weft-xbench`)

`weft-xbench` runs WeftDB against DuckDB, ClickHouse, TimescaleDB, QuestDB, InfluxDB 3 Core and
Apache IoTDB on load, bytes on disk, linear interpolation (three classes: native fill, portable
SQL, client-side) and bucketed downsampling. Every arm is gated against WeftDB's in-memory
reference, and any disagreement exits 1. It is a separate workspace, because it builds DuckDB
from C++:

```sh
TMPDIR=<fast disk> cargo run --release --manifest-path weft-xbench/Cargo.toml -- \
    --clickhouse URL --timescale URL --questdb HOST:PORT --influxdb3 URL --iotdb URL
```

Engines you do not name are skipped. `--uci FILE` and `--tsbs FILE` add real corpora,
`--cold-hook CMD` adds OS-cold and post-restart reps, and `combine RUN.json… --out DIR` pools
separate runs. The current published result is
[`bench/reports/phase1-pooled/`](../bench/reports/phase1-pooled/README.md) <!-- claim:cross-engine-2026-11-02 -->: two pooled runs at
`small` and `medium` scale on one host. 319 of 320 gates pass; of the 105 verdicts that hold in
both runs, WeftDB wins 17, all against portable SQL, and loses 85, including every load and
every comparison with client-side interpolation. Treat a margin under about 1.5× as unsettled.

---

### Nightly soak comparison gate

See [`docs/soak.md`](soak.md) — the SOA-15 nightly soak comparison schedule,
metrics, tolerances, and how to regenerate a baseline.

---

## Development

```bash
# Run the full test suite:
cargo test

# Skip long-running tests:
SKIP_SLOW_TESTS=1 cargo test          # PowerShell: $env:SKIP_SLOW_TESTS=1; cargo test

# Test a single crate:
cargo test -p weftdb
```

The workspace ships extensive [Criterion](https://docs.rs/criterion) benchmark
suites alongside the Weft-Bench harness (see
[Benchmark Harness](#benchmarking)):

| Crate | Benchmarks |
|-------|------------|
| `weftdb` | `interpolation_benchmarks`, `integration_interpolation_benchmarks`, `optimized_interpolation_benchmarks`, `strategy_selection_benchmarks`, `new_api_benchmarks`, `cache_performance_benchmarks` |

```bash
cargo bench -p weftdb --bench cache_performance_benchmarks
```

These benches create their databases in a temporary data dir of their own, which they
remove when they finish, never in `~/.weftdb/data`. That dir is under the system temp
dir, often a tmpfs; to bench another filesystem, set `WEFT_DATA_DIR` to a directory on
it (the benches remove the databases they create there, not the directory).

HTML reports are generated under `target/criterion/`. The interpolation engine's own
benchmarks live in the [splimes repository](https://github.com/basic-automation/splimes).

**Formatting** uses nightly-only rustfmt options (`imports_granularity`,
`group_imports`), so the style gate runs on nightly even though the crates
themselves build on stable:

```bash
cargo +nightly fmt --all
```

---

## Project layout

```text
WeftDB/
├── Cargo.toml                  # workspace manifest (members + shared deps)
├── weftdb/                     # time-series database (Turso/libSQL control plane + segment store)
│   └── src/types/
│       ├── database/           # connection, config, inputs, outputs, pipeline
│       ├── compression/        # tiered dataset compression
│       ├── batches/            # batching & analysis
│       └── …                   # patterns, events, correlations, signals, …
├── weft-orchestration/         # pipeline orchestration & event detectors
├── weft-physical-type/         # physical encodings, schemas, timestamp codecs, .weftseg
├── weft-arrow/                 # Arrow/Parquet interchange for segments
├── weft-arrow-store/           # Arrow/Parquet bridge over the segment store
├── weft-line-protocol/         # InfluxDB Line Protocol parser (shared dialect)
├── weft-reduce/                # downsampling reductions over a bucket grid
├── weft-server/                # axum HTTP API server
├── weft-bench/                 # benchmark harness (adapters, profiles, reports)
├── weft-xbench/                # cross-engine benchmark (own workspace)
├── packaging/docker/           # server container image
└── weft-tui/                   # terminal UI binary
```

The complete work queue and design constraints live in
[`ROADMAP.md`](../ROADMAP.md) — the single source of truth.

---

### Crates

WeftDB is a Rust **Cargo workspace**, from a low-level numerical engine up to an HTTP
server and an interactive application:

| Crate | Role |
|-------|------|
| [`splimes`](https://github.com/basic-automation/splimes) *(own repo, from crates.io)* | Spline interpolation engine — Linear / Quadratic / Cubic / Polynomial methods on the CPU (one thread or rayon) or the GPU, chosen by grid size, with raw / interpolated / extrapolated provenance on every point. |
| [`weftdb`](../weftdb) | Time-series database: [Turso](https://turso.tech/) (libSQL) **control plane** (catalog, metadata, segment index; MVCC concurrent writes) + WeftDB's own typed columnar **`.weftseg` segment store** on the measurement hot path, plus the pattern-recognition types and tiered dataset compression. **Interpolate-on-read over stored segments** (`SegmentStore::interpolate_range`): a splimes grid reconstructed straight from an aspect's persisted samples (index prune → `.weftseg` decode → knots, with a `margin` of extra knots past each edge → the caller's `Interpolator`, any backend), with raw/interpolated/extrapolated provenance. `interpolate_range_f64` returns `f64` values instead: splimes computes in `f64` either way, so only raw points (exact in the `BigDecimal` result) differ, and it skips building a `BigDecimal` per output point, which is most of the cost. Not yet on the HTTP API. Measured end to end ([`weftdb/benches/interpolate_range.rs`](../weftdb/benches/interpolate_range.rs), 1 Mi stored irregular samples in 16 segments, cubic to one-second points, two runs, 2026-10-09, load average ~11): ~1M output points from 100k knots in **14.1–16.3 ms with `f64` output on rayon** against 43.3–51.5 ms with `BigDecimal` output; the GPU (RTX 4070 Ti SUPER) takes 17.0–29.8 ms (`f64`) / 53.3–66.4 ms, one thread 42.6–48.8 / 132.8–149.7 ms; at ~100k points rayon takes 3.0 ms (`f64`) / 7.1 ms. Of the `BigDecimal` call on rayon, read and decode are ~4 ms, the kernel ~8 ms and the per-point `BigDecimal` output ~30 ms. The GPU is not the fastest backend on this path. |
| [`weft-orchestration`](../weft-orchestration) | High-level pipeline that chains batching → pattern extraction → event detection → correlation → signal generation, with built-in detectors and parallel execution. |
| [`weft-physical-type`](../weft-physical-type) | Vendor-neutral physical type system — schema-declared numeric encodings with explicit exactness, timestamp codecs, and the `.weftseg` columnar segment format (single-block and paged). |
| [`weft-arrow`](../weft-arrow) / [`weft-arrow-store`](../weft-arrow-store) | Apache Arrow / Parquet interchange for sealed segments and stored reads, kept in leaf crates so the `arrow-*` dependency tree never reaches the hot-path core. |
| [`weft-line-protocol`](../weft-line-protocol) | Dependency-free InfluxDB Line Protocol parser shared by the server and the benchmark harness. |
| [`weft-reduce`](../weft-reduce) | Vendor-neutral downsampling reductions, computable over parts and merged (`reduce_partial`/`PartialReduction`, exact for every reduction) — `min`/`max`/`avg`/`sum`/`first`/`last` + nearest-rank `p50`/`p90`/`p95`/`p99` + three time-weighted averages (LOCF, linear/trapezoidal, LOCF-to-bucket-end) + mergeable bounded-error `sketch_p*` percentiles, over an epoch-aligned bucket grid, computed in `BigDecimal`. A `PartialReduction` is **serde-serializable** (so a segment's partial can be persisted and merged later, in place of re-reading it) and **re-bucketable** to any coarser nesting resolution (`rebucket`/`grids_nest`). **Gap filling** (`fill`): the dense bucket grid between two bounds, measured buckets unchanged and every empty step synthesized with `count == 0` by a declared `Fill` (`Null`, `Previous`, `Linear` by grid step, or a constant, SQL `FILL(…)`'s vocabulary, plus `Spline`, a splimes spline through the bucket values). Shared by the HTTP `downsample` endpoint and the benchmark harness. |
| [`weft-server`](../weft-server) | Benchmark-grade `axum` HTTP API — interpolation, downsampling, storage ingest/query, catalog management, Prometheus metrics, live latency profiles; TLS and API-key authentication; the `keygen`, `restore` and `import-rows-mode` commands. |
| [`weft-bench`](../weft-bench) | Reproducible, correctness-gated benchmark harness — the roadmap's spine; both an internal suite and a customer-runnable diagnostic. |
| [`weft-xbench`](../weft-xbench) | Cross-engine benchmark: WeftDB against DuckDB, ClickHouse, TimescaleDB, QuestDB, InfluxDB 3 Core and IoTDB, every arm correctness-gated. A separate workspace, not in the release archives. |
| [`weft-tui`](../weft-tui) | Terminal user interface (Ratatui + Crossterm) for creating databases, importing CSV data, browsing and plotting aspects, and running compression. |

The platform is designed for **real-time and large-scale** workloads: measurements
are stored with [`BigDecimal`](https://docs.rs/bigdecimal) logical precision,
interpolation scales from a handful of points to millions, from one CPU thread to the
rayon pool and, where calibration measured it faster, the GPU, and the storage layer
uses bulk transactions, cached connections, and typed columnar segments throughout.

---

## Tuning tips

- **Batch your writes.** `batch_capture_measurements` uses bulk transactions and is
  dramatically faster than single inserts.
- **Connections are cached.** The database layer reuses connections through a
  TTL/LRU cache (default: 50 connections, 30-minute TTL) and starts MVCC
  `BEGIN CONCURRENT` transactions automatically, with retry + backoff on
  transient failures.
- **Calibrate the backends once.** `weft-server` does it in the background at startup; a program
  embedding the libraries calls `splimes::calibrate()` (or `splimes::prewarm_gpu()`
  plus `splimes::set_auto_thresholds`) once, off any latency-critical path. Without
  it, interpolation never uses the GPU.
- **Pick sensible batch sizes** for pipelines (typically 24–100 for hourly data).
- **Let the engine choose.** `Backend::Auto` (behind `analyze_range` and every
  endpoint) already selects the backend by grid size — overriding is rarely necessary.
- Pipeline pattern loading is **memory-aware**: batch sizes adapt to available RAM to
  avoid exhaustion on large datasets.

---

## Roadmap

[`ROADMAP.md`](../ROADMAP.md) is the single source of truth for everything planned,
in progress, and done — a phase-based `[ ]`/`[x]` checkbox queue organized around
the benchmark-led commercial thesis (north star: **dollars per billion
interpolated output points at a p95 latency target**). Shipped capabilities are
documented here as features; every performance claim links to a benchmark
artifact.

---

## License

Copyright (c) 2025-2026 Justin Icenhour.

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](../LICENSE-APACHE) or
  <https://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](../LICENSE-MIT) or <https://opensource.org/licenses/MIT>)

at your option.

Two crates include code adapted from Apache-2.0 projects — the Chimp codecs in
`weft-physical-type` and the DDSketch quantile sketch in `weft-reduce`. Those portions
stay under the Apache License 2.0 whichever option you choose. [NOTICE](../NOTICE) lists
them, and each crate's `THIRD-PARTY-NOTICES` file carries the attribution and the
license text.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted for
inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual
licensed as above, without any additional terms or conditions.

Every pull request also needs either a DCO sign-off on each commit or a signed CLA; see
[Contribution terms](../CONTRIBUTING.md#contribution-terms).
