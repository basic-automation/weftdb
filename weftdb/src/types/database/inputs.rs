use std::{future::Future, str::FromStr, time::SystemTime};

use anyhow::Result;

use crate::{
	cache::Connection, database::traits::{AspectStructure, Inputs}, error::is_transient_mvcc_error, types::{
		database::{
			helpers::safe_usize_to_f64, legacy_metadata_write, traits::{config::Config, connection::Connection as ConnectionTrait, DatabaseStructure, Outputs}
		}, durable::{fault, FaultPoint}, TxId
	}, Aspect, AspectId, Batch, BatchId, Correlation, CorrelationID, Database, DatasetId, DictionaryConstraints, DictionaryId, DictionaryMetadata, Error, Event, EventID, InputMeasurement, Measurement, Pattern, PatternID, UnbatchedEntry
};

/// How often a write to the unbatched queue is attempted when it loses an MVCC
/// write-write conflict over the same entries (crash-consistency design, S18): ingest's
/// enqueues and a consumer's dequeue upsert and delete the same `(aspect_id,
/// data_timestamp)` rows, and two ingests into one aspect can queue the same timestamps.
/// With the backoff of [`queue_write_backoff`] the attempts span about three seconds.
///
/// That is many times a dequeue transaction (at most [`DEQUEUE_CHUNK`] entries) and the
/// second enqueue after a chunk's commit (one chunk's timestamps), which are what an
/// ingest and a consumer normally meet. It is not a bound on the write-ahead enqueue: that
/// upserts every timestamp of a `batch_capture_measurements` call in one transaction, so
/// a dequeue that meets it (only when the call re-imports timestamps that are still
/// queued and that the consumer read) waits for the whole of it and can run out of
/// attempts, failing the consumer run; the other way round the whole upsert is retried
/// and can fail the call before any row is stored. Both are recoverable: the entries
/// stay queued, and the batch dedupe makes the consumer's re-run safe.
const QUEUE_WRITE_ATTEMPTS: u32 = 10;

/// The most queue entries one dequeue transaction removes. A consumer dequeues in several
/// short transactions rather than one per run, so an ingest whose enqueue conflicts with
/// it waits for one of them, never for the whole dequeue, and a conflict retries one of
/// them. Each transaction is a synced commit, so this also sets the dequeue's commit count:
/// one per this many entries (a run used to dequeue in a single commit).
const DEQUEUE_CHUNK: usize = 5_000;

/// The most batches one transaction of `batch_insert_unprocessed_batches` queues. Each
/// transaction is a synced commit, so this sets that call's commit count (it used to be one
/// per batch), while keeping a transaction short enough that a consumer moving batches to
/// the processed table waits for one chunk, not the whole insert.
const QUEUE_BATCH_CHUNK: usize = 500;

/// The environment variable that sets, in whole seconds, how long the processed batches DB
/// remembers a batch pattern extraction consumed (its `extracted_batches` row), and so
/// how long the queue's duplicate check recognises that batch (crash-consistency design,
/// S18). Unset, zero or not a number: [`DEFAULT_EXTRACTED_BATCH_RETENTION_SECS`].
const EXTRACTED_BATCH_RETENTION_ENV: &str = "WEFT_EXTRACTED_BATCH_RETENTION_SECS";

/// The default retention of the extracted-batch record: 48 hours.
///
/// The record is only consulted when the consumer rebuilds a window whose batch was
/// already extracted, which happens on the first consumer run after an ingest that
/// overlapped a pipeline run queues its committed rows again, or on the re-run after a
/// consumer crash. So it has to outlive one interval between pipeline runs, plus the
/// ingest; 48 hours covers a daily schedule with a day to spare. Extraction consumes
/// about one batch per resolution step, so the record holds about one row per step of the
/// retention (2,880 rows for a minute-resolution aspect, 172,800 for a second-resolution
/// one); before it was bounded it kept a row for every step ever extracted.
const DEFAULT_EXTRACTED_BATCH_RETENTION_SECS: i64 = 48 * 60 * 60;

/// The extracted-batch retention in milliseconds, from [`EXTRACTED_BATCH_RETENTION_ENV`],
/// read once per process.
fn extracted_batch_retention_millis() -> i64 {
	static RETENTION: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
	*RETENTION.get_or_init(|| {
		let raw = std::env::var(EXTRACTED_BATCH_RETENTION_ENV).ok();
		let secs = parse_extracted_batch_retention(raw.as_deref());
		if raw.is_some_and(|raw| raw.trim().parse::<i64>().ok() != Some(secs)) {
			tracing::warn!("{EXTRACTED_BATCH_RETENTION_ENV} is not a positive number of seconds; keeping extracted batches for the default {DEFAULT_EXTRACTED_BATCH_RETENTION_SECS} s");
		}
		secs.saturating_mul(1000)
	})
}

/// The retention, in seconds, that a raw [`EXTRACTED_BATCH_RETENTION_ENV`] value sets: a
/// positive whole number, else the default.
fn parse_extracted_batch_retention(raw: Option<&str>) -> i64 {
	raw.and_then(|raw| raw.trim().parse::<i64>().ok()).filter(|&secs| secs > 0).unwrap_or(DEFAULT_EXTRACTED_BATCH_RETENTION_SECS)
}

/// The wait before the retry that follows attempt `attempt` (from 1) of a queue write:
/// doubling from 20 ms up to 500 ms, plus up to half again of jitter, so that two writers
/// that conflicted do not retry in step.
fn queue_write_backoff(attempt: u32) -> std::time::Duration {
	let base = std::cmp::min(10u64 << attempt.min(6), 500);
	std::time::Duration::from_millis(base + fastrand::u64(0..=base / 2))
}

/// Whether `e` is an MVCC conflict that retrying the whole transaction can resolve: a
/// write-write conflict with another open transaction (Turso 0.8 reports it only as a
/// generic error, by its message), a stale snapshot or aborted commit dependency
/// (`BusySnapshot`), or a busy database.
fn is_mvcc_conflict(e: &turso::Error) -> bool {
	match e {
		turso::Error::Busy(_) | turso::Error::BusySnapshot(_) => true,
		turso::Error::Error(message) => message.contains("Write-write conflict"),
		_ => false,
	}
}

/// The error of a failed queue write: an [`Error::TransientMvccError`] when `e` is a
/// conflict that a retry can resolve (see [`is_mvcc_conflict`]), so that the retry loops
/// recognise it, and a plain error otherwise.
fn queue_write_error(context: &str, e: &turso::Error) -> anyhow::Error {
	if is_mvcc_conflict(e) {
		Error::TransientMvccError(format!("{context}: {e}")).into()
	} else {
		anyhow::anyhow!("{context}: {e}")
	}
}

/// `COMMIT` a queue write; on failure roll back and return the error classified as by
/// [`queue_write_error`]. (`commit_concurrent` returns the error as text, so a conflict
/// at the commit could not be told apart from any other failure.)
async fn commit_queue_write(conn: &Connection, context: &str) -> Result<()> {
	if let Err(e) = conn.as_ref().execute("COMMIT", turso::params![]).await {
		let _ = conn.as_ref().execute("ROLLBACK", turso::params![]).await;
		return Err(queue_write_error(&format!("{context}: the commit failed and was rolled back"), &e));
	}
	Ok(())
}

/// Run `write`, a whole queue-write transaction, again while it fails with a transient
/// MVCC conflict, up to [`QUEUE_WRITE_ATTEMPTS`] times in all, and return its last result.
/// Each attempt is a fresh transaction on a fresh snapshot, and a failed one wrote
/// nothing.
async fn retry_queue_write<F, Fut>(what: &str, mut write: F) -> Result<()>
where
	F: FnMut() -> Fut + Send,
	Fut: std::future::Future<Output = Result<()>> + Send,
{
	let mut attempt = 1;
	loop {
		match write().await {
			Err(e) if attempt < QUEUE_WRITE_ATTEMPTS && is_transient_mvcc_error(&e) => {
				tracing::debug!("{what} lost an MVCC conflict (attempt {attempt} of {QUEUE_WRITE_ATTEMPTS}), retrying: {e}");
				tokio::time::sleep(queue_write_backoff(attempt)).await;
				attempt += 1;
			}
			done => return done,
		}
	}
}

/// The timestamp bounds of a batch of input measurements: `(oldest, newest)`.
///
/// A batch with no rows has no bounds, and that is answered as an error naming the count it
/// was given rather than an `unwrap()` on `min()`: the emptiness guard at the call site is a
/// precondition this function cannot see, and a panic inside a queue consumer would abort the
/// process (ROB-2, ROB-5).
fn batch_bounds(measurements: &[InputMeasurement]) -> Result<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)> {
	let (first, rest) = measurements.split_first().ok_or_else(|| anyhow::anyhow!("a batch of {} measurements has no timestamp bounds", measurements.len()))?;
	let (mut oldest, mut newest) = (first.timestamp(), first.timestamp());
	for m in rest {
		let t = m.timestamp();
		if t < oldest {
			oldest = t;
		}
		if t > newest {
			newest = t;
		}
	}
	Ok((oldest, newest))
}

#[async_trait::async_trait]
impl Inputs for Database {
	//
	// Unbatched Measurements Queue
	//

	/// Enqueue a measurement timestamp as unbatched (to be included in future batch creation)
	async fn enqueue_unbatched_measurement(&self, aspect_id: &AspectId, data_timestamp: chrono::DateTime<chrono::Utc>) -> Result<()> {
		self.enqueue_unbatched_measurements(aspect_id, &[data_timestamp]).await
	}

	/// Enqueue multiple measurement timestamps as unbatched (bulk upsert, one entry per timestamp)
	///
	/// A timestamp that is already queued keeps its one entry, but its `queued_at` moves
	/// strictly forward (to the later of now and one past its old value). The
	/// queue consumer dequeues an entry only while it has the `queued_at` it was read with
	/// ([`dequeue_unbatched_entries`](Inputs::dequeue_unbatched_entries)), so an enqueue
	/// that lands after the consumer's read, such as ingest's second enqueue once its rows
	/// are committed, keeps the timestamp queued for the next run (crash-consistency
	/// design, S18). This used to be `INSERT OR IGNORE`, which left the old `queued_at`.
	///
	/// One attempt: an MVCC write-write conflict with another write to the same entries
	/// (a concurrent enqueue of the same timestamps, or a consumer's dequeue) is returned as
	/// an [`Error::TransientMvccError`], after which nothing was written and a retry can
	/// succeed; ingest retries it.
	async fn enqueue_unbatched_measurements(&self, aspect_id: &AspectId, data_timestamps: &[chrono::DateTime<chrono::Utc>]) -> Result<()> {
		// A caller queuing by hand uses the queue, so ingest queues for the aspect too.
		legacy_metadata_write(async move {
			if data_timestamps.is_empty() {
				return Ok(());
			}

			let metadata_db_path = self.metadata_path();
			let conn = Self::begin_concurrent(self.metadata(), metadata_db_path, Some(self.cache.clone())).await?;

			// Process in chunks to avoid SQLite variable limits
			let chunk_size = 500;
			let aspect_id_str = aspect_id.as_uuid().to_string();
			let queued_at = i64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock before epoch").as_millis()).unwrap_or(i64::MAX);

			for chunk in data_timestamps.chunks(chunk_size) {
				let placeholder = "(?, ?, ?)";
				let placeholders: Vec<&str> = (0..chunk.len()).map(|_| placeholder).collect();
				// One entry per (aspect_id, data_timestamp), the table's UNIQUE key; a repeat moves
				// the entry's queued_at strictly forward (see above).
				let bulk_sql = format!("INSERT INTO unbatched_measurements (aspect_id, data_timestamp, queued_at) VALUES {} ON CONFLICT(aspect_id, data_timestamp) DO UPDATE SET queued_at = MAX(excluded.queued_at, unbatched_measurements.queued_at + 1)", placeholders.join(", "));

				let mut params: Vec<String> = Vec::with_capacity(chunk.len() * 3);
				for ts in chunk {
					params.push(aspect_id_str.clone());
					params.push(ts.timestamp_millis().to_string());
					params.push(queued_at.to_string());
				}

				if let Err(e) = conn.as_ref().execute(&bulk_sql, turso::params_from_iter(params)).await {
					// The conflict, not a failed rollback of the transaction it ended, is the error.
					let _ = Self::rollback_concurrent(&conn).await;
					return Err(queue_write_error("Failed to enqueue unbatched measurements", &e));
				}
			}

			commit_queue_write(&conn, "Failed to enqueue unbatched measurements").await
		})
		.await
	}

	/// Dequeue unbatched measurements after they have been included in batches
	async fn dequeue_unbatched_measurements(&self, aspect_id: &AspectId, data_timestamps: &[chrono::DateTime<chrono::Utc>]) -> Result<()> {
		legacy_metadata_write(async move {
			if data_timestamps.is_empty() {
				return Ok(());
			}

			let metadata_db_path = self.metadata_path();
			let conn = Self::begin_concurrent(self.metadata(), metadata_db_path, Some(self.cache.clone())).await?;

			// Process in chunks to avoid SQLite variable limits
			let chunk_size = 500;
			let aspect_id_str = aspect_id.as_uuid().to_string();

			for chunk in data_timestamps.chunks(chunk_size) {
				let placeholders: Vec<&str> = (0..chunk.len()).map(|_| "?").collect();
				let delete_sql = format!("DELETE FROM unbatched_measurements WHERE aspect_id = ? AND data_timestamp IN ({})", placeholders.join(", "));

				let mut params: Vec<String> = Vec::with_capacity(chunk.len() + 1);
				params.push(aspect_id_str.clone());
				for ts in chunk {
					params.push(ts.timestamp_millis().to_string());
				}

				let res = conn.as_ref().execute(&delete_sql, turso::params_from_iter(params)).await;
				if let Err(e) = res {
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to dequeue unbatched measurements: {e}"));
				}
			}

			Self::commit_concurrent(&conn).await?;
			Ok(())
		})
		.await
	}

	/// Dequeue the queue entries a consumer read, each only while it still has the
	/// `queued_at` it was read with.
	///
	/// The entries are removed in transactions of at most 5,000 (`DEQUEUE_CHUNK`), so that an
	/// ingest queuing one of the same timestamps meanwhile waits for one short transaction,
	/// not for the whole dequeue. A transaction that loses an MVCC conflict to such an
	/// enqueue is retried: it re-reads the entries, so one queued again in the meantime no
	/// longer matches and stays queued. Each transaction runs one `DELETE` per entry,
	/// prepared once: Turso seeks the `(aspect_id, data_timestamp)` key for an equality,
	/// but not for an `IN` list, which it answers by scanning the aspect's entries.
	///
	/// On an error the transactions before the failed one stay committed; the entries left
	/// queued are batched again by the next run, whose duplicate check skips the batches
	/// already stored.
	async fn dequeue_unbatched_entries(&self, aspect_id: &AspectId, entries: &[UnbatchedEntry]) -> Result<()> {
		for chunk in entries.chunks(DEQUEUE_CHUNK) {
			retry_queue_write("Dequeuing unbatched measurements", || self.dequeue_entry_chunk(aspect_id, chunk)).await?;
		}
		Ok(())
	}

