//! # `TimeDelta` — integer-nanosecond duration newtype
//!
//! [`TimeDelta`] wraps an `i64` count of nanoseconds. It is an internal
//! replacement for `chrono::Duration` designed to avoid the chrono dependency.
//!
//! ## Range
//!
//! An `i64` nanosecond newtype can represent at most **±292.4 years**
//! (`i64::MAX / 1_000_000_000 ≈ 9.22e18 ns ≈ 292.4 years`). This is narrower
//! than `chrono::Duration` (which stores `(i64 seconds, i32 nanoseconds)` and
//! can represent roughly ±2.9e11 years). Any site that could build a duration
//! larger than ±292 years must be found during B2/B3 migration and handled
//! explicitly — either refused with `checked_*` or left on `chrono::Duration`
//! until Phase C.
//!
//! ## Arithmetic overflow policy
//!
//! The operator impls (`Add`, `Sub`, `Neg`, `Mul`, `Div`, `Rem`) **panic on
//! overflow** in every build profile (debug and release). Every one of them is
//! written as `checked_*(…).unwrap_or_else(|| panic!(…))`, never `assert!(…)`,
//! which `cargo build --release` compiles away: an `assert!` would let `Neg`
//! wrap `i64::MIN` to itself silently in a release build. Use the `checked_*`
//! methods if you need fallible arithmetic.

use std::{
	convert::TryFrom, ops::{Add, Div, Mul, Neg, Rem, Sub}, time::Duration
};

const NANOS_PER_MICRO: i64 = 1000;
const NANOS_PER_MILLI: i64 = 1_000_000;
const NANOS_PER_SECOND: i64 = 1_000_000_000;
const NANOS_PER_MINUTE: i64 = 60 * NANOS_PER_SECOND;
const NANOS_PER_HOUR: i64 = 60 * NANOS_PER_MINUTE;
const NANOS_PER_DAY: i64 = 24 * NANOS_PER_HOUR;

/// Signed integer nanoseconds, an internal replacement for `chrono::Duration`.
///
/// Construct via [`nanos`](Self::nanos), [`seconds`](Self::seconds), etc.;
/// convert to `std::time::Duration` via `TryFrom` (negative values refuse the
/// conversion).
///
/// # Range
///
/// See the [module docs](self) for the ±292.4 year range limitation and its
/// consequences for migration.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TimeDelta {
	nanos: i64,
}

impl TimeDelta {
	/// Maximum representable duration (~292.4 years).
	pub const MAX: Self = Self { nanos: i64::MAX };
	/// Minimum representable duration (~-292.4 years).
	pub const MIN: Self = Self { nanos: i64::MIN };
	/// Zero duration.
	pub const ZERO: Self = Self { nanos: 0 };

	// -- Constructors -------------------------------------------------------

	/// A `TimeDelta` from a raw nanosecond count.
	#[must_use]
	pub const fn nanos(n: i64) -> Self {
		Self { nanos: n }
	}

	/// `n` microseconds, or `None` on overflow.
	#[must_use]
	pub const fn micros(n: i64) -> Option<Self> {
		match n.checked_mul(NANOS_PER_MICRO) {
			Some(v) => Some(Self { nanos: v }),
			None => None,
		}
	}

	/// `n` milliseconds, or `None` on overflow.
	#[must_use]
	pub const fn millis(n: i64) -> Option<Self> {
		match n.checked_mul(NANOS_PER_MILLI) {
			Some(v) => Some(Self { nanos: v }),
			None => None,
		}
	}

	/// `n` seconds, or `None` on overflow.
	#[must_use]
	pub const fn seconds(n: i64) -> Option<Self> {
		match n.checked_mul(NANOS_PER_SECOND) {
			Some(v) => Some(Self { nanos: v }),
			None => None,
		}
	}

	/// `n` minutes, or `None` on overflow.
	#[must_use]
	pub const fn minutes(n: i64) -> Option<Self> {
		match n.checked_mul(NANOS_PER_MINUTE) {
			Some(v) => Some(Self { nanos: v }),
			None => None,
		}
	}

	/// `n` hours, or `None` on overflow.
	#[must_use]
	pub const fn hours(n: i64) -> Option<Self> {
		match n.checked_mul(NANOS_PER_HOUR) {
			Some(v) => Some(Self { nanos: v }),
			None => None,
		}
	}

	/// `n` days (24-hour days), or `None` on overflow.
	///
	/// Note: the boundary is `i64::MAX / NANOS_PER_DAY` ≈ 106,751 days ≈ 292.4
	/// years, so `days(106_751)` fits and `days(106_752)` returns `None` — not
	/// 293 days, which is well inside range.
	#[must_use]
	pub const fn days(n: i64) -> Option<Self> {
		match n.checked_mul(NANOS_PER_DAY) {
			Some(v) => Some(Self { nanos: v }),
			None => None,
		}
	}

	// -- Accessors ----------------------------------------------------------

	/// The raw nanosecond count.
	#[must_use]
	pub const fn num_nanoseconds(self) -> i64 {
		self.nanos
	}

