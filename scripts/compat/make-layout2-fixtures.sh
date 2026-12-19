#!/usr/bin/env bash
# Write compat/fixtures/<tag> — a layout-2 store a released `weft-server` wrote (FRE-18).
#
# The v0.1.0 set (`make-v010-fixtures.sh`) is the layout-1 upgrade baseline. This script
# writes the layout-2 one: a released layout-2 server declares three aspects, ingests one
# shared grid through every ingest route it has (CSV, JSON points, line protocol, tagged
# line protocol), leaves the aspects in the shapes a reader can meet, records the reads it
# answers while it still owns the files, and takes a backup. `weftdb/tests/compat_layout2.rs`
# opens the result with the build under test and requires the same answers.
#
# Usage:
#   scripts/compat/make-layout2-fixtures.sh --tag vX.Y.Z[-pre.N] --bin-dir DIR [--out DIR] [--keep-work]
#
# --bin-dir must hold a `weft-server` built from --tag. Build it from a worktree at the tag:
#
#   git worktree add --detach /tmp/weft-layout2 <tag>
#   (cd /tmp/weft-layout2 && cargo build --locked -p weft-server)
#
# A debug build writes the same store as the release profile; `provenance.txt` records
# the binary's digest and its own `--version` line either way.
set -euo pipefail

TAG=""
BIN_DIR=""
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
OUT=""
KEEP_WORK=0
SERVER_ADDR="127.0.0.1:${WEFT_FIXTURE_PORT:-18199}"

while [[ $# -gt 0 ]]; do
	case "$1" in
	--tag) TAG="$2"; shift 2 ;;
	--bin-dir) BIN_DIR="$2"; shift 2 ;;
	--out) OUT="$2"; shift 2 ;;
	--keep-work) KEEP_WORK=1; shift ;;
	--help | -h)
		sed -n '2,21p' "${BASH_SOURCE[0]}"
		exit 0
		;;
	*)
		echo "unknown argument: $1" >&2
		exit 2
		;;
	esac
done

fail() {
	echo "make-layout2-fixtures: $*" >&2
	exit 1
}

[[ -n "$TAG" ]] || fail "--tag is required (the release whose server writes the set)"
[[ -n "$BIN_DIR" ]] || fail "--bin-dir is required (a directory holding weft-server built from $TAG)"
git -C "$REPO" rev-parse -q --verify "refs/tags/$TAG" > /dev/null || fail "no tag $TAG in $REPO"
OUT="${OUT:-$REPO/compat/fixtures/$TAG}"
SERVER="$(cd "$BIN_DIR" && pwd)/weft-server"
[[ -x "$SERVER" ]] || fail "$SERVER is missing or not executable"

# The binary has to be the tag's: a server whose version is not the tag's version would
# write a fixture labelled as a release it is not.
VERSION_LINE="$("$SERVER" --version 2>/dev/null | head -1)"
[[ "$VERSION_LINE" == *"${TAG#v}"* ]] || fail "$SERVER says '$VERSION_LINE', which is not $TAG"

WORK="$(mktemp -d -t weft-layout2-fixtures.XXXXXX)"
SERVER_PID=""
cleanup() {
	if [[ -n "$SERVER_PID" ]] && kill -0 "$SERVER_PID" 2>/dev/null; then
		kill "$SERVER_PID" 2>/dev/null || true
		wait "$SERVER_PID" 2>/dev/null || true
	fi
	if [[ "$KEEP_WORK" == 1 ]]; then
		echo "work tree kept at $WORK" >&2
	else
		rm -rf "$WORK"
	fi
}
trap cleanup EXIT

