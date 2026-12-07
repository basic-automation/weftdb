pub use aspect::{Aspect, AspectId};
pub use aspect_catalog::AspectCatalog;
pub use aspect_name::InvalidAspectName;
pub use backup::{check_backup_headroom, count_rows, expected_tables, free_bytes_at, is_complete_backup, is_staging_name, read_restore_intent, remove_empty_sidecars, restore_control_plane, restore_control_plane_with, restore_pipeline_db, restore_store, restore_store_with, retire_backup, scan_rows, snapshot_and_verify, snapshot_pipeline_db, snapshot_with_verify, sweep_backup_staging, sweep_backup_staging_at, user_tables, vacuum_into, verify_snapshot, write_restore_intent, BackupManifest, BackupMode, ManifestAllocator, ManifestFile, ManifestFrame, RestoreIntent, RestoreReport, SnapshotReport, StagingSweep, VerifyMode, WholeStoreRestoreReport, BACKUP_MANIFEST, CONTROL_PLANE_FILES, DELETING_PREFIX, MANIFEST_FORMAT, PARTIAL_PREFIX, PIPELINE_DB_TABLES, RESTORE_DRILL_PREFIX, RESTORE_INTENT_FILE, RESTORING_PREFIX, STAGING_PREFIXES, STAGING_SWEEP_AGE, WHOLE_STORE_MANIFEST_FORMAT};
pub use batches::{
	batched_measurements::{analysis::Analysis, batched_distance::BatchDistance, BatchedMeasurement}, Batch, BatchFailureReason, BatchId, BatchMetatdata, Batches
};
pub use cache::{AnalysisResult, Cacheable, Connection, DatabaseCache};
pub use catalog::CatalogStore;
pub use compression::{AggressivenessScaling, CompressionConfig, CompressionPhase, CompressionProgress, CompressionResult, CompressionSummary, DetailedCompressionSummary, DirtyRegion, LastCompressionInfo, ProgressCallback, SizeBasedCompressionConfig, TierCompressionResult, TimeBasedCompressionConfig};
pub use correlation::{Correlation, CorrelationID, CorrelationKeys, Correlations};
pub use database::{
	clear_connection_cache_by_name, close_idle_databases, correlation_occurrences::{CorrelationOccurrences, RetireReport}, data_dir, default_data_dir, open_database_count, traits::{Config, DatabaseStructure, EventDatabase, Outputs, PatternDatabase, PipelineInputs, PipelineOutputs}, Database, DatabaseId, DatabaseInfo, DatabaseMap, UnbatchedEntry, DATABASES
};
pub use dataset::{Dataset, DatasetId};
pub use dictionary::{Dictionary, DictionaryConstraints, DictionaryId, DictionaryMetadata, Steps, Variability, VariablilityType};
pub use dictionary_name::InvalidDictionaryName;
pub use event::{fold_spans, spans_coincide, Event, EventID, EventName, Events, Manifestation, ManifestationId};
pub use frame_read::FrameFaultError;
pub use ingest::{IngestBatch, IngestPhase, IngestReceipt, LedgerEntry, MAX_ENCODED_FRAME_BYTES};
pub use input_measurement::InputMeasurement;
pub use legacy_seal::StorageMode;
pub use maintenance_cancel::MaintenanceCancel;
pub use measurement::{Measurement, MeasurementId};
pub use measurement_vector::MeasurementVector;
pub use metadata::{AspectMetadata, AspectMetadataStore};
pub use occurrence::Occurrence;
pub use occurrence_codec::OccurrenceLog;
pub use partial_sidecar::{PartialSidecar, PartialSidecarPolicy, DEFAULT_PARTIAL_SIDECAR_MIN_ROWS, MAX_SIDECAR_TIERS, PARTIAL_SIDECAR_VERSION, SIDECAR_AGGREGATIONS};
pub use pattern::{Pattern, PatternID};
pub use pipeline::{DetectorMetadata, DetectorType, PipelineConfig, PipelineState};
pub use quarantine::{decode_failure_action, QuarantineClass, QuarantineRecord, QuarantinedRow, RecoveryReport, SuspectFramePolicy, QUARANTINE_TTL_MS};
pub use relative::{relative_from_vectors, Relative};
pub use rows_mode::{discover, import_into, read_import_record, record_key, ImportRecord, ImportedAspect, LegacyAspect, LegacyCatalogAspect, LegacyTree, NotCarried, RowsModeError, DEFAULT_ROWS_PER_SEGMENT, IMPORT_RECORD_KEY, MEASUREMENTS_FILE, TIMESTAMP_COLUMN, TIMESTAMP_TIME_UNIT, TIMESTAMP_UNIT};
pub use segment_index::{SegmentChange, SegmentIndexStore};
/// P12-722: store-level row expiry. Public because `SegmentStoreOptions::expiry` and
/// `SegmentStore::expiry_sweep` name these types; the re-export matches how the other
/// segment-store policies reach `weftdb::types`.
pub use segment_store::row_expiry::{AspectExpirySwept, ExpirySweep, RowExpiryPolicy};
#[cfg(feature = "fault-injection")]
#[doc(hidden)]
pub use segment_store::MaintenanceHold;
pub use segment_store::{AspectStorageStats, CheckpointPolicy, ControlPlaneBackup, HotColdReconcile, HotColdSweep, MaintenanceBreaker, MaintenanceBusy, MaintenanceWait, OpenReport, OverlapSweep, Poisoned, ReapSweep, ReconcileSweep, SegmentStore, SegmentStoreOptions, SquashSweep, StoreLocked, StoreStorageStats, TransposedPolicy, WholeStoreBackup, AMBIGUOUS_COMMIT_ENV, AMBIGUOUS_COMMIT_EXIT_CODE, DEFAULT_CHECKPOINT_MIN_ROWS, DEFAULT_DECODE_BREAKER_COOLDOWN, DEFAULT_DECODE_BREAKER_FAILURES, DEFAULT_MAINTENANCE_BREAKER_COOLDOWN, DEFAULT_MAINTENANCE_BREAKER_FAILURES, DEFAULT_MAINTENANCE_WAIT, DEFAULT_MAX_DOWNSAMPLE_BUCKETS, DEFAULT_MAX_POINT_BATCH, DEFAULT_MAX_SERIES_PER_ASPECT, DEFAULT_SUSPECT_FRAME_POLICY};
pub use signal::{units_between, Distance, ErrVal, Signal, SignalType, Signals};
pub use store_format::{StoreFormat, StoreScope, LEGACY_LAYOUT, STORE_FORMAT_FILE, SUPPORTED_LAYOUT};
pub use subject::{Subject, SubjectId};
pub use transaction::{Transaction, TxId};
pub use trend::Trend;
pub use upsert_keys::{UpsertKeys, TIMESTAMP_UPSERT_KEY};
pub use value_kind::{UnknownValueKind, ValueKind, RESERVED_VALUE_KIND_TOKENS};

