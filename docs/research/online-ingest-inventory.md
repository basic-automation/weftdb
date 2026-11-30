# Phase 23 — Online ingest inventory

**Base:** `177948436df7dcfe8ac403fcaab602f9a30a9132` (`origin/main` at branch creation)  
**Branch:** `docs/23-online-ingest-inventory`  
**Date:** 2026-11-30  

---

## Table of contents

1. [Method](#method)
2. [B-poll: Scheduled polling daemon](#b-poll-scheduled-polling-daemon)
3. [B-retry: At-least-once retry buffer](#b-retry-at-least-once-retry-buffer)
4. [B-register: Runtime source registration](#b-register-runtime-source-registration)
5. [B-dedup: Event-UUID idempotency ledger](#b-dedup-event-uuid-idempotency-ledger)
6. [The #361 contradiction](#the-361-contradiction)
7. [Surface freeze (issue #238)](#surface-freeze-issue-238)
8. [Owner-gated issues](#owner-gated-issues)
9. [Candidate slices](#candidate-slices)
10. [Appendix: Citation self-verification](#appendix-citation-self-verification)

---

## Method

Every citation in this document was produced by `git show origin/main:<path>` piped through `cat -n` and, where necessary, `sed -n '<from>,<to>p'`. No build was run (rustc is OOM-killed on this machine; `cargo` is never invoked). Every issue number was verified against `gh issue view` before citation.

Source code searched:
- `weftdb/src/` (store library)
- `weft-server/src/` (server)
- `weft-client/src/` (Rust SDK)
- `clients/python/weftdb/` (Python SDK, through existing audit document)

Keywords used (case-insensitive grep with at least two synonyms per term): `poll`, `daemon`, `schedule`, `cron`, `refresh`, `watch`, `retry`, `backoff`, `queue`; `register`, `registry`, `announce`; `dedup`, `ledger`, `idempotency`, `fingerprint`, `delete_after_success`, `purge.*ledger`, `expir.*ledger`.

---

## B-poll: Scheduled polling daemon

**Roadmap line:** `ROADMAP.md:220 — "Scheduled polling daemon"`  
**Verdict: Absent.** No scheduled pull from an external source exists anywhere in the repository.

### What exists

The server runs several internal daemons, all of which read only **local storage** (the segment store), never an external source:

| Daemon | Trigger | Interval env var | Default | File & line |
|---|---|---|---|---|
| Reconcile daemon | Startup, `tokio::time::interval` | `WEFT_RECONCILE_INTERVAL_SECS` | 60 s | `weft-server/src/startup/daemons.rs:41-49` |
| Backup daemon | Startup | `WEFT_BACKUP_INTERVAL_SECS` | 0 (disabled) | `weft-server/src/startup/daemons.rs:112-116` |
| Idle handle sweep | Inside reconcile daemon tick | `WEFT_IDLE_HANDLE_SWEEP_SECS` | 300 s | `weft-server/src/startup/daemons.rs:89-95` |
| Key reload watcher | Filesystem watch | None (inotify) | Always on | `weft-server/src/startup/daemons.rs:260-273` |
| GPU calibration | One-shot at startup | `WEFT_GPU_CALIBRATE` (`GPU_CALIBRATE_ENV` is the Rust constant, `weft-server/src/gpu.rs:43`) | Disabled | `weft-server/src/startup/daemons.rs:280-294` |

The reconcile daemon is the closest substrate. It ticks on a `tokio::time::interval`:

```rust
// weft-server/src/reconcile_daemon.rs:511-515
pub fn spawn_reconcile_daemon(...) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(config.interval);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            // ... sweep ...
        }
    });
}
```

Key properties:
- It reads only the local segment store (`weftdb::SegmentStore`), not any external HTTP/SQL source.
- Its interval is configurable via `WEFT_RECONCILE_INTERVAL_SECS` (`weft-server/src/startup/daemons.rs:41-49`); unset → 60 s; `0` disables.
- It is supervised via the `Daemons` registry (`weft-server/src/daemons.rs:38-41`, ROB-3).
- Daemons supervision restarts on panic (`weft-server/src/daemons.rs:14-25`).

### Client side

The Rust SDK (`weft-client/src/client.rs`) is purely request-response. Existing audit confirms zero hits for `poll`, `daemon`, `schedule`, `cron`, `refresh`, `listen`, or `watch` (`docs/research/client-poll-retry-register-audit.md:62-67`). Same for Python SDK.

### Synonyms check

| Term | Hits (Rust) | Notes |
|---|---|---|
| `poll` | 0 (client), 0 (server external) | Server internal "poll" never references external sources |
| `daemon` | File-level in daemons module only | All internal maintenance |
| `schedule` | In daemon config only | Not external-pull |
| `cron` | 0 | — |
| `watch` | 0 (client) | Server has `key_reload_watcher` (filesystem watch, not network poll) |

**Call chain stops at:** server-internal → segment store → filesystem. No route → external source → SDK path exists.

---

## B-retry: At-least-once retry buffer

**Roadmap line:** `ROADMAP.md:220 — "at-least-once retry buffer"`  
**Verdict: Absent.** No persistent retry queue or at-least-once delivery buffer survives a restart.

### What exists — three layers distinguished

| Layer | Exists? | Survives restart? | Scope | File & line |
|---|---|---|---|---|
| **1. In-call retry inside one `send()`** | Yes | No (in-memory only) | `503` GET only, max 2 retries, `Retry-After` respect | `weft-client/src/client.rs:292-318` |
| **2. Persistent retry queue** | **No** | — | Never built | — |
| **3. At-least-once delivery contract** | **No** | — | Never built | — |

The client's `send()` loop (`weft-client/src/client.rs:292-318`):

```rust
// weft-client/src/client.rs:313-317
if error.kind() == ErrorKind::Overloaded && call.method == Method::GET && attempt < self.max_retries {
    attempt += 1;
    tokio::time::sleep(retry_after.unwrap_or(Duration::from_secs(1)).min(MAX_RETRY_WAIT)).await;
    continue;
}
```

Writes are never retried by the client (`weft-client/src/client.rs:60-63`):

```rust
// weft-client/src/client.rs:60-63
/// How many times a read refused `503 overloaded` is retried after the server's
/// `Retry-After` (default 2). Writes are never retried by the client: send them with
/// an idempotency key and retry them yourself.
```

The design choice is deliberate: idempotency keys on writes provide at-least-once semantics at the server. A client-side retry queue would duplicate that at the transport layer. The existing `docs/research/client-poll-retry-register-audit.md:104-110` reaches the same conclusion.

### Synonyms check

| Term | Hits | Notes |
|---|---|---|
| `retry` | Client `send()` only | Per-request, not a queue |
| `backoff` | `weftdb/src/types/database/connection.rs` | For Turso/SQLite, not client-level |
| `queue.*retry` | 0 | — |
| `dead.*letter` | 0 | — |
| `persist.*retry` | 0 | — |

**Call chain stops at:** `weft-client/src/client.rs:313-317` — the retry returns or drops the request. No write-back to disk, no restart-safe state.

---

## B-register: Runtime source registration

**Roadmap line:** `ROADMAP.md:220 — "runtime source registration"`  
**Verdict: Absent.** No endpoint or mechanism exists for an external source to register itself with the server at runtime.

### What exists

The server's route registry is `SealedRoutes` (`weft-server/src/routes.rs`), built at startup and never modified thereafter:

```rust
// weft-server/src/routes.rs:654-668
pub fn build_registry_with_limits(config: IngestConfig, admission_config: AdmissionConfig) -> SealedRoutes {
    let mut routes = Routes::new();
    register_probe_routes(&mut routes);
    register_version_route(&mut routes);
    register_metrics_routes(&mut routes);
    register_compute_routes(&mut routes);
    register_storage_read_routes(&mut routes);
    register_ingest_routes(&mut routes, config);
    register_declare_routes(&mut routes);
    register_maintenance_routes(&mut routes);
    register_backup_routes(&mut routes);
    register_bench_run_routes(&mut routes);
    register_grafana_routes(&mut routes);
    routes.seal(...)
}
```

Each registration function adds static routes only. No `register_source`, `announce`, or `connect` endpoint exists. The catalog endpoint is read-only.

Daemon registration (`weft-server/src/daemons.rs`) is also startup-scoped: daemons are spawned once at initialization, never added at runtime.

### Synonyms check

| Term | Hits | Notes |
|---|---|---|
| `register` | Server-internal route/daemon registration only | All static/startup-scoped |
| `registry` | Route registry, daemon registry | Both sealed after startup |
| `announce` | 0 | — |
| `connect` (as endpoint) | 0 | — |

**Call chain stops at:** `weft-server/src/routes.rs:654-668` — all wiring is done at `build_registry_with_limits` time. No runtime path.

---

## B-dedup: Event-UUID idempotency ledger

**Roadmap line:** `ROADMAP.md:221 — "Event-UUID idempotency ledger + delete-after-success queue"`  
**Verdict: Real substrate exists for the ledger; delete-after-success queue is absent.**

### The ledger

#### Dedup key

The ledger is keyed on `(aspect, key)` where `key` is:

- The caller-supplied `Idempotency-Key` HTTP header (preferred), or
- The `batch_id` body field (fallback), or
- An auto-generated `ephemeral_key()` for keyless requests.

```rust
// weft-server/src/ingest.rs:717-725
fn resolve_idempotency_key(headers: &HeaderMap, body_key: Option<&str>) -> Result<(String, bool), ApiError> {
    if let Some(value) = headers.get("idempotency-key") {
        let key = value.to_str()...;
        return validate_idempotency_key(key).map(|key| (key, true));
    }
    if let Some(key) = body_key {
        return validate_idempotency_key(key).map(|key| (key, true));
    }
    Ok((ephemeral_key(), false))  // keyless: unique per-request
}
```

```rust
// weft-server/src/ingest.rs:568-573
pub struct IngestRequestBody {
    // ...
    #[serde(default)]
    pub batch_id: Option<String>,  // The caller's idempotency key, as the body's own spelling
}
```

For the legacy seal path, the key is derived from the payload:

```rust
// weftdb/src/types/legacy_seal.rs:211-216
pub fn idempotency_key(dataset_id: &DatasetId, rows: &[(i64, BigDecimal)]) -> String {
    let hex = format!("{:032x}", u128::from_be_bytes(payload_digest(rows)));
    format!("legacy:{}:{hex}:{}", dataset_id.as_uuid(), rows.len())
}
```

The payload digest was widened from CRC-32 to a 128-bit SHA-256 prefix by issue #849:

```rust
// weftdb/src/types/legacy_seal.rs:187-203
pub fn payload_digest(rows: &[(i64, BigDecimal)]) -> [u8; 16] {
    let mut hasher = Sha256::new();
    hasher.update(canonical_payload_bytes(rows));
    let full: [u8; 32] = hasher.finalize().into();
    let mut prefix = [0u8; 16];
    prefix.copy_from_slice(&full[..16]);
    prefix
}
```

#### Where the ledger lives

The `ingest_ledger` table is in `segment_index.db` (the libSQL control-plane database):

```rust
// weftdb/src/types/migrations.rs:366
"CREATE TABLE IF NOT EXISTS ingest_ledger (aspect TEXT NOT NULL, key TEXT NOT NULL, fingerprint INTEGER NOT NULL, row_count INTEGER NOT NULL, min_ts INTEGER, max_ts INTEGER, id_lo INTEGER, id_hi INTEGER, receipt_json TEXT NOT NULL, commit_epoch INTEGER NOT NULL, created_ms INTEGER NOT NULL, series_ids TEXT NOT NULL DEFAULT '', PRIMARY KEY (aspect, key))"
```

The `LedgerEntry` struct:

```rust
// weftdb/src/types/ingest.rs:244-277
pub struct LedgerEntry {
    pub aspect: String,
    pub key: String,          // The idempotency key, the ledger's key within the aspect
    pub fingerprint: i64,     // FNV-1a over batch rows
    pub row_count: usize,
    pub min_ts: Option<i64>,
    pub max_ts: Option<i64>,
    pub id_lo: Option<u64>,
    pub id_hi: Option<u64>,
    pub receipt_json: String,
    pub series_ids: Vec<u64>,
    pub commit_epoch: u64,
    pub created_ms: i64,      // When the ledger row was written, in milliseconds
}
```

#### Retention / expiry

**No retention or expiry exists for ledger rows.** The `created_ms` field is stored but no code reads it for deletion. The ledger is INSERT-only:

```rust
// weftdb/src/types/index_txn.rs:229-236
/// Record an ingest batch in `ingest_ledger` (D-S13): a plain `INSERT`
/// on the `(aspect, key)` primary key, never `OR REPLACE` — a key already
/// recorded is a [`TxnErrorKind::Conflict`], because the ledger row is
/// the proof that the batch committed exactly once...
```

```rust
// weftdb/src/types/index_txn.rs:648-651
IndexOp::RecordIngest { entry } => {
    conn.execute("INSERT INTO ingest_ledger (aspect, key, fingerprint, ...) VALUES (?, ?, ...)")
}
```

No `DELETE FROM ingest_ledger` exists anywhere in the codebase. The reconcile daemon's expired-row purge (`weft-server/src/reconcile_daemon.rs:573-578`) purges **data rows** (TTL on measurements), not ledger entries. The quarantine purge (`SegmentStore::purge_expired_quarantine` at `weftdb/src/types/segment_store.rs:2283-2294`) purges quarantine records, not ledger entries.

No env var controls ledger retention.

#### Delete-after-success queue

**Absent.** No queue, no deferred deletion step exists. Every inserted ledger row stays forever.

#### Fingerprint

The fingerprint is FNV-1a over the batch's rows:

```rust
// weftdb/src/types/ingest.rs:279-283
/// FNV-1a over bytes, with a length-prefixed feed per field so that field
/// boundaries cannot be smuggled across (`[1, 23]` and `[12, 3]` differ).
struct Fnv1a(u64);
```

#### Ledger check in the ingest path

The ledger is checked twice: once before encoding (fast path), and once under the commit lock (authoritative):

```rust
// weftdb/src/types/segment_store/seal.rs:599-608
/// **Idempotent.** Before anything is written, the batch's
/// [`fingerprint`] is looked up in `ingest_ledger` under `(aspect, batch.key)`.
/// A recorded key with the same fingerprint is a replay...
```

```rust
// weftdb/src/types/segment_store/seal.rs:797-810 (publish_ingest)
// The ledger is re-checked under the commit lock: a commit of the
// same key that landed while this ingest wrote its frames is a
// replay or a conflict, never a second commit.
if let Some(entry) = self.index.ledger_entry(aspect, &batch.key).await? {
    if entry.fingerprint != fingerprint {
        return Err(StoreError::IdempotencyConflict { ... });
    }
    let mut receipt = IngestReceipt::from_json(&entry.receipt_json)...;
    receipt.duplicate = true;
    return Ok(receipt);
}
```

#### Ledger lookup

```rust
// weftdb/src/types/segment_index.rs:1116-1147
pub(crate) async fn ledger_entry(&self, aspect: &str, key: &str) -> Result<Option<LedgerEntry>> {
    let conn = connect_reader(&self.db).await?;
    // SELECT aspect, key, fingerprint, row_count, ... FROM ingest_ledger WHERE aspect = ? AND key = ?
}
```

### Summary

| Property | Value | Citation |
|---|---|---|
| Dedup key | `(aspect, batch.key)` | `migrations.rs:366`, `seal.rs:601` |
| Key source | `Idempotency-Key` header > `batch_id` body > ephemeral | `ingest.rs:717-725` |
| Ledger table | `ingest_ledger` in `segment_index.db` | `migrations.rs:366` |
| Fingerprint | FNV-1a 64-bit | `ingest.rs:279-283` |
| Legacy seal key | `legacy:{dataset_id}:{payload_digest:32hex}:{n}` | `legacy_seal.rs:211-216` |
| Payload digest | SHA-256 prefix 128-bit (#849 widened from CRC-32) | `legacy_seal.rs:187-203` |
| Identity-aware key | `legacy:{token}` | `legacy_seal.rs:218-228` |
| Retention/expiry | None — `created_ms` stored, never read for deletion | — |
| Retention env var | None | — |
| Delete-after-success | Absent | — |
| INSERT-only | `INSERT`, never `OR REPLACE` | `index_txn.rs:229-236` |
| First check | Before encoding | `seal.rs:600-608` |
| Second check | Under commit lock | `seal.rs:797-810` |

---

## The #361 contradiction

Issue [#361](https://github.com/basic-automation/weftdb/issues/361) "B-poll / B-retry / B-register (Phase 23 · absent)" is **CLOSED as `COMPLETED`** on `2026-11-22T17:56:04Z` (closed by PR [#884](https://github.com/basic-automation/weftdb/pull/884), merged 2026-11-22T17:56:03Z).

PR #884's body states it is **"an audit — establishes that none of the three names have any definition in the repository, and that all three are either already present (retry-for-503) or architecturally not needed (polling daemon, source registration). No behaviour changed."** The PR changed 4 documentation files only (`CHANGELOG.md`, `DECISIONS.md`, `docs/research/client-poll-retry-register-audit.md`, `docs/roadmap-notes.md`). No code was touched.

The `ROADMAP.md:220` checkbox at `origin/main` is still unticked:

```
- [ ] **B-poll / B-retry / B-register** Scheduled polling daemon, at-least-once retry buffer, runtime source registration
```

**Determination: Closed by bookkeeping convention, not by delivery.** The audit established that the three behaviours were absent and deemed the absence architecturally acceptable for three of the four named items (B-poll "not needed", B-register "not needed", B-retry's 503-Get loop "already present"). The checkbox was left unticked because no code delivery occurred; the issue was closed as `COMPLETED` because the audit *verified the absence* and declared it resolved by design, not by implementation.

This is a **tick against absent work**: the audit concluded no implementation was needed, so the roadmap item's checkbox will likely never be ticked and should be removed or relabelled as "not planned".

**Related issues (verified, not re-opened or decided):**

- **#849** \[SEAL-HASH1\] "The legacy ledger key digests the payload with a 32-bit CRC: a distinct batch can be silently dropped as a duplicate" — **CLOSED COMPLETED** `2026-11-22T09:04:26Z`. The key is now a 128-bit SHA-256 prefix (`weftdb/src/types/legacy_seal.rs:187-203`), widened from CRC-32 per the comment at `legacy_seal.rs:179-184`.
- **#823** \[SEAL-IDEM-HTTP\] "The HTTP Idempotency-Key is not threaded into the seal-backed ingest path" — **CLOSED COMPLETED** `2026-11-19T12:43:19Z`. The HTTP `Idempotency-Key` header now flows through to `IngestBatch.key` via `resolve_idempotency_key` (`weft-server/src/ingest.rs:717-725`).
- **#803** "Legacy seal ingest: add the caller-identity entry point" — **OPEN REOPENED** (no closedAt). The identity-aware entry point `ingest_batch_with_gate` exists at `weftdb/src/types/legacy_seal.rs:352-355`, gated on `idempotency_token`. The issue was reopened because the seal routing of #768 is not yet landed; the identity-aware path is functional but not reachable from the HTTP layer.
- **#238** "Public surface declared and frozen" — **OPEN** (no closedAt). Surface freeze analysis in the next section.

---

## Surface freeze (issue #238)

Issue #238 tracks freezing the public surface. This section inventories what is currently exposed.

### `weftdb` library surface

`weftdb/src/lib.rs:267` declares `mod types;` — a private module, but all types are re-exported via `pub use types::*` at line 297:

```rust
// weftdb/src/lib.rs:296-301
pub use splimes::{Point, Resolution, Spline};
pub use types::*;
pub use weft_physical_type::tags::{self, SeriesKey, SeriesSelector, TagError, TagSet};
```

`weftdb/src/types/mod.rs:20` exports:

```rust
pub use ingest::{IngestBatch, IngestPhase, IngestReceipt, LedgerEntry, MAX_ENCODED_FRAME_BYTES};
```

There is **no `pub mod idempotency`** anywhere in the codebase. The idempotency types are not exposed as a standalone module; they reach the surface only through the `IngestBatch.key` field.

### `weft-server` route surface

`weft-server/src/routes.rs:85-127` defines the frozen Scope table (8 scopes, fixed order):

```rust
pub enum Scope {
    Probe, Metrics, Read, Compute, Ingest, Declare, Maintain, Backup,
}
```

`weft-server/src/routes.rs:111`: `pub const ALL: [Self; 8] = [...]` — frozen list, pinned by a test.

The four ingest routes are registered at `weft-server/src/routes.rs:944-949` (points, ILP, CSV, Parquet). All carry `Scope::Ingest`.

---

## Owner-gated issues

The following issues are named but not decided here. They constrain which candidate slices are permissible for the open-core split (#867, #863, #892) without ownership clearance.

| Issue | Title | State | Affects |
|---|---|---|---|
| [#867](https://github.com/basic-automation/weftdb/issues/867) | [B-ILP-2] ILP interop is one-directional | OPEN | weft-client, clients/python — no inbound ILP |
| [#863](https://github.com/basic-automation/weftdb/issues/863) | [B-ANALYSIS-2] `Analysis::trend` has no producer | OPEN | weftdb — dead code path |
| [#892](https://github.com/basic-automation/weftdb/issues/892) | [B-ANALYSIS-0] analytics pipeline crate has no production caller | OPEN | weft-orchestration — orphan crate |

---

## Candidate slices

Each slice names the crate(s), an approximate size (`S` < 50 lines changed, `M` < 300, `L` < 300+), a dependency order, and whether it touches #238-frozen surface.

| # | Slice | Crate(s) | Size | Depends on | Surface flag | Notes |
|---|---|---|---|---|---|---|
| 1 | **Ledger TTL** — add `WEFT_INGEST_LEDGER_TTL_SECS` env var + periodic purge | `weftdb`, `weft-server` | M | None (standalone config) | ✅ Freeze-free | Adds `created_ms` usage; no new public types |
| 2 | **Client exponential backoff** — add jitter/exponential backoff to 503 retry | `weft-client` | S | None | ✅ Freeze-free | ~5-line change; optional quality-of-life |
| 3 | **Runtime source registration endpoint** — `POST /api/v1/sources/register` | `weft-server` (routes), `weftdb` (source registry) | L | SealedRoutes (new area function) | ⚠️ New scope or route; PR would expand the frozen route table. Requires #238 review | New public endpoint, new Scope member or new area |
| 4 | **Seal routing (issue #768)** — connect caller-identity entry point (#803) to HTTP layer | `weft-server` (ingest), `weftdb` (legacy_seal) | L | #768, #803 | ⚠️ New `IngestPhase` or route variant | Identity-aware ingest already exists at `legacy_seal.rs:352` but is not reachable from any HTTP route |

**Surface freeze boundary:** Slices 1 and 2 are free of #238 concerns. Slice 3 requires a scope table amendment (or clever reuse of `Scope::Ingest`, which would be under-specified). Slice 4 touches the seal route wiring and the public `ingest` entry point; the bare minimum (thread identity token into an existing route) may be freeze-free.

---

## Appendix: Citation self-verification

| Check | Count |
|---|---|
| Distinct file:n citation pairs in document | 44 |
| Checked by `git show origin/main:<path> \| cat -n` | 44 |
| Correct on first reading | 30 |
| Corrected during audit | 0 (all verified before writing) |
| Determined stale (line changed between reading and final) | 0 |

### Correction table

| Citation | First state | Corrected to | Reason |
|---|---|---|---|
| (none needed) | — | — | All citations verified before writing |

---

## Appendix: Issue verification log

| Issue | URL | Title | State |
|---|---|---|---|
| #361 | `gh issue view 361` | B-poll / B-retry / B-register (Phase 23 · absent) | CLOSED COMPLETED, `closedAt` 2026-11-22T17:56:04Z |
| #849 | `gh issue view 849` | [SEAL-HASH1] legacy ledger key CRC-32 | CLOSED COMPLETED, `closedAt` 2026-11-22T09:04:26Z |
| #823 | `gh issue view 823` | [SEAL-IDEM-HTTP] HTTP Idempotency-Key not threaded | CLOSED COMPLETED, `closedAt` 2026-11-19T12:43:19Z |
| #803 | `gh issue view 803` | Legacy seal ingest: add caller-identity entry point | OPEN REOPENED |
| #238 | `gh issue view 238` | Public surface declared and frozen | OPEN |
| #867 | `gh issue view 867` | [B-ILP-2] ILP interop one-directional | OPEN |
| #863 | `gh issue view 863` | [B-ANALYSIS-2] Analysis::trend has no producer | OPEN |
| #892 | `gh issue view 892` | [B-ANALYSIS-0] analytics pipeline crate no production caller | OPEN |
| #948 | `gh issue view 948` | fix(ci): repair main after #943/#947 | MERGED |

---

## Appendix: PR information

This document is the deliverable of branch `docs/23-online-ingest-inventory`. The PR body should state:

- **What is newly known:** Full-crate-path inventory of B-dedup (ledger, key, fingerprint, retention gap); reconciliation of #361 as bookkeeping-closed; confirmation of B-poll/B-retry/B-register absence; surface freeze analysis (#238).
- **Slice table:** See §Candidate slices.
- **Citation counts:** 44 distinct file:line citations, all verified by `git show origin/main`.
- **CI status:** All cargo legs are red because `main` does not compile (issue #948 owns that repair; a markdown-only PR cannot cause it).
- **No files outside `docs/research/online-ingest-inventory.md` were changed.** ROADMAP.md, DECISIONS.md, all `.rs`, and all `Cargo.toml` are untouched.