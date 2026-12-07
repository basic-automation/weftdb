//! # `TimeDelta` — integer-nanosecond duration newtype
//!
//! [`TimeDelta`] wraps an `i128` count of nanoseconds. It is an internal
//! replacement for `chrono::Duration` designed to avoid the chrono dependency.
//!
//! ## Range
//!
//! An `i128` nanosecond newtype can represent about **±5.39×10²¹ years**
//! (`i128::MAX / 1_000_000_000 ≈ 1.70e29 ns ≈ 5.39e21 years`). No realistic
//! timestamp difference or `chrono::Duration` value overflows this range.
//! The coarse accessors (`num_seconds`, `num_days`, …) return `i128`, so a
//! call site must explicitly decide what to do at an `i64` sink via the
//! `*_i64()` narrow helpers.
//!
//! ## Arithmetic overflow policy
//!
//! The operator impls (`Add`, `Sub`, `Neg`, `Mul`, `Div`, `Rem`) **panic on
//! overflow** in every build profile (debug and release). Every one of them is
//! written as `checked_*(…).unwrap_or_else(|| panic!(…))`, never `assert!(…)`,
//! which `cargo build --release` compiles away: an `assert!` would let `Neg`
//! wrap `i128::MIN` to itself silently in a release build. Use the `checked_*`
//! methods if you need fallible arithmetic.

use std::{
	convert::TryFrom, ops::{Add, Div, Mul, Neg, Rem, Sub}, time::Duration
};

const NANOS_PER_MICRO: i128 = 1000;
const NANOS_PER_MILLI: i128 = 1_000_000;
const NANOS_PER_SECOND: i128 = 1_000_000_000;
const NANOS_PER_MINUTE: i128 = 60 * NANOS_PER_SECOND;
const NANOS_PER_HOUR: i128 = 60 * NANOS_PER_MINUTE;
const NANOS_PER_DAY: i128 = 24 * NANOS_PER_HOUR;

/// Signed integer nanoseconds, an internal replacement for `chrono::Duration`.
///
/// Construct via [`nanos`](Self::nanos), [`seconds`](Self::seconds), etc.;
/// convert to `std::time::Duration` via `TryFrom` (negative values refuse the
/// conversion).
///
/// # Range
///
/// See the [module docs](self) for the ±5.39×10²¹ year range and its
/// consequences: the coarse accessors return `i128` so that a call site
/// decides what to do at an `i64` sink.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TimeDelta {
	nanos: i128,
}

impl TimeDelta {
	/// Maximum representable duration (~5.39×10²¹ years).
	pub const MAX: Self = Self { nanos: i128::MAX };
	/// Minimum representable duration (~-5.39×10²¹ years).
	pub const MIN: Self = Self { nanos: i128::MIN };
	/// Zero duration.
	pub const ZERO: Self = Self { nanos: 0 };

	// -- Constructors -------------------------------------------------------

	/// A `TimeDelta` from a raw nanosecond count.
	#[must_use]
	pub const fn nanos(n: i64) -> Self {
		// `as` and not `i128::from`: `From` is not a const trait, so a call to it
		// in a `const fn` is a hard error on the pinned toolchain. The widening
		// cast i64 -> i128 is lossless and total, so the two are equivalent.
		Self { nanos: n as i128 }
	}

	/// `n` microseconds, or `None` on overflow.
	#[must_use]
	pub const fn micros(n: i64) -> Option<Self> {
		match (n as i128).checked_mul(NANOS_PER_MICRO) {
			Some(v) => Some(Self { nanos: v }),
			None => None,
		}
	}

	/// `n` milliseconds, or `None` on overflow.
	#[must_use]
	pub const fn millis(n: i64) -> Option<Self> {
		match (n as i128).checked_mul(NANOS_PER_MILLI) {
			Some(v) => Some(Self { nanos: v }),
			None => None,
		}
	}

	/// `n` seconds, or `None` on overflow.
	#[must_use]
	pub const fn seconds(n: i64) -> Option<Self> {
		match (n as i128).checked_mul(NANOS_PER_SECOND) {
			Some(v) => Some(Self { nanos: v }),
			None => None,
		}
	}

	/// `n` minutes, or `None` on overflow.
	#[must_use]
	pub const fn minutes(n: i64) -> Option<Self> {
		match (n as i128).checked_mul(NANOS_PER_MINUTE) {
			Some(v) => Some(Self { nanos: v }),
			None => None,
		}
	}

	/// `n` hours, or `None` on overflow.
	#[must_use]
	pub const fn hours(n: i64) -> Option<Self> {
		match (n as i128).checked_mul(NANOS_PER_HOUR) {
			Some(v) => Some(Self { nanos: v }),
			None => None,
		}
	}

	/// `n` days (24-hour days), or `None` on overflow.
	///
	/// The i128 backing store can represent about ±5.39×10²¹ years, so every
	/// realistic day count fits. This constructor only returns `None` for
	/// inputs whose product with `NANOS_PER_DAY` overflows `i128` — i.e. when
	/// `|n| > i128::MAX / NANOS_PER_DAY`.
	#[must_use]
	pub const fn days(n: i64) -> Option<Self> {
		match (n as i128).checked_mul(NANOS_PER_DAY) {
			Some(v) => Some(Self { nanos: v }),
			None => None,
		}
	}

	// -- Accessors ----------------------------------------------------------

	/// The raw nanosecond count as `i128`.
	#[must_use]
	pub const fn num_nanoseconds(self) -> i128 {
		self.nanos
	}

	/// The number of whole microseconds (truncating toward zero).
	#[must_use]
	pub const fn num_microseconds(self) -> i128 {
		self.nanos / NANOS_PER_MICRO
	}

	/// The number of whole milliseconds (truncating toward zero).
	#[must_use]
	pub const fn num_milliseconds(self) -> i128 {
		self.nanos / NANOS_PER_MILLI
	}

	/// The number of whole seconds (truncating toward zero).
	#[must_use]
	pub const fn num_seconds(self) -> i128 {
		self.nanos / NANOS_PER_SECOND
	}

	/// The number of whole minutes (truncating toward zero).
	#[must_use]
	pub const fn num_minutes(self) -> i128 {
		self.nanos / NANOS_PER_MINUTE
	}

	/// The number of whole hours (truncating toward zero).
	#[must_use]
	pub const fn num_hours(self) -> i128 {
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
	pub const fn num_days(self) -> i128 {
		self.nanos / NANOS_PER_DAY
	}

	// -- Narrow helpers -----------------------------------------------------

	/// The raw nanosecond count, or `None` if it does not fit in `i64`.
	///
	/// Not `const`: narrowing with `as` trips the crate's `clippy::pedantic`
	/// cast lints, and `TryFrom` is not a const trait, so a `const fn` cannot
	/// express the refusal without one or the other.
	#[must_use]
	pub fn nanos_i64(self) -> Option<i64> {
		i64::try_from(self.nanos).ok()
	}

	/// The number of whole milliseconds, or `None` if it does not fit in `i64`.
	#[must_use]
	pub fn millis_i64(self) -> Option<i64> {
		i64::try_from(self.num_milliseconds()).ok()
	}

	/// The number of whole seconds, or `None` if it does not fit in `i64`.
	#[must_use]
	pub fn seconds_i64(self) -> Option<i64> {
		i64::try_from(self.num_seconds()).ok()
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
		match self.nanos.checked_mul(scalar as i128) {
			Some(v) => Some(Self { nanos: v }),
			None => None,
		}
	}

	/// Multiply by an `i32` scalar, returning `None` on overflow.
	#[must_use]
	pub const fn checked_mul_i32(self, scalar: i32) -> Option<Self> {
		match self.nanos.checked_mul(scalar as i128) {
			Some(v) => Some(Self { nanos: v }),
			None => None,
		}
	}

	/// Multiply by a `u32` scalar, returning `None` on overflow.
	#[must_use]
	pub const fn checked_mul_u32(self, scalar: u32) -> Option<Self> {
		match self.nanos.checked_mul(scalar as i128) {
			Some(v) => Some(Self { nanos: v }),
			None => None,
		}
	}

	/// Negate, returning `None` when the value is `i128::MIN` (its positive
	/// counterpart does not fit in an `i128`).
	#[must_use]
	pub const fn checked_neg(self) -> Option<Self> {
		match self.nanos.checked_neg() {
			Some(v) => Some(Self { nanos: v }),
			None => None,
		}
	}

	/// Remainder after dividing by a non-zero scalar, returning `None` for
	/// division by zero or overflow (`i128::MIN % -1`).
	#[must_use]
	pub const fn checked_rem(self, rhs: i64) -> Option<Self> {
		let rhs128 = rhs as i128;
		if rhs == 0 || (self.nanos == i128::MIN && rhs == -1) {
			None
		} else {
			Some(Self { nanos: self.nanos % rhs128 })
		}
	}

	/// Divide by a non-zero scalar, returning `None` for division by zero or
	/// overflow (`i128::MIN / -1`).
	#[must_use]
	pub const fn checked_div(self, scalar: i64) -> Option<Self> {
		let scalar128 = scalar as i128;
		if scalar == 0 || (self.nanos == i128::MIN && scalar == -1) {
			None
		} else {
			Some(Self { nanos: self.nanos / scalar128 })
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
	/// Returns an error if the duration's nanosecond count exceeds `i128::MAX`.
	/// `as_nanos()` returns `u128`, whose maximum is about twice `i128::MAX`, so
	/// the refusal is reachable only for a hand-built `Duration` of more than
	/// roughly 5.39x10^21 years - far past any value a clock can produce.
	fn try_from(duration: Duration) -> Result<Self, Self::Error> {
		let nanos = duration.as_nanos();
		i128::try_from(nanos).map(|nanos| Self { nanos }).map_err(|_| "Duration: nanoseconds exceed i128::MAX")
	}
}

impl TryFrom<TimeDelta> for Duration {
	/// The error type for failed conversions.
	type Error = &'static str;

	/// Convert a `TimeDelta` to `std::time::Duration`.
	///
	/// Returns an error if the `TimeDelta` is negative (a `Duration` cannot be
	/// negative) or if its nanosecond count exceeds `u64::MAX`.
	fn try_from(td: TimeDelta) -> Result<Self, Self::Error> {
		if td.nanos < 0 {
			return Err("Duration: TimeDelta is negative");
		}
		// The branch above guarantees a non-negative `nanos`.
		u64::try_from(td.nanos).map(Self::from_nanos).map_err(|_| "Duration: TimeDelta nanoseconds exceed u64::MAX")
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
		// compiled out by `cargo build --release`, where `-i128::MIN` wraps back to
		// `i128::MIN` and returns a delta of the same sign.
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
			remaining = if remaining == i128::MIN { i128::MAX } else { -remaining };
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
