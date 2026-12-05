//! The transport's only wall-clock source: a `SystemTime` read rendered as a
//! `DateTime<Utc>`, so no request path reads the clock through chrono.
//!
//! #889 Phase A: replace every `Utc::now` function-reference clock read with
//! this helper, keeping chrono as a dependency and `DateTime<Utc>` as the type
//! but removing chrono from the clock-read path. Phase D (#891) removes the
//! dependency entirely.

use chrono::{DateTime, Utc};
use std::time::SystemTime;

/// Now, as a UTC timestamp. `DateTime::<Utc>::from(SystemTime::now())` and
/// `chrono::Utc::now()` read the same system clock; going through `SystemTime`
/// keeps chrono out of the clock path so Phase D (#891) can drop the dependency.
pub(crate) fn now_utc() -> DateTime<Utc> {
	DateTime::<Utc>::from(SystemTime::now())
}

#[cfg(test)]
mod tests {
	use chrono::{DateTime, Utc};
	use std::time::SystemTime;

	use super::now_utc;

	/// `now_utc` must be within 100 ms of what chrono's own `Utc::now()` returns
	/// and within 100 ms of a direct `SystemTime::now()` read — both read the
	/// same underlying system clock.
	#[test]
	fn within_100ms_of_chrono_now() {
		// chrono::Utc::now() → new helpers's return value, both in nanos.
		let chrono_ns = Utc::now().timestamp_nanos_opt().unwrap_or_default();
		let helper_ns = now_utc().timestamp_nanos_opt().unwrap_or_default();
		let diff_ns = (chrono_ns - helper_ns).abs();
		// 100 ms = 100_000_000 ns
		assert!(
			diff_ns < 100_000_000,
			"expected |chrono::Utc::now() - now_utc()| < 100 ms, got {diff_ns} ns"
		);
	}

	#[test]
	fn within_100ms_of_direct_system_time() {
		let system_ns = DateTime::<Utc>::from(SystemTime::now()).timestamp_nanos_opt().unwrap_or_default();
		let helper_ns = now_utc().timestamp_nanos_opt().unwrap_or_default();
		let diff_ns = (system_ns - helper_ns).abs();
		assert!(
			diff_ns < 100_000_000,
			"expected |DateTime::<Utc>::from(SystemTime::now()) - now_utc()| < 100 ms, got {diff_ns} ns"
		);
	}
}