	/// Clear all unbatched measurements for an aspect
	async fn clear_unbatched_measurements(&self, aspect_id: &AspectId) -> Result<()> {
		legacy_metadata_write(async move {
			let metadata_db_path = self.metadata_path();
			let conn = Self::begin_concurrent(self.metadata(), metadata_db_path, Some(self.cache.clone())).await?;

			let delete_sql = "DELETE FROM unbatched_measurements WHERE aspect_id = ?";
			let res = conn.as_ref().execute(delete_sql, turso::params![aspect_id.as_uuid().to_string()]).await;
			match res {
				Ok(_) => tracing::debug!("Cleared all unbatched measurements for aspect {aspect_id}"),
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to clear unbatched measurements: {e}"));
				}
			}

			Self::commit_concurrent(&conn).await?;
			Ok(())
		})
		.await
	}

	/// Capture a new measurement for a given aspect
	/// For **rows mode**: a timestamp already stored is stored again, so a range read
	/// returns both rows. Nothing is averaged and no error is raised (#232's audit).
	/// For **seal-backed aspects**: at a shared timestamp only the newest call's rows
	/// survive (rows inside one call are all kept). This is a behaviour change from rows
	/// mode (#802, SEAL-DUP).
	/// Uses Turso's concurrent writes feature for better performance and conflict resolution.
	/// Also enqueues the measurement timestamp for incremental batch processing, in rows mode only.
	///
	/// # Errors
	/// - if aspect not found
	/// - if unable to insert measurement into database
	async fn capture_measurement(&self, aspect_id: &AspectId, dataset_id: &DatasetId, input_measurement: &InputMeasurement) -> Result<TxId> {
		Box::pin(legacy_metadata_write(async move {
			// Seal-backed aspects (slice D-S19): a one-row ingest through the
			// seal store, followed by the store's O(1) fragmentation gate. The
			// per-timestamp queue is never touched (slice D-S20): the ingest
			// commit records the aspect's change-log row in its own index
			// transaction, which is what the batch consumer reads.
			if self.is_seal_backed(aspect_id).await? {
				let measurement = Measurement::from_input_measurement(dataset_id, input_measurement);
				let data_timestamp = measurement.timestamp();
				let rows = vec![(data_timestamp.timestamp_millis(), measurement.value().clone())];
				let store = self.seal_store().await?;
				let tx_ids = crate::legacy_seal::ingest_batch(&store, aspect_id, dataset_id, &rows).await?;
				self.forget_cached_earliest_measurement(aspect_id).await;
				// The fragmentation gate moved into the bulk path (ingest_batch now calls it internally).
				drop(store);
				return Ok(tx_ids.into_iter().next().unwrap_or_default());
			}
			let db = self.get_measurement_db(aspect_id).await?;
			let db_path = self.get_measurement_db_path(aspect_id).await?;
			let tx_id = TxId::new();

			let measurement = Measurement::from_input_measurement(dataset_id, input_measurement);
			let data_timestamp = measurement.timestamp();

			// Write-ahead enqueue (crash-consistency design, S18): queue the timestamp before the
			// row is inserted. Enqueuing only after the insert left a committed but unqueued
			// row, which the incremental build could miss, whenever the call failed or crashed
			// in between. A consumer can now read the timestamp before its row exists, so it is
			// queued again after the commit (below). A timestamp whose row never lands is
			// handled by the consumer like any other (see the trait docs).
			self.enqueue_retrying(aspect_id, &[data_timestamp]).await?;
			fault::hit(FaultPoint::LEnqueued).await?;

			// Simple INSERT - no unique constraints with MVCC, duplicates handled at app level
			let insert_sql = r"
			INSERT INTO measurements (id, dataset_id, timestamp, value) 
			VALUES (?, ?, ?, ?)
		";

			// Execute with BEGIN CONCURRENT and retry on lock/conflict
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			let res = conn.as_ref().execute(insert_sql, turso::params![tx_id.as_uuid().to_string(), dataset_id.as_uuid().to_string(), measurement.timestamp().timestamp_millis(), measurement.value().to_string()]).await;
			match res {
				Ok(_) => tracing::debug!("Successfully inserted measurement for dataset {dataset_id}"),
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("SQL execution failure 1: `{e}`"));
				}
			}

			Self::commit_concurrent(&conn).await?;
			self.forget_cached_earliest_measurement(aspect_id).await;

			// The row is stored. Every step from here on is best-effort: an error must not fail a
			// call whose row is committed, since the client would retry it into a duplicate
			// (crash-consistency design, legacy-committed-before-ack).
			self.requeue_committed(aspect_id, &[data_timestamp]).await;

			// Checkpoint WAL to ensure measurement is persisted
			if let Err(e) = Self::checkpoint_wal_passive(&db).await {
				tracing::debug!("Failed to checkpoint after capturing a measurement; it is committed: {e}");
			}
			drop(db);

			// Check if this measurement falls in a previously compressed range and mark dirty if so
			if let Err(e) = self.mark_dirty_region_if_needed(aspect_id, data_timestamp).await {
				tracing::debug!("Failed to check dirty region for measurement: {e}");
			}

			// The transaction log is an audit trail; the measurement row's own id stands in when
			// it cannot be written.
			if !measurement_audit_enabled() {
				return Ok(tx_id);
			}
			match self.record_transaction(&format!("Captured measurement at {} with value {} for dataset {}", measurement.timestamp(), measurement.value(), dataset_id)).await {
				Ok(logged) => Ok(logged),
				Err(e) => {
					tracing::warn!("Failed to record the transaction for a measurement of aspect {aspect_id}; the measurement is stored: {e}");
					Ok(tx_id)
				}
			}
		}))
		.await
	}

	/// Capture one measurement with a plain `INSERT`: no read of the stored range,
	/// no averaging, and no rejection of a timestamp that already exists.
	///
	/// Rows mode cannot reject a duplicate even though the trait's older comment
	/// said an error is returned: `measurements` is created with no unique
	/// constraint at all, only a non-unique index on `timestamp`
	/// (`weftdb/src/types/aspect.rs:511-523`), so a row at a timestamp that is
	/// already stored is simply a second row. The seal behaves the same way for a
	/// different reason: it appends, and equal timestamps are resolved when the
	/// frames are read, newest winning.
	///
	/// # Seal-backed aspects (#232)
	///
	/// A seal-backed aspect writes the row through the seal store as a one-row
	/// ingest and then runs the store's O(1) fragmentation gate, exactly as
	/// [`capture_measurement`](Inputs::capture_measurement) does (slice D-S19).
	/// The routing is not an optimization: an un-routed write went to the aspect's
	/// rows-mode `measurements.db`, and every read of a seal-backed aspect
	/// dispatches to the seal store, so the caller got `Ok` for a row it could
	/// never read back. The per-timestamp queue is not touched (slice D-S20): the
	/// ingest commit records the aspect's change-log row in its own index
	/// transaction, which is what the batch consumer reads.
	///
	/// # Errors
	/// - if aspect not found
	/// - if unable to insert measurement into database
	async fn capture_new_measurement(&self, aspect_id: &AspectId, dataset_id: &DatasetId, input_measurement: &InputMeasurement) -> Result<TxId> {
		// Boxed on purpose: routing the sealed branch into this future pushed it past clippy's
		// `large_futures` ceiling, and the state it carries is the seal call chain, not this
		// function's own arguments. One heap allocation per write, against a future this size.
		Box::pin(legacy_metadata_write(async move {
			if self.is_seal_backed(aspect_id).await? {
				let measurement = Measurement::from_input_measurement(dataset_id, input_measurement);
				let rows = vec![(measurement.timestamp().timestamp_millis(), measurement.value().clone())];
				let store = self.seal_store().await?;
				let tx_ids = crate::legacy_seal::ingest_batch(&store, aspect_id, dataset_id, &rows).await?;
				self.forget_cached_earliest_measurement(aspect_id).await;
				// The fragmentation gate moved into the bulk path (ingest_batch now calls it internally).
				drop(store);
				return Ok(tx_ids.into_iter().next().unwrap_or_default());
			}
			let db = self.get_measurement_db(aspect_id).await?;
			let db_path = self.get_measurement_db_path(aspect_id).await?;
			let tx_id = TxId::new();

			let measurement = Measurement::from_input_measurement(dataset_id, input_measurement);
			let data_timestamp = measurement.timestamp();

			// Simple INSERT - no unique constraints with MVCC
			let insert_sql = r"
			INSERT INTO measurements (id, dataset_id, timestamp, value) 
			VALUES (?, ?, ?, ?)
		";

			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			let res = conn.as_ref().execute(insert_sql, turso::params![tx_id.as_uuid().to_string(), dataset_id.as_uuid().to_string(), measurement.timestamp().timestamp_millis(), measurement.value().to_string()]).await;
			match res {
				Ok(rows) => tracing::debug!("Inserted {rows} rows"),
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("SQL execution failure 2: `{e}`"));
				}
			}

			Self::commit_concurrent(&conn).await?;

			// Checkpoint WAL to ensure measurement is persisted
			Self::checkpoint_wal_passive(&db).await?;
			drop(db);

			// Enqueue measurement for incremental batch processing. The enqueue is an upsert, so
			// it writes an entry that is already queued and can lose an MVCC conflict to a
			// consumer's dequeue of it; retry that, as the write-ahead paths do (crash-consistency
			// design, S18). This path still enqueues only after the commit (see the trait docs).
			self.enqueue_retrying(aspect_id, &[data_timestamp]).await?;

			if !measurement_audit_enabled() {
				return Ok(tx_id);
			}
			self.record_transaction(&format!("Inserted new measurement at {} for dataset {}", measurement.timestamp(), dataset_id)).await
		}))
		.await
	}

	/// Batch insert measurements for better performance using Turso's concurrent writes
	/// Uses simple INSERT - app handles duplicates since MVCC doesn't support unique constraints
	///
	/// # Errors
	/// - if aspect not found
	/// - if unable to insert measurements into database
	///
	/// An empty batch is a no-op: it returns an empty list of ids without touching the
	/// database. It is not a panic, and the bounds the write needs come from `batch_bounds`,
	/// which answers a typed error for a batch with no rows instead of unwrapping an absent
	/// minimum (ROB-5).
	async fn batch_capture_measurements(&self, aspect_id: AspectId, dataset_id: DatasetId, input_measurements: Vec<InputMeasurement>) -> Result<Vec<TxId>> {
		Box::pin(legacy_metadata_write(async move {
			if input_measurements.is_empty() {
				return Ok(Vec::new());
			}

			// Seal-backed aspects (slice D-S19): the whole call is one ingest
			// transaction in the seal store under its derived key, so it is
			// all-or-nothing and a retry replays it. One call is one commit,
			// so it records exactly one change-log row (slice D-S20) and never
			// touches the per-timestamp queue.
			if self.is_seal_backed(&aspect_id).await? {
				return self.batch_capture_sealed(&aspect_id, &dataset_id, &input_measurements).await;
			}

			// Compute min/max upfront
			let (min_new, max_new) = batch_bounds(&input_measurements)?;

			// Print initial progress message for large batches
			if input_measurements.len() > 100_000 {
				tracing::info!("Loading {} measurements for aspect '{}'...", input_measurements.len(), aspect_id);
			}

			// Use smaller chunks to avoid SQLite performance issues with very large SQL statements
			// 50,000 placeholders in a single INSERT can cause parsing slowdowns
			let chunk_size = if input_measurements.len() > 100_000 { 5_000 } else { 2_500 };
			let total_measurements = input_measurements.len();
			let mut all_tx_ids = Vec::with_capacity(total_measurements);

			// Get DB connection info once upfront to avoid repeated lookups
			tracing::debug!("[batch_capture] Getting measurement DB for aspect {}", aspect_id);
			let db = self.get_measurement_db(&aspect_id).await?;
			tracing::debug!("[batch_capture] Got measurement DB, getting path...");
			let db_path = self.get_measurement_db_path(&aspect_id).await?;
			let dataset_id_str = dataset_id.as_uuid().to_string();

			// Write-ahead enqueue (crash-consistency design, S18): queue every timestamp before
			// the first chunk is inserted. The chunks commit one by one, so a failure or crash
			// mid-call leaves a committed prefix; enqueuing only after the loop left that prefix
			// unqueued, and the incremental build could miss it. A consumer can now read the
			// timestamps before their rows exist, so each chunk's are queued again after it
			// commits (below). Timestamps whose rows never land are handled by the consumer like
			// any others (see the trait docs).
			tracing::debug!("[batch_capture] Enqueuing {} unbatched measurements...", input_measurements.len());
			let all_timestamps: Vec<chrono::DateTime<chrono::Utc>> = input_measurements.iter().map(InputMeasurement::timestamp).collect();
			self.enqueue_retrying(&aspect_id, &all_timestamps).await?;
			fault::hit(FaultPoint::LEnqueued).await?;
			tracing::debug!("[batch_capture] Unbatched measurements enqueued");

			tracing::debug!("[batch_capture] Starting chunk loop ({} chunks of {})", total_measurements / chunk_size + 1, chunk_size);

			for (chunk_idx, chunk) in input_measurements.chunks(chunk_size).enumerate() {
				let start = chunk_idx * chunk_size;

				// Progress reporting for large batches (report every ~10%)
				let report_interval = std::cmp::max(1, total_measurements / chunk_size / 10);
				if total_measurements > 100_000 && chunk_idx % report_interval == 0 && chunk_idx > 0 {
					if let (Ok(processed_f64), Ok(len_f64)) = (safe_usize_to_f64(start), safe_usize_to_f64(total_measurements)) {
						let pct = (processed_f64 / len_f64) * 100.0;
						tracing::info!("  {aspect_id} - {pct:.1}%");
					} else {
						tracing::info!("  {aspect_id} - processed {start} / {total_measurements} measurements");
					}
				}

				// Log first few chunks to diagnose blocking
				if chunk_idx < 3 {
					tracing::debug!("[batch_capture] Chunk {}: starting begin_concurrent...", chunk_idx);
				}

				// Inline bulk insert to reuse db handle
				let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;

				if chunk_idx < 3 {
					tracing::debug!("[batch_capture] Chunk {}: begin_concurrent succeeded, building INSERT...", chunk_idx);
				}

				// Generate TxIds for this chunk only
				let chunk_tx_ids: Vec<TxId> = (0..chunk.len()).map(|_| TxId::new()).collect();

				// Build bulk INSERT statement with all measurements
				let (bulk_sql, params) = Self::bulk_insert_statement(chunk, &chunk_tx_ids, &dataset_id, &dataset_id_str);

				if chunk_idx < 3 {
					tracing::debug!("[batch_capture] Chunk {}: executing INSERT for {} measurements...", chunk_idx, chunk.len());
				}

				// Execute the bulk insert
				conn.as_ref().execute(&bulk_sql, turso::params_from_iter(params)).await.map_err(|e| Error::DatabaseError(format!("Failed to bulk insert measurements: {e}")))?;

				if chunk_idx < 3 {
					tracing::debug!("[batch_capture] Chunk {}: INSERT succeeded, committing...", chunk_idx);
				}

				Self::commit_concurrent(&conn).await?;
				self.forget_cached_earliest_measurement(&aspect_id).await;
				all_tx_ids.extend(chunk_tx_ids);
				fault::hit(FaultPoint::LChunk(u32::try_from(chunk_idx).unwrap_or(u32::MAX))).await?;
				let chunk_timestamps: Vec<chrono::DateTime<chrono::Utc>> = chunk.iter().map(InputMeasurement::timestamp).collect();
				self.requeue_committed(&aspect_id, &chunk_timestamps).await;

				// Periodic PASSIVE checkpoint every 100 chunks to prevent WAL from growing too large
				// PASSIVE doesn't block, unlike TRUNCATE
				if total_measurements > 100_000 && chunk_idx > 0 && chunk_idx % 100 == 0 {
					// Inline passive checkpoint
					if let Ok(chk_conn) = db.connect() {
						if let Ok(mut rows) = chk_conn.query("PRAGMA wal_checkpoint(PASSIVE)", turso::params![]).await {
							while let Ok(Some(_)) = rows.next().await {}
						}
					}
				}
			}

			// Invalidate cache
			let cache_key = format!("aspect_measurements_{}", aspect_id.as_uuid());
			self.cache.lock().await.invalidate(&cache_key).await;

			// Every row is committed and queued by now, so the steps from here on are
			// best-effort: their error must not turn a stored batch into a failed call that the
			// client retries, which in rows mode stores it twice.

			// Use PASSIVE checkpoint during imports to avoid blocking subsequent operations
			// TRUNCATE checkpoint requires exclusive access which can cause contention with MVCC
			tracing::debug!("[batch_capture] Starting final PASSIVE checkpoint...");
			match Self::checkpoint_wal_passive(&db).await {
				Ok(()) => tracing::debug!("[batch_capture] Final checkpoint complete"),
				Err(e) => tracing::debug!("[batch_capture] Final checkpoint failed; the measurements are committed: {e}"),
			}

			// Check if any measurements in this batch fall within previously compressed ranges
			// This is best-effort - errors are logged but don't fail the import
			if let Err(e) = self.mark_dirty_regions_for_batch(&aspect_id, min_new, max_new).await {
				tracing::debug!("[batch_capture] Failed to check dirty regions for batch: {e}");
			}

			// Update earliest and latest in metadata. Nothing reads these columns back (the
			// earliest and latest measurement are computed from the rows), so a failure is
			// only logged.
			tracing::debug!("[batch_capture] Updating aspect timestamps...");
			if let Err(e) = self.update_aspect_timestamps(&aspect_id, min_new, max_new).await {
				tracing::warn!("[batch_capture] Failed to update aspect timestamps for {aspect_id}; the measurements are stored: {e}");
			}
			tracing::info!("[batch_capture] Batch complete: {} measurements imported for aspect {}", total_measurements, aspect_id);
			Ok(all_tx_ids)
		}))
		.await
	}

	/// Helper: Process a chunk of measurements with bulk insert (trait method)
	async fn capture_measurement_chunk(&self, aspect_id: &AspectId, dataset_id: DatasetId, chunk: &[InputMeasurement]) -> Result<Vec<TxId>> {
		Box::pin(legacy_metadata_write(async move {
			if chunk.is_empty() {
				return Ok(Vec::new());
			}

			// Seal-backed aspects (slice D-S19, #232 follow-up: this entry point
			// was not yet routed): the whole chunk is one ingest transaction in the
			// seal store, all-or-nothing, and a retry replays it. The chunk store
			// was rows mode only, while a seal-backed aspect's reads
			// dispatch to the seal store, so an un-routed chunk wrote where no read
			// could find it.
			if self.is_seal_backed(aspect_id).await? {
				return self.batch_capture_sealed(aspect_id, &dataset_id, chunk).await;
			}

			let db = self.get_measurement_db(aspect_id).await?;
			let db_path = self.get_measurement_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);

			// Generate TxIds for this chunk only
			let chunk_tx_ids: Vec<TxId> = (0..chunk.len()).map(|_| TxId::new()).collect();

			// Build bulk INSERT statement with all measurements
			let placeholder_str = "(?, ?, ?, ?)";
			let mut placeholder_list = String::with_capacity(chunk.len() * (placeholder_str.len() + 2));
			for i in 0..chunk.len() {
				if i > 0 {
					placeholder_list.push_str(", ");
				}
				placeholder_list.push_str(placeholder_str);
			}

			let bulk_sql = format!("INSERT INTO measurements (id, dataset_id, timestamp, value) VALUES {placeholder_list}");

			// Flatten all parameters into a single vector with pre-allocated capacity
			let dataset_id_str = dataset_id.as_uuid().to_string();
			let mut params = Vec::with_capacity(chunk.len() * 4);
			for (i, input_measurement) in chunk.iter().enumerate() {
				let measurement = Measurement::from_input_measurement(&dataset_id, input_measurement);
				params.push(chunk_tx_ids[i].as_uuid().to_string());
				params.push(dataset_id_str.clone());
				params.push(measurement.timestamp().timestamp_millis().to_string());
				params.push(measurement.value().to_string());
			}

			// Execute the bulk insert with all parameters
			conn.as_ref().execute(&bulk_sql, turso::params_from_iter(params)).await.map_err(|e| Error::DatabaseError(format!("Failed to bulk insert measurements: {e}")))?;

			Self::commit_concurrent(&conn).await?;

			// Enqueue all measurement timestamps for incremental batch processing, retrying an
			// MVCC conflict over an entry that is already queued (see capture_new_measurement).
			let chunk_timestamps: Vec<chrono::DateTime<chrono::Utc>> = chunk.iter().map(InputMeasurement::timestamp).collect();
			self.enqueue_retrying(aspect_id, &chunk_timestamps).await?;

			Ok(chunk_tx_ids)
		}))
		.await
	}

	/// Insert every measurement one at a time through
	/// [`capture_new_measurement`](Inputs::capture_new_measurement), and in rows
	/// mode skip a row whose insert failed instead of failing the call, so the
	/// result can be shorter than the input.
	///
	/// Nothing here rejects duplicates. The trait's older comment said "skips
	/// duplicates", and the implementation of that sentence is this loop: it never
	/// reads the stored range, and rows mode has no unique constraint to violate,
	/// so offering a timestamp twice stores it twice (#232's audit of this entry
	/// point and of the single-capture one above).
	///
	/// # Seal-backed aspects (#232)
	///
	/// A seal-backed aspect takes the whole call as one ingest transaction in the
	/// seal store, as [`batch_capture_measurements`](Inputs::batch_capture_measurements)
	/// does: one commit and one change-log row (slice D-S20) rather than one
	/// ingest per row, all-or-nothing rather than per-row skipping, and a repeated
	/// call with the same rows replays the store's receipt instead of writing them
	/// twice. Rows at timestamps that are already stored are still accepted, and a
	/// call that fails returns no `TxId` at all.
	///
	/// An empty batch is a no-op returning an empty list, checked before the
	/// bounds `batch_capture_sealed` needs, which answer a typed error for a batch
	/// with no rows (ROB-5).
	async fn batch_capture_new_measurements(&self, aspect_id: &AspectId, dataset_id: &DatasetId, input_measurements: Vec<InputMeasurement>) -> Result<Vec<TxId>> {
		if input_measurements.is_empty() {
			return Ok(Vec::new());
		}
		if self.is_seal_backed(aspect_id).await? {
			return Box::pin(legacy_metadata_write(async move { self.batch_capture_sealed(aspect_id, dataset_id, &input_measurements).await })).await;
		}
		let mut tx_ids = Vec::new();
		for m in input_measurements {
			if let Ok(tx) = self.capture_new_measurement(aspect_id, dataset_id, &m).await {
				tx_ids.push(tx);
			}
		}
		Ok(tx_ids)
	}

	/// Insert `chunk` one row at a time into the rows-mode measurements database
	/// opened at `db`, returning the rows that committed.
	///
	/// Rows mode only, and it has to be: the caller hands over the rows-mode
	/// database handle, which is where a seal-backed aspect's rows must *not* go
	/// (slice D-S19 dispatches its reads to the seal store). Nothing calls this
	/// today; the bulk paths dispatch to the seal before any chunk loop runs.
	///
	/// # Errors
	///
	/// A row whose insert failed ends the call with an error after the rows
	/// committed before it were already committed, so the caller gets no partial
	/// list; their timestamps are queued only after the last commit.
	async fn capture_new_measurement_chunk(&self, aspect_id: &AspectId, db: &turso::Database, db_path: &str, dataset_id: &DatasetId, chunk: &[InputMeasurement], tx_ids: &[TxId]) -> Result<Vec<TxId>> {
		// Refuse when the aspect is seal-backed: this entry point takes a
		// caller-supplied rows-mode database handle and writes directly into
		// it — no seal-backed dispatch exists.
		if self.is_seal_backed(aspect_id).await? {
			return Err(crate::Error::SealBackedRejected(format!("capture_new_measurement_chunk is not supported for seal-backed aspect {aspect_id}")).into());
		}

		legacy_metadata_write(async move {
			let mut successful = Vec::new();
			let mut successful_timestamps = Vec::new();
			for (i, m) in chunk.iter().enumerate() {
				let tx_id = &tx_ids[i];
				let measurement = Measurement::from_input_measurement(dataset_id, m);
				// Simple INSERT - no unique constraints with MVCC
				let insert_sql = r"
				INSERT INTO measurements (id, dataset_id, timestamp, value) 
				VALUES (?, ?, ?, ?)
			";

				let conn = Self::begin_concurrent(db, db_path, Some(self.cache.clone())).await?;
				let res = conn.as_ref().execute(insert_sql, turso::params![tx_id.as_uuid().to_string(), dataset_id.as_uuid().to_string(), measurement.timestamp().timestamp_millis(), measurement.value().to_string()]).await;
				match res {
					Ok(rows) => {
						tracing::debug!("Inserted measurement for tx_id {tx_id}: {rows} rows affected");
						successful.push(*tx_id);
						successful_timestamps.push(m.timestamp());
					}
					Err(e) => {
						Self::rollback_after_error(&conn).await;
						return Err(anyhow::anyhow!("Failed to insert in chunk: {e}"));
					}
				}

				Self::commit_concurrent(&conn).await?;
			}

			// Enqueue all successfully inserted measurement timestamps for incremental batch
			// processing, retrying an MVCC conflict over an entry that is already queued (see
			// capture_new_measurement).
			if !successful_timestamps.is_empty() {
				self.enqueue_retrying(aspect_id, &successful_timestamps).await?;
			}

			Ok(successful)
		})
		.await
	}

	/// Insert unprocessed batch (implement missing trait method)
	///
	/// Skips the insert, and still returns `Ok`, when a batch with the same
	/// `(aspect_id, batch_hash)` is already queued, processed, or extracted
	/// (crash-consistency design, S18). The consumer rebuilds a window it already batched
	/// whenever a timestamp in it is queued again: after a consumer crash between its
	/// inserts and its dequeue, and after an ingest that ran during a consumer run queues
	/// its committed rows again (see [`UnbatchedEntry`]). With the same rows the rebuilt
	/// batch is byte-identical; without this check it was queued, processed and turned
	/// into a pattern occurrence a second time. The hash is the MD5 of the batch's
	/// measurements, which include their timestamps, so two different windows never share
	/// one, while a window rebuilt over changed rows (a gap filled since) gets a new hash
	/// and is queued. Extracted batches are known by the hashes
	/// [`remove_extracted_batches`](Inputs::remove_extracted_batches) recorded when it
	/// deleted them, for as long as it keeps them (48 hours by default; see there). Every
	/// check is a point lookup on a hash index, the queued one first
	/// (`queue_batch_unless_known` says why the order matters).
	///
	/// The index is not unique (a hash can be `NULL`, and batches stored before the dedupe
	/// may repeat), so two consumers racing on the same aspect can still both insert a
	/// batch; the consumer runs once per aspect.
	async fn insert_unprocessed_batch(&self, aspect_id: &AspectId, batch: &Batch) -> Result<TxId> {
		let tx_id = TxId::new();
		let db = self.get_unprocessed_batches_db(aspect_id).await?;
		let db_path = self.get_unprocessed_batches_db_path(aspect_id).await?;
		let processed = self.get_processed_batches_db(aspect_id).await?.connect()?;
		self.queue_batch_unless_known(aspect_id, batch, &db, &db_path, &processed).await?;
		self.mark_batching_started(aspect_id).await?;
		Ok(tx_id)
	}

	/// Batch insert unprocessed batches (implement missing trait method)
	///
	/// Applies the same dedupe as [`insert_unprocessed_batch`](Self::insert_unprocessed_batch)
	/// to every batch, which also drops repeats within `batches` (a repeat finds the first
	/// one queued). Every input batch still gets a `TxId`, inserted or skipped. A full
	/// rebuild stores through this, so it too skips the windows already extracted; a
	/// rebuild meant to extract every window again clears the processed batches first
	/// (`Pipeline::prepare_data_full_rebuild` does), which clears that record.
	async fn batch_insert_unprocessed_batches(&self, aspect_id: &AspectId, batches: Vec<Batch>) -> Result<Vec<TxId>> {
		let total = batches.len();
		let mut tx_ids = Vec::with_capacity(total);
		let report_interval = std::cmp::max(1000, total / 10); // Report every 1000 or 10% (whichever is larger)
		let mut skipped = 0usize;
		let db = self.get_unprocessed_batches_db(aspect_id).await?;
		let db_path = self.get_unprocessed_batches_db_path(aspect_id).await?;
		let processed = self.get_processed_batches_db(aspect_id).await?.connect()?;

		// One transaction per chunk, not per batch (#505): a commit cost ~11 ms, so 7.5k
		// windows spent ~85 s committing. Each batch is still checked as
		// `queue_batch_unless_known` checks one, queued first and inside the transaction
		// (which also sees the chunk's own earlier inserts), then processed, then extracted.
		let mut done = 0usize;
		for chunk in batches.chunks(QUEUE_BATCH_CHUNK) {
			skipped += chunk.len() - self.queue_batches_unless_known(aspect_id, chunk, &db, &db_path, &processed).await?;
			tx_ids.extend(chunk.iter().map(|_| TxId::new()));

			// Report progress intermittently
			let before = done;
			done += chunk.len();
			if before / report_interval != done / report_interval || done == total {
				tracing::debug!("Inserted unprocessed batches: {done}/{total}");
			}
		}
		if skipped > 0 {
			tracing::debug!("Skipped {skipped} of {total} unprocessed batches for aspect {aspect_id}: already queued, processed or extracted");
		}
		// Written after the batches commit, so a crash in between leaves the aspect looking
		// unbatched and costs one extra full rebuild (which the dedupe absorbs), never a
		// marker without its batches.
		if total > 0 {
			self.mark_batching_started(aspect_id).await?;
		}
		Ok(tx_ids)
	}

	/// Insert batch chunk (implement missing trait method - simple loop)
	async fn insert_batch_chunk(&self, conn: &mut Connection, chunk: &[Batch]) -> Result<Vec<TxId>> {
		let mut tx_ids = Vec::new();
		for b in chunk {
			let tx_id = TxId::new();
			let insert_sql = r"INSERT INTO batches (id, aspect_id, database_id, size, resolution, measurements, batch_hash, status, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)";
			let batch_metadata_size: i64 = match i64::try_from(b.metadata.size) {
				Ok(size) => size,
				Err(e) => {
					return Err(anyhow::anyhow!("Batch size conversion error: {e}"));
				}
			};

			let batch_measurements_len: i64 = match i64::try_from(b.measurements.len()) {
				Ok(len) => len,
				Err(e) => {
					return Err(anyhow::anyhow!("Batch measurements length conversion error: {e}"));
				}
			};

			let res = conn.as_ref().execute(insert_sql, turso::params![b.id().to_string(), b.metadata.aspect.as_uuid().to_string(), self.id().as_uuid().to_string(), batch_metadata_size, format!("{}", b.metadata.resolution), "{}", batch_measurements_len, "stub_hash", "unprocessed", i64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock before epoch").as_millis()).unwrap_or(i64::MAX)]).await;
			if let Err(e) = res {
				return Err(anyhow::anyhow!("Failed to insert batch chunk: {e}"));
			}
			tx_ids.push(tx_id);
		}
		Ok(tx_ids)
	}

	async fn remove_unprocessed_batch(&self, aspect_id: &AspectId, batch_id: &BatchId) -> Result<TxId> {
		legacy_metadata_write(async move {
			let db = self.get_unprocessed_batches_db(aspect_id).await?;
			let db_path = self.get_unprocessed_batches_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);

			let delete_sql = r"DELETE FROM batches WHERE id = ?";

			let res = conn.as_ref().execute(delete_sql, turso::params![batch_id.to_string()]).await;
			if let Err(e) = res {
				Self::rollback_after_error(&conn).await;
				return Err(anyhow::anyhow!("Failed to remove unprocessed batch: {e}"));
			}

			Self::commit_concurrent(&conn).await?;

			let log = format!("Removed unprocessed batch {batch_id} for aspect {aspect_id}");
			self.record_transaction(&log).await
		})
		.await
	}

	async fn clear_unprocessed_batches(&self, aspect_id: &AspectId) -> Result<TxId> {
		legacy_metadata_write(async move {
			let db = self.get_unprocessed_batches_db(aspect_id).await?;
			let db_path = self.get_unprocessed_batches_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);

			let delete_sql = r"DELETE FROM batches";

			let res = conn.as_ref().execute(delete_sql, turso::params![]).await;
			match res {
				Ok(_) => tracing::debug!("Cleared all unprocessed batches for aspect {aspect_id}"),
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to clear unprocessed batches: {e}"));
				}
			}

			Self::commit_concurrent(&conn).await?;
			// A cleared aspect starts over: its next consumer run is a first run.
			self.reset_batching_started(aspect_id).await?;
			let log = format!("Cleared all unprocessed batches for aspect {aspect_id}");
			self.record_transaction(&log).await
		})
		.await
	}

	async fn cleanup_unprocessed_batches(&self, aspect_id: &AspectId, older_than: chrono::DateTime<chrono::Utc>) -> Result<TxId> {
		legacy_metadata_write(async move {
			let db = self.get_unprocessed_batches_db(aspect_id).await?;
			let db_path = self.get_unprocessed_batches_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);

			let delete_sql = r"DELETE FROM batches WHERE created_at < ?";

			let res = conn.as_ref().execute(delete_sql, turso::params![older_than.timestamp_millis()]).await;
			match res {
				Ok(deleted) => tracing::debug!("Cleaned up {deleted} unprocessed batches older than {older_than} for aspect {aspect_id}"),
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to cleanup unprocessed batches: {e}"));
				}
			}

			Self::commit_concurrent(&conn).await?;
			let log = format!("Cleaned up unprocessed batches older than {older_than} for aspect {aspect_id}");
			self.record_transaction(&log).await
		})
		.await
	}

	/// Insert processed batch (implement missing trait method)
	async fn insert_processed_batch(&self, aspect_id: &AspectId, batch: &Batch) -> Result<TxId> {
		legacy_metadata_write(async move {
			let tx_id = TxId::new();
			let measurements_json = serde_json::to_string(&batch.measurements).map_err(|e| Error::DatabaseError(format!("Failed to serialize: {e}")))?;
			let batch_hash = Self::processed_batch_hash(batch, &measurements_json);
			let batch_id = batch.batch_id().to_string();
			let db = self.get_processed_batches_db(aspect_id).await?;
			let db_path = self.get_processed_batches_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);
			let insert_sql = r"INSERT INTO batches (id, aspect_id, database_id, size, resolution, measurements, batch_hash, status, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)";

			let batch_metadata_size: i64 = match i64::try_from(batch.metadata.size) {
				Ok(size) => size,
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Batch size conversion error: {e}"));
				}
			};

			let res = conn.as_ref().execute(insert_sql, turso::params![batch_id.clone(), aspect_id.as_uuid().to_string(), self.id().as_uuid().to_string(), batch_metadata_size, format!("{}", batch.metadata.resolution), measurements_json.clone(), batch_hash.clone(), "processed", i64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock before epoch").as_millis()).unwrap_or(i64::MAX)]).await;
			if let Err(e) = res {
				tracing::warn!("Failed to insert processed batch {batch_id}: {e}");
				Self::rollback_after_error(&conn).await;
				return Err(anyhow::anyhow!("Failed to insert processed batch: {e}"));
			}

			Self::commit_concurrent(&conn).await?;

			Ok(tx_id)
		})
		.await
	}

	/// Batch insert processed batches (implement missing trait method)
	async fn batch_insert_processed_batches(&self, aspect_id: &AspectId, batches: Vec<Batch>) -> Result<Vec<TxId>> {
		let total = batches.len();
		let mut tx_ids = Vec::with_capacity(total);
		let report_interval = std::cmp::max(1000, total / 10); // Report every 1000 or 10% (whichever is larger)

		for (i, b) in batches.into_iter().enumerate() {
			let tx = self.insert_processed_batch(aspect_id, &b).await?;
			tx_ids.push(tx);

			// Report progress intermittently
			if (i + 1) % report_interval == 0 || i + 1 == total {
				tracing::debug!("Inserted processed batches: {}/{}", i + 1, total);
			}
		}
		Ok(tx_ids)
	}

	/// remove processed batch for a given aspect
	async fn remove_processed_batch(&self, aspect_id: &AspectId, batch_id: &BatchId) -> Result<TxId> {
		legacy_metadata_write(async move {
			let db = self.get_processed_batches_db(aspect_id).await?;
			let db_path = self.get_processed_batches_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);

			let delete_sql = r"DELETE FROM batches WHERE id = ?";

			let res = conn.as_ref().execute(delete_sql, turso::params![batch_id.to_string()]).await;
			if let Err(e) = res {
				Self::rollback_after_error(&conn).await;
				return Err(anyhow::anyhow!("Failed to remove processed batch: {e}"));
			}

			Self::commit_concurrent(&conn).await?;

			let log = format!("Removed processed batch {batch_id} for aspect {aspect_id}");
			self.record_transaction(&log).await
		})
		.await
	}

	/// Bulk remove processed batches (single transaction with WHERE IN)
	async fn bulk_remove_processed_batches(&self, aspect_id: &AspectId, batch_ids: &[BatchId]) -> Result<()> {
		legacy_metadata_write(async move {
			if batch_ids.is_empty() {
				return Ok(());
			}

			let db = self.get_processed_batches_db(aspect_id).await?;
			let db_path = self.get_processed_batches_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);

			// Process in sub-chunks to avoid SQLite variable limits
			let sub_chunk_size = 500;
			for sub_chunk in batch_ids.chunks(sub_chunk_size) {
				let placeholders: Vec<&str> = (0..sub_chunk.len()).map(|_| "?").collect();
				let delete_sql = format!("DELETE FROM batches WHERE id IN ({})", placeholders.join(", "));

				let params: Vec<String> = sub_chunk.iter().map(std::string::ToString::to_string).collect();
				conn.as_ref().execute(&delete_sql, turso::params_from_iter(params)).await.map_err(|e| Error::DatabaseError(format!("Failed to bulk delete processed batches: {e}")))?;
			}

			Self::commit_concurrent(&conn).await?;
			Ok(())
		})
		.await
	}

	/// Remove processed batches that pattern extraction consumed, recording each one's
	/// `batch_hash` in `extracted_batches` in the same transaction (crash-consistency
	/// design, S18). The same transaction deletes the records older than the retention
	/// (`WEFT_EXTRACTED_BATCH_RETENTION_SECS`, 48 hours by default), which keeps the record
	/// bounded; the delete scans the record, which that bound keeps small.
	async fn remove_extracted_batches(&self, aspect_id: &AspectId, batch_ids: &[BatchId]) -> Result<()> {
		legacy_metadata_write(async move {
			if batch_ids.is_empty() {
				return Ok(());
			}

			let db = self.get_processed_batches_db(aspect_id).await?;
			let db_path = self.get_processed_batches_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);
			let extracted_at = i64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock before epoch").as_millis()).unwrap_or(i64::MAX);
			let expired_before = extracted_at.saturating_sub(extracted_batch_retention_millis());

			let removed = async {
				conn.as_ref().execute("DELETE FROM extracted_batches WHERE extracted_at < ?", turso::params![expired_before]).await?;
				// Sub-chunks keep each statement under SQLite's variable limit.
				for sub_chunk in batch_ids.chunks(500) {
					let placeholders: Vec<&str> = (0..sub_chunk.len()).map(|_| "?").collect();
					let placeholders = placeholders.join(", ");
					let ids: Vec<String> = sub_chunk.iter().map(std::string::ToString::to_string).collect();
					conn.as_ref().execute(&format!("INSERT INTO extracted_batches (batch_hash, extracted_at) SELECT batch_hash, {extracted_at} FROM batches WHERE batch_hash IS NOT NULL AND id IN ({placeholders})"), turso::params_from_iter(ids.clone())).await?;
					conn.as_ref().execute(&format!("DELETE FROM batches WHERE id IN ({placeholders})"), turso::params_from_iter(ids)).await?;
				}
				Ok::<_, turso::Error>(())
			}
			.await;
			if let Err(e) = removed {
				let _ = Self::rollback_concurrent(&conn).await;
				return Err(Error::DatabaseError(format!("Failed to remove extracted batches: {e}")).into());
			}

			Self::commit_concurrent(&conn).await
		})
		.await
	}

	/// clear all processed batches for a given aspect, and the record of the batches
	/// extraction consumed
	async fn clear_processed_batches(&self, aspect_id: &AspectId) -> Result<TxId> {
		legacy_metadata_write(async move {
			let db = self.get_processed_batches_db(aspect_id).await?;
			let db_path = self.get_processed_batches_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);

			// The extracted-batch record goes with the batches: a full rebuild clears them to
			// batch, process and extract every window again, which the duplicate check would
			// otherwise refuse for every window extracted before.
			let mut res = conn.as_ref().execute(r"DELETE FROM batches", turso::params![]).await;
			if res.is_ok() {
				res = conn.as_ref().execute(r"DELETE FROM extracted_batches", turso::params![]).await;
			}
			match res {
				Ok(_) => tracing::debug!("Cleared all processed batches for aspect {aspect_id}"),
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to clear processed batches: {e}"));
				}
			}

			Self::commit_concurrent(&conn).await?;
			let log = format!("Cleared all processed batches for aspect {aspect_id}");
			self.record_transaction(&log).await
		})
		.await
	}

	/// cleanup processed batches older than the specified timestamp for a given aspect
	async fn cleanup_processed_batches(&self, aspect_id: &AspectId, older_than: chrono::DateTime<chrono::Utc>) -> Result<TxId> {
		legacy_metadata_write(async move {
			let db = self.get_processed_batches_db(aspect_id).await?;
			let db_path = self.get_processed_batches_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);

			let delete_sql = r"DELETE FROM batches WHERE created_at < ?";

			let res = conn.as_ref().execute(delete_sql, turso::params![older_than.timestamp_millis()]).await;
			match res {
				Ok(deleted) => tracing::debug!("Cleaned up {deleted} processed batches older than {older_than} for aspect {aspect_id}"),
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to cleanup processed batches: {e}"));
				}
			}

			Self::commit_concurrent(&conn).await?;
			let log = format!("Cleaned up processed batches older than {older_than} for aspect {aspect_id}");
			self.record_transaction(&log).await
		})
		.await
	}

	/// Bulk insert processed batches using multi-row INSERT (single transaction)
	async fn bulk_insert_processed_batches(&self, aspect_id: &AspectId, batches: &[Batch]) -> Result<()> {
		legacy_metadata_write(async move {
			if batches.is_empty() {
				return Ok(());
			}

			let db = self.get_processed_batches_db(aspect_id).await?;
			let db_path = self.get_processed_batches_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);

			// Process in sub-chunks of 100 to avoid SQLite variable limits
			// SQLite has a limit of ~32,766 variables per statement
			// Each batch has 9 columns, so max ~3600 batches per INSERT
			// Using 100 for safety and to keep individual statements fast
			let sub_chunk_size = 100;
			let now = i64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock before epoch").as_millis()).unwrap_or(i64::MAX);
			let db_id_str = self.id().as_uuid().to_string();
			let aspect_id_str = aspect_id.as_uuid().to_string();

			for sub_chunk in batches.chunks(sub_chunk_size) {
				let placeholder = "(?, ?, ?, ?, ?, ?, ?, ?, ?)";
				let placeholders: Vec<&str> = (0..sub_chunk.len()).map(|_| placeholder).collect();
				let bulk_sql = format!("INSERT INTO batches (id, aspect_id, database_id, size, resolution, measurements, batch_hash, status, created_at) VALUES {}", placeholders.join(", "));

				let mut params: Vec<String> = Vec::with_capacity(sub_chunk.len() * 9);
				for batch in sub_chunk {
					let measurements_json = serde_json::to_string(&batch.measurements).map_err(|e| Error::DatabaseError(format!("Failed to serialize: {e}")))?;
					let batch_hash = Self::processed_batch_hash(batch, &measurements_json);
					let batch_metadata_size: i64 = i64::try_from(batch.metadata.size).unwrap_or(0);

					params.push(batch.batch_id().to_string());
					params.push(aspect_id_str.clone());
					params.push(db_id_str.clone());
					params.push(batch_metadata_size.to_string());
					params.push(format!("{}", batch.metadata.resolution));
					params.push(measurements_json);
					params.push(batch_hash);
					params.push("processed".to_string());
					params.push(now.to_string());
				}

				conn.as_ref().execute(&bulk_sql, turso::params_from_iter(params)).await.map_err(|e| Error::DatabaseError(format!("Failed to bulk insert processed batches: {e}")))?;
			}

			Self::commit_concurrent(&conn).await?;
			Ok(())
		})
		.await
	}

	/// Bulk remove unprocessed batches (single transaction with WHERE IN)
	async fn bulk_remove_unprocessed_batches(&self, aspect_id: &AspectId, batch_ids: &[BatchId]) -> Result<()> {
		legacy_metadata_write(async move {
			if batch_ids.is_empty() {
				return Ok(());
			}

			let db = self.get_unprocessed_batches_db(aspect_id).await?;
			let db_path = self.get_unprocessed_batches_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);

			// Process in sub-chunks to avoid SQLite variable limits
			let sub_chunk_size = 500;
			for sub_chunk in batch_ids.chunks(sub_chunk_size) {
				let placeholders: Vec<&str> = (0..sub_chunk.len()).map(|_| "?").collect();
				let delete_sql = format!("DELETE FROM batches WHERE id IN ({})", placeholders.join(", "));

				let params: Vec<String> = sub_chunk.iter().map(std::string::ToString::to_string).collect();
				conn.as_ref().execute(&delete_sql, turso::params_from_iter(params)).await.map_err(|e| Error::DatabaseError(format!("Failed to bulk delete unprocessed batches: {e}")))?;
			}

			Self::commit_concurrent(&conn).await?;
			Ok(())
		})
		.await
	}

	/// Move batches from unprocessed to processed in bulk
	/// Does bulk INSERT into processed + bulk DELETE from unprocessed
	async fn move_batches_to_processed(&self, aspect_id: &AspectId, batches: &[Batch]) -> Result<()> {
		if batches.is_empty() {
			return Ok(());
		}

		// Get batch IDs before the insert (need them for the delete)
		let batch_ids: Vec<BatchId> = batches.iter().map(|b| *b.batch_id()).collect();

		// Bulk insert into processed
		self.bulk_insert_processed_batches(aspect_id, batches).await?;

		// Bulk delete from unprocessed
		self.bulk_remove_unprocessed_batches(aspect_id, &batch_ids).await?;

		Ok(())
	}

	//
	// Patterns
	//

	/// insert pattern for a given aspect
	async fn insert_pattern(&self, aspect_id: &AspectId, pattern: &Pattern) -> Result<TxId> {
		legacy_metadata_write(async move {
			let tx_id = TxId::new();
			let db = self.get_patterns_db(aspect_id).await?;
			let db_path = self.get_patterns_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);

			// Insert into patterns table
			let insert_patterns_sql = r"INSERT INTO patterns (id, sum_value, abs_sum_value, max_value, min_value, abs_max_value, avg_value, abs_avg_value) VALUES (?, ?, ?, ?, ?, ?, ?, ?)";
			let res = conn.as_ref().execute(insert_patterns_sql, turso::params![pattern.id().to_string(), pattern.sum().to_string(), pattern.abs_sum().to_string(), pattern.max().to_string(), pattern.min().to_string(), pattern.abs_max().to_string(), pattern.avg().to_string(), pattern.abs_avg().to_string()]).await;
			match res {
				Ok(_) => (),
				Err(e) => {
					let id = pattern.id();
					tracing::warn!("Failed to insert pattern '{id}' for aspect {aspect_id}: {e}");
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to insert pattern: {e}"));
				}
			}

			// Insert occurrences
			for occurrence in pattern.occurrence_log().iter() {
				let occurrence = &occurrence;
				let database_info_json = serde_json::to_string(occurrence.database_info())?;
				let size = i64::try_from(occurrence.size()).map_err(|_| anyhow::anyhow!("Occurrence size too large for i64"))?;
				let insert_occ_sql = r"INSERT INTO pattern_occurrences (pattern_id, aspect_id, resolution, size, database_info, beginning_timestamp, end_timestamp) VALUES (?, ?, ?, ?, ?, ?, ?)";
				let res = conn.as_ref().execute(insert_occ_sql, turso::params![pattern.id().to_string(), aspect_id.to_string(), occurrence.resolution().to_string(), size, database_info_json, occurrence.beginning().timestamp_millis(), occurrence.end().timestamp_millis()]).await;
				match res {
					Ok(_) => (),
					Err(e) => {
						let id = pattern.id();
						tracing::warn!("Failed to insert occurrence for pattern '{id}': {e}");
						Self::rollback_after_error(&conn).await;
						return Err(anyhow::anyhow!("Failed to insert occurrence: {e}"));
					}
				}
			}

			// Insert relatives
			for (i, relative) in pattern.relatives().iter().enumerate() {
				let relative_index = i64::try_from(i).map_err(|_| anyhow::anyhow!("Relative index too large for i64"))?;
				let insert_rel_sql = r"INSERT INTO pattern_relatives (pattern_id, relative_index, vector_location, vector_amplitude, max_x, max_y) VALUES (?, ?, ?, ?, ?, ?)";
				let res = conn.as_ref().execute(insert_rel_sql, turso::params![pattern.id().to_string(), relative_index, relative.vector().location().to_string(), relative.vector().amplitude().to_string(), relative.max_x().to_string(), relative.max_y().to_string()]).await;

				match res {
					Ok(_) => (),
					Err(e) => {
						let id = pattern.id();
						tracing::warn!("Failed to insert relative {i} for pattern '{id}': {e}");
						Self::rollback_after_error(&conn).await;
						return Err(anyhow::anyhow!("Failed to insert relative: {e}"));
					}
				}
			}

			Self::commit_concurrent(&conn).await?;

			let log = format!("Inserted pattern '{}' for aspect {}", pattern.id(), aspect_id);
			let _ = self.record_transaction(&log).await?;

			Ok(tx_id)
		})
		.await
	}

	/// Capture multiple patterns for a given aspect
	async fn batch_insert_patterns(&self, aspect_id: &AspectId, patterns: Vec<Pattern>) -> Result<Vec<TxId>> {
		let mut tx_ids = Vec::new();
		for p in patterns {
			let tx = self.insert_pattern(aspect_id, &p).await?;
			tx_ids.push(tx);
		}
		Ok(tx_ids)
	}

	/// remove pattern for a given aspect
	async fn remove_pattern(&self, aspect_id: &AspectId, pattern: &PatternID) -> Result<TxId> {
		legacy_metadata_write(async move {
			let db = self.get_patterns_db(aspect_id).await?;
			let db_path = self.get_patterns_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);
			let delete_sql = r"DELETE FROM patterns WHERE id = ?";
			let res = conn.as_ref().execute(delete_sql, turso::params![pattern.to_string()]).await;
			match res {
				Ok(_) => tracing::debug!("Removed pattern '{pattern}' for aspect {aspect_id}"),
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to remove pattern: {e}"));
				}
			}
			Self::commit_concurrent(&conn).await?;
			let log = format!("Removed pattern '{pattern}' for aspect {aspect_id}");
			self.record_transaction(&log).await
		})
		.await
	}

	/// clear all patterns for a given aspect
	async fn clear_patterns(&self, aspect_id: &AspectId) -> Result<TxId> {
		legacy_metadata_write(async move {
			let db = self.get_patterns_db(aspect_id).await?;
			let db_path = self.get_patterns_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);
			let delete_sql = r"DELETE FROM patterns";
			let res = conn.as_ref().execute(delete_sql, turso::params![]).await;
			match res {
				Ok(_) => tracing::debug!("Cleared all patterns for aspect {aspect_id}"),
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to clear patterns: {e}"));
				}
			}
			Self::commit_concurrent(&conn).await?;
			let log = format!("Cleared all patterns for aspect {aspect_id}");
			self.record_transaction(&log).await
		})
		.await
	}

	//
	// Events
	//

	/// Store an event in the database
	///
	/// # Errors
	/// - if database not found
	/// - if unable to insert event
	async fn insert_event(&self, aspect_id: &AspectId, event: &Event) -> Result<TxId> {
		legacy_metadata_write(async move {
			let tx_id = TxId::new();
			let db = self.get_events_db(aspect_id).await?;
			let db_path = self.get_events_db_path(aspect_id).await?;

			// Serialize the event manifestations
			let manifestations_json = serde_json::to_string(event.manifestations()).map_err(|e| anyhow::anyhow!(format!("Failed to serialize event manifestations: {e}")))?;

			let event_id = event.id().to_string();
			let event_name = event.name().to_string();
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);

			let res = conn.as_ref().execute("INSERT INTO events (id, database_id, name, manifestations, created_at) VALUES (?, ?, ?, ?, ?)", turso::params![event_id.clone(), self.id().as_uuid().to_string(), event_name.clone(), manifestations_json.clone(), i64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock before epoch").as_millis()).unwrap_or(i64::MAX)]).await;
			match res {
				Ok(_) => tracing::debug!("Stored event {} in database {}", event_id, self.id()),
				Err(e) => {
					let _ = Self::rollback_concurrent(&conn).await;
					return Err(anyhow::anyhow!(format!("Failed to insert event: {e}")));
				}
			}

			Self::commit_concurrent(&conn).await?;

			let log = format!("Inserted event {event_id} for aspect {aspect_id}");
			let _ = self.record_transaction(&log).await?;

			Ok(tx_id)
		})
		.await
	}

	/// Batch insert events
	async fn batch_insert_events(&self, aspect_id: &AspectId, events: Vec<Event>) -> Result<Vec<TxId>> {
		let mut tx_ids = Vec::new();
		for e in events {
			let tx = self.insert_event(aspect_id, &e).await?;
			tx_ids.push(tx);
		}
		Ok(tx_ids)
	}

	/// Remove an event from the database
	async fn remove_event(&self, aspect_id: &AspectId, event_id: &EventID) -> Result<TxId> {
		legacy_metadata_write(async move {
			let db = self.get_events_db(aspect_id).await?;
			let db_path = self.get_events_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);
			let delete_sql = r"DELETE FROM events WHERE id = ?";
			let res = conn.as_ref().execute(delete_sql, turso::params![event_id.to_string()]).await;
			match res {
				Ok(_) => tracing::debug!("Removed event {event_id} for aspect {aspect_id}"),
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to remove event: {e}"));
				}
			}
			Self::commit_concurrent(&conn).await?;
			let log = format!("Removed event {event_id} for aspect {aspect_id}");
			let _ = self.record_transaction(&log).await?;
			Ok(TxId::new())
		})
		.await
	}

	/// Clear all events for a given aspect
	async fn clear_events(&self, aspect_id: &AspectId) -> Result<TxId> {
		legacy_metadata_write(async move {
			let db = self.get_events_db(aspect_id).await?;
			let db_path = self.get_events_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);
			let delete_sql = r"DELETE FROM events";
			let res = conn.as_ref().execute(delete_sql, turso::params![]).await;
			match res {
				Ok(_) => tracing::debug!("Cleared all events for aspect {aspect_id}"),
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to clear events: {e}"));
				}
			}
			Self::commit_concurrent(&conn).await?;
			let log = format!("Cleared all events for aspect {aspect_id}");
			let _ = self.record_transaction(&log).await?;
			Ok(TxId::new())
		})
		.await
	}

	async fn set_dictionary_metadata(&self, aspect_id: &AspectId, dictionary_name: &str, metadata: &DictionaryMetadata) -> Result<TxId> {
		legacy_metadata_write(async move {
			let tx_id = TxId::new();
			// Refuse a step method that `get_dictionary_metadata` could not load, before the
			// dictionary's database file exists.
			Self::check_dictionary_constraints(dictionary_name, &metadata.constraints)?;
			let aspect = self.get_aspect(aspect_id).await?;
			let db_name = &self.name;
			let db_path = Self::aspect_dictionaries_db_path(db_name.as_str(), aspect.subject_name(), aspect.name(), dictionary_name)?;
			drop(aspect);
			let (db, _was_new) = Self::get_or_create_turso_database(&db_path).await?;
			// Create the schema FIRST, in an exclusive transaction. Turso rejects DDL inside
			// `BEGIN CONCURRENT` ("DDL statements require an exclusive transaction"), so the
			// `CREATE TABLE`s that used to live below — on the concurrent connection — aborted this
			// function before a single table existed. The half-created database file then defeated
			// the only recovery path (`Aspect::dictionary` re-wireframes only when the file is
			// absent, and `get_or_create_turso_database` reports `was_new = false` for anything
			// already in its connection cache), so the dictionary stayed permanently schema-less and
			// a later `SELECT ... FROM patterns` failed with "no such table: patterns".
			//
			// Routing through the wireframe also fixes a second defect: the inline DDL created only
			// four of the seven dictionary tables, omitting `patterns`, `pattern_occurrences` and
			// `pattern_relatives` — so merely swapping the transaction type would not have been enough.
			Aspect::ensure_dictionary_tables(&db).await?;
			let conn = Self::begin_concurrent(&db, db_name, Some(self.cache.clone())).await?;

			// The whole registration: metadata, steps and variabilities. It used to insert only the
			// metadata row, so `get_dictionary_metadata` (which needs the constraints row) never
			// found the dictionary, and every `load_dictionary` inserted another metadata row.
			if let Err(e) = Self::replace_dictionary_registration(&conn, &metadata.id, dictionary_name, &metadata.description, &metadata.constraints).await {
				tracing::warn!("Failed to set metadata for dictionary '{dictionary_name}' for aspect {aspect_id}: {e}");
				Self::rollback_after_error(&conn).await;
				// Keep `e` as the source: a write-write conflict is what makes the write retryable.
				let message = format!("Failed to set dictionary metadata: {e}");
				return Err(e.context(message));
			}

			Self::commit_concurrent(&conn).await?;
			// After the commit, and as a new generation: a read whose snapshot predates the commit
			// then does not cache the registration this replaced.
			self.cache.lock().await.invalidate_generation(&Self::dictionary_metadata_cache_key(aspect_id, dictionary_name)).await;

			let log = format!("Set metadata for dictionary '{dictionary_name}' for aspect {aspect_id}");
			let _ = self.record_transaction(&log).await?;

			Ok(tx_id)
		})
		.await
	}

	async fn register_dictionary_if_absent(&self, aspect_id: &AspectId, dictionary_name: &str, metadata: &DictionaryMetadata) -> Result<bool> {
		Self::check_dictionary_constraints(dictionary_name, &metadata.constraints)?;
		retry_once_if_transient(dictionary_name, || self.register_dictionary_if_absent_once(aspect_id, dictionary_name, metadata)).await
	}

	/// insert pattern into dictionary for a given aspect
	async fn insert_pattern_into_dictionary(&self, aspect_id: &AspectId, dictionary_name: &str, pattern: &Pattern) -> Result<TxId> {
		legacy_metadata_write(async move {
			let tx_id = TxId::new();
			let aspect = self.get_aspect(aspect_id).await?;
			let db_name = &self.name;
			let db_path = Self::aspect_dictionaries_db_path(db_name.as_str(), aspect.subject_name(), aspect.name(), dictionary_name)?;
			drop(aspect);
			let (db, _was_new) = Self::get_or_create_turso_database(&db_path).await?;
			let conn = Self::begin_concurrent(&db, db_name, Some(self.cache.clone())).await?;

			// Insert into patterns table (the main patterns table with pattern data)
			let insert_patterns_sql = r"INSERT INTO patterns (id, sum_value, abs_sum_value, max_value, min_value, abs_max_value, avg_value, abs_avg_value) VALUES (?, ?, ?, ?, ?, ?, ?, ?)";
			let res = conn.as_ref().execute(insert_patterns_sql, turso::params![pattern.id().to_string(), pattern.sum().to_string(), pattern.abs_sum().to_string(), pattern.max().to_string(), pattern.min().to_string(), pattern.abs_max().to_string(), pattern.avg().to_string(), pattern.abs_avg().to_string()]).await;
			match res {
				Ok(_) => (),
				Err(e) => {
					let id = pattern.id();
					tracing::warn!("Failed to insert pattern '{id}' into dictionary '{dictionary_name}' for aspect {aspect_id}: {e}");
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to insert pattern into dictionary: {e}"));
				}
			}

			// Occurrences: one compact, lossless row per list (see `occurrence_codec`).
			if pattern.occurrence_count() > 0 {
				let payload = pattern.occurrence_log().encode()?;
				let count = i64::try_from(pattern.occurrence_count()).map_err(|_| anyhow::anyhow!("Occurrence count too large for i64"))?;
				let res = conn.as_ref().execute(r"INSERT INTO pattern_occurrence_blobs (pattern_id, codec, occurrence_count, payload) VALUES (?, ?, ?, ?)", turso::params![pattern.id().to_string(), crate::types::occurrence_codec::CODEC_V1, count, turso::Value::Blob(payload)]).await;
				if let Err(e) = res {
					let id = pattern.id();
					tracing::warn!("Failed to insert occurrences for pattern '{id}' in dictionary '{dictionary_name}': {e}");
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to insert occurrence: {e}"));
				}
			}

			// Insert relatives - serialize the relative as JSON for the relative_value column
			for (i, relative) in pattern.relatives().iter().enumerate() {
				let relative_index = i64::try_from(i).map_err(|_| anyhow::anyhow!("Relative index too large for i64"))?;
				let relative_value_json = serde_json::to_string(relative)?;
				let insert_rel_sql = r"INSERT INTO pattern_relatives (pattern_id, relative_index, relative_value) VALUES (?, ?, ?)";
				let res = conn.as_ref().execute(insert_rel_sql, turso::params![pattern.id().to_string(), relative_index, relative_value_json]).await;
				match res {
					Ok(_) => (),
					Err(e) => {
						let id = pattern.id();
						tracing::warn!("Failed to insert relative {i} for pattern '{id}' in dictionary '{dictionary_name}': {e}");
						Self::rollback_after_error(&conn).await;
						return Err(anyhow::anyhow!("Failed to insert relative: {e}"));
					}
				}
			}

			Self::commit_concurrent(&conn).await?;
			// A cached list of this dictionary no longer matches the file, and a save trusts
			// the cached list to tell which patterns are already stored.
			self.cache.lock().await.invalidate_generation(&Self::dictionary_patterns_cache_key(aspect_id, dictionary_name)).await;

			let log = format!("Inserted pattern '{}' into dictionary '{}' for aspect {}", pattern.id(), dictionary_name, aspect_id);
			let _ = self.record_transaction(&log).await?;

			Ok(tx_id)
		})
		.await
	}

	/// Capture multiple patterns into dictionary for a given aspect
	async fn batch_insert_patterns_into_dictionary(&self, aspect_id: &AspectId, dictionary_name: &str, patterns: Vec<Pattern>) -> Result<Vec<TxId>> {
		let mut tx_ids = Vec::new();
		for p in patterns {
			let tx = self.insert_pattern_into_dictionary(aspect_id, dictionary_name, &p).await?;
			tx_ids.push(tx);
		}
		Ok(tx_ids)
	}

	//
	// Correlations
	//

	/// insert correlation for a given aspect
	async fn insert_correlation(&self, aspect_id: &AspectId, correlation: &Correlation) -> Result<TxId> {
		legacy_metadata_write(async move {
			let tx_id = TxId::new();
			let mut aspect = self.get_aspect(aspect_id).await?;
			let db = aspect.correlations().await?;
			let db_path = aspect.correlations_path();
			drop(aspect);
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);

			// Insert into correlations table with average_distance
			let (avg_dist_value, avg_dist_units) = correlation.average_distance().map_or((None, None), |dist| (Some(dist.value().to_string()), Some(dist.units().to_string())));
			let insert_sql = r"INSERT INTO correlations (id, dictionary_id, subject_id, aspect_id, pattern_id, event_id, average_distance_value, average_distance_units, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)";
			let res = conn.as_ref().execute(insert_sql, turso::params![correlation.id().to_string(), correlation.dictionary_id().to_string(), correlation.subject_id().to_string(), correlation.aspect_id().to_string(), correlation.pattern_id().to_string(), correlation.event_id().to_string(), avg_dist_value, avg_dist_units, i64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock before epoch").as_millis()).unwrap_or(i64::MAX), i64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock before epoch").as_millis()).unwrap_or(i64::MAX)]).await;
			match res {
				Ok(_) => (),
				Err(e) => {
					let id = correlation.id();
					tracing::warn!("Failed to insert correlation '{id}' for aspect {aspect_id}: {e}");
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to insert correlation: {e}"));
				}
			}

			// Insert error rates if any
			for (signal_type, distance) in correlation.error_rate() {
				let insert_err_sql = r"INSERT INTO correlation_error_rates (correlation_id, signal_type, error_rate_value, error_rate_units) VALUES (?, ?, ?, ?)";
				let res = conn.as_ref().execute(insert_err_sql, turso::params![correlation.id().to_string(), signal_type.to_string(), distance.value().to_string(), distance.units().to_string()]).await;
				match res {
					Ok(_) => (),
					Err(e) => {
						let id = correlation.id();
						tracing::warn!("Failed to insert error rate for correlation '{id}': {e}");
						Self::rollback_after_error(&conn).await;
						return Err(anyhow::anyhow!("Failed to insert correlation error rate: {e}"));
					}
				}
			}

			// Occurrences are not copied: the pattern's occurrence log in the dictionary holds
			// them, and `Database::correlation_occurrences` resolves them by `pattern_id`.

			Self::commit_concurrent(&conn).await?;

			if measurement_audit_enabled() {
				let log = format!("Inserted correlation '{}' for aspect {}", correlation.id(), aspect_id);
				let _ = self.record_transaction(&log).await?;
			}

			Ok(tx_id)
		})
		.await
	}

	async fn update_correlation(&self, aspect_id: &AspectId, correlation: &Correlation) -> Result<TxId> {
		legacy_metadata_write(async move {
			let tx_id = TxId::new();
			// Taken before the transaction: the copy is cached after the commit only if no
			// other correlation writer moved the guard meanwhile (`DECISIONS.md` 2026-12-25).
			let guard_key = Self::correlations_cache_guard_key(aspect_id);
			let generation = self.cache.lock().await.generation(&guard_key).await;
			let mut aspect = self.get_aspect(aspect_id).await?;
			let db = aspect.correlations().await?;
			let db_path = aspect.correlations_path();
			drop(aspect);
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);

			// Update correlations table with all fields including average_distance
			let (avg_dist_value, avg_dist_units) = correlation.average_distance().map_or((None, None), |dist| (Some(dist.value().to_string()), Some(dist.units().to_string())));
			let update_sql = r"UPDATE correlations SET dictionary_id = ?, subject_id = ?, aspect_id = ?, pattern_id = ?, event_id = ?, average_distance_value = ?, average_distance_units = ?, updated_at = ? WHERE id = ?";
			let res = conn.as_ref().execute(update_sql, turso::params![correlation.dictionary_id().to_string(), correlation.subject_id().to_string(), correlation.aspect_id().to_string(), correlation.pattern_id().to_string(), correlation.event_id().to_string(), avg_dist_value, avg_dist_units, i64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock before epoch").as_millis()).unwrap_or(i64::MAX), correlation.id().to_string()]).await;
			match res {
				Ok(_) => (),
				Err(e) => {
					let id = correlation.id();
					tracing::warn!("Failed to update correlation '{id}' for aspect {aspect_id}: {e}");
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to update correlation: {e}"));
				}
			}

			// Delete existing error rates and re-insert
			let delete_err_sql = r"DELETE FROM correlation_error_rates WHERE correlation_id = ?";
			let res = conn.as_ref().execute(delete_err_sql, turso::params![correlation.id().to_string()]).await;
			if let Err(e) = res {
				let id = correlation.id();
				tracing::warn!("Failed to delete error rates for correlation '{id}': {e}");
				Self::rollback_after_error(&conn).await;
				return Err(anyhow::anyhow!("Failed to delete correlation error rates: {e}"));
			}

			// Insert updated error rates
			for (signal_type, distance) in correlation.error_rate() {
				let insert_err_sql = r"INSERT INTO correlation_error_rates (correlation_id, signal_type, error_rate_value, error_rate_units) VALUES (?, ?, ?, ?)";
				let res = conn.as_ref().execute(insert_err_sql, turso::params![correlation.id().to_string(), signal_type.to_string(), distance.value().to_string(), distance.units().to_string()]).await;
				match res {
					Ok(_) => (),
					Err(e) => {
						let id = correlation.id();
						tracing::warn!("Failed to insert error rate for correlation '{id}': {e}");
						Self::rollback_after_error(&conn).await;
						return Err(anyhow::anyhow!("Failed to insert correlation error rate: {e}"));
					}
				}
			}

			// `correlation_occurrences` is not touched: occurrences live in the pattern's log.
			// Leftover rows from older releases are retired by `retire_correlation_occurrences`.

			Self::commit_concurrent(&conn).await?;

			// Moving the guard keeps a reader whose snapshot predates this commit from
			// caching over it, and the copy is cached only if no other writer raced this one.
			let cache_key = format!("correlation_{}_{}", aspect_id.as_uuid(), correlation.id().to_uuid());
			self.cache.lock().await.replace_if_guard_generation(&guard_key, generation, vec![(cache_key, correlation.clone())]).await;

			if measurement_audit_enabled() {
				let log = format!("Updated correlation '{}' for aspect {}", correlation.id(), aspect_id);
				let _ = self.record_transaction(&log).await?;
			}

			Ok(tx_id)
		})
		.await
	}

	async fn update_correlations(&self, aspect_id: &AspectId, correlations: &[Correlation]) -> Result<TxId> {
		// The error-rate deletes go in `IN (...)` chunks and the re-inserts in multi-row
		// statements, all in one transaction.
		const ID_CHUNK: usize = 256;
		const ROW_CHUNK: usize = 100;
		if correlations.is_empty() {
			return Ok(TxId::new());
		}
		// The last copy of a repeated id wins, as it would with sequential `update_correlation` calls.
		let mut last: std::collections::HashMap<&CorrelationID, usize> = std::collections::HashMap::with_capacity(correlations.len());
		for (index, correlation) in correlations.iter().enumerate() {
			last.insert(correlation.id(), index);
		}
		let unique: Vec<&Correlation> = correlations.iter().enumerate().filter(|(index, correlation)| last.get(correlation.id()) == Some(index)).map(|(_, correlation)| correlation).collect();
		drop(last);

		let mut error_rows: Vec<[turso::Value; 4]> = Vec::new();
		for correlation in &unique {
			let id = correlation.id().to_string();
			for (signal_type, distance) in correlation.error_rate() {
				error_rows.push([turso::Value::Text(id.clone()), turso::Value::Text(signal_type.to_string()), turso::Value::Text(distance.value().to_string()), turso::Value::Text(distance.units().to_string())]);
			}
		}

		legacy_metadata_write(async move {
			// As in `update_correlation`: taken before the transaction.
			let guard_key = Self::correlations_cache_guard_key(aspect_id);
			let generation = self.cache.lock().await.generation(&guard_key).await;
			let db = self.get_correlations_db(aspect_id).await?;
			let db_path = self.get_correlations_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);

			let now = i64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock before epoch").as_millis()).unwrap_or(i64::MAX);
			let update_sql = r"UPDATE correlations SET dictionary_id = ?, subject_id = ?, aspect_id = ?, pattern_id = ?, event_id = ?, average_distance_value = ?, average_distance_units = ?, updated_at = ? WHERE id = ?";
			for correlation in &unique {
				let (avg_dist_value, avg_dist_units) = correlation.average_distance().map_or((None, None), |dist| (Some(dist.value().to_string()), Some(dist.units().to_string())));
				if let Err(e) = conn.as_ref().execute(update_sql, turso::params![correlation.dictionary_id().to_string(), correlation.subject_id().to_string(), correlation.aspect_id().to_string(), correlation.pattern_id().to_string(), correlation.event_id().to_string(), avg_dist_value, avg_dist_units, now, correlation.id().to_string()]).await {
					let id = correlation.id();
					tracing::warn!("Failed to update correlation '{id}' for aspect {aspect_id}: {e}");
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to update correlation: {e}"));
				}
			}

			for chunk in unique.chunks(ID_CHUNK) {
				let placeholders = vec!["?"; chunk.len()].join(", ");
				let params: Vec<String> = chunk.iter().map(|correlation| correlation.id().to_string()).collect();
				// Error rates only: occurrences are the pattern's, and no correlation write touches
				// `correlation_occurrences`.
				let sql = format!("DELETE FROM correlation_error_rates WHERE correlation_id IN ({placeholders})");
				if let Err(e) = conn.as_ref().execute(&sql, turso::params_from_iter(params)).await {
					tracing::warn!("Failed to clear correlation_error_rates for {} correlations in aspect {aspect_id}: {e}", chunk.len());
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to clear correlation_error_rates: {e}"));
				}
			}

			let inserts: [(&str, &str, usize, Vec<turso::Value>); 1] = [("correlation_error_rates", "(correlation_id, signal_type, error_rate_value, error_rate_units)", 4, error_rows.into_iter().flatten().collect())];
			for (table, columns, width, values) in inserts {
				let row = format!("({})", vec!["?"; width].join(", "));
				for chunk in values.chunks(width * ROW_CHUNK) {
					let sql = format!("INSERT INTO {table} {columns} VALUES {}", vec![row.as_str(); chunk.len() / width].join(", "));
					if let Err(e) = conn.as_ref().execute(&sql, turso::params_from_iter(chunk.to_vec())).await {
						tracing::warn!("Failed to insert {} rows into {table} for aspect {aspect_id}: {e}", chunk.len() / width);
						Self::rollback_after_error(&conn).await;
						return Err(anyhow::anyhow!("Failed to insert into {table}: {e}"));
					}
				}
			}

			Self::commit_concurrent(&conn).await?;

			let entries = unique.iter().map(|correlation| (format!("correlation_{}_{}", aspect_id.as_uuid(), correlation.id().to_uuid()), (*correlation).clone())).collect();
			self.cache.lock().await.replace_if_guard_generation(&guard_key, generation, entries).await;

			if measurement_audit_enabled() {
				let log = format!("Updated {} correlations for aspect {aspect_id}", unique.len());
				let _ = self.record_transaction(&log).await?;
			}

			Ok(TxId::new())
		})
		.await
	}

	async fn remove_correlation(&self, aspect_id: &AspectId, correlation_id: &CorrelationID) -> Result<TxId> {
		legacy_metadata_write(async move {
			let db = self.get_correlations_db(aspect_id).await?;
			let db_path = self.get_correlations_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);

			// Delete error rates first
			let delete_err_sql = r"DELETE FROM correlation_error_rates WHERE correlation_id = ?";
			let res = conn.as_ref().execute(delete_err_sql, turso::params![correlation_id.to_string()]).await;
			if let Err(e) = res {
				tracing::warn!("Failed to delete error rates for correlation '{correlation_id}': {e}");
				Self::rollback_after_error(&conn).await;
				return Err(anyhow::anyhow!("Failed to delete correlation error rates: {e}"));
			}

			// Delete occurrences
			let delete_occ_sql = r"DELETE FROM correlation_occurrences WHERE correlation_id = ?";
			let res = conn.as_ref().execute(delete_occ_sql, turso::params![correlation_id.to_string()]).await;
			if let Err(e) = res {
				tracing::warn!("Failed to delete occurrences for correlation '{correlation_id}': {e}");
				Self::rollback_after_error(&conn).await;
				return Err(anyhow::anyhow!("Failed to delete correlation occurrences: {e}"));
			}

			// Delete the correlation itself
			let delete_sql = r"DELETE FROM correlations WHERE id = ?";
			let res = conn.as_ref().execute(delete_sql, turso::params![correlation_id.to_string()]).await;
			match res {
				Ok(_) => tracing::debug!("Removed correlation {correlation_id} for aspect {aspect_id}"),
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to remove correlation: {e}"));
				}
			}

			Self::commit_concurrent(&conn).await?;
			// A cached copy would still answer a read of the removed correlation.
			let cache = self.cache.lock().await;
			cache.invalidate_generation(&Self::correlations_cache_guard_key(aspect_id)).await;
			cache.invalidate(&format!("correlation_{}_{}", aspect_id.as_uuid(), correlation_id.to_uuid())).await;
			drop(cache);
			let log = format!("Removed correlation {correlation_id} for aspect {aspect_id}");
			let _ = self.record_transaction(&log).await?;
			Ok(TxId::new())
		})
		.await
	}

	async fn remove_correlations(&self, aspect_id: &AspectId, correlation_ids: &[CorrelationID]) -> Result<TxId> {
		// The correlation tables carry no index (MVCC), so every `WHERE correlation_id = ?`
		// is a full scan. Deleting in `IN (...)` chunks costs one scan per chunk per table
		// instead of one per correlation, which matters when clearing thousands of duplicates.
		const CHUNK: usize = 256;
		if correlation_ids.is_empty() {
			return Ok(TxId::new());
		}
		legacy_metadata_write(async move {
			let db = self.get_correlations_db(aspect_id).await?;
			let db_path = self.get_correlations_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);

			for chunk in correlation_ids.chunks(CHUNK) {
				let placeholders = vec!["?"; chunk.len()].join(", ");
				let params: Vec<String> = chunk.iter().map(ToString::to_string).collect();
				for (table, column) in [("correlation_error_rates", "correlation_id"), ("correlation_occurrences", "correlation_id"), ("correlations", "id")] {
					let sql = format!("DELETE FROM {table} WHERE {column} IN ({placeholders})");
					if let Err(e) = conn.as_ref().execute(&sql, turso::params_from_iter(params.clone())).await {
						tracing::warn!("Failed to delete {} correlations from {table} for aspect {aspect_id}: {e}", chunk.len());
						Self::rollback_after_error(&conn).await;
						return Err(anyhow::anyhow!("Failed to remove correlations from {table}: {e}"));
					}
				}
			}

			Self::commit_concurrent(&conn).await?;
			let cache = self.cache.lock().await;
			cache.invalidate_generation(&Self::correlations_cache_guard_key(aspect_id)).await;
			for correlation_id in correlation_ids {
				let cache_key = format!("correlation_{}_{}", aspect_id.as_uuid(), correlation_id.to_uuid());
				cache.invalidate(&cache_key).await;
			}
			drop(cache);
			let log = format!("Removed {} correlations for aspect {aspect_id}", correlation_ids.len());
			let _ = self.record_transaction(&log).await?;
			Ok(TxId::new())
		})
		.await
	}

	//
	// Unprocessed Events
	//

	async fn insert_unprocessed_event(&self, aspect_id: &AspectId, event: &Event) -> Result<TxId> {
		legacy_metadata_write(async move {
			let tx_id = TxId::new();
			let added = std::sync::atomic::AtomicU64::new(0);
			retry_queue_write("Storing an unprocessed event", || async {
				let rows = self.upsert_unprocessed_event(aspect_id, event).await?;
				added.store(rows, std::sync::atomic::Ordering::Relaxed);
				Ok(())
			})
			.await?;
			let cache = self.cache.lock().await;
			cache.invalidate_generation(&Self::unprocessed_events_cache_key(aspect_id)).await;
			cache.invalidate(&format!("unprocessed_event_{}_{}", aspect_id.as_uuid(), event.id().to_uuid())).await;
			drop(cache);
			let added = added.load(std::sync::atomic::Ordering::Relaxed);
			if added > 0 {
				let log = format!("Stored unprocessed event {} for aspect {aspect_id} ({added} new rows)", event.id());
				let _ = self.record_transaction(&log).await?;
			}
			Ok(tx_id)
		})
		.await
	}

	async fn merge_events_by_name(&self, aspect_id: &AspectId) -> Result<Vec<EventID>> {
		legacy_metadata_write(async move {
			let outcome = std::sync::Mutex::new((Vec::new(), Vec::new()));
			retry_queue_write("Merging fragmented events", || async {
				let merged = self.merge_events_by_name_once(aspect_id).await?;
				*outcome.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = merged;
				Ok(())
			})
			.await?;
			let (removed, touched) = outcome.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
			if !touched.is_empty() {
				let cache = self.cache.lock().await;
				cache.invalidate_generation(&Self::unprocessed_events_cache_key(aspect_id)).await;
				for id in &touched {
					cache.invalidate(&format!("unprocessed_event_{}_{}", aspect_id.as_uuid(), id.to_uuid())).await;
				}
				drop(cache);
			}
			if !removed.is_empty() {
				let log = format!("Merged {} fragmented events by name for aspect {aspect_id}", removed.len());
				let _ = self.record_transaction(&log).await?;
			}
			Ok(removed)
		})
		.await
	}

	async fn remove_unprocessed_event(&self, aspect_id: &AspectId, event_id: &EventID) -> Result<TxId> {
		legacy_metadata_write(async move {
			let db = self.get_unprocessed_events_db(aspect_id).await?;
			let db_path = self.get_unprocessed_events_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);

			// Delete manifestations first
			let delete_manifestations_sql = r"DELETE FROM event_manifestations WHERE event_id = ?";
			let res = conn.as_ref().execute(delete_manifestations_sql, turso::params![event_id.to_string()]).await;
			if let Err(e) = res {
				tracing::warn!("Failed to delete manifestations for unprocessed event '{event_id}': {e}");
				Self::rollback_after_error(&conn).await;
				return Err(anyhow::anyhow!("Failed to delete unprocessed event manifestations: {e}"));
			}

			// Delete the unprocessed event itself
			let delete_sql = r"DELETE FROM events WHERE id = ?";
			let res = conn.as_ref().execute(delete_sql, turso::params![event_id.to_string()]).await;
			match res {
				Ok(_) => tracing::debug!("Removed unprocessed event {event_id} for aspect {aspect_id}"),
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to remove unprocessed event: {e}"));
				}
			}

			Self::commit_concurrent(&conn).await?;
			self.cache.lock().await.invalidate_generation(&Self::unprocessed_events_cache_key(aspect_id)).await;
			self.cache.lock().await.invalidate(&format!("unprocessed_event_{}_{}", aspect_id.as_uuid(), event_id.to_uuid())).await;
			let log = format!("Removed unprocessed event {event_id} for aspect {aspect_id}");
			let _ = self.record_transaction(&log).await?;
			Ok(TxId::new())
		})
		.await
	}

	async fn clear_unprocessed_events(&self, aspect_id: &AspectId) -> Result<TxId> {
		legacy_metadata_write(async move {
			let db = self.get_unprocessed_events_db(aspect_id).await?;
			let db_path = self.get_unprocessed_events_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);
			// The ids go first, so the commit can drop each one's cached copy as well as the list.
			let ids = match Self::event_ids_to_delete(&conn, None).await {
				Ok(ids) => ids,
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(e);
				}
			};
			let delete_manifestations_sql = r"DELETE FROM event_manifestations";
			let res = conn.as_ref().execute(delete_manifestations_sql, turso::params![]).await;
			match res {
				Ok(_) => tracing::debug!("Cleared all unprocessed event manifestations for aspect {aspect_id}"),
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to clear unprocessed event manifestations: {e}"));
				}
			}

			let delete_sql = r"DELETE FROM events";
			let res = conn.as_ref().execute(delete_sql, turso::params![]).await;
			match res {
				Ok(_) => tracing::debug!("Cleared all unprocessed events for aspect {aspect_id}"),
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to clear unprocessed events: {e}"));
				}
			}

			Self::commit_concurrent(&conn).await?;
			let cache = self.cache.lock().await;
			cache.invalidate_generation(&Self::unprocessed_events_cache_key(aspect_id)).await;
			for id in &ids {
				cache.invalidate(&format!("unprocessed_event_{}_{id}", aspect_id.as_uuid())).await;
			}
			drop(cache);
			let log = format!("Cleared all unprocessed events for aspect {aspect_id}");
			let _ = self.record_transaction(&log).await?;
			Ok(TxId::new())
		})
		.await
	}

	async fn cleanup_unprocessed_events(&self, aspect_id: &AspectId, older_than: chrono::DateTime<chrono::Utc>) -> Result<TxId> {
		legacy_metadata_write(async move {
			let db = self.get_unprocessed_events_db(aspect_id).await?;
			let db_path = self.get_unprocessed_events_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);
			// The ids go first, so the commit can drop each one's cached copy as well as the list.
			let ids = match Self::event_ids_to_delete(&conn, Some(older_than.timestamp_millis())).await {
				Ok(ids) => ids,
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(e);
				}
			};
			let delete_sql = r"DELETE FROM events WHERE created_at < ?";
			let res = conn.as_ref().execute(delete_sql, turso::params![older_than.timestamp_millis()]).await;
			match res {
				Ok(deleted) => tracing::debug!("Cleaned up {deleted} unprocessed events older than {older_than} for aspect {aspect_id}"),
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to cleanup unprocessed events: {e}"));
				}
			}
			Self::commit_concurrent(&conn).await?;
			let cache = self.cache.lock().await;
			cache.invalidate_generation(&Self::unprocessed_events_cache_key(aspect_id)).await;
			for id in &ids {
				cache.invalidate(&format!("unprocessed_event_{}_{id}", aspect_id.as_uuid())).await;
			}
			drop(cache);
			let log = format!("Cleaned up unprocessed events older than {older_than} for aspect {aspect_id}");
			let _ = self.record_transaction(&log).await?;
			Ok(TxId::new())
		})
		.await
	}

	//
	// Processed Events
	//
	async fn insert_processed_event(&self, aspect_id: &AspectId, event: &Event) -> Result<TxId> {
		legacy_metadata_write(async move {
			let tx_id = TxId::new();
			let db = self.get_processed_events_db(aspect_id).await?;
			let db_path = self.get_processed_events_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);
			let _manifestations_json = serde_json::to_string(event.manifestations()).map_err(|e| anyhow::anyhow!(format!("Failed to serialize event manifestations: {e}")))?;
			let event_id = event.id().to_string();
			let description = event.description().clone().unwrap_or_default();
			let res = conn.as_ref().execute("INSERT INTO events (id, name, description, created_at) VALUES (?, ?, ?, ?)", turso::params![event_id.clone(), event.name().to_string(), description, i64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock before epoch").as_millis()).unwrap_or(i64::MAX)]).await;
			match res {
				Ok(_) => tracing::debug!("Inserted processed event {} in database {}", event_id, self.id()),
				Err(e) => {
					let _ = Self::rollback_concurrent(&conn).await;
					return Err(anyhow::anyhow!(format!("Failed to insert processed event: {e}")));
				}
			}

			// insert manifestations
			for (manifestation_id, manifestation) in event.manifestations() {
				let _manifestation_json = serde_json::to_string(manifestation).map_err(|e| anyhow::anyhow!(format!("Failed to serialize event manifestation: {e}")))?;
				let res = conn.as_ref().execute("INSERT INTO event_manifestations (id, event_id, dataset_id, start_timestamp, end_timestamp) VALUES (?, ?, ?, ?, ?)", turso::params![manifestation_id.to_uuid().to_string(), event_id.clone(), manifestation.dataset_id().to_string(), manifestation.start().timestamp_millis(), manifestation.end().timestamp_millis()]).await;
				match res {
					Ok(_) => (),
					Err(e) => {
						let _ = Self::rollback_concurrent(&conn).await;
						return Err(anyhow::anyhow!(format!("Failed to insert processed event manifestation: {e}")));
					}
				}
			}
			Self::commit_concurrent(&conn).await?;
			self.cache.lock().await.invalidate_generation(&Self::processed_events_cache_key(aspect_id)).await;
			self.cache.lock().await.invalidate(&format!("processed_event_{}_{}", aspect_id.as_uuid(), event.id().to_uuid())).await;
			let log = format!("Inserted processed event {event_id} for aspect {aspect_id}");
			let _ = self.record_transaction(&log).await?;
			Ok(tx_id)
		})
		.await
	}

	async fn remove_processed_event(&self, aspect_id: &AspectId, event_id: &EventID) -> Result<TxId> {
		legacy_metadata_write(async move {
			let db = self.get_processed_events_db(aspect_id).await?;
			let db_path = self.get_processed_events_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);

			// Delete manifestations first
			let delete_manifestations_sql = r"DELETE FROM event_manifestations WHERE event_id = ?";
			let res = conn.as_ref().execute(delete_manifestations_sql, turso::params![event_id.to_string()]).await;
			if let Err(e) = res {
				tracing::warn!("Failed to delete manifestations for processed event '{event_id}': {e}");
				Self::rollback_after_error(&conn).await;
				return Err(anyhow::anyhow!("Failed to delete processed event manifestations: {e}"));
			}

			// Delete the processed event itself
			let delete_sql = r"DELETE FROM events WHERE id = ?";
			let res = conn.as_ref().execute(delete_sql, turso::params![event_id.to_string()]).await;
			match res {
				Ok(_) => tracing::debug!("Removed processed event {event_id} for aspect {aspect_id}"),
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to remove processed event: {e}"));
				}
			}

			Self::commit_concurrent(&conn).await?;
			self.cache.lock().await.invalidate_generation(&Self::processed_events_cache_key(aspect_id)).await;
			self.cache.lock().await.invalidate(&format!("processed_event_{}_{}", aspect_id.as_uuid(), event_id.to_uuid())).await;
			let log = format!("Removed processed event {event_id} for aspect {aspect_id}");
			let _ = self.record_transaction(&log).await?;
			Ok(TxId::new())
		})
		.await
	}

	async fn clear_processed_events(&self, aspect_id: &AspectId) -> Result<TxId> {
		legacy_metadata_write(async move {
			let db = self.get_processed_events_db(aspect_id).await?;
			let db_path = self.get_processed_events_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);
			// The ids go first, so the commit can drop each one's cached copy as well as the list.
			let ids = match Self::event_ids_to_delete(&conn, None).await {
				Ok(ids) => ids,
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(e);
				}
			};
			let delete_manifestations_sql = r"DELETE FROM event_manifestations";
			let res = conn.as_ref().execute(delete_manifestations_sql, turso::params![]).await;
			match res {
				Ok(_) => tracing::debug!("Cleared all processed event manifestations for aspect {aspect_id}"),
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to clear processed event manifestations: {e}"));
				}
			}

			let delete_sql = r"DELETE FROM events";
			let res = conn.as_ref().execute(delete_sql, turso::params![]).await;
			match res {
				Ok(_) => tracing::debug!("Cleared all processed events for aspect {aspect_id}"),
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to clear processed events: {e}"));
				}
			}

			Self::commit_concurrent(&conn).await?;
			let cache = self.cache.lock().await;
			cache.invalidate_generation(&Self::processed_events_cache_key(aspect_id)).await;
			for id in &ids {
				cache.invalidate(&format!("processed_event_{}_{id}", aspect_id.as_uuid())).await;
			}
			drop(cache);
			let log = format!("Cleared all processed events for aspect {aspect_id}");
			let _ = self.record_transaction(&log).await?;
			Ok(TxId::new())
		})
		.await
	}

	async fn cleanup_processed_events(&self, aspect_id: &AspectId, older_than: chrono::DateTime<chrono::Utc>) -> Result<TxId> {
		legacy_metadata_write(async move {
			let db = self.get_processed_events_db(aspect_id).await?;
			let db_path = self.get_processed_events_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);
			// The ids go first, so the commit can drop each one's cached copy as well as the list.
			let ids = match Self::event_ids_to_delete(&conn, Some(older_than.timestamp_millis())).await {
				Ok(ids) => ids,
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(e);
				}
			};
			let delete_sql = r"DELETE FROM events WHERE created_at < ?";
			let res = conn.as_ref().execute(delete_sql, turso::params![older_than.timestamp_millis()]).await;
			match res {
				Ok(deleted) => tracing::debug!("Cleaned up {deleted} processed events older than {older_than} for aspect {aspect_id}"),
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to cleanup processed events: {e}"));
				}
			}
			Self::commit_concurrent(&conn).await?;
			let cache = self.cache.lock().await;
			cache.invalidate_generation(&Self::processed_events_cache_key(aspect_id)).await;
			for id in &ids {
				cache.invalidate(&format!("processed_event_{}_{id}", aspect_id.as_uuid())).await;
			}
			drop(cache);
			let log = format!("Cleaned up processed events older than {older_than} for aspect {aspect_id}");
			let _ = self.record_transaction(&log).await?;
			Ok(TxId::new())
		})
		.await
	}

	//
	// Compression
	//

	/// Replace measurements in a time range with new compressed measurements.
	/// This is an atomic delete + insert operation used during compression.
	async fn replace_measurements_in_range(&self, aspect_id: &AspectId, dataset_id: &DatasetId, start: chrono::DateTime<chrono::Utc>, end: chrono::DateTime<chrono::Utc>, new_measurements: Vec<InputMeasurement>) -> Result<()> {
		// Refuse when the aspect is seal-backed: this entry point writes to the
		// per-aspect measurements.db that no seal-backed read ever consults.
		if self.is_seal_backed(aspect_id).await? {
			return Err(crate::Error::SealBackedRejected(format!("replace_measurements_in_range is not supported for seal-backed aspect {aspect_id}")).into());
		}

		legacy_metadata_write(async move {
			if new_measurements.is_empty() {
				// Just delete the range if no new measurements
				let db = self.get_measurement_db(aspect_id).await?;
				let db_path = self.get_measurement_db_path(aspect_id).await?;
				let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;

				let delete_sql = "DELETE FROM measurements WHERE timestamp >= ? AND timestamp <= ?";
				let res = conn.as_ref().execute(delete_sql, turso::params![start.timestamp_millis(), end.timestamp_millis()]).await;
				if let Err(e) = res {
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to delete measurements in range: {e}"));
				}

				Self::commit_concurrent(&conn).await?;
				Self::checkpoint_wal_passive(&db).await?;
				drop(db);
				return Ok(());
			}

			let db = self.get_measurement_db(aspect_id).await?;
			let db_path = self.get_measurement_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;

			// Delete existing measurements in range
			let delete_sql = "DELETE FROM measurements WHERE timestamp >= ? AND timestamp <= ?";
			let res = conn.as_ref().execute(delete_sql, turso::params![start.timestamp_millis(), end.timestamp_millis()]).await;
			if let Err(e) = res {
				Self::rollback_after_error(&conn).await;
				return Err(anyhow::anyhow!("Failed to delete measurements in range: {e}"));
			}

			// Insert new measurements in chunks
			let chunk_size = 500;
			let dataset_id_str = dataset_id.as_uuid().to_string();

			for chunk in new_measurements.chunks(chunk_size) {
				let placeholder = "(?, ?, ?, ?)";
				let placeholders: Vec<&str> = (0..chunk.len()).map(|_| placeholder).collect();
				let bulk_sql = format!("INSERT INTO measurements (id, dataset_id, timestamp, value) VALUES {}", placeholders.join(", "));

				let mut params: Vec<String> = Vec::with_capacity(chunk.len() * 4);
				for m in chunk {
					let measurement = Measurement::from_input_measurement(dataset_id, m);
					let tx_id = TxId::new();
					params.push(tx_id.as_uuid().to_string());
					params.push(dataset_id_str.clone());
					params.push(measurement.timestamp().timestamp_millis().to_string());
					params.push(measurement.value().to_string());
				}

				let res = conn.as_ref().execute(&bulk_sql, turso::params_from_iter(params)).await;
				if let Err(e) = res {
					Self::rollback_after_error(&conn).await;
					return Err(anyhow::anyhow!("Failed to insert compressed measurements: {e}"));
				}
			}

			Self::commit_concurrent(&conn).await?;
			Self::checkpoint_wal_passive(&db).await?;
			drop(db);

			// Invalidate cache
			let cache_key = format!("aspect_measurements_{}", aspect_id.as_uuid());
			self.cache.lock().await.invalidate(&cache_key).await;

			tracing::debug!(
				aspect_id = %aspect_id,
				start = %start,
				end = %end,
				new_count = new_measurements.len(),
				"Replaced measurements in range"
			);

			Ok(())
		})
		.await
	}
}

