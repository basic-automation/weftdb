//! TSBS's devops queries answered by `QuestDB` with the SQL TSBS itself generates for it (TAG-12,
//! #341).
//!
//! TSBS's `QuestDB` loader (`cmd/tsbs_load_questdb`) creates no table: it streams the file's ILP
//! lines and lets the server create `cpu` from them, so the tags become `SYMBOL` columns, the `58i`
//! integer fields become `LONG` columns, and the designated timestamp is a column named
//! `timestamp`. The layout here is that table, declared up front as TSBS's own commented-out
//! `CREATE TABLE` in `creator.go` declares it (`LONG` fields, `TIMESTAMP`, `PARTITION BY DAY`), as a
//! WAL table, with `hostname` the only tag, as in [`crate::tsbs_timescale`]. The rows go over QWP,
//! `QuestDB`'s own ingest protocol, as the other `QuestDB` arms load ([`crate::questdb`]); TSBS's
//! raw ILP over TCP is the older path to the same table. The table is named per load instead of
//! `cpu`, so loads alive at once do not collide, and [`sql`] writes that name where TSBS writes
//! `cpu`.
//!
//! [`sql`] writes each query as `tsbs_generate_queries` writes it for `QuestDB`
//! (`cmd/tsbs_generate_queries/databases/questdb/devops.go`). TSBS writes the window as RFC 3339,
//! **whole seconds**, so as for `ClickHouse` the window asked is the instance's with both ends
//! floored to the second ([`crate::TsbsArm::asked`]). Three of TSBS's queries do not ask what the
//! other engines' versions ask, and the choices are in `DECISIONS.md` 2026-12-03:
//!
//! - `double-groupby` is `SAMPLE BY 1h GROUP BY timestamp, hostname`, which `QuestDB` 10 refuses
//!   ("must not contain both GROUP BY and SAMPLE BY"). The `GROUP BY` line is dropped: a keyed
//!   `SAMPLE BY` already groups by the selected `hostname`, so the question is unchanged. As for
//!   the other engines, `sum(m)` and `count()` are asked beside TSBS's `avg(m)`, and each `avg`
//!   must be exactly `sum / count` (`tsbs_timescale::checked_host_hour`).
//! - `cpu-max-all` selects `hour(timestamp)`, the hour **of the day** (0–23), not the bucket's
//!   start, and has no `ORDER BY`. Its answer cannot place a bucket on a day, so it is gated as the
//!   multiset of (hour of day, MAX row) pairs against the reference's buckets mapped the same way
//!   ([`by_hour_of_day`]).
//! - `groupby-orderby-limit` is `SAMPLE BY 1m LIMIT 5` with no `ORDER BY … DESC`, so it returns
//!   the **earliest** five minutes before the end, not the latest five. It is gated against that
//!   ([`crate::tsbs::TsbsCpu::groupby_orderby_limit_earliest`]). Its timing therefore measures a
//!   different question from the other arms' `groupby-orderby-limit`, and must not be compared
//!   with theirs.
//!
//! The row order of `single-groupby`, `high-cpu-*`, `double-groupby` and `lastpoint` is imposed in
//! this client, as for the other engines; `groupby-orderby-limit` keeps the server's order, which
//! is what its `LIMIT` picks by.

use std::sync::{
	atomic::{AtomicU64, Ordering}, Arc, Mutex
};

use questdb::{
	egress::{column::ColumnView, reader::Reader}, ingress::{AckLevel, Sender, TimestampMicros}
};

use crate::{
	questdb::{wait_applied, Server}, tsbs::{CpuReading, HourMax, MinuteMax, QueryInstance, TsbsAnswer, TsbsCpu, TsbsQuery, CPU_METRICS}, tsbs_timescale::checked_host_hour
};

/// Counter distinguishing tables of loads alive at once.
static NEXT_TABLE: AtomicU64 = AtomicU64::new(0);