# The shared grid: aspect,timestamp,value. The same sawtooths as the v0.1.0 set, so the two
# baselines can be read side by side; values have at most 4 fractional digits so the
# `scaled_i64` scale-4 encoding is exact. An empty value is a null row.
cat > "$WORK/grid.awk" <<'AWK'
BEGIN {
	start = 1767225600 # 2026-01-01T00:00:00Z
	for (i = 0; i < 240; i++) {
		if (i % 37 == 11) printf "price,%d,\n", start + i * 60
		else printf "price,%d,%.4f\n", start + i * 60, 100.25 + 0.75 * (((i * 7) % 11) / 3)
	}
	for (i = 0; i < 60; i++) {
		ts = start + i * 120
		if (i % 10 == 7) printf "temp,%d,\n", ts
		else printf "temp,%d,%.4f\n", ts, 21.5 + 1.5 * (((i * 7) % 11) / 3)
	}
	for (i = 0; i < 40; i++) printf "flow,%d,%d\n", start + i * 60, i
	for (i = 0; i < 40; i++) printf "flow,%d,%d\n", start + 3600 + i * 60, 100 + i
	# Tagged: one `cpu` aspect, three hosts, each its own series.
	for (h = 0; h < 3; h++) for (i = 0; i < 30; i++) printf "cpu{host=h%d},%d,%.2f\n", h, start + i * 60, 10 * h + ((i * 7) % 13) / 4
}
AWK
awk -f "$WORK/grid.awk" > "$WORK/rows.csv"
grep -E '^price,' "$WORK/rows.csv" | cut -d, -f2,3 > "$WORK/price.csv"
grep -E '^temp,' "$WORK/rows.csv" | cut -d, -f2,3 > "$WORK/temp.csv"
grep -E '^flow,' "$WORK/rows.csv" | head -40 | cut -d, -f2,3 > "$WORK/flow-a.csv"
grep -E '^flow,' "$WORK/rows.csv" | tail -40 | cut -d, -f2,3 > "$WORK/flow-b.csv"

# JSON points: the second half of the price grid, rewritten one tick up, so the JSON batch
# overlaps the CSV one and a reader must take the newer value.
python3 - "$WORK/rows.csv" "$WORK/points.json" <<'PY'
import json, sys
points = []
rows = [line.strip().split(",") for line in open(sys.argv[1]) if line.startswith("price,")]
for _, ts, value in rows[120:]:
	points.append({"timestamp": int(ts), "value": f"{float(value) + 0.0001:.4f}" if value else None})
json.dump({"points": points}, open(sys.argv[2], "w"))
PY

# Line protocol: the untagged `price` grid's first 60 non-null rows (series 0), and one
# payload per `cpu` host — a payload carries exactly one tag set (TAG-0).
python3 - "$WORK/rows.csv" "$WORK" <<'PY'
import sys
from collections import defaultdict
rows, work = sys.argv[1], sys.argv[2]
price, cpu = [], defaultdict(list)
for line in open(rows):
	key, ts, value = line.strip().split(",")
	if key == "price" and value and len(price) < 60:
		price.append(f"plant value={value} {ts}")
	elif key.startswith("cpu{"):
		host = key[len("cpu{host="):-1]
		cpu[host].append(f"plant,host={host} value={value} {ts}")
open(f"{work}/price.ilp", "w").write("\n".join(price) + "\n")
for host, lines in cpu.items():
	open(f"{work}/cpu-{host}.ilp", "w").write("\n".join(lines) + "\n")
PY

SERVER_LOG="$WORK/server.log"
start_server() { # $1: store root
	mkdir -p "$1" "$WORK/backups"
	# Every background pass is off, so the tree is what the requests below made of it and
	# nothing a timer happened to do. Auth is off on a loopback bind; no key is involved.
	env -u WEFT_KEYS_FILE WEFT_AUTH=disabled WEFT_SEGMENT_STORE_ROOT="$1" WEFT_BACKUP_DIR="$WORK/backups" \
		WEFT_SERVER_ADDR="$SERVER_ADDR" WEFT_RECONCILE_INTERVAL_SECS=0 WEFT_BACKUP_INTERVAL_SECS=0 WEFT_GPU_CALIBRATE=0 \
		"$SERVER" > "$SERVER_LOG" 2>&1 &
	SERVER_PID=$!
	for _ in $(seq 1 240); do
		if curl -fsS -m 2 "http://$SERVER_ADDR/ready" > /dev/null 2>&1; then
			return 0
		fi
		if ! kill -0 "$SERVER_PID" 2>/dev/null; then
			tail -20 "$SERVER_LOG" >&2
			fail "the $TAG server exited before becoming ready"
		fi
		sleep 0.5
	done
	tail -20 "$SERVER_LOG" >&2
	fail "the $TAG server never answered /ready on $SERVER_ADDR"
}