/// Dictionary persistence that is not part of the `Inputs` trait.
/// An event row as stored: `(name, description, created_at)`.
type EventRow = (String, String, i64);
/// A manifestation span as stored: `(dataset_id, start_ms, end_ms)`.
type Span = (String, i64, i64);

impl Database {
	/// The ids of the events a `DELETE FROM events` in `conn`'s transaction is about to
	/// remove: every one, or those created before `older_than_ms`. A clear or a cleanup
	/// reads them first, so that after its commit it drops each one's cached copy as well
	/// as the cached list; dropping only the list left a by-id read returning a cleared
	/// event from the cache.
	async fn event_ids_to_delete(conn: &Connection, older_than_ms: Option<i64>) -> Result<Vec<uuid::Uuid>> {
		let mut rows = match older_than_ms {
			Some(ms) => conn.as_ref().query("SELECT DISTINCT id FROM events WHERE created_at < ?", turso::params![ms]).await,
			None => conn.as_ref().query("SELECT DISTINCT id FROM events", turso::params![]).await,
		}
		.map_err(|e| anyhow::anyhow!("Failed to read the ids of the events to delete: {e}"))?;
		let mut ids = Vec::new();
		while let Some(row) = rows.next().await.map_err(|e| anyhow::anyhow!("Failed to read an id of an event to delete: {e}"))? {
			if let Some(id) = row.get_value(0)?.as_text().and_then(|text| uuid::Uuid::parse_str(text).ok()) {
				ids.push(id);
			}
		}
		Ok(ids)
	}