pub mod aspect;
pub mod aspect_catalog;
pub mod aspect_locks;
pub mod aspect_name;
pub mod backup;
pub mod batches;
pub mod cache;
pub mod catalog;
pub mod compression;
pub mod correlation;
pub mod database;
pub mod dataset;
pub mod dictionary;
pub mod dictionary_name;
pub mod disk_guard;
pub mod durable;
pub mod error;
pub mod event;
pub mod exec;
pub mod frame_name;
pub mod frame_read;
pub mod index_txn;
pub mod ingest;
pub mod input_measurement;
pub mod interpolate_range;
pub mod legacy_seal;
pub mod maintenance_cancel;
pub mod measurement;
pub mod measurement_vector;
pub mod metadata;
pub mod migrations;
mod num;
pub mod occurrence;
pub mod occurrence_codec;
pub mod partial_sidecar;
pub mod pattern;
pub mod pipeline;
pub mod quarantine;
pub mod reaper;
pub mod relative;
pub mod rows_mode;
pub mod segment_index;
pub mod segment_store;
pub mod signal;
pub mod store_format;
pub mod subject;
pub mod transaction;
pub mod trend;
pub mod upsert_keys;
pub mod value_kind;

pub use disk_guard::{disk_space_at, DiskGuard, DiskSpace, Headroom, RefusalLatch, RefusalTransition, DEFAULT_DISK_RESERVE_BYTES};
pub use error::*;
