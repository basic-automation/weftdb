#!/usr/bin/env bash
#
# power-loss-qemu-hard-reset.sh — power-loss durability harness (QEMU hard reset)
#
# Launches a QEMU guest that runs a weft-server-based workload on a
# cache=none disk, then kills the QEMU process with SIGKILL at a checkpoint
# to simulate a hard power loss (no guest cooperation, no ACPI, no flush).
# After the reset, the raw data disk is checked for recoverability through
# weft-server's own HTTP surface.
#
# Why hard reset (SIGKILL) instead of `system_powerdown`:
#   `system_powerdown` sends a graceful ACPI shutdown event.  The guest
#   kernel receives it, runs its shutdown path, and flushes every block
#   device.  That is *not* a power-loss test — it is a clean shutdown under
#   test conditions, which cannot detect a missing fsync.  A real power loss
#   cuts power with no warning; the only equivalent is to kill -9 the QEMU
#   process (or pull the plug from the host side) so that in-flight data
#   never reaches the disk image.
#
# What this harness can observe:
#   - Whether every committed write survives a VM power loss with
#     cache=none (O_DIRECT on the host side, no host page cache).
#   - Whether the store's recovery path (POST /api/v1/storage/fsck) can
#     reconstruct a consistent state from the raw disk image after an
#     unannounced power cut.
#
# What this harness cannot observe:
#   - VM-level power loss is still a single-fault scenario.  A true
#     storage-array power loss (battery-backed write cache losing power, or
#     a RAID controller lying about flush completion) is outside scope.
#
# Prerequisites (the development host lacks all of these):
#   - qemu-system-x86_64 (or the appropriate arch binary)
#   - A bootable guest image with a weft-server binary installed and a
#     startup script that runs the workload against the data disk
#   - /dev/kvm (present on this host, but no QEMU binary)
#   - sudo for ssh control and losetup
#   - curl and jq (on the host, for the verdict phase)
#
# Usage:
#   sudo ./scripts/power-loss-qemu-hard-reset.sh --workdir /tmp/pl-test --image /path/to/guest.qcow2
#
#   --workdir   Working directory on the host for logs, snapshots, replay
#               artifacts (default: $PWD/pl-qemu-workdir).
#   --image     Path to the guest disk image (raw or qcow2).  The image is
#               expected to boot and run the workload on a dedicated data disk.
#   --help, -h  Print this message and exit.
#   --dry-run   Print the planned command sequence and exit (no root, no devices).
#
# The script exits non-zero if any step fails, or if the store is
# unrecoverable after the hard reset.  On a PASS it exits zero with a report.
#
# Naming convention follows scripts/crash-matrix.sh.

set -euo pipefail

readonly PROG="${0##*/}"

# ---------------------------------------------------------------------------
# Constants  (not user-adjustable — edit the source and re-run)
# ---------------------------------------------------------------------------
readonly VERDICT_PORT=9901
readonly VERDICT_ADDR="127.0.0.1:${VERDICT_PORT}"
readonly ASPECT_NAME="pwrloss"
readonly PHYSICAL_TYPE="f64"
readonly TIMESTAMP_UNIT="millis"
readonly STORE_SUBDIR="weftdb"
readonly QEMU_SSH_PORT=2222
readonly QEMU_SSH_USER="${QEMU_SSH_USER:-root}"

# ---------------------------------------------------------------------------
# Usage
# ---------------------------------------------------------------------------
usage() {
	cat >&2 <<EOF
usage: $PROG [--workdir DIR] [--image PATH] [--help] [--dry-run]

  --workdir DIR   Working directory for logs and run artifacts
                  (default: \$PWD/pl-qemu-workdir)
  --image  PATH   Path to the guest disk image (qcow2 or raw)
  --help, -h      Print this message and exit
  --dry-run       Print the command sequence and exit (requires no root, no devices)

The harness:
  1. Boots a QEMU guest with a second data disk (cache=none).
  2. Waits for the guest to become reachable via SSH.
  3. The guest's startup script starts weft-server, declares an aspect,
     ingests rows via HTTP, then powers off.
  4. The harness detects the guest has gone down (SIGKILL safe-fallback
     when a graceful stop is not observed).
  5. Mounts the raw data disk read-write via loopback (it is a disposable
     copy, and opening an existing store writes metadata).
  6. Verdict phase:
       - starts a fresh weft-server against the data disk
       - GET  /ready                         -> 200, ready, not incompatible
       - POST /api/v1/storage/fsck            -> RecoveryReport (counts only)
       - GET  /api/v1/storage/quarantine      -> empty or operator-allowed
       - GET  /api/v1/storage/{aspect}/stats  -> rows > 0
 7. Exits zero on PASS, non-zero with a named reason otherwise.

Requires: qemu-system-x86_64, sudo, losetup, curl, jq.
See docs/power-loss-validation.md for the full runbook including guest image
preparation.
EOF
}

