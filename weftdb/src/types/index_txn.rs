//! Atomic multi-op `segment_index.db` transactions (basicautomation.io/projects/weftdb/docs/crash-consistency
//! section 5.1, `IndexTxn`; slice S6).
//!
//! Every state change of the write-once design commits exactly one `segment_index.db`
//! transaction: a seal inserts its rows together with the allocator and ledger rows, a
//! maintenance swap replaces and deletes its members together with its journal rows.
//! Since S11 each of those transactions also writes the aspect's segment-set rollup
//! row (`aspect_metadata`) in the same transaction, so the rollup can never lag the
//! index it summarizes: a seal folds its segment in, a swap writes the rollup its
//! post-swap rows derive.
//! [`IndexTxn`] is that commit point. It applies a list of [`IndexOp`]s in one
//! `BEGIN CONCURRENT … COMMIT`, so a crash, an error or a failed precondition between
//! any two of them leaves none of them behind.
//!
//! It also says what a failure means, because the caller's next step depends on it
//! ([`TxnErrorKind`]):
//!
//! - **Retryable**: an MVCC conflict (`Busy`, `BusySnapshot`, a write-write conflict)
//!   before COMMIT. Nothing was written. Whether the whole transaction is retried on a
//!   fresh snapshot (up to [`MAX_RETRIES`] times, with backoff) depends on its ops; see
//!   below.
//! - **Conflict**: a precondition failed. [`IndexOp::ReplaceExpected`] and
//!   [`IndexOp::DeleteExpected`] must each change exactly the one row whose
//!   `(aspect, id, gen, frame_crc)` the caller read ([`IndexOp::DeleteEveryExpected`]
//!   each of its rows), and [`IndexOp::InsertNew`] must not find its key taken. Another
//!   writer got there first; nothing was written.
//! - **Definite**: any other error before COMMIT. Nothing was written.
//! - **Ambiguous**: COMMIT itself returned an error. Turso fsyncs the MVCC log inside
//!   COMMIT and returns a sync error with `?`, so the transaction may be durable even
//!   though the caller saw an error, and only the log replay at the next open knows.
//!   The store write-poisons itself on this (`SegmentStore`'s poison), because any
//!   further write could build on a state that does or does not exist.
//!
//! One kind of COMMIT error is not ambiguous: the conflicts Turso raises while it
//! validates the commit (a write-write conflict with a transaction that committed first,
//! a stale snapshot or an aborted commit dependency, the last two as `BusySnapshot`).
//! Turso checks those before it writes the log record and rolls the transaction back,
//! so they are certain not to have committed and are classified like the same conflicts
//! raised by a statement. Calling them ambiguous would poison a store over an ordinary
//! race between two writers.
//!
//! **Which conflicts are retried.** A retry re-runs every op on a snapshot that now holds
//! the commit of the writer that won the conflict, so it is only safe for an op that
//! re-checks, on that snapshot, what its caller decided from: [`IndexOp::InsertNew`],
//! [`IndexOp::ReplaceExpected`], [`IndexOp::DeleteExpected`] and
//! [`IndexOp::DeleteEveryExpected`] are guarded, and a race
//! they lost turns into a [`TxnErrorKind::Conflict`] on the retry. [`IndexOp::SeqBump`]
//! only ever raises the allocator row, so running it again over another writer's raise
//! keeps the larger value; [`IndexOp::RaiseFloor`] only ever raises the floors, and
//! [`IndexOp::RecordMigration`] keeps a migration's first record. The legacy
//! [`IndexOp::Upsert`] and [`IndexOp::Delete`] are not retry-safe: their callers chose the
//! id from an earlier read (a reconcile's or a squash's member list), and a retry would
//! replace or delete the row the winner just committed, then report success to both
//! callers. Nor is [`IndexOp::MetaSet`], which replaces a `store_meta` value. So a
//! transaction holding any of them is retried only when its conflict came before any op
//! ran (a `Busy` at `BEGIN`, which used no snapshot), and is otherwise reported at its
//! first conflict, as every segment-index write was before this type existed. Seals
//! (`InsertNew` and `SeqBump`, since S7, plus the rollup fold, since S11) get the retries, and so do the write-once swaps
//! of every maintenance operation (reconcile and split since S8, the overlap merge,
//! squash and compaction since S9), whose ops are all guarded: `ReplaceExpected`,
//! `DeleteEveryExpected`, `InsertNew`, the journal ops and `SeqBump`.
//!
//! **The write scope** (robustness track ROB-2). Every transaction runs inside
//! [`control_plane_write`](crate::exec::control_plane_write), so the process's panic hook
//! can tell a panic in the middle of a control-plane write from one in a read, and poison
//! the process instead of letting it go on writing through a pager in an unknown state.

use std::{fmt, time::Duration};

use turso::Value;
use weft_physical_type::SegmentDescriptor;

use crate::types::{
	durable::{
		control_plane::connect, fault::{self, FaultPoint}
	}, metadata::AspectMetadata
};

/// How many times a [`TxnErrorKind::Retryable`] failure is retried before it is
/// returned (design section 5.1).
pub const MAX_RETRIES: u32 = 5;

/// The `segment_index` columns every row write sets, in the order [`row_values`] binds
/// them.
const ROW_COLUMNS: &str = "aspect, id, path, format_version, physical_type, time_unit, row_count, null_count, time_sorted, min_ts, max_ts, min_value, max_value, byte_len, gen, prec, frame_crc, commit_epoch, series_id";

/// One placeholder per [`ROW_COLUMNS`] entry.
const ROW_PLACEHOLDERS: &str = "?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?";

/// One `segment_index` row: the segment's descriptor plus the write-once columns layout
/// v2 adds beside it.
///
/// [`SegmentDescriptor`] belongs to `weft-physical-type` and describes a frame wherever
/// it is stored, so the columns that only mean something to this store's commit
/// protocols live here instead of on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexRow {
	/// The frame's descriptor; `desc.path` is the root-joined path it was written under.
	pub desc: SegmentDescriptor,
	/// The frame's generation: 0 for a legacy `{aspect}-{id}` frame, and from a
	/// per-aspect counter that is never reused for a write-once frame (S7, S10).
	pub gen: u64,
	/// The adoption-order key: `gen` for a seal, the largest member `prec` for a
	/// maintenance output. `None` on legacy rows, which count as 0.
	pub prec: Option<u64>,
	/// The frame's CRC-32 trailer. `None` until something binds it (legacy rows, until
	/// a backup or scrub fills it in).
	pub frame_crc: Option<u32>,
	/// The aspect epoch the row committed in. `None` on legacy rows.
	pub commit_epoch: Option<u64>,
	/// The tag series the row's frame holds (tags A7): 0, the empty tag set, for an untagged
	/// row; otherwise the id the aspect's series catalog holds for the series key the frame's
	/// envelope carries (TAG-7), which the commit that inserts the row resolved.
	pub series_id: u64,
}

impl IndexRow {
	/// A legacy row: generation 0, nothing bound. What every seal and in-place rewrite
	/// writes until the write-once protocols take over (S7-S10).
	#[must_use]
	pub const fn legacy(desc: SegmentDescriptor) -> Self {
		Self { desc, gen: 0, prec: None, frame_crc: None, commit_epoch: None, series_id: 0 }
	}

	/// The identity a precondition on this row names.
	#[must_use]
	pub const fn version(&self) -> RowVersion {
		RowVersion { id: self.desc.id, gen: self.gen, frame_crc: self.frame_crc }
	}
}

/// The version of a row a precondition expects to find: the row of its aspect with this
/// `id` and `gen` whose `frame_crc` is this one (`IS`, so `None` matches only NULL).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowVersion {
	pub id: u64,
	pub gen: u64,
	pub frame_crc: Option<u32>,
}

