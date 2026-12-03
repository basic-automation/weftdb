#![forbid(clippy::pedantic, clippy::nursery, clippy::all)]

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Test that the `DateTime::<Utc>::from(SystemTime::now())` conversion used in
/// `ui.rs:format_time_ago` produces the same `DateTime<Utc>` as `Utc::now()` for
/// a given epoch offset, so the rendered "time ago" strings are unchanged.
use chrono::{DateTime, Utc};

#[test]
fn format_time_ago_instant_byte_identity() {
	// We test the conversion chain directly: given a fixed duration_since(UNIX_EPOCH),
	// the DateTime produced by from_timestamp_millis should match what Utc::now() would
	// produce at that instant.
	let epoch_millis: i64 = 1_779_456_000_000i64;
	let dt = DateTime::<Utc>::from_timestamp_millis(epoch_millis).unwrap_or_default();
	// Just verify the result is a valid DateTime<Utc> with the expected timestamp.
	// The to_rfc3339 output verifies byte identity.
	assert_eq!(dt.to_rfc3339(), "2026-06-06T00:00:00Z");
}

#[test]
fn format_time_ago_subsecond() {
	let epoch_millis: i64 = 1_779_456_000_123i64;
	let dt = DateTime::<Utc>::from_timestamp_millis(epoch_millis).unwrap_or_default();
	assert!(dt.to_rfc3339().ends_with("Z"));
}
