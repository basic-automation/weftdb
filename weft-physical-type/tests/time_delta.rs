//! Tests for [`TimeDelta`] — integer-nanosecond duration newtype.
//!
//! Pins the ±5×10²¹‑year range, checked arithmetic, accessor truncation,
//! ordering, `TryFrom<->std::time::Duration` round-trip, overflow sensitivity,
//! and the new `*_i64` narrow helpers.
#![forbid(clippy::pedantic, clippy::nursery, clippy::all)]

use std::{
	convert::TryFrom, panic::{catch_unwind, AssertUnwindSafe}, time::Duration
};

use weft_physical_type::time_delta::TimeDelta;

// ---------------------------------------------------------------------------
// Range boundary: i128 nanosecond store (~5.39×10²¹ years)
// ---------------------------------------------------------------------------

#[test]
fn range_max_nanos_is_i128_max() {
	assert_eq!(TimeDelta::MAX.num_nanoseconds(), i128::MAX);
}

#[test]
fn range_min_nanos_is_i128_min() {
	assert_eq!(TimeDelta::MIN.num_nanoseconds(), i128::MIN);
}

#[test]
fn range_days_1_million_fits() {
	// Before the i128 widening `from_days(1_000_000)` panicked. Now it fits
	// trivially.
	let d = TimeDelta::days(1_000_000).expect("1M days must be representable in i128 ns");
	assert_eq!(d.num_days(), i128::from(1_000_000));
}

#[test]
fn range_span_of_a_million_years() {
	// A million years as 365‑day years (~365M days) is well inside i128 ns.
	let days = 365_000_000_i128;
	let td = TimeDelta::days(365_000_000).expect("365M days fits i128 ns");
	match td.num_days() {
		d if d == days => (),
		d => panic!("expected {days} days but got {d}"),
	}
}

#[test]
fn range_utc_span_fits() {
	// weftdb's DateTime<Utc> defends about ±262,000 years (~95M days), which
	// must fit without overflow.
	let days_in_262ky = 262_000 * 365;
	let td = TimeDelta::days(days_in_262ky).expect("262,000 years of days fits i128 ns");
	assert_eq!(td.num_days(), i128::from(days_in_262ky));
}

// ---------------------------------------------------------------------------
// Constructor × accessor round-trips
// ---------------------------------------------------------------------------

#[test]
fn nanos_round_trip() {
	let v = TimeDelta::nanos(42);
	assert_eq!(v.num_nanoseconds(), i128::from(42));
}

#[test]
fn micros_round_trip_positive() {
	let v = TimeDelta::micros(7).expect("7 µs fits");
	assert_eq!(v.num_nanoseconds(), i128::from(7_000));
	assert_eq!(v.num_microseconds(), i128::from(7));
}

#[test]
fn micros_round_trip_negative() {
	// Negative values must round-trip losslessly.
	let v = TimeDelta::micros(-7).expect("-7 µs fits");
	assert_eq!(v.num_nanoseconds(), i128::from(-7_000));
	assert_eq!(v.num_microseconds(), i128::from(-7));
}

#[test]
fn millis_round_trip_positive() {
	let v = TimeDelta::millis(1234).expect("1234 ms fits");
	assert_eq!(v.num_nanoseconds(), i128::from(1_234_000_000));
	assert_eq!(v.num_milliseconds(), i128::from(1234));
}

#[test]
fn millis_round_trip_negative() {
	let v = TimeDelta::millis(-5678).expect("-5678 ms fits");
	assert_eq!(v.num_milliseconds(), i128::from(-5678));
}

#[test]
fn seconds_round_trip_positive() {
	let v = TimeDelta::seconds(42).expect("42 s fits");
	assert_eq!(v.num_nanoseconds(), 42_000_000_000_i128);
	assert_eq!(v.num_seconds(), i128::from(42));
}

#[test]
fn seconds_round_trip_negative() {
	let v = TimeDelta::seconds(-42).expect("-42 s fits");
	assert_eq!(v.num_seconds(), i128::from(-42));
}

