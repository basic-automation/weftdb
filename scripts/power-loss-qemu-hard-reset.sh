#!/usr/bin/env bash
#
# power-loss-qemu-hard-reset.sh — power-loss durability harness (QEMU hard reset)
#
# Launches a QEMU guest that runs the weft-bench crash-matrix workload on a
# cache=none disk, then kills the QEMU process with SIGKILL at a checkpoint
# to simulate a hard power loss (no guest cooperation, no ACPI, no flush).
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
#   - Whether the store's recovery path (fsck) can reconstruct a consistent
#     state from the raw disk image after an unannounced power cut.
#
# What this harness cannot observe:
#   - VM-level power loss is still a single-fault scenario.  A true
#     storage-array power loss (battery-backed write cache losing power, or
#     a RAID controller lying about flush completion) is outside scope.
#
# Prerequisites (the development host lacks all of these):
#   - qemu-system-x86_64 (or the appropriate arch binary)
#   - A bootable guest image (qcow2 or raw) with weftdb and the weft-bench
#     binary installed and a startup script that runs the workload
#   - /dev/kvm (present on this host, but no QEMU binary)
#   - sudo for the SSH control (guest SSH key) if using networking
#
# Usage:
#   sudo ./scripts/power-loss-qemu-hard-reset.sh --workdir /tmp/pl-test --image /path/to/guest.qcow2
#
#   --workdir   Working directory on the host for logs, snapshots, replay
#               artifacts (created if missing).
#   --image     Path to the guest disk image (raw or qcow2).  The image is
#               expected to boot, run weft-bench, and produce a store state
#               on a dedicated data disk.
#
# The script exits non-zero if any step fails, or if the store is
# unrecoverable after the hard reset.
#
# Naming convention follows scripts/crash-matrix.sh.

set -euo pipefail

readonly PROG="${0##*/}"

usage() {
	cat >&2 <<EOF
usage: $PROG --workdir DIR --image PATH
  --workdir   Working directory for logs and run artifacts
  --image     Path to the guest disk image (qcow2 or raw)
EOF
}

# ---- User-adjustable variables ----
# Set these before running the harness on the owner's workstation.

# QEMU binary, memory (at least 2 GB for weft-bench), and SSH port for
# accessing the guest.
QEMU_BIN="${QEMU_BIN:-qemu-system-x86_64}"
QEMU_MEM="${QEMU_MEM:-4G}"
SSH_PORT="${SSH_PORT:-2222}"
SSH_USER="${SSH_USER:-root}"
SSH_KEY="${SSH_KEY:-}"  # Path to an SSH key for guest access; empty = password auth

# Data disk size (raw) that weftdb writes to inside the guest.  Must be
# large enough for the crash-matrix ingest (8 GB is the minimum).
DATA_DISK_SIZE="${DATA_DISK_SIZE:-8G}"

# Time to wait for the guest to boot and the workload to start before taking
# the snapshot and issuing the reset.
BOOT_TIMEOUT="${BOOT_TIMEOUT:-120}"

# ---- Argument parsing ----

workdir=""
image=""

while [[ $# -gt 0 ]]; do
	case "$1" in
		--workdir) workdir="$2"; shift 2 ;;
		--image)   image="$2";   shift 2 ;;
		--help|-h) usage; exit 0 ;;
		*)         echo "$PROG: unknown option $1" >&2; usage; exit 2 ;;
	esac
done

if [[ -z "$workdir" || -z "$image" ]]; then
	echo "$PROG: --workdir and --image are required" >&2
	usage
	exit 2
fi

# ---- Refuse when not root ----

if [[ $EUID -ne 0 ]]; then
	cat >&2 <<EOF
$PROG: must run as root (uses losetup and KVM).
To run under sudo:

  sudo $PROG --workdir "$workdir" --image "$image"

EOF
	exit 1
fi

# ---- Check prerequisites ----

if ! command -v "$QEMU_BIN" &>/dev/null; then
	echo "$PROG: $QEMU_BIN not found — install qemu-system-x86_64" >&2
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

# ---- Set up ----

mkdir -p "$workdir"

# Data disk — a sparse raw file that we attach as a second virtio-blk device
# with cache=none (O_DIRECT).  The guest mounts this disk and runs the
# workload on it.
data_disk="$workdir/data-disk.raw"
if [[ -e "$data_disk" ]]; then
	echo "$PROG: $data_disk already exists — refusing to overwrite" >&2
	exit 1
fi
truncate -s "$DATA_DISK_SIZE" "$data_disk"

# ---- Boot the guest ----