post() { # path file [content-type]
	curl -sS -m 60 -w '\n%{http_code}' -X POST -H "content-type: ${3:-application/json}" --data-binary @"$2" "http://$SERVER_ADDR$1"
}
expect_2xx() { # label response-with-status-line
	local status="${2##*$'\n'}"
	[[ "$status" == 2* ]] || fail "$1 answered $status: ${2%$'\n'*}"
	printf '%s' "${2%$'\n'*}"
}
get() { # path
	curl -fsS -m 30 "http://$SERVER_ADDR$1"
}

start_server "$WORK/store"

cat > "$WORK/declare-price.json" <<'JSON'
{"name":"price","physical_type":"scaled_i64","scale":4,"timestamp_unit":"seconds"}
JSON
cat > "$WORK/declare-temp.json" <<'JSON'
{"name":"temp","physical_type":"f64","timestamp_unit":"seconds"}
JSON
cat > "$WORK/declare-flow.json" <<'JSON'
{"name":"flow","physical_type":"f64","timestamp_unit":"seconds"}
JSON
cat > "$WORK/declare-cpu.json" <<'JSON'
{"name":"cpu","physical_type":"scaled_i64","scale":2,"timestamp_unit":"seconds","upsert_keys":["timestamp","host"]}
JSON
for aspect in price temp flow cpu; do
	expect_2xx "declaring $aspect" "$(post /api/v1/storage/aspects "$WORK/declare-$aspect.json")" > /dev/null
done

# price: CSV, then JSON points over its second half (newer wins), then line protocol over
# its first sixty rows (equal values, a third overlapping batch).
expect_2xx "price csv" "$(post /api/v1/storage/price/csv "$WORK/price.csv" text/csv)" > /dev/null
expect_2xx "price points" "$(post /api/v1/storage/price/points "$WORK/points.json")" > /dev/null
expect_2xx "price ilp" "$(post '/api/v1/storage/price/ilp?measurement=plant&field=value&precision=s' "$WORK/price.ilp" text/plain)" > /dev/null
# temp: a sorted batch, then its last twelve rows again in reverse order, reconciled.
expect_2xx "temp csv" "$(post /api/v1/storage/temp/csv "$WORK/temp.csv" text/csv)" > /dev/null
tac "$WORK/temp.csv" | head -12 > "$WORK/temp-unsorted.csv"
expect_2xx "temp unsorted csv" "$(post /api/v1/storage/temp/csv "$WORK/temp-unsorted.csv" text/csv)" > /dev/null
: > "$WORK/empty"
expect_2xx "temp reconcile" "$(post /api/v1/storage/temp/reconcile "$WORK/empty")" > "$WORK/reconcile-temp.json"
# flow: two bursts an hour apart, squashed into one segment.
expect_2xx "flow csv a" "$(post /api/v1/storage/flow/csv "$WORK/flow-a.csv" text/csv)" > /dev/null
expect_2xx "flow csv b" "$(post /api/v1/storage/flow/csv "$WORK/flow-b.csv" text/csv)" > /dev/null
expect_2xx "flow squash" "$(post /api/v1/storage/flow/squash "$WORK/empty")" > "$WORK/squash-flow.json"
# cpu: three tagged series, one line-protocol payload each.
for host in h0 h1 h2; do
	expect_2xx "cpu ilp $host" "$(post '/api/v1/storage/cpu/ilp?measurement=plant&field=value&precision=s' "$WORK/cpu-$host.ilp" text/plain)" > /dev/null
done

