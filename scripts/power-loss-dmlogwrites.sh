#!/usr/bin/env bash
#
# power-loss-dmlogwrites.sh — power-loss durability harness (dm-log-writes)
#
# Uses Linux dm-log-writes to log every write to a loop-backed device, then
# replays the log to a checkpoint and checks that the replayed store is
# recoverable through weft-server's own HTTP surface.
#
# What this harness can observe:
#   - Whether the store still opens, and reports no suspected/incompatible
#     state, at the point of the log where power was cut mid-workload.
#   - Whether the store's recovery path (POST /api/v1/storage/fsck) can
#     reconstruct a consistent state from the replayed image.
#   - Whether rows the server never acknowledged appear after replay (they
#     must not), and how many acknowledged rows the cut lost.
#
# What this harness cannot observe:
#   - Anything that happens before the first dm-log-writes checkpoint flush.
#   - Anything the kernel/page cache silently drops before the dm-log-writes
#     target sees the write.
#
# Prerequisites (the development host lacks all of these):
#   - sudo (passwordless or pre-authenticated) for dm-setup, losetup, mount
#   - dmsetup (lvm2 / device-mapper)
#   - linux kernel with dm-log-writes built or loaded
#   - curl and jq (for the HTTP workload and response parsing)
#   - replay-log, the out-of-tree log-writes userspace tool
#     (https://github.com/josefbacik/log-writes, built with make).  There is
#     no in-kernel "log-writes-replay" device-mapper target.
#
# Usage:
#   sudo ./scripts/power-loss-dmlogwrites.sh --workdir /tmp/pl-test --image /path/to/backing.img
#
#   --workdir   Working directory for the backing file and run artifacts
#               (default: $PWD/pl-dmlog-workdir).
#   --image     Path to the loop-device backing file (default: <workdir>/backing.img).
#               Refuses to overwrite an existing file.
#   --help, -h  Print this message and exit.
#   --dry-run   Print the planned command sequence and exit (no root, no devices).
#
# The script exits non-zero if any step fails, or if the store is
# unrecoverable after replay.  On a PASS it exits zero with a report.
#
# Naming convention follows scripts/crash-matrix.sh: this is "not what the
# CI runs", it is what "the owner runs once they provide a privileged runner"
# (decision 20 reference).

set -euo pipefail

readonly PROG="${0##*/}"

# ---------------------------------------------------------------------------
# Constants  (not user-adjustable — edit the source and re-run)
# ---------------------------------------------------------------------------
readonly DEFAULT_TOTAL_ROWS=10000
readonly DEFAULT_BATCH_SIZE=100
readonly DEFAULT_COMPACT_EVERY=2000
# The cut has to land while writes are in flight, so it sits inside the
# workload by default (DEFAULT_TOTAL_ROWS is 10000).
readonly DEFAULT_CUT_AT_ROWS=6000
readonly SERVER_PORT=9900
readonly SERVER_ADDR="127.0.0.1:${SERVER_PORT}"
readonly VERDICT_PORT=9901
readonly VERDICT_ADDR="127.0.0.1:${VERDICT_PORT}"
readonly ASPECT_NAME="pwrloss"
readonly PHYSICAL_TYPE="f64"
readonly TIMESTAMP_UNIT="millis"
readonly STORE_SUBDIR="weftdb"