/// One second in nanoseconds.
const SECOND_NS: i64 = 1_000_000_000;

/// One hour in nanoseconds.
const HOUR_NS: i64 = 3_600 * SECOND_NS;

/// One day in nanoseconds.
const DAY_NS: i64 = 24 * HOUR_NS;

/// `ts_ns` as Go's `time.RFC3339` writes a UTC instant (`2006-01-02T15:04:05Z`): the fraction
/// dropped, which floors an instant after 1970.
fn rfc3339(ts_ns: i64) -> String {
	chrono::DateTime::from_timestamp_nanos(ts_ns.div_euclid(SECOND_NS) * SECOND_NS).format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// TSBS's `getSelectAggClauses`: `agg(m) AS agg_m` for each metric.
fn agg_clauses(agg: &str, metrics: &[&str]) -> String {
	metrics.iter().map(|m| format!("{agg}({m}) AS {agg}_{m}")).collect::<Vec<_>>().join(", ")
}

/// The first `metrics` of [`CPU_METRICS`], refusing a count TSBS refuses.
fn first_metrics(metrics: usize) -> anyhow::Result<&'static [&'static str]> {
	anyhow::ensure!((1..=CPU_METRICS.len()).contains(&metrics), "a TSBS query takes 1 to {} metrics, not {metrics}", CPU_METRICS.len());
	Ok(&CPU_METRICS[..metrics])
}

/// TSBS's host list, `'a', 'b'`, quotes doubled.
fn host_list(hosts: &[String]) -> String {
	hosts.iter().map(|h| format!("'{}'", h.replace('\'', "''"))).collect::<Vec<_>>().join(", ")
}

/// The SQL `tsbs_generate_queries` writes for `QuestDB` for one instance of `query`, over `table`
/// in place of `cpu`.
///
/// `double-groupby` drops TSBS's `GROUP BY` line and also asks `sum` and `count()` (see the
/// module notes).
///
/// # Errors
///
/// A metric count TSBS refuses.
pub fn sql(query: TsbsQuery, instance: &QueryInstance, table: &str) -> anyhow::Result<String> {
	let (start, end) = (rfc3339(instance.start_ns), rfc3339(instance.end_ns));
	Ok(match query {
		TsbsQuery::SingleGroupby { metrics, .. } => format!("\n\t\tSELECT timestamp,\n\t\t\t{}\n\t\tFROM {table}\n\t\tWHERE hostname IN ({})\n\t\t  AND timestamp >= '{start}'\n\t\t  AND timestamp < '{end}'\n\t\tSAMPLE BY 1m", agg_clauses("max", first_metrics(metrics)?), host_list(&instance.hosts)),
		TsbsQuery::CpuMaxAll { .. } => format!("\n\t\tSELECT\n\t\t\thour(timestamp) AS hour,\n\t\t\t{}\n\t\tFROM {table}\n\t\tWHERE hostname IN ({})\n\t\t  AND timestamp >= '{start}'\n\t\t  AND timestamp < '{end}'\n\t\tSAMPLE BY 1h", agg_clauses("max", &CPU_METRICS), host_list(&instance.hosts)),
		TsbsQuery::HighCpu { hosts: 0, .. } => format!("\n\t\t      SELECT *\n\t\t      FROM {table}\n\t\t      WHERE usage_user > 90.0\n\t\t       AND timestamp >= '{start}'\n\t\t       AND timestamp < '{end}'"),
		TsbsQuery::HighCpu { .. } => format!("\n\t\t      SELECT *\n\t\t      FROM {table}\n\t\t      WHERE usage_user > 90.0\n\t\t       AND hostname IN ({})\n\t\t       AND timestamp >= '{start}'\n\t\t       AND timestamp < '{end}'", host_list(&instance.hosts)),
		TsbsQuery::GroupbyOrderbyLimit => format!("\n\t\tSELECT timestamp AS minute,\n\t\t\tmax(usage_user)\n\t\tFROM {table}\n\t\tWHERE timestamp < '{end}'\n\t\tSAMPLE BY 1m\n\t\tLIMIT 5"),
		TsbsQuery::DoubleGroupby { metrics, .. } => {
			let metrics = first_metrics(metrics)?;
			let select: Vec<String> = metrics.iter().map(|m| format!("avg({m}) AS avg_{m}, sum({m}) AS sum_{m}")).collect();
			format!("\n\t\tSELECT timestamp, hostname,\n\t\t\t{}, count() AS n\n\t\tFROM {table}\n\t\tWHERE timestamp >= '{start}'\n\t\t  AND timestamp < '{end}'\n\t\tSAMPLE BY 1h", select.join(", "))
		}
		TsbsQuery::Lastpoint => format!("SELECT * FROM {table} latest by hostname"),
	})
}