/// One change an [`IndexTxn`] applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexOp {
	/// Insert a row whose `(aspect, id)` must be free: a plain `INSERT`, never
	/// `OR REPLACE`. A taken key is a [`TxnErrorKind::Conflict`].
	InsertNew { aspect: String, row: IndexRow },
	/// Replace the row matching `expected` with `row`. Exactly one row must match.
	ReplaceExpected { aspect: String, expected: RowVersion, row: IndexRow },
	/// Delete the row matching `expected`. Exactly one row must match.
	DeleteExpected { aspect: String, expected: RowVersion },
	/// Delete the row matching each of `expected`, which name distinct ids: as many
	/// [`DeleteExpected`](Self::DeleteExpected)s, each row exactly at its version, but in
	/// a statement per `DELETE_CHUNK` rows rather than one per row (#507). Under Turso's
	/// MVCC each keyed delete cost milliseconds, growing with the versions earlier swaps
	/// left behind, so a squash of 10M rows spent ~350 s deleting its members one at a time.
	DeleteEveryExpected { aspect: String, expected: Vec<RowVersion> },
	/// Insert `row`, replacing any row with its `(aspect, id)` (`INSERT OR REPLACE`): the
	/// legacy [`SegmentIndexStore::insert`](crate::SegmentIndexStore::insert). No path of
	/// the store writes it any more: seals insert with [`InsertNew`](Self::InsertNew) (S7)
	/// and maintenance swaps with [`ReplaceExpected`](Self::ReplaceExpected) (S8, S9).
	Upsert { aspect: String, row: IndexRow },
	/// Delete the row with `(aspect, id)`, if any: the legacy
	/// [`SegmentIndexStore::delete`](crate::SegmentIndexStore::delete). Maintenance swaps
	/// delete their members with [`DeleteExpected`](Self::DeleteExpected) (S9).
	Delete { aspect: String, id: u64 },
	/// Raise `aspect`'s persisted allocator (its `aspect_seq` row) to at least `next_id`,
	/// `next_gen` and `epoch`, creating the row if the aspect has none. No value ever
	/// moves back, so a commit that used ids or generations below them keeps them from
	/// being reissued after a restart, whatever order such commits land in. A new row's
	/// `next_gen` is at least 1: generation 0 names the legacy `{aspect}-{id}` frames.
	SeqBump { aspect: String, next_id: u64, next_gen: u64, epoch: u64 },
	/// Journal `name`, a frame file directly under `segments/`, as a `'pending'` output of
	/// a maintenance operation on `aspect` (design section 5.3, M3): written, or about to
	/// be, and not yet swapped in. A plain `INSERT`: frame names are never reused, so a
	/// taken name is a [`TxnErrorKind::Conflict`].
	JournalPending { aspect: String, name: String, created_ms: i64 },
	/// Journal `name` as `'retired'` from `aspect` by the swap this transaction commits,
	/// in aspect epoch `retire_epoch` (M5): no live row references it any more, and the
	/// reaper unlinks it once no read that may still open it is running. A plain `INSERT`,
	/// as for [`JournalPending`](Self::JournalPending).
	JournalRetire { aspect: String, name: String, retire_epoch: u64, created_ms: i64 },
	/// Journal `name` as `'held'` from `aspect` (D-S16): a frame restore-mode
	/// recovery found carrying a `SERIES_KEY` extension, kept on disk and out of
	/// the reaper until TAG-9 binds series keys. A plain `INSERT`, as for
	/// [`JournalPending`](Self::JournalPending).
	JournalHeld { aspect: String, name: String, created_ms: i64 },
	/// Delete the journal row of `name`, whatever its state, if it has one: a swap clears
	/// its outputs' `'pending'` rows, the reaper and the open's replay the rows they
	/// processed.
	ClearJournal { name: String },
	/// Record `store_meta[key] = value`, replacing what was there. The open mirrors its
	/// `STORE_FORMAT` marker into `store_meta` with these.
	MetaSet { key: String, value: String },
	/// Raise `store_meta`'s `min_read_layout` and `min_write_layout` to at least `level`,
	/// creating them if absent; neither moves back. A write that needs a newer layout's
	/// readers puts this in its own transaction (`SegmentStore::ensure_floor`).
	RaiseFloor { level: u32 },
	/// Record that migration `id` (of release layout `layout`) applied, at `applied_ms`;
	/// a migration already recorded keeps its first record.
	RecordMigration { id: String, layout: u32, applied_ms: i64 },
	/// Write `aspect`'s segment-set rollup row (`aspect_metadata`, S11): a seal folds
	/// its fresh segment into the row it read, a swap writes the rollup its post-swap
	/// rows derive, a rebuild writes the rollup the index derives. `INSERT OR REPLACE`
	/// on the aspect key, so writing the same rollup twice changes nothing.
	PutRollup { aspect: String, meta: AspectMetadata },
	/// Record a quarantined segment (D-S12): `INSERT OR REPLACE` on the
	/// `(aspect, id, gen)` key, so re-running a recovery pass over a record it
	/// already wrote changes nothing. The row's delete travels in the same
	/// transaction, as a [`DeleteExpected`](Self::DeleteExpected).
	QuarantineInsert { record: crate::types::quarantine::QuarantineRecord },
	/// Delete a quarantine record, if any: an operator release or purge, or the
	/// TTL purge's per-record delete.
	QuarantineDelete { aspect: String, id: u64, gen: u64 },
	/// Raise `aspect`'s `aspect_seq.next_series_id` to at least `next_series_id`
	/// (R10, D-S12), creating the row if the aspect has none, and never lowering
	/// it: a series id, once handed out, is never handed out again.
	SeedSeries { aspect: String, next_series_id: u64 },
	/// Register `series_key` as series `series_id` of `aspect` in the series catalog
	/// (TAG-5): a plain `INSERT` on the `(aspect, series_key)` primary key, never
	/// `OR REPLACE`, so a key already registered is a [`TxnErrorKind::Conflict`] and its
	/// first id stands. The id comes from the aspect's allocator, so a caller always
	/// pairs this with a [`SeedSeries`](Self::SeedSeries) raising
	/// `next_series_id` past it, in the same transaction as the rows that use the
	/// series. The insert also re-checks that no key of `aspect` holds `series_id`, so
	/// a taken id is a `Conflict` as well. The empty key is series 0 and is never
	/// registered: registering it, or any key as series 0, is refused as
	/// [`TxnErrorKind::Definite`] before any statement runs.
	RegisterSeries { aspect: String, series_id: crate::SeriesId, series_key: crate::SeriesKey },
	/// Record an ingest batch in `ingest_ledger` (D-S13): a plain `INSERT`
	/// on the `(aspect, key)` primary key, never `OR REPLACE` — a key already
	/// recorded is a [`TxnErrorKind::Conflict`], because the ledger row is
	/// the proof that the batch committed exactly once, and replacing it
	/// would rewrite that proof. The batch's segment rows, allocator raise
	/// and rollup fold travel in the same transaction, so the ledger row
	/// exists if and only if the batch's segments do.
	RecordIngest { entry: crate::types::ingest::LedgerEntry },
	/// Record one commit in the aspect's change log, `segment_changes`
	/// (D-S20): one row per commit epoch, carrying the commit's time span
	/// and row count, in place of one queue entry per timestamp. A plain
	/// `INSERT` on the `(aspect, epoch)` primary key: epochs are handed
	/// out under the aspect's commit lock and never reused, so a taken key
	/// is a [`TxnErrorKind::Conflict`]. The segment rows, allocator raise
	/// and rollup fold of the same commit travel in the same transaction,
	/// so the change row exists if and only if the commit's segments do —
	/// there is no write-ahead entry for a commit that never landed, and
	/// no committed commit without its change row. On a store whose
	/// registry has not created `segment_changes` the op records nothing
	/// (see `record_change`): such a store has no change log to write
	/// and must not gain one outside a migration.
	RecordChange { aspect: String, epoch: u64, min_ts: Option<i64>, max_ts: Option<i64>, row_count: u64 },
	/// Delete `aspect`'s change-log rows at or below `through_epoch`
	/// (D-S20): the change log's dequeue, run by a consumer that has
	/// batched the changes it read. Rows above the epoch stay, including
	/// any a commit landed after the consumer's read. On a store without
	/// `segment_changes` the op deletes nothing (see `delete_changes`).
	DeleteChanges { aspect: String, through_epoch: u64 },
}

impl IndexOp {
	/// Whether the op re-checks, when it runs, the state its caller decided from, so
	/// that running it again on a later snapshot cannot overwrite or delete a row another
	/// writer committed in between (see the module documentation).
	const fn is_guarded(&self) -> bool {
		match self {
			// A floor raise only ever raises, and a migration keeps its first record, so
			// running them again over another writer's commit changes nothing that writer
			// did.
			//
			// A series registration finds a taken key, and a taken id, a conflict, as
			// `InsertNew` does a taken segment id, so running it again over another
			// writer's registration fails rather than rebinding the key or reusing the id.
			//
			// A journal insert finds a taken name a conflict, as `InsertNew` does a taken id,
			// and a journal delete removes the row of a name that is never reused, so
			// running it again removes nothing another writer made.
			//
			// A change-log insert names an epoch that is never reused, as a journal
			// insert names a frame that is never reused, and a change-log delete
			// removes only epochs a consumer already read: a commit that lands
			// after the read takes a higher epoch and is never deleted by it.
			// (A store whose registry never created the log probes absent on
			// every attempt alike, so its skip is stable under retry too.)
			//
			// A rollup write is guarded only because its callers hold the aspect's
			// commit lock across the whole transaction, retries included, so no other
			// writer of that aspect's rollup row can commit between attempts: a retry
			// re-runs the same fold over the same index state. An `IndexTxn` run
			// without that lock must not rely on it.
			Self::InsertNew { .. } | Self::ReplaceExpected { .. } | Self::DeleteExpected { .. } | Self::DeleteEveryExpected { .. } | Self::SeqBump { .. } | Self::SeedSeries { .. } | Self::RegisterSeries { .. } | Self::RaiseFloor { .. } | Self::RecordMigration { .. } | Self::JournalPending { .. } | Self::JournalRetire { .. } | Self::JournalHeld { .. } | Self::ClearJournal { .. } | Self::PutRollup { .. } | Self::RecordIngest { .. } | Self::RecordChange { .. } | Self::DeleteChanges { .. } => true,
			// `QuarantineInsert` replaces a record of the same key and
			// `QuarantineDelete` deletes one if it exists, so neither re-checks
			// what its caller decided from, like `Upsert` and `Delete`.
			Self::QuarantineInsert { .. } | Self::QuarantineDelete { .. } | Self::Upsert { .. } | Self::Delete { .. } | Self::MetaSet { .. } => false,
			// `MetaSet` replaces the value, so a retry would overwrite what another writer
			// committed in between. (Its one writer today is the open, under the root's
			// LOCK, which nothing races.)
		}
	}
}

/// The fault points one [`IndexTxn`] hits, so the crash tests can stop it between its steps.
///
/// The protocol that builds a transaction passes its own (a seal's `S-*`, a swap's `M-*`, from S8 and
/// S10 on). Every transaction S6 commits passes [`NONE`](Self::NONE): a point that every seal hit could
/// not be armed in-process while other tests seal alongside.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TxnPoints {
	/// Hit right after `BEGIN CONCURRENT`: `S-txn-begun`, `M-swap-begun`.
	pub begun: Option<FaultPoint>,
	/// Hit right after the op with this index has been applied, before the next one or
	/// COMMIT: `S-rows-inserted` after a seal's last row.
	pub after_op: Option<(usize, FaultPoint)>,
	/// Hit after COMMIT returned success. An error injected here is the phantom commit
	/// the design tests poison with: committed, but the caller sees a failure.
	/// `S-commit-phantom`, `M-swap-phantom`.
	pub phantom: Option<FaultPoint>,
}

impl TxnPoints {
	/// No fault points.
	pub const NONE: Self = Self { begun: None, after_op: None, phantom: None };
}

/// A list of [`IndexOp`]s that commit together or not at all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexTxn {
	ops: Vec<IndexOp>,
	points: TxnPoints,
}

/// What a committed [`IndexTxn`] changed: the rows each op affected, in op order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxnApplied {
	pub changes: Vec<u64>,
	/// How many attempts it took: 1, plus one per retry.
	pub attempts: u32,
}

/// Why an [`IndexTxn`] failed, which decides what its caller may do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxnErrorKind {
	/// An MVCC conflict raised before COMMIT, or by COMMIT's own validation (which rolls
	/// the transaction back before it writes the log record), that was not retried: an
	/// unguarded op had run (see the module documentation), the caller's `may_retry`
	/// declined ([`IndexTxn::run_while`]), or the conflict outlasted every retry. Nothing
	/// was written; the caller may try again later, from a fresh read.
	Retryable,
	/// A precondition failed. Nothing was written; the caller's view of the rows is stale.
	Conflict,
	/// Any other failure before COMMIT. Nothing was written.
	Definite,
	/// COMMIT returned an error other than a conflict found while validating the commit
	/// (or a phantom fault fired after it): the transaction may or may not be durable.
	/// The store must stop writing until a restart recovers.
	Ambiguous,
}

impl fmt::Display for TxnErrorKind {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			Self::Retryable => "an MVCC conflict",
			Self::Conflict => "a precondition that no longer holds",
			Self::Definite => "an error before COMMIT",
			Self::Ambiguous => "an ambiguous COMMIT",
		})
	}
}

/// A failed [`IndexTxn`]: its [`TxnErrorKind`], the op it failed at (when it failed at
/// one), what went wrong, and how many attempts were made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexTxnError {
	pub kind: TxnErrorKind,
	pub op: Option<usize>,
	pub message: String,
	/// How many attempts were made: 1, plus one per retry. The error is the last one's.
	pub attempts: u32,
}

impl IndexTxnError {
	const fn new(kind: TxnErrorKind, op: Option<usize>, message: String) -> Self {
		Self { kind, op, message, attempts: 1 }
	}

	/// Whether the transaction may have committed although it reported an error.
	#[must_use]
	pub fn is_ambiguous(&self) -> bool {
		self.kind == TxnErrorKind::Ambiguous
	}
}

impl fmt::Display for IndexTxnError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "segment_index transaction failed with {}", self.kind)?;
		if let Some(op) = self.op {
			write!(f, " at op {op}")?;
		}
		if self.attempts > 1 {
			write!(f, " (attempt {})", self.attempts)?;
		}
		write!(f, ": {}", self.message)
	}
}

/// A failed attempt of an [`IndexTxn`], and whether any of its ops had run, which
/// decides whether an unguarded transaction may be retried.
struct AttemptFailure {
	error: IndexTxnError,
	ops_ran: bool,
}

impl AttemptFailure {
	/// A failure before the first op ran: connecting, or `BEGIN`.
	const fn before_ops(error: IndexTxnError) -> Self {
		Self { error, ops_ran: false }
	}

	/// A failure once an op had run, or could have: from the ops themselves, COMMIT, or
	/// after it.
	const fn after_ops(error: IndexTxnError) -> Self {
		Self { error, ops_ran: true }
	}
}

impl std::error::Error for IndexTxnError {}

impl IndexTxn {
	/// A transaction of `ops`, hitting no fault points.
	#[must_use]
	pub const fn new(ops: Vec<IndexOp>) -> Self {
		Self { ops, points: TxnPoints::NONE }
	}