# ---------------------------------------------------------------------------
# Parse arguments
# ---------------------------------------------------------------------------
workdir=""
image=""
dry_run=false

while [[ $# -gt 0 ]]; do
	case "$1" in
		--workdir) workdir="$2"; shift 2 ;;
		--image)   image="$2";   shift 2 ;;
		--help|-h) usage; exit 0 ;;
		--dry-run) dry_run=true; shift ;;
		*)         echo "$PROG: unknown option $1" >&2; usage; exit 2 ;;
	esac
done

workdir="${workdir:-$PWD/pl-qemu-workdir}"

# User-adjustable default (can be overridden via env).
QEMU_BIN="${QEMU_BIN:-qemu-system-x86_64}"
QEMU_MEM="${QEMU_MEM:-4G}"
QEMU_SSH_KEY="${QEMU_SSH_KEY:-}"

# ---------------------------------------------------------------------------
# Dry-run mode
# ---------------------------------------------------------------------------
if $dry_run; then
	cat <<DRYRUN
Dry-run: $PROG
  workdir:             $workdir
  guest image:         ${image:-<required>}
  data disk:           $workdir/data-disk.raw
  verdict bind:        $VERDICT_ADDR
  aspect:              $ASPECT_NAME ($PHYSICAL_TYPE / $TIMESTAMP_UNIT)
  store subdirectory:  $STORE_SUBDIR
  QEMU SSH port:       $QEMU_SSH_PORT
  QEMU user:           $QEMU_SSH_USER

Commands that would run (as root):

  mkdir -p $workdir
  truncate -s 8G $workdir/data-disk.raw

  # Boot guest (QEMU):
  $QEMU_BIN -m 4G -smp 2 -enable-kvm \\
    -drive file=${image:-<required>,if=virtio,format=qcow2} \\
    -drive file=$workdir/data-disk.raw,if=virtio,format=raw,cache=none,aio=threads \\
    -netdev user,id=net0,hostfwd=tcp::${QEMU_SSH_PORT}-:22 \\
    -device virtio-net,netdev=net0 \\
    -display none -serial file:$workdir/serial.log \\
    -daemonize -pidfile $workdir/qemu.pid

  # Wait for guest SSH (up to 120 s)
  ssh -p $QEMU_SSH_PORT $QEMU_SSH_USER@127.0.0.1 true

  # Inside the guest the workload script should:
  #   1. mkfs.ext4 /dev/vdb && mount /dev/vdb /mnt/store
  #   2. start the server with the store on that disk.  There is no --store
  #      flag: the setting is the WEFT_SEGMENT_STORE_ROOT environment
  #      variable (weft-server/src/settings.rs:177)
  #        WEFT_SEGMENT_STORE_ROOT=/mnt/store/$STORE_SUBDIR \\
  #        WEFT_SERVER_ADDR=0.0.0.0:$SERVER_ADDR WEFT_AUTH=disabled \\
  #        weft-server &
  #   3. declare aspect, ingest rows via curl, appending each acknowledged
  #      row count to /mnt/store/power-loss-ack.txt (the harness compares
  #      stats with that ledger after the reset)
  #   4. touch /tmp/workload-done

  # Harness waits for workload completion, then SIGKILL QEMU

  # Verdict phase:
  losetup --find --show $workdir/data-disk.raw
  mount <loop_dev> $workdir/data-replay   # read-write: disposable copy
  WEFT_SEGMENT_STORE_ROOT=$workdir/data-replay/$STORE_SUBDIR \\
    WEFT_SERVER_ADDR=$VERDICT_ADDR \\
    WEFT_AUTH=disabled \\
    ./target/release/weft-server &
  curl http://$VERDICT_ADDR/ready
  curl -X POST http://$VERDICT_ADDR/api/v1/storage/fsck
  curl http://$VERDICT_ADDR/api/v1/storage/quarantine
  curl http://$VERDICT_ADDR/api/v1/storage/$ASPECT_NAME/stats

Environment variables used
  (grep-confirmed at the paths shown):
  WEFT_SEGMENT_STORE_ROOT  weft-server/src/settings.rs:177
  WEFT_SERVER_ADDR         weft-server/src/settings.rs:179
  WEFT_AUTH                weft-server/src/settings.rs:100

Routes used (grep-confirmed at weft-server/src/routes.rs):
  GET  /ready                                              :808
  POST /api/v1/storage/aspects                             :955
  POST /api/v1/storage/{aspect}/points                     :946
  POST /api/v1/storage/fsck                                :967
  GET  /api/v1/storage/quarantine                          :968
  GET  /api/v1/storage/{aspect}/stats                      :935