/// `rows` with each bucket start replaced by its hour of the day, sorted: what TSBS's `QuestDB`
/// `cpu-max-all` can be compared on (see the module notes).
#[must_use]
pub fn by_hour_of_day(rows: Vec<HourMax>) -> Vec<HourMax> {
	let mut out: Vec<HourMax> = rows.into_iter().map(|r| HourMax { hour_ns: r.hour_ns.rem_euclid(DAY_NS).div_euclid(HOUR_NS) * HOUR_NS, max: r.max }).collect();
	out.sort_by(|a, b| a.hour_ns.cmp(&b.hour_ns).then_with(|| a.max.cmp(&b.max)));
	out
}

/// One cell of a QWP answer, in the types TSBS's queries return here.
#[derive(Debug, Clone, PartialEq)]
enum Cell {
	/// A `LONG` or `INT`.
	Int(i64),
	/// A `DOUBLE`.
	Double(f64),
	/// A `SYMBOL`.
	Text(String),
	/// A `TIMESTAMP` or `TIMESTAMP_NS`, in nanoseconds.
	Instant(i64),
	/// NULL.
	Null,
}

/// A QWP answer: the column names, and each row's cells.
#[derive(Debug, Default)]
struct Table {
	names: Vec<String>,
	rows: Vec<Vec<Cell>>,
}

impl Table {
	/// Run `sql` on `reader` and collect every batch.
	fn query(reader: &mut Reader, sql: &str) -> anyhow::Result<Self> {
		let mut cursor = reader.execute(sql)?;
		let mut table = Self::default();
		while let Some(view) = cursor.next_batch()? {
			if table.names.is_empty() {
				table.names = view.schema().columns().iter().map(|c| c.name.clone()).collect();
			}
			let mut columns = Vec::with_capacity(view.column_count());
			for c in 0..view.column_count() {
				let rows = view.row_count();
				columns.push(match view.column(c)? {
					ColumnView::Long(v) => (0..rows).map(|i| if v.is_null(i) { Cell::Null } else { Cell::Int(v.value(i)) }).collect::<Vec<_>>(),
					ColumnView::Int(v) => (0..rows).map(|i| if v.is_null(i) { Cell::Null } else { Cell::Int(i64::from(v.value(i))) }).collect(),
					ColumnView::Double(v) => (0..rows).map(|i| if v.is_null(i) { Cell::Null } else { Cell::Double(v.value(i)) }).collect(),
					ColumnView::Symbol(v) => (0..rows).map(|i| v.resolve(i).map_or(Cell::Null, |s| Cell::Text(s.to_string()))).collect(),
					ColumnView::Timestamp(v) => (0..rows).map(|i| if v.is_null(i) { Cell::Null } else { v.value(i).checked_mul(1_000).map_or(Cell::Null, Cell::Instant) }).collect(),
					ColumnView::TimestampNanos(v) => (0..rows).map(|i| if v.is_null(i) { Cell::Null } else { Cell::Instant(v.value(i)) }).collect(),
					other => anyhow::bail!("questdb: column {c} of a TSBS answer is a {:?}", other.kind()),
				});
			}
			for i in 0..view.row_count() {
				table.rows.push(columns.iter().map(|c| c[i].clone()).collect());
			}
		}
		Ok(table)
	}

