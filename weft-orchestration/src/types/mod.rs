pub use weftdb::{Analysis, Batch, BatchDistance, BatchFailureReason, BatchId, BatchedMeasurement, Batches, Correlation, CorrelationID, Correlations, Dictionary, DictionaryConstraints, Distance, ErrVal, Event, EventID, EventName, Events, Manifestation, ManifestationId, MeasurementVector, Occurrence, Pattern, PatternID, Relative, Signal, SignalType, Signals, Steps, Subject, SubjectId, Trend, Variability, VariablilityType};

/// One batch that [`build_processed_batch_queue_with_report`](crate::build_processed_batch_queue_with_report)
/// could not process.
#[derive(Debug, Clone)]
pub struct BatchFailure {
	/// The batch's identifier.
	pub batch_id: BatchId,
	/// The error that `process()` returned.
	pub error: String,
	/// The classified reason (predicate-based, not string-matched).
	pub reason: BatchFailureReason,
}

/// Outcome of running [`build_processed_batch_queue_with_report`](crate::build_processed_batch_queue_with_report).
#[derive(Debug, Clone, Default)]
pub struct BatchProcessReport {
	/// Batches that processed successfully and were moved to processed.
	pub processed: Vec<BatchId>,
	/// Batches that failed to process.
	pub failed: Vec<BatchFailure>,
}