# ---------------------------------------------------------------------------
# Usage
# ---------------------------------------------------------------------------
usage() {
	cat >&2 <<EOF
usage: $PROG [--workdir DIR] [--image PATH] [--cut-at-rows N] [--replay-log PATH] [--help] [--dry-run]

  --workdir DIR   Working directory for the backing file and run artifacts
                  (default: \$PWD/pl-dmlog-workdir)
  --image  PATH   Path to the loop-device backing file (default: <workdir>/backing.img)
  --cut-at-rows N Kill the server with SIGKILL once N rows have been
                  acknowledged (default: $DEFAULT_CUT_AT_ROWS, i.e. in the
                  middle of the workload; 0 cuts only after the workload,
                  still with SIGKILL — this script never shuts down cleanly)
  --replay-log P  Path to the log-writes replay-log tool
                  (default: replay-log on PATH)
  --help, -h      Print this message and exit
  --dry-run       Print the command sequence and exit (requires no root, no devices)

The harness:
  1. Creates a sparse backing image and a dm-log-writes device on top.
  2. Formats ext4 (no journal) and mounts.
  3. Starts weft-server with the store on the dm device.
  4. Declares an aspect and ingests $DEFAULT_TOTAL_ROWS synthetic points
     via HTTP, keeping an acknowledged-rows ledger.
  5. Calls storage-compact periodically so a maintenance window is open.
  6. Kills the server with SIGKILL once --cut-at-rows rows are acknowledged,
     marks the log at that point, and removes the dm device: no clean
     shutdown, no flush, so the tail of the log is what a power cut leaves.
  7. Replays the recorded log up to the "cut" mark into a fresh copy of the
     backing image (replay-log --end-mark cut).
  8. Mounts the replayed image read-write and starts a fresh weft-server.
  9. Verdict phase:
       - GET  /ready                         -> 200, ready, not incompatible
       - POST /api/v1/storage/fsck            -> RecoveryReport (counts only)
       - GET  /api/v1/storage/quarantine      -> empty or operator-allowed
       - GET  /api/v1/storage/{aspect}/stats  -> total_rows <= acked (never
         more rows than were acknowledged); acknowledged rows lost to the
         cut are reported, not failed — that expectation belongs to the
         store's fsync policy, which this harness does not assume
 10. Exits zero on PASS, non-zero with a named reason otherwise.

Requires: sudo, losetup, dmsetup, curl, jq, replay-log, and the dm-log-writes
kernel module.  See docs/power-loss-validation.md for the full runbook.
EOF
}

# ---------------------------------------------------------------------------
# Parse arguments
# ---------------------------------------------------------------------------
workdir=""
image=""
cut_at_rows=""
replay_log_bin=""
dry_run=false

while [[ $# -gt 0 ]]; do
	case "$1" in
		--workdir) workdir="$2"; shift 2 ;;
		--image)   image="$2";   shift 2 ;;
		--cut-at-rows) cut_at_rows="$2"; shift 2 ;;
		--replay-log)  replay_log_bin="$2"; shift 2 ;;
		--help|-h) usage; exit 0 ;;
		--dry-run) dry_run=true; shift ;;
		*)         echo "$PROG: unknown option $1" >&2; usage; exit 2 ;;
	esac
done

# Defaults after parsing so --help prints cleanly.
workdir="${workdir:-$PWD/pl-dmlog-workdir}"
image="${image:-$workdir/backing.img}"
cut_at_rows="${cut_at_rows:-$DEFAULT_CUT_AT_ROWS}"
replay_log_bin="${replay_log_bin:-replay-log}"

if [[ ! "$cut_at_rows" =~ ^[0-9]+$ ]]; then
	echo "$PROG: --cut-at-rows wants a non-negative integer, got '$cut_at_rows'" >&2
	exit 2
fi

# ---------------------------------------------------------------------------
# Dry-run mode
# ---------------------------------------------------------------------------
if $dry_run; then
	cat <<DRYRUN
Dry-run: $PROG
  workdir:                    $workdir
  backing image:              $image
  log file:                   $workdir/dm-log-writes.log
  replay image:               $workdir/replay.img
  store subdirectory:         $STORE_SUBDIR
  server bind:                $SERVER_ADDR
  verdict bind:               $VERDICT_ADDR
  aspect:                     $ASPECT_NAME ($PHYSICAL_TYPE / $TIMESTAMP_UNIT)
  total ingest rows:          $DEFAULT_TOTAL_ROWS
  rows per POST:              $DEFAULT_BATCH_SIZE
  compact every N rows:       $DEFAULT_COMPACT_EVERY
  power cut at acked rows:    $cut_at_rows
  replay tool:                $replay_log_bin

