#![recursion_limit = "1024"]
#![forbid(clippy::pedantic, clippy::nursery, clippy::all)]
#![allow(clippy::multiple_crate_versions)]
//! Tests that [`Batch::diagnose_precondition`] and [`Batch::process`] agree on
//! why a batch cannot be processed (#925).
//!
//! `process()` now calls `diagnose_precondition()` as its single decision point
//! and builds the refusal error from the returned [`BatchFailureReason`], so the
//! reason can never disagree with the refusal it accompanies.

use anyhow::Result;
use bigdecimal::BigDecimal;
use chrono::{Duration, TimeZone, Utc};
use std::str::FromStr;
use splimes::{Point, Resolution};
use weftdb::{
	AspectId, Batch, BatchFailureReason, BatchId, BatchMetatdata, BatchedMeasurement, DatabaseInfo,
	MeasurementVector
};

fn bd(s: &str) -> BigDecimal {
	BigDecimal::from_str(s).expect("decimal")
}

/// An empty batch: [`Batch::diagnose_precondition`] returns
/// [`BatchFailureReason::Empty`] and [`Batch::process`] refuses with a matching
/// error.
#[test]
fn process_refuses_empty_batch() -> Result<()> {
	let aspect_id = AspectId::new();
	let info = DatabaseInfo::new("test".into(), "/tmp".into());
	let meta = BatchMetatdata {
		aspect: aspect_id,
		resolution: Resolution::Minutes,
		size: 0,
		database_info: info,
	};
	let batch = Batch {
		metadata: meta,
		measurements: vec![],
		batch_id: BatchId::new(),
		batch_hash: None,
	};

	assert_eq!(batch.diagnose_precondition(), Some(BatchFailureReason::Empty));

	let mut mutable = batch.clone();
	let err = mutable.process().expect_err("empty batch must fail to process");
	let msg = err.to_string().to_lowercase();
	assert!(
		msg.contains("empty"),
		"expected 'empty' in error message, got: {err}",
	);
	Ok(())
}

/// A batch whose measurements have no vectors: [`diagnose_precondition`] returns
/// [`BatchFailureReason::NoVectors`] and [`process`] refuses with a matching
/// error.
#[test]
fn process_refuses_batch_without_vectors() -> Result<()> {
	let aspect_id = AspectId::new();
	let info = DatabaseInfo::new("test".into(), "/tmp".into());
	let meta = BatchMetatdata {
		aspect: aspect_id,
		resolution: Resolution::Minutes,
		size: 1,
		database_info: info,
	};
	let m0 = BatchedMeasurement::new(Point {
		timestamp: Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
		value: bd("100"),
	});
	// No `set_vector` — vector stays `None`, triggering NoVectors.
	let batch = Batch {
		metadata: meta,
		measurements: vec![m0],
		batch_id: BatchId::new(),
		batch_hash: None,
	};

	assert_eq!(batch.diagnose_precondition(), Some(BatchFailureReason::NoVectors));

	let mut mutable = batch.clone();
	let err = mutable.process().expect_err("batch without vectors must fail to process");
	let msg = err.to_string().to_lowercase();
	assert!(
		msg.contains("vector"),
		"expected 'vector' in error message, got: {err}",
	);
	Ok(())
}

/// A batch whose amplitude span is zero: [`diagnose_precondition`] returns
/// [`BatchFailureReason::ZeroSpan`] and [`process`] refuses with a matching
/// error.
#[test]
fn process_refuses_zero_span_batch() -> Result<()> {
	let aspect_id = AspectId::new();
	let info = DatabaseInfo::new("test".into(), "/tmp".into());
	let base = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();

	// Two measurements, same amplitude → amplitude span = 0.
	let mut m0 = BatchedMeasurement::new(Point { timestamp: base, value: bd("100") });
	m0.set_vector(MeasurementVector::new(bd("10"), bd("100")));
	let mut m1 = BatchedMeasurement::new(Point {
		timestamp: base + Duration::minutes(1),
		value: bd("200"),
	});
	m1.set_vector(MeasurementVector::new(bd("20"), bd("100"))); // same amplitude

	let meta = BatchMetatdata {
		aspect: aspect_id,
		resolution: Resolution::Minutes,
		size: 2,
		database_info: info,
	};
	let batch = Batch {
		metadata: meta,
		measurements: vec![m0, m1],
		batch_id: BatchId::new(),
		batch_hash: None,
	};

	assert_eq!(batch.diagnose_precondition(), Some(BatchFailureReason::ZeroSpan));

	let mut mutable = batch.clone();
	let err = mutable.process().expect_err("zero-span batch must fail to process");
	let msg = err.to_string().to_lowercase();
	assert!(
		msg.contains("span"),
		"expected 'span' in error message, got: {err}",
	);
	Ok(())
}