# The reads, recorded while the release's server owns the store. One `# kind aspect query`
# header above each body; the compat test replays every one against the build under test.
: > "$WORK/expected_reads.txt"
record() { # kind aspect query
	printf '# %s %s %s\n' "$1" "$2" "$3" >> "$WORK/expected_reads.txt"
	get "/api/v1/storage/$2/$1?$3" | sed 's/\r$//' >> "$WORK/expected_reads.txt"
	printf '\n' >> "$WORK/expected_reads.txt"
}
record range.csv price 'start=1767225600&end=1767239999'
record range.csv price 'start=1767232800&end=1767236399'
record range.csv temp 'start=1767225600&end=1767232999'
record range.csv flow 'start=1767225600&end=1767232800'
record range.csv cpu 'start=1767225600&end=1767239999&tag.host=h0'
record range.csv cpu 'start=1767225600&end=1767239999&tag.host=h1'
record range.csv cpu 'start=1767225600&end=1767239999&tag.host=h2'
record range.csv cpu 'start=1767225600&end=1767239999'
record value-range.csv price 'lo=100.5&hi=102.5'
record at price 't=1767225660'
record at price 't=1767236400'
record downsample.csv price 'start=1767225600&end=1767239999&resolution=minutes&agg=min,max,avg,twa'

{
	for aspect in price temp flow cpu; do
		printf '# stats %s\n' "$aspect"
		get "/api/v1/storage/$aspect/stats"
		printf '\n'
	done
	# The series id each tag set resolves to: the catalog's own answer, which a later build
	# has to keep giving for a store it did not write.
	for host in h0 h1 h2; do
		printf '# series cpu tag.host=%s\n' "$host"
		get "/api/v1/storage/cpu/series?tag.host=$host"
		printf '\n'
	done
} > "$WORK/aspect_stats.txt"
get /api/v1/storage/catalog | python3 -m json.tool > "$WORK/catalog.json"
get /api/v1/storage/aspects | python3 -m json.tool > "$WORK/aspects.json"
get /api/v1/storage/stats | python3 -m json.tool > "$WORK/stats.json"

# The backup the same server takes, and its own drill of it.
backup="$(expect_2xx backup "$(post /api/v1/storage/backup "$WORK/empty")")"
printf '%s\n' "$backup" | python3 -m json.tool > "$WORK/backup.json"
label="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["dir"].rstrip("/").rsplit("/",1)[-1])' "$WORK/backup.json")"
drill="$(expect_2xx "restore drill" "$(post "/api/v1/storage/restore/drill?label=$label" "$WORK/empty")")"
printf '%s\n' "$drill" | python3 -m json.tool > "$WORK/restore_drill.json"

kill -TERM "$SERVER_PID"
wait "$SERVER_PID" 2>/dev/null || true
SERVER_PID=""
grep -qi 'panic' "$SERVER_LOG" && fail "the $TAG server logged a panic: $(grep -i -m3 panic "$SERVER_LOG")"

[[ -f "$WORK/store/STORE_FORMAT" ]] || fail "the $TAG store has no STORE_FORMAT marker"
python3 - "$WORK/store/STORE_FORMAT" <<'PY' || fail "the $TAG store is not at layout 2"
import json, sys
marker = json.load(open(sys.argv[1]))
sys.exit(0 if marker.get("layout_version") == 2 else 1)
PY
segment_count="$(find "$WORK/store/segments" -name '*.weftseg' | wc -l)"
[[ "$segment_count" -ge 6 ]] || fail "the $TAG store sealed only $segment_count segment(s); expected at least 6"

# Machine-made bytes in the JSON records: the work directory and the wall-clock label.
# Redact them so a regeneration diffs clean; no other byte is touched.
sed -i -e "s#$WORK#<work>#g" -e "s#$label#<label>#g" "$WORK/backup.json" "$WORK/restore_drill.json"

# ── Publish ──────────────────────────────────────────────────────────────────────────
rm -rf "$OUT"
mkdir -p "$OUT"
cp -a "$WORK/store" "$OUT/store"
# The lock belongs to the process that held the store, not to the store.
rm -f "$OUT/store/LOCK" "$OUT/store/LOCK.holder"
cp -a "$WORK/backups" "$OUT/backup"
for record in expected_reads.txt aspect_stats.txt catalog.json aspects.json stats.json backup.json restore_drill.json rows.csv reconcile-temp.json squash-flow.json; do
	cp "$WORK/$record" "$OUT/$record"