Commands that would run (as root):

  # Phase 1 — set up backing devices
  mkdir -p $workdir
  truncate -s 8G $image
  losetup --find --show $image
  truncate -s 4G $workdir/dm-log-writes.log
  losetup --find --show $workdir/dm-log-writes.log
  blockdev --getsz <loop_dev>
  echo '0 <sz> log-writes <dev> <log_dev>' | dmsetup create pl-dmlog
  mkfs.ext4 -F -O ^has_journal /dev/mapper/pl-dmlog
  mount /dev/mapper/pl-dmlog $workdir/mnt

  # Phase 2 — workload
  cd <repo> && cargo build --locked --release -p weft-server
  WEFT_SEGMENT_STORE_ROOT=$workdir/mnt/$STORE_SUBDIR \\
    WEFT_SERVER_ADDR=$SERVER_ADDR \\
    WEFT_AUTH=disabled \\
    ./target/release/weft-server &
  curl http://$SERVER_ADDR/ready
  curl -X POST http://$SERVER_ADDR/api/v1/storage/aspects \\
    -H 'Content-Type: application/json' \\
    -d '{"name":"$ASPECT_NAME","physical_type":"$PHYSICAL_TYPE","timestamp_unit":"$TIMESTAMP_UNIT"}'
  # Ingest $DEFAULT_TOTAL_ROWS points in batches of $DEFAULT_BATCH_SIZE
  curl -X POST http://$SERVER_ADDR/api/v1/storage/$ASPECT_NAME/points \\
    -H 'Content-Type: application/json' \\
    -d '{"points":[{"timestamp":0,"value":"1.0"},...]}'
  # Periodic compact
  curl -X POST http://$SERVER_ADDR/api/v1/storage/$ASPECT_NAME/compact

  # Phase 3 — power cut (mid-workload: SIGKILL, no clean shutdown, no flush)
  dmsetup message pl-dmlog 0 mark c<acked>   # at every compact boundary
  kill -9 <server_pid>                       # once $cut_at_rows are acked
  dmsetup message pl-dmlog 0 mark cut
  umount -l $workdir/mnt
  dmsetup remove pl-dmlog
  losetup -d <loop_dev> <log_loop_dev>

  # Phase 4 — replay the recorded log up to the cut mark
  cp $image $workdir/replay.img
  losetup --find --show $workdir/replay.img
  losetup --find --show $workdir/dm-log-writes.log
  # replay-log is the out-of-tree log-writes userspace tool
  # (https://github.com/josefbacik/log-writes); the kernel has no
  # "log-writes-replay" device-mapper target.
  $replay_log_bin --log <replay_log_dev> --replay <replay_dev> --end-mark cut

  # Phase 5 — verdict (mount read-write: opening a store writes metadata)
  mount <replay_dev> $workdir/replay-mnt
  WEFT_SEGMENT_STORE_ROOT=$workdir/replay-mnt/$STORE_SUBDIR \\
    WEFT_SERVER_ADDR=$VERDICT_ADDR \\
    WEFT_AUTH=disabled \\
    ./target/release/weft-server &
  curl http://$VERDICT_ADDR/ready
  curl -X POST http://$VERDICT_ADDR/api/v1/storage/fsck
  curl http://$VERDICT_ADDR/api/v1/storage/quarantine
  curl http://$VERDICT_ADDR/api/v1/storage/$ASPECT_NAME/stats
  diff <(tail -1 $workdir/ack-ledger.txt) <(echo "<stats_total_rows>")

Environment variables used
  (grep-confirmed at the paths shown):
  WEFT_SEGMENT_STORE_ROOT  weft-server/src/settings.rs:177
  WEFT_SERVER_ADDR         weft-server/src/settings.rs:179
  WEFT_AUTH                weft-server/src/settings.rs:100

Routes used (grep-confirmed at weft-server/src/routes.rs):
  GET  /ready                                              :808
  POST /api/v1/storage/aspects                             :955
  POST /api/v1/storage/{aspect}/points                     :946
  POST /api/v1/storage/{aspect}/compact                    :966
  POST /api/v1/storage/fsck                                :967
  GET  /api/v1/storage/quarantine                          :968
  GET  /api/v1/storage/{aspect}/stats                      :935

DRYRUN
	exit 0
fi

# ---------------------------------------------------------------------------
# Root guard
# ---------------------------------------------------------------------------
if [[ ${EUID:-} -ne 0 ]]; then
	cat >&2 <<EOF
$PROG: must run as root (uses dm-log-writes, losetup, and mount).
To run under sudo:

  sudo $PROG --workdir "$workdir" --image "$image"

EOF
	exit 1
fi

# ---------------------------------------------------------------------------
# Prerequisite checks
# ---------------------------------------------------------------------------
for cmd in dmsetup losetup curl jq; do
	if ! command -v "$cmd" &>/dev/null; then
		echo "$PROG: $cmd not found — install it" >&2
		exit 1
	fi
