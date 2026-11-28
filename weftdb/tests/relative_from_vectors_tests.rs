#![recursion_limit = "1024"]
#![forbid(clippy::pedantic, clippy::nursery, clippy::all)]
#![allow(clippy::multiple_crate_versions)]
//! Unit tests for [`relative_from_vectors`] — the single source of truth for
//! span-and-divide logic consumed by both [`Batch::relative_analysis`] and the
//! pattern fallback in `build_patterns_queue`.
//!
//! No database, no store — pure function tests.

use std::str::FromStr;

use anyhow::Result;
use bigdecimal::BigDecimal;
use weftdb::{relative_from_vectors, MeasurementVector, Relative};

fn bd(s: &str) -> BigDecimal {
	BigDecimal::from_str(s).expect("decimal")
}

// ---------------------------------------------------------------------------
// Test 1: distinct locations and distinct amplitudes → every returned
// `Relative::vector()` equals the input divided by the span, and
// `max_x()`/`max_y()` equal the spans (max - min), not absolute maxima.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn distinct_locations_and_amplitudes() -> Result<()> {
	// Vectors: location=10, amplitude=100  |  location=30, amplitude=300
	// Spans: span_x = 30-10 = 20, span_y = 300-100 = 200
	let vectors = vec![MeasurementVector::new(bd("10"), bd("100")), MeasurementVector::new(bd("30"), bd("300"))];
	let relatives = relative_from_vectors(&vectors)?;
	assert_eq!(relatives.len(), 2);

	// First relative: (10/20=0.5, 100/200=0.5)
	let r0 = &relatives[0];
	assert_eq!(*r0.vector().location(), bd("0.5"));
	assert_eq!(*r0.vector().amplitude(), bd("0.5"));
	assert_eq!(*r0.max_x(), bd("20"));
	assert_eq!(*r0.max_y(), bd("200"));

	// Second relative: (30/20=1.5, 300/200=1.5)
	let r1 = &relatives[1];
	assert_eq!(*r1.vector().location(), bd("1.5"));
	assert_eq!(*r1.vector().amplitude(), bd("1.5"));
	assert_eq!(*r1.max_x(), bd("20"));
	assert_eq!(*r1.max_y(), bd("200"));

	Ok(())
}

// ---------------------------------------------------------------------------
// Test 2: negative locations/amplitudes → span is still max - min, division
// preserves sign the same way the producer does.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn negative_values_use_span_not_rebaseline() -> Result<()> {
	// Vectors: (-10, -50)  |  (10, 50)
	// Span: 10 - (-10) = 20, 50 - (-50) = 100
	// Division: -10/20 = -0.5, -50/100 = -0.5
	let vectors = vec![MeasurementVector::new(bd("-10"), bd("-50")), MeasurementVector::new(bd("10"), bd("50"))];
	let relatives = relative_from_vectors(&vectors)?;
	assert_eq!(relatives.len(), 2);

	assert_eq!(*relatives[0].vector().location(), bd("-0.5"));
	assert_eq!(*relatives[0].vector().amplitude(), bd("-0.5"));
	assert_eq!(*relatives[0].max_x(), bd("20"));
	assert_eq!(*relatives[0].max_y(), bd("100"));

	assert_eq!(*relatives[1].vector().location(), bd("0.5"));
	assert_eq!(*relatives[1].vector().amplitude(), bd("0.5"));

	Ok(())
}

// ---------------------------------------------------------------------------
// Test 3: empty slice → Err with the helper's refusal message.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn empty_slice_returns_error() -> Result<()> {
	let vectors: Vec<MeasurementVector> = Vec::new();
	let err = relative_from_vectors(&vectors).expect_err("empty slice must error");
	let msg = err.to_string();
	assert!(msg.to_lower().contains("no valid locations"), "got: {msg}");
	Ok(())
}

// ---------------------------------------------------------------------------
// Test 4: single distinct location (or single distinct amplitude) → Err
// because one span is zero.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn single_distinct_location_span_is_zero() -> Result<()> {
	// Two vectors, same location → span_x = 0
	let vectors = vec![MeasurementVector::new(bd("10"), bd("100")), MeasurementVector::new(bd("10"), bd("200"))];
	let err = relative_from_vectors(&vectors).expect_err("zero span must error");
	let msg = err.to_string();
	assert!(msg.to_lower().contains("span is zero"), "got: {msg}");
	Ok(())
}

#[tokio::test]
async fn single_distinct_amplitude_span_is_zero() -> Result<()> {
	// Two vectors, same amplitude → span_y = 0
	let vectors = vec![MeasurementVector::new(bd("10"), bd("100")), MeasurementVector::new(bd("20"), bd("100"))];
	let err = relative_from_vectors(&vectors).expect_err("zero span must error");
	let msg = err.to_string();
	assert!(msg.to_lower().contains("span is zero"), "got: {msg}");
	Ok(())
}