	/// One transaction of [`Inputs::insert_unprocessed_event`]: add the event row if no row
	/// has its id, and each manifestation that is not an occurrence the event already holds
	/// (see [`crate::spans_coincide`]); one that is widens the stored span to their union. Answers how many rows it added. A conflict surfaces at COMMIT and is
	/// retried by the caller on a fresh snapshot, where the winner's rows are seen and skipped.
	///
	/// Without a unique index two writers that commit the same new span both keep it; such a
	/// pair shares its id (ids are derived from the start, see [`crate::ManifestationId::for_span`]),
	/// so readers fold it into one and [`Inputs::merge_events_by_name`] removes it.
	async fn upsert_unprocessed_event(&self, aspect_id: &AspectId, event: &Event) -> Result<u64> {
		let db = self.get_unprocessed_events_db(aspect_id).await?;
		let db_path = self.get_unprocessed_events_db_path(aspect_id).await?;
		let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
		drop(db);
		match Self::upsert_event_rows(&conn, event).await {
			Ok(added) => {
				commit_queue_write(&conn, "Storing an unprocessed event").await?;
				Ok(added)
			}
			Err(e) => {
				Self::rollback_after_error(&conn).await;
				Err(e)
			}
		}
	}

	async fn upsert_event_rows(conn: &Connection, event: &Event) -> Result<u64> {
		let event_id = event.id().to_string();
		let description = event.description().clone().unwrap_or_default();
		let mut added = conn.as_ref().execute("INSERT INTO events (id, name, description, created_at) SELECT ?, ?, ?, ? WHERE NOT EXISTS (SELECT 1 FROM events WHERE id = ?)", turso::params![event_id.clone(), event.name().to_string(), description, i64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock before epoch").as_millis()).unwrap_or(i64::MAX), event_id.clone()]).await.map_err(|e| queue_write_error("Failed to insert unprocessed event", &e))?;

		// Each stored manifestation of the event: its id and span. A detected span that is the
		// same occurrence as a stored one (see [`crate::spans_coincide`]) widens it in place
		// rather than being stored beside it.
		let mut held: Vec<(String, Span)> = Vec::new();
		let mut rows = conn.as_ref().query("SELECT id, dataset_id, start_timestamp, end_timestamp FROM event_manifestations WHERE event_id = ?", turso::params![event_id.clone()]).await.map_err(|e| queue_write_error("Failed to read event manifestations", &e))?;
		while let Some(row) = rows.next().await.map_err(|e| queue_write_error("Failed to read event manifestation row", &e))? {
			let id = row.get_value(0)?.as_text().cloned().unwrap_or_default();
			held.push((id, span_of(&row, 1)?));
		}
		drop(rows);

		for (manifestation_id, manifestation) in event.manifestations() {
			let (dataset, start, end) = (manifestation.dataset_id().to_string(), manifestation.start().timestamp_millis(), manifestation.end().timestamp_millis());
			let same = held.iter_mut().find(|(_, (d, s, e))| *d == dataset && if *s <= start { crate::spans_coincide(s, e, &start) } else { crate::spans_coincide(&start, &end, s) });
			if let Some((id, (_, held_start, held_end))) = same {
				let (union_start, union_end) = ((*held_start).min(start), (*held_end).max(end));
				if (union_start, union_end) != (*held_start, *held_end) {
					conn.as_ref().execute("UPDATE event_manifestations SET start_timestamp = ?, end_timestamp = ? WHERE id = ? AND event_id = ?", turso::params![union_start, union_end, id.clone(), event_id.clone()]).await.map_err(|e| queue_write_error("Failed to widen unprocessed event manifestation", &e))?;
					(*held_start, *held_end) = (union_start, union_end);
					added += 1;
				}
				continue;
			}
			conn.as_ref().execute("INSERT INTO event_manifestations (id, event_id, dataset_id, start_timestamp, end_timestamp) VALUES (?, ?, ?, ?, ?)", turso::params![manifestation_id.to_uuid().to_string(), event_id.clone(), dataset.clone(), start, end]).await.map_err(|e| queue_write_error("Failed to insert unprocessed event manifestation", &e))?;
			held.push((manifestation_id.to_uuid().to_string(), (dataset, start, end)));
			added += 1;
		}
		Ok(added)
	}

	/// One transaction of [`Inputs::merge_events_by_name`]. Answers the ids it removed and
	/// every id whose stored rows it rewrote.
	async fn merge_events_by_name_once(&self, aspect_id: &AspectId) -> Result<(Vec<EventID>, Vec<EventID>)> {
		let db = self.get_unprocessed_events_db(aspect_id).await?;
		let db_path = self.get_unprocessed_events_db_path(aspect_id).await?;
		let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
		drop(db);
		match Self::merge_event_rows(&conn, aspect_id).await {
			Ok(outcome) => {
				commit_queue_write(&conn, "Merging fragmented events").await?;
				Ok(outcome)
			}
			Err(e) => {
				Self::rollback_after_error(&conn).await;
				Err(e)
			}
		}
	}

	async fn merge_event_rows(conn: &Connection, aspect_id: &AspectId) -> Result<(Vec<EventID>, Vec<EventID>)> {
		// Every event row, grouped by name, and every manifestation row, by event.
		let mut by_name: std::collections::BTreeMap<String, Vec<(String, EventRow)>> = std::collections::BTreeMap::new();
		let mut rows = conn.as_ref().query("SELECT id, name, description, created_at FROM events", turso::params![]).await.map_err(|e| queue_write_error("Failed to read events", &e))?;
		while let Some(row) = rows.next().await.map_err(|e| queue_write_error("Failed to read event row", &e))? {
			let text = |i: usize| -> Result<String> { Ok(row.get_value(i)?.as_text().cloned().unwrap_or_default()) };
			let created_at = row.get_value(3)?.as_integer().copied().unwrap_or_default();
			let (id, name, description) = (text(0)?, text(1)?, text(2)?);
			by_name.entry(name.clone()).or_default().push((id, (name, description, created_at)));
		}
		drop(rows);
		let mut spans: std::collections::HashMap<String, Vec<(String, Span)>> = std::collections::HashMap::new();
		let mut rows = conn.as_ref().query("SELECT id, event_id, dataset_id, start_timestamp, end_timestamp FROM event_manifestations", turso::params![]).await.map_err(|e| queue_write_error("Failed to read event manifestations", &e))?;
		while let Some(row) = rows.next().await.map_err(|e| queue_write_error("Failed to read event manifestation row", &e))? {
			let id = row.get_value(0)?.as_text().cloned().unwrap_or_default();
			let event_id = row.get_value(1)?.as_text().cloned().unwrap_or_default();
			spans.entry(event_id).or_default().push((id, span_of(&row, 2)?));
		}
		drop(rows);

		let mut removed = Vec::new();
		let mut touched = Vec::new();
		for (name, rows) in by_name {
			let mut ids: Vec<&String> = rows.iter().map(|(id, _)| id).collect();
			ids.sort();
			ids.dedup();
			let held: Vec<&(String, Span)> = ids.iter().flat_map(|id| spans.get(*id).into_iter().flatten()).collect();
			// Every occurrence once (see [`crate::fold_spans`]): repeats of a span, a
			// manifestation stored again with a later end, and one found again a fraction of a
			// grid step away all fold into their union, under the id of the earliest.
			let folded = crate::fold_spans(held.iter().map(|(id, (dataset, start, end))| (dataset.clone(), *start, *end, id.clone())).collect());
			let widened = folded.iter().any(|(dataset, start, end, id)| !held.iter().any(|(held_id, span)| held_id == id && *span == (dataset.clone(), *start, *end)));
			let fragmented = ids.len() > 1;
			if !fragmented && rows.len() == 1 && folded.len() == held.len() && !widened {
				continue; // One row, every occurrence once: nothing to merge.
			}
			// One event under its stable id when several ids share the name; the one id otherwise.
			let target = if fragmented { EventID::for_name(aspect_id.as_uuid(), &name) } else { EventID::from_uuid(uuid::Uuid::parse_str(ids[0]).map_err(|e| anyhow::anyhow!("Invalid event id {}: {e}", ids[0]))?) };
			let description = rows.iter().map(|(_, (_, d, _))| d.as_str()).find(|d| !d.is_empty()).unwrap_or_default().to_string();
			let created_at = rows.iter().map(|(_, (_, _, c))| *c).min().unwrap_or_default();
			// Each occurrence under the first id seen for it, or its stable id when re-keyed.
			let mut kept: Vec<(String, Span)> = Vec::with_capacity(folded.len());
			for (dataset, start, end, id) in folded {
				let id = if fragmented {
					let dataset_uuid = uuid::Uuid::parse_str(&dataset).map_err(|e| anyhow::anyhow!("Invalid dataset id {dataset}: {e}"))?;
					let start_at = chrono::DateTime::from_timestamp_millis(start).ok_or_else(|| anyhow::anyhow!("Invalid manifestation start {start}"))?;
					crate::ManifestationId::for_span(&target, dataset_uuid, start_at).to_uuid().to_string()
				} else {
					id
				};
				kept.push((id, (dataset, start, end)));
			}

			for id in &ids {
				conn.as_ref().execute("DELETE FROM event_manifestations WHERE event_id = ?", turso::params![(*id).clone()]).await.map_err(|e| queue_write_error("Failed to delete event manifestations", &e))?;
				conn.as_ref().execute("DELETE FROM events WHERE id = ?", turso::params![(*id).clone()]).await.map_err(|e| queue_write_error("Failed to delete event", &e))?;
			}
			let target_text = target.to_uuid().to_string();
			conn.as_ref().execute("INSERT INTO events (id, name, description, created_at) VALUES (?, ?, ?, ?)", turso::params![target_text.clone(), name.clone(), description, created_at]).await.map_err(|e| queue_write_error("Failed to insert merged event", &e))?;
			for (id, (dataset, start, end)) in kept {
				conn.as_ref().execute("INSERT INTO event_manifestations (id, event_id, dataset_id, start_timestamp, end_timestamp) VALUES (?, ?, ?, ?, ?)", turso::params![id, target_text.clone(), dataset, start, end]).await.map_err(|e| queue_write_error("Failed to insert merged event manifestation", &e))?;
			}
			for id in ids {
				let id = EventID::from_uuid(uuid::Uuid::parse_str(id).map_err(|e| anyhow::anyhow!("Invalid event id {id}: {e}"))?);
				if id != target {
					removed.push(id.clone());
				}
				touched.push(id);
			}
			touched.push(target);
		}
		Ok((removed, touched))
	}
}

/// The `(dataset_id, start, end)` span in columns `first..first + 3` of a manifestation row.
fn span_of(row: &turso::Row, first: usize) -> Result<Span> {
	let dataset = row.get_value(first)?.as_text().cloned().ok_or_else(|| anyhow::anyhow!("Manifestation dataset id is not text"))?;
	let start = row.get_value(first + 1)?.as_integer().copied().ok_or_else(|| anyhow::anyhow!("Manifestation start is not an integer"))?;
	let end = row.get_value(first + 2)?.as_integer().copied().ok_or_else(|| anyhow::anyhow!("Manifestation end is not an integer"))?;
	Ok((dataset, start, end))
}

/// What a dictionary file holds for one pattern a save writes, read in the save's
/// transaction by [`Database::read_stored_pattern_rows`].
#[derive(Default)]
struct StoredPatternRows {
	/// `patterns` rows with the id.
	pattern_rows: usize,
	/// The first `patterns` row's values after the id, `None` when one is not text.
	values: Option<[String; 7]>,
	/// Whether legacy per-occurrence rows name the id.
	legacy_occurrences: bool,
	/// `pattern_occurrence_blobs` rows with the id.
	blob_rows: usize,
	/// Whether the one occurrence list holds exactly the in-memory log.
	blob_equal: bool,
	/// The `relative_index` of each stored relative row, in no order.
	relative_indexes: Vec<i64>,
	/// Stored indexes the in-memory pattern also has whose value differs from it.
	relatives_differing: Vec<i64>,
	/// Whether a relative row has an index that is not an integer.
	relatives_irregular: bool,
}

/// What a save did to one pattern.
enum PatternSave {
	/// The id was not stored; its rows were inserted.
	Inserted,
	/// Rows were updated, inserted or deleted in place; its `patterns` row kept its place.
	Updated,
	/// Its rows were deleted and inserted again, so it moved to the end of the file.
	Rewritten,
	/// Nothing differed.
	Unchanged,
}

/// What a dictionary save wrote.
#[derive(Default)]
struct SavedPatterns {
	inserted: usize,
	updated: usize,
	/// The ids whose stored copy changed.
	changed: Vec<PatternID>,
	/// The ids whose `patterns` row was inserted, in insert order.
	appended: Vec<PatternID>,
}

impl Database {
	/// Write `patterns` over the stored copies of the same ids in `dictionary_name` for
	/// `aspect_id`, in one transaction. A stored pattern whose id is not in `patterns` is
	/// kept.
	///
	/// This is how a pipeline writes a dictionary back after an extraction run. The
	/// in-memory dictionary is the whole truth (it was loaded from this store, then new
	/// batches were merged into it), so its patterns replace what is stored rather than
	/// being appended. Appending them, as
	/// [`batch_insert_patterns_into_dictionary`](Inputs::batch_insert_patterns_into_dictionary)
	/// does, stores every existing pattern a second time on each run: the `patterns` table
	/// has no unique id, so each run duplicated the dictionary and every duplicate row of
	/// a pattern then loaded all of that pattern's occurrence and relative rows.
	///
	/// Only what differs is written, and a stored row is changed in place rather than
	/// deleted and inserted again. The save first reads what the file holds for the
	/// patterns it writes (by id for a few, one scan of each table for many; no payload
	/// is read unless its count matches), then per pattern:
	///
	/// - an id the file does not hold is inserted (its `patterns` row, its occurrence
	///   list, its relatives);
	/// - a stored id gets an `UPDATE` of each row whose values differ (its `patterns`
	///   row, its occurrence list, a relative at an index both hold), an `INSERT` of a
	///   relative it gained and a `DELETE` of the ones it lost; when any of its rows is
	///   written its `patterns` row is written too, even unchanged, so two concurrent
	///   saves of the id conflict rather than both adding rows. An unchanged pattern is
	///   not written;
	/// - a stored id whose occurrences are still in the legacy per-occurrence rows has
	///   them deleted and its list inserted as one blob (a one-time migration);
	/// - a stored id whose rows are not in the one-row-per-key shape a save writes (two
	///   `patterns` rows, two occurrence lists, a repeated or missing relative index, or
	///   rows of an id with no `patterns` row) has those rows deleted and written again.
	///
	/// Deleting and inserting the same key in one MVCC transaction is what this avoids:
	/// every index seek of an insert walks over the entries the transaction deleted, so
	/// re-saving a whole dictionary that way cost the square of its size. An `UPDATE` of
	/// columns no index holds does not touch the indexes.
	///
	/// An id `patterns` names twice is saved once, as its first copy (as
	/// [`Dictionary::restore_patterns`](crate::Dictionary::restore_patterns) keeps the
	/// first), and the cached list is then dropped for a read to rebuild.
	///
	/// # Errors
	///
	/// When the dictionary name cannot name a file, its database cannot be opened, or a
	/// statement fails (the transaction is rolled back and the stored dictionary kept).
	pub async fn replace_dictionary_patterns(&self, aspect_id: &AspectId, dictionary_name: &str, patterns: &[Pattern]) -> Result<TxId> {
		let list_key = Self::dictionary_patterns_cache_key(aspect_id, dictionary_name);
		// The cached list and its generation, taken before the transaction. The list is
		// what the file holds, so a saved pattern equal to its cached copy is already
		// stored as it is and is not even compared with the file.
		let before = {
			let cache = self.cache.lock().await;
			let generation = cache.generation(&list_key).await;
			let list = cache.get::<std::sync::Arc<[Pattern]>>(&list_key).await;
			drop(cache);
			list.map(|list| (generation, list))
		};
		// Each id once, its first copy.
		let mut seen = std::collections::HashSet::with_capacity(patterns.len());
		let current: Vec<&Pattern> = patterns.iter().filter(|p| seen.insert(p.id())).collect();
		drop(seen);
		let unique = current.len() == patterns.len();
		let candidates: Vec<&Pattern> = match &before {
			Some((_, stored)) => {
				let stored: std::collections::HashMap<PatternID, &Pattern> = stored.iter().map(|p| (p.id(), p)).collect();
				current.iter().copied().filter(|p| stored.get(&p.id()) != Some(p)).collect()
			}
			None => current.clone(),
		};
		let candidate_list = candidates.as_slice();
		let saving = current.len();
		let (tx_id, saved) = legacy_metadata_write(async move {
			let tx_id = TxId::new();
			let aspect = self.get_aspect(aspect_id).await?;
			let db_name = &self.name;
			let db_path = Self::aspect_dictionaries_db_path(db_name.as_str(), aspect.subject_name(), aspect.name(), dictionary_name)?;
			drop(aspect);
			let (db, was_new) = Self::get_or_create_turso_database(&db_path).await?;
			if was_new {
				// The first open in this process: a file from before the pattern id indexes
				// gets them here, before the lookups below rely on them.
				Aspect::ensure_dictionary_tables(&db).await?;
				Self::mark_wireframed(&db_path);
			}
			let conn = Self::begin_concurrent(&db, db_name, Some(self.cache.clone())).await?;

			let result = async {
				let stored = Self::read_stored_pattern_rows(&conn, candidate_list).await?;
				let mut saved = SavedPatterns::default();
				for (pattern, stored) in candidate_list.iter().copied().zip(stored) {
					match Self::save_pattern(&conn, pattern, &stored).await? {
						PatternSave::Inserted => {
							saved.inserted += 1;
							saved.appended.push(pattern.id());
						}
						PatternSave::Rewritten => {
							saved.updated += 1;
							saved.appended.push(pattern.id());
						}
						PatternSave::Updated => saved.updated += 1,
						PatternSave::Unchanged => continue,
					}
					saved.changed.push(pattern.id());
				}
				Ok::<SavedPatterns, anyhow::Error>(saved)
			}
			.await;
			let saved = match result {
				Ok(saved) => saved,
				Err(e) => {
					tracing::warn!("Failed to replace dictionary '{dictionary_name}' for aspect {aspect_id}: {e}");
					Self::rollback_after_error(&conn).await;
					return Err(e);
				}
			};
			Self::commit_concurrent(&conn).await?;
			let unchanged = saving - saved.inserted - saved.updated;
			let log = format!("Replaced dictionary '{dictionary_name}' for aspect {aspect_id} with {} patterns ({} inserted, {} updated, {unchanged} unchanged)", patterns.len(), saved.inserted, saved.updated);
			let _ = self.record_transaction(&log).await?;
			Ok((tx_id, saved))
		})
		.await?;
		drop(candidates);

		// Readers cache the dictionary and each pattern; what they hold is now stale. The
		// list is replaced by what the file now holds rather than dropped: a pipeline saves
		// its dictionary on every run and reads it on the next, so a dropped list cost a read
		// of the whole file per run, quadratic over a dictionary's life.
		let after = before.filter(|_| unique).map(|(generation, list)| (generation, Self::cached_after_save(&list, &current, &saved.appended)));
		let cache = self.cache.lock().await;
		if let Some((generation, after)) = after {
			cache.replace_if_generation(&list_key, generation, after).await;
		} else {
			cache.invalidate_generation(&list_key).await;
		}
		for id in &saved.changed {
			cache.invalidate(&format!("pattern_{}", id.as_uuid())).await;
		}
		drop(cache);
		drop(current);
		Ok(tx_id)
	}

	/// What the dictionary file `conn` is open on holds for each of `patterns` (no id
	/// twice), in their order, read in `conn`'s transaction. A few patterns are looked up
	/// by id through the pattern id indexes, so a small save costs what it writes, not the
	/// size of the file; past [`POINT_LOOKUP_MAX`] patterns each table is scanned once
	/// instead (rows of other ids skipped). No payload is read by the scans: an occurrence
	/// list is fetched by id, and only when its codec and count already match, to compare
	/// it with the in-memory log. Relatives are compared as they are read, none kept.
	async fn read_stored_pattern_rows(conn: &Connection, patterns: &[&Pattern]) -> Result<Vec<StoredPatternRows>> {
		/// Above this many patterns a scan of each table is cheaper than a lookup per id.
		const POINT_LOOKUP_MAX: usize = 256;
		let failed = |what: &str, e: turso::Error| anyhow::anyhow!("Failed to {what}: {e}");
		let index: std::collections::HashMap<String, usize> = patterns.iter().enumerate().map(|(i, p)| (p.id().to_string(), i)).collect();
		let mut stored: Vec<StoredPatternRows> = patterns.iter().map(|_| StoredPatternRows::default()).collect();
		if patterns.is_empty() {
			return Ok(stored);
		}
		let text = |row: &turso::Row, i: usize| -> Result<Option<String>> { Ok(row.get_value(i)?.as_text().cloned()) };
		let point = patterns.len() <= POINT_LOOKUP_MAX;
		// The statements that read `columns` of `table` for the ids: one per id, or one scan.
		let queries = |columns: &str, table: &str, key: &str| -> Vec<(String, Vec<turso::Value>)> {
			if point {
				let sql = format!("SELECT {columns} FROM {table} WHERE {key} = ?");
				patterns.iter().map(|p| (sql.clone(), vec![turso::Value::Text(p.id().to_string())])).collect()
			} else {
				vec![(format!("SELECT {columns} FROM {table}"), Vec::new())]
			}
		};

		for (sql, params) in queries("id, sum_value, abs_sum_value, max_value, min_value, abs_max_value, avg_value, abs_avg_value", "patterns", "id") {
			let mut rows = conn.as_ref().query(&sql, turso::params_from_iter(params)).await.map_err(|e| failed("read stored patterns", e))?;
			while let Some(row) = rows.next().await.map_err(|e| failed("read a stored pattern", e))? {
				let Some(&i) = text(&row, 0)?.and_then(|id| index.get(&id)) else { continue };
				let s = &mut stored[i];
				s.pattern_rows += 1;
				if s.pattern_rows == 1 {
					let mut values: [String; 7] = Default::default();
					let mut complete = true;
					for (k, slot) in values.iter_mut().enumerate() {
						match text(&row, k + 1)? {
							Some(t) => *slot = t,
							None => complete = false,
						}
					}
					s.values = complete.then_some(values);
				}
			}
		}

		let legacy = if point { queries("pattern_id", "pattern_occurrences", "pattern_id").into_iter().map(|(sql, params)| (format!("{sql} LIMIT 1"), params)).collect() } else { vec![("SELECT DISTINCT pattern_id FROM pattern_occurrences".to_string(), Vec::new())] };
		for (sql, params) in legacy {
			let mut rows = conn.as_ref().query(&sql, turso::params_from_iter(params)).await.map_err(|e| failed("read stored occurrence rows", e))?;
			while let Some(row) = rows.next().await.map_err(|e| failed("read a stored occurrence row", e))? {
				if let Some(&i) = text(&row, 0)?.and_then(|id| index.get(&id)) {
					stored[i].legacy_occurrences = true;
				}
			}
		}

		// Codec and count first, no payload. A count equal to the stored one does not prove
		// the same list (another writer may have saved a different log of the same length
		// since this one was read), so a matching list's payload is then fetched and compared.
		let mut count_matches = vec![false; patterns.len()];
		for (sql, params) in queries("pattern_id, codec, occurrence_count", "pattern_occurrence_blobs", "pattern_id") {
			let mut rows = conn.as_ref().query(&sql, turso::params_from_iter(params)).await.map_err(|e| failed("read stored occurrence lists", e))?;
			while let Some(row) = rows.next().await.map_err(|e| failed("read a stored occurrence list", e))? {
				let Some(&i) = text(&row, 0)?.and_then(|id| index.get(&id)) else { continue };
				stored[i].blob_rows += 1;
				let codec = row.get_value(1)?.as_integer().copied();
				let count = row.get_value(2)?.as_integer().copied();
				count_matches[i] = codec == Some(crate::types::occurrence_codec::CODEC_V1) && count.and_then(|c| usize::try_from(c).ok()) == Some(patterns[i].occurrence_count());
			}
		}
		for (i, pattern) in patterns.iter().enumerate() {
			if stored[i].blob_rows != 1 || !count_matches[i] {
				continue;
			}
			let mut rows = conn.as_ref().query("SELECT payload FROM pattern_occurrence_blobs WHERE pattern_id = ?", turso::params![pattern.id().to_string()]).await.map_err(|e| failed("read a stored occurrence list", e))?;
			if let Some(row) = rows.next().await.map_err(|e| failed("read a stored occurrence list", e))? {
				stored[i].blob_equal = row.get_value(0)?.as_blob().is_some_and(|payload| pattern.occurrence_log().encode().is_ok_and(|mine| *payload == mine));
			}
		}

		for (sql, params) in queries("pattern_id, relative_index, relative_value", "pattern_relatives", "pattern_id") {
			let mut rows = conn.as_ref().query(&sql, turso::params_from_iter(params)).await.map_err(|e| failed("read stored relatives", e))?;
			while let Some(row) = rows.next().await.map_err(|e| failed("read a stored relative", e))? {
				let Some(&i) = text(&row, 0)?.and_then(|id| index.get(&id)) else { continue };
				let s = &mut stored[i];
				let Some(relative_index) = row.get_value(1)?.as_integer().copied() else {
					// Not an index a load can place: the relatives are written again.
					s.relatives_irregular = true;
					continue;
				};
				s.relative_indexes.push(relative_index);
				let mine = usize::try_from(relative_index).ok().and_then(|k| patterns[i].relatives().get(k));
				if let Some(mine) = mine {
					if text(&row, 2)?.as_deref() != Some(serde_json::to_string(mine)?.as_str()) {
						s.relatives_differing.push(relative_index);
					}
				}
			}
		}
		Ok(stored)
	}

	/// Write `pattern` over what the file holds for its id (`stored`), as
	/// [`replace_dictionary_patterns`](Self::replace_dictionary_patterns) describes.
	async fn save_pattern(conn: &Connection, pattern: &Pattern, stored: &StoredPatternRows) -> Result<PatternSave> {
		const INSERT_BLOB: &str = "INSERT INTO pattern_occurrence_blobs (codec, occurrence_count, payload, pattern_id) VALUES (?, ?, ?, ?)";
		const INSERT_RELATIVE: &str = "INSERT INTO pattern_relatives (relative_value, pattern_id, relative_index) VALUES (?, ?, ?)";
		let id = pattern.id().to_string();
		let exec = |sql: &'static str, params: Vec<turso::Value>| {
			let id = &id;
			async move { conn.as_ref().execute(sql, turso::params_from_iter(params)).await.map(drop).map_err(|e| anyhow::anyhow!("Failed to save pattern '{id}' ({sql}): {e}")) }
		};
		let text = |s: &str| turso::Value::Text(s.to_string());
		let blob = || -> Result<Vec<turso::Value>> {
			let count = i64::try_from(pattern.occurrence_count()).map_err(|_| anyhow::anyhow!("Occurrence count too large for i64"))?;
			Ok(vec![turso::Value::Integer(crate::types::occurrence_codec::CODEC_V1), turso::Value::Integer(count), turso::Value::Blob(pattern.occurrence_log().encode()?), text(&id)])
		};
		let relative = |index: usize| -> Result<Vec<turso::Value>> {
			let relative_index = i64::try_from(index).map_err(|_| anyhow::anyhow!("Relative index too large for i64"))?;
			Ok(vec![turso::Value::Text(serde_json::to_string(&pattern.relatives()[index])?), text(&id), turso::Value::Integer(relative_index)])
		};
		let values = Self::pattern_row_values(pattern);
		let has_occurrences = pattern.occurrence_count() > 0;

		// Rows outside the shape a save writes are deleted and written again. This deletes
		// and re-inserts a key in the transaction, so it is kept to these rare patterns.
		let orphans = stored.legacy_occurrences || stored.blob_rows > 0 || !stored.relative_indexes.is_empty() || stored.relatives_irregular;
		if stored.pattern_rows != 1 {
			if stored.pattern_rows > 1 || orphans {
				for sql in ["DELETE FROM pattern_relatives WHERE pattern_id = ?", "DELETE FROM pattern_occurrences WHERE pattern_id = ?", "DELETE FROM pattern_occurrence_blobs WHERE pattern_id = ?", "DELETE FROM patterns WHERE id = ?"] {
					exec(sql, vec![text(&id)]).await?;
				}
			}
			let mut row = vec![text(&id)];
			row.extend(values.iter().map(|v| text(v)));
			exec("INSERT INTO patterns (id, sum_value, abs_sum_value, max_value, min_value, abs_max_value, avg_value, abs_avg_value) VALUES (?, ?, ?, ?, ?, ?, ?, ?)", row).await?;
			if has_occurrences {
				exec(INSERT_BLOB, blob()?).await?;
			}
			for index in 0..pattern.relatives().len() {
				exec(INSERT_RELATIVE, relative(index)?).await?;
			}
			return Ok(if stored.pattern_rows == 0 { PatternSave::Inserted } else { PatternSave::Rewritten });
		}

		// One `patterns` row: it keeps its place, each part is changed in place.
		let mut wrote = stored.values.as_ref() != Some(&values);
		if wrote {
			let mut row: Vec<turso::Value> = values.iter().map(|v| text(v)).collect();
			row.push(text(&id));
			exec("UPDATE patterns SET sum_value = ?, abs_sum_value = ?, max_value = ?, min_value = ?, abs_max_value = ?, avg_value = ?, abs_avg_value = ? WHERE id = ?", row).await?;
		}

		if stored.legacy_occurrences || stored.blob_rows > 1 {
			// Legacy per-occurrence rows (a load reads them before any list), or more than
			// one list: replaced by the one list.
			if stored.legacy_occurrences {
				exec("DELETE FROM pattern_occurrences WHERE pattern_id = ?", vec![text(&id)]).await?;
			}
			if stored.blob_rows > 0 {
				exec("DELETE FROM pattern_occurrence_blobs WHERE pattern_id = ?", vec![text(&id)]).await?;
			}
			if has_occurrences {
				exec(INSERT_BLOB, blob()?).await?;
			}
			wrote = true;
		} else if stored.blob_rows == 1 {
			if !stored.blob_equal {
				if has_occurrences {
					exec("UPDATE pattern_occurrence_blobs SET codec = ?, occurrence_count = ?, payload = ? WHERE pattern_id = ?", blob()?).await?;
				} else {
					exec("DELETE FROM pattern_occurrence_blobs WHERE pattern_id = ?", vec![text(&id)]).await?;
				}
				wrote = true;
			}
		} else if has_occurrences {
			exec(INSERT_BLOB, blob()?).await?;
			wrote = true;
		}

		// Stored relatives at indexes 0..m, each once, are updated, extended or cut back in
		// place; any other shape is written again.
		let len = pattern.relatives().len();
		let mut indexes = stored.relative_indexes.clone();
		indexes.sort_unstable();
		let regular = !stored.relatives_irregular && indexes.iter().enumerate().all(|(k, &index)| i64::try_from(k).is_ok_and(|k| k == index));
		if regular {
			let m = indexes.len();
			for &index in &stored.relatives_differing {
				exec("UPDATE pattern_relatives SET relative_value = ? WHERE pattern_id = ? AND relative_index = ?", relative(usize::try_from(index)?)?).await?;
				wrote = true;
			}
			for index in m..len {
				exec(INSERT_RELATIVE, relative(index)?).await?;
				wrote = true;
			}
			if m > len {
				exec("DELETE FROM pattern_relatives WHERE pattern_id = ? AND relative_index >= ?", vec![text(&id), turso::Value::Integer(i64::try_from(len)?)]).await?;
				wrote = true;
			}
		} else {
			exec("DELETE FROM pattern_relatives WHERE pattern_id = ?", vec![text(&id)]).await?;
			for index in 0..len {
				exec(INSERT_RELATIVE, relative(index)?).await?;
			}
			wrote = true;
		}
		if wrote && stored.values.as_ref() == Some(&values) {
			// The `patterns` row is written even unchanged, so that two concurrent saves
			// that both add rows to this id (a first occurrence list, more relatives) write
			// a common row and one of them fails with a write-write conflict, as the old
			// delete-and-insert save did. Otherwise both would commit and a load would see
			// the added rows twice. A seek on its id, no index key changed.
			let mut row: Vec<turso::Value> = values.iter().map(|v| text(v)).collect();
			row.push(text(&id));
			exec("UPDATE patterns SET sum_value = ?, abs_sum_value = ?, max_value = ?, min_value = ?, abs_max_value = ?, avg_value = ?, abs_avg_value = ? WHERE id = ?", row).await?;
		}
		Ok(if wrote { PatternSave::Updated } else { PatternSave::Unchanged })
	}

	/// A pattern's `patterns` row values (after its id), as a save writes them.
	fn pattern_row_values(pattern: &Pattern) -> [String; 7] {
		[pattern.sum().to_string(), pattern.abs_sum().to_string(), pattern.max().to_string(), pattern.min().to_string(), pattern.abs_max().to_string(), pattern.avg().to_string(), pattern.abs_avg().to_string()]
	}

	/// The pattern list a dictionary file holds after
	/// [`replace_dictionary_patterns`](Self::replace_dictionary_patterns) saved `current`
	/// (no id twice) over a file that held `stored`, in the order a fresh read returns it
	/// (the order of each id's first `patterns` row): a stored pattern keeps its place,
	/// with its saved copy when `current` has one, unless its `patterns` row was inserted
	/// again; the patterns whose row was inserted (`appended`, in insert order) follow.
	fn cached_after_save(stored: &[Pattern], current: &[&Pattern], appended: &[PatternID]) -> std::sync::Arc<[Pattern]> {
		let by_id: std::collections::HashMap<PatternID, &Pattern> = current.iter().map(|p| (p.id(), *p)).collect();
		let moved: std::collections::HashSet<PatternID> = appended.iter().copied().collect();
		stored.iter().filter(|p| !moved.contains(&p.id())).map(|p| by_id.get(&p.id()).copied().unwrap_or(p)).chain(appended.iter().filter_map(|id| by_id.get(id).copied())).cloned().collect()
	}

	/// The cache key of an aspect's dictionary's pattern list. Every aspect can have a
	/// dictionary of the same name, so the key carries the aspect.
	pub(crate) fn dictionary_patterns_cache_key(aspect_id: &AspectId, dictionary_name: &str) -> String {
		format!("patterns_{aspect_id}_{dictionary_name}")
	}
}

/// Helper methods for dirty region tracking (not part of trait)
impl Database {
	/// A batch's identity for the queue dedupe: its measurements as stored (JSON) and
	/// their MD5, the `batch_hash` column.
	fn batch_identity(batch: &Batch) -> Result<(String, String)> {
		let measurements_json = serde_json::to_string(&batch.measurements).map_err(|e| Error::DatabaseError(format!("Failed to serialize: {e}")))?;
		let batch_hash = format!("{:x}", md5::compute(&measurements_json));
		Ok((measurements_json, batch_hash))
	}