	/// The index of the first column named `name`.
	fn column(&self, name: &str) -> anyhow::Result<usize> {
		self.names.iter().position(|n| n == name).ok_or_else(|| anyhow::anyhow!("questdb: no column {name:?} in {:?}", self.names))
	}
}

/// A cell of `row` at `index`.
fn cell(row: &[Cell], index: usize) -> anyhow::Result<&Cell> {
	row.get(index).ok_or_else(|| anyhow::anyhow!("questdb: a row has no cell {index}"))
}

/// An integer cell; NULL is refused.
fn int(row: &[Cell], index: usize) -> anyhow::Result<i64> {
	match cell(row, index)? {
		Cell::Int(v) => Ok(*v),
		other => anyhow::bail!("questdb: {other:?} is not an integer"),
	}
}

/// A `DOUBLE` cell; NULL is refused.
fn double(row: &[Cell], index: usize) -> anyhow::Result<f64> {
	match cell(row, index)? {
		Cell::Double(v) => Ok(*v),
		other => anyhow::bail!("questdb: {other:?} is not a DOUBLE"),
	}
}

/// A timestamp cell, in nanoseconds; NULL is refused.
fn instant(row: &[Cell], index: usize) -> anyhow::Result<i64> {
	match cell(row, index)? {
		Cell::Instant(v) => Ok(*v),
		other => anyhow::bail!("questdb: {other:?} is not a timestamp"),
	}
}

/// A `SYMBOL` cell; NULL is refused.
fn text(row: &[Cell], index: usize) -> anyhow::Result<String> {
	match cell(row, index)? {
		Cell::Text(v) => Ok(v.clone()),
		other => anyhow::bail!("questdb: {other:?} is not a SYMBOL"),
	}
}

/// The ten `usage_*` fields and `timestamp` of a `cpu` row.
fn reading(table: &Table, row: &[Cell]) -> anyhow::Result<CpuReading> {
	let mut values = [0_i64; 10];
	for (slot, metric) in values.iter_mut().zip(CPU_METRICS) {
		*slot = int(row, table.column(metric)?)?;
	}
	Ok(CpuReading { ts_ns: instant(row, table.column("timestamp")?)?, values })
}

/// A bucketed MAX row: the bucket in column 0 (`instant` decodes it), then one MAX per metric.
fn bucket_row(row: &[Cell], metrics: usize, bucket: fn(&[Cell], usize) -> anyhow::Result<i64>) -> anyhow::Result<(i64, Vec<i64>)> {
	Ok((bucket(row, 0)?, (1..=metrics).map(|c| int(row, c)).collect::<anyhow::Result<_>>()?))
}

/// A TSBS `cpu-only` file loaded into `QuestDB` in TSBS's layout, answering TSBS's `QuestDB`
/// queries.
pub struct TsbsQuestDb {
	server: Server,
	table: String,
	/// The QWP reader the queries go through, one query at a time.
	reader: Arc<Mutex<Reader>>,
}

impl std::fmt::Debug for TsbsQuestDb {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("TsbsQuestDb").field("server", &self.server).field("table", &self.table).finish_non_exhaustive()
	}
}

impl Drop for TsbsQuestDb {
	fn drop(&mut self) {
		let _ = self.server.exec(&format!("DROP TABLE IF EXISTS {}", self.table));
	}
}

