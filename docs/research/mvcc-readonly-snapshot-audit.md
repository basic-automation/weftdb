# Read-only `BEGIN CONCURRENT` snapshots and multi-row invariants (turso#12714)

**Item:** `ROADMAP.md` Phase 22, the MVCC line's sub-item "Check whether any control-plane transaction relies on a read-only `BEGIN CONCURRENT` snapshot holding a multi-row invariant". **Date:** 2026-12-17, `routine/weftdb-2026-12-17`, base `4661a92`.

## The upstream defect

[tursodatabase/turso#12714](https://github.com/tursodatabase/turso/issues/12714) (open): 16 `BEGIN CONCURRENT` writers move amounts between three rows. A reader's single `SELECT` in its own `BEGIN CONCURRENT` sometimes sums to 299 or 301 instead of 300, and its `ROLLBACK` reports no error. The issue counts 62 such reads in 142,742 on 0.8.4 and 9 in 209,455 on 0.9.0-pre.6. The workspace pins 0.9.0-pre.9 (#1075). A read-only transaction commits no write, so MVCC's commit-time write-write check never sees it. A torn read is therefore silent.

## Method

The 2026-12-15 routine took every `begin_concurrent(` call in `weftdb/src` and read forward to the first commit or rollback, or at most 80 lines, looking for a write keyword (`/mnt/deepmem/Development/weftdb-routine/runs/20261215-072512/bc-classify.txt`). It found 68 production call sites with no write in that window. This audit read each of the 68 by enclosing function. Line numbers are at `4661a92`, and none of the 68 had moved since the 12-15 list.

## Classification

| class | sites | what that means |
|---|---|---|
| **Not a read-only transaction** (the heuristic missed a write made through a variable or helper, or the site is not a transaction) | `aspect.rs:1132` `new_dictionary`; `inputs.rs:365`, `:464`, `:789` (`capture_*`, `execute(insert_sql…)`); `:1551` `set_dictionary_metadata`; `:2631` `replace_dictionary_patterns`; `:3004`, `:3035` `queue_batch(es)_unless_known`; `:3346` `register_dictionary_if_absent_once`; `:3810` `delete_metadata_rows`; `index_txn.rs:507` (`apply_ops`); `connection.rs:75` (the wrapper itself); `mod.rs:1694` `is_locked` (a `BEGIN`/`ROLLBACK` probe) | Out of #12714's scope: a transaction that writes is checked at commit. Check-then-insert inside one of these (`queue_batch_unless_known`, `register_dictionary_if_absent_once`) is a write-skew question, which is a separate issue. |
| **One row or one aggregate**, read by one statement | `aspect.rs:335`, `:439`, `:2370`, `:2402`, `:2522`; `batching_marker.rs:41`; `mod.rs:1049`, `:1083`, `:1437`, `:1800`, `:1969`, `:2294`; `outputs.rs:94`, `:114`, `:135`, `:265`, `:636`, `:715`, `:1015`; `pipeline.rs:243`, `:268`, `:340`, `:367`; `subject.rs:115`; `inputs.rs:3212` (`mark_dirty_region_if_needed`, `LIMIT 1`) | Nothing to tear. A `COUNT(*)`/`MAX`/`MIN` that sees half of a concurrent commit returns a value that is stale or early, never one that breaks an invariant a caller relies on. |
| **Many rows, each self-contained** | `aspect.rs:2420`; `mod.rs:1147`, `:1182`; `outputs.rs:43`, `:68`, `:673`, `:751`, `:971`, `:1057`, `:1098`, `:1489`, `:1516`; `pipeline.rs:295`, `:314`; `inputs.rs:3276` (`mark_dirty_regions_for_batch`), `:3651`, `:3733`, `:3869`; `correlation_occurrences.rs:349` | A torn list is a list from a moment between two commits: some rows newer than others. No caller of these compares rows with each other. The measurement range reads (`:1098`, `:1489`, `:1516`) serve the legacy rows-mode layer, whose writes are one row per statement or a batch insert of independent points. `:3212`, `:3276`, `:3651` and `:3733` commit their read and then write in a second transaction. That is a read-then-act gap #12714 does not widen. |
| **Several rows a caller relies on agreeing, but written at different times** | `mod.rs:806` `existing` (database → subjects → aspects), `:1329`/`:1373` (aspect `JOIN` subject), `:2340` `get_size_stats`, `outputs.rs:173` `get_boundary_measurements` | A subject is committed before any aspect that names it, by a separate earlier call, so the subject is not in flight while its aspect is committing. Seeing the subject without its newest aspect is just an earlier snapshot. The two counts and the two boundary scans are reported, not checked against each other. |
| **Several rows written by one transaction, read together** | `outputs.rs:1318` `dictionary_patterns_shared` → `load_all_dictionary_patterns`; `outputs.rs:1216` `load_dictionary_pattern`; `outputs.rs:843` `get_correlation` (correlation row plus `correlation_error_rates`, written together at `inputs.rs:1676`/`:1690`); `outputs.rs:901` `get_unprocessed_event` (event plus `event_manifestations`, written together at `inputs.rs:2118`/`:2130`); `correlation_occurrences.rs:267`/`:363` (a correlation's copied list, which `retire_correlation_occurrences` deletes in one transaction at `:395`) | These are the sites #12714 is about. They are listed below. |

## The sites that rely on a write being seen whole

1. **Dictionary save → dictionary read (tested).** `replace_dictionary_patterns` rewrites, in one transaction, the `patterns` row and the single `pattern_occurrence_blobs` row of every pattern it saves. Pipeline runs save concurrently: `legacy_metadata_write` is a task-local marker, not a lock. `load_all_dictionary_patterns` scans the five pattern tables in one read-only transaction. The list it returns goes to the pipeline's merge-and-save and to `correlation_occurrences.rs:121`. It is also cached, under a generation that a writer bumps after its commit, so a read that overlaps a commit does not cache what it read. A torn read would hand the pipeline a dictionary that was never stored, and the next save would write it back. The test is below.
2. **`load_dictionary_pattern` did not read one snapshot at all (fixed in this run).** It committed right after the `patterns` query, then stepped that statement and ran the occurrence, list and relatives queries on the same connection outside any transaction. It is reached through `get_dictionary_pattern` (`outputs.rs:814`, one pattern by id). Now every statement runs before the commit (`read_dictionary_pattern`). The test `a_pattern_read_by_id_sees_one_stored_form` has one writer that moves a pattern's four occurrences back and forth between legacy rows and a list, while a reader reads the pattern by id for 5 s and expects exactly the four occurrences each time.
   - **Before the fix:** 5 of 6 runs failed within 0.25–4.1 s with `Failed to get pattern row: database is locked`, from a statement stepped outside the transaction while a save was writing (`test-oneform-red*.log`). In four runs that skipped failed reads instead of stopping (`test-oneform-red-tolerant*.log`), 0–1 reads failed per run and none of 5,707 reads miscounted. So the lock failure was observed. The mixed read (eight occurrences, or none) is a hazard of statements that run under different snapshots, but this run never saw it.
   - **After the fix:** 5 of 5 runs passed, with 578–1,987 reads each, no error and no miscount (`test-oneform-green*.log`).
   - **Not changed:** `get_dictionary_pattern` caches what it read with a plain `store`, while a save drops the entry with `invalidate`. That means no generation guard, unlike the list. A read that starts before a save and stores after the save's invalidation can leave the pre-save pattern cached until the entry's TTL or the next save of that pattern. That race is not #12714's. Guarding it as the list is guarded would add a generation entry per pattern id, in a map that is never pruned. This is recorded in `DECISIONS.md` 2026-12-17 and as a `[ ]` under the ROADMAP item. **Since guarded (2026-12-25):** the read takes the generation of the dictionary's list key, which every save already moves, and caches through `store_if_guard_generation`, so it costs no per-id entry. `get_correlation` and the correlation list read got the same guard on a per-aspect key (`DECISIONS.md` 2026-12-25).
3. **Correlation and its error rates; event and its manifestations (tested in this run).** `update_correlation` rewrites a correlation's row and deletes and re-inserts its error rates in one transaction. An unprocessed event's row and manifestations are stored together, and removed together, each in one transaction. The readers (`fetch_correlation_by_id`, `load_all_correlations`, `get_unprocessed_event`) each read both in one read-only transaction. Two default-suite tests in `tests::correlation_reads` pin them, 4 writers × 4 readers for 3 s each:
   - **`concurrent_correlation_updates_are_read_whole`:** each writer rewrites its own correlation as version 1, 2, 3, …, with average distance `k` and three error rates of `k`. Every read, through a fresh cache, must see three rates equal to the distance. Four runs: 1,408–1,581 updates and 0 torn. The three runs after the counting fix made 12,460–13,432 correlation reads each (`test-corr-*.log`). A mutant that empties the rates in one call and refills them in a second has 7,696 torn (`mutant-corr-split.log`).
   - **`concurrent_event_writes_are_read_whole`:** each writer stores its own event with three manifestations and removes it, over and over. A read, with the cached copy dropped, must find the event absent or holding all three. Four runs: 555–610 cycles, 402–439 reads finding the event, 0 torn (`test-event-*.log`). A mutant that stores the bare event first fails with 341 of 668 found events torn (`mutant-event-split.log`).
4. **A correlation's copied occurrences against `retire_correlation_occurrences` (re-estimated: hard, not done).** No current writer inserts these rows (only older releases did). The only multi-row write is the retire step's one-transaction `DELETE … WHERE correlation_id IN (…)`. A read that saw part of that delete would cache a partial legacy list in the orphan cache. Not tested this run. **Since pinned (2026-12-29):** see "Site 4, pinned" below.

## The test

`weftdb/src/types/database/outputs.rs`, in `tests::dictionary_reads`:

- `concurrent_dictionary_saves_are_read_whole` runs in the default suite: 4 writers, 4 readers, 3 s.
- `concurrent_dictionary_saves_are_read_whole_under_load` is `#[ignore]`d: 16 writers (#12714's count), 8 readers, 60 s, or `WEFT_WHOLE_SAVE_SECS`.

Each writer owns two patterns and saves both, with a new occurrence count (cycling 1 to 4, so reads stay cheap), in one `replace_dictionary_patterns` call. Readers alternate:

- an uncached read: one read-only `BEGIN CONCURRENT`, `load_all_dictionary_patterns`, commit, which is exactly the cache-miss path;
- a cached read: `dictionary_patterns_shared`.

A reader records every read in which a pair's two patterns hold different counts. At the end, the cached list must equal a fresh read, and every pair must hold its writer's last count. A save that reports an error after its commit landed (its transaction-log row is written after the commit) is repeated until it reports success. Saving the same pair twice changes nothing.

**The detector bites.** A mutant that saves each pair as two calls, one pattern each, fails the default-suite test with 718 of 806 reads torn (`mutant-split-save.log`).

## Results

All runs used a debug build on a loaded host: the 1-minute load was 11–26 when each run started, and 52 when the soak ended. This is correctness evidence, not a performance claim.

| run | shape | saves | uncached reads | cached reads | torn |
|---|---|---|---|---|---|
| `test-whole-1.log` | 4×4, 3 s (counts growing without bound) | 351 | 301 | 300 | 0 |
| `test-whole-1.log` | 16×8, 60 s (counts growing without bound) | 3,089 | 1,628 | 1,628 | 0 |
| `test-whole-2.log` | 4×4, 3 s | 439 | 465 | 465 | 0 |
| `test-whole-2.log` | 16×8, 60 s | 8,329 | 8,057 | 8,056 | 0 |
| `soak-600.log` | 16×8, 600 s (`WEFT_WHOLE_SAVE_SECS=600`) | 109,920 | 128,243 | 128,243 | 0 |

Evidence: `/mnt/deepmem/Development/weftdb-routine/runs/20261217-025710/`.

**What this does and does not show.** No torn dictionary read was seen in 256,486 reads, 128,243 of them uncached, while 109,920 saves committed. #12714's own rate on 0.9.0-pre.6 is about 1 in 23,000, for a single `SELECT` over three hot rows. At that rate the uncached reads alone would have been expected to show about five torn reads. This read is a different shape: five `SELECT`s over 32 patterns, each row written by one writer. So zero here is evidence that the dictionary read does not hit #12714 at its published rate. It is not proof that it cannot. The test pins the invariant. If a turso upgrade makes the anomaly more frequent, this test is where it shows. The generation guard keeps a torn read out of the cache: a writer bumps the generation after its commit, and #12714 is a reader overlapping a commit. It does not stop the reader's own caller from getting a torn list.

## Found on the way, not #12714's

- **Fixed in this run:** `get_processed_event` and `get_processed_events` selected `FROM processed_events`. The processed-events database's schema (`aspect.rs:1453`, `wireframe_events_tables_direct`) creates `events` and `event_manifestations`, and `insert_processed_event` writes `events`, so both reads failed with "no such table: processed_events" (`test-processed-red.log`).
  - Both now read through `read_event`, which `get_unprocessed_event` also uses now, and a processed event carries its manifestations.
  - The list read is generation-guarded like the unprocessed one. The four processed-event writers invalidate it after their commit, and insert and remove also drop the per-event entry.
  - The test is `processed_events_read_back_what_was_written`. A mutant that drops the insert's list invalidation fails it (`mutant-processed-noinval.log`).
  - **Also fixed, on both sides:** a clear or a cleanup dropped the list but not the per-event entries, so a by-id read after a clear could still return a cached event. Each of the four now reads the ids it deletes in its own transaction (`event_ids_to_delete`) and drops those entries after its commit.
    - Before the fix: both event tests fail with "the cached event survived the clear" (`test-clear-red.log`).
    - A mutant without the cleanup's per-id invalidation fails "the cached event survived the cleanup" (`mutant-cleanup-noinval.log`).
- `get_correlation` and `fetch_correlation_by_id` cache what they read with a plain `store`, as `get_dictionary_pattern` does. `update_correlation` also stores its own copy after the commit, so the per-correlation cache has the same overlap race (`DECISIONS.md` 2026-12-17).

### Why site 4 was not pinned in this run

`retire_correlation_occurrences` runs once per process per aspect (`weft-orchestration/src/lib.rs:1488`), so its one-transaction `DELETE` rarely overlaps a read. It also deletes only rows that are a prefix of the pattern's log, so a read on either side of it resolves the same occurrences. A torn read would show up only as a shorter prefix. Testing it in #12714's shape needs three things:

- the orchestration fixture (`retiring_copied_occurrences`);
- re-seeding the copied rows before every retire;
- a way past the process-wide orphan cache (`with_orphans`), which answers every read after the first one until the next retire.

So each retire cycle gives roughly one table read per reader, which is too few for a useful rate. That is several runs of work for a once-per-process window, so it stays a `[ ]`.

### Site 4, pinned (2026-12-29)

The test does not need the three things above, because it pins the read the orphan cache is filled from rather than the cache. `correlation_occurrences` stores in the orphan cache exactly what `read_copied_occurrences` returns. If that read is whole, so is every cached list.

`copied_occurrence_retires_are_read_whole` (`weftdb/src/types/database/correlation_occurrences.rs`, default suite):

- **The delete is the real one.** The test calls `retire_correlation_occurrences` itself, through its dangling path: copied rows whose correlation id has no `correlations` row. That path runs the same `DELETE … WHERE correlation_id IN (…)` statement as the pattern-resolved path, and it needs no dictionary.
- **Re-seeding.** Four seeders each own one list. Whenever a retire has deleted a list, its seeder stores all 8 rows again in one transaction. One task retires in a loop.
- **No cache.** Four readers call `read_copied_occurrences` directly, in their own read-only transactions, for 3 s. Every list a read finds must hold all 8 rows.
- **The check can fail.** A serial step runs first: the seeded lists read whole, one retire deletes them all, and none reads after. So a read that finds part of a list is a torn read, not a list that was never whole.

| run | lists retired | list reads | torn |
|---|---|---|---|
| `test-site4-1.log` | 679 | 9,668 | 0 |
| `test-site4-2.log` | 606 | 8,881 | 0 |
| `test-site4-3.log` | 621 | 9,351 | 0 |
| `mutant-site4-split-delete.log` (one row per transaction) | 176 | 19,355 | 3,944 |

Evidence: `/mnt/deepmem/Development/weftdb-routine/runs/20261229-025658/`. These are debug builds on a host with a 1-minute load of 20–33 on 16 cores: correctness evidence, not a performance claim.

**The cache's own ordering.** A reader can read a whole list, lose the race to a retire that deletes the rows and drops the cache entry, and then store that list. The list it stores is whole and pre-retire, not partial. Retire deletes a list only when its pattern resolves, or when no correlation has its id. `CorrelationOccurrences::get` asks the pattern first, so a stale legacy entry is served only for a correlation whose pattern has gone missing again, or one removed while a caller still held it. This is not a #12714 hazard, and it is not changed.
