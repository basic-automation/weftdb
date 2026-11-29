use anyhow::{bail, Result};
use bigdecimal::{BigDecimal, Zero};
use serde::{Deserialize, Serialize};

use crate::types::MeasurementVector;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Relative {
	vector: MeasurementVector,
	max_x: BigDecimal,
	max_y: BigDecimal,
}

impl Relative {
	#[must_use]
	pub const fn new(vector: MeasurementVector, max_x: BigDecimal, max_y: BigDecimal) -> Self {
		Self { vector, max_x, max_y }
	}

	#[must_use]
	pub const fn vector(&self) -> &MeasurementVector {
		&self.vector
	}

	#[must_use]
	pub const fn max_x(&self) -> &BigDecimal {
		&self.max_x
	}

	#[must_use]
	pub const fn max_y(&self) -> &BigDecimal {
		&self.max_y
	}

	pub fn set_vector(&mut self, vector: MeasurementVector) {
		self.vector = vector;
	}

	pub fn set_max_x(&mut self, max_x: BigDecimal) {
		self.max_x = max_x;
	}

	pub fn set_max_y(&mut self, max_y: BigDecimal) {
		self.max_y = max_y;
	}
}

/// Single source of truth for computing [`Relative`] values from raw measurement vectors.
///
/// `Batch::relative_analysis` (the batch producer) and the pattern fallback in
/// `build_patterns_queue` both use this function, so the divide-by-span logic lives
/// in exactly one place (B-ANALYSIS-3, issue #893).
///
/// Computation: for each input vector, the location is divided by the span of all
/// locations (`max - min`) and the amplitude is divided by the span of all
/// amplitudes. The returned [`Relative`] stores the divided vector and the two spans.
///
/// # Errors
///
/// - Empty `vectors` → `Err` with a descriptive message.
/// - Either computed span is zero → `Err`. A batch with one distinct location or one
///   distinct amplitude has no meaningful relative geometry, and the fallback used to
///   paper over that by substituting `BigDecimal::from(0)`, storing relatives no
///   consumer could interpret.
///
/// # Examples
///
/// ```
/// use weftdb::{relative_from_vectors, MeasurementVector};
///
/// let relatives = relative_from_vectors(&[MeasurementVector::new(1.into(), 10.into()), MeasurementVector::new(3.into(), 30.into())]).unwrap();
///
/// // Spans are ranges, stored on every relative: 3 - 1 and 30 - 10.
/// assert_eq!(relatives[0].max_x().to_string(), "2");
/// assert_eq!(relatives[0].max_y().to_string(), "20");
///
/// // The stored vector is already divided by them: 1 / 2.
/// assert_eq!(relatives[0].vector().location().to_string(), "0.5");
/// ```
pub fn relative_from_vectors(vectors: &[MeasurementVector]) -> Result<Vec<Relative>> {
	if vectors.is_empty() {
		bail!("No valid locations or amplitudes found in measurements");
	}

	let locations: Vec<BigDecimal> = vectors.iter().map(|v| v.location().clone()).collect();
	let amplitudes: Vec<BigDecimal> = vectors.iter().map(|v| v.amplitude().clone()).collect();

	let min_location = locations.iter().min().cloned().ok_or_else(|| anyhow::anyhow!("Failed to find min location"))?;
	let max_location = locations.iter().max().cloned().ok_or_else(|| anyhow::anyhow!("Failed to find max location"))?;
	let span_x = max_location - min_location;

	let min_amplitude = amplitudes.iter().min().cloned().ok_or_else(|| anyhow::anyhow!("Failed to find min amplitude"))?;
	let max_amplitude = amplitudes.iter().max().cloned().ok_or_else(|| anyhow::anyhow!("Failed to find max amplitude"))?;
	let span_y = max_amplitude - min_amplitude;

	if span_x.is_zero() || span_y.is_zero() {
		bail!("Cannot perform relative analysis: span is zero");
	}

	let relatives: Vec<Relative> = vectors
		.iter()
		.map(|vector| {
			let relative_location = vector.location() / &span_x;
			let relative_amplitude = vector.amplitude() / &span_y;
			let divided = MeasurementVector::new(relative_location, relative_amplitude);
			Relative::new(divided, span_x.clone(), span_y.clone())
		})
		.collect();

	Ok(relatives)
}
