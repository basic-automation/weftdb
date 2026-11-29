# Backup coverage research: does the backup/restore path include `pipeline.db`?

**Issue #916** — settled 2026-11-28 by reading the snapshot walk code.

## Verdict

**`pipeline.db` is NOT covered.** The backup/restore path enumerates exactly four well-known database file names (`CONTROL_PLANE_FILES`). Pipeline databases live per-aspect, one level deeper in the directory tree, and are never discovered by a glob, a directory walk, or any other mechanism.

---

## Evidence

### 1. What a snapshot is made of

The snapshot primitives in `weftdb/src/types/backup.rs` operate on a single libSQL/Turso connection and write a single output file:

| Function | Signature | File |
|---|---|---|
| `vacuum_into` | `(conn: &turso::Connection, dest: &Path)` | `backup.rs:294` |
| `snapshot_and_verify` | `(src: &turso::Connection, dest: &Path)` | `backup.rs:317` |
| `snapshot_with_verify` | `(src: &turso::Connection, dest: &Path, mode: VerifyMode, expected_tables: &[&str])` | `backup.rs:334` |
| `verify_snapshot` | `(dest: &Path, expected_tables: &[&str])` | `backup.rs:264` |

None of these functions accept a directory path or discover files by listing. They take a **single dest path** and act on **the one connection** they are handed.

The fixed set of files is defined at `backup.rs:383`:

```rust
pub const CONTROL_PLANE_FILES: [&str; 4] =
    ["segment_index.db", "metadata.db", "aspect_catalog.db", "catalog.db"];
```

Every place that decides *what* to back up or restore iterates over this constant (see `backup.rs:873`, `backup.rs:894`, `backup.rs:1068`, `maint.rs:760`). The manifest validation enforces that a manifest lists exactly these four names (`backup.rs:590-591`):

```rust
if listed.len() != manifest.files.len() || listed != CONTROL_PLANE_FILES.into_iter().collect::<BTreeSet<&str>>() {
    bail!("{} lists {listed:?}, not exactly the control-plane files {CONTROL_PLANE_FILES:?}", ...);
}
```

### 2. The SegmentStore backup path

`SegmentStore::backup_control_plane_via` (`weftdb/src/types/segment_store/maint.rs:653`) calls `build_backup` which snapshots exactly four store-level fields:

| Field | Target file | `maint.rs` line |
|---|---|---|
| `self.index.backup_to_with(...)` → `segment_index.db` | `maint.rs:781` |
| `self.metadata.backup_to_with(...)` → `metadata.db` | `maint.rs:782` |
| `self.catalog.backup_to_with(...)` → `aspect_catalog.db` | `maint.rs:783` |
| `self.registry.backup_to_with(...)` → `catalog.db` | `maint.rs:784` |

Each `backup_to_with` implementation calls `snapshot_with_verify` on **its single database handle**. For example, `AspectCatalog::backup_to_with` (`aspect_catalog.rs:123-125`):

```rust
let conn = crate::types::durable::control_plane::connect(&self.db).await?;
crate::types::backup::snapshot_with_verify(&conn, dest, mode, Self::TABLES).await
```

No glob, no directory listing, no discovery of per-aspect files.

The whole-store backup path (`backup_store_via`, `maint.rs:721`) does the same four control-plane snapshots and then iterates the *segment index* rows to discover `.weftseg` frames. It still does not discover any `pipeline.db` files.

```bash
grep -c "pipeline" weftdb/src/types/backup.rs
(exit=1) — zero matches
```

```bash
grep -c "pipeline" weftdb/src/types/segment_store/maint.rs
(exit=1) — zero matches
```

### 3. The aspect catalog's `backup_to` only touches `aspect_catalog.db`

The oracle's counter-argument was: *"`pipeline.db` might already be covered by the aspect snapshot set because the pipeline handle hangs off the aspect"*. This is incorrect at the file level.