	/// The time span (`max_ts - min_ts`) of every segment row the transaction writes,
	/// with its aspect and series: what the prune's span bounds must cover before it commits.
	pub(crate) fn row_spans(&self) -> impl Iterator<Item = (&str, crate::SeriesId, i64)> {
		self.ops.iter().filter_map(|op| match op {
			IndexOp::InsertNew { aspect, row } | IndexOp::Upsert { aspect, row } | IndexOp::ReplaceExpected { aspect, row, .. } => Some((aspect.as_str(), crate::SeriesId(row.series_id), row.desc.max_ts?.saturating_sub(row.desc.min_ts?))),
			_ => None,
		})
	}

	/// The aspects whose series catalog this transaction registers a series in: what a
	/// catalog cache must forget once it has run.
	pub(crate) fn registered_aspects(&self) -> impl Iterator<Item = &str> {
		self.ops.iter().filter_map(|op| match op {
			IndexOp::RegisterSeries { aspect, .. } => Some(aspect.as_str()),
			_ => None,
		})
	}

	/// The same transaction, hitting `points`.
	#[must_use]
	pub const fn with_points(mut self, points: TxnPoints) -> Self {
		self.points = points;
		self
	}

	/// Apply every op in one `BEGIN CONCURRENT … COMMIT` on a fresh connection to `db`,
	/// retrying the whole transaction on a [`TxnErrorKind::Retryable`] failure when that
	/// is safe (see the module documentation).
	///
	/// # Errors
	///
	/// An [`IndexTxnError`] whose kind says whether the transaction is certain not to
	/// have committed (every kind but [`TxnErrorKind::Ambiguous`]).
	pub async fn run(&self, db: &turso::Database) -> Result<TxnApplied, IndexTxnError> {
		self.run_while(db, || true).await
	}

	/// [`run`](Self::run), asking `may_retry` before each retry, after its backoff: when it
	/// answers `false`, the conflict the retry would have resolved is returned instead. A
	/// store passes "not poisoned", so that a transaction waiting out a conflict does not
	/// commit after another writer poisoned the store.
	///
	/// # Errors
	///
	/// As [`run`](Self::run).
	pub async fn run_while(&self, db: &turso::Database, may_retry: impl Fn() -> bool + Send + Sync) -> Result<TxnApplied, IndexTxnError> {
		crate::exec::control_plane_write(async {
			let mut attempts = 1;
			loop {
				let failure = match self.attempt(db).await {
					Ok(changes) => return Ok(TxnApplied { changes, attempts }),
					Err(failure) => failure,
				};
				let error = IndexTxnError { attempts, ..failure.error };
				let retry_safe = !failure.ops_ran || self.ops.iter().all(IndexOp::is_guarded);
				if error.kind != TxnErrorKind::Retryable || !retry_safe || attempts > MAX_RETRIES {
					return Err(error);
				}
				tracing::debug!(retry = attempts, of = MAX_RETRIES, %error, "segment_index transaction lost an MVCC conflict; retrying it on a fresh snapshot");
				tokio::time::sleep(backoff(attempts)).await;
				if !may_retry() {
					return Err(error);
				}
				attempts += 1;
			}
		})
		.await
	}

	/// One attempt of [`run_while`](Self::run_while): the rows each op changed, or why it
	/// failed.
	async fn attempt(&self, db: &turso::Database) -> Result<Vec<u64>, AttemptFailure> {
		let conn = connect(db).await.map_err(|e| AttemptFailure::before_ops(IndexTxnError::new(TxnErrorKind::Definite, None, format!("connecting: {e}"))))?;
		begin_concurrent(&conn).await.inspect_err(|_| conn.discard()).map_err(|e| AttemptFailure::before_ops(IndexTxnError::new(statement_error_kind(&e), None, format!("BEGIN CONCURRENT: {e}"))))?;
		let changes = match self.apply_ops(&conn).await {
			Ok(changes) => changes,
			Err(e) => {
				conn.discard();
				rollback(&conn).await;
				return Err(AttemptFailure::after_ops(e));
			}
		};
		if let Err(e) = conn.execute("COMMIT", ()).await {
			// A COMMIT that failed validation rolled itself back; one that failed later
			// may have left the connection inside the transaction. Either way the
			// connection is closed rather than pooled (`discard`), and only recovery can
			// say what is durable.
			conn.discard();
			rollback(&conn).await;
			return Err(AttemptFailure::after_ops(IndexTxnError::new(commit_error_kind(&e), None, format!("COMMIT: {e}"))));
		}
		if let Some(point) = self.points.phantom {
			fault::hit(point).await.map_err(|e| AttemptFailure::after_ops(IndexTxnError::new(TxnErrorKind::Ambiguous, None, format!("after COMMIT: {e}"))))?;
		}
		Ok(changes)
	}

	/// Apply each op inside the open transaction, checking its precondition and hitting
	/// the fault points between them.
	async fn apply_ops(&self, conn: &turso::Connection) -> Result<Vec<u64>, IndexTxnError> {
		if let Some(point) = self.points.begun {
			fault::hit(point).await.map_err(|e| IndexTxnError::new(TxnErrorKind::Definite, None, e.to_string()))?;
		}
		let mut changes = Vec::with_capacity(self.ops.len());
		for (index, op) in self.ops.iter().enumerate() {
			#[cfg(test)]
			crate::types::exec::observe_scope();
			changes.push(apply(conn, op).await.map_err(|(kind, message)| IndexTxnError::new(kind, Some(index), message))?);
			if let Some((after, point)) = self.points.after_op {
				if after == index {
					fault::hit(point).await.map_err(|e| IndexTxnError::new(TxnErrorKind::Definite, Some(index), e.to_string()))?;
				}
			}
		}
		Ok(changes)
	}
}

/// `BEGIN CONCURRENT`, then start the transaction for real; on failure, roll it back.
///
/// Since turso 0.9 `BEGIN CONCURRENT` is lazy: the transaction takes the checkpoint gate
/// and its snapshot when its first statement is stepped, so a `Busy` from a running
/// TRUNCATE checkpoint surfaced in the caller's first write instead of at `BEGIN`.
/// Stepping one read of `sqlite_schema` here brings it back to `BEGIN`, where callers
/// that retry a busy `BEGIN` (or probe a lock with one) expect it. Preparing the read is
/// not enough: turso starts the transaction only when a statement is stepped.
///
/// # Errors
///
/// Whatever `BEGIN CONCURRENT` or the read returns, `Busy` included.
pub(crate) async fn begin_concurrent(conn: &turso::Connection) -> Result<(), turso::Error> {
	conn.execute("BEGIN CONCURRENT", ()).await?;
	let started = async {
		let mut rows = conn.query("SELECT 1 FROM sqlite_schema LIMIT 1", ()).await?;
		rows.next().await.map(drop)
	}
	.await;
	if started.is_err() {
		// Leave the connection out of the transaction, so a caller that retries the
		// `BEGIN` on it is not refused for already being inside one.
		let _ = conn.execute("ROLLBACK", ()).await;
	}
	started
}

