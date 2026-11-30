## fix(918): add unique constraint on pipeline_dictionaries(dictionary_name)

**Issue:** #918 — `pipeline_dictionaries` has no unique constraint on `dictionary_name`, so a second writer or a hand-edited database can produce duplicate rows.

### Files touched

| File | Change |
|---|---|
| `weftdb/src/types/aspect.rs` | Added `UNIQUE` to `dictionary_name TEXT NOT NULL` in both `wireframe_pipeline_tables` and `wireframe_pipeline_tables_direct`; added `CREATE UNIQUE INDEX IF NOT EXISTS pipeline_dictionaries_name_uidx` at the end of both wireframe functions (belt-and-suspenders for fresh databases); added `ensure_pipeline_dictionary_constraint` migration method (dedupe + index in an immediate transaction, gated with `.await.ok()` / `tracing::warn!` following the precedent in `wireframe_correlations_tables`). |
| `weftdb/src/types/database/pipeline.rs` | `add_pipeline_dictionary` calls `Aspect::ensure_pipeline_dictionary_constraint(&db).await?` before `begin_concurrent` — follows the same pattern as `delete_pipeline` calling `ensure_pipeline_delete_audit`. |
| `weftdb/tests/pipeline_dictionary_unique_tests.rs` | Four test cases (see below). |
| `CHANGELOG.md` | One bullet under `## [Unreleased]` > `### Added`. |

### Where the migration runs and why that placement is safe

The migration (deduplicate rows, then `CREATE UNIQUE INDEX IF NOT EXISTS …`) runs in `add_pipeline_dictionary`, before the `begin_concurrent` call, inside its own `begin_immediate` transaction — exactly the pattern used by `ensure_pipeline_delete_audit` at `aspect.rs:1683`.

**Why not in `get_pipeline_db` / `pipeline()`:** those are read paths and are called more frequently; a migration add there would run on every pipeline read. **Why not in `Database::new`:** the pipeline databases are lazily populated (only when a pipeline operation touches them), not at aspect creation time. **Why in `add_pipeline_dictionary`:** it is the first write path through which every pipeline dictionary insert passes; the migration is idempotent (`CREATE UNIQUE INDEX IF NOT EXISTS`), so repeated calls do not fail; and the dedupe step handles the one-off case where a database has pre-existing duplicates.

Turso rejects DDL inside `BEGIN CONCURRENT`, so the migration cannot be folded into the existing concurrent write transaction. Running it in a prior immediate transaction (which is committed before the concurrent one begins) avoids that error.

### Store-level enforcement proof

The test `direct_duplicate_insert_fails_at_store_level` bypasses `add_pipeline_dictionary` entirely and does a raw `INSERT INTO pipeline_dictionaries (dictionary_name, added_at) VALUES ('my_dict', 100)` — this fails at the SQLite/turso level because the unique index rejects the duplicate. That assertion proves the store, not the application guard, is doing the enforcement.

The test `migration_collapses_pre_existing_duplicates` creates two rows with the same name using raw SQL (simulating a pre-migration database), then runs `add_pipeline_dictionary` (which triggers the migration), verifies one row remains, and confirms that a third direct insert of the same name fails.

### What ran locally vs. what only CI will run

The crate `weftdb` cannot be compiled on this machine (3–12 GB free RAM, ~115 GB swap used; earlier attempts were OOM-killed after 2400+ s). The changed Rust files were **formatted only** (`rustfmt --edition 2021`). The DDL logic was validated with a standalone SQLite3 script that exercises the same dedupe + unique index SQL statements on a temp database — the schema is pure SQLite, so this proves the constraint logic without compiling Rust.

CI will run: `cargo check -p weftdb`, clippy, the new integration tests, MSRV (1.95), and the doc/feature-matrix gates.

### Inherited CI breakage (not from this PR)

`main` is currently red from PRs #943 (syntax error in `weft-server/src/reconcile_daemon.rs`) and #947 (E0599 in `weft-bench/src/manifest.rs`), which PR #948 repairs. Those files are not touched by this PR, but cargo gates (check, clippy, msrv, test ×3, feature matrix, rustdoc) will likely fail on this branch for those same reasons. The only failures that belong to this PR would be in `weftdb/tests/pipeline_dictionary_unique_tests.rs` if the store-level duplicate assertion fails.