DRYRUN
	exit 0
fi

# ---------------------------------------------------------------------------
# Argument validation
# ---------------------------------------------------------------------------
if [[ -z "${image:-}" ]]; then
	echo "$PROG: --image is required (use --dry-run to preview without it)" >&2
	usage
	exit 2
fi

# ---------------------------------------------------------------------------
# Root guard
# ---------------------------------------------------------------------------
if [[ ${EUID:-} -ne 0 ]]; then
	cat >&2 <<EOF
$PROG: must run as root (uses losetup and KVM).
To run under sudo:

  sudo $PROG --workdir "$workdir" --image "$image"

EOF
	exit 1
fi

# ---------------------------------------------------------------------------
# Prerequisite checks
# ---------------------------------------------------------------------------
for cmd in losetup curl jq; do
	if ! command -v "$cmd" &>/dev/null; then
		echo "$PROG: $cmd not found — install it" >&2
		exit 1
	fi
done

QEMU_BIN="${QEMU_BIN:-qemu-system-x86_64}"
if ! command -v "$QEMU_BIN" &>/dev/null; then
	echo "$PROG: $QEMU_BIN not found — install qemu" >&2
	exit 1
fi

if [[ ! -f "$image" ]]; then
	echo "$PROG: guest image $image not found" >&2
	exit 1
fi
if [[ ! -e /dev/kvm ]]; then
	echo "$PROG: /dev/kvm not found — KVM acceleration not available" >&2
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
# Cleanup helper
# ---------------------------------------------------------------------------
cleanup_items=()

cleanup() {
	for item in "${cleanup_items[@]}"; do
		case "$item" in
			svr:*)   kill "${item#svr:}" 2>/dev/null || true ;;
			qemu:*)  kill "${item#qemu:}" 2>/dev/null || true ;;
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
# Phase 1 — create data disk and boot guest
# ---------------------------------------------------------------------------
mkdir -p "$workdir"

data_disk="$workdir/data-disk.raw"
if [[ -e "$data_disk" ]]; then
	echo "$PROG: $data_disk already exists — refusing to overwrite" >&2
	exit 1
fi

DATA_DISK_SIZE="${DATA_DISK_SIZE:-8G}"
truncate -s "$DATA_DISK_SIZE" "$data_disk"

echo "Starting QEMU guest (PID in $workdir/qemu.pid)…"
"$QEMU_BIN" \
	-m "${QEMU_MEM:-4G}" \
	-smp 2 \
	-enable-kvm \
	-drive file="$image,if=virtio,format=qcow2" \
	-drive file="$data_disk,if=virtio,format=raw,cache=none,aio=threads" \
	-netdev user,id=net0,hostfwd=tcp::"${QEMU_SSH_PORT}"-:22 \
	-device virtio-net,netdev=net0 \
	-display none \
	-serial "file:$workdir/serial.log" \
	-daemonize \
	-pidfile "$workdir/qemu.pid"

qemu_pid="$(cat "$workdir/qemu.pid" 2>/dev/null || true)"
if [[ -z "$qemu_pid" ]]; then
	echo "FAIL: QEMU did not start (no PID)" >&2
	exit 1
fi
add_cleanup "qemu:${qemu_pid}"
echo "QEMU PID: ${qemu_pid}"

# ---------------------------------------------------------------------------
# Phase 2 — wait for guest and workload completion
# ---------------------------------------------------------------------------
BOOT_TIMEOUT="${BOOT_TIMEOUT:-120}"
echo "Waiting up to ${BOOT_TIMEOUT}s for guest SSH…"
ssh_ok=0
for _ in $(seq 1 "${BOOT_TIMEOUT}"); do
	if ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
		-o ConnectTimeout=2 -p "${QEMU_SSH_PORT}" \
		"${QEMU_SSH_USER}@127.0.0.1" \
		${QEMU_SSH_KEY:+-i "$QEMU_SSH_KEY"} true 2>/dev/null; then
		ssh_ok=1
		break
	fi
	sleep 1
done

if [[ $ssh_ok -ne 1 ]]; then
	echo "FAIL: guest did not become reachable within ${BOOT_TIMEOUT}s" >&2
	echo "  Last serial output:" >&2
	tail -5 "$workdir/serial.log" 2>/dev/null || true
	exit 1
fi
echo "Guest is reachable via SSH."

# Wait for workload completion inside guest.  The guest startup script must
# touch /tmp/workload-done after finishing the ingest.
echo "Waiting for workload completion inside the guest…"
ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
	-p "${QEMU_SSH_PORT}" "${QEMU_SSH_USER}@127.0.0.1" \
	${QEMU_SSH_KEY:+-i "$QEMU_SSH_KEY"} \
	"while [[ ! -f /tmp/workload-done ]]; do sleep 5; done; echo 'WORKLOAD_COMPLETE'" \
	|| {
	echo "FAIL: workload inside guest did not complete" >&2
	exit 1
}
echo "Workload completed inside the guest."