/// Apply one op and check its precondition, returning the rows it changed.
async fn apply(conn: &turso::Connection, op: &IndexOp) -> Result<u64, (TxnErrorKind, String)> {
	let statement_error = |what: &str, e: &turso::Error| (statement_error_kind(e), format!("{what}: {e}"));
	match op {
		IndexOp::InsertNew { aspect, row } => {
			let sql = format!("INSERT INTO segment_index ({ROW_COLUMNS}) VALUES ({ROW_PLACEHOLDERS})");
			conn.execute(sql, row_values(aspect, row)?).await.map_err(|e| statement_error(&format!("inserting {aspect:?} segment {}", row.desc.id), &e))
		}
		IndexOp::Upsert { aspect, row } => {
			let sql = format!("INSERT OR REPLACE INTO segment_index ({ROW_COLUMNS}) VALUES ({ROW_PLACEHOLDERS})");
			conn.execute(sql, row_values(aspect, row)?).await.map_err(|e| statement_error(&format!("upserting {aspect:?} segment {}", row.desc.id), &e))
		}
		IndexOp::ReplaceExpected { aspect, expected, row } => {
			let assignments = ROW_COLUMNS.split(", ").map(|column| format!("{column} = ?")).collect::<Vec<_>>().join(", ");
			let sql = format!("UPDATE segment_index SET {assignments} WHERE aspect = ? AND id = ? AND gen = ? AND frame_crc IS ?");
			let mut params = row_values(aspect, row)?;
			params.extend(version_values(aspect, *expected));
			let changed = conn.execute(sql, params).await.map_err(|e| statement_error(&format!("replacing {aspect:?} segment {}", expected.id), &e))?;
			expect_one(changed, "replace", aspect, *expected)
		}
		IndexOp::DeleteExpected { aspect, expected } => {
			let sql = "DELETE FROM segment_index WHERE aspect = ? AND id = ? AND gen = ? AND frame_crc IS ?";
			let changed = conn.execute(sql, version_values(aspect, *expected)).await.map_err(|e| statement_error(&format!("deleting {aspect:?} segment {}", expected.id), &e))?;
			expect_one(changed, "delete", aspect, *expected)
		}
		IndexOp::DeleteEveryExpected { aspect, expected } => {
			let mut changed = 0;
			for chunk in expected.chunks(DELETE_CHUNK) {
				let versions = vec!["(id = ? AND gen = ? AND frame_crc IS ?)"; chunk.len()].join(" OR ");
				let sql = format!("DELETE FROM segment_index WHERE aspect = ? AND ({versions})");
				let mut params = vec![Value::Text(aspect.clone())];
				for version in chunk {
					params.extend(version_values(aspect, *version).into_iter().skip(1));
				}
				let deleted = conn.execute(sql, params).await.map_err(|e| statement_error(&format!("deleting {} {aspect:?} segments", chunk.len()), &e))?;
				// The ids are distinct, so the count falls short exactly when some row is not
				// at the version its caller read.
				if deleted != chunk.len() as u64 {
					let ids = chunk.iter().map(|version| version.id.to_string()).collect::<Vec<_>>().join(", ");
					return Err((TxnErrorKind::Conflict, format!("delete expected the {} {aspect:?} rows with ids {ids} at the versions read, and matched {deleted}", chunk.len())));
				}
				changed += deleted;
			}
			Ok(changed)
		}
		IndexOp::Delete { aspect, id } => conn.execute("DELETE FROM segment_index WHERE aspect = ? AND id = ?", vec![Value::Text(aspect.clone()), integer(*id)]).await.map_err(|e| statement_error(&format!("deleting {aspect:?} segment {id}"), &e)),
		IndexOp::SeqBump { aspect, next_id, next_gen, epoch } => {
			// A new row's `next_gen` is at least 1: generation 0 names the legacy
			// `{aspect}-{id}` frames, so no write-once frame may take it.
			let sql = "INSERT INTO aspect_seq (aspect, next_id, next_gen, epoch) VALUES (?, ?, ?, ?) ON CONFLICT (aspect) DO UPDATE SET next_id = MAX(next_id, excluded.next_id), next_gen = MAX(next_gen, excluded.next_gen), epoch = MAX(epoch, excluded.epoch)";
			conn.execute(sql, vec![Value::Text(aspect.clone()), integer(*next_id), integer((*next_gen).max(1)), integer(*epoch)]).await.map_err(|e| statement_error(&format!("raising the {aspect:?} allocator to id {next_id}, generation {next_gen}"), &e))
		}
		IndexOp::JournalPending { aspect, name, created_ms } => {
			let sql = "INSERT INTO frame_journal (name, aspect, state, retire_epoch, created_ms) VALUES (?, ?, 'pending', NULL, ?)";
			conn.execute(sql, vec![Value::Text(name.clone()), Value::Text(aspect.clone()), Value::Integer(*created_ms)]).await.map_err(|e| statement_error(&format!("journaling {aspect:?} output {name} as pending"), &e))
		}
		IndexOp::JournalRetire { aspect, name, retire_epoch, created_ms } => {
			let sql = "INSERT INTO frame_journal (name, aspect, state, retire_epoch, created_ms) VALUES (?, ?, 'retired', ?, ?)";
			conn.execute(sql, vec![Value::Text(name.clone()), Value::Text(aspect.clone()), integer(*retire_epoch), Value::Integer(*created_ms)]).await.map_err(|e| statement_error(&format!("journaling {aspect:?} frame {name} as retired"), &e))
		}
		IndexOp::JournalHeld { aspect, name, created_ms } => {
			let sql = "INSERT INTO frame_journal (name, aspect, state, retire_epoch, created_ms) VALUES (?, ?, 'held', NULL, ?)";
			conn.execute(sql, vec![Value::Text(name.clone()), Value::Text(aspect.clone()), Value::Integer(*created_ms)]).await.map_err(|e| statement_error(&format!("journaling {aspect:?} frame {name} as held"), &e))
		}
		IndexOp::ClearJournal { name } => conn.execute("DELETE FROM frame_journal WHERE name = ?", vec![Value::Text(name.clone())]).await.map_err(|e| statement_error(&format!("clearing the journal row of {name}"), &e)),
		IndexOp::MetaSet { key, value } => conn.execute("INSERT OR REPLACE INTO store_meta (key, value) VALUES (?, ?)", vec![Value::Text(key.clone()), Value::Text(value.clone())]).await.map_err(|e| statement_error(&format!("recording store_meta {key}"), &e)),
		IndexOp::RaiseFloor { level } => {
			// store_meta holds text, so the comparison casts: as text, "10" < "9".
			let sql = "INSERT INTO store_meta (key, value) VALUES (?, ?) ON CONFLICT (key) DO UPDATE SET value = CAST(MAX(CAST(value AS INTEGER), CAST(excluded.value AS INTEGER)) AS TEXT)";
			let mut changed = 0;
			for key in ["min_read_layout", "min_write_layout"] {
				changed += conn.execute(sql, vec![Value::Text(key.to_string()), Value::Text(level.to_string())]).await.map_err(|e| statement_error(&format!("raising store_meta {key} to {level}"), &e))?;
			}
			Ok(changed)
		}
		IndexOp::RecordMigration { id, layout, applied_ms } => conn.execute("INSERT OR IGNORE INTO store_migrations (id, layout, applied_ms) VALUES (?, ?, ?)", vec![Value::Text(id.clone()), Value::Integer(i64::from(*layout)), Value::Integer(*applied_ms)]).await.map_err(|e| statement_error(&format!("recording migration {id}"), &e)),
		IndexOp::PutRollup { aspect, meta } => {
			let (min_ts, max_ts) = meta.time_range.map_or((Value::Null, Value::Null), |(lo, hi)| (Value::Integer(lo), Value::Integer(hi)));
			let decimal = |value: Option<&bigdecimal::BigDecimal>| value.map_or(Value::Null, |v| Value::Text(v.to_plain_string()));
			let (min_value, max_value) = meta.value_range.as_ref().map_or((Value::Null, Value::Null), |(lo, hi)| (decimal(Some(lo)), decimal(Some(hi))));
			conn.execute(
				"INSERT OR REPLACE INTO aspect_metadata
				(aspect, segment_count, total_rows, total_nulls, total_bytes, unsorted_segments, min_ts, max_ts, min_value, max_value)
				VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
				vec![Value::Text(aspect.clone()), integer(meta.segment_count as u64), integer(meta.total_rows), integer(meta.total_nulls), integer(meta.total_bytes), integer(meta.unsorted_segments as u64), min_ts, max_ts, min_value, max_value],
			)
			.await
			.map_err(|e| statement_error(&format!("writing the {aspect:?} rollup"), &e))
		}
		IndexOp::QuarantineInsert { record } => {
			let (min_ts, max_ts) = (record.min_ts.map_or(Value::Null, Value::Integer), record.max_ts.map_or(Value::Null, Value::Integer));
			conn.execute("INSERT OR REPLACE INTO segment_quarantine (aspect, id, gen, name, reason, descriptor_json, quarantined_ms, class, min_ts, max_ts, series_id) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)", vec![Value::Text(record.aspect.clone()), integer(record.id), integer(record.gen), Value::Text(record.name.clone()), Value::Text(record.reason.clone()), record.descriptor_json.clone().map_or(Value::Null, Value::Text), Value::Integer(record.quarantined_ms), Value::Text(record.class.as_str().to_string()), min_ts, max_ts, integer(record.series_id)]).await.map_err(|e| statement_error(&format!("quarantining {} segment {}", record.aspect, record.id), &e))
		}
		IndexOp::QuarantineDelete { aspect, id, gen } => conn.execute("DELETE FROM segment_quarantine WHERE aspect = ? AND id = ? AND gen = ?", vec![Value::Text(aspect.clone()), integer(*id), integer(*gen)]).await.map_err(|e| statement_error(&format!("deleting the quarantine record of {aspect:?} segment {id}"), &e)),
		IndexOp::SeedSeries { aspect, next_series_id } => conn.execute("INSERT INTO aspect_seq (aspect, next_id, next_gen, epoch, next_series_id) VALUES (?, 1, 0, 0, ?) ON CONFLICT (aspect) DO UPDATE SET next_series_id = MAX(next_series_id, excluded.next_series_id)", vec![Value::Text(aspect.clone()), integer(*next_series_id)]).await.map_err(|e| statement_error(&format!("seeding the {aspect:?} next_series_id"), &e)),
		IndexOp::RegisterSeries { aspect, series_id, series_key } => register_series(conn, aspect, *series_id, series_key).await,
		IndexOp::RecordIngest { entry } => {
			let series_ids = entry.series_ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
			conn.execute("INSERT INTO ingest_ledger (aspect, key, fingerprint, row_count, min_ts, max_ts, id_lo, id_hi, receipt_json, commit_epoch, created_ms, series_ids) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)", vec![Value::Text(entry.aspect.clone()), Value::Text(entry.key.clone()), Value::Integer(entry.fingerprint), integer(entry.row_count as u64), entry.min_ts.map_or(Value::Null, Value::Integer), entry.max_ts.map_or(Value::Null, Value::Integer), entry.id_lo.map_or(Value::Null, integer), entry.id_hi.map_or(Value::Null, integer), Value::Text(entry.receipt_json.clone()), integer(entry.commit_epoch), Value::Integer(entry.created_ms), Value::Text(series_ids)]).await.map_err(|e| statement_error(&format!("recording the ingest of {:?} under key {:?}", entry.aspect, entry.key), &e))
		}
		IndexOp::RecordChange { aspect, epoch, min_ts, max_ts, row_count } => record_change(conn, aspect, *epoch, *min_ts, *max_ts, *row_count).await,
		IndexOp::DeleteChanges { aspect, through_epoch } => delete_changes(conn, aspect, *through_epoch).await,
	}
}

/// [`IndexOp::RecordChange`]: write the commit's row in the change log,
/// unless this store's registry has not created `segment_changes`. A
/// store a newer layout opened without migrating (FRE-12a) has no change
/// log for this build to write and must not gain one — no migration may
/// run — and the change-log reader reads the missing table as no
/// changes, so the write agrees: it records nothing and the commit
/// proceeds.
async fn record_change(conn: &turso::Connection, aspect: &str, epoch: u64, min_ts: Option<i64>, max_ts: Option<i64>, row_count: u64) -> Result<u64, (TxnErrorKind, String)> {
	if !change_log_exists(conn, aspect).await? {
		return Ok(0);
	}
	conn.execute("INSERT INTO segment_changes (aspect, epoch, min_ts, max_ts, row_count) VALUES (?, ?, ?, ?, ?)", vec![Value::Text(aspect.to_string()), integer(epoch), min_ts.map_or(Value::Null, Value::Integer), max_ts.map_or(Value::Null, Value::Integer), integer(row_count)]).await.map_err(|e| (statement_error_kind(&e), format!("recording the change of {aspect:?} at epoch {epoch}: {e}")))
}

/// [`IndexOp::DeleteChanges`]: drop the change-log rows a consumer has
/// batched, under the same missing-table agreement as [`record_change`]:
/// a store without `segment_changes` has nothing to delete.
async fn delete_changes(conn: &turso::Connection, aspect: &str, through_epoch: u64) -> Result<u64, (TxnErrorKind, String)> {
	if !change_log_exists(conn, aspect).await? {
		return Ok(0);
	}
	conn.execute("DELETE FROM segment_changes WHERE aspect = ? AND epoch <= ?", vec![Value::Text(aspect.to_string()), integer(through_epoch)]).await.map_err(|e| (statement_error_kind(&e), format!("deleting the changes of {aspect:?} through epoch {through_epoch}: {e}")))
}

/// Whether this store's registry has created `segment_changes`, probed
/// on the transaction's own connection — the probe the change-log
/// reader runs before it queries the table.
async fn change_log_exists(conn: &turso::Connection, aspect: &str) -> Result<bool, (TxnErrorKind, String)> {
	super::migrations::table_exists(conn, "segment_changes").await.map_err(|e| {
		let kind = e.downcast_ref::<turso::Error>().map_or(TxnErrorKind::Definite, statement_error_kind);
		(kind, format!("checking for the change log of {aspect:?}: {e}"))
	})
}

/// [`IndexOp::RegisterSeries`]: refuse series 0 and the empty key, then insert the
/// registration only if neither its key nor its id is taken in `aspect`.
async fn register_series(conn: &turso::Connection, aspect: &str, series_id: crate::SeriesId, series_key: &crate::SeriesKey) -> Result<u64, (TxnErrorKind, String)> {
	// Series 0 is the empty tag set, implicit and never registered: a row for
	// either would give the empty tag set, or a non-empty key, two ids.
	if series_id == crate::SeriesId::UNTAGGED || series_key.is_empty() {
		return Err((TxnErrorKind::Definite, format!("registering {aspect:?} series {series_id} for key {:?}: series 0 and the empty key are implicit and never registered", series_key.as_str())));
	}
	// The primary key guards the key (a taken key is a constraint error, so a
	// `Conflict`); the `NOT EXISTS` guards the id, so a retry whose id another
	// writer registered in between inserts nothing and is a `Conflict` too.
	let sql = "INSERT INTO series (aspect, series_key, series_id) SELECT ?, ?, ? WHERE NOT EXISTS (SELECT 1 FROM series WHERE aspect = ? AND series_id = ?)";
	let params = vec![Value::Text(aspect.to_string()), Value::Text(series_key.as_str().to_string()), integer(series_id.0), Value::Text(aspect.to_string()), integer(series_id.0)];
	let changed = conn.execute(sql, params).await.map_err(|e| (statement_error_kind(&e), format!("registering {aspect:?} series {series_id}: {e}")))?;
	if changed == 1 {
		Ok(changed)
	} else {
		Err((TxnErrorKind::Conflict, format!("registering {aspect:?} series {series_id}: the id is already registered to another key")))
	}
}

/// The rows one statement of [`IndexOp::DeleteEveryExpected`] deletes: a squash group's
/// members in one (64 for 65,536-row segments over 1,024-row seals), while the
/// `OR` chain stays inside Turso's expression depth of 100, which refuses 256 terms.
const DELETE_CHUNK: usize = 64;

