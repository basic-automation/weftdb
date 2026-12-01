//! TSBS's devops queries answered by `TimescaleDB` with the SQL TSBS itself generates for it (TAG-12,
//! #341).
//!
//! The data is loaded the way TSBS's own `TimescaleDB` loader lays it out with its default flags
//! (`pkg/targets/timescaledb/creator.go` and `implemented_target.go`): a `tags` table with a
//! `SERIAL` id and one column per tag, and a `cpu` hypertable `(time timestamptz, tags_id integer,
//! usage_* double precision, additional_tags jsonb)` with 12-hour chunks, made with
//! `create_default_indexes => FALSE`, then an index on `(tags_id, time DESC)` (`--partition-index`)
//! and one on `(time DESC)` (`--time-index`), and no field index (`--field-index-count 0`). The
//! reference keeps only the `hostname` tag, so `tags` has only that column; no query here filters
//! or groups on another tag.
//!
//! [`sql`] writes each query as `tsbs_generate_queries --use-case=devops` writes it for
//! `TimescaleDB` with its defaults `--timescale-use-tags` and `--timescale-use-time-bucket`
//! (`cmd/tsbs_generate_queries/databases/timescaledb/devops.go`), with the instance's hosts and
//! window as literals. Instants are written in TSBS's `goTimeFmt`, `2006-01-02 15:04:05.999999
//! -0700`, which truncates to the microsecond. That cannot move a row across a window edge:
//! [`TsbsTimescale::load`] refuses a reading that is not on a whole microsecond.
//!
//! The one change to TSBS's SQL is in `double-groupby`: `sum(m)` of each metric and `count(*)`
//! are asked beside TSBS's `avg(m)`, because the reference keeps the mean as the exact rational
//! sum / count (`DECISIONS.md` 2026-11-27) and a float `avg` cannot be gated exactly. TSBS's
//! loader stores the fields as `double precision`, so `sum` is a float too, but here it is exact:
//! TSBS's values are integers in 0–100 and an hour holds at most 360 readings per host, far below
//! 2^53. The decoder asserts that rather than relying on it: every sum must be a whole number below
//! 2^53, and every `avg` must be exactly `sum / count` as one rounded `f64` division, which is
//! what `PostgreSQL`'s `float8_avg` computes from its running sum.
//!
//! The answer's row order is the reference's, imposed in this client: `high-cpu-*` has no
//! `ORDER BY` in TSBS, and `lastpoint` and `double-groupby` order by `hostname`, whose order
//! depends on the server's collation. The time-bucketed answers are ordered by the server.

use std::{
	collections::HashMap, fmt::Write as _, sync::atomic::{AtomicU64, Ordering}, time::{SystemTime, UNIX_EPOCH}
};

use bigdecimal::ToPrimitive as _;
use bytes::Bytes;
use futures_util::SinkExt;
use tokio_postgres::{Client, Row};

use crate::tsbs::{CpuReading, HostHourMean, HourMax, MinuteMax, QueryInstance, TsbsAnswer, TsbsCpu, TsbsQuery, CPU_METRICS};

/// Counter distinguishing schemas of loads alive at once.
static NEXT_SCHEMA: AtomicU64 = AtomicU64::new(0);

/// TSBS's default `--chunk-time`, 12 hours, in microseconds as its loader passes it.
const CHUNK_TIME_US: i64 = 12 * 3_600 * 1_000_000;

/// The largest magnitude below which every integer is an exact `f64`.
const EXACT_F64_INT: f64 = 9_007_199_254_740_992.0;

/// Rows per `COPY` chunk sent to the server.
const COPY_CHUNK_ROWS: usize = 50_000;

/// A TSBS `cpu-only` file loaded into `TimescaleDB` in TSBS's own layout, answering TSBS's
/// `TimescaleDB` queries.
pub struct TsbsTimescale {
	client: Client,
	url: String,
	schema: String,
	/// `tags.id` to `hostname`, from the load.
	hosts_by_id: HashMap<i32, String>,
}