	/// The number of whole microseconds (truncating toward zero).
	#[must_use]
	pub const fn num_microseconds(self) -> i64 {
		self.nanos / NANOS_PER_MICRO
	}

	/// The number of whole milliseconds (truncating toward zero).
	#[must_use]
	pub const fn num_milliseconds(self) -> i64 {
		self.nanos / NANOS_PER_MILLI
	}

	/// The number of whole seconds (truncating toward zero).
	#[must_use]
	pub const fn num_seconds(self) -> i64 {
		self.nanos / NANOS_PER_SECOND
	}

	/// The number of whole minutes (truncating toward zero).
	#[must_use]
	pub const fn num_minutes(self) -> i64 {
		self.nanos / NANOS_PER_MINUTE
	}

	/// The number of whole hours (truncating toward zero).
	#[must_use]
	pub const fn num_hours(self) -> i64 {
		self.nanos / NANOS_PER_HOUR
	}

	/// The number of whole 24-hour days (truncating toward zero).
	///
	/// This is **integer division truncating toward zero**, which differs from
	/// `chrono::Duration::num_days()` that truncates toward minus infinity.
	/// For negative `TimeDelta` values, `num_days()` reports the **floor** in
	/// the sense of truncation toward zero (e.g., `-36 hours` → `-1 day` if the
	/// value is at least -24 hours, same as chrono for whole multiples but
	/// different for fractional days like -25 hours → `-1` rather than `-2`).
	#[must_use]
	pub const fn num_days(self) -> i64 {
		self.nanos / NANOS_PER_DAY
	}

	// -- Checked arithmetic -------------------------------------------------

	/// Add `other`, returning `None` on overflow.
	#[must_use]
	pub const fn checked_add(self, other: Self) -> Option<Self> {
		match self.nanos.checked_add(other.nanos) {
			Some(v) => Some(Self { nanos: v }),
			None => None,
		}
	}

	/// Subtract `other`, returning `None` on overflow.
	#[must_use]
	pub const fn checked_sub(self, other: Self) -> Option<Self> {
		match self.nanos.checked_sub(other.nanos) {
			Some(v) => Some(Self { nanos: v }),
			None => None,
		}
	}

	/// Multiply by an `i64` scalar, returning `None` on overflow.
	#[must_use]
	pub const fn checked_mul(self, scalar: i64) -> Option<Self> {
		match self.nanos.checked_mul(scalar) {
			Some(v) => Some(Self { nanos: v }),
			None => None,
		}
	}

	/// Multiply by an `i32` scalar, returning `None` on overflow.
	#[must_use]
	pub const fn checked_mul_i32(self, scalar: i32) -> Option<Self> {
		match self.nanos.checked_mul(scalar as i64) {
			Some(v) => Some(Self { nanos: v }),
			None => None,
		}
	}

	/// Multiply by a `u32` scalar, returning `None` on overflow.
	#[must_use]
	pub const fn checked_mul_u32(self, scalar: u32) -> Option<Self> {
		match self.nanos.checked_mul(scalar as i64) {
			Some(v) => Some(Self { nanos: v }),
			None => None,
		}
	}

	/// Negate, returning `None` when the value is `i64::MIN` (its positive
	/// counterpart does not fit in an `i64`).
	#[must_use]
	pub const fn checked_neg(self) -> Option<Self> {
		match self.nanos.checked_neg() {
			Some(v) => Some(Self { nanos: v }),
			None => None,
		}
	}

	/// Remainder after dividing by a non-zero scalar, returning `None` for
	/// division by zero or overflow (`i64::MIN % -1`).
	#[must_use]
	pub const fn checked_rem(self, rhs: i64) -> Option<Self> {
		if rhs == 0 || (self.nanos == i64::MIN && rhs == -1) {
			None
		} else {
			Some(Self { nanos: self.nanos % rhs })
		}
	}

	/// Divide by a non-zero scalar, returning `None` for division by zero or
	/// overflow (`i64::MIN / -1`).
	#[must_use]
	pub const fn checked_div(self, scalar: i64) -> Option<Self> {
		if scalar == 0 || (self.nanos == i64::MIN && scalar == -1) {
			None
		} else {
			Some(Self { nanos: self.nanos / scalar })
		}
	}
}

// -- TryFrom conversions ----------------------------------------------------
//
// TryFrom returns Result<_, Error>. We use a string error type for simplicity.

impl TryFrom<Duration> for TimeDelta {
	/// The error type for failed conversions.
	type Error = &'static str;

	/// Convert a `std::time::Duration` to `TimeDelta`.
	///
	/// Returns an error if the duration's nanosecond count exceeds `i64::MAX`.
	fn try_from(duration: Duration) -> Result<Self, Self::Error> {
		let nanos = duration.as_nanos();
		i64::try_from(nanos).map(|v| Self { nanos: v }).map_err(|_| "TimeDelta: Duration exceeds i64::MAX ns")
	}
}