	/// The `batch_hash` a processed batch is stored under: the hash it was queued under,
	/// when it came from the unprocessed queue, so that
	/// [`insert_unprocessed_batch`](Inputs::insert_unprocessed_batch) recognises it. Processing
	/// rewrites the measurements (level transform, analysis), so a hash of the processed
	/// measurements would never match the batch the consumer rebuilds.
	fn processed_batch_hash(batch: &Batch, measurements_json: &str) -> String {
		batch.batch_hash().cloned().unwrap_or_else(|| format!("{:x}", md5::compute(measurements_json)))
	}

	/// Whether the `batches` table of the DB `conn` is open on (the unprocessed or the
	/// processed batches) holds `batch_hash` for `aspect_id`: a point lookup on its
	/// `(aspect_id, batch_hash)` index, read in `conn`'s open transaction if it has one,
	/// else in a statement of its own.
	async fn batch_hash_stored(conn: &turso::Connection, aspect_id: &AspectId, batch_hash: &str) -> Result<bool> {
		let rows = conn.query("SELECT 1 FROM batches WHERE aspect_id = ? AND batch_hash = ? LIMIT 1", turso::params![aspect_id.as_uuid().to_string(), batch_hash.to_string()]).await;
		Self::lookup_found(rows, "batches").await
	}