impl std::fmt::Debug for TsbsTimescale {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("TsbsTimescale").field("schema", &self.schema).field("hosts", &self.hosts_by_id.len()).finish_non_exhaustive()
	}
}

impl Drop for TsbsTimescale {
	fn drop(&mut self) {
		crate::timescale::drop_schema(&self.url, &self.schema);
	}
}

/// `ts_ns` as TSBS's `goTimeFmt` writes it (`2006-01-02 15:04:05.999999 -0700`, in UTC): truncated
/// to the microsecond, trailing zeros of the fraction dropped, as Go's `.999999` drops them.
///
/// # Errors
///
/// If `ts_ns` has no calendar form.
pub fn go_time(ts_ns: i64) -> anyhow::Result<String> {
	let at = chrono::DateTime::from_timestamp_nanos(ts_ns.div_euclid(1_000) * 1_000);
	let micros = at.timestamp_subsec_micros();
	let mut out = at.format("%Y-%m-%d %H:%M:%S").to_string();
	if micros != 0 {
		let fraction = format!("{micros:06}");
		write!(out, ".{}", fraction.trim_end_matches('0'))?;
	}
	out.push_str(" +0000");
	Ok(out)
}

/// TSBS's `getHostWhereWithHostnames` with `UseTags`: the named hosts through the `tags` table.
pub(crate) fn host_where(hosts: &[String]) -> String {
	let names: Vec<String> = hosts.iter().map(|h| format!("'{}'", h.replace('\'', "''"))).collect();
	format!("tags_id IN (SELECT id FROM tags WHERE hostname IN ({}))", names.join(","))
}

/// TSBS's `getSelectClausesAggMetrics`: `agg(m) as agg_m` for each metric.
fn agg_clauses(agg: &str, metrics: &[&str]) -> String {
	metrics.iter().map(|m| format!("{agg}({m}) as {agg}_{m}")).collect::<Vec<_>>().join(", ")
}

/// The first `metrics` of [`CPU_METRICS`], refusing a count TSBS's `GetCPUMetricsSlice` refuses.
fn first_metrics(metrics: usize) -> anyhow::Result<&'static [&'static str]> {
	anyhow::ensure!((1..=CPU_METRICS.len()).contains(&metrics), "a TSBS query takes 1 to {} metrics, not {metrics}", CPU_METRICS.len());
	Ok(&CPU_METRICS[..metrics])
}