impl TryFrom<TimeDelta> for Duration {
	/// The error type for failed conversions.
	type Error = &'static str;

	/// Convert a `TimeDelta` to `std::time::Duration`.
	///
	/// Returns an error if the `TimeDelta` is negative (a `Duration` cannot be
	/// negative).
	fn try_from(td: TimeDelta) -> Result<Self, Self::Error> {
		if td.nanos < 0 {
			Err("Duration: TimeDelta is negative")
		} else {
			// The branch above guarantees a non-negative `nanos`, so `unsigned_abs`
			// is exact and infallible; a `try_from` here could never fail and only
			// invites the reader to wonder what the fallback was for.
			Ok(Self::from_nanos(td.nanos.unsigned_abs()))
		}
	}
}

// -- Operator impls ---------------------------------------------------------
//
// Panic on overflow in every build profile (debug and release). Use
// `checked_*` for fallible arithmetic.

impl Add<Self> for TimeDelta {
	type Output = Self;

	fn add(self, rhs: Self) -> Self {
		self.checked_add(rhs).unwrap_or_else(|| panic!("TimeDelta::add overflow"))
	}
}

impl Sub<Self> for TimeDelta {
	type Output = Self;

	fn sub(self, rhs: Self) -> Self {
		self.checked_sub(rhs).unwrap_or_else(|| panic!("TimeDelta::sub overflow"))
	}
}

impl Neg for TimeDelta {
	type Output = Self;

	fn neg(self) -> Self {
		// `checked_*` + `panic!`, like the other operators: an `assert!` would be
		// compiled out by `cargo build --release`, where `-i64::MIN` wraps back to
		// `i64::MIN` and returns a delta of the same sign.
		self.checked_neg().unwrap_or_else(|| panic!("TimeDelta::neg overflow"))
	}
}

impl Mul<i64> for TimeDelta {
	type Output = Self;

	fn mul(self, rhs: i64) -> Self {
		self.checked_mul(rhs).unwrap_or_else(|| panic!("TimeDelta::mul overflow"))
	}
}

impl Div<i64> for TimeDelta {
	type Output = Self;

	fn div(self, rhs: i64) -> Self {
		self.checked_div(rhs).unwrap_or_else(|| panic!("TimeDelta::div by zero or overflow"))
	}
}

impl Rem<i64> for TimeDelta {
	type Output = Self;

	fn rem(self, rhs: i64) -> Self {
		self.checked_rem(rhs).unwrap_or_else(|| panic!("TimeDelta::rem by zero or overflow"))
	}
}

// -- Display ----------------------------------------------------------------

impl std::fmt::Display for TimeDelta {
	/// Formats the duration as a human-readable breakdown of days, hours,
	/// minutes, seconds, milliseconds, microseconds, and nanoseconds.
	///
	/// Zero-value components are omitted. Negative durations are prefixed with
	/// `-`.
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		if self.nanos == 0 {
			return write!(f, "0ns");
		}

		let mut remaining = self.nanos;
		if remaining < 0 {
			let _ = write!(f, "-");
			remaining = if remaining == i64::MIN { i64::MAX } else { -remaining };
		}

		let days = remaining / NANOS_PER_DAY;
		remaining %= NANOS_PER_DAY;
		let hours = remaining / NANOS_PER_HOUR;
		remaining %= NANOS_PER_HOUR;
		let minutes = remaining / NANOS_PER_MINUTE;
		remaining %= NANOS_PER_MINUTE;
		let seconds = remaining / NANOS_PER_SECOND;
		remaining %= NANOS_PER_SECOND;
		let millis = remaining / NANOS_PER_MILLI;
		remaining %= NANOS_PER_MILLI;
		let micros = remaining / NANOS_PER_MICRO;
		remaining %= NANOS_PER_MICRO;
		let nanos = remaining;

		let mut started = false;
		if days > 0 {
			if started {
				let _ = write!(f, " {days}d");
			} else {
				let _ = write!(f, "{days}d");
				started = true;
			}
		}
		if hours > 0 {
			if started {
				let _ = write!(f, " {hours}h");
			} else {
				let _ = write!(f, "{hours}h");
				started = true;
			}
		}
		if minutes > 0 {
			if started {
				let _ = write!(f, " {minutes}m");
			} else {
				let _ = write!(f, "{minutes}m");
				started = true;
			}
		}
		if seconds > 0 {
			if started {
				let _ = write!(f, " {seconds}s");
			} else {
				let _ = write!(f, "{seconds}s");
				started = true;
			}
		}
		if millis > 0 {
			if started {
				let _ = write!(f, " {millis}ms");
			} else {
				let _ = write!(f, "{millis}ms");
				started = true;
			}
		}
		if micros > 0 {
			if started {
				let _ = write!(f, " {micros}µs");
			} else {
				let _ = write!(f, "{micros}µs");
				started = true;
			}
		}
		if nanos > 0 {
			if started {
				let _ = write!(f, " {nanos}ns");
			} else {
				let _ = write!(f, "{nanos}ns");
			}
		}

		Ok(())
	}
}