	/// Whether the processed batches DB `conn` is open on records `batch_hash` as extracted
	/// (`extracted_batches`, which has no `aspect_id` column: the DB belongs to one
	/// aspect): a point lookup on its `batch_hash` index, in a statement of its own.
	async fn batch_hash_extracted(conn: &turso::Connection, batch_hash: &str) -> Result<bool> {
		let rows = conn.query("SELECT 1 FROM extracted_batches WHERE batch_hash = ? LIMIT 1", turso::params![batch_hash.to_string()]).await;
		Self::lookup_found(rows, "extracted_batches").await
	}

	/// Whether a point lookup in `table` found a row.
	async fn lookup_found(rows: std::result::Result<turso::Rows, turso::Error>, table: &str) -> Result<bool> {
		let failed = |e: turso::Error| Error::DatabaseError(format!("Failed to look up batch hash in {table}: {e}"));
		Ok(rows.map_err(failed)?.next().await.map_err(failed)?.is_some())
	}

	/// Whether a batch with `batch_hash` is processed (in the processed batches) or was
	/// extracted (recorded in `extracted_batches` when extraction deleted it), checked in
	/// that order, each in a statement of its own on `processed`.
	async fn processed_or_extracted(processed: &turso::Connection, aspect_id: &AspectId, batch_hash: &str) -> Result<Option<&'static str>> {
		if Self::batch_hash_stored(processed, aspect_id, batch_hash).await? {
			return Ok(Some("processed"));
		}
		Ok(Self::batch_hash_extracted(processed, batch_hash).await?.then_some("extracted"))
	}