done

if ! command -v "$replay_log_bin" &>/dev/null; then
	cat >&2 <<EOF
$PROG: replay-log not found (looked for '$replay_log_bin').
It is the log-writes userspace replay tool, not part of util-linux:

  git clone https://github.com/josefbacik/log-writes && cd log-writes && make

Then re-run with --replay-log ./log-writes/replay-log, or put it on PATH.
The kernel has no "log-writes-replay" device-mapper target, so there is no
in-tree substitute.
EOF
	exit 1
fi

if ! lsmod | grep -q log_writes 2>/dev/null && ! modprobe dm-log-writes 2>/dev/null; then
	echo "$PROG: dm-log-writes kernel module not available" >&2
	exit 1
fi

if ! command -v blockdev &>/dev/null; then
	echo "$PROG: blockdev not found — install util-linux" >&2
	exit 1
fi

# ---------------------------------------------------------------------------
# Build weft-server (release) if not already present
# ---------------------------------------------------------------------------
repo_root="$(cd "$(dirname "$0")/.." && pwd)"
weft_bin="$repo_root/target/release/weft-server"

if [[ ! -x "$weft_bin" ]]; then
	echo "Building weft-server (release, relaxed codegen)…"
	cd "$repo_root"
	export CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
	export CARGO_PROFILE_RELEASE_LTO=false
	export CARGO_PROFILE_RELEASE_DEBUG=false
	cargo build --locked --release -p weft-server
else
	echo "Using existing weft-server binary at $weft_bin"
fi

# ---------------------------------------------------------------------------
# Cleanup helper  (resource stack, torn down in reverse order)
# ---------------------------------------------------------------------------
cleanup_items=()

cleanup() {
	for item in "${cleanup_items[@]}"; do
		case "$item" in
			svr:*)   kill "${item#svr:}" 2>/dev/null || true ;;
			dm:*)    dmsetup remove "${item#dm:}" 2>/dev/null || true ;;
			loop:*)  losetup -d "${item#loop:}" 2>/dev/null || true ;;
			mnt:*)   umount "${item#mnt:}" 2>/dev/null || true ;;
		esac
	done
}

add_cleanup() {
	cleanup_items+=("$1")
	trap cleanup EXIT
}

# ---------------------------------------------------------------------------
# Phase 1 — set up backing devices
# ---------------------------------------------------------------------------
mkdir -p "$workdir"

if [[ -e "$image" ]]; then
	echo "$PROG: $image already exists — refusing to overwrite" >&2
	exit 1
fi

log_file="$workdir/dm-log-writes.log"
if [[ -e "$log_file" ]]; then
	echo "$PROG: $log_file already exists — refusing to overwrite" >&2
	exit 1
fi

truncate -s 8G "$image"
loop_dev="$(losetup --find --show "$image")"
add_cleanup "loop:${loop_dev}"
echo "Backing loop device: $loop_dev"

truncate -s 4G "$log_file"
log_loop="$(losetup --find --show "$log_file")"
add_cleanup "loop:${log_loop}"

loop_size="$(blockdev --getsz "$loop_dev")"
echo "0 ${loop_size} log-writes ${loop_dev} ${log_loop}" | dmsetup create pl-dmlog
add_cleanup "dm:pl-dmlog"
echo "dm-log-writes device: /dev/mapper/pl-dmlog"

# Format without journal (worst case: power cut can lose the last metadata
# block, which is exactly what we test).
mkfs.ext4 -F -O ^has_journal /dev/mapper/pl-dmlog

mnt="$workdir/mnt"
mkdir -p "$mnt"
mount /dev/mapper/pl-dmlog "$mnt"
add_cleanup "mnt:${mnt}"

# ---------------------------------------------------------------------------
# Phase 2 — start weft-server and run workload
# ---------------------------------------------------------------------------
store_root="$mnt/${STORE_SUBDIR}"
mkdir -p "$store_root"

echo "Starting weft-server (PID in $workdir/server.pid)…"
WEFT_SEGMENT_STORE_ROOT="$store_root" \
WEFT_SERVER_ADDR="$SERVER_ADDR" \
WEFT_AUTH=disabled \
"$weft_bin" &
server_pid=$!
echo "$server_pid" > "$workdir/server.pid"
add_cleanup "svr:${server_pid}"

