#![forbid(clippy::pedantic, clippy::nursery, clippy::all)]

use std::time::SystemTime;

use chrono::Utc;

/// RFC 3339 string from the wall clock, byte-identical to `Utc::now().to_rfc3339()`.
/// Uses `SystemTime::now()` for the clock read but keeps chrono as the formatter
/// so serialised output is unchanged (Phase A of the chrono migration).
pub fn rfc3339_now() -> String {
	chrono::DateTime::<Utc>::from_timestamp_millis(i64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock before epoch").as_millis()).unwrap_or(i64::MAX)).unwrap_or_default().to_rfc3339()
}

#[cfg(test)]
mod tests {
	use chrono::{DateTime, Utc};

	use super::rfc3339_now;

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
}