/// A precondition holds when the guarded statement changed exactly one row.
fn expect_one(changed: u64, what: &str, aspect: &str, expected: RowVersion) -> Result<u64, (TxnErrorKind, String)> {
	if changed == 1 {
		return Ok(changed);
	}
	let crc = expected.frame_crc.map_or_else(|| "NULL".to_string(), |crc| format!("{crc:#010x}"));
	Err((TxnErrorKind::Conflict, format!("{what} expected one {aspect:?} row with id {}, gen {} and frame_crc {crc}, and matched {changed}", expected.id, expected.gen)))
}

/// The values [`ROW_COLUMNS`] binds for `row` under `aspect`.
fn row_values(aspect: &str, row: &IndexRow) -> Result<Vec<Value>, (TxnErrorKind, String)> {
	let desc = &row.desc;
	let json = |what: &str, value: Result<String, serde_json::Error>| value.map(Value::Text).map_err(|e| (TxnErrorKind::Definite, format!("encoding the {what} of {aspect:?} segment {}: {e}", desc.id)));
	let physical_type = match &desc.physical_type {
		Some(pt) => json("physical type", serde_json::to_string(pt))?,
		None => Value::Null,
	};
	let time_unit = match &desc.time_unit {
		Some(tu) => json("time unit", serde_json::to_string(tu))?,
		None => Value::Null,
	};
	let decimal = |value: Option<&bigdecimal::BigDecimal>| value.map_or(Value::Null, |v| Value::Text(v.to_plain_string()));
	Ok(vec![Value::Text(aspect.to_string()), integer(desc.id), Value::Text(desc.path.clone()), Value::Integer(i64::from(desc.format_version)), physical_type, time_unit, integer(desc.row_count as u64), integer(desc.null_count as u64), Value::Integer(i64::from(desc.time_sorted)), desc.min_ts.map_or(Value::Null, Value::Integer), desc.max_ts.map_or(Value::Null, Value::Integer), decimal(desc.min_value.as_ref()), decimal(desc.max_value.as_ref()), integer(desc.byte_len), integer(row.gen), row.prec.map_or(Value::Null, integer), row.frame_crc.map_or(Value::Null, |crc| Value::Integer(i64::from(crc))), row.commit_epoch.map_or(Value::Null, integer), integer(row.series_id)])
}

/// The `aspect = ? AND id = ? AND gen = ? AND frame_crc IS ?` values of `expected`.
fn version_values(aspect: &str, expected: RowVersion) -> [Value; 4] {
	[Value::Text(aspect.to_string()), integer(expected.id), integer(expected.gen), expected.frame_crc.map_or(Value::Null, |crc| Value::Integer(i64::from(crc)))]
}

/// A `u64` as SQL stores it (saturating, as the rest of the index does).
fn integer(n: u64) -> Value {
	Value::Integer(i64::try_from(n).unwrap_or(i64::MAX))
}

/// Roll back what is left of a failed attempt. Its error is not interesting: Turso has
/// already rolled back a transaction that hit a conflict, and the caller has marked the
/// connection to be closed rather than pooled.
async fn rollback(conn: &turso::Connection) {
	if let Err(e) = conn.execute("ROLLBACK", ()).await {
		tracing::trace!(error = %e, "ROLLBACK after a failed segment_index transaction");
	}
}

/// Whether `e` is an MVCC conflict that retrying the whole transaction can resolve: a
/// busy database, a stale snapshot or aborted commit dependency (`BusySnapshot`), or a
/// write-write conflict (Turso 0.8 reports the last only as a generic error, by its
/// message; `database/inputs.rs` matches it the same way).
fn is_mvcc_conflict(e: &turso::Error) -> bool {
	match e {
		turso::Error::Busy(_) | turso::Error::BusySnapshot(_) => true,
		turso::Error::Error(message) => message.contains("Write-write conflict"),
		_ => false,
	}
}

/// The kind of an error from `BEGIN` or an op's statement, all before COMMIT.
fn statement_error_kind(e: &turso::Error) -> TxnErrorKind {
	if is_mvcc_conflict(e) {
		TxnErrorKind::Retryable
	} else if matches!(e, turso::Error::Constraint(_)) {
		// A plain INSERT onto a taken key: the "must not exist" precondition failed.
		TxnErrorKind::Conflict
	} else {
		TxnErrorKind::Definite
	}
}

/// The kind of an error COMMIT returned: ambiguous, except for the conflicts Turso
/// detects while validating the commit, before it writes the log record (see the module
/// documentation). A plain `Busy` stays ambiguous: nothing pins down where in the
/// commit it can arise.
fn commit_error_kind(e: &turso::Error) -> TxnErrorKind {
	match e {
		turso::Error::BusySnapshot(_) => TxnErrorKind::Retryable,
		turso::Error::Error(message) if message.contains("Write-write conflict") => TxnErrorKind::Retryable,
		_ => TxnErrorKind::Ambiguous,
	}
}

/// The wait before retry `retry` (from 1): doubling from 20 ms to at most 320 ms, plus up
/// to half again of jitter, so two writers that conflicted do not retry in step.
fn backoff(retry: u32) -> Duration {
	let base = 10_u64 << retry.min(5);
	Duration::from_millis(base + fastrand::u64(0..=base / 2))
}

#[cfg(test)]
mod tests {
	use bigdecimal::BigDecimal;
	use weft_physical_type::{timestamp::TimeUnit, Segment};

	use super::*;
	use crate::SegmentIndexStore;

	#[test]
	fn statement_errors_classify_by_what_a_retry_can_fix() {
		assert_eq!(statement_error_kind(&turso::Error::Busy("database is locked".into())), TxnErrorKind::Retryable);
		assert_eq!(statement_error_kind(&turso::Error::BusySnapshot("stale".into())), TxnErrorKind::Retryable);
		assert_eq!(statement_error_kind(&turso::Error::Error("Write-write conflict".into())), TxnErrorKind::Retryable);
		assert_eq!(statement_error_kind(&turso::Error::Constraint("UNIQUE constraint failed: segment_index.aspect, segment_index.id".into())), TxnErrorKind::Conflict);
		assert_eq!(statement_error_kind(&turso::Error::Error("no such table: segment_index".into())), TxnErrorKind::Definite);
		assert_eq!(statement_error_kind(&turso::Error::IoError(std::io::ErrorKind::Other, "write")), TxnErrorKind::Definite);
	}

	/// Any COMMIT error may have left the transaction durable, except the validation
	/// conflicts Turso raises before it writes the log record.
	#[test]
	fn commit_errors_are_ambiguous_unless_validation_refused_the_commit() {
		assert_eq!(commit_error_kind(&turso::Error::IoError(std::io::ErrorKind::Other, "sync")), TxnErrorKind::Ambiguous);
		assert_eq!(commit_error_kind(&turso::Error::Error("I/O error: fsync failed".into())), TxnErrorKind::Ambiguous);
		assert_eq!(commit_error_kind(&turso::Error::Busy("database is locked".into())), TxnErrorKind::Ambiguous);
		assert_eq!(commit_error_kind(&turso::Error::Constraint("x".into())), TxnErrorKind::Ambiguous);
		assert_eq!(commit_error_kind(&turso::Error::BusySnapshot("Commit dependency aborted, rollback and retry the whole transaction".into())), TxnErrorKind::Retryable);
		assert_eq!(commit_error_kind(&turso::Error::Error("Write-write conflict".into())), TxnErrorKind::Retryable);
	}

	#[test]
	fn the_backoff_grows_and_is_bounded() {
		for retry in 1..=MAX_RETRIES {
			let base = 10_u64 << retry;
			let wait = backoff(retry).as_millis();
			assert!((u128::from(base)..=u128::from(base + base / 2)).contains(&wait), "retry {retry}: {wait} ms");
		}
		assert!(backoff(64) <= Duration::from_millis(480));
	}

	/// A write-once row for segment `id` of generation `gen` with frame CRC `crc`.
	fn row(id: u64, gen: u64, crc: Option<u32>) -> IndexRow {
		let base = i64::try_from(id).expect("small id") * 100;
		let ts: Vec<i64> = (0..4).map(|i| base + i * 10).collect();
		let vs: Vec<BigDecimal> = (0..4).map(BigDecimal::from).collect();
		let segment = Segment::build(&ts, &vs, TimeUnit::Seconds, &BigDecimal::from(0)).expect("builds");
		let desc = SegmentDescriptor::of_segment(id, format!("/root/segments/a~g{gen}~p{gen}.weftseg"), 64 + id, &segment);
		IndexRow { desc, gen, prec: Some(gen), frame_crc: crc, commit_epoch: Some(gen + 1), series_id: 0 }
	}

	/// `aspect`'s rows, in id order.
	async fn rows_of(index: &SegmentIndexStore, aspect: &str) -> Vec<IndexRow> {
		index.rows(aspect).await.expect("reads the rows")
	}

	/// The aspect every test transaction writes.
	const ASPECT: &str = "a";

	fn insert(row: IndexRow) -> IndexOp {
		IndexOp::InsertNew { aspect: ASPECT.to_string(), row }
	}

	fn replace(expected: RowVersion, row: IndexRow) -> IndexOp {
		IndexOp::ReplaceExpected { aspect: ASPECT.to_string(), expected, row }
	}

	fn delete(expected: RowVersion) -> IndexOp {
		IndexOp::DeleteExpected { aspect: ASPECT.to_string(), expected }
	}

	/// The rows [`the_txn_under_test`] expects to find: `C` (id 2, gen 1, a CRC) and `D`
	/// (id 3, gen 1, no CRC yet), committed on their own first.
	fn base_rows() -> [IndexRow; 2] {
		[row(2, 1, Some(0xC0FF_EE00)), row(3, 1, None)]
	}

	/// Two inserts (`A`, `B`), then a replace of `C` by its next generation and a delete
	/// of `D`, each guarded by the version [`base_rows`] committed.
	fn the_txn_under_test() -> IndexTxn {
		let [c, d] = base_rows();
		IndexTxn::new(vec![insert(row(0, 1, Some(1))), insert(row(1, 1, Some(2))), replace(c.version(), row(2, 2, Some(0xC0FF_EE01))), delete(d.version())])
	}

