//! TSBS's devops queries answered by `ClickHouse` with the SQL TSBS itself generates for it (TAG-12,
//! #341).
//!
//! The data is loaded the way TSBS's `ClickHouse` loader lays it out
//! (`pkg/targets/clickhouse/creator.go`, `processor.go`): a `tags` table keyed by `id`, and a `cpu`
//! table `(created_date Date, created_at DateTime, time String, tags_id UInt32, usage_*
//! Nullable(Float64), additional_tags String)` with the loader's own engine clause,
//! `MergeTree(created_date, (tags_id, created_at), 8192)`. That is `MergeTree`'s old parameterised
//! syntax, which current servers refuse unless `allow_deprecated_syntax_for_merge_tree` is set, so
//! the two `CREATE TABLE`s set it rather than change the layout. `time` holds the instant as TSBS's
//! loader writes it, and `tags` holds only `hostname`, as in [`crate::tsbs_timescale`].
//!
//! [`sql`] writes each query as `tsbs_generate_queries` writes it for `ClickHouse` with its default
//! `--clickhouse-use-tags` (`cmd/tsbs_generate_queries/databases/clickhouse/devops.go`). TSBS writes
//! `ClickHouse`'s instants as `2006-01-02 15:04:05`, **whole seconds**, so the window `ClickHouse` is
//! asked is the instance's window with both ends floored to the second, not the instance's own.
//! [`TsbsClickHouse`]'s [`crate::TsbsArm::asked`] returns that window, and the gate compares its
//! answer with the reference's answer to that window. `created_at` is a `DateTime`, so
//! [`TsbsClickHouse::load`] refuses a reading that is not on a whole second.
//!
//! As for `TimescaleDB`, `double-groupby` also asks `sum(m)` and `count()` beside TSBS's `avg(m)`,
//! and the decoder requires each `avg` to be exactly `sum / count` as one `f64` division and each
//! sum to be an exact integer below 2^53 ([`crate::tsbs_timescale::checked_host_hour`]).
//!
//! TSBS's `double-groupby` and `lastpoint` join `tags` with `ANY INNER JOIN`. Since that join's
//! default changed, `ClickHouse` returns one row per key from **both** tables, so `double-groupby`
//! keeps one hour per host and silently drops the rest; only the setting
//! `any_join_distinct_right_table_keys = 1` (the docs call it legacy `ClickHouse` server behaviour; every left row
//! kept, like `SEMI LEFT JOIN`) gives the answer TSBS's SQL was written for. The arm runs TSBS's
//! SQL unchanged with that setting ([`ANY_JOIN_LEGACY`]), and a live test pins that the default
//! gives the wrong answer, so a server that changes either behaviour is noticed.
//!
//! Every statement runs with `session_timezone = 'UTC'`, so the literals and `toStartOfHour` mean
//! what the reference means whatever the server's own zone, and answers come back as
//! `TSVWithNames` with `DateTime`s as Unix seconds. Floats are parsed with Rust's correctly rounded
//! `str::parse`. The row order of `high-cpu-*` (no `ORDER BY` in TSBS), `lastpoint` and
//! `double-groupby` (ordered by `hostname`) is imposed in this client, as for `TimescaleDB`.

use std::{
	collections::HashMap, fmt::Write as _, sync::atomic::{AtomicU64, Ordering}
};

use crate::{
	clickhouse::Server, tsbs::{CpuReading, HourMax, MinuteMax, QueryInstance, TsbsAnswer, TsbsCpu, TsbsQuery, CPU_METRICS}, tsbs_timescale::{checked_host_hour, exact_int, go_time, host_where}
};

/// Counter distinguishing databases of loads alive at once.
static NEXT_DB: AtomicU64 = AtomicU64::new(0);

/// Rows per `INSERT` while loading.
const INSERT_ROWS: usize = 200_000;

/// The session setting that gives `ANY INNER JOIN` the meaning TSBS's `ClickHouse` SQL assumes:
/// every left row kept, the first matching right row joined (see the module notes).
pub const ANY_JOIN_LEGACY: (&str, &str) = ("any_join_distinct_right_table_keys", "1");

/// One second in nanoseconds.
const SECOND_NS: i64 = 1_000_000_000;

