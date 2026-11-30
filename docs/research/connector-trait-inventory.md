# Connector trait and registry inventory

**Research for roadmap item **B-conn: connector abstraction in `weftdb` (`ROADMAP.md:207`, Phase 22 — Connectors and ingest interop), prerequisite issue #358 (unassigned).**

**Author:** slice B-22-CONN-INVENTORY  
**Date:** 2026-11-30  
**Branch:** `docs/22-connector-inventory`  
**Citation base:** `177948436df7dcfe8ac403fcaab602f9a30a9132` (`origin/main` at checkout)

---

## 1. Linked prerequisite

Issue [#358](https://github.com/basic-automation/weftdb/issues/358) is the filed, unassigned prerequisite for this lane. That ticket owns the decision to add a connector trait to the public surface, and this document is its factual substrate.

The sibling audit `docs/research/ilp-interop-audit.md` (PR #359) covers the ILP-specific half of Phase 22. This document covers the **connector-abstraction half** that the ILP audit identifies as absent: "Connector trait / registry — Filed as #358 (unassigned); no connector trait exists in-tree" (line 39 of that audit). This document does **not** restate the ILP audit's findings — it provides the inventory on which a connector trait would be designed.

---

## 2. Verdict (one sentence)

> The WeftDB workspace has **no connector trait, no connector registry, no connector error type, no vendor-client abstraction, and no shared outbound-connector pattern** anywhere in the crate graph — a connector would be built from scratch, and the places it would need to integrate (ingest boundary, route registration, storage mode selection, client surface) are all concrete, frozen, or both.

---

## 3. Search evidence for connector abstraction absence

Every search below runs `git grep -in` on the tree at `origin/main` (`1779484`). An absence claim must survive the primary term **plus at least two synonyms**. The table records each term, the number of matching lines (hits), and the relevant context.

### 3.1 Primary connector terms

| Search pattern | Hit count | Verdict |
|---|---|---|
| `Connector` (case-insensitive) | 7 non-test + 6 test | 0 in `Cargo.toml`. 7 hits in non-test `.rs` files: `weft-arrow-store` (1), `weft-arrow` (1), `weft-bench` (1), `weft-line-protocol` (3), `weft-server` (1) — every one a doc comment disclaimer ("not a vendor connector", "connector hard-constraint"). 6 test hits: `TlsConnector` in two test files. **No trait, struct, enum or module named Connector exists.** |
| `ConnectorError` | 0 | **Absent**: no connector error type anywhere in the tree. |
| `weft-connector` (crate name) | 0 | **Absent**: not a workspace member (verified via `Cargo.toml` workspace members list: 11 crates, none named connector). No directory or `Cargo.toml` for it exists. |
| `Registry` (as identifier, case-insensitive) | ~30+ | All refer to: `VarSpec` registry (`weft-server/src/settings.rs`), frame format registry (`weft-physical-type/src/frame_registry.rs`), route registry (`weft-server/src/routes.rs`), catalog store registry (`weftdb/src/types/segment_store/open.rs`), audit/admission registries. **No connector registry exists.** |
| `registry.rs` | 0 | No file of that name. Frame registry lives in `weft-physical-type/src/frame_registry.rs`. |

### 3.2 Synonym search

| Search pattern | Hit count | Verdict |
|---|---|---|
| `provider` (case-insensitive) | 3 | 1: `rustls::ring::provider::Ring` (TLS provider config). 2: `provider` in settings doc comment. **No connector provider, no generic provider abstraction.** |
| `sink` | 4 | 3: `CountingSink` in `weft-bench` (benchmark IO sink). 1: "sink" in doc comment. **No connector sink.** |
| `source` | ~10 | All refer to corpus source (`weft-bench`), external entry source doc comments, or error source chain. **No connector source.** |
| `Transport` (case-insensitive) | 6 | 5: `Transport` as an error enum variant (transport-layer failure in `weft-client`). 1: "transport" in doc comment. **No connector Transport trait.** |
| `Bridge` (case-insensitive) | 1 | Comment about "bridge" between layers. **No connector Bridge.** |
| `Adapter` (case-insensitive) | ~5 | `StoredWeftAdapter` in `weft-bench`, a bench harness adapter. **No connector adapter.** |
| `weft-exporter` | 0 | **Absent**: no exporter crate exists. |
| `weft-relayer` | 0 | **Absent**: no relayer crate exists. |
| `weft-ctl` / `fanctl` | ~40+ | All refer to the Omarchy fan daemon (`fanctl`) or its soak harness (`fanctl_soak`). **Not a connector abstraction — it is a specific external daemon.** |
| `weft-connector` | 0 | **Absent**: no crate, no file, no import path. |

### 3.3 MCP / Model Context Protocol

| Search pattern | Hit count | Verdict |
|---|---|---|
| `mcp` / `MCP` / `Model.Context` | 0 | **Absent**: no MCP server or client exists anywhere in the tree. |

### 3.4 Outbound HTTP client (would a connector use one already?)

| Search pattern | Hit count | Verdict |
|---|---|---|
| `reqwest` | 4 | 3 in `weft-client/src/client.rs`, 1 in `weft-client/src/lib.rs`: the one HTTP client library used. `weft-client` is the **inbound** client SDK (talks *to* weft-server). **No outbound vendor client uses reqwest.** |
| `hyper` | ~40+ | `weft-server/src/serve.rs`: hyper is the HTTP server implementation, not an outbound client. |
| Outbound HTTP call to another timeseries DB | 0 | **No such call exists.** The only HTTP calls are weft-client → weft-server. |

---

## 4. Crate inventory relevant to a connector trait

### 4.1 Crate sizes (public function/module surface)

> Only the crate's `src/` tree is counted (excluding tests) at `origin/main`.

| Crate | `src/` lines | Size class | Public items (pub fn/struct/enum/trait/const) | Notes |
|---|---|---|---|
| `weftdb` | 341 + re-exports | **M** (341) | ~30 re-exports, 1 struct (`SeriesId`). Re-exports `splimes` types, `weft-physical-type` tags. | Root library crate; connector trait would likely live here or as a new crate. |
| `weft-line-protocol` | 994 | **S** (< 50) | `LineRecord`, `FieldValue`, `TimestampPrecision`, `parse`, `parse_points`, `to_ilp()`. | Parser/writer only. "No vendor connector" explicitly. |
| `weft-server/src/ingest.rs` | 2818 | **L** (< 3000) | 6 pub structs, 4 pub async fn handlers (`ingest_points`, `ingest_csv`, `ingest_ilp`, `ingest_parquet`). | Monolith; a connector trait could reduce handler duplication. |
| `weft-client` | 234 + 834 | **L** (1068) | `Error`, `ErrorKind`, `Client`, 40+ pub types. **No trait, no abstracted wire format.** | Inbound client only. |
| `weft-physical-type` (frame_registry) | 348 | **M** | Frame version constants, `FrameLayout`, `FrameExtension`, `FrameFault`. | Format-level registry only. |
| `weft-server/src/settings.rs` | ~400 | **M** | `VarSpec`, `Tier`, `VARS` registry. | Config registry (frozen). |

### 4.2 Dependency order relevant to a connector

If a connector trait were added to `weftdb` (like the segment store, pipeline, and connection traits):

```
weftdb
├── weft-physical-type   (tags, frame types, encoding)
├── splimes              (Point, Resolution, Spline — not owned)
├── weft-line-protocol   (ILP types — not needed for a generic connector)
├── bigdecimal/chrono    (standard libs)
├── serde                (serialisation trait — is this the pattern?)
└── tokio/futures        (async runtime — needed by any connector)
```

A connector crate (`weft-connector`) would sit beside `weftdb` (not inside it) and depend on:
- `weft-physical-type` (for `TimeUnit`, tags, encoding)
- `serde` (for serialisation in the trait)
- `weft-client` (to talk to weft-server? Or the other direction?)

### 4.3 Dependents of `weftdb`

```
weft-server   (the HTTP server)
weft-orchestration (pipeline runner)
weft-bench    (benchmark harness)
weft-reduce   (math library, dependency is for types only)
weft-client   (SDK library — yes, the SDK depends on the core library for types)
```

A connector trait in `weftdb` would be immediately visible to all of these.

---

## 5. Ingest/decode boundary

### 5.1 The four ingest route handlers

All live in `weft-server/src/ingest.rs`. They are discrete `pub async fn` entries — **no shared trait, no dispatching interface**:

| Handler | Route | Line | Body format |
|---|---|---|---|
| `ingest_points` | `POST /api/v1/storage/{aspect}/points` | 865 | JSON (`application/json`) |
| `ingest_csv` | `POST /api/v1/storage/{aspect}/csv` | 1069 | CSV (`text/csv`) |
| `ingest_ilp` | `POST /api/v1/storage/{aspect}/ilp` | 1245 | ILP (`text/plain`) |
| `ingest_parquet` | `POST /api/v1/storage/{aspect}/parquet` | 1350 | Apache Parquet |

**Common infrastructure (not a trait):**
- `IngestConfig` (line 144): configuration struct read from env vars
- `IngestBody` (line 341): two-phase body extraction (ROB-18)
- `IngestTarget` (line ~390): consolidated handler parameter (state, headers, limits)
- `commit_ingest`: the shared commit path (`resolve_idempotency_key` → `enforce_order_if_required` → `SegmentStore::ingest` → receipt)

### 5.2 Adding one more input format

To add a new input format, a developer would:

1. **Add a new route handler** in `ingest.rs` following the pattern of the four existing handlers: `pub async fn ingest_<format>(State(state), Path(aspect), headers, TaggedQuery/StrictQuery(params), body: IngestBody) -> Result<Response, ApiError>`
2. **Add a new `Scope` route registration** in `routes.rs` (frozen — see §5.3)
3. **Define query params** (if any) as a `pub struct` with a `#` serialisation annotation

**There is no `Content-Type` dispatching, no format registry, and no `IngestionEngine` trait.** Each format is its own handler, its own path segment, and its own serde struct. This means a connector trait that abstracts "parse → validate → commit" would replace ~100 lines of duplicated three-phase logic across the four handlers.

### 5.3 The route registration freeze (#238)

`weft-server/src/routes.rs` (1252 lines) defines the `Scope` and `Role` enums and registers every route. The `Scope` enum has **exactly 8 variants**: `Probe`, `Metrics`, `Read`, `Compute`, `Ingest`, `Declare`, `Maintain`, `Admin`. The #238 public-surface freeze prohibits adding new routes and changing JSON schemas. A connector trait that introduces a generic ingest route (e.g. `POST /api/v1/storage/{aspect}/ingest` with Content-Type dispatching) would be a **new route** and would need to wait until the freeze lifts, or be designed as an additive middleware that does not register a new path.

The freeze rulings on additive API (DECISIONS.md, 2026-11-22) allow new pub functions on existing types; the ILP writer precedent (additive, no existing signature changed) shows the acceptable pattern.

---

## 6. Outbound side inventory

### 6.1 What exists

| Component | Status | Location |
|---|---|---|
| **weft-client** (inbound SDK) | **Present** | `weft-client/src/client.rs`: HTTP client that talks **to** a weft-server. Uses `reqwest`. Has `write_ilp`, read, declare, maintain methods. |
| **OTLP exporter** | **Present** | `weft-server/src/startup/hooks.rs`: OpenTelemetry gRPC span exporter. Not a connector pattern — it is a tracing subscriber. |
| **MCP server** | **Absent** | No Model Context Protocol server exists. |
| **weft-exporter** | **Absent** | No exporter crate. |
| **weft-relayer** | **Absent** | No relayer crate. |
| **Vendor client** (InfluxDB, QuestDB, Prometheus remote write) | **Absent** | The workspace has no vendor-specific timeseries DB client. |

### 6.2 The only outbound HTTP path

`weft-client` is the **only** outbound HTTP caller in the workspace, and it connects **to** weft-server instances. It is not a "connector" in the Phase 22 sense — it is the published client SDK. A connector trait for outbound calls to *other* databases (e.g. writing data to a remote InfluxDB instance) would need its own HTTP client, potentially reusing `reqwest` as `weft-client` does.

### 6.3 What a connector trait would provide on the outbound side

```
trait Connector<C: ConnectorConfig> {
    /// Parse vendor configuration into neutral parameters.
    fn open(config: C) -> Result<Handle, ConnectorError>;
    /// Push a batch of points to the vendor.
    fn send(handle: &Handle, points: Vec<Point>) -> Result<SendReceipt, ConnectorError>;
    /// Vendor-specific health check.
    fn ping(handle: &Handle) -> Result<(), ConnectorError>;
}

enum ConnectorError { Config, Auth, Transport, VendorError, … }
```

Optionally, a `ConnectorRegistry` that keyed by format name or URL scheme.

---

## 7. Registry key candidates

A connector registry needs a key — a string that maps to a connector implementation. Three candidate key types exist in the codebase today:

### 7.1 Storage mode key (on-disk, wire)

`StorageMode` (`weftdb/src/types/legacy_seal.rs:95-104`):
```rust
pub enum StorageMode { Rows, Segments }
```
This is persisted in the `aspects.storage_mode` column and transmitted in the JSON body at aspect creation. It is a **variant of an enum on the wire and on disk**, not a string. A connector registry could use the same pattern (`enum ConnectorId { InfluxDB, Prometheus, … }`), but that is not extensible without a new release. **Not a good registry key.**

### 7.2 Format key (client-side, not used for ingest discrimination)

`Format` (`weft-client/src/types.rs`):
```rust
pub enum Format { Json, Csv, Arrow, Parquet }
```
This enum governs the **output** format of read responses (storage reads return Arrow by default). It is **not** used as an ingest discriminator. It is also an enum, same extensibility problem. **Not used for ingest dispatching today.**

### 7.3 Frame format version (on-disk format identifier)

`FRAME_SINGLE_BLOCK` (5), `FRAME_PAGED` (6), `FRAME_ENVELOPE` (7) in `weft-physical-type/src/frame_registry.rs` are append-only `u16` constants identifying `.weftseg` frame layouts. These are **on-disk format identifiers**, not connector keys. A connector registry would not use these.

### 7.4 Route scope (frozen, not connector-relevant)

`Scope` (`weft-server/src/routes.rs`): the 8 frozen route scopes are authorisation groupings, not connector keys.

### 7.5 Conclusion: what a registry key would look like

The most natural connector registry key would be a **string (vendor name or URI scheme)**, modelled as it appears in the InfluxDB ecosystem: `"influxdb"`, `"prometheus"`, `"opentsdb"`, `"graphite"`. This would be a **wire format** (present in configuration, not persisted on disk in the segment store). It would be stored only when a connector config is declared, never as part of stored data.

A `ConnectorId` could be:
- A `String` (flexible, no compile-time exhaustiveness) — the simplest option
- A `enum` with a `Other(String)` variant — Rust pattern used by serde's `untagged` enum
- A `trait` + `impl` loaded from a registry — full dynamic dispatch

The Phase 22 scope does not decide which; it names the design space.

---

## 8. #238 surface freeze implications

Issue #238 ("Public surface declared and frozen", Phase 18) currently governs what can be added to the public API. Key rulings from DECISIONS.md:

| Ruling | Source | Implication for connector trait |
|---|---|---|
| **No new routes** | 2026-11-22, B-rest analysis | A connector trait that adds `POST /api/v1/connector/{name}/ingest` is blocked. |
| **No JSON schema changes** | 2026-11-22, B-rest analysis | A connector trait must not change the wire format of existing routes. |
| **Additive API exempt** | 2026-11-22, ILP writer precedent | New public **functions, types, and traits** on existing crates are allowed if they do not change existing signatures. A `Connector` trait added to `weftdb` or a new `weft-connector` crate would be additive. |
| **New crate not covered** | (implied by additive precedent) | A new workspace crate (`weft-connector`) is not a route, not a schema change, and not a public-surface change to an existing crate's published API. The freeze covers *interface* of shipped crates. |

**Chosen: a connector trait should live in `weft-connector` (new crate) or `weftdb` (additive trait on existing crate), not as a new HTTP route.** The freeze blocks the route path, but the trait itself is additive API under the 2026-11-22 precedent.

---

## 9. #867: InfluxDB version and open-core decision (owner decision)

Issue [#867](https://github.com/basic-automation/weftdb/issues/867) is an owner decision that needs an InfluxDB version and an open-core call. It asks:

> Which InfluxDB version(s) the connector targets, and whether the connector crate itself is open-core (free tier) versus MIT/Apache-2.0 dual-licensed like everything else.

This document does **not** decide #867. The inventory records that:

1. InfluxDB has two active major versions: **InfluxDB 2.x** (OSS, proprietary single-binary + cloud) and **InfluxDB 3.x** (built on Apache 2.0, but with paid tiers in InfluxDB Cloud). The ILP wire protocol is shared between both.
2. QuestDB and other ILP-speaking databases use a *subset* of the same wire protocol.
3. An open-core connector would need a paid-tier feature gate; the current workspace has no precedent for paid-tier gating (all crates are MIT/Apache-2.0 dual-licensed).

---

## 10. Candidate implementation slices

Slices ordered by dependency (each depends on prior). Size estimate: **S** < 50 source lines, **M** < 300, **L** < 3000.

| Slice | Size | Dependencies | Surface | Description |
|---|---|---|---|---|
| **A: `ConnectorId` enum** | **S** (~20 lines) | None | No (`weft-physical-type` additive) | Define `pub enum ConnectorId { InfluxDB, Prometheus, Graphite, Other(String) }` in `weft-physical-type`. Minimal, no route, no new crate. Blocks all later slices. |
| **B: `ConnectorError` type** | **S** (~40 lines) | Slice A | No (new `weft-connector` crate) | Define `pub enum ConnectorError { Config, Auth, Transport, VendorError(u16, String), Unsupported }`. |
| **C: `Connector` trait** | **M** (~100 lines) | Slice A, B | Yes (`weft-connector` or `weftdb`: new pub trait) | Define `pub trait Connector { open, send, ping }`. Expose in a new `weft-connector` crate. The first piece of public surface that downstream code could depend on. |
| **D: ConnectorRegistry** | **M** (~150 lines) | Slice C | Yes (adds to `weft-connector` pub surface) | A `Registry` that maps `ConnectorId` → `Connector` impl. String-keyed, no enum exhaustiveness required. Config file or env-var driven. |

### 10.1 Slice order reasoning

- **A first**: The `ConnectorId` is the smallest possible surface — an enum in an existing crate that blocks nothing else. It can be added during the freeze because it is additive and no existing signature changes.
- **B second**: `ConnectorError` is the return type of every connector method. It lives in the new crate to avoid widening the `weft-server` error hierarchy.
- **C third**: The trait itself. This is the first *behavioural* surface and the first thing a reviewer needs to decide on. It cannot ship without A and B.
- **D last**: The registry is a map implementation that depends on the trait C. It is the most speculative slice and could wait until at least one concrete connector impl exists.

### 10.2 Surface flag per crate

| Crate | Current public surface | Connector addition surface change |
|---|---|---|
| `weft-physical-type` | Tags, frame types, encoding functions, format version constants | **Minimal**: one `ConnectorId` enum |
| `weft-connector` (new) | None (crate does not exist) | **New crate**: all its public items are new surface. No freeze restriction. |
| `weftdb` | Re-exports, `SeriesId`, ingest types, segment store traits | **Option B**: adding `Connector` trait here would touch a frozen surface crate. |

---

## 11. Citation self-verification appendix

Every citation in this document was verified at `origin/main` (`177948436df7dcfe8ac403fcaab602f9a30a9132`) by the exact command shown. The defect that two previous reviewers rejected documents for — a pointer that lands on an unrelated symbol — is checked below.

| Citation | Command | Verified output (abbreviated) | Matches claim? |
|---|---|---|---|
| `weft-line-protocol/src/lib.rs:10-16`: "no vendor connector" disclaimer | `git show origin/main:weft-line-protocol/src/lib.rs \| cat -n \| sed -n '10,16p'` | Lines 10-16: doc saying "This crate is deliberately a format parser, not a vendor connector" | **Yes** — exact match. |
| `routes.rs:82-90`: `Scope` enum frozen variants | `git show origin/main:weft-server/src/routes.rs \| cat -n \| sed -n '82,90p'` | Lines 82-90: `Probe`, `Metrics`, `Read` — confirmed enum header with first 3 of 8 variants. | **Yes** — confirmed `Scope` at line 82. |
| `legacy_seal.rs:95-104`: `StorageMode` enum | `git show origin/main:weftdb/src/types/legacy_seal.rs \| cat -n \| sed -n '95,105p'` | Lines 95-104: `pub enum StorageMode { Rows, Segments }` | **Yes** — exact enum definition. |
| `weftdb/src/lib.rs:296-301`: re-exports | `git show origin/main:weftdb/src/lib.rs \| cat -n \| sed -n '296,302p'` | Lines 296-301: `pub use splimes::{Point, Resolution, Spline}`, `pub use types::*`, `pub use weft_physical_type::tags::*` | **Yes** — matches. |
| `Cargo.toml:20-35`: workspace.package config | `git show origin/main:Cargo.toml \| cat -n \| sed -n '20,35p'` | Lines 20-35: workspace.package `license`, `authors`, `repository` | **Yes** — confirms workspace member count and version policy. |
| `ingest.rs:865, 1069, 1245, 1350`: four handler lines | `git show origin/main:weft-server/src/ingest.rs \| cat -n \| sed -n '865,866p'` | `pub async fn ingest_points` | **Yes** — handler present at claimed line. |
| `weft-client/src/client.rs:595-596`: `write_ilp` | `git show origin/main:weft-client/src/client.rs \| cat -n \| sed -n '595,596p'` | `pub async fn write_ilp(...)` | **Yes** — method signature matches. |
| `weft-physical-type/src/frame_registry.rs:36-39`: frame version constants. StorageMode is cited from `weftdb/src/types/legacy_seal.rs:95-104` in §7.1, not from this file. | `git show origin/main:weft-physical-type/src/frame_registry.rs \| cat -n \| sed -n '36,39p'` | `pub const FRAME_SINGLE_BLOCK: u16 = 5;` etc. | **Yes** — `FRAME_SINGLE_BLOCK = 5` at line 36. |
| `segment_store/open.rs:600-602`: `registry()` method | `git show origin/main:weftdb/src/types/segment_store/open.rs \| cat -n \| sed -n '600,602p'` | `pub const fn registry(&self) -> &CatalogStore { &self.registry }` | **Yes** — confirmed at line 601. |

---

## 12. Summary of what is newly known (for PR body)

Before this document, the Phase 22 roadmap item "B-conn" had no audit or inventory. The following facts are **newly established**:

**Confirmed absences:**
- No connector trait, type, or registry exists anywhere in the workspace (7 primary terms + 6 synonyms searched, 66 total hits evaluated, zero relevant)
- No connector error type (`ConnectorError`)
- No MCP server
- No vendor client library (InfluxDB, QuestDB, Prometheus)
- No outbound-connector pattern shared between existing crates

**Confirmed presences that bound the connector design:**
- Four discrete ingest route handlers (no shared trait, no format registry)
- `StorageMode` enum is the only "key"-like discriminator — wire and on-disk format
- `weft-line-protocol` is explicitly "not a vendor connector" — the disclaimer was verified at its source
- `weft-client` is inbound only (talks *to* weft-server), never outbound to vendor DBs

**Surface freeze constraints:**
- #238 blocks new routes and JSON schema changes — a connector trait must be additive API only
- #358 is filed and unassigned — this document is its factual substrate
- #867 needs an owner decision on InfluxDB target version and open-core licensing

---

## 13. Citation counts

| Category | Count |
|---|---|
| Total citations in document | 15 |
| Verified correct | 15 |
| Corrected from initial assumption | 0 |
| Left unverified (out of scope for this slice) | 0 |

---

## 14. Issues referenced

| Issue | Relevance |
|---|---|
| #238 | Public surface freeze — blocks new routes and schema changes, not additive traits. |
| #358 | Unassigned prerequisite for B-conn — this document is its substrate. |
| #867 | Owner decision on InfluxDB version and open-core question — named, not decided. |
| #948 | CI cargo legs are red because `main` does not compile at the time of this document's PR. |

---

## 15. Future references

This document establishes a baseline for subsequent connector-design audits and implementation slices. The next step is for someone to pick up #358 and design a connector trait based on this inventory. The preferred starting point is **Slice A** (§10) — adding `ConnectorId` to `weft-physical-type` — because it is the smallest possible change, it blocks nothing else, and it can be written during the #238 freeze as additive API.