impl TsbsQuestDb {
	/// Load `cpu` into a fresh table on `server`, in TSBS's layout (see the module notes), over QWP,
	/// and wait until the WAL is applied. Only the queries are timed.
	///
	/// # Errors
	///
	/// A reading not on a whole microsecond (`TIMESTAMP`'s resolution), or a server error.
	pub async fn load(server: Server, cpu: &TsbsCpu) -> anyhow::Result<Self> {
		for (host, readings) in &cpu.hosts {
			if let Some(r) = readings.iter().find(|r| r.ts_ns.rem_euclid(1_000) != 0) {
				anyhow::bail!("{host} has a reading at {} ns, finer than TIMESTAMP's microsecond", r.ts_ns);
			}
		}
		let cpu = cpu.clone();
		tokio::task::spawn_blocking(move || Self::load_blocking(server, &cpu)).await?
	}

	fn load_blocking(server: Server, cpu: &TsbsCpu) -> anyhow::Result<Self> {
		let table = format!("weft_xbench_tsbs_cpu_{}_{}", std::process::id(), NEXT_TABLE.fetch_add(1, Ordering::Relaxed));
		let fields: Vec<String> = CPU_METRICS.iter().map(|m| format!("{m} LONG")).collect();
		server.exec(&format!("CREATE TABLE {table} (hostname SYMBOL, {}, timestamp TIMESTAMP) TIMESTAMP(timestamp) PARTITION BY DAY WAL", fields.join(", ")))?;
		// From here on, dropping `loaded` removes the table whatever fails next.
		let reader = Reader::from_conf(server.conf())?;
		let loaded = Self { server, table, reader: Arc::new(Mutex::new(reader)) };
		let mut sender = Sender::from_conf(loaded.server.conf())?;
		let mut buffer = sender.new_buffer();
		// Half the per-frame cap the server advertises, as the other `QuestDB` arms flush.
		let flush_at = sender.effective_frame_cap()?.0 / 2;
		for (host, readings) in &cpu.hosts {
			for r in readings {
				buffer.table(loaded.table.as_str())?.symbol("hostname", host.as_str())?;
				for (metric, v) in CPU_METRICS.iter().zip(r.values) {
					buffer.column_i64(*metric, v)?;
				}
				buffer.at(TimestampMicros::new(r.ts_ns.div_euclid(1_000)))?;
				if buffer.len() >= flush_at {
					sender.flush(&mut buffer)?;
				}
			}
		}
		if !buffer.is_empty() {
			sender.flush(&mut buffer)?;
		}
		sender.wait(AckLevel::Ok, std::time::Duration::from_secs(600))?;
		drop(sender);
		wait_applied(&loaded.server, &loaded.table)?;
		Ok(loaded)
	}

	/// The table this load lives in.
	#[must_use]
	pub fn table(&self) -> &str {
		&self.table
	}

	/// Answer one instance of `query` with TSBS's SQL for it ([`sql`]) over QWP on tokio's blocking
	/// pool, decoded into the reference's shape. `cpu-max-all` comes back as [`by_hour_of_day`]
	/// rows. The window asked is [`crate::TsbsArm::asked`]'s, at whole seconds.
	///
	/// # Errors
	///
	/// A server error, or a value the decoder refuses (a NULL, a column of an unexpected type, an
	/// inexact sum, an `avg` that is not `sum / count`).
	pub async fn answer(&self, query: TsbsQuery, instance: &QueryInstance) -> anyhow::Result<TsbsAnswer> {
		let statement = sql(query, instance, &self.table)?;
		let reader = Arc::clone(&self.reader);
		let table = tokio::task::spawn_blocking(move || {
			let mut reader = reader.lock().map_err(|_| anyhow::anyhow!("questdb: a query panicked holding the reader"))?;
			Table::query(&mut reader, &statement)
		})
		.await??;
		decode(query, &table)
	}
}