/// A TSBS `cpu-only` file loaded into `ClickHouse` in TSBS's own layout, answering TSBS's
/// `ClickHouse` queries.
pub struct TsbsClickHouse {
	server: Server,
	db: String,
	/// `tags.id` to `hostname`, from the load.
	hosts_by_id: HashMap<u32, String>,
	/// Whether queries run with [`ANY_JOIN_LEGACY`]; off only in the test that shows why it is on.
	legacy_any_join: bool,
}

impl std::fmt::Debug for TsbsClickHouse {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("TsbsClickHouse").field("db", &self.db).field("hosts", &self.hosts_by_id.len()).finish_non_exhaustive()
	}
}

impl Drop for TsbsClickHouse {
	fn drop(&mut self) {
		let _ = self.server.query_with(&format!("DROP DATABASE IF EXISTS {} SYNC", self.db), &[], &[]);
	}
}

/// `ts_ns` as TSBS's `clickhouseTimeStringFormat` writes it (`2006-01-02 15:04:05`, UTC): the
/// fraction dropped, which floors an instant after 1970.
fn ch_time(ts_ns: i64) -> String {
	chrono::DateTime::from_timestamp_nanos(ts_ns.div_euclid(SECOND_NS) * SECOND_NS).format("%Y-%m-%d %H:%M:%S").to_string()
}

/// TSBS's `getSelectClausesAggMetrics` for `ClickHouse`: `agg(m) AS agg_m` for each metric.
fn agg_clauses(agg: &str, metrics: &[&str]) -> String {
	metrics.iter().map(|m| format!("{agg}({m}) AS {agg}_{m}")).collect::<Vec<_>>().join(", ")
}

/// The first `metrics` of [`CPU_METRICS`], refusing a count TSBS refuses.
fn first_metrics(metrics: usize) -> anyhow::Result<&'static [&'static str]> {
	anyhow::ensure!((1..=CPU_METRICS.len()).contains(&metrics), "a TSBS query takes 1 to {} metrics, not {metrics}", CPU_METRICS.len());
	Ok(&CPU_METRICS[..metrics])
}

/// The SQL `tsbs_generate_queries` writes for `ClickHouse` for one instance of `query`.
///
/// It is written as with TSBS's default `--clickhouse-use-tags`, the instants at whole seconds as
/// TSBS writes them; `double-groupby` also asks `sum` and `count()` (see the module notes).
///
/// # Errors
///
/// A metric count TSBS refuses.
pub fn sql(query: TsbsQuery, instance: &QueryInstance) -> anyhow::Result<String> {
	let (start, end) = (ch_time(instance.start_ns), ch_time(instance.end_ns));
	Ok(match query {
		TsbsQuery::SingleGroupby { metrics, .. } => format!("\n        SELECT\n            toStartOfMinute(created_at) AS minute,\n            {}\n        FROM cpu\n        WHERE {} AND (created_at >= '{start}') AND (created_at < '{end}')\n        GROUP BY minute\n        ORDER BY minute ASC\n        ", agg_clauses("max", first_metrics(metrics)?), host_where(&instance.hosts)),
		TsbsQuery::CpuMaxAll { .. } => format!("\n        SELECT\n            toStartOfHour(created_at) AS hour,\n            {}\n        FROM cpu\n        WHERE {} AND (created_at >= '{start}') AND (created_at < '{end}')\n        GROUP BY hour\n        ORDER BY hour\n        ", agg_clauses("max", &CPU_METRICS), host_where(&instance.hosts)),
		TsbsQuery::HighCpu { hosts, .. } => {
			let host_clause = if hosts == 0 { String::new() } else { format!("AND ({})", host_where(&instance.hosts)) };
			format!("\n        SELECT *\n        FROM cpu\n        PREWHERE (usage_user > 90.0) AND (created_at >= '{start}') AND (created_at <  '{end}') {host_clause}\n        ")
		}
		TsbsQuery::GroupbyOrderbyLimit => format!("\n        SELECT\n            toStartOfMinute(created_at) AS minute,\n            max(usage_user)\n        FROM cpu\n        WHERE created_at < '{end}'\n        GROUP BY minute\n        ORDER BY minute DESC\n        LIMIT 5\n        "),
		TsbsQuery::DoubleGroupby { metrics, .. } => {
			let metrics = first_metrics(metrics)?;
			let means: Vec<String> = metrics.iter().map(|m| format!("mean_{m}, sum_{m}")).collect();
			let select: Vec<String> = metrics.iter().map(|m| format!("avg({m}) AS mean_{m}, sum({m}) AS sum_{m}")).collect();
			format!("\n        SELECT\n            hour,\n            hostname,\n            {}, n\n        FROM\n        (\n            SELECT\n                toStartOfHour(created_at) AS hour,\n                tags_id AS id,\n                {}, count() AS n\n            FROM cpu\n            WHERE (created_at >= '{start}') AND (created_at < '{end}')\n            GROUP BY\n                hour,\n                id\n        ) AS cpu_avg\n        ANY INNER JOIN tags USING (id)\n        ORDER BY\n            hour ASC,\n            hostname\n        ", means.join(", "), select.join(", "))
		}
		TsbsQuery::Lastpoint => "\n            SELECT *\n            FROM\n            (\n                SELECT *\n                FROM cpu\n                WHERE (tags_id, created_at) IN\n                (\n                    SELECT\n                        tags_id,\n                        max(created_at)\n                    FROM cpu\n                    GROUP BY tags_id\n                )\n            ) AS c\n            ANY INNER JOIN tags AS t ON c.tags_id = t.id\n            ORDER BY\n                t.hostname ASC,\n                c.time DESC\n            ".to_string(),
	})
}

