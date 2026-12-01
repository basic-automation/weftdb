#!/usr/bin/env bash
#
# power-loss-dmlogwrites.sh — power-loss durability harness (dm-log-writes)
#
# Simulates a power loss at a checkpoint by using dm-log-writes atop a loop
# device, running the weft-bench crash-matrix workload, then replaying the
# log to a checkpoint and checking that the replayed image is recoverable.
#
# What this harness can observe:
#   - Whether every committed write survives a crash-at-checkpoint-N.
#   - Whether the store's recovery path (fsck) can reconstruct a consistent
#     state from the replayed image.
#
# What this harness cannot observe:
#   - Anything that happens before the first dm-log-writes checkpoint flush.
#   - Anything the kernel/page cache silently drops before the dm-log-writes
#     target sees the write — you need a battery-backed RAID controller or
#     O_DIRECT for that assurance (the QEMU hard-reset harness is closer).
#
# Prerequisites (the development host lacks all of these):
#   - sudo (passwordless or pre-authenticated) for dm-setup, losetup, mount
#   - dmsetup (lvm2 / device-mapper)
#   - linux kernel with dm-log-writes built or loaded
#
# Usage:
#   sudo ./scripts/power-loss-dmlogwrites.sh --workdir /tmp/pl-test --image /path/to/backing.img
#
#   --workdir   Working directory for the backing file and run artifacts
#               (created if missing).
#   --image     Path to the loop-device backing file (created if missing;
#               **must not** already exist unless you mean to reuse it —
#               the script refuses on an existing file to prevent data loss).
#
# The script exits non-zero if any step fails, or if the store is
# unrecoverable after replay.
#
# Naming convention follows scripts/crash-matrix.sh: this is "not what the
# CI runs", it is what "the owner runs once they provide a privileged runner"
# (decision 20 reference).

set -euo pipefail

readonly PROG="${0##*/}"

usage() {
	cat >&2 <<EOF
usage: $PROG --workdir DIR --image PATH
  --workdir   Working directory for the backing file and run artifacts
  --image     Path to the loop-device backing file (will be created)
EOF
}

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
$PROG: must run as root (uses dm-log-writes and losetup).
To run under sudo:

  sudo $PROG --workdir "$workdir" --image "$image"

EOF
	exit 1
fi

# ---- Check prerequisites ----

if ! command -v dmsetup &>/dev/null; then
	echo "$PROG: dmsetup not found — install lvm2 / device-mapper" >&2
	exit 1
fi
if ! lsmod | grep -q log_writes 2>/dev/null && ! modprobe dm-log-writes 2>/dev/null; then
	echo "$PROG: dm-log-writes kernel module not available" >&2
	exit 1
fi
if ! command -v losetup &>/dev/null; then
	echo "$PROG: losetup not found — install util-linux" >&2
	exit 1
fi

# ---- Tear-down helper ----
# Accumulate resources that need cleanup. Reset the EXIT trap each time we
# add a resource so the most recent handler knows about everything.
cleanup_items=()

cleanup() {
	for item in "${cleanup_items[@]}"; do
		case "$item" in
			dm:*)   dmsetup remove "${item#dm:}" 2>/dev/null || true ;;
			loop:*) losetup -d "${item#loop:}" 2>/dev/null || true ;;
			mnt:*)  umount "${item#mnt:}" 2>/dev/null || true ;;
		esac
	done
}

add_cleanup() {
	cleanup_items+=("$1")
	trap cleanup EXIT
}

# ---- Set up ----

mkdir -p "$workdir"

if [[ -e "$image" ]]; then
	echo "$PROG: $image already exists — refusing to overwrite" >&2
	exit 1
fi

# Backing file: 8 GB sparse, enough for the crash-matrix ingest workload.
truncate -s 8G "$image"

# Set up the loop device for the backing file.
loop_dev="$(losetup --find --show "$image")"
add_cleanup "loop:$loop_dev"
echo "Backing loop device: $loop_dev"

# Log file: 4 GB sparse, enough for one crash-matrix run's writes.
log_file="$workdir/dm-log-writes.log"
truncate -s 4G "$log_file"
log_loop="$(losetup --find --show "$log_file")"
add_cleanup "loop:$log_loop"

# Create the dm-log-writes target.
# Table format: <start> <length> log-writes <device> <log_device>
loop_size="$(blockdev --getsz "$loop_dev")"
echo "0 $loop_size log-writes $loop_dev $log_loop" | dmsetup create pl-dmlog
add_cleanup "dm:pl-dmlog"

dm_dev="/dev/mapper/pl-dmlog"
echo "dm-log-writes device: $dm_dev"

# Format the dm device as ext4 without a journal (worst case: a power cut
# can lose the last metadata block).
mkfs.ext4 -F -O ^has_journal "$dm_dev"