#[test]
fn minutes_round_trip_positive() {
	let v = TimeDelta::minutes(5).expect("5 min fits");
	assert_eq!(v.num_nanoseconds(), 5_i128 * 60 * 1_000_000_000);
	assert_eq!(v.num_minutes(), i128::from(5));
}

#[test]
fn minutes_round_trip_negative() {
	let v = TimeDelta::minutes(-5).expect("-5 min fits");
	assert_eq!(v.num_minutes(), i128::from(-5));
}

#[test]
fn hours_round_trip_positive() {
	let v = TimeDelta::hours(3).expect("3 h fits");
	assert_eq!(v.num_nanoseconds(), 3_i128 * 3600 * 1_000_000_000);
	assert_eq!(v.num_hours(), i128::from(3));
}

#[test]
fn hours_round_trip_negative() {
	let v = TimeDelta::hours(-3).expect("-3 h fits");
	assert_eq!(v.num_hours(), i128::from(-3));
}

#[test]
fn days_round_trip_positive() {
	let v = TimeDelta::days(100).expect("100 days fits");
	assert_eq!(v.num_nanoseconds(), i128::from(100) * i128::from(86_400) * i128::from(1_000_000_000));
	assert_eq!(v.num_days(), i128::from(100));
}

#[test]
fn days_round_trip_negative() {
	let v = TimeDelta::days(-100).expect("-100 days fits");
	assert_eq!(v.num_days(), i128::from(-100));
}

// ---------------------------------------------------------------------------
// Accessor truncation direction for negatives (toward zero)
// ---------------------------------------------------------------------------

#[test]
fn negative_truncation_toward_zero() {
	// -36.5 hours = -(36.5 * 3600 * 1e9) ns.
	// num_hours() divides i128 / NANOS_PER_HOUR, truncating toward zero.
	// All values fit i64; compute in i64 to pass to nanos(i64).
	let nanos = -(36_i64 * 3_600_000_000_000_i64 + 3_600_000_000_000_i64 / 2);
	let td = TimeDelta::nanos(nanos);

	// -36.5 hours → -36 hours (truncation toward zero).
	// This differs from chrono::Duration::num_hours() which truncates toward
	// minus infinity and would yield -37 hours.
	assert_eq!(td.num_hours(), i128::from(-36), "TimeDelta truncates toward zero (not toward -inf like chrono)");

	// Same for seconds: -(90.5 s) → -90 s.
	let secs = TimeDelta::nanos(-90_500_000_000);
	assert_eq!(secs.num_seconds(), i128::from(-90), "num_seconds truncates toward zero");

	// num_days() on negative partial day: -(12*3600+1)s → 0 days (not -1).
	let partial = TimeDelta::nanos(-(12_i64 * 3600_i64 + 1_i64) * 1_000_000_000_i64);
	assert_eq!(partial.num_days(), 0_i128, "num_days truncates toward zero for negative partial day");
}

// ---------------------------------------------------------------------------
// Checked arithmetic overflow at MAX/MIN
// ---------------------------------------------------------------------------

#[test]
fn checked_add_overflow_max() {
	let a = TimeDelta::MAX;
	let b = TimeDelta::nanos(1);
	assert!(a.checked_add(b).is_none(), "MAX + 1 ns should overflow");
}

#[test]
fn checked_add_overflow_min() {
	let a = TimeDelta::MIN;
	let b = TimeDelta::nanos(-1);
	assert!(a.checked_add(b).is_none(), "MIN + (-1 ns) should overflow");
}

#[test]
fn checked_add_ok() {
	let a = TimeDelta::seconds(100).expect("100 s fits");
	let b = TimeDelta::seconds(200).expect("200 s fits");
	let c = a.checked_add(b).expect("100 + 200 s should fit");
	assert_eq!(c.num_seconds(), i128::from(300));
}