/// A `TSVWithNames` answer: the header, and each row's fields.
struct Tsv {
	names: Vec<String>,
	rows: Vec<Vec<String>>,
}

impl Tsv {
	fn parse(bytes: &[u8]) -> anyhow::Result<Self> {
		let text = std::str::from_utf8(bytes)?;
		let mut lines = text.lines();
		let names = lines.next().map(|l| l.split('\t').map(str::to_string).collect()).unwrap_or_default();
		Ok(Self { names, rows: lines.map(|l| l.split('\t').map(str::to_string).collect()).collect() })
	}

	/// The index of the first column named `name`.
	fn column(&self, name: &str) -> anyhow::Result<usize> {
		self.names.iter().position(|n| n == name).ok_or_else(|| anyhow::anyhow!("clickhouse: no column {name:?} in {:?}", self.names))
	}
}

/// A field of `row` at `index`.
fn field(row: &[String], index: usize) -> anyhow::Result<&str> {
	row.get(index).map(String::as_str).ok_or_else(|| anyhow::anyhow!("clickhouse: a row has no field {index}"))
}

/// A `Float64` field, parsed exactly; `\N` (NULL) is refused.
fn float(row: &[String], index: usize) -> anyhow::Result<f64> {
	let text = field(row, index)?;
	text.parse().map_err(|e| anyhow::anyhow!("clickhouse: {text:?} is not a Float64: {e}"))
}

/// A `DateTime` field, written as Unix seconds, in nanoseconds.
fn instant(row: &[String], index: usize) -> anyhow::Result<i64> {
	let seconds: i64 = field(row, index)?.parse()?;
	seconds.checked_mul(SECOND_NS).ok_or_else(|| anyhow::anyhow!("clickhouse: {seconds} s has no nanosecond form"))
}

/// The ten `usage_*` fields and `created_at` of a `cpu` row.
fn reading(tsv: &Tsv, row: &[String]) -> anyhow::Result<CpuReading> {
	let mut values = [0_i64; 10];
	for (slot, metric) in values.iter_mut().zip(CPU_METRICS) {
		*slot = exact_int(float(row, tsv.column(metric)?)?)?;
	}
	Ok(CpuReading { ts_ns: instant(row, tsv.column("created_at")?)?, values })
}

/// A bucketed MAX row: the bucket in column 0, then one MAX per metric.
fn bucket_row(row: &[String], metrics: usize) -> anyhow::Result<(i64, Vec<i64>)> {
	Ok((instant(row, 0)?, (1..=metrics).map(|c| exact_int(float(row, c)?)).collect::<anyhow::Result<_>>()?))
}

impl TsbsClickHouse {
	/// The URL parameters every statement runs with, in the loaded database.
	fn settings(&self) -> Vec<(String, String)> {
		let mut settings = vec![("database".into(), self.db.clone()), ("session_timezone".into(), "UTC".into()), ("date_time_output_format".into(), "unix_timestamp".into())];
		if self.legacy_any_join {
			settings.push((ANY_JOIN_LEGACY.0.into(), ANY_JOIN_LEGACY.1.into()));
		}
		settings
	}

