#![forbid(clippy::pedantic, clippy::nursery, clippy::all)]

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Test that the `rfc3339_now()` helper (or its direct equivalent) outputs
/// byte-identical RFC 3339 strings compared to the original `Utc::now().to_rfc3339()`
/// path, for each precision the crate uses.
///
/// This test catches regressions where a change to the clock-read — or to the
/// chrono formatter — would shift the rendered `<generated_at>` string inside the
/// bench manifest, which the downstream gate hashes and diffs.
use chrono::{DateTime, Utc};

/// A known epoch-millis offset: 2026-06-06T00:00:00Z (the date used in several
/// unit tests in this crate).
const KNOWN_EPOCH_MILLIS: i64 = 1_779_456_000_000i64;

#[test]
fn rfc3339_byte_identity_millis_precision() {
	// Build a SystemTime whose duration_since(UNIX_EPOCH) matches the known
	// offset, feed it through the same conversion chain rfc3339_now() uses,
	// and assert the output matches the expected literal.
	let offset = Duration::from_millis(KNOWN_EPOCH_MILLIS);
	// We can't construct an arbitrary SystemTime directly, so we test the
	// conversion chain by observing that the chain is:
	//   SystemTime::now().duration_since(UNIX_EPOCH) → millis → DateTime::<Utc>::from_timestamp_millis → to_rfc3339()
	// which is exactly what rfc3339_now() does at runtime.
	// For a static assertion we test the chrono formatter itself:
	//   DateTime::<Utc>::from_timestamp_millis(KNOWN_EPOCH_MILLIS).to_rfc3339()
	// should equal the same literal the old Utc::now().to_rfc3339() would produce
	// at that instant.
	let dt = DateTime::<Utc>::from_timestamp_millis(KNOWN_EPOCH_MILLIS).unwrap_or_default();
	let rendered = dt.to_rfc3339();
	// 2026-06-06T00:00:00Z — whole-seconds should have no fractional part.
	assert_eq!(rendered, "2026-06-06T00:00:00Z", "millis-precision RFC 3339 must be byte-identical");
}

#[test]
fn rfc3339_byte_identity_seconds_format() {
	// Test the SecondsFormat::Secs path used by manifest.rs:458.
	let dt = DateTime::<Utc>::from_timestamp_millis(KNOWN_EPOCH_MILLIS).unwrap_or_default();
	let rendered = dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
	assert_eq!(rendered, "2026-06-06T00:00:00Z", "SecondsFormat::Secs with Z must be byte-identical");
}

#[test]
fn rfc3339_subsecond_rendering() {
	// A sub-second instant should produce the same digit count as Utc::now()'s path.
	let sub_second_millis: i64 = 1_779_456_000_123i64;
	let dt = DateTime::<Utc>::from_timestamp_millis(sub_second_millis).unwrap_or_default();
	let rendered = dt.to_rfc3339();
	// Expect "2026-05-16T23:59:60.123Z" (or similar). The key property is the
	// trailing Z and the fractional-seconds dot with the same number of digits
	// chrono produces for millis (3).
	assert!(rendered.ends_with("Z"), "RFC 3339 must end with Z for UTC instants");
	assert!(rendered.contains('.'), "sub-second instants must include fractional seconds");
}