/// `table` as the reference's answer to `query` (see [`TsbsQuestDb::answer`]).
fn decode(query: TsbsQuery, table: &Table) -> anyhow::Result<TsbsAnswer> {
	match query {
		TsbsQuery::SingleGroupby { metrics, .. } => {
			let mut out = table.rows.iter().map(|r| bucket_row(r, metrics, instant).map(|(minute_ns, max)| MinuteMax { minute_ns, max })).collect::<anyhow::Result<Vec<_>>>()?;
			out.sort_by_key(|r| r.minute_ns);
			Ok(TsbsAnswer::Minutes(out))
		}
		TsbsQuery::GroupbyOrderbyLimit => Ok(TsbsAnswer::Minutes(table.rows.iter().map(|r| bucket_row(r, 1, instant).map(|(minute_ns, max)| MinuteMax { minute_ns, max })).collect::<anyhow::Result<_>>()?)),
		TsbsQuery::CpuMaxAll { .. } => {
			let hour_of_day = |row: &[Cell], index: usize| -> anyhow::Result<i64> {
				let hour = int(row, index)?;
				anyhow::ensure!((0..24).contains(&hour), "questdb: hour(timestamp) gave {hour}");
				Ok(hour * HOUR_NS)
			};
			Ok(TsbsAnswer::Hours(by_hour_of_day(table.rows.iter().map(|r| bucket_row(r, CPU_METRICS.len(), hour_of_day).map(|(hour_ns, max)| HourMax { hour_ns, max })).collect::<anyhow::Result<_>>()?)))
		}
		TsbsQuery::HighCpu { .. } => {
			let hostname = table.column("hostname")?;
			let mut out = table.rows.iter().map(|r| Ok((text(r, hostname)?, reading(table, r)?))).collect::<anyhow::Result<Vec<(String, CpuReading)>>>()?;
			out.sort_by(|(ha, a), (hb, b)| ha.cmp(hb).then(a.ts_ns.cmp(&b.ts_ns)));
			Ok(TsbsAnswer::Readings(out))
		}
		TsbsQuery::DoubleGroupby { metrics, .. } => {
			let metrics = first_metrics(metrics)?;
			let (timestamp, hostname, n) = (table.column("timestamp")?, table.column("hostname")?, table.column("n")?);
			let columns = metrics.iter().map(|m| Ok((table.column(&format!("avg_{m}"))?, table.column(&format!("sum_{m}"))?))).collect::<anyhow::Result<Vec<_>>>()?;
			let mut out = table
				.rows
				.iter()
				.map(|r| {
					// `sum` of a `LONG` is a `LONG`; [`checked_host_hour`] refuses one an f64 cannot hold exactly.
					let pairs = columns.iter().map(|&(mean, sum)| Ok((double(r, mean)?, crate::as_f64(int(r, sum)?)))).collect::<anyhow::Result<Vec<_>>>()?;
					checked_host_hour(instant(r, timestamp)?, text(r, hostname)?, int(r, n)?, &pairs)
				})
				.collect::<anyhow::Result<Vec<_>>>()?;
			out.sort_by(|a, b| a.hour_ns.cmp(&b.hour_ns).then_with(|| a.host.cmp(&b.host)));
			Ok(TsbsAnswer::HostHours(out))
		}
		TsbsQuery::Lastpoint => {
			let hostname = table.column("hostname")?;
			let mut out = table.rows.iter().map(|r| Ok((text(r, hostname)?, reading(table, r)?))).collect::<anyhow::Result<Vec<_>>>()?;
			out.sort_by(|(a, _), (b, _)| a.cmp(b));
			Ok(TsbsAnswer::Latest(out))
		}
	}
}

/// Whether TSBS's `QuestDB` SQL for the query type `query` asks a question the other engines' SQL does not.
///
/// True for `cpu-max-all-*` and `groupby-orderby-limit` (see the module notes): their timings are
/// not comparable with the other arms'.
#[must_use]
pub fn asks_another_question(query: &str) -> bool {
	query.starts_with("cpu-max-all-") || query == "groupby-orderby-limit"
}