	/// Run the queries with `ClickHouse`'s default `ANY INNER JOIN` instead of [`ANY_JOIN_LEGACY`],
	/// to show what TSBS's SQL answers without it.
	#[cfg(test)]
	pub(crate) const fn with_default_any_join(mut self) -> Self {
		self.legacy_any_join = false;
		self
	}

	/// Load `cpu` into a fresh database on `server`, in TSBS's layout (see the module notes): the
	/// tags, then every reading in `INSERT`s of [`INSERT_ROWS`] rows. Only the queries are timed.
	///
	/// # Errors
	///
	/// A reading not on a whole second, or a server error.
	pub async fn load(server: Server, cpu: &TsbsCpu) -> anyhow::Result<Self> {
		for (host, readings) in &cpu.hosts {
			if let Some(r) = readings.iter().find(|r| r.ts_ns.rem_euclid(SECOND_NS) != 0) {
				anyhow::bail!("{host} has a reading at {} ns, finer than DateTime's second", r.ts_ns);
			}
		}
		let cpu = cpu.clone();
		tokio::task::spawn_blocking(move || Self::load_blocking(server, &cpu)).await?
	}

	fn load_blocking(server: Server, cpu: &TsbsCpu) -> anyhow::Result<Self> {
		let db = format!("weft_xbench_tsbs_{}_{}", std::process::id(), NEXT_DB.fetch_add(1, Ordering::Relaxed));
		server.query_with(&format!("CREATE DATABASE {db}"), &[], &[])?;
		// From here on, dropping `loaded` removes the database whatever fails next.
		let mut loaded = Self { server, db, hosts_by_id: HashMap::new(), legacy_any_join: true };
		let mut settings = loaded.settings();
		settings.push(("allow_deprecated_syntax_for_merge_tree".into(), "1".into()));
		loaded.server.query_with("CREATE TABLE tags(\ncreated_date Date     DEFAULT today(),\ncreated_at   DateTime DEFAULT now(),\nid           UInt32,\nhostname Nullable(String)) ENGINE = MergeTree(created_date, (id), 8192)", &settings, &[])?;
		let fields: Vec<String> = CPU_METRICS.iter().map(|m| format!("{m} Nullable(Float64)")).collect();
		loaded.server.query_with(&format!("\n\t\t\tCREATE TABLE cpu (\n\t\t\t\tcreated_date    Date     DEFAULT today(),\n\t\t\t\tcreated_at      DateTime DEFAULT now(),\n\t\t\t\ttime            String,\n\t\t\t\ttags_id         UInt32,\n\t\t\t\t{},\n\t\t\t\tadditional_tags String   DEFAULT ''\n\t\t\t) ENGINE = MergeTree(created_date, (tags_id, created_at), 8192)\n\t\t\t", fields.join(",")), &settings, &[])?;
		let settings = loaded.settings();
		let mut tags = String::new();
		let mut ids = Vec::with_capacity(cpu.hosts.len());
		for (i, host) in cpu.hosts.keys().enumerate() {
			let id = u32::try_from(i + 1)?;
			writeln!(tags, "{id}\t{host}")?;
			loaded.hosts_by_id.insert(id, host.clone());
			ids.push(id);
		}
		loaded.server.query_with("INSERT INTO tags (id, hostname) FORMAT TSV", &settings, tags.as_bytes())?;
		let insert = format!("INSERT INTO cpu (created_date, created_at, time, tags_id, {}) FORMAT TSV", CPU_METRICS.join(", "));
		let mut body = String::new();
		let mut rows = 0;
		for ((_, readings), id) in cpu.hosts.iter().zip(&ids) {
			for r in readings {
				let at = ch_time(r.ts_ns);
				write!(body, "{}\t{at}\t{}\t{id}", &at[..10], go_time(r.ts_ns)?)?;
				for v in r.values {
					write!(body, "\t{v}")?;
				}
				body.push('\n');
				rows += 1;
				if rows % INSERT_ROWS == 0 {
					loaded.server.query_with(&insert, &settings, std::mem::take(&mut body).as_bytes())?;
				}
			}
		}
		if !body.is_empty() {
			loaded.server.query_with(&insert, &settings, body.as_bytes())?;
		}
		Ok(loaded)
	}

	/// The database this load lives in.
	#[must_use]
	pub fn database(&self) -> &str {
		&self.db
	}