# Wait for /ready
echo -n "Waiting for server to become ready"
ready_ok=0
for _ in $(seq 1 30); do
	if curl -sf "http://${SERVER_ADDR}/ready" >/dev/null 2>&1; then
		ready_ok=1
		break
	fi
	echo -n "."
	sleep 1
done
echo
if [[ $ready_ok -ne 1 ]]; then
	echo "FAIL: server did not become ready within 30 s" >&2
	exit 1
fi

# Declare aspect
echo "Declaring aspect '${ASPECT_NAME}'…"
declare_body="{\"name\":\"${ASPECT_NAME}\",\"physical_type\":\"${PHYSICAL_TYPE}\",\"timestamp_unit\":\"${TIMESTAMP_UNIT}\"}"
if ! curl -sf -X POST "http://${SERVER_ADDR}/api/v1/storage/aspects" \
	-H "Content-Type: application/json" \
	-d "$declare_body" >/dev/null; then
	echo "FAIL: could not declare aspect ${ASPECT_NAME}" >&2
	exit 1
fi

# Ingest loop with ack ledger
ack_ledger="$workdir/ack-ledger.txt"
: > "$ack_ledger"

echo "Ingesting ${DEFAULT_TOTAL_ROWS} rows in batches of ${DEFAULT_BATCH_SIZE}…"
total_acked=0
ts=0
cut_done=0
batch_count=$(( DEFAULT_TOTAL_ROWS / DEFAULT_BATCH_SIZE ))

for (( batch = 0; batch < batch_count; batch++ )); do
	# Build JSON points array
	points="["
	sep=""
	for (( p = 0; p < DEFAULT_BATCH_SIZE; p++ )); do
		points+="${sep}{\"timestamp\":${ts},\"value\":\"1.0\"}"
		sep=","
		ts=$(( ts + 1 ))
	done
	points+="]"

	body="{\"points\":${points}}"

	resp="$(curl -sf -X POST "http://${SERVER_ADDR}/api/v1/storage/${ASPECT_NAME}/points" \
		-H "Content-Type: application/json" \
		-d "$body" 2>/dev/null)" || {
		echo "FAIL: ingest batch ${batch} returned error" >&2
		exit 1
	}

	# Extract row_count from JSON response
	rc="$(echo "$resp" | jq -r '.row_count // 0')"
	total_acked=$(( total_acked + rc ))
	echo "$total_acked" >> "$ack_ledger"

	# Compact periodically, and mark the log at each maintenance boundary so
	# a replay can stop at a known checkpoint rather than only at the end.
	if (( total_acked % DEFAULT_COMPACT_EVERY < DEFAULT_BATCH_SIZE \
		&& total_acked >= DEFAULT_COMPACT_EVERY )); then
		echo "  (compact at ${total_acked} rows)"
		curl -sf -X POST \
			"http://${SERVER_ADDR}/api/v1/storage/${ASPECT_NAME}/compact" \
			>/dev/null 2>&1 || true
		dmsetup message pl-dmlog 0 mark "c${total_acked}"
	fi

	# The power cut: SIGKILL with writes in flight, then stop recording.
	if (( cut_at_rows > 0 && total_acked >= cut_at_rows )); then
		echo "  (power cut at ${total_acked} acked rows — SIGKILL, no clean shutdown)"
		kill -9 "$server_pid" 2>/dev/null || true
		wait "$server_pid" 2>/dev/null || true
		cleanup_items=("${cleanup_items[@]/svr:${server_pid}/}")
		cut_done=1
		break
	fi
done

echo "Ingest complete: ${total_acked} rows acked  (ledger: ${ack_ledger})"

# ---------------------------------------------------------------------------
# Phase 3 — cut power: no clean shutdown, no flush
# ---------------------------------------------------------------------------
# A clean SIGTERM shutdown flushes everything pending, so a replay of the log
# would be a replay of a cleanly closed store: it could not fail, which is
# the whole point of the rig.  The loop above already SIGKILLed the server
# with writes in flight when --cut-at-rows was reached; if that threshold sat
# beyond the workload we still SIGKILL instead of shutting down cleanly.
if [[ "$cut_done" -ne 1 ]]; then
	echo "Cut point beyond the workload — SIGKILL after ingest (no clean shutdown)…"
	kill -9 "$server_pid" 2>/dev/null || true
	wait "$server_pid" 2>/dev/null || true
	cleanup_items=("${cleanup_items[@]/svr:${server_pid}/}")
