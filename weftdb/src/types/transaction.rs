use std::{fmt::Display, time::SystemTime};

use chrono::{DateTime, Utc};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TxId(Uuid);

impl TxId {
	#[must_use]
	pub fn new() -> Self {
		Self(Uuid::new_v4())
	}

	#[must_use]
	pub const fn from_uuid(uuid: Uuid) -> Self {
		Self(uuid)
	}

	#[must_use]
	pub const fn as_uuid(&self) -> Uuid {
		self.0
	}
}

impl Default for TxId {
	fn default() -> Self {
		Self::new()
	}
}

impl Display for TxId {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}", self.0)
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Transaction {
	id: TxId,
	message: String,
	created_at: DateTime<Utc>,
}

impl Transaction {
	/// Creates a transaction, stamping it with the current wall-clock time.
	///
	/// # Panics
	///
	/// Panics if the system clock reads before the Unix epoch.
	#[must_use]
	pub fn new(id: Option<TxId>, message: String) -> Self {
		let now_ms = i64::try_from(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).expect("clock before epoch").as_millis()).unwrap_or(i64::MAX);
		Self { id: id.unwrap_or_default(), message, created_at: chrono::DateTime::from_timestamp_millis(now_ms).unwrap_or_default() }
	}

	#[must_use]
	pub const fn id(&self) -> TxId {
		self.id
	}

	#[must_use]
	pub fn message(&self) -> &str {
		&self.message
	}

	#[must_use]
	pub const fn created_at(&self) -> DateTime<Utc> {
		self.created_at
	}
}