	/// Risk 1(b) of the design, pinned: Turso's MVCC conflicts are per row, so concurrent
	/// transactions on different rows (64 of them, over four aspects) all commit on their
	/// first attempt, with no retry to hide a conflict. Writers of one row do conflict,
	/// and Turso reports many of those from COMMIT itself ("Write-write conflict", raised
	/// while it validates the commit, before it writes the log record). An `IndexTxn`
	/// never calls one ambiguous, so a race between two writers of a row cannot poison a
	/// store. Nor does it replay a legacy upsert that lost: each of the 16 upserters
	/// either committed on its first attempt or failed `Retryable` there, and the row
	/// holds the version of one that committed.
	#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
	async fn only_writers_of_one_row_conflict_and_never_ambiguously() {
		let dir = tempfile::TempDir::new().expect("tempdir");
		let path = dir.path().join("segment_index.db").to_string_lossy().into_owned();
		drop(SegmentIndexStore::open_migrated(&path).await.expect("creates the index"));
		let db = std::sync::Arc::new(turso::Builder::new_local(&path).build().await.expect("opens the database"));
		let upsert = |aspect: String, id: u64, version: usize| {
			let mut desc = row(id, 0, None).desc;
			desc.path = format!("/root/segments/{aspect}-{id}.v{version}.weftseg");
			IndexTxn::new(vec![IndexOp::Upsert { aspect, row: IndexRow::legacy(desc) }])
		};

		let distinct: Vec<_> = (0..64_u64)
			.map(|i| {
				let (db, txn) = (db.clone(), upsert(format!("a{}", i % 4), i, 0));
				tokio::spawn(async move { txn.run(&db).await })
			})
			.collect();
		for (i, task) in distinct.into_iter().enumerate() {
			let applied = task.await.expect("joins").unwrap_or_else(|e| panic!("transaction {i}, alone on its row, conflicted: {e}"));
			assert_eq!((applied.changes, applied.attempts), (vec![1], 1), "transaction {i}");
		}

		let one_row: Vec<_> = (0..16)
			.map(|version| {
				let (db, txn) = (db.clone(), upsert("a0".to_string(), 1000, version));
				tokio::spawn(async move { (version, txn.run(&db).await) })
			})
			.collect();
		let mut committed = Vec::new();
		for task in one_row {
			match task.await.expect("joins") {
				(version, Ok(applied)) => {
					assert_eq!(applied.attempts, 1, "upserter {version} committed on its first attempt, not by replaying itself over a winner");
					committed.push(format!("/root/segments/a0-1000.v{version}.weftseg"));
				}
				(version, Err(e)) => assert_eq!((e.kind, e.attempts), (TxnErrorKind::Retryable, 1), "upserter {version}: a conflict over one row is never ambiguous, and a legacy upsert is not retried: {e}"),
			}
		}
		let mut kept = db.connect().expect("connects").query("SELECT path FROM segment_index WHERE aspect = 'a0' AND id = 1000", ()).await.expect("reads");
		let kept = kept.next().await.expect("reads").expect("the contended row").get_value(0).expect("its path").as_text().cloned().expect("text");
		drop(db);
		assert!(!committed.is_empty(), "the writers of one row are serialised, not all refused");
		assert!(committed.contains(&kept), "the row holds the version of an upserter that reported success, {kept:?}");
	}