done
( cd "$OUT" && find store -type f -printf '%P\t%s\n' | sort > segment_listing.txt )
( cd "$(dirname "$SERVER")" && sha256sum weft-server ) > "$OUT/binaries.sha256"
{
	printf 'tag\t%s\n' "$TAG"
	printf 'commit\t%s\n' "$(git -C "$REPO" rev-parse "$TAG^{commit}")"
	printf 'tag_object\t%s\n' "$(git -C "$REPO" rev-parse "$TAG")"
	printf 'version\t%s\n' "$VERSION_LINE"
	printf 'rustc\t%s\n' "$(rustc --version 2>/dev/null || echo unknown)"
} > "$OUT/provenance.txt"

cat > "$OUT/README.md" <<MD
# \`compat/fixtures/$TAG\` — a layout-2 store the $TAG release wrote (FRE-18)

Every byte under \`store/\` and \`backup/\` was written by a \`weft-server\` built from the
\`$TAG\` tag (\`provenance.txt\` gives the commit, the binary's own \`--version\` line and
\`binaries.sha256\` its digest), and is committed unchanged except that the process's
\`LOCK\`/\`LOCK.holder\` files are left out. \`weftdb/tests/compat_layout2.rs\` opens a copy
with the build under test. Regenerate with:

\`\`\`bash
scripts/compat/make-layout2-fixtures.sh --tag $TAG --bin-dir <dir holding weft-server built from $TAG>
\`\`\`

## The store

Layout 2, with every background pass off while it was written. Four aspects off one grid
(\`rows.csv\`):

- \`price\` — \`scaled_i64\` scale 4, seconds: 240 rows by CSV (7 null), its second half
  rewritten one tick up by JSON points (newer wins), its first 60 non-null rows again by
  line protocol: three overlapping batches.
- \`temp\` — \`f64\`: a sorted batch, then its last twelve rows in reverse order, reconciled
  (\`reconcile-temp.json\` is the server's report).
- \`flow\` — \`f64\`: two bursts an hour apart, squashed (\`squash-flow.json\`).
- \`cpu\` — \`scaled_i64\` scale 2, upsert keys \`timestamp\`+\`host\`: three tagged series
  \`{host=h0}\`, \`{host=h1}\`, \`{host=h2}\` by line protocol, and no untagged series.

## The records

- \`expected_reads.txt\` — one \`# kind aspect query\` header above each body the server
  answered: \`range.csv\` windows (per tag set too), a \`value-range.csv\`, two \`at\`
  reads and a \`downsample.csv\` sweep.
- \`aspect_stats.txt\` — each aspect's \`/stats\` body and the series id each \`cpu\` tag set resolves to; \`catalog.json\`,
  \`aspects.json\`, \`stats.json\` — the store's own account of itself.
- \`backup/\`, \`backup.json\`, \`restore_drill.json\` — the backup that server took and its
  drill. The work directory and the backup label are redacted to \`<work>\` and \`<label>\`
  in the two JSON records; the directory under \`backup/\` keeps its real label.
  The \`duration_ms\` fields are that run's own timings and \`store/audit.jsonl\` carries wall-clock
  stamps, so neither reproduces byte for byte on a regeneration; the reads do.
- \`MANIFEST.sha256\` — one digest per file; \`python3 scripts/compat/releases.py verify\`
  re-hashes them, so a fixture that drifts fails CI.

Keep these files as they are: the point of the set is that a later build must still read
what this release wrote.
MD

(
	cd "$OUT"
	find . -type f ! -name 'MANIFEST.sha256*' -printf '%P\0' | sort -z | xargs -0 sha256sum > MANIFEST.sha256.new
	mv MANIFEST.sha256.new MANIFEST.sha256
)

echo "wrote $OUT"
du -sh "$OUT"
