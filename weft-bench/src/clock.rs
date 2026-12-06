#![forbid(clippy::pedantic, clippy::nursery, clippy::all)]

use std::time::SystemTime;

use chrono::Utc;

/// Current system time as epoch milliseconds since the Unix epoch.
///
/// Uses the same fallback (`i64::MAX`) as the replaced inline expressions when the
/// system clock reads after the platform epoch but before year 292,471,209,678.
///
/// # Panics
///
/// Panics if the system clock reads before the Unix epoch (before 1970).
#[must_use]
pub fn now_epoch_millis() -> i64 {
	i64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock before epoch").as_millis()).unwrap_or(i64::MAX)
}

/// Convert epoch milliseconds to a [`chrono::DateTime<Utc>`].
///
/// Uses the same `unwrap_or_default()` fallback as every replaced inline expression,
/// which maps out-of-range inputs to `1970-01-01T00:00:00Z`.
#[must_use]
pub fn epoch_millis_to_utc(millis: i64) -> chrono::DateTime<Utc> {
	chrono::DateTime::<Utc>::from_timestamp_millis(millis).unwrap_or_default()
}

/// RFC 3339 string at millisecond precision, e.g. `2026-05-22T13:20:00.123+00:00`.
///
/// Byte-identical to `DateTime::<Utc>::from_timestamp_millis(m).unwrap_or_default().to_rfc3339()`.
#[must_use]
pub fn epoch_millis_to_rfc3339(millis: i64) -> String {
	epoch_millis_to_utc(millis).to_rfc3339()
}

/// RFC 3339 string at second precision with `Z` suffix, e.g. `2026-05-22T13:20:00Z`.
///
/// Byte-identical to
/// `DateTime::<Utc>::from_timestamp_millis(m).unwrap_or_default().to_rfc3339_opts(SecondsFormat::Secs, true)`.
/// Used by [`RunManifest::capture`](crate::manifest::RunManifest::capture).
#[must_use]
pub fn epoch_millis_to_rfc3339_secs(millis: i64) -> String {
	epoch_millis_to_utc(millis).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// RFC 3339 string from the wall clock.
///
/// Byte-identical to `Utc::now().to_rfc3339()`. Uses `SystemTime::now()` for the clock
/// read but keeps chrono as the formatter so serialised output is unchanged
/// (Phase A of the chrono migration).
#[must_use]
pub fn rfc3339_now() -> String {
	epoch_millis_to_rfc3339(now_epoch_millis())
}

#[cfg(test)]
mod tests {
	use chrono::{DateTime, Utc};

	use super::{epoch_millis_to_rfc3339, epoch_millis_to_rfc3339_secs, epoch_millis_to_utc, rfc3339_now};

	const KNOWN_EPOCH_MILLIS: i64 = 1_779_456_000_000i64;

	#[test]
	fn rfc3339_now_ends_with_utc_suffix() {
		let rendered = rfc3339_now();
		assert!(rendered.ends_with("+00:00") || rendered.ends_with('Z'), "RFC 3339 string must end with UTC suffix: {rendered}");
	}

	#[test]
	fn rfc3339_now_subsecond_digit_count() {
		let rendered = rfc3339_now();
		if let Some(fractional) = rendered.split('.').nth(1) {
			let digits = fractional.trim_end_matches("+00:00").trim_end_matches('Z').chars().count();
			assert_eq!(digits, 3usize, "fractional part must be exactly 3 digits (millisecond precision): {rendered}");
		}
		// Whole-second instants have no decimal point — that is valid too.
	}

	#[test]
	fn rfc3339_byte_identity_millis_precision() {
		// Fixed instant through the same formatter path rfc3339_now() uses.
		let dt = DateTime::<Utc>::from_timestamp_millis(KNOWN_EPOCH_MILLIS).unwrap_or_default();
		let rendered = dt.to_rfc3339();
		assert_eq!(rendered, "2026-05-22T13:20:00+00:00");
	}

	#[test]
	fn rfc3339_byte_identity_seconds_format() {
		// The SecondsFormat::Secs path used by manifest.rs:458.
		let dt = DateTime::<Utc>::from_timestamp_millis(KNOWN_EPOCH_MILLIS).unwrap_or_default();
		let rendered = dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
		assert_eq!(rendered, "2026-05-22T13:20:00Z");
	}

	#[test]
	fn rfc3339_subsecond_digit_count_fixed() {
		// A sub-second instant: fractional part must be exactly 3 digits (millis).
		let sub_second_millis: i64 = 1_779_456_000_123i64;
		let dt = DateTime::<Utc>::from_timestamp_millis(sub_second_millis).unwrap_or_default();
		let rendered = dt.to_rfc3339();
		assert!(rendered.ends_with("+00:00") || rendered.ends_with('Z'), "RFC 3339 must end with UTC suffix for UTC instants: {rendered}");
		assert!(rendered.contains('.'), "sub-second instants must include fractional seconds: {rendered}");
		let fractional = rendered.split('.').nth(1).unwrap_or_default().trim_end_matches("+00:00").trim_end_matches('Z');
		assert_eq!(fractional.chars().count(), 3usize, "fractional part must be exactly 3 digits: {rendered}");
	}

	// --- new helper tests per brief ---

	/// Helper: renders like `epoch_millis_to_rfc3339` but using `to_rfc3339_opts(Secs, true)`.
	fn format_secs(millis: i64) -> String {
		epoch_millis_to_rfc3339_secs(millis)
	}

	/// Helper: renders like `epoch_millis_to_rfc3339`.
	fn format_millis(millis: i64) -> String {
		epoch_millis_to_rfc3339(millis)
	}

	#[test]
	fn epoch_zero() {
		assert_eq!(format_millis(0), "1970-01-01T00:00:00+00:00");
		assert_eq!(format_secs(0), "1970-01-01T00:00:00Z");
	}

	#[test]
	fn epoch_negative_millis() {
		assert_eq!(format_millis(-1000), "1969-12-31T23:59:59+00:00");
		assert_eq!(format_secs(-1000), "1969-12-31T23:59:59Z");
	}

	#[test]
	fn epoch_leap_second_day() {
		// 2016-06-30T23:59:59.000Z
		assert_eq!(format_millis(1_467_331_199_000), "2016-06-30T23:59:59+00:00");
		assert_eq!(format_secs(1_467_331_199_000), "2016-06-30T23:59:59Z");
	}

	#[test]
	fn epoch_trailing_zeros() {
		// 2023-11-14T22:13:20.000Z — .000 is dropped by chrono when it is zero
		assert_eq!(format_millis(1_700_000_000_000), "2023-11-14T22:13:20+00:00");
		assert_eq!(format_secs(1_700_000_000_000), "2023-11-14T22:13:20Z");
	}

	#[test]
	fn epoch_known_epoch() {
		assert_eq!(format_millis(KNOWN_EPOCH_MILLIS), "2026-05-22T13:20:00+00:00");
		assert_eq!(format_secs(KNOWN_EPOCH_MILLIS), "2026-05-22T13:20:00Z");
	}

	#[test]
	fn epoch_millis_to_utc_roundtrip() {
		let dt = epoch_millis_to_utc(KNOWN_EPOCH_MILLIS);
		assert_eq!(dt, DateTime::<Utc>::from_timestamp_millis(KNOWN_EPOCH_MILLIS).unwrap_or_default());
	}
}