	/// Answer one instance of `query` with TSBS's SQL for it ([`sql`]) over HTTP on tokio's blocking
	/// pool, as the other `ClickHouse` arms run, decoded into the reference's shape and row order.
	/// The window asked is [`crate::TsbsArm::asked`]'s, at whole seconds.
	///
	/// # Errors
	///
	/// A server error, a row naming an unloaded `tags_id`, or a value the decoder refuses (a NULL
	/// or non-integral field, an inexact sum, an `avg` that is not `sum / count`).
	pub async fn answer(&self, query: TsbsQuery, instance: &QueryInstance) -> anyhow::Result<TsbsAnswer> {
		let statement = format!("{}FORMAT TSVWithNames", sql(query, instance)?);
		let (server, settings) = (self.server.clone(), self.settings());
		let bytes = tokio::task::spawn_blocking(move || server.query_with(&statement, &settings, &[])).await??;
		let tsv = Tsv::parse(&bytes)?;
		match query {
			TsbsQuery::SingleGroupby { metrics, .. } => Ok(TsbsAnswer::Minutes(tsv.rows.iter().map(|r| bucket_row(r, metrics).map(|(minute_ns, max)| MinuteMax { minute_ns, max })).collect::<anyhow::Result<_>>()?)),
			TsbsQuery::GroupbyOrderbyLimit => Ok(TsbsAnswer::Minutes(tsv.rows.iter().map(|r| bucket_row(r, 1).map(|(minute_ns, max)| MinuteMax { minute_ns, max })).collect::<anyhow::Result<_>>()?)),
			TsbsQuery::CpuMaxAll { .. } => Ok(TsbsAnswer::Hours(tsv.rows.iter().map(|r| bucket_row(r, CPU_METRICS.len()).map(|(hour_ns, max)| HourMax { hour_ns, max })).collect::<anyhow::Result<_>>()?)),
			TsbsQuery::HighCpu { .. } => {
				let tags_id = tsv.column("tags_id")?;
				let mut out =
					tsv.rows.iter()
						.map(|r| {
							let id: u32 = field(r, tags_id)?.parse()?;
							let host = self.hosts_by_id.get(&id).ok_or_else(|| anyhow::anyhow!("a high-cpu row names tags_id {id}, which was not loaded"))?;
							Ok((host.clone(), reading(&tsv, r)?))
						})
						.collect::<anyhow::Result<Vec<(String, CpuReading)>>>()?;
				out.sort_by(|(ha, a), (hb, b)| ha.cmp(hb).then(a.ts_ns.cmp(&b.ts_ns)));
				Ok(TsbsAnswer::Readings(out))
			}
			TsbsQuery::DoubleGroupby { metrics, .. } => {
				let metrics = first_metrics(metrics)?;
				let (hostname, n) = (tsv.column("hostname")?, tsv.column("n")?);
				let columns = metrics.iter().map(|m| Ok((tsv.column(&format!("mean_{m}"))?, tsv.column(&format!("sum_{m}"))?))).collect::<anyhow::Result<Vec<_>>>()?;
				let mut out =
					tsv.rows.iter()
						.map(|r| {
							let pairs = columns.iter().map(|&(mean, sum)| Ok((float(r, mean)?, float(r, sum)?))).collect::<anyhow::Result<Vec<_>>>()?;
							checked_host_hour(instant(r, 0)?, field(r, hostname)?.to_string(), field(r, n)?.parse()?, &pairs)
						})
						.collect::<anyhow::Result<Vec<_>>>()?;
				out.sort_by(|a, b| a.hour_ns.cmp(&b.hour_ns).then_with(|| a.host.cmp(&b.host)));
				Ok(TsbsAnswer::HostHours(out))
			}
			TsbsQuery::Lastpoint => {
				let hostname = tsv.column("hostname")?;
				let mut out = tsv.rows.iter().map(|r| Ok((field(r, hostname)?.to_string(), reading(&tsv, r)?))).collect::<anyhow::Result<Vec<_>>>()?;
				out.sort_by(|(a, _), (b, _)| a.cmp(b));
				Ok(TsbsAnswer::Latest(out))
			}
		}
	}
}