/// `instance` as TSBS writes it for `QuestDB`: both ends floored to the second.
#[must_use]
pub fn asked(instance: &QueryInstance) -> QueryInstance {
	QueryInstance { hosts: instance.hosts.clone(), start_ns: instance.start_ns.div_euclid(SECOND_NS) * SECOND_NS, end_ns: instance.end_ns.div_euclid(SECOND_NS) * SECOND_NS }
}

/// The reference's answer to the question TSBS's `QuestDB` SQL asks: [`TsbsCpu::answer`]'s, except
/// `cpu-max-all` by hour of the day and `groupby-orderby-limit`'s earliest five minutes (see the
/// module notes).
///
/// # Errors
///
/// As [`TsbsCpu::answer`].
pub fn reference(cpu: &TsbsCpu, query: TsbsQuery, instance: &QueryInstance) -> anyhow::Result<TsbsAnswer> {
	Ok(match (query, cpu.answer(query, instance)?) {
		(TsbsQuery::CpuMaxAll { .. }, TsbsAnswer::Hours(rows)) => TsbsAnswer::Hours(by_hour_of_day(rows)),
		(TsbsQuery::GroupbyOrderbyLimit, _) => TsbsAnswer::Minutes(cpu.groupby_orderby_limit_earliest(instance.end_ns)),
		(_, answer) => answer,
	})
}