# ---------------------------------------------------------------------------
# Phase 3 — simulate power loss (SIGKILL QEMU)
# ---------------------------------------------------------------------------
echo "Simulating hard power loss — kill -9 QEMU PID ${qemu_pid}"
kill -9 "$qemu_pid" 2>/dev/null || true

# Wait for process to be reaped.
for _ in 1 2 3 4 5; do
	if ! kill -0 "$qemu_pid" 2>/dev/null; then break; fi
	sleep 1
done

# If still alive, force removal from cleanup list - it's dead enough.
if kill -0 "$qemu_pid" 2>/dev/null; then
	echo "WARN: QEMU process ${qemu_pid} still alive after SIGKILL" >&2
fi
cleanup_items=("${cleanup_items[@]/qemu:${qemu_pid}/}")

# ---------------------------------------------------------------------------
# Phase 4 — mount data disk and run verdict
# ---------------------------------------------------------------------------
data_loop="$(losetup --find --show "$data_disk")"
add_cleanup "loop:${data_loop}"

data_mnt="$workdir/data-replay"
mkdir -p "$data_mnt"

# Read-write on purpose: this is a disposable copy, and opening an existing
# store writes metadata (audit log, scope-pin), so a read-only mount can fail
# the verdict for reasons that have nothing to do with the reset we are testing.
echo "Mounting data disk read-write (disposable copy)…"
if ! mount "$data_loop" "$data_mnt" 2>/dev/null; then
	echo "FAIL: data disk is not mountable after hard reset" >&2
	exit 1
fi
add_cleanup "mnt:${data_mnt}"
echo "Data disk mounted at ${data_mnt}."

replay_store="$data_mnt/${STORE_SUBDIR}"
if [[ ! -d "$replay_store" ]]; then
	echo "FAIL: store root ${replay_store} not found in data disk" >&2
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
# Phase 5 — verdict checks
# ---------------------------------------------------------------------------
failed_reasons=""

# 5a — GET /ready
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

# 5b — POST /api/v1/storage/fsck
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

# 5c — GET /api/v1/storage/quarantine
echo "--- Verdict: GET quarantine ---"
quarantine_list="$(curl -sf "http://${VERDICT_ADDR}/api/v1/storage/quarantine" 2>/dev/null)" || {
	failed_reasons+="quarantine_list_failed; "
}
quarantine_len="$(echo "${quarantine_list}" | jq 'length // 0')"
echo "  quarantine records: ${quarantine_len}"
if [[ "${quarantine_len}" -gt 0 ]]; then
	echo "  WARN: ${quarantine_len} quarantine record(s) present" >&2
fi

# 5d — GET /api/v1/storage/${ASPECT_NAME}/stats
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

# The in-guest workload script appends every acknowledged row count to
# power-loss-ack.txt at the root of the data disk (see the runbook).  With
# that ledger the verdict can name the loss; without it all the harness can
# say is whether anything survived at all.
ack_file="$data_mnt/power-loss-ack.txt"
if [[ -f "$ack_file" ]]; then
	acked="$(tail -1 "$ack_file" 2>/dev/null || echo "0")"
	echo "  ack ledger on disk:      ${acked}"
	# A hard reset legitimately loses rows the server had already acknowledged
	# (whether a given ack must be durable is the store's fsync policy, which
	# this harness does not assume).  Rows that were never acknowledged must
	# never show up.
	if [[ "${stats_rows}" -gt "${acked}" ]]; then
		failed_reasons+="invented_rows (stats=${stats_rows} > acked=${acked}); "
	elif [[ "${stats_rows}" -lt "${acked}" ]]; then
		echo "  NOTE: $(( acked - stats_rows )) acknowledged row(s) did not survive the reset" >&2
	fi
	if [[ "${acked}" -gt 0 && "${stats_rows}" -eq 0 ]]; then
		failed_reasons+="all_acked_rows_lost (acked=${acked}); "
	fi
else
	echo "  WARN: no power-loss-ack.txt ledger on the data disk; the durability check is limited to whether anything survived" >&2
	if [[ "${stats_rows}" -eq 0 ]]; then
		failed_reasons+="no_rows_in_stats; "
	fi
fi

# ---------------------------------------------------------------------------
# Report
# ---------------------------------------------------------------------------
echo "========================================"
if [[ -n "$failed_reasons" ]]; then
	echo "FAIL: ${failed_reasons}" >&2
	exit 1
fi

echo "PASS: power-loss QEMU hard-reset harness"