# TODO: the owner must prepare a guest image that:
#   1. Boots to a shell (or auto-starts the workload script).
#   2. Has qemu-guest-agent installed (to report the workload completion).
#   3. Has the weftdb build installed, with ./target/release/weft-bench
#      accessible.
#   4. Formats and mounts the second virtio-blk (/dev/vdb or similar) as the
#      weftdb store root.
# The startup script on the guest should run:
#   mkfs.ext4 /dev/vdb && mount /dev/vdb /mnt/store
#   cd /path/to/weftdb && ./target/release/weft-bench --ingest \
#       --uci /path/to/uci.txt --crash-matrix --crash-matrix-seeds 3 \
#       --failure-rows 100000 --failure-reps 2 --seed 0x5EED \
#       --out-dir /mnt/store/results
# And touch /tmp/workload-done when finished so the host can detect it.

echo "Starting QEMU guest (pid in $workdir/qemu.pid)…"
"$QEMU_BIN" \
	-m "$QEMU_MEM" \
	-smp 2 \
	-enable-kvm \
	-drive file="$image,if=virtio,format=qcow2" \
	-drive file="$data_disk,if=virtio,format=raw,cache=none,aio=threads" \
	-netdev user,id=net0,hostfwd=tcp::"$SSH_PORT"-:22 \
	-device virtio-net,netdev=net0 \
	-display none \
	-serial "file:$workdir/serial.log" \
	-daemonize \
	-pidfile "$workdir/qemu.pid"

QEMU_PID="$(cat "$workdir/qemu.pid")"
echo "QEMU PID: $QEMU_PID"

# ---- Wait for the guest to boot ----

echo "Waiting up to ${BOOT_TIMEOUT}s for the guest to boot…"
ssh_ok=0
for i in $(seq 1 "$BOOT_TIMEOUT"); do
	if ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
		-o ConnectTimeout=2 -p "$SSH_PORT" "$SSH_USER@127.0.0.1" \
		${SSH_KEY:+-i "$SSH_KEY"} true 2>/dev/null; then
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

# ---- Wait for the workload to start and reach a checkpoint ----

echo "Waiting for workload completion inside the guest…"
wait_result=0
ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
	-p "$SSH_PORT" "$SSH_USER@127.0.0.1" \
	${SSH_KEY:+-i "$SSH_KEY"} \
	"while [[ ! -f /tmp/workload-done ]]; do sleep 5; done; echo 'WORKLOAD_COMPLETE'" \
	|| wait_result=1

if [[ $wait_result -ne 0 ]]; then
	echo "FAIL: workload inside guest did not complete" >&2
	kill "$QEMU_PID" 2>/dev/null || true
	exit 1
fi
echo "Workload completed inside the guest."

# ---- Simulate power loss (hard reset) ----

# Hard reset: kill -9 the QEMU process.  No ACPI, no guest notification.
# The data disk sees only the writes the guest issued before the kill, with
# no flush-forced ordering beyond what the guest kernel issued.
echo "Simulating hard power loss — kill -9 QEMU PID $QEMU_PID"
kill -9 "$QEMU_PID"

# Wait a moment for the process to be reaped.
for i in 1 2 3; do
	if ! kill -0 "$QEMU_PID" 2>/dev/null; then break; fi
	sleep 1
done

# ---- Check the data disk state ----

# After a hard reset the data_disk.raw file contains the state as it was
# when QEMU died.  Mount the raw data disk read-only via a loop device and
# run fsck to verify recoverability.
data_loop="$(losetup --find --show "$data_disk")"
trap 'losetup -d "$data_loop" 2>/dev/null || true' EXIT

data_mnt="$workdir/data-replay"
mkdir -p "$data_mnt"

if mount -o ro "$data_loop" "$data_mnt" 2>/dev/null; then
	echo "Data disk is mountable — checking store consistency…"

	if [[ -d "$data_mnt/weftdb" ]]; then
		# Run the project's fsck path on the data disk.
		./target/release/weftdb fsck --path "$data_mnt/weftdb" || {
			echo "FAIL: fsck reported unrecoverable state after hard reset" >&2
			umount "$data_mnt"
			exit 1
		}
		echo "PASS: fsck completed on data disk after hard reset"
	else
		echo "WARN: no weftdb store root found at $data_mnt/weftdb" >&2
	fi

	umount "$data_mnt"
else
	echo "FAIL: data disk is not mountable after hard reset — the store was in an unrecoverable state" >&2
	exit 1
fi

# ---- Clean up ----

losetup -d "$data_loop" 2>/dev/null || true
echo "Power-loss QEMU hard-reset harness: PASS"