	/// The hazard the retry rule exists for, made deterministic. A winner holds an
	/// uncommitted change to row 5 while a loser's transaction runs, so the loser's first
	/// attempt conflicts; `may_retry` then commits the winner before letting a retry go
	/// ahead, which is exactly the window a retry on a fresh snapshot runs in.
	///
	/// - A legacy `Upsert` or `Delete` of the row is not retried: it fails `Retryable` on
	///   its first attempt, without asking, and the winner's row stands. (Retried, the
	///   upsert would have replaced the winner's row and the delete removed it, both
	///   reporting success.)
	/// - A guarded `ReplaceExpected` of the version the loser read is retried, and the
	///   retry, on a snapshot holding the winner's commit, fails its precondition: a
	///   `Conflict`, and the winner's row still stands.
	#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
	async fn a_retry_never_replays_an_unguarded_op_over_the_winners_commit() {
		let base = row(5, 1, Some(10));
		let winner = row(5, 2, Some(20));
		let losers = [("upsert", IndexOp::Upsert { aspect: ASPECT.to_string(), row: IndexRow::legacy(row(5, 0, None).desc) }, TxnErrorKind::Retryable, 1, 0), ("delete", IndexOp::Delete { aspect: ASPECT.to_string(), id: 5 }, TxnErrorKind::Retryable, 1, 0), ("guarded replace", replace(base.version(), row(5, 3, Some(30))), TxnErrorKind::Conflict, 2, 1)];
		for (what, op, kind, attempts, asked) in losers {
			let dir = tempfile::TempDir::new().expect("tempdir");
			let path = dir.path().join("segment_index.db").to_string_lossy().into_owned();
			let index = SegmentIndexStore::open_migrated(&path).await.expect("opens");
			index.apply(&IndexTxn::new(vec![insert(base.clone())])).await.expect("commits the base row");

			let winning = index.database().connect().expect("connects");
			winning.execute("BEGIN CONCURRENT", ()).await.expect("begins");
			apply(&winning, &replace(base.version(), winner.clone())).await.expect("the winner takes the row first");
			let (go, go_rx) = std::sync::mpsc::channel::<()>();
			let (done_tx, done) = std::sync::mpsc::channel::<()>();
			// `apply_while` wants a `Send` callback; a bare `Receiver` is not `Sync`.
			let done = std::sync::Mutex::new(done);
			let committer = tokio::spawn(async move {
				tokio::task::spawn_blocking(move || go_rx.recv()).await.expect("joins").expect("told to commit");
				winning.execute("COMMIT", ()).await.expect("the winner commits");
				done_tx.send(()).expect("reports the commit");
			});
			let asks = std::sync::atomic::AtomicU32::new(0);
			let commit_the_winner = || {
				if asks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
					go.send(()).expect("starts the commit");
					done.lock().expect("not poisoned").recv().expect("waits for it");
				}
				true
			};
			let err = index.apply_while(&IndexTxn::new(vec![op]), commit_the_winner).await.expect_err(what);
			if asks.load(std::sync::atomic::Ordering::SeqCst) == 0 {
				go.send(()).expect("starts the commit");
			}
			committer.await.expect("the winner committed");
			let rows = rows_of(&index, ASPECT).await;
			drop(index);
			assert_eq!((err.kind, err.attempts, asks.into_inner()), (kind, attempts, asked), "{what}: {err}");
			assert_eq!(rows, vec![winner.clone()], "{what}: the winner's row stands");
		}
	}

	/// A `Busy` at `BEGIN` is retried even for a transaction of unguarded ops: no op had
	/// run and no snapshot was taken, so the retry cannot replay one over another
	/// writer's commit. Every `BEGIN CONCURRENT` shares Turso's stop-the-world checkpoint
	/// gate, which a TRUNCATE checkpoint holds exclusively, so a `BEGIN` during one fails
	/// `Busy`. The recording backend parks the checkpoint in its fsync of the DB file, with
	/// the gate held, for the first attempt; `may_retry` lets it finish before the retry,
	/// which commits.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_busy_begin_is_retried_even_for_unguarded_ops() {
		use crate::types::durable::turso_probe::ProbeIo;

		const FILE: &str = "segment_index.db";
		let ops = [("an upsert", IndexOp::Upsert { aspect: ASPECT.to_string(), row: IndexRow::legacy(row(5, 0, None).desc) }, vec![0, 5]), ("a delete", IndexOp::Delete { aspect: ASPECT.to_string(), id: 0 }, Vec::new())];
		for (what, op, ids) in ops {
			let dir = tempfile::TempDir::new().expect("tempdir");
			let path = dir.path().join(FILE).to_string_lossy().into_owned();
			drop(SegmentIndexStore::open_migrated(&path).await.expect("creates the index"));
			let io = ProbeIo::new().expect("probe");
			let db = turso::Builder::new_local(&path).with_io_impl(io.clone()).build().await.expect("opens the database");
			// A commit for the checkpoint to backfill, so that it fsyncs the DB file.
			IndexTxn::new(vec![insert(row(0, 1, Some(1)))]).run(&db).await.expect("commits a row");

			let hold = io.hold_next_sync(FILE);
			let conn = db.connect().expect("connects");
			let checkpoint = std::thread::spawn(move || {
				futures::executor::block_on(async move {
					let mut rows = conn.query("PRAGMA wal_checkpoint(TRUNCATE)", ()).await?;
					rows.next().await.map(drop)
				})
			});
			assert!(hold.reached(Duration::from_secs(30)), "{what}: the checkpoint reached its fsync of the DB file");
			let checkpoint = std::sync::Mutex::new(Some(checkpoint));
			let finish_the_checkpoint = || {
				hold.release();
				let unjoined = checkpoint.lock().expect("not poisoned").take();
				if let Some(checkpoint) = unjoined {
					checkpoint.join().expect("joins").expect("the checkpoint completes");
				}
			};
			let asks = std::sync::atomic::AtomicU32::new(0);
			let result = IndexTxn::new(vec![op])
				.run_while(&db, || {
					asks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
					finish_the_checkpoint();
					true
				})
				.await;
			finish_the_checkpoint();
			let mut rows = db.connect().expect("connects").query("SELECT id FROM segment_index WHERE aspect = ? ORDER BY id", [Value::Text(ASPECT.to_string())]).await.expect("reads");
			let mut kept = Vec::new();
			while let Some(row) = rows.next().await.expect("reads") {
				kept.push(row.get_value(0).expect("an id").as_integer().copied().expect("an integer id"));
			}
			drop(rows);
			drop(db);
			let applied = result.unwrap_or_else(|e| panic!("{what}: a Busy at BEGIN is retried: {e}"));
			assert_eq!((applied.changes, applied.attempts, asks.into_inner()), (vec![1], 2, 1), "{what}: the first attempt failed at BEGIN and the retry committed");
			assert_eq!(kept, ids, "{what}: the retry's op applied");
		}
	}

	/// `SeqBump` creates an aspect's allocator row (with `next_gen` at least 1, past the
	/// legacy generation 0) and only ever raises it: a bump below the recorded values
	/// changes none of them, and each aspect's row is its own. It is retry-safe, so a
	/// transaction of a seal's ops (`InsertNew` and `SeqBump`) counts as guarded.
	#[tokio::test]
	async fn seq_bump_creates_and_only_ever_raises_the_allocator_row() {
		let index = SegmentIndexStore::open_migrated(":memory:").await.expect("opens");
		let bump = |aspect: &str, next_id: u64, next_gen: u64, epoch: u64| IndexTxn::new(vec![IndexOp::SeqBump { aspect: aspect.to_string(), next_id, next_gen, epoch }]);
		let empty = index.allocator_seed(ASPECT).await.expect("reads");
		let mut seen = Vec::new();
		for (next_id, next_gen, epoch) in [(5, 0, 2), (3, 4, 1), (9, 2, 0), (9, 7, 4)] {
			let applied = index.apply(&bump(ASPECT, next_id, next_gen, epoch)).await.expect("bumps");
			assert_eq!(applied.changes, vec![1], "bump to ({next_id}, {next_gen}, {epoch})");
			let allocator_seed = index.allocator_seed(ASPECT).await.expect("reads");
			seen.push((allocator_seed.next_id, allocator_seed.next_gen, allocator_seed.epoch));
		}
		index.apply(&bump("other", 1, 0, 0)).await.expect("bumps another aspect");
		let other = index.allocator_seed("other").await.expect("reads");
		drop(index);
		assert_eq!(empty, crate::types::segment_index::AllocatorSeed::default(), "an aspect without a row has no persisted allocator");
		assert_eq!(seen, vec![(Some(5), Some(1), 2), (Some(5), Some(4), 2), (Some(9), Some(4), 2), (Some(9), Some(7), 4)], "no value moves back, and a new row's next_gen is at least 1");
		assert_eq!((other.next_id, other.next_gen, other.epoch), (Some(1), Some(1), 0), "each aspect has a row of its own");
		assert!(IndexOp::SeqBump { aspect: ASPECT.to_string(), next_id: 0, next_gen: 0, epoch: 0 }.is_guarded() && insert(row(0, 0, None)).is_guarded(), "a seal's transaction is retried on a conflict");
	}

	/// The rollup op (S11): writing an aspect's rollup row inserts it, and writing it
	/// again replaces it rather than adding a row, so a seal's fold and a swap's
	/// rebuild land in the same table the index lives in. It is retry-safe under the
	/// aspect's commit lock (see [`IndexOp::is_guarded`]).
	#[tokio::test]
	async fn put_rollup_writes_and_overwrites_the_aspect_row() {
		let index = SegmentIndexStore::open_migrated(":memory:").await.expect("opens");
		let meta = AspectMetadata { segment_count: 2, total_rows: 20, total_nulls: 3, total_bytes: 256, unsorted_segments: 1, time_range: Some((0, 190)), value_range: Some((BigDecimal::from(0), BigDecimal::from(109))) };
		let first = index.apply(&IndexTxn::new(vec![IndexOp::PutRollup { aspect: ASPECT.to_string(), meta: meta.clone() }])).await.expect("writes");
		let overwrite = index.apply(&IndexTxn::new(vec![IndexOp::PutRollup { aspect: ASPECT.to_string(), meta: meta.clone() }])).await.expect("rewrites");
		let mut rows = index.database().connect().expect("connects").query("SELECT segment_count, total_rows, total_nulls, total_bytes, unsorted_segments, min_ts, max_ts, min_value, max_value FROM aspect_metadata WHERE aspect = ?", [Value::Text(ASPECT.to_string())]).await.expect("reads");
		let row = rows.next().await.expect("reads").expect("one rollup row");
		let kept = (row.get_value(0).expect("count"), row.get_value(1).expect("rows"), row.get_value(2).expect("nulls"), row.get_value(3).expect("bytes"), row.get_value(4).expect("unsorted"), row.get_value(5).expect("min_ts"), row.get_value(6).expect("max_ts"), row.get_value(7).expect("min_value").as_text().cloned(), row.get_value(8).expect("max_value").as_text().cloned());
		assert!(rows.next().await.expect("reads").is_none(), "the overwrite did not add a row");
		drop(rows);
		drop(index);
		assert_eq!(first.changes, vec![1], "a fresh rollup write affects one row");
		assert_eq!(overwrite.changes, vec![1], "an INSERT OR REPLACE on the same key still affects one row");
		assert_eq!(kept, (Value::Integer(2), Value::Integer(20), Value::Integer(3), Value::Integer(256), Value::Integer(1), Value::Integer(0), Value::Integer(190), Some("0".to_string()), Some("109".to_string())));
		assert!(IndexOp::PutRollup { aspect: ASPECT.to_string(), meta }.is_guarded(), "a rollup write is retried under its aspect's commit lock");
	}

	/// The journal ops (design section 5.3): a pending and a retired row record what they
	/// say, a name is journaled once (a second insert is a `Conflict`), and clearing a
	/// name removes its row whatever its state and is a no-op for a name without one. All
	/// three are retry-safe, so a write-once swap's transaction is retried on a conflict.
	#[tokio::test]
	async fn journal_ops_record_retire_and_clear_frame_names() {
		let index = SegmentIndexStore::open_migrated(":memory:").await.expect("opens");
		let pending = |name: &str| IndexOp::JournalPending { aspect: ASPECT.to_string(), name: name.to_string(), created_ms: 5 };
		let retire = |name: &str| IndexOp::JournalRetire { aspect: ASPECT.to_string(), name: name.to_string(), retire_epoch: 3, created_ms: 6 };
		let clear = |name: &str| IndexOp::ClearJournal { name: name.to_string() };
		index.apply(&IndexTxn::new(vec![pending("a~g1~p0.weftseg"), retire("a-0.weftseg")])).await.expect("journals");
		let taken = index.apply(&IndexTxn::new(vec![pending("a-0.weftseg")])).await.expect_err("a name is journaled once");
		let journal = index.journal(None).await.expect("reads");
		let cleared = index.apply(&IndexTxn::new(vec![clear("a~g1~p0.weftseg"), clear("a-0.weftseg"), clear("never-journaled")])).await.expect("clears");
		let after = index.journal(Some(ASPECT)).await.expect("reads");
		drop(index);
		assert_eq!(taken.kind, TxnErrorKind::Conflict, "{taken}");
		let shown: Vec<_> = journal.iter().map(|e| (e.name.as_str(), e.aspect.as_str(), e.state, e.retire_epoch)).collect();
		assert_eq!(shown, vec![("a-0.weftseg", ASPECT, crate::types::reaper::JournalState::Retired, Some(3)), ("a~g1~p0.weftseg", ASPECT, crate::types::reaper::JournalState::Pending, None)]);
		assert_eq!(cleared.changes, vec![1, 1, 0]);
		assert_eq!(after, [] as [crate::types::reaper::JournalEntry; 0]);
		assert!([pending("x"), retire("x"), clear("x")].iter().all(IndexOp::is_guarded), "a swap of guarded ops is retried");
	}

	/// TAG-5: a series key is registered once per aspect. Registering a taken key is a
	/// `Conflict` that writes nothing, its paired allocator raise included, and the key
	/// keeps its first id; the same key in another aspect is that aspect's own. The op
	/// is retry-safe, so the seal that carries it is retried on an MVCC conflict.
	#[tokio::test]
	async fn register_series_conflicts_on_a_taken_key() {
		use crate::{SeriesId, TagSet};

		let index = SegmentIndexStore::open_migrated(":memory:").await.expect("opens");
		let key = TagSet::from_pairs([("host", "a")]).expect("valid tags").series_key().clone();
		let register = |aspect: &str, id: u64| vec![IndexOp::RegisterSeries { aspect: aspect.to_string(), series_id: SeriesId(id), series_key: key.clone() }, IndexOp::SeedSeries { aspect: aspect.to_string(), next_series_id: id + 1 }];
		let first = index.apply(&IndexTxn::new(register(ASPECT, 1))).await.expect("registers");
		let taken = index.apply(&IndexTxn::new(register(ASPECT, 7))).await.expect_err("a key is registered once per aspect");
		let other = index.apply(&IndexTxn::new(register("b", 1))).await.expect("another aspect registers the same key");
		let (id, next, catalog) = (index.series_id_for(ASPECT, &key).await.expect("reads"), index.next_series_id(ASPECT).await.expect("reads"), index.series_of(ASPECT).await.expect("reads"));
		let other_id = index.series_id_for("b", &key).await.expect("reads");
		drop(index);
		assert_eq!(first.changes, vec![1, 1]);
		assert_eq!((taken.kind, taken.op), (TxnErrorKind::Conflict, Some(0)), "{taken}");
		assert_eq!(other.changes, vec![1, 1]);
		assert_eq!(id, Some(SeriesId(1)), "the key keeps its first id");
		assert_eq!(next, 2, "the conflicting transaction's allocator raise rolled back with it");
		assert_eq!(catalog, vec![(SeriesId(1), key.clone())]);
		assert_eq!(other_id, Some(SeriesId(1)));
		assert!(register(ASPECT, 1).iter().all(IndexOp::is_guarded), "a seal that registers a series is retried on a conflict");
	}

	/// TAG-5 review: a registration re-checks the id as well as the key, so a second
	/// key registered under a taken id is a `Conflict` that writes nothing.
	#[tokio::test]
	async fn register_series_conflicts_on_a_taken_id() {
		use crate::{SeriesId, TagSet};

		let index = SegmentIndexStore::open_migrated(":memory:").await.expect("opens");
		let a = TagSet::from_pairs([("host", "a")]).expect("valid tags").series_key().clone();
		let b = TagSet::from_pairs([("host", "b")]).expect("valid tags").series_key().clone();
		let register = |key: &crate::SeriesKey| vec![IndexOp::RegisterSeries { aspect: ASPECT.to_string(), series_id: SeriesId(5), series_key: key.clone() }, IndexOp::SeedSeries { aspect: ASPECT.to_string(), next_series_id: 6 }];
		index.apply(&IndexTxn::new(register(&a))).await.expect("registers");
		let taken = index.apply(&IndexTxn::new(register(&b))).await.expect_err("an id is registered once per aspect");
		let (catalog, b_id) = (index.series_of(ASPECT).await.expect("reads"), index.series_id_for(ASPECT, &b).await.expect("reads"));
		drop(index);
		assert_eq!((taken.kind, taken.op), (TxnErrorKind::Conflict, Some(0)), "{taken}");
		assert_eq!(catalog, vec![(SeriesId(5), a)]);
		assert_eq!(b_id, None);
	}

	/// TAG-5 review: series 0 and the empty key are implicit. Registering either is
	/// refused as `Definite` before any statement runs, and nothing is written, the
	/// paired allocator raise included.
	#[tokio::test]
	async fn register_series_refuses_series_zero_and_the_empty_key() {
		use crate::{SeriesId, TagSet};

		let index = SegmentIndexStore::open_migrated(":memory:").await.expect("opens");
		let key = TagSet::from_pairs([("host", "a")]).expect("valid tags").series_key().clone();
		let empty = crate::SeriesKey::default();
		assert!(empty.is_empty());
		let register = |id: u64, key: &crate::SeriesKey| vec![IndexOp::SeedSeries { aspect: ASPECT.to_string(), next_series_id: 9 }, IndexOp::RegisterSeries { aspect: ASPECT.to_string(), series_id: SeriesId(id), series_key: key.clone() }];
		let zero = index.apply(&IndexTxn::new(register(0, &key))).await.expect_err("series 0 is never registered");
		let blank = index.apply(&IndexTxn::new(register(3, &empty))).await.expect_err("the empty key is never registered");
		let (catalog, next, key_id) = (index.series_of(ASPECT).await.expect("reads"), index.next_series_id(ASPECT).await.expect("reads"), index.series_id_for(ASPECT, &key).await.expect("reads"));
		drop(index);
		assert_eq!((zero.kind, zero.op), (TxnErrorKind::Definite, Some(1)), "{zero}");
		assert_eq!((blank.kind, blank.op), (TxnErrorKind::Definite, Some(1)), "{blank}");
		assert!(catalog.is_empty(), "{catalog:?}");
		assert_eq!(next, 1, "the paired allocator raise rolled back");
		assert_eq!(key_id, None);
	}

	/// Robustness track ROB-2: every op of every transaction runs inside the control-plane
	/// write scope, so a panic there is known to the panic hook as a write, and the scope
	/// ends with the transaction.
	#[tokio::test]
	async fn every_op_runs_inside_the_control_plane_write_scope() {
		let index = SegmentIndexStore::open_migrated(":memory:").await.expect("opens");
		let txn = IndexTxn::new(vec![insert(row(0, 1, Some(1))), IndexOp::SeqBump { aspect: ASPECT.to_string(), next_id: 1, next_gen: 1, epoch: 0 }, IndexOp::MetaSet { key: "k".into(), value: "v".into() }]);
		let seen = crate::types::exec::OBSERVED_SCOPES
			.scope(std::cell::RefCell::new(Vec::new()), async {
				index.apply(&txn).await.expect("commits");
				assert!(!crate::exec::in_control_plane_write(), "the scope ends with the transaction");
				crate::types::exec::OBSERVED_SCOPES.with(|seen| seen.borrow().clone())
			})
			.await;
		drop(index);
		assert_eq!(seen, vec![true, true, true], "each of the three ops ran inside the write scope");
	}

	/// The `store_meta` and `store_migrations` ops: `MetaSet` replaces, `RaiseFloor` only ever
	/// raises both floors and compares them as numbers (as text "10" < "9"), and
	/// `RecordMigration` keeps a migration's first record. So the last two are retry-safe
	/// and `MetaSet` is not.
	#[tokio::test]
	async fn meta_floor_and_migration_ops_record_what_they_say() {
		let index = SegmentIndexStore::open_migrated(":memory:").await.expect("opens");
		let meta = |key: &'static str| {
			let index = &index;
			async move { index.meta(key).await.expect("reads") }
		};
		index.apply(&IndexTxn::new(vec![IndexOp::MetaSet { key: "layout_version".into(), value: "2".into() }, IndexOp::MetaSet { key: "layout_version".into(), value: "3".into() }])).await.expect("sets");
		assert_eq!(meta("layout_version").await.as_deref(), Some("3"));
		let mut floors = Vec::new();
		for level in [9, 10, 3] {
			index.apply(&IndexTxn::new(vec![IndexOp::RaiseFloor { level }])).await.expect("raises");
			floors.push((meta("min_read_layout").await, meta("min_write_layout").await));
		}
		assert_eq!(floors, vec![(Some("9".into()), Some("9".into())), (Some("10".into()), Some("10".into())), (Some("10".into()), Some("10".into()))]);
		for applied_ms in [5, 7] {
			index.apply(&IndexTxn::new(vec![IndexOp::RecordMigration { id: "0002_s6_s7".into(), layout: 2, applied_ms }])).await.expect("records");
		}
		let mut rows = index.database().connect().expect("connects").query("SELECT id, layout, applied_ms FROM store_migrations", ()).await.expect("reads");
		let row = rows.next().await.expect("reads").expect("one record");
		let record = (row.get_value(0).expect("id"), row.get_value(1).expect("layout"), row.get_value(2).expect("applied_ms"));
		assert!(rows.next().await.expect("reads").is_none(), "one record per migration");
		drop(rows);
		drop(index);
		assert_eq!(record, (Value::Text("0002_s6_s7".into()), Value::Integer(2), Value::Integer(5)), "the first record stays");
		assert!(IndexOp::RaiseFloor { level: 2 }.is_guarded() && IndexOp::RecordMigration { id: "0002_s6_s7".into(), layout: 2, applied_ms: 0 }.is_guarded(), "a raise and a first record are retry-safe");
		assert!(!IndexOp::MetaSet { key: "layout_version".into(), value: "2".into() }.is_guarded(), "a replacing set is not: a retry would overwrite a commit made in between");
	}

	/// Every column of every op round-trips: the write-once columns of a row written with
	/// them, and the legacy shape (generation 0, nothing bound) of an upsert.
	#[tokio::test]
	async fn rows_round_trip_their_write_once_columns() {
		let index = SegmentIndexStore::open_migrated(":memory:").await.expect("opens");
		let fresh = IndexRow { series_id: 42, ..row(0, 7, Some(u32::MAX)) };
		let legacy = IndexRow::legacy(row(1, 0, None).desc);
		let applied = index.apply(&IndexTxn::new(vec![insert(fresh.clone()), IndexOp::Upsert { aspect: ASPECT.to_string(), row: legacy.clone() }])).await.expect("commits");
		let rows = rows_of(&index, ASPECT).await;
		let pruned = index.prune_rows_by_time(ASPECT, 0, 30).await.expect("prunes");
		drop(index);
		assert_eq!(applied.changes, vec![1, 1]);
		assert_eq!(rows, vec![fresh.clone(), legacy.clone()]);
		assert_eq!((legacy.gen, legacy.prec, legacy.frame_crc, legacy.commit_epoch, legacy.series_id), (0, None, None, None, 0));
		assert_eq!(pruned, vec![fresh], "a time prune returns whole rows too");
	}

	/// A precondition that no longer holds aborts the transaction with `Conflict`, and
	/// nothing it did before that op stays: not the insert ahead of it, not a change to
	/// the guarded row.
	#[tokio::test]
	async fn a_precondition_mismatch_rolls_back_every_op() {
		let index = SegmentIndexStore::open_migrated(":memory:").await.expect("opens");
		let [c, d] = base_rows();
		index.apply(&IndexTxn::new(vec![insert(c.clone()), insert(d.clone())])).await.expect("commits the base rows");
		let a = row(0, 1, Some(1));
		let stale = [("a CRC that changed", replace(RowVersion { frame_crc: Some(0xBAD), ..c.version() }, row(2, 2, None))), ("a generation that changed", replace(RowVersion { gen: 2, ..c.version() }, row(2, 2, None))), ("a CRC where the row has none", delete(RowVersion { frame_crc: Some(0), ..d.version() })), ("no CRC where the row has one", delete(RowVersion { frame_crc: None, ..c.version() })), ("a row that does not exist", delete(row(9, 1, None).version())), ("a key that is taken", insert(row(3, 5, None)))];
		for (what, op) in stale {
			let err = index.apply(&IndexTxn::new(vec![insert(a.clone()), op])).await.expect_err(what);
			assert_eq!((err.kind, err.op), (TxnErrorKind::Conflict, Some(1)), "{what}: {err}");
			assert_eq!(rows_of(&index, ASPECT).await, vec![c.clone(), d.clone()], "{what}: the insert ahead of the failed precondition rolled back and the base rows are untouched");
		}
		// With the versions the rows really have, the same ops commit.
		let applied = index.apply(&IndexTxn::new(vec![insert(a.clone()), replace(c.version(), row(2, 2, None)), delete(d.version())])).await.expect("commits");
		let rows = rows_of(&index, ASPECT).await;
		drop(index);
		assert_eq!(applied.changes, vec![1, 1, 1]);
		assert_eq!(rows, vec![a, row(2, 2, None)]);
	}

	/// A delete of many rows at once is guarded as its rows one at a time would be: one row
	/// that is not at the version read, or not there, fails it `Conflict` and leaves every
	/// row, in any chunk; at their versions, it deletes them all, past a chunk's worth too.
	#[tokio::test]
	async fn a_delete_of_many_rows_is_every_row_or_none() {
		let index = SegmentIndexStore::open_migrated(":memory:").await.expect("opens");
		let rows: Vec<IndexRow> = (0..DELETE_CHUNK as u64 + 10).map(|id| row(id, 1, (id % 2 == 0).then(|| u32::try_from(id).expect("small id")))).collect();
		index.apply(&IndexTxn::new(rows.iter().cloned().map(insert).collect())).await.expect("commits the rows");
		let every = |versions: Vec<RowVersion>| IndexOp::DeleteEveryExpected { aspect: ASPECT.to_string(), expected: versions };
		let versions: Vec<RowVersion> = rows.iter().map(IndexRow::version).collect();
		let with = |at: usize, version: RowVersion| {
			let mut versions = versions.clone();
			versions[at] = version;
			versions
		};
		let stale = [("a generation that changed", with(3, RowVersion { gen: 2, ..versions[3] })), ("a CRC where the row has none", with(1, RowVersion { frame_crc: Some(0), ..versions[1] })), ("no CRC where the row has one", with(DELETE_CHUNK + 2, RowVersion { frame_crc: None, ..versions[DELETE_CHUNK + 2] })), ("a row that does not exist", with(DELETE_CHUNK + 5, row(9_999, 1, None).version()))];
		for (what, expected) in stale {
			let err = index.apply(&IndexTxn::new(vec![every(expected)])).await.expect_err(what);
			assert_eq!((err.kind, err.op), (TxnErrorKind::Conflict, Some(0)), "{what}: {err}");
			assert_eq!(rows_of(&index, ASPECT).await, rows, "{what}: every row is still there");
		}
		let applied = index.apply(&IndexTxn::new(vec![every(versions)])).await.expect("commits");
		let left = rows_of(&index, ASPECT).await;
		drop(index);
		assert_eq!(applied.changes, vec![rows.len() as u64]);
		assert!(left.is_empty(), "every row is deleted: {left:?}");
		assert!(every(Vec::new()).is_guarded(), "its rows are checked, so a retry is safe");
	}

	/// Set only in the child process [`run_txn_child`] starts: the index database to open.
	const TXN_CHILD_INDEX: &str = "WEFT_TEST_TXN_CHILD_INDEX";

	/// The body the re-executed child of
	/// `an_index_txn_is_all_or_nothing_across_a_fault_between_its_ops` runs: commit
	/// [`the_txn_under_test`] against the index it is given, stopping after its second op
	/// at `S-rows-inserted`, where the parent's `WEFT_FAULT` aborts the process or
	/// injects an error. In a normal test run the variable is unset and this does
	/// nothing.
	#[tokio::test]
	async fn txn_child() {
		let Some(path) = std::env::var_os(TXN_CHILD_INDEX) else { return };
		crate::types::durable::fault::suppress_core_dump();
		let path = path.to_string_lossy().into_owned();
		let index = SegmentIndexStore::open_migrated(&path).await.expect("opens");
		let txn = the_txn_under_test().with_points(TxnPoints { after_op: Some((1, FaultPoint::SRowsInserted)), ..TxnPoints::NONE });
		// Returns only when the point is armed with `err` rather than `abort`.
		let err = index.apply(&txn).await.expect_err("the transaction stops at the armed fault");
		assert_eq!((err.kind, err.op), (TxnErrorKind::Definite, Some(1)), "{err}");
		assert!(err.message.contains("injected fault at S-rows-inserted"), "{err}");
		// The error is what a crash at this point looks like to the next open: drop the
		// store and reopen it.
		drop(index);
		let index = SegmentIndexStore::open_migrated(&path).await.expect("reopens");
		assert_eq!(rows_of(&index, ASPECT).await, base_rows().to_vec(), "the reopened index holds none of the transaction's ops");
	}

	/// Run [`txn_child`] against the index at `path` in a fresh process with
	/// `WEFT_FAULT=<spec>`. A child, because fault points are process-global: arming
	/// `S-rows-inserted` here would fail the fault module's own tests running alongside,
	/// and an abort must not take the test runner with it.
	async fn run_txn_child(path: &std::path::Path, spec: &str) -> std::process::Output {
		let exe = std::env::current_exe().expect("finds the test binary");
		tokio::process::Command::new(exe).args(["types::index_txn::tests::txn_child", "--exact", "--nocapture", "--test-threads=1"]).env(TXN_CHILD_INDEX, path).env(fault::FAULT_ENV, spec).output().await.expect("runs the child")
	}

	/// An [`IndexTxn`] commits all of its ops or none of them: a fault between two of its
	/// ops, as an error (after which the store is dropped and reopened) or as a process
	/// abort, leaves the index exactly as it was before the transaction began. The same
	/// transaction without the fault then applies all four ops.
	#[tokio::test]
	async fn an_index_txn_is_all_or_nothing_across_a_fault_between_its_ops() {
		for spec in ["S-rows-inserted:err", "S-rows-inserted:abort"] {
			let dir = tempfile::TempDir::new().expect("tempdir");
			let path = dir.path().join("segment_index.db");
			let index = SegmentIndexStore::open_migrated(&path.to_string_lossy()).await.expect("opens");
			index.apply(&IndexTxn::new(base_rows().into_iter().map(insert).collect())).await.expect("commits the base rows");
			drop(index);

			let out = run_txn_child(&path, spec).await;
			let stderr = String::from_utf8_lossy(&out.stderr);
			if spec.ends_with(":abort") {
				assert!(!out.status.success(), "{spec}: the child aborted: {out:?}");
				#[cfg(unix)]
				{
					use std::os::unix::process::ExitStatusExt;
					assert_eq!(out.status.signal(), Some(6), "{spec}: killed by SIGABRT: {out:?}");
				}
				assert!(stderr.contains("aborting at fault point S-rows-inserted"), "{spec}: {stderr}");
			} else {
				assert!(out.status.success(), "{spec}: the child saw the injected error and a clean reopen: {out:?}");
				assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"), "{spec}: the child really ran the transaction: {out:?}");
			}

			let index = SegmentIndexStore::open_migrated(&path.to_string_lossy()).await.expect("reopens");
			assert_eq!(rows_of(&index, ASPECT).await, base_rows().to_vec(), "{spec}: none of the transaction's ops survived the crash");
			let applied = index.apply(&the_txn_under_test()).await.expect("the same transaction commits without the fault");
			let rows = rows_of(&index, ASPECT).await;
			drop(index);
			assert_eq!(applied.changes, vec![1, 1, 1, 1], "{spec}");
			assert_eq!(rows, vec![row(0, 1, Some(1)), row(1, 1, Some(2)), row(2, 2, Some(0xC0FF_EE01))], "{spec}: all four ops applied together");
		}
	}
}