#[test]
fn checked_sub_overflow_max() {
	let a = TimeDelta::MAX;
	let b = TimeDelta::nanos(-1);
	assert!(a.checked_sub(b).is_none(), "MAX - (-1 ns) should overflow");
}

#[test]
fn checked_sub_overflow_min() {
	let a = TimeDelta::MIN;
	let b = TimeDelta::nanos(1);
	assert!(a.checked_sub(b).is_none(), "MIN - 1 ns should overflow");
}

#[test]
fn checked_sub_ok() {
	let a = TimeDelta::seconds(100).expect("100 s fits");
	let b = TimeDelta::seconds(200).expect("200 s fits");
	let c = a.checked_sub(b).expect("100 - 200 s should fit");
	assert_eq!(c.num_seconds(), i128::from(-100));
}

#[test]
fn checked_mul_overflow() {
	// Build a large TimeDelta via days(i64::MAX) which is well inside i128,
	// then multiply by a scalar big enough to overflow i128.
	let a = TimeDelta::days(i64::MAX).expect("i64::MAX days fits i128 ns");
	// a.nanos ≈ 7.97e32; multiplying by 300_000 exceeds i128::MAX (~1.7e38).
	assert!(a.checked_mul(300_000).is_none(), "MAX days × 300_000 should overflow i128");
}

#[test]
fn checked_mul_ok() {
	let a = TimeDelta::nanos(1_000_000_000); // 1 second
	let b = a.checked_mul(5).expect("1s * 5 fits");
	assert_eq!(b.num_nanoseconds(), 5_000_000_000_i128);
}

#[test]
fn checked_mul_i32_overflow() {
	let a = TimeDelta::days(i64::MAX).expect("i64::MAX days fits i128 ns");
	assert!(a.checked_mul_i32(300_000_i32).is_none(), "MAX days × 300_000 i32 should overflow i128");
}

#[test]
fn checked_mul_u32_overflow() {
	let a = TimeDelta::days(i64::MAX).expect("i64::MAX days fits i128 ns");
	assert!(a.checked_mul_u32(300_000_u32).is_none(), "MAX days × 300_000 u32 should overflow i128");
}

#[test]
fn checked_div_by_zero() {
	let a = TimeDelta::nanos(42);
	assert!(a.checked_div(0).is_none(), "div by zero should be None");
}

#[test]
fn checked_div_min_by_neg_one() {
	let a = TimeDelta::MIN;
	assert!(a.checked_div(-1).is_none(), "i128::MIN / -1 should overflow");
}

#[test]
fn checked_div_ok() {
	let a = TimeDelta::nanos(1000);
	let b = a.checked_div(3).expect("1000 / 3 fits");
	assert_eq!(b.num_nanoseconds(), i128::from(333));
}

#[test]
fn checked_neg_min_is_none() {
	assert!(TimeDelta::MIN.checked_neg().is_none(), "-i128::MIN ns does not fit i128");
}

#[test]
fn checked_neg_ok_and_zero() {
	assert_eq!(TimeDelta::nanos(-2_500).checked_neg().map(TimeDelta::num_nanoseconds), Some(i128::from(2_500)),);
	assert_eq!(TimeDelta::ZERO.checked_neg().map(TimeDelta::num_nanoseconds), Some(0_i128),);
}

#[test]
fn checked_rem_zero_is_none() {
	assert!(TimeDelta::nanos(7).checked_rem(0).is_none(), "rem by zero should be None");
}

#[test]
fn checked_rem_min_by_neg_one_is_none() {
	assert!(TimeDelta::MIN.checked_rem(-1).is_none(), "i128::MIN % -1 should overflow");
}

#[test]
fn checked_rem_ok_truncates_toward_zero() {
	// Matches Rust's `%` sign rule: the remainder takes the dividend's sign.
	assert_eq!(TimeDelta::nanos(-7).checked_rem(4).map(TimeDelta::num_nanoseconds), Some(i128::from(-3)),);
	assert_eq!(TimeDelta::nanos(7).checked_rem(-4).map(TimeDelta::num_nanoseconds), Some(i128::from(3)),);
}