	/// Insert `batch` into the unprocessed batches (`db`) unless its
	/// `(aspect_id, batch_hash)` is already queued there, processed, or extracted
	/// (`processed`, a connection to the processed batches DB with no open transaction),
	/// and return whether it was inserted.
	///
	/// The checks follow a batch's way through the tables, each as of when it runs: the
	/// queued check first, inside the insert's transaction, then the processed batches,
	/// then the extracted ones. A batch moves forward by being written to the next table
	/// no later than it is deleted from the previous one (`move_batches_to_processed`
	/// inserts the processed batch before it deletes the queued one;
	/// `remove_extracted_batches` records the hash in the transaction that deletes the
	/// processed batch), so a batch that moves between two checks is still seen by the
	/// later one. Checking in any other order could miss a moving batch in every table.
	async fn queue_batch_unless_known(&self, aspect_id: &AspectId, batch: &Batch, db: &turso::Database, db_path: &str, processed: &turso::Connection) -> Result<bool> {
		legacy_metadata_write(async move {
			let (measurements_json, batch_hash) = Self::batch_identity(batch)?;
			let conn = Self::begin_concurrent(db, db_path, Some(self.cache.clone())).await?;
			let known = match Self::batch_hash_stored(conn.as_ref(), aspect_id, &batch_hash).await {
				Ok(true) => Ok(Some("queued")),
				Ok(false) => Self::processed_or_extracted(processed, aspect_id, &batch_hash).await,
				Err(e) => Err(e),
			};
			match known {
				Ok(None) => {}
				Ok(Some(state)) => {
					let _ = Self::rollback_concurrent(&conn).await;
					tracing::debug!("Batch {} for aspect {aspect_id} is already {state} (hash {batch_hash}); not queuing it again", batch.id());
					return Ok(false);
				}
				Err(e) => {
					let _ = Self::rollback_concurrent(&conn).await;
					return Err(e);
				}
			}
			self.insert_unprocessed_batch_row(&conn, aspect_id, batch, measurements_json, batch_hash).await?;
			Self::commit_concurrent(&conn).await?;
			Ok(true)
		})
		.await
	}

	/// [`queue_batch_unless_known`](Self::queue_batch_unless_known) for every batch of
	/// `batches` in one transaction, returning how many were inserted. Each batch is checked
	/// in the same order, its queued check inside the transaction, so a repeat within
	/// `batches` finds the first one queued.
	async fn queue_batches_unless_known(&self, aspect_id: &AspectId, batches: &[Batch], db: &turso::Database, db_path: &str, processed: &turso::Connection) -> Result<usize> {
		legacy_metadata_write(async move {
			let conn = Self::begin_concurrent(db, db_path, Some(self.cache.clone())).await?;
			let mut inserted = 0usize;
			for batch in batches {
				let queued = async {
					let (measurements_json, batch_hash) = Self::batch_identity(batch)?;
					let known = if Self::batch_hash_stored(conn.as_ref(), aspect_id, &batch_hash).await? { Some("queued") } else { Self::processed_or_extracted(processed, aspect_id, &batch_hash).await? };
					if let Some(state) = known {
						tracing::debug!("Batch {} for aspect {aspect_id} is already {state} (hash {batch_hash}); not queuing it again", batch.id());
						return Ok(false);
					}
					self.insert_unprocessed_batch_row(&conn, aspect_id, batch, measurements_json, batch_hash).await?;
					Ok::<bool, anyhow::Error>(true)
				}
				.await;
				match queued {
					Ok(true) => inserted += 1,
					Ok(false) => {}
					Err(e) => {
						let _ = Self::rollback_concurrent(&conn).await;
						return Err(e);
					}
				}
			}
			Self::commit_concurrent(&conn).await?;
			Ok(inserted)
		})
		.await
	}

	/// Queue `timestamps` again once their rows are committed (crash-consistency design,
	/// S18).
	///
	/// Ingest queued them before inserting the rows (the write-ahead enqueue), so a queue
	/// consumer that ran in between may have read them, built their windows without the
	/// rows and dequeued them. Enqueuing again re-adds a dequeued timestamp, and moves a
	/// still-queued one's `queued_at` past what that consumer read, so that its dequeue
	/// leaves it (see [`UnbatchedEntry`]); either way the next run batches the rows.
	///
	/// It runs after the rows are committed, so like every post-commit step it is
	/// best-effort and never fails the call (the client would retry it into duplicate
	/// rows). An MVCC write-write conflict with a consumer dequeuing the same entries is
	/// retried, as by [`enqueue_retrying`](Self::enqueue_retrying); a failure that outlasts
	/// the retries is logged, and the rows stay covered by the write-ahead entry unless a
	/// consumer dequeued it during this call.
	async fn requeue_committed(&self, aspect_id: &AspectId, timestamps: &[chrono::DateTime<chrono::Utc>]) {
		if let Err(e) = self.enqueue_retrying(aspect_id, timestamps).await {
			tracing::warn!("Could not queue {} committed timestamps of aspect {aspect_id} again; they stay queued unless a batch consumer ran during this ingest: {e}", timestamps.len());
		}
	}

	/// [`batch_capture_measurements`](Inputs::batch_capture_measurements) for a
	/// seal-backed aspect (slice D-S19): the whole call is one ingest transaction in the
	/// seal store under its derived key. `input_measurements` is not empty.
	async fn batch_capture_sealed(&self, aspect_id: &AspectId, dataset_id: &DatasetId, input_measurements: &[InputMeasurement]) -> Result<Vec<TxId>> {
		let (min_new, max_new) = batch_bounds(input_measurements)?;
		let rows: Vec<(i64, bigdecimal::BigDecimal)> = input_measurements.iter().map(|m| (m.timestamp().timestamp_millis(), m.value().clone())).collect();
		let store = self.seal_store().await?;
		let tx_ids = crate::legacy_seal::ingest_batch(&store, aspect_id, dataset_id, &rows).await?;
		drop(store);
		self.forget_cached_earliest_measurement(aspect_id).await;
		if let Err(e) = self.update_aspect_timestamps(aspect_id, min_new, max_new).await {
			tracing::warn!("[batch_capture] Failed to update aspect timestamps for {aspect_id}; the measurements are sealed: {e}");
		}
		Ok(tx_ids)
	}

	/// The bulk `INSERT` of one chunk of measurements and its parameters, `tx_ids[i]`
	/// naming `chunk[i]`.
	fn bulk_insert_statement(chunk: &[InputMeasurement], tx_ids: &[TxId], dataset_id: &DatasetId, dataset_id_str: &str) -> (String, Vec<String>) {
		let placeholder_str = "(?, ?, ?, ?)";
		let mut placeholder_list = String::with_capacity(chunk.len() * (placeholder_str.len() + 2));
		for i in 0..chunk.len() {
			if i > 0 {
				placeholder_list.push_str(", ");
			}
			placeholder_list.push_str(placeholder_str);
		}
		let bulk_sql = format!("INSERT INTO measurements (id, dataset_id, timestamp, value) VALUES {placeholder_list}");
		let mut params: Vec<String> = Vec::with_capacity(chunk.len() * 4);
		for (tx_id, input_measurement) in tx_ids.iter().zip(chunk) {
			let measurement = Measurement::from_input_measurement(dataset_id, input_measurement);
			params.push(tx_id.as_uuid().to_string());
			params.push(dataset_id_str.to_string());
			params.push(measurement.timestamp().timestamp_millis().to_string());
			params.push(measurement.value().to_string());
		}
		(bulk_sql, params)
	}

	/// Enqueue `timestamps`, retrying an MVCC write-write conflict with another write to the
	/// same queue entries (see [`QUEUE_WRITE_ATTEMPTS`]): a consumer's dequeue, or another
	/// ingest queuing the same timestamps. The enqueue is an upsert, so unlike the
	/// `INSERT OR IGNORE` it replaced it writes an entry that is already queued, and such a
	/// conflict would otherwise fail the call. Retrying is safe: a failed attempt wrote
	/// nothing.
	async fn enqueue_retrying(&self, aspect_id: &AspectId, timestamps: &[chrono::DateTime<chrono::Utc>]) -> Result<()> {
		if timestamps.is_empty() {
			return Ok(());
		}
		retry_queue_write("Enqueuing unbatched measurements", || self.enqueue_unbatched_measurements(aspect_id, timestamps)).await?;
		self.maybe_prune_unread_queues();
		Ok(())
	}

	/// One transaction of [`dequeue_unbatched_entries`](Inputs::dequeue_unbatched_entries):
	/// delete each of `entries` that still has the `queued_at` it was read with. A
	/// conflict is returned as an [`Error::TransientMvccError`].
	async fn dequeue_entry_chunk(&self, aspect_id: &AspectId, entries: &[UnbatchedEntry]) -> Result<()> {
		legacy_metadata_write(async move {
			let conn = Self::begin_concurrent(self.metadata(), self.metadata_path(), Some(self.cache.clone())).await?;
			let aspect_id_str = aspect_id.as_uuid().to_string();

			let deleted = async {
				let mut delete = conn.as_ref().prepare("DELETE FROM unbatched_measurements WHERE aspect_id = ? AND data_timestamp = ? AND queued_at = ?").await?;
				for entry in entries {
					delete.execute(turso::params![aspect_id_str.clone(), entry.data_timestamp.timestamp_millis(), entry.queued_at]).await?;
				}
				Ok::<_, turso::Error>(())
			}
			.await;
			if let Err(e) = deleted {
				let _ = Self::rollback_concurrent(&conn).await;
				return Err(queue_write_error("Failed to dequeue unbatched measurements", &e));
			}

			commit_queue_write(&conn, "Failed to dequeue unbatched measurements").await
		})
		.await
	}