/// The SQL `tsbs_generate_queries` writes for `TimescaleDB` for one instance of `query`.
///
/// It is written as with TSBS's defaults `--timescale-use-tags` and `--timescale-use-time-bucket`;
/// `double-groupby` also asks `sum` and `count(*)` (see the module notes).
///
/// # Errors
///
/// A metric count TSBS refuses, or an instant with no calendar form.
pub fn sql(query: TsbsQuery, instance: &QueryInstance) -> anyhow::Result<String> {
	let (start, end) = (go_time(instance.start_ns)?, go_time(instance.end_ns)?);
	Ok(match query {
		TsbsQuery::SingleGroupby { metrics, .. } => format!("SELECT time_bucket('60 seconds', time) AS minute,\n        {}\n        FROM cpu\n        WHERE {} AND time >= '{start}' AND time < '{end}'\n        GROUP BY minute ORDER BY minute ASC", agg_clauses("max", first_metrics(metrics)?), host_where(&instance.hosts)),
		TsbsQuery::CpuMaxAll { .. } => format!("SELECT time_bucket('3600 seconds', time) AS hour,\n        {}\n        FROM cpu\n        WHERE {} AND time >= '{start}' AND time < '{end}'\n        GROUP BY hour ORDER BY hour", agg_clauses("max", &CPU_METRICS), host_where(&instance.hosts)),
		TsbsQuery::HighCpu { hosts, .. } => {
			let host_clause = if hosts == 0 { String::new() } else { format!("AND {}", host_where(&instance.hosts)) };
			format!("SELECT * FROM cpu WHERE usage_user > 90.0 and time >= '{start}' AND time < '{end}' {host_clause}")
		}
		TsbsQuery::GroupbyOrderbyLimit => format!("SELECT time_bucket('60 seconds', time) AS minute, max(usage_user)\n        FROM cpu\n        WHERE time < '{end}'\n        GROUP BY minute\n        ORDER BY minute DESC\n        LIMIT 5"),
		TsbsQuery::DoubleGroupby { metrics, .. } => {
			let metrics = first_metrics(metrics)?;
			let select: Vec<String> = metrics.iter().map(|m| format!("avg({m}) as mean_{m}, sum({m}) as sum_{m}")).collect();
			let outer: Vec<String> = metrics.iter().map(|m| format!("mean_{m}, sum_{m}")).collect();
			format!("\n        WITH cpu_avg AS (\n          SELECT time_bucket('3600 seconds', time) as hour, tags_id,\n          {}, count(*) as n\n          FROM cpu\n          WHERE time >= '{start}' AND time < '{end}'\n          GROUP BY 1, 2\n        )\n        SELECT hour, tags.hostname, {}, n\n        FROM cpu_avg\n        JOIN tags ON cpu_avg.tags_id = tags.id\n        ORDER BY hour, tags.hostname", select.join(", "), outer.join(", "))
		}
		TsbsQuery::Lastpoint => "SELECT DISTINCT ON (t.hostname) * FROM tags t INNER JOIN LATERAL(SELECT * FROM cpu c WHERE c.tags_id = t.id ORDER BY time DESC LIMIT 1) AS b ON true ORDER BY t.hostname, b.time DESC".to_string(),
	})
}

/// A `double precision` read back where TSBS wrote an integer: it must be a whole number of
/// magnitude below 2^53, so the conversion loses nothing.
///
/// # Errors
///
/// A fraction, a non-finite value or a magnitude of 2^53 or more.
pub fn exact_int(v: f64) -> anyhow::Result<i64> {
	anyhow::ensure!(v.is_finite() && v.fract() == 0.0 && v.abs() < EXACT_F64_INT, "{v} is not an integer an f64 holds exactly");
	// In range and integral, checked above, so the conversion is exact.
	v.to_i64().ok_or_else(|| anyhow::anyhow!("{v} has no i64 form"))
}

/// A `timestamptz` as nanoseconds since the Unix epoch.
fn epoch_ns(at: SystemTime) -> anyhow::Result<i64> {
	Ok(match at.duration_since(UNIX_EPOCH) {
		Ok(after) => i64::try_from(after.as_nanos())?,
		Err(before) => -i64::try_from(before.duration().as_nanos())?,
	})
}

/// The `usage_*` fields of a `cpu` row, read by name.
fn reading(row: &Row) -> anyhow::Result<CpuReading> {
	let mut values = [0_i64; 10];
	for (slot, metric) in values.iter_mut().zip(CPU_METRICS) {
		*slot = exact_int(row.try_get::<_, f64>(metric)?)?;
	}
	Ok(CpuReading { ts_ns: epoch_ns(row.try_get("time")?)?, values })
}

/// A bucketed MAX row: the bucket in column 0, then one MAX per metric.
fn bucket_row(row: &Row, metrics: usize) -> anyhow::Result<(i64, Vec<i64>)> {
	let bucket = epoch_ns(row.try_get(0)?)?;
	let max = (1..=metrics).map(|c| exact_int(row.try_get::<_, f64>(c)?)).collect::<anyhow::Result<_>>()?;
	Ok((bucket, max))
}

/// One `double-groupby` row: `hour, hostname, (mean, sum) per metric, n`. The sums must be exact
/// integers and each mean exactly `sum / n` as one `f64` division.
fn host_hour(row: &Row, metrics: usize) -> anyhow::Result<HostHourMean> {
	let hour_ns = epoch_ns(row.try_get(0)?)?;
	let host: String = row.try_get(1)?;
	let n: i64 = row.try_get(2 + 2 * metrics)?;
	let pairs = (0..metrics).map(|m| Ok((row.try_get::<_, f64>(2 + 2 * m)?, row.try_get::<_, f64>(3 + 2 * m)?))).collect::<anyhow::Result<Vec<_>>>()?;
	checked_host_hour(hour_ns, host, n, &pairs)
}