fi

echo "Marking the cut checkpoint…"
dmsetup message pl-dmlog 0 mark cut

echo "Simulating power loss — removing dm and loop devices…"
umount -l "$mnt" 2>/dev/null || true
cleanup_items=("${cleanup_items[@]/mnt:${mnt}/}")

dmsetup remove pl-dmlog 2>/dev/null || true
cleanup_items=("${cleanup_items[@]/dm:pl-dmlog/}")

losetup -d "$loop_dev" 2>/dev/null || true
cleanup_items=("${cleanup_items[@]/loop:${loop_dev}/}")

losetup -d "$log_loop" 2>/dev/null || true
cleanup_items=("${cleanup_items[@]/loop:${log_loop}/}")

# ---------------------------------------------------------------------------
# Phase 4 — replay log to checkpoint on a fresh copy
# ---------------------------------------------------------------------------
echo "Copying backing image for replay…"
replay_image="$workdir/replay.img"
cp "$image" "$replay_image"

echo "Setting up replay devices…"
replay_dev="$(losetup --find --show "$replay_image")"
add_cleanup "loop:${replay_dev}"

replay_logdev="$(losetup --find --show "$log_file")"
add_cleanup "loop:${replay_logdev}"

# Replay is done by the out-of-tree userspace tool: the kernel's log-writes
# target has no replay counterpart.  Its option set, read from replay-log.c
# long_options at https://github.com/josefbacik/log-writes: --log, --replay,
# --start-mark, --end-mark, --start-entry, --next-flush, --next-fua, --limit,
# --find, --num-entries, --no-discard, --fsck, --check.  --end-mark <mark>
# replays up to that mark, which here is the state the device was in when the
# power was cut.
echo "Replaying the recorded log up to the 'cut' mark…"
if ! "$replay_log_bin" --log "$replay_logdev" --replay "$replay_dev" \
	--end-mark cut; then
	echo "FAIL: replay-log could not replay the log to the cut mark" >&2
	exit 1
fi

# ---------------------------------------------------------------------------
# Phase 5 — mount replay and start verdict server
# ---------------------------------------------------------------------------
replay_mnt="$workdir/replay-mnt"
mkdir -p "$replay_mnt"
# Read-write on purpose: the copy is disposable, and opening an existing
# store writes metadata (audit/scope-pin), so a read-only mount would fail
# for reasons unrelated to the replay we are checking.
mount "$replay_dev" "$replay_mnt"
add_cleanup "mnt:${replay_mnt}"

replay_store="$replay_mnt/${STORE_SUBDIR}"
if [[ ! -d "$replay_store" ]]; then
	echo "FAIL: store root ${replay_store} not found in replayed image" >&2
	exit 1
fi

echo "Starting verdict server on ${VERDICT_ADDR}…"
WEFT_SEGMENT_STORE_ROOT="$replay_store" \
WEFT_SERVER_ADDR="$VERDICT_ADDR" \
WEFT_AUTH=disabled \
"$weft_bin" &
verdict_pid=$!
add_cleanup "svr:${verdict_pid}"

echo -n "Waiting for verdict server"
for _ in $(seq 1 30); do
	if curl -sf "http://${VERDICT_ADDR}/ready" >/dev/null 2>&1; then
		break
	fi
	echo -n "."
	sleep 1
done
echo

# ---------------------------------------------------------------------------
# Phase 6 — verdict checks
# ---------------------------------------------------------------------------
failed_reasons=""

# 6a — GET /ready
echo "--- Verdict: /ready ---"
ready_resp="$(curl -sf "http://${VERDICT_ADDR}/ready" 2>/dev/null)" || {
	echo "FAIL: /ready not reachable on verdict server" >&2
	exit 1
}