impl crate::TsbsArm for TsbsClickHouse {
	fn arm(&self) -> &'static str {
		"clickhouse"
	}

	/// The window TSBS writes for `ClickHouse`: both ends floored to the second.
	fn asked(&self, instance: &QueryInstance) -> QueryInstance {
		QueryInstance { hosts: instance.hosts.clone(), start_ns: instance.start_ns.div_euclid(SECOND_NS) * SECOND_NS, end_ns: instance.end_ns.div_euclid(SECOND_NS) * SECOND_NS }
	}

	async fn answer(&self, query: TsbsQuery, instance: &QueryInstance) -> anyhow::Result<TsbsAnswer> {
		Self::answer(self, query, instance).await
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::TsbsArm as _;

	fn instance(hosts: &[&str], start_ns: i64, end_ns: i64) -> QueryInstance {
		QueryInstance { hosts: hosts.iter().map(|h| (*h).to_string()).collect(), start_ns, end_ns }
	}

	#[test]
	fn instants_are_whole_seconds_as_tsbs_writes_them() {
		assert_eq!(ch_time(1_451_606_400_000_000_000), "2016-01-01 00:00:00");
		assert_eq!(ch_time(1_451_606_401_999_999_999), "2016-01-01 00:00:01");
	}

	#[test]
	fn the_sql_is_tsbs_s_clickhouse_sql() {
		let one = instance(&["host_3", "host_1"], 1_451_606_400_500_000_000, 1_451_610_000_000_000_000);
		assert_eq!(sql(TsbsQuery::CpuMaxAll { hosts: 2, hours: 8 }, &one).expect("sql").lines().map(str::trim).filter(|l| !l.is_empty()).take(4).collect::<Vec<_>>(), ["SELECT", "toStartOfHour(created_at) AS hour,", "max(usage_user) AS max_usage_user, max(usage_system) AS max_usage_system, max(usage_idle) AS max_usage_idle, max(usage_nice) AS max_usage_nice, max(usage_iowait) AS max_usage_iowait, max(usage_irq) AS max_usage_irq, max(usage_softirq) AS max_usage_softirq, max(usage_steal) AS max_usage_steal, max(usage_guest) AS max_usage_guest, max(usage_guest_nice) AS max_usage_guest_nice", "FROM cpu"]);
		let single = sql(TsbsQuery::SingleGroupby { metrics: 1, hosts: 2, hours: 1 }, &one).expect("sql");
		assert!(single.contains("WHERE tags_id IN (SELECT id FROM tags WHERE hostname IN ('host_3','host_1')) AND (created_at >= '2016-01-01 00:00:00') AND (created_at < '2016-01-01 01:00:00')"), "{single}");
		assert!(sql(TsbsQuery::HighCpu { hosts: 2, hours: 12 }, &one).expect("sql").contains("PREWHERE (usage_user > 90.0) AND (created_at >= '2016-01-01 00:00:00') AND (created_at <  '2016-01-01 01:00:00') AND (tags_id IN (SELECT id FROM tags WHERE hostname IN ('host_3','host_1')))"));
		let double = sql(TsbsQuery::DoubleGroupby { metrics: 1, hours: 12 }, &one).expect("sql");
		assert!(double.contains("avg(usage_user) AS mean_usage_user, sum(usage_user) AS sum_usage_user, count() AS n") && double.contains("ANY INNER JOIN tags USING (id)"), "{double}");
		assert!(sql(TsbsQuery::Lastpoint, &one).expect("sql").contains("ANY INNER JOIN tags AS t ON c.tags_id = t.id"));
	}

	#[test]
	fn the_window_asked_is_floored_to_the_second() {
		let server = Server::new("http://127.0.0.1:1");
		let db = TsbsClickHouse { server, db: "unused".into(), hosts_by_id: HashMap::new(), legacy_any_join: true };
		let asked = db.asked(&instance(&["host_0"], 1_451_606_400_999_999_999, 1_451_606_460_000_000_001));
		assert_eq!((asked.start_ns, asked.end_ns), (1_451_606_400_000_000_000, 1_451_606_460_000_000_000));
		// Nothing was created, so the drop's DROP DATABASE fails quietly against the closed port.
		drop(db);
	}

	#[test]
	fn a_tsv_answer_is_read_by_name_and_refuses_null() {
		let tsv = Tsv::parse(b"hostname\tn\nhost_1\t3\nhost_2\t\\N\n").expect("parses");
		assert_eq!(tsv.column("n").expect("column"), 1);
		assert!(tsv.column("missing").is_err());
		assert!(float(&tsv.rows[0], 1).is_ok_and(|v| v.to_bits() == 3.0_f64.to_bits()));
		assert!(float(&tsv.rows[1], 1).is_err(), "NULL is not a value");
	}
}