`AspectCatalog::backup_to` (`aspect_catalog.rs:110`) backs up **`aspect_catalog.db` only** — it opens `self.db` (the catalog's own database) and calls `snapshot_with_verify`. It does not open or iterate any per-aspect databases. The aspect catalog stores `pipeline_path` as a string column in its `aspect_schema` table, but the **file** at that path is never backed up.

Proof: `aspect_catalog.rs` has zero references to `pipeline_path` or `pipeline`:

```bash
grep -n "pipeline" weftdb/src/types/aspect_catalog.rs
(exit=1) — zero matches
```

### 4. Where `pipeline.db` lives

Pipeline databases are per-aspect files, not store-level control-plane files:

`weftdb/src/types/database/config.rs:136-139`:
```rust
fn aspect_pipeline_db_path(db_name: &str, subject_name: &str, aspect_name: &str) -> String {
    let mut db_path: PathBuf = Self::aspect_path(db_name, subject_name, aspect_name).into();
    db_path.push(PIPELINE_DB_FILENAME);  // "pipeline.db"
    db_path.to_string_lossy().to_string()
}
```

The resolved path is `<store_root>/<database>/<subject>/<aspect>/pipeline.db` — one level deeper than the control-plane files, under each aspect's subdirectory.

### 5. Restore path

`restore_control_plane_with` (`backup.rs:861`) iterates `CONTROL_PLANE_FILES` and restores only those four files. `restore_store_with` (`backup.rs:1024`) does the same four plus `segments/` frames. Neither restores pipeline.db.

```bash
grep -c "pipeline" weft-server/src/backup_routes.rs weft-server/src/restore.rs
(exit=1) — zero matches in both files
```

The offline restore command (`weft-server/src/restore.rs`) imports `restore_control_plane` and `restore_store` (`restore.rs:54`) and calls them at `restore.rs:371` and `restore.rs:367` respectively, so it inherits the same control-plane-only coverage.

### 6. Callers

Only two production callers invoke backup entry points (the inline tests in `weftdb/src/types/segment_store.rs` also call them, at `:3680`, `:3723`, `:4149` and elsewhere):

| Caller | Function | File:line |
|---|---|---|
| `POST /api/v1/storage/backup` | `backup_routes::backup_store` (handler at `:491`) → `store.backup_control_plane_with_verify(&dest, mode)` | `weft-server/src/backup_routes.rs:528` |
| `spawn_backup_daemon` | `backup_daemon::backup_tick` → `store.backup_control_plane_with_verify(&dest, VerifyMode::SnapshotOnly)` | `weft-server/src/backup_daemon.rs:315` |

Both call `SegmentStore` methods that take the same four-snapshot path. Neither passes a per-aspect database.

An independent corroboration of the on-disk shape: the shipped v0.1.0 backup fixture holds exactly the four
control-plane files and nothing else —

```bash
ls compat/fixtures/v0.1.0/backup/manual-*/
aspect_catalog.db  catalog.db  metadata.db  segment_index.db
```

---

### Absence confirmation

Every grep for the literal string `pipeline` in every backup/restore source file returns zero matches:

| File | Result |
|---|---|
| `weftdb/src/types/backup.rs` | `grep -c "pipeline"` → `(exit=1)` |
| `weftdb/src/types/segment_store/maint.rs` | `grep -c "pipeline"` → `(exit=1)` |
| `weftdb/src/types/aspect_catalog.rs` | `grep -c "pipeline"` → `(exit=1)` |
| `weft-server/src/backup_routes.rs` | `grep -c "pipeline"` → `(exit=1)` |
| `weft-server/src/backup_daemon.rs` | `grep -c "pipeline"` → `(exit=1)` |
| `weft-server/src/restore.rs` | `grep -c "pipeline"` → `(exit=1)` |

---

### Gaps

- **Dictionaries, correlations, processed_events, unprocessed_events, patterns, measurements** — all per-aspect database files share the same structural exclusion as `pipeline.db`. This research does not enumerate them, but the mechanism is identical (they live under `<aspect>/` and are never listed by the backup walk). If issue #916 is about pipeline specifically, the gap is real; if the concern is about *all* per-aspect databases, that is a wider design question not scoped here.
- **No test or integration confirms that per-aspect DBs are excluded** — there is no negative test asserting "backup does not copy pipeline.db." That is a feature gap, not a research gap, but worth noting.

---

## What a slice would need

If the decision is to include per-aspect `pipeline.db` files in a backup (or in a new backup mode), the following would be necessary:

1. **Extend `CONTROL_PLANE_FILES` or introduce a new `PER_ASPECT_FILES` constant** (`backup.rs:383`). The control-plane manifest is a fixed four-name set validated at read time (`backup.rs:590-591`), so adding pipeline.db there would require a manifest format version bump or a new format string. **#238 surface flag:** the manifest format string `weftdb-control-plane-backup/1` is part of the public backup contract; changing it needs a surface review.

2. **Enumerate per-aspect directories during backup.** The backup code (both control-plane and whole-store) currently has no per-aspect directory walk. A new discovery step would need to read the store's directory tree or query the aspect catalog for `pipeline_path` values and snapshot each one. **#238 surface flag:** the backup directory layout (four named `.db` files plus `segments/` and `MANIFEST.json`) is what restore operators see and script against.

3. **Extend the manifest format** to list per-aspect files (with their aspect identity) so a restore knows what to put back where. The current `ManifestFile` (`backup.rs:485`) has a `name` field that is one of `CONTROL_PLANE_FILES`. A per-aspect entry would need `(database, subject, aspect, filename)`. **#238 surface flag:** `MANIFEST.json` is the backup's sole metadata file; its schema is public.

4. **Restore per-aspect files** by recreating each aspect subdirectory and copying the pipeline db into it. The current restore path (`restore_control_plane_with`, `backup.rs:861`) only recreates the four control-plane files at the store root. **#238 surface flag:** the restore's destination directory structure (control-plane files at root, frames under `segments/`, per-aspect DBs under `<db>/<subject>/<aspect>/`) is how the store expects its files on disk.