	/// INSERT one unprocessed batch row inside `conn`'s open transaction. On error the
	/// transaction is rolled back.
	async fn insert_unprocessed_batch_row(&self, conn: &Connection, aspect_id: &AspectId, batch: &Batch, measurements_json: String, batch_hash: String) -> Result<()> {
		let batch_id = batch.id().to_string();
		// Simple INSERT - no unique constraints with MVCC
		let insert_sql = r"
			INSERT INTO batches (id, aspect_id, database_id, size, resolution, measurements, batch_hash, status, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
		";

		let batch_metadata_size: i64 = match i64::try_from(batch.metadata.size) {
			Ok(size) => size,
			Err(e) => {
				let _ = Self::rollback_concurrent(conn).await;
				return Err(anyhow::anyhow!("Batch size conversion error: {e}"));
			}
		};

		let res = conn.as_ref().execute(insert_sql, turso::params![batch_id.clone(), aspect_id.as_uuid().to_string(), self.id().as_uuid().to_string(), batch_metadata_size, format!("{}", batch.metadata.resolution), measurements_json, batch_hash, "unprocessed", i64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock before epoch").as_millis()).unwrap_or(i64::MAX)]).await;
		if let Err(e) = res {
			tracing::warn!("Failed to insert unprocessed batch {batch_id}: {e}");
			Self::rollback_after_error(conn).await;
			return Err(anyhow::anyhow!("Failed to insert unprocessed batch: {e}"));
		}
		Ok(())
	}

	/// Check if a timestamp falls within a previously compressed range and mark it as dirty if so.
	///
	/// This is called after inserting measurements to track when new data is inserted
	/// into time ranges that have already been compressed. The dirty regions can then
	/// be recompressed to maintain data integrity.
	///
	/// # Arguments
	/// * `aspect_id` - The aspect ID to check
	/// * `timestamp` - The timestamp to check
	///
	/// # Errors
	/// Returns Ok(()) if no error occurs. Errors are logged but not propagated to avoid
	/// breaking the insert flow for this non-critical tracking operation.
	///
	/// # Panics
	///
	/// Panics if the system clock reads before the Unix epoch.
	pub async fn mark_dirty_region_if_needed(&self, aspect_id: &AspectId, timestamp: chrono::DateTime<chrono::Utc>) -> Result<()> {
		legacy_metadata_write(async move {
			let db = self.get_measurement_db(aspect_id).await?;
			let db_path = self.get_measurement_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;

			// Query compression_tier_results to see if timestamp falls within a compressed range
			let mut rows = conn.as_ref().query("SELECT time_range_start, time_range_end FROM compression_tier_results WHERE time_range_start <= ? AND time_range_end >= ? LIMIT 1", turso::params![timestamp.timestamp_millis(), timestamp.timestamp_millis()]).await?;

			let compressed_range = if let Some(row) = rows.next().await? {
				let start_millis = *row.get_value(0)?.as_integer().unwrap_or(&0);
				let end_millis = *row.get_value(1)?.as_integer().unwrap_or(&0);
				Some((start_millis, end_millis))
			} else {
				None
			};

			// Need to commit this read transaction before starting a new write
			Self::commit_concurrent(&conn).await?;

			if let Some((start_millis, end_millis)) = compressed_range {
				// Open a new connection for the write
				let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
				drop(db);

				let now_ms = i64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock before epoch").as_millis()).unwrap_or(i64::MAX);

				// Insert the dirty region
				conn.as_ref().execute("INSERT INTO dirty_regions (region_start, region_end, marked_at, reason) VALUES (?, ?, ?, ?)", turso::params![start_millis, end_millis, now_ms, "New measurement inserted into compressed range".to_string(),]).await?;

				// Update dirty_regions_count in compression_state
				conn.as_ref().execute("UPDATE compression_state SET dirty_regions_count = (SELECT COUNT(*) FROM dirty_regions) WHERE id = 1", turso::params![]).await?;

				Self::commit_concurrent(&conn).await?;

				tracing::debug!(
					aspect_id = %aspect_id,
					timestamp = %timestamp,
					region_start_millis = start_millis,
					region_end_millis = end_millis,
					"Marked dirty region for new measurement in compressed range"
				);
			}

			Ok(())
		})
		.await
	}

	/// Batch check if any timestamps fall within previously compressed ranges and mark them as dirty.
	///
	/// More efficient than calling `mark_dirty_region_if_needed` for each timestamp when
	/// doing bulk inserts.
	///
	/// # Arguments
	/// * `aspect_id` - The aspect ID to check
	/// * `timestamps` - The timestamps to check (should be the min and max of the batch for efficiency)
	///
	/// # Errors
	/// Returns Ok(()) if no error occurs.
	///
	/// # Panics
	///
	/// Panics if the system clock reads before the Unix epoch.
	pub async fn mark_dirty_regions_for_batch(&self, aspect_id: &AspectId, min_timestamp: chrono::DateTime<chrono::Utc>, max_timestamp: chrono::DateTime<chrono::Utc>) -> Result<()> {
		legacy_metadata_write(async move {
			let db = self.get_measurement_db(aspect_id).await?;
			let db_path = self.get_measurement_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;

			// Find all compressed ranges that overlap with the batch range
			let mut rows = conn.as_ref().query("SELECT DISTINCT time_range_start, time_range_end FROM compression_tier_results WHERE time_range_start <= ? AND time_range_end >= ?", turso::params![max_timestamp.timestamp_millis(), min_timestamp.timestamp_millis()]).await?;

			let mut compressed_ranges = Vec::new();
			while let Some(row) = rows.next().await? {
				let start_millis = *row.get_value(0)?.as_integer().unwrap_or(&0);
				let end_millis = *row.get_value(1)?.as_integer().unwrap_or(&0);
				compressed_ranges.push((start_millis, end_millis));
			}

			// Need to commit this read transaction before starting a new write
			Self::commit_concurrent(&conn).await?;

			if !compressed_ranges.is_empty() {
				let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
				drop(db);
				let now_ms = i64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock before epoch").as_millis()).unwrap_or(i64::MAX);

				for (start_millis, end_millis) in &compressed_ranges {
					// Insert the dirty region
					conn.as_ref().execute("INSERT INTO dirty_regions (region_start, region_end, marked_at, reason) VALUES (?, ?, ?, ?)", turso::params![*start_millis, *end_millis, now_ms, "Batch insert overlapped with compressed range".to_string(),]).await?;
				}

				// Update dirty_regions_count in compression_state
				conn.as_ref().execute("UPDATE compression_state SET dirty_regions_count = (SELECT COUNT(*) FROM dirty_regions) WHERE id = 1", turso::params![]).await?;

				Self::commit_concurrent(&conn).await?;

				tracing::debug!(
					aspect_id = %aspect_id,
					dirty_regions_count = compressed_ranges.len(),
					"Marked dirty regions for batch insert overlapping compressed ranges"
				);
			}

			Ok(())
		})
		.await
	}
}

/// A dictionary's registration: its `dictionary_metadata` row and the
/// `dictionary_constraints` and `dictionary_variabilities` rows keyed by its id, all in the
/// dictionary's own `<aspect>/dictionaries/<name>.db`.
impl Database {
	/// Refuse constraints that [`get_dictionary_metadata`](crate::Outputs::get_dictionary_metadata)
	/// could not load back: the step interpolation is stored as the [`Spline`](splimes::Spline)'s
	/// text, and splimes validates it again as it parses it.
	///
	/// # Errors
	///
	/// `Invalid step interpolation for dictionary '<name>': <reason>`, e.g. `invalid polynomial
	/// degree 9: must be between 1 and 8`.
	pub(crate) fn check_dictionary_constraints(dictionary_name: &str, constraints: &DictionaryConstraints) -> Result<()> {
		if let Some(steps) = constraints.steps() {
			steps.interpolation().validate().map_err(|e| anyhow::anyhow!("Invalid step interpolation for dictionary '{dictionary_name}': {e}"))?;
		}
		Ok(())
	}

	/// One attempt of [`register_dictionary_if_absent`](Inputs::register_dictionary_if_absent).
	async fn register_dictionary_if_absent_once(&self, aspect_id: &AspectId, dictionary_name: &str, metadata: &DictionaryMetadata) -> Result<bool> {
		legacy_metadata_write(async move {
			let aspect = self.get_aspect(aspect_id).await?;
			let db_path = Self::aspect_dictionaries_db_path(self.name.as_str(), aspect.subject_name(), aspect.name(), dictionary_name)?;
			drop(aspect);
			let (db, _was_new) = Self::get_or_create_turso_database(&db_path).await?;
			Aspect::ensure_dictionary_tables(&db).await?;
			let conn = Self::begin_concurrent(&db, &self.name, Some(self.cache.clone())).await?;

			// Check again in this transaction: a registration committed since the caller read
			// none is kept. Only rows without constraints are replaced.
			let registered = match Self::has_complete_registration(&conn, dictionary_name).await {
				Ok(true) => Ok(false),
				Ok(false) => Self::replace_dictionary_registration(&conn, &metadata.id, dictionary_name, &metadata.description, &metadata.constraints).await.map(|()| true),
				Err(e) => Err(e),
			};
			let registered = match registered {
				Ok(registered) => registered,
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					let message = format!("Failed to register dictionary '{dictionary_name}': {e}");
					return Err(e.context(message));
				}
			};
			Self::commit_concurrent(&conn).await?;
			if registered {
				self.cache.lock().await.invalidate_generation(&Self::dictionary_metadata_cache_key(aspect_id, dictionary_name)).await;
				let log = format!("Registered dictionary '{dictionary_name}' for aspect {aspect_id}");
				let _ = self.record_transaction(&log).await?;
			}
			Ok(registered)
		})
		.await
	}

	/// Whether `name` has a complete registration, a `dictionary_metadata` row with a
	/// `dictionary_constraints` row, on `conn`, a transaction on the dictionary's database.
	/// Whether its stored values parse does not matter here.
	///
	/// # Errors
	///
	/// A failed query.
	pub(crate) async fn has_complete_registration(conn: &Connection, name: &str) -> Result<bool> {
		let mut rows = conn.as_ref().query("SELECT 1 FROM dictionary_metadata m JOIN dictionary_constraints c ON c.dictionary_id = m.id WHERE m.name = ? LIMIT 1", turso::params![name]).await?;
		Ok(rows.next().await?.is_some())
	}

	/// Write `name`'s registration on `conn`, a `BEGIN CONCURRENT` transaction on the
	/// dictionary's database that the caller commits, or rolls back on an error.
	///
	/// The tables have no unique constraint (no indexes under MVCC), so this keeps a name to
	/// one registration itself: it deletes every metadata row with that name, and the
	/// constraints and variabilities of each, before it inserts the new ones. A dictionary
	/// without steps stores `NULL` in both step columns. Variabilities are stored one row
	/// each, in order; an empty list stores none, and so reads back as `None`.
	///
	/// # Errors
	///
	/// The first statement that fails.
	pub(crate) async fn replace_dictionary_registration(conn: &Connection, id: &DictionaryId, name: &str, description: &str, constraints: &DictionaryConstraints) -> Result<()> {
		let mut replaced = Vec::new();
		let mut rows = conn.as_ref().query("SELECT id FROM dictionary_metadata WHERE name = ?", turso::params![name]).await?;
		while let Some(row) = rows.next().await? {
			replaced.push(row.get_value(0)?.as_text().ok_or_else(|| Error::DatabaseError("Dictionary ID is not text".to_string()))?.clone());
		}
		drop(rows);
		for old_id in replaced {
			conn.as_ref().execute("DELETE FROM dictionary_constraints WHERE dictionary_id = ?", turso::params![old_id.as_str()]).await?;
			conn.as_ref().execute("DELETE FROM dictionary_variabilities WHERE dictionary_id = ?", turso::params![old_id.as_str()]).await?;
		}
		conn.as_ref().execute("DELETE FROM dictionary_metadata WHERE name = ?", turso::params![name]).await?;

		let id = id.as_uuid().to_string();
		conn.as_ref().execute("INSERT INTO dictionary_metadata (id, name, description, created_at) VALUES (?, ?, ?, ?)", turso::params![id.as_str(), name, description, i64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock before epoch").as_millis()).unwrap_or(i64::MAX)]).await?;

		let steps_count = constraints.steps().as_ref().map(|s| s.count().to_string());
		let steps_interpolation = constraints.steps().as_ref().map(|s| s.interpolation().to_string());
		conn.as_ref().execute("INSERT INTO dictionary_constraints (dictionary_id, steps_count, steps_interpolation) VALUES (?, ?, ?)", turso::params![id.as_str(), steps_count, steps_interpolation]).await?;

		for variability in constraints.variabilities().iter().flatten() {
			conn.as_ref().execute("INSERT INTO dictionary_variabilities (dictionary_id, variability_type, variability_value) VALUES (?, ?, ?)", turso::params![id.as_str(), variability.kind(), variability.variability().value().to_string()]).await?;
		}
		Ok(())
	}
}

/// How long [`retry_once_if_transient`] waits before its second attempt, in milliseconds:
/// a random delay in this range, like `begin_concurrent`'s first backoff.
const RETRY_DELAY_MS: std::ops::RangeInclusive<u64> = 10..=50;

/// Run `attempt`, and once more if it fails with a transient MVCC error
/// ([`is_transient_mvcc_error`]): a write-write conflict or a stale snapshot, after which
/// the transaction is gone and a new one can succeed. The second attempt's result is
/// returned as it is.
///
/// It waits a short random delay ([`RETRY_DELAY_MS`]) first. A write-write conflict also
/// fires against another transaction's uncommitted write, and a second attempt made at
/// once, while that writer is still open, would most likely conflict again; after the
/// delay it usually sees the winner's commit (and `register_dictionary_if_absent` then
/// finds its registration).
async fn retry_once_if_transient<T, F, Fut>(dictionary_name: &str, mut attempt: F) -> Result<T>
where
	F: FnMut() -> Fut + Send,
	Fut: Future<Output = Result<T>> + Send,
	T: Send,
{
	match attempt().await {
		Err(e) if is_transient_mvcc_error(&e) => {
			tracing::debug!(error = %e, dictionary = dictionary_name, "Registering the dictionary conflicted with another write; trying once more");
			tokio::time::sleep(std::time::Duration::from_millis(fastrand::u64(RETRY_DELAY_MS))).await;
			attempt().await
		}
		result => result,
	}
}

#[cfg(test)]
mod tests {
	use std::sync::atomic::{AtomicUsize, Ordering};

	use super::*;

	#[test]
	fn the_bounds_of_an_empty_batch_are_a_typed_error_not_a_panic() {
		let err = batch_bounds(&[]).expect_err("an empty batch has no bounds to take");
		assert!(err.to_string().contains("0 measurements"), "the error names the count it was given: {err}");
	}

	#[test]
	fn the_bounds_are_the_oldest_and_newest_rows_whatever_the_order() {
		let at = |secs: i64| InputMeasurement::new(chrono::DateTime::from_timestamp(secs, 0).expect("in range"), bigdecimal::BigDecimal::from(1));
		let (oldest, newest) = batch_bounds(&[at(30), at(10), at(20)]).expect("a non-empty batch has bounds");
		assert_eq!(oldest.timestamp(), 10, "the oldest is not the first row's timestamp");
		assert_eq!(newest.timestamp(), 30, "the newest is not the last row's timestamp");
	}

	#[tokio::test]
	async fn a_legacy_metadata_write_runs_inside_the_control_plane_write_scope() {
		let seen = crate::types::exec::OBSERVED_SCOPES
			.scope(std::cell::RefCell::new(Vec::new()), async {
				legacy_metadata_write(async {
					assert!(crate::exec::in_control_plane_write(), "the wrapped write runs inside the scope");
				})
				.await;
				assert!(!crate::exec::in_control_plane_write(), "the scope ends with the write");
				crate::types::exec::OBSERVED_SCOPES.with(|seen| seen.borrow().clone())
			})
			.await;
		assert_eq!(seen, vec![true], "the wrapped write recorded exactly one in-scope observation");
	}

	fn conflict() -> anyhow::Error {
		anyhow::Error::new(turso::Error::Error("Write-write conflict".to_string())).context("Failed to register dictionary 'd': Write-write conflict")
	}

	#[tokio::test]
	async fn a_transient_failure_is_tried_once_more_after_a_delay() {
		let attempts = AtomicUsize::new(0);
		let started = std::time::Instant::now();
		let result = retry_once_if_transient("d", || async {
			if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
				Err(conflict())
			} else {
				Ok(true)
			}
		})
		.await;
		assert!(result.expect("the second attempt succeeds"));
		assert_eq!(attempts.load(Ordering::SeqCst), 2);
		assert!(started.elapsed() >= std::time::Duration::from_millis(*RETRY_DELAY_MS.start()), "it waited before trying again: {:?}", started.elapsed());
	}

	#[tokio::test]
	async fn only_once_and_only_for_a_transient_failure() {
		let attempts = AtomicUsize::new(0);
		let err = retry_once_if_transient("d", || async {
			attempts.fetch_add(1, Ordering::SeqCst);
			Err::<bool, _>(conflict())
		})
		.await
		.expect_err("still conflicting");
		assert!(is_transient_mvcc_error(&err), "the second conflict is returned: {err:#}");
		assert_eq!(attempts.load(Ordering::SeqCst), 2, "tried twice, not more");

		let attempts = AtomicUsize::new(0);
		retry_once_if_transient("d", || async {
			attempts.fetch_add(1, Ordering::SeqCst);
			Err::<bool, _>(anyhow::anyhow!("no such table: dictionary_metadata"))
		})
		.await
		.expect_err("not transient");
		assert_eq!(attempts.load(Ordering::SeqCst), 1, "a failure that is not transient is not retried");
	}

	/// `WEFT_EXTRACTED_BATCH_RETENTION_SECS` takes a positive whole number of seconds;
	/// anything else keeps the default, so a typo cannot switch the record off (or make
	/// extraction delete every record as soon as it is written).
	#[test]
	fn the_extracted_batch_retention_is_a_positive_number_of_seconds() {
		assert_eq!(parse_extracted_batch_retention(None), DEFAULT_EXTRACTED_BATCH_RETENTION_SECS);
		assert_eq!(parse_extracted_batch_retention(Some("3600")), 3600);
		assert_eq!(parse_extracted_batch_retention(Some(" 600 ")), 600);
		for invalid in ["", "0", "-5", "1.5", "2d", "forever"] {
			assert_eq!(parse_extracted_batch_retention(Some(invalid)), DEFAULT_EXTRACTED_BATCH_RETENTION_SECS, "{invalid:?}");
		}
	}
}

/// Whether each captured measurement and each correlation insert or update also writes a
/// row to the `transactions` audit log.
///
/// Off unless `WEFT_DATA_AUDIT` is `1`/`true`. The log is never pruned and the metadata
/// database runs under MVCC, which holds its rows in memory, so a row per measurement and
/// per correlation write grew a 1 Hz daemon's RSS without bound (6.3M rows in 3.5 days).
/// Schema, subject, dictionary, event and batch events are still always logged.
pub(crate) fn measurement_audit_enabled() -> bool {
	static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
	let enabled = ENABLED.get_or_init(|| measurement_audit_from(std::env::var("WEFT_DATA_AUDIT").ok().as_deref()));
	*enabled
}

fn measurement_audit_from(raw: Option<&str>) -> bool {
	matches!(raw.map(|v| v.trim().to_ascii_lowercase()).as_deref(), Some("1" | "true" | "yes" | "on"))
}

#[cfg(test)]
mod measurement_audit_tests {
	use super::measurement_audit_from;

	#[test]
	fn measurement_audit_is_opt_in() {
		assert!(!measurement_audit_from(None));
		assert!(!measurement_audit_from(Some("0")));
		assert!(!measurement_audit_from(Some("")));
		assert!(measurement_audit_from(Some("1")));
		assert!(measurement_audit_from(Some(" TRUE ")));
	}
}

/// Aspects whose unbatched queue a consumer in this process has read. Held across a whole
/// [`Database::prune_unread_queues`], and taken by every queue read to mark its aspect.
static QUEUE_CONSUMERS: std::sync::LazyLock<tokio::sync::Mutex<std::collections::HashSet<AspectId>>> = std::sync::LazyLock::new(Default::default);

/// When the last background prune of unread queues started.
static LAST_UNREAD_QUEUE_PRUNE: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// How often a long-running ingest prunes the queues of aspects no pipeline reads, unless
/// `WEFT_UNREAD_PRUNE_SECS` sets another interval.
pub const UNREAD_QUEUE_PRUNE_EVERY: std::time::Duration = std::time::Duration::from_secs(3600);

/// The environment variable that sets, in whole seconds, how often a long-running ingest
/// prunes unread queues. Unset, zero or not a number: [`UNREAD_QUEUE_PRUNE_EVERY`].
const UNREAD_QUEUE_PRUNE_ENV: &str = "WEFT_UNREAD_PRUNE_SECS";

/// The most queue entries one prune transaction deletes. Small, like a dequeue chunk, so a
/// chunk that loses an MVCC conflict to an enqueue retries little, and no transaction holds
/// a large write set.
const UNREAD_PRUNE_CHUNK: usize = 5_000;

/// The unread-queue prune interval, from [`UNREAD_QUEUE_PRUNE_ENV`], read once per process.
fn unread_queue_prune_every() -> std::time::Duration {
	static EVERY: std::sync::OnceLock<std::time::Duration> = std::sync::OnceLock::new();
	*EVERY.get_or_init(|| {
		let raw = std::env::var(UNREAD_QUEUE_PRUNE_ENV).ok();
		let every = parse_unread_queue_prune_every(raw.as_deref());
		if raw.is_some_and(|raw| raw.trim().parse::<u64>().ok() != Some(every.as_secs())) {
			tracing::warn!("{UNREAD_QUEUE_PRUNE_ENV} is not a positive number of seconds; pruning unread queues every {} s", UNREAD_QUEUE_PRUNE_EVERY.as_secs());
		}
		every
	})
}

/// The interval a raw [`UNREAD_QUEUE_PRUNE_ENV`] value sets: a positive whole number of
/// seconds, else the default.
fn parse_unread_queue_prune_every(raw: Option<&str>) -> std::time::Duration {
	raw.and_then(|raw| raw.trim().parse::<u64>().ok()).filter(|&secs| secs > 0).map_or(UNREAD_QUEUE_PRUNE_EVERY, std::time::Duration::from_secs)
}

/// Record that a consumer reads `aspect_id`'s queue. Every queue read calls this before it
/// reads, so [`Database::prune_unread_queues`] never removes entries a consumer relies on.
pub(crate) async fn mark_queue_consumer(aspect_id: &AspectId) {
	QUEUE_CONSUMERS.lock().await.insert(*aspect_id);
}

impl Database {
	/// Remove the metadata rows that grew without bound before 0.3.3, and return how many.
	///
	/// - Per-measurement audit rows, unless `WEFT_DATA_AUDIT` keeps them.
	/// - Queue entries of aspects with no batches whose oldest entry is over a day old. No
	///   consumer has batched them, and its first run, finding an empty queue and no batches,
	///   rebuilds every window from the stored rows, so it needs none of them.
	///
	/// # Errors
	/// Returns an error if a metadata read or delete fails.
	///
	/// # Panics
	///
	/// Panics if the system clock reads before the Unix epoch.
	pub async fn prune_metadata(&self) -> Result<u64> {
		let mut removed = 0;
		if !measurement_audit_enabled() {
			// A bounded transaction at a time: under MVCC one delete of millions of rows
			// held them all in memory at once (9 GB on a 6M-row log).
			loop {
				let n = self.delete_metadata_rows("DELETE FROM transactions WHERE rowid IN (SELECT rowid FROM transactions WHERE message LIKE 'Captured measurement at %' OR message LIKE 'Inserted new measurement at %' OR message LIKE 'Inserted correlation %' OR message LIKE 'Updated correlation %' LIMIT 20000)", turso::params![]).await?;
				removed += n;
				if n == 0 {
					break;
				}
			}
		}
		let aspects: Vec<AspectId> = {
			let conn = Self::begin_concurrent(self.metadata(), self.metadata_path(), Some(self.cache.clone())).await?;
			// Only queues a day old: a consumer that has read a younger one may be about to batch it.
			let stale_before = i64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock before epoch").as_millis()).unwrap_or(i64::MAX) - 86_400_000;
			let mut rows = conn.as_ref().query("SELECT aspect_id FROM unbatched_measurements GROUP BY aspect_id HAVING MIN(queued_at) < ?", turso::params![stale_before]).await?;
			let mut ids = Vec::new();
			while let Some(row) = rows.next().await? {
				let raw: String = row.get(0)?;
				if let Ok(uuid) = uuid::Uuid::parse_str(&raw) {
					ids.push(AspectId::from_uuid(uuid));
				}
			}
			Self::commit_concurrent(&conn).await?;
			ids
		};
		for aspect_id in aspects {
			// An aspect whose rows are gone fails its batch count; leave its entries.
			if matches!(self.queue_has_consumer_from_batches(&aspect_id).await, Ok(false)) {
				loop {
					let n = self.delete_metadata_rows("DELETE FROM unbatched_measurements WHERE rowid IN (SELECT rowid FROM unbatched_measurements WHERE aspect_id = ? LIMIT 20000)", turso::params![aspect_id.as_uuid().to_string()]).await?;
					removed += n;
					if n == 0 {
						break;
					}
				}
			}
		}
		if removed > 0 {
			tracing::info!(removed, "Pruned unbounded metadata rows");
		}
		Ok(removed)
	}

	/// Start a background [`prune_unread_queues`](Self::prune_unread_queues) when the last
	/// one is at least [`unread_queue_prune_every`] old. Called after every enqueue, so a
	/// long-running ingest keeps the queues of aspects nothing reads bounded.
	fn maybe_prune_unread_queues(&self) {
		{
			let mut last = LAST_UNREAD_QUEUE_PRUNE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
			// The first enqueue starts the clock: opening the store already pruned.
			match *last {
				None => {
					*last = Some(std::time::Instant::now());
					return;
				}
				Some(at) if at.elapsed() < unread_queue_prune_every() => return,
				Some(_) => *last = Some(std::time::Instant::now()),
			}
		}
		let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
		let database = self.clone();
		runtime.spawn(async move {
			if let Err(e) = database.prune_unread_queues().await {
				tracing::warn!(error = %e, "Pruning the queues of unread aspects failed; they are retried next interval");
			}
		});
	}

	/// Delete every queue entry of each aspect that no consumer in this process has read and
	/// that has no batches, and return how many were removed.
	///
	/// Ingest queues every capture, because a capture cannot know whether a consumer is
	/// about to start: skipping the queue could lose a row committed during a consumer's
	/// first-run rebuild. For an aspect no pipeline reads, those entries were never drained
	/// (4.9M of them in 3.5 days on a 1 Hz daemon), and the metadata store holds them in
	/// memory. Removing them is safe because a consumer's first run is defined by an empty
	/// queue and no batches, and then rebuilds every window from the stored rows:
	///
	/// - All of an aspect's entries go, never some, so a consumer never sees a partial queue
	///   with no batches and batches only the windows it names.
	/// - The whole prune holds the consumer set's lock, which every queue read takes to mark its
	///   aspect first. A consumer that has read the queue is skipped; one that starts during
	///   the prune waits for it and then finds the queue empty.
	/// - A capture whose entry is removed while its row is still landing queues it again
	///   after the commit, so a consumer that started in between batches it next run.
	///
	/// One process owns a store (the store lock), so there is no consumer elsewhere to race.
	///
	/// # Errors
	/// Returns an error if a metadata read or delete fails.
	pub async fn prune_unread_queues(&self) -> Result<u64> {
		let consumers = QUEUE_CONSUMERS.lock().await;
		let aspects: Vec<AspectId> = {
			let conn = Self::begin_concurrent(self.metadata(), self.metadata_path(), Some(self.cache.clone())).await?;
			let mut rows = conn.as_ref().query("SELECT DISTINCT aspect_id FROM unbatched_measurements", turso::params![]).await?;
			let mut ids = Vec::new();
			while let Some(row) = rows.next().await? {
				let raw: String = row.get(0)?;
				if let Ok(uuid) = uuid::Uuid::parse_str(&raw) {
					ids.push(AspectId::from_uuid(uuid));
				}
			}
			Self::commit_concurrent(&conn).await?;
			ids
		};
		let mut removed = 0;
		let mut failed: Vec<(AspectId, anyhow::Error)> = Vec::new();
		for aspect_id in aspects.into_iter().filter(|aspect| !consumers.contains(aspect)) {
			// An aspect whose rows are gone fails its batch count; leave its entries.
			if matches!(self.queue_has_consumer_from_batches(&aspect_id).await, Ok(false)) {
				// One aspect's failure does not leave the others' backlogs for another
				// interval: every chunk has committed or rolled back by now, so go on.
				let (n, result) = self.delete_all_queue_entries(&aspect_id).await;
				removed += n;
				if let Err(e) = result {
					failed.push((aspect_id, e));
				}
			}
		}
		drop(consumers);
		if removed > 0 {
			tracing::info!(removed, "Pruned the queue entries of aspects no pipeline reads");
		}
		match failed.len() {
			0 => Ok(removed),
			n => {
				let detail: Vec<String> = failed.iter().map(|(aspect, e)| format!("{aspect}: {e:#}")).collect();
				Err(anyhow::anyhow!("Pruning the queues of {n} unread aspects failed after {removed} entries were removed: {}", detail.join("; ")))
			}
		}
	}

	/// Delete `aspect_id`'s queue entries, [`UNREAD_PRUNE_CHUNK`] per transaction,
	/// and return how many were removed and whether it finished. A chunk that loses an MVCC
	/// conflict to an enqueue (ingest re-queues timestamps after their rows commit) is
	/// rolled back and retried on a fresh snapshot, up to [`QUEUE_WRITE_ATTEMPTS`] times.
	async fn delete_all_queue_entries(&self, aspect_id: &AspectId) -> (u64, Result<()>) {
		// Only entries queued before this started: one queued while it runs is a capture
		// that landed after the prune, as if it had come just after, and chasing those
		// would never end under a steady ingest.
		let cut = i64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock before epoch").as_millis()).unwrap_or(i64::MAX);
		let sql = format!("DELETE FROM unbatched_measurements WHERE rowid IN (SELECT rowid FROM unbatched_measurements WHERE aspect_id = ? AND queued_at <= {cut} LIMIT {UNREAD_PRUNE_CHUNK})");
		let aspect = aspect_id.as_uuid().to_string();
		let mut removed = 0;
		loop {
			let mut attempt = 1;
			let n = loop {
				match self.delete_metadata_rows(&sql, turso::params![aspect.clone()]).await {
					Ok(n) => break n,
					Err(e) if attempt < QUEUE_WRITE_ATTEMPTS && is_transient_mvcc_error(&e) => {
						tracing::debug!(%aspect_id, "Pruning an unread queue lost an MVCC conflict (attempt {attempt} of {QUEUE_WRITE_ATTEMPTS}), retrying: {e:#}");
						tokio::time::sleep(queue_write_backoff(attempt)).await;
						attempt += 1;
					}
					Err(e) => return (removed, Err(e)),
				}
			};
			removed += n;
			if n == 0 {
				return (removed, Ok(()));
			}
		}
	}

	async fn queue_has_consumer_from_batches(&self, aspect_id: &AspectId) -> Result<bool> {
		Ok(self.count_unprocessed_batches(aspect_id).await? > 0 || self.count_processed_batches(aspect_id).await? > 0)
	}

	async fn delete_metadata_rows(&self, sql: &str, params: impl turso::IntoParams + Send) -> Result<u64> {
		legacy_metadata_write(async move {
			let conn = Self::begin_concurrent(self.metadata(), self.metadata_path(), Some(self.cache.clone())).await?;
			match conn.as_ref().execute(sql, params).await {
				Ok(n) => {
					Self::commit_concurrent(&conn).await?;
					Ok(n)
				}
				Err(e) => {
					Self::rollback_after_error(&conn).await;
					// Keep the Turso error in the chain, so a conflict reads as transient.
					Err(anyhow::Error::new(e).context("Failed to prune metadata rows"))
				}
			}
		})
		.await
	}

	/// Remove failed batches from the unprocessed queue.
	///
	/// The hash value is read from the stored row (`batch_hash` column), not from the
	/// in-memory struct's `Batch::batch_hash()`: every batch persisted through
	/// `insert_unprocessed_batch` carries a computed hash (see `batch_identity` there),
	/// while the struct field may be `None` for in-memory-constructed batches.
	///
	/// * **Non-NULL hash** — records the hash in `extracted_batches` (tombstone) **and**
	///   deletes the batch from the unprocessed queue, so a future re-queue of the same
	///   window is recognised as a duplicate (crash-consistency design, S18).
	/// * **NULL hash** — deletes the batch from the unprocessed queue without a
	///   tombstone, so the same window **can** be re-reported.
	///
	/// ## Crash window
	///
	/// `extracted_batches` lives in the processed batches DB while the unprocessed queue
	/// is in a different SQLite database, so the two operations cannot share one
	/// transaction. The tombstone is recorded first: if the process crashes between the
	/// INSERT and the DELETE the hash is recorded (the batch is not re-queued by the
	/// dedupe), but the batch row stays in the unprocessed queue — it is skipped on the
	/// next run because the extracted-batch check sees it. A crash the other way (DELETE
	/// first, then crash before the INSERT) is avoided because the delete runs only after
	/// the insert succeeds.
	///
	/// The tombstone transaction also prunes `extracted_batches` records older than the
	/// retention (`WEFT_EXTRACTED_BATCH_RETENTION_SECS`, 48 hours by default).
	///
	/// # Errors
	///
	/// Returns an error if the database query or write fails.
	///
	/// # Panics
	///
	/// Panics if the system clock reads before the Unix epoch.
	pub async fn remove_failed_unprocessed_batches(&self, aspect_id: &AspectId, batch_ids: &[BatchId]) -> Result<()> {
		if batch_ids.is_empty() {
			return Ok(());
		}

		// ── Read the batch_hash from the unprocessed batches DB for each id ──
		let (hashed_ids, hash_map): (Vec<BatchId>, Vec<(BatchId, String)>) = {
			let db = self.get_unprocessed_batches_db(aspect_id).await?;
			let db_path = self.get_unprocessed_batches_db_path(aspect_id).await?;
			let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
			drop(db);

			let mut hashed = Vec::new();
			let mut all_hashes = Vec::new();
			for chunk in batch_ids.chunks(500) {
				let placeholders: Vec<&str> = (0..chunk.len()).map(|_| "?").collect();
				let sql = format!("SELECT id, batch_hash FROM batches WHERE id IN ({})", placeholders.join(", "));
				let params: Vec<String> = chunk.iter().map(std::string::ToString::to_string).collect();
				let mut rows = conn.as_ref().query(&sql, turso::params_from_iter(params)).await.map_err(|e| Error::DatabaseError(format!("Failed to read batch hashes: {e}")))?;
				while let Some(row) = rows.next().await? {
					let id_raw: String = row.get(0).map_err(|e| Error::DatabaseError(format!("Failed to read batch id: {e}")))?;
					let id = BatchId::from_str(&id_raw).map_err(|e| Error::DatabaseError(format!("Failed to parse batch id: {e}")))?;
					let hash_opt: Option<String> = row.get(1).map_err(|e| Error::DatabaseError(format!("Failed to read batch_hash: {e}")))?;
					if let Some(h) = hash_opt {
						hashed.push(id);
						all_hashes.push((id, h));
					}
				}
			}

			let _ = Self::rollback_concurrent(&conn).await;
			(hashed, all_hashes)
		};

		// ── Record tombstones for hashed batches in processed batches DB ──
		if !hashed_ids.is_empty() {
			legacy_metadata_write(async move {
				let db = self.get_processed_batches_db(aspect_id).await?;
				let db_path = self.get_processed_batches_db_path(aspect_id).await?;
				let conn = Self::begin_concurrent(&db, &db_path, Some(self.cache.clone())).await?;
				drop(db);

				let extracted_at = i64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock before epoch").as_millis()).unwrap_or(i64::MAX);
				let expired_before = extracted_at.saturating_sub(extracted_batch_retention_millis());

				let done = async {
					conn.as_ref().execute("DELETE FROM extracted_batches WHERE extracted_at < ?", turso::params![expired_before]).await?;
					for (batch_id, h) in &hash_map {
						conn.as_ref().execute("INSERT INTO extracted_batches (batch_hash, extracted_at) VALUES (?, ?)", turso::params![h.clone(), extracted_at]).await.map_err(|e| Error::DatabaseError(format!("Failed to record tombstone for batch {batch_id}: {e}")))?;
					}
					Ok::<_, anyhow::Error>(())
				}
				.await;
				if let Err(e) = done {
					let _ = Self::rollback_concurrent(&conn).await;
					return Err(e);
				}
				Self::commit_concurrent(&conn).await
			})
			.await?;
		}

		// ── Delete all failed batches from unprocessed ──
		self.bulk_remove_unprocessed_batches(aspect_id, batch_ids).await
	}
}

#[cfg(test)]
mod unread_prune_interval_tests {
	use super::{parse_unread_queue_prune_every, UNREAD_QUEUE_PRUNE_EVERY};

	#[test]
	fn the_unread_prune_interval_takes_positive_seconds_and_defaults_otherwise() {
		assert_eq!(parse_unread_queue_prune_every(None), UNREAD_QUEUE_PRUNE_EVERY);
		assert_eq!(parse_unread_queue_prune_every(Some(" 120 ")), std::time::Duration::from_secs(120));
		for bad in ["0", "", "-5", "1h", "1.5"] {
			assert_eq!(parse_unread_queue_prune_every(Some(bad)), UNREAD_QUEUE_PRUNE_EVERY, "{bad:?} falls back to the default");
		}
	}
}