/// A `double-groupby` row from an engine's `(avg, sum)` per metric and `count`: every sum must be
/// an exact integer below 2^53, and every `avg` exactly `sum / count` as one `f64` division, the
/// assumptions the exact gate rests on (see the module notes).
///
/// # Errors
///
/// A count below 1, an inexact sum, or an `avg` that is not `sum / count`.
pub(crate) fn checked_host_hour(hour_ns: i64, host: String, n: i64, mean_sum: &[(f64, f64)]) -> anyhow::Result<HostHourMean> {
	anyhow::ensure!(n > 0, "a double-groupby bucket of {host} counted {n} rows");
	let mut sum = Vec::with_capacity(mean_sum.len());
	for &(mean, total) in mean_sum {
		let exact = exact_int(total)?;
		// Both exact in f64: `total` below 2^53 (checked), `n` a row count.
		let want = total / crate::as_f64(n);
		anyhow::ensure!(mean.to_bits() == want.to_bits(), "{host} at {hour_ns}: avg {mean} is not sum {total} / count {n} = {want}");
		sum.push(i128::from(exact));
	}
	Ok(HostHourMean { hour_ns, host, count: u64::try_from(n)?, sum })
}

impl TsbsTimescale {
	/// Load `cpu` into a fresh schema on the server at `url`, in TSBS's layout (see the module
	/// notes): the tags first, then every reading by `COPY`, then `ANALYZE`, so the first query is
	/// not planned against empty statistics. Only the queries are timed, not this.
	///
	/// # Errors
	///
	/// A reading not on a whole microsecond, or a server error.
	pub async fn load(url: &str, cpu: &TsbsCpu) -> anyhow::Result<Self> {
		for (host, readings) in &cpu.hosts {
			if let Some(r) = readings.iter().find(|r| r.ts_ns.rem_euclid(1_000) != 0) {
				anyhow::bail!("{host} has a reading at {} ns, finer than timestamptz's microsecond", r.ts_ns);
			}
		}
		let client = crate::timescale::connect(url).await?;
		let schema = format!("weft_xbench_tsbs_{}_{}", std::process::id(), NEXT_SCHEMA.fetch_add(1, Ordering::Relaxed));
		client.batch_execute(&format!("CREATE SCHEMA {schema}")).await?;
		// From here on, dropping `loaded` removes the schema whatever fails next.
		let mut loaded = Self { client, url: url.to_string(), schema, hosts_by_id: HashMap::new() };
		let fields: Vec<String> = CPU_METRICS.iter().map(|m| format!("{m} DOUBLE PRECISION")).collect();
		loaded.client
			.batch_execute(&format!(
				"SET search_path = {schema}, public;
				CREATE TABLE tags(id SERIAL PRIMARY KEY, hostname TEXT);
				CREATE UNIQUE INDEX uniq1 ON tags(hostname);
				CREATE INDEX ON tags(hostname);
				CREATE TABLE cpu (time timestamptz, tags_id integer, {}, additional_tags JSONB DEFAULT NULL);
				CREATE INDEX ON cpu(tags_id, \"time\" DESC);
				CREATE INDEX ON cpu(\"time\" DESC);
				SELECT create_hypertable('cpu'::regclass, 'time'::name, chunk_time_interval => {CHUNK_TIME_US}, create_default_indexes=>FALSE);",
				fields.join(","),
				schema = loaded.schema
			))
			.await?;
		let mut ids = Vec::with_capacity(cpu.hosts.len());
		for host in cpu.hosts.keys() {
			let id: i32 = loaded.client.query_one("INSERT INTO tags(hostname) VALUES ($1) RETURNING id", &[host]).await?.try_get(0)?;
			loaded.hosts_by_id.insert(id, host.clone());
			ids.push(id);
		}
		let sink = loaded.client.copy_in(&format!("COPY cpu (time, tags_id, {}) FROM STDIN", CPU_METRICS.join(", "))).await?;
		futures_util::pin_mut!(sink);
		let mut body = String::new();
		let mut rows = 0;
		for ((_, readings), id) in cpu.hosts.iter().zip(&ids) {
			for r in readings {
				write!(body, "{}\t{id}", go_time(r.ts_ns)?)?;
				for v in r.values {
					write!(body, "\t{v}")?;
				}
				body.push('\n');
				rows += 1;
				if rows % COPY_CHUNK_ROWS == 0 {
					sink.send(Bytes::from(std::mem::take(&mut body))).await?;
				}
			}
		}
		if !body.is_empty() {
			sink.send(Bytes::from(body)).await?;
		}
		sink.finish().await?;
		loaded.client.batch_execute("ANALYZE tags; ANALYZE cpu").await?;
		Ok(loaded)
	}

	/// The schema this load lives in.
	#[must_use]
	pub fn schema(&self) -> &str {
		&self.schema
	}

	/// Answer one instance of `query` with TSBS's SQL for it ([`sql`]), in one round trip, decoded
	/// into the reference's shape and row order.
	///
	/// # Errors
	///
	/// A server error, a row naming an unloaded `tags_id`, or a value the decoder refuses (a
	/// non-integral field, an inexact sum, an `avg` that is not `sum / count`).
	pub async fn answer(&self, query: TsbsQuery, instance: &QueryInstance) -> anyhow::Result<TsbsAnswer> {
		let rows = self.client.query_typed(&sql(query, instance)?, &[]).await?;
		match query {
			TsbsQuery::SingleGroupby { metrics, .. } => Ok(TsbsAnswer::Minutes(rows.iter().map(|r| bucket_row(r, metrics).map(|(minute_ns, max)| MinuteMax { minute_ns, max })).collect::<anyhow::Result<_>>()?)),
			TsbsQuery::GroupbyOrderbyLimit => Ok(TsbsAnswer::Minutes(rows.iter().map(|r| bucket_row(r, 1).map(|(minute_ns, max)| MinuteMax { minute_ns, max })).collect::<anyhow::Result<_>>()?)),
			TsbsQuery::CpuMaxAll { .. } => Ok(TsbsAnswer::Hours(rows.iter().map(|r| bucket_row(r, CPU_METRICS.len()).map(|(hour_ns, max)| HourMax { hour_ns, max })).collect::<anyhow::Result<_>>()?)),
			TsbsQuery::HighCpu { .. } => {
				let mut out = rows
					.iter()
					.map(|r| {
						let id: i32 = r.try_get("tags_id")?;
						let host = self.hosts_by_id.get(&id).ok_or_else(|| anyhow::anyhow!("a high-cpu row names tags_id {id}, which was not loaded"))?;
						Ok((host.clone(), reading(r)?))
					})
					.collect::<anyhow::Result<Vec<(String, CpuReading)>>>()?;
				out.sort_by(|(ha, a), (hb, b)| ha.cmp(hb).then(a.ts_ns.cmp(&b.ts_ns)));
				Ok(TsbsAnswer::Readings(out))
			}
			TsbsQuery::DoubleGroupby { metrics, .. } => {
				let mut out = rows.iter().map(|r| host_hour(r, metrics)).collect::<anyhow::Result<Vec<_>>>()?;
				out.sort_by(|a, b| a.hour_ns.cmp(&b.hour_ns).then_with(|| a.host.cmp(&b.host)));
				Ok(TsbsAnswer::HostHours(out))
			}
			TsbsQuery::Lastpoint => {
				let mut out = rows.iter().map(|r| Ok((r.try_get::<_, String>("hostname")?, reading(r)?))).collect::<anyhow::Result<Vec<_>>>()?;
				out.sort_by(|(a, _), (b, _)| a.cmp(b));
				Ok(TsbsAnswer::Latest(out))
			}
		}
	}
}

impl crate::TsbsArm for TsbsTimescale {
	fn arm(&self) -> &'static str {
		"timescaledb"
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
	fn instants_are_written_as_go_writes_them() {
		assert_eq!(go_time(1_451_606_400_000_000_000).expect("formats"), "2016-01-01 00:00:00 +0000");
		// Truncated to the microsecond, trailing zeros dropped.
		assert_eq!(go_time(1_451_606_400_123_456_789).expect("formats"), "2016-01-01 00:00:00.123456 +0000");
		assert_eq!(go_time(1_451_606_400_120_000_999).expect("formats"), "2016-01-01 00:00:00.12 +0000");
	}

	#[test]
	fn the_sql_is_tsbs_s_timescaledb_sql() {
		let one = instance(&["host_3", "host_1"], 1_451_606_400_000_000_000, 1_451_610_000_000_000_000);
		assert_eq!(sql(TsbsQuery::SingleGroupby { metrics: 1, hosts: 2, hours: 1 }, &one).expect("sql"), "SELECT time_bucket('60 seconds', time) AS minute,\n        max(usage_user) as max_usage_user\n        FROM cpu\n        WHERE tags_id IN (SELECT id FROM tags WHERE hostname IN ('host_3','host_1')) AND time >= '2016-01-01 00:00:00 +0000' AND time < '2016-01-01 01:00:00 +0000'\n        GROUP BY minute ORDER BY minute ASC");
		assert_eq!(sql(TsbsQuery::HighCpu { hosts: 0, hours: 12 }, &one).expect("sql"), "SELECT * FROM cpu WHERE usage_user > 90.0 and time >= '2016-01-01 00:00:00 +0000' AND time < '2016-01-01 01:00:00 +0000' ");
		assert!(sql(TsbsQuery::HighCpu { hosts: 2, hours: 12 }, &one).expect("sql").ends_with("AND tags_id IN (SELECT id FROM tags WHERE hostname IN ('host_3','host_1'))"));
		assert!(sql(TsbsQuery::GroupbyOrderbyLimit, &one).expect("sql").contains("WHERE time < '2016-01-01 01:00:00 +0000'\n        GROUP BY minute\n        ORDER BY minute DESC\n        LIMIT 5"));
		let all = sql(TsbsQuery::CpuMaxAll { hosts: 2, hours: 8 }, &one).expect("sql");
		assert!(all.starts_with("SELECT time_bucket('3600 seconds', time) AS hour,\n        max(usage_user) as max_usage_user, max(usage_system) as max_usage_system,"), "{all}");
		let double = sql(TsbsQuery::DoubleGroupby { metrics: 2, hours: 12 }, &one).expect("sql");
		assert!(double.contains("avg(usage_user) as mean_usage_user, sum(usage_user) as sum_usage_user, avg(usage_system) as mean_usage_system, sum(usage_system) as sum_usage_system, count(*) as n"), "{double}");
		assert!(double.contains("SELECT hour, tags.hostname, mean_usage_user, sum_usage_user, mean_usage_system, sum_usage_system, n"), "{double}");
		assert!(sql(TsbsQuery::DoubleGroupby { metrics: 11, hours: 12 }, &one).is_err(), "eleven metrics is refused, as TSBS refuses it");
	}

	#[test]
	fn a_host_name_cannot_close_its_literal() {
		assert_eq!(host_where(&["o'brien".to_string()]), "tags_id IN (SELECT id FROM tags WHERE hostname IN ('o''brien'))");
	}

	#[test]
	fn only_exact_integers_are_read_back() {
		assert_eq!(exact_int(58.0).expect("integral"), 58);
		assert_eq!(exact_int(-36_000.0).expect("integral"), -36_000);
		assert!(exact_int(58.5).is_err());
		assert!(exact_int(f64::NAN).is_err());
		assert!(exact_int(EXACT_F64_INT).is_err(), "2^53 is where f64 stops holding every integer");
	}
}