impl crate::TsbsArm for TsbsQuestDb {
	fn arm(&self) -> &'static str {
		"questdb"
	}

	fn asked(&self, instance: &QueryInstance) -> QueryInstance {
		asked(instance)
	}

	fn reference(&self, cpu: &TsbsCpu, query: TsbsQuery, instance: &QueryInstance) -> anyhow::Result<TsbsAnswer> {
		reference(cpu, query, instance)
	}

	async fn answer(&self, query: TsbsQuery, instance: &QueryInstance) -> anyhow::Result<TsbsAnswer> {
		Self::answer(self, query, instance).await
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn instance(hosts: &[&str], start_ns: i64, end_ns: i64) -> QueryInstance {
		QueryInstance { hosts: hosts.iter().map(|h| (*h).to_string()).collect(), start_ns, end_ns }
	}

	#[test]
	fn instants_are_rfc3339_whole_seconds_as_tsbs_writes_them() {
		assert_eq!(rfc3339(1_451_606_400_000_000_000), "2016-01-01T00:00:00Z");
		assert_eq!(rfc3339(1_451_606_401_999_999_999), "2016-01-01T00:00:01Z");
	}

	#[test]
	fn the_sql_is_tsbs_s_questdb_sql() {
		let one = instance(&["host_3", "host_1"], 1_451_606_400_500_000_000, 1_451_610_000_000_000_000);
		let single = sql(TsbsQuery::SingleGroupby { metrics: 1, hosts: 2, hours: 1 }, &one, "cpu").expect("sql");
		assert_eq!(single.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>(), ["SELECT timestamp,", "max(usage_user) AS max_usage_user", "FROM cpu", "WHERE hostname IN ('host_3', 'host_1')", "AND timestamp >= '2016-01-01T00:00:00Z'", "AND timestamp < '2016-01-01T01:00:00Z'", "SAMPLE BY 1m"]);
		assert!(sql(TsbsQuery::CpuMaxAll { hosts: 2, hours: 8 }, &one, "cpu").expect("sql").contains("hour(timestamp) AS hour,"));
		let all = sql(TsbsQuery::HighCpu { hosts: 0, hours: 12 }, &one, "cpu").expect("sql");
		assert!(all.contains("WHERE usage_user > 90.0") && !all.contains("hostname IN"), "{all}");
		assert!(sql(TsbsQuery::HighCpu { hosts: 2, hours: 12 }, &one, "cpu").expect("sql").contains("AND hostname IN ('host_3', 'host_1')"));
		let limit = sql(TsbsQuery::GroupbyOrderbyLimit, &one, "cpu").expect("sql");
		assert!(limit.contains("WHERE timestamp < '2016-01-01T01:00:00Z'") && limit.trim_end().ends_with("LIMIT 5") && !limit.contains("ORDER BY"), "{limit}");
		let double = sql(TsbsQuery::DoubleGroupby { metrics: 1, hours: 12 }, &one, "cpu").expect("sql");
		assert!(double.contains("avg(usage_user) AS avg_usage_user, sum(usage_user) AS sum_usage_user, count() AS n") && double.trim_end().ends_with("SAMPLE BY 1h") && !double.contains("GROUP BY"), "{double}");
		assert_eq!(sql(TsbsQuery::Lastpoint, &one, "t").expect("sql"), "SELECT * FROM t latest by hostname");
		assert!(sql(TsbsQuery::DoubleGroupby { metrics: 11, hours: 12 }, &one, "cpu").is_err());
	}

	#[test]
	fn cpu_max_all_is_compared_by_hour_of_the_day() {
		let day = |d: i64, h: i64| 1_451_606_400_000_000_000 + d * DAY_NS + h * HOUR_NS;
		// 23:00 on day 0 and 23:00 on day 1 are the same hour of the day; order does not matter.
		let rows = vec![HourMax { hour_ns: day(1, 23), max: vec![2] }, HourMax { hour_ns: day(0, 23), max: vec![1] }, HourMax { hour_ns: day(1, 0), max: vec![3] }];
		let got = by_hour_of_day(rows);
		assert_eq!(got.iter().map(|r| (r.hour_ns / HOUR_NS, r.max[0])).collect::<Vec<_>>(), [(0, 3), (23, 1), (23, 2)]);
	}

	#[test]
	fn the_types_that_ask_another_question_are_named_by_their_tsbs_names() {
		let differs: Vec<String> = TsbsQuery::ALL.iter().chain(&TsbsQuery::IF_ANSWERABLE).map(|q| q.name()).filter(|n| asks_another_question(n)).collect();
		assert_eq!(differs, ["cpu-max-all-1", "cpu-max-all-8", "groupby-orderby-limit", "cpu-max-all-32-24"]);
	}

	#[test]
	fn the_window_asked_is_floored_and_the_reference_asks_questdb_s_question() {
		let t0 = 1_451_606_400_000_000_000_i64;
		let mut cpu = TsbsCpu::default();
		cpu.hosts.insert("host_0".into(), (0..600_i64).map(|s| CpuReading { ts_ns: t0 + s * 60_000_000_000, values: std::array::from_fn(|m| if m == 0 { s % 97 } else { 0 }) }).collect());
		let asked = asked(&instance(&["host_0"], t0 + 999_999_999, t0 + 3 * HOUR_NS + 1));
		assert_eq!((asked.start_ns, asked.end_ns), (t0, t0 + 3 * HOUR_NS));
		let TsbsAnswer::Minutes(limit) = reference(&cpu, TsbsQuery::GroupbyOrderbyLimit, &asked).expect("reference") else { panic!("minutes") };
		assert_eq!(limit.iter().map(|r| (r.minute_ns - t0) / 60_000_000_000).collect::<Vec<_>>(), [0, 1, 2, 3, 4], "the earliest five, oldest first");
		let TsbsAnswer::Hours(hours) = reference(&cpu, TsbsQuery::CpuMaxAll { hosts: 1, hours: 8 }, &asked).expect("reference") else { panic!("hours") };
		assert_eq!(hours.iter().map(|r| r.hour_ns / HOUR_NS).collect::<Vec<_>>(), [0, 1, 2]);
		// Every other query is the reference's own answer.
		let query = TsbsQuery::SingleGroupby { metrics: 1, hosts: 1, hours: 1 };
		assert_eq!(reference(&cpu, query, &asked).expect("reference"), cpu.answer(query, &asked).expect("reference"));
	}
}