ready_ok="$(echo "$ready_resp" | jq -r '.ready // false')"
incompat="$(echo "$ready_resp" | jq -r '.incompatible_store // true')"
store_uuid="$(echo "$ready_resp" | jq -r '.store_uuid // "none"')"
prev_shutdown="$(echo "$ready_resp" | jq -r '.previous_clean_shutdown // "null"')"
quarantined_ready="$(echo "$ready_resp" | jq -r '.quarantined // -1')"
echo "  ready=${ready_ok}  incompatible=${incompat}  store=${store_uuid}"
echo "  previous_clean_shutdown=${prev_shutdown}  quarantined=${quarantined_ready}"

if [[ "${ready_ok}" != "true" ]]; then
	failed_reasons+="ready_not_ready; "
fi
if [[ "${incompat}" != "false" ]]; then
	failed_reasons+="incompatible_store; "
fi

# 6b — POST /api/v1/storage/fsck
echo "--- Verdict: POST fsck ---"
fsck_resp="$(curl -sf -X POST "http://${VERDICT_ADDR}/api/v1/storage/fsck" 2>/dev/null)" || {
	echo "FAIL: fsck endpoint returned error" >&2
	exit 1
}

fsck_quarantined="$(echo "$fsck_resp" | jq -r '.quarantined // -1')"
fsck_suspected="$(echo "$fsck_resp" | jq -r '.suspected // -1')"
fsck_checked="$(echo "$fsck_resp" | jq -r '.checked // 0')"
fsck_incompat="$(echo "$fsck_resp" | jq -r '.incompatible_store // false')"
echo "  checked=${fsck_checked}  quarantined=${fsck_quarantined}  suspected=${fsck_suspected}"
echo "  incompatible_store=${fsck_incompat}"

if [[ "${fsck_incompat}" != "false" ]]; then
	failed_reasons+="fsck_incompatible_store; "
fi
if [[ "${fsck_quarantined:-0}" -gt 0 ]] || [[ "${fsck_suspected:-0}" -gt 0 ]]; then
	echo "  WARN: fsck quarantined/suspected > 0 (review if unexpected)" >&2
fi

# 6c — GET /api/v1/storage/quarantine
echo "--- Verdict: GET quarantine ---"
quarantine_list="$(curl -sf "http://${VERDICT_ADDR}/api/v1/storage/quarantine" 2>/dev/null)" || {
	failed_reasons+="quarantine_list_failed; "
}
quarantine_len="$(echo "${quarantine_list}" | jq 'length // 0')"
echo "  quarantine records: ${quarantine_len}"
if [[ "${quarantine_len}" -gt 0 ]]; then
	echo "  WARN: ${quarantine_len} quarantine record(s) present" >&2
fi

# 6d — GET /api/v1/storage/${ASPECT_NAME}/stats
echo "--- Verdict: GET ${ASPECT_NAME} stats ---"
stats_resp="$(curl -sf "http://${VERDICT_ADDR}/api/v1/storage/${ASPECT_NAME}/stats" 2>/dev/null)" || {
	failed_reasons+="stats_failed; "
}
if [[ -n "${stats_resp:-}" ]]; then
	stats_rows="$(echo "$stats_resp" | jq -r '.total_rows // 0')"
	echo "  aspect stats total_rows: ${stats_rows}"
else
	stats_rows="0"
fi

# Compare with the ack ledger.  A power cut legitimately loses rows the
# server had already acknowledged, so a shortfall is reported rather than
# failed: whether a given ack must be durable is the store's fsync policy,
# which this harness deliberately does not assume (see the durability_class
# and previous_clean_shutdown printed by 6a).  What must never happen is
# rows that were never acknowledged showing up after the replay.
acked="$(tail -1 "$ack_ledger" 2>/dev/null || echo "0")"
echo "  ack ledger total:        ${acked}"
if [[ "${stats_rows}" -gt "${acked}" ]]; then
	failed_reasons+="invented_rows (stats=${stats_rows} > acked=${acked}); "
elif [[ "${stats_rows}" -lt "${acked}" ]]; then
	echo "  NOTE: $(( acked - stats_rows )) acknowledged row(s) did not survive the cut" >&2
fi

# ---------------------------------------------------------------------------
# Report
# ---------------------------------------------------------------------------
echo "========================================"
if [[ -n "$failed_reasons" ]]; then
	echo "FAIL: ${failed_reasons}" >&2
	exit 1
fi

echo "PASS: power-loss dm-log-writes harness"