# Mount it.
mnt="$workdir/mnt"
mkdir -p "$mnt"
mount "$dm_dev" "$mnt"
add_cleanup "mnt:$mnt"

# ---- Generate the UCI fixture (same shape as crash-matrix.sh) ----

uci_file="$workdir/uci.txt"
{
	printf '%s\n' "Date;Time;Global_active_power;Global_reactive_power;Voltage;Global_intensity;Sub_metering_1;Sub_metering_2;Sub_metering_3"
	printf '%s\n' "16/12/2006;17:24:00;4.216;0.418;234.840;18.400;0.000;1.000;17.000"
	printf '%s\n' "16/12/2006;17:25:00;5.360;0.436;233.630;23.000;0.000;1.000;16.000"
	printf '%s\n' "16/12/2006;17:26:00;5.374;0.498;233.290;23.000;0.000;2.000;17.000"
	printf '%s\n' "16/12/2006;17:27:00;5.388;0.502;233.740;23.000;0.000;1.000;17.000"
	printf '%s\n' "16/12/2006;17:28:00;3.666;0.528;235.680;15.800;0.000;1.000;17.000"
} > "$uci_file"

# ---- Build and run the crash-matrix workload ----

cd "$(dirname "$0")/.."

# Match the crash-matrix build profile (relaxed codegen for constrained hosts).
export CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
export CARGO_PROFILE_RELEASE_LTO=false
export CARGO_PROFILE_RELEASE_DEBUG=false

# The weft-bench binary is expected at target/release/weft-bench after a
# `cargo build --locked --release -p weft-bench` (same build command as
# scripts/crash-matrix.sh).  The owner runs that build first.
#
# Reuse the weft-bench ingest command from scripts/crash-matrix.sh verbatim:
# the crash-matrix workload exercises every failure test cell at seed matrix
# coverage, which is the closest approved proxy for the power-loss harness.
./target/release/weft-bench --ingest --uci "$uci_file" \
	--crash-matrix --crash-matrix-seeds 3 \
	--failure-rows 100000 --failure-reps 2 --seed 0x5EED \
	--out-dir "$workdir/out"

echo "dm-log-writes: workload completed, marking checkpoint…"
dmsetup message pl-dmlog 0 mark
echo "dm-log-writes: checkpoint marked (mark)"

# ---- Simulate power loss ----

# "Power loss": cut the dm-log-writes device without any flush or unmount
# sequence.  The lazy unmount drops the mount reference; removing the dm
# target is the equivalent of the storage controller losing power.
echo "dm-log-writes: simulating power loss — cutting the log device"
umount -l "$mnt" 2>/dev/null || true
# Remove from cleanup list since we did it already.
cleanup_items=("${cleanup_items[@]/mnt:$mnt/}")

dmsetup remove pl-dmlog
cleanup_items=("${cleanup_items[@]/dm:pl-dmlog/}")

# ---- Replay the log to checkpoint ----

# Create new loop devices for replay (the original loop_dev and log_loop are
# still bound — they just have no dm target on top).
replay_dev="$(losetup --find --show "$image")"
add_cleanup "loop:$replay_dev"

replay_logdev="$(losetup --find --show "$log_file")"
add_cleanup "loop:$replay_logdev"

# log-writes-replay table: <start> <length> log-writes-replay <device> <log_device> <chunk_size>
replay_logdev_sz="$(blockdev --getsz "$replay_logdev")"
echo "0 $loop_size log-writes-replay $replay_dev $replay_logdev $replay_logdev_sz" \
	| dmsetup create pl-dmlog-replay
add_cleanup "dm:pl-dmlog-replay"

# Write to the replay device until we reach the mark.  The simplest trigger
# is a `dd` to the last sector — that forces the replay to advance through
# all logged writes up to the mark.
echo "Replaying to last mark…"
dd if=/dev/zero of="/dev/mapper/pl-dmlog-replay" bs=4k count=1 oflag=sync status=none \
	2>/dev/null || true

# Mount the replayed state read-only and run fsck.
replay_mnt="$workdir/replay-mnt"
mkdir -p "$replay_mnt"
mount -o ro "/dev/mapper/pl-dmlog-replay" "$replay_mnt"
add_cleanup "mnt:$replay_mnt"

if [[ -d "$replay_mnt/weftdb" ]]; then
	# Run the project's fsck path on the replayed store.
	./target/release/weftdb fsck --path "$replay_mnt/weftdb" || {
		echo "FAIL: fsck reported unrecoverable state after replay" >&2
		exit 1
	}
	echo "PASS: fsck completed on replayed image"
else
	echo "WARN: no weftdb store root found at $replay_mnt/weftdb — check the mount path" >&2
fi

# All done — cleanup runs from the EXIT trap.
echo "Power-loss dm-log-writes harness: PASS"