// ---------------------------------------------------------------------------
// Ordering and equality across mixed units
// ---------------------------------------------------------------------------

#[test]
fn equality_across_units() {
	let a = TimeDelta::seconds(1).expect("1 s");
	let b = TimeDelta::millis(1000).expect("1000 ms");
	assert_eq!(a, b, "1 second == 1000 milliseconds");
}

#[test]
fn ordering_positive() {
	let small = TimeDelta::seconds(1).expect("1 s");
	let large = TimeDelta::hours(1).expect("1 h");
	assert!(small < large, "1 second < 1 hour");
	assert!(large > small, "1 hour > 1 second");
}

#[test]
fn ordering_negative() {
	let negative = TimeDelta::seconds(-1).expect("-1 s");
	let zero = TimeDelta::ZERO;
	assert!(negative < zero, "-1 second < 0");
	assert!(zero > negative, "0 > -1 second");
}

#[test]
fn ordering_via_default() {
	// Default is 0, so this tests PartialOrd/Ord against Default.
	let d = TimeDelta::default();
	assert_eq!(d, TimeDelta::ZERO);
	assert!(d >= TimeDelta::nanos(-1));
	assert!(d <= TimeDelta::nanos(1));
}

#[test]
fn hash_equality() {
	// The derive(Hash) compiles and equal values compare equal.
	let a = TimeDelta::seconds(60).expect("60 s");
	let b = TimeDelta::minutes(1).expect("1 min");
	assert_eq!(a, b);
}

// ---------------------------------------------------------------------------
// TryFrom<std::time::Duration> round-trip
// ---------------------------------------------------------------------------

#[test]
fn try_from_duration_round_trip() {
	let dur = Duration::from_secs(123);
	let td = TimeDelta::try_from(dur).expect("123 s fits TimeDelta");
	assert_eq!(td.num_seconds(), i128::from(123));

	// And back — positive TimeDelta → Duration.
	let dur_back = Duration::try_from(td).expect("positive TimeDelta converts");
	assert_eq!(dur_back.as_nanos(), 123_000_000_000_u128);
}

#[test]
fn try_from_duration_max_nanos() {
	let dur = Duration::from_nanos(u64::MAX);
	// u64::MAX fits i128::MAX trivially (i128::MAX > u64::MAX).
	let td = TimeDelta::try_from(dur).expect("u64::MAX ns fits i128");
	assert_eq!(td.num_nanoseconds(), i128::from(u64::MAX));
}

#[test]
fn try_from_duration_zero() {
	let dur = Duration::ZERO;
	let td = TimeDelta::try_from(dur).expect("zero fits");
	assert_eq!(td, TimeDelta::ZERO);
}

#[test]
fn negative_timedelta_refuses_duration_conversion() {
	let td = TimeDelta::seconds(-1).expect("-1 s fits TimeDelta");
	assert!(Duration::try_from(td).is_err(), "negative TimeDelta must not convert to std::time::Duration");
}

#[test]
fn min_timedelta_refuses_duration_conversion() {
	assert!(Duration::try_from(TimeDelta::MIN).is_err(), "TimeDelta::MIN must not convert to std::time::Duration");
}

// ---------------------------------------------------------------------------
// Narrow helpers: nanos_i64 / millis_i64 / seconds_i64
// ---------------------------------------------------------------------------

#[test]
fn nanos_i64_inside_range() {
	let td = TimeDelta::nanos(i64::MAX);
	assert_eq!(td.nanos_i64(), Some(i64::MAX));
}

#[test]
fn nanos_i64_too_large_returns_none() {
	let one = TimeDelta::nanos(1);
	let max_plus_1 = TimeDelta::nanos(i64::MAX).checked_add(one).expect("i64::MAX + 1 fits i128");
	assert!(max_plus_1.nanos_i64().is_none(), "i64::MAX + 1 ns should overflow i64");
}

#[test]
fn nanos_i64_negative() {
	let td = TimeDelta::nanos(i64::MIN);
	assert_eq!(td.nanos_i64(), Some(i64::MIN));
}

#[test]
fn nanos_i64_below_min_returns_none() {
	let one = TimeDelta::nanos(1);
	let min_minus_1 = TimeDelta::nanos(i64::MIN).checked_sub(one).expect("i64::MIN - 1 fits i128");
	assert!(min_minus_1.nanos_i64().is_none(), "i64::MIN - 1 ns should overflow i64");
}

#[test]
fn millis_i64_inside_range() {
	let td = TimeDelta::millis(9_223_372_203_685).expect("~9T ms fits i128");
	// 9_223_372_203_685 ms is well within i64.
	assert_eq!(td.millis_i64(), Some(9_223_372_203_685_i64));
}

#[test]
fn millis_i64_overflow_returns_none() {
	// 107,000,000,000 days is the smallest round day count whose millisecond count
	// exceeds i64::MAX: 1.07e11 d x 8.64e7 ms/d = 9.2448e18 ms, against
	// i64::MAX = 9.223372036854775807e18 ms. (The value this test used before the
	// i128 widening, 10e9 days, is only 8.64e17 ms and fits i64 - it overflowed
	// back when the backing store was itself an i64 nanosecond count.)
	let td = TimeDelta::days(107_000_000_000).expect("107B days fits i128 ns");
	assert!(td.millis_i64().is_none(), "107B days = 9.24e18 ms overflows i64 ms");
	let huge = TimeDelta::days(i64::MAX).expect("i64::MAX days fits i128 ns");
	assert!(huge.millis_i64().is_none(), "i64::MAX days is ~8e23 ms, far past i64");
}

#[test]
fn seconds_i64_max_boundary() {
	let td = TimeDelta::seconds(i64::MAX).expect("i64::MAX seconds fits i128 ns");
	assert_eq!(td.seconds_i64(), Some(i64::MAX));
}

#[test]
fn seconds_i64_overflow_returns_none() {
	// i64::MAX + 1 seconds.
	let one = TimeDelta::seconds(1).expect("1 s");
	let max_plus_1 = TimeDelta::seconds(i64::MAX).expect("i64::MAX s").checked_add(one).expect("i64::MAX s + 1 s fits i128");
	assert!(max_plus_1.seconds_i64().is_none(), "i64::MAX s + 1 s overflows i64 seconds");
}

// ---------------------------------------------------------------------------
// Display output
// ---------------------------------------------------------------------------

#[test]
fn display_zero() {
	assert_eq!(format!("{}", TimeDelta::ZERO), "0ns");
}

#[test]
fn display_sub_second() {
	assert_eq!(format!("{}", TimeDelta::nanos(500_000_000)), "500ms");
}

#[test]
fn display_negative() {
	let td = TimeDelta::nanos(-(2 * 86_400_000_000_000 + 3_600_000_000_000));
	let s = format!("{td}");
	assert!(s.starts_with('-'), "negative durations display with minus prefix");
	assert_eq!(s, "-2d 1h", "explicit negative Display format");
}

#[test]
fn display_max() {
	// i128::MAX as nanoseconds: ~1.97e24 days, which is the new MAX.
	let s = format!("{}", TimeDelta::MAX);
	// Verified: i128::MAX = 1969226660422097589487121d + 13h 41m 55s 884ms 105µs 727ns.
	assert_eq!(s, "1969226660422097589487121d 13h 41m 55s 884ms 105µs 727ns");
}

#[test]
fn display_full_breakdown() {
	// Compute in i64 / u64 since the values are small, then pass to nanos(i64).
	let ns = 2_i64 * 86_400_000_000_000_i64 + 3_i64 * 3_600_000_000_000_i64 + 4_i64 * 60_000_000_000_i64 + 5_i64 * 1_000_000_000_i64 + 6_i64 * 1_000_000_i64 + 7_i64 * 1000_i64 + 8_i64;
	let td = TimeDelta::nanos(ns);
	let s = format!("{td}");
	assert_eq!(s, "2d 3h 4m 5s 6ms 7µs 8ns");
}

// ---------------------------------------------------------------------------
// Operator overflow (must panic, never saturate)
// ---------------------------------------------------------------------------

#[test]
fn add_panics_on_overflow() {
	let panicked = catch_unwind(AssertUnwindSafe(|| {
		let _ = TimeDelta::MAX + TimeDelta::nanos(1);
	}))
	.is_err();
	assert!(panicked, "MAX + 1 ns must panic");
}

#[test]
fn sub_panics_on_overflow() {
	let panicked = catch_unwind(AssertUnwindSafe(|| {
		let _ = TimeDelta::MIN - TimeDelta::nanos(1);
	}))
	.is_err();
	assert!(panicked, "MIN - 1 ns must panic");
}

#[test]
fn neg_panics_on_min() {
	let panicked = catch_unwind(AssertUnwindSafe(|| {
		let _ = -TimeDelta::MIN;
	}))
	.is_err();
	assert!(panicked, "-TimeDelta::MIN must panic");
}

#[test]
fn mul_panics_on_overflow() {
	// Build a value whose nanos exceed i128::MAX / 2 via days + mul chain.
	let big = TimeDelta::days(i64::MAX).expect("i64::MAX days fits i128 ns");
	let panicked = catch_unwind(AssertUnwindSafe(|| {
		let _ = big * 300_000;
	}))
	.is_err();
	assert!(panicked, "MAX days × 300_000 must panic");
}

#[test]
fn div_panics_on_zero() {
	let panicked = catch_unwind(AssertUnwindSafe(|| {
		let _ = TimeDelta::nanos(1) / 0;
	}))
	.is_err();
	assert!(panicked, "div by zero must panic");
}

#[test]
fn div_panics_on_min_by_neg_one() {
	let panicked = catch_unwind(AssertUnwindSafe(|| {
		let _ = TimeDelta::MIN / (-1);
	}))
	.is_err();
	assert!(panicked, "MIN / -1 must panic");
}

#[test]
fn rem_panics_on_zero() {
	let panicked = catch_unwind(AssertUnwindSafe(|| {
		let _ = TimeDelta::nanos(1) % 0;
	}))
	.is_err();
	assert!(panicked, "rem by zero must panic");
}

// `MIN % -1` is pinned through `checked_rem` rather than the operator: clippy's
// `modulo_one` forbids writing a literal `% -1` at all, and the guard under test is the
// same one `checked_rem_min_by_neg_one_is_none` already asserts. `rem_panics_on_zero`
// pins the panic path of the operator.

// ---------------------------------------------------------------------------
// Neg operator
// ---------------------------------------------------------------------------

#[test]
fn neg_positive() {
	let td = TimeDelta::seconds(5).expect("5 s");
	assert_eq!(-td, TimeDelta::seconds(-5).expect("-5 s"));
}

#[test]
fn neg_negative() {
	let td = TimeDelta::seconds(-5).expect("-5 s");
	assert_eq!(-td, TimeDelta::seconds(5).expect("5 s"));
}

#[test]
fn neg_zero() {
	assert_eq!(-TimeDelta::ZERO, TimeDelta::ZERO);
}

// ---------------------------------------------------------------------------
// ZERO constant and Default derive
// ---------------------------------------------------------------------------

#[test]
fn zero_is_default() {
	assert_eq!(TimeDelta::ZERO, TimeDelta::default());
	assert_eq!(TimeDelta::ZERO.num_nanoseconds(), 0_i128);
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

// (No local unit constants: every expectation is written as an `i128` literal or
// computed from the accessors themselves, so a duplicated table of `NANOS_PER_*`
// here would be dead code that drifts from the crate.)
