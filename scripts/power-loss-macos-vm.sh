#!/usr/bin/env bash
#
# power-loss-macos-vm.sh — power-loss durability harness for macOS hosts.
#
# The macOS counterpart of scripts/power-loss-qemu-hard-reset.sh (issue #281).
# dm-log-writes and /dev/kvm do not exist on macOS, so this harness cuts power
# the only way a Mac host can: it SIGKILLs the hypervisor process while the
# guest is mid-ingest. Nothing in the guest gets a chance to flush; whatever
# reached the virtual disk is all there is. The same disk is then booted again
# and the verdict runs inside the guest, so the host never has to mount the
# guest's filesystem (macOS cannot mount ext4).
#
# Two hypervisors:
#   --hypervisor tart  (default) a macOS guest on Apple's Virtualization
#                      framework. This is the one that exercises WeftDB's
#                      Apple durability path (F_FULLFSYNC, PRAGMA fullfsync),
#                      which no Linux harness can see. The guest runs the
#                      host's own aarch64-apple-darwin weft-server build.
#   --hypervisor qemu  a Linux aarch64 guest under qemu-system-aarch64 -accel
#                      hvf, disk cache=none. Same check as the Linux QEMU
#                      harness, run from a Mac. The guest image must already
#                      hold a Linux weft-server (--guest-weft).
#
# Each run works on a disposable copy (tart clone / qcow2 overlay); the base
# VM or image is never written.
#
# Pass = exit 0: the store reopens ready and compatible, fsck reports a
# consistent RecoveryReport, quarantine is empty, and stats total_rows never
# exceeds the last "sent" mark in the guest's durable ledger (no rows that were
# never sent). Acknowledged rows lost by the cut are reported, not failed,
# matching the Linux harnesses; losing every acknowledged row fails.
#
# Usage:
#   ./scripts/power-loss-macos-vm.sh --dry-run
#   ./scripts/power-loss-macos-vm.sh --vm macos-base
#   ./scripts/power-loss-macos-vm.sh --hypervisor qemu --image guest.qcow2 \
#       --guest-weft /usr/local/bin/weft-server --ssh-key ~/.ssh/id_ed25519
#
#   --workdir DIR     logs and verdict output (default $PWD/pl-macos-workdir)
#   --vm NAME         tart: base VM to clone (SSH key auth for --ssh-user set up)
#   --image PATH      qemu: base guest qcow2 (aarch64 Linux, sshd, curl, perl)
#   --ssh-key PATH    qemu: private key for the guest (key auth only); tart
#                     needs none (it uses tart exec and the guest agent)
#   --ssh-user USER   guest user (default admin for tart, root for qemu)
#   --guest-weft PATH weft-server inside the guest (qemu: required; tart:
#                     default is the host's target/release/weft-server, copied in)
#   --kill-after SECS cut power this many seconds into ingest (default 30)
#   --runs N          repeat the cut N times on fresh clones (default 3)
#   --dry-run         print the plan and exit
#
# No root needed. Requires: tart or qemu-system-aarch64, ssh, scp, jq, cargo.
set -euo pipefail

readonly PROG="${0##*/}"
repo_root="$(cd "$(dirname "$0")/.." && pwd)"

hypervisor="tart"; workdir="$PWD/pl-macos-workdir"; vm=""; image=""
ssh_key=""; ssh_user=""; guest_weft=""; kill_after=30; runs=3; dry_run=false
while [[ $# -gt 0 ]]; do
	case "$1" in
		--hypervisor) hypervisor="$2"; shift 2 ;;
		--workdir) workdir="$2"; shift 2 ;;
		--vm) vm="$2"; shift 2 ;;
		--image) image="$2"; shift 2 ;;
		--ssh-key) ssh_key="$2"; shift 2 ;;
		--ssh-user) ssh_user="$2"; shift 2 ;;
		--guest-weft) guest_weft="$2"; shift 2 ;;
		--kill-after) kill_after="$2"; shift 2 ;;
		--runs) runs="$2"; shift 2 ;;
		--dry-run) dry_run=true; shift ;;
		-h|--help) sed -n '2,/^set -euo/p' "$0" | sed 's/^# \{0,1\}//;$d'; exit 0 ;;
		*) echo "$PROG: unknown option $1" >&2; exit 2 ;;
	esac
done
case "$hypervisor" in
	tart) ssh_user="${ssh_user:-admin}" ;;
	qemu) ssh_user="${ssh_user:-root}" ;;
	*) echo "$PROG: --hypervisor must be tart or qemu" >&2; exit 2 ;;
esac
readonly QEMU_SSH_PORT=2223
guest_dir="~/weft-pl-bin"           # scripts + binary; not /tmp, which macOS clears at boot
guest_store_parent='~/weft-pl-store'

if $dry_run; then
	cat <<EOF
Dry-run: $PROG
  host:        $(uname -s) $(uname -m)
  hypervisor:  $hypervisor
  base:        ${vm:-${image:-<required: --vm for tart, --image for qemu>}}
  guest access: $( [[ $hypervisor == tart ]] && echo "tart exec (guest agent)" || echo "ssh $ssh_user, key ${ssh_key:-<required>}")
  workdir:     $workdir
  runs:        $runs, power cut ${kill_after}s into ingest

Per run:
  1. disposable copy: $( [[ $hypervisor == tart ]] && echo "tart clone <base> weft-pl-<run>" || echo "qemu-img create -f qcow2 -F qcow2 -b <image> <workdir>/run-N.qcow2")
  2. boot it, wait for SSH; $( [[ $hypervisor == tart ]] && echo "scp host target/release/weft-server + scripts/power-loss-guest.sh into $guest_dir" || echo "scp scripts/power-loss-guest.sh into $guest_dir")
  3. guest: power-loss-guest.sh ingest <weft-server> ~/weft-pl-store/weftdb  (durable sent/acked ledger)
  4. after ${kill_after}s with acked > 0: kill -9 the hypervisor process  <- the power cut
  5. boot the same disk again, guest: power-loss-guest.sh verdict ...
  6. judge: ready && !incompatible, fsck consistent, quarantine empty,
     stats.total_rows <= ledger sent, not (acked > 0 && total_rows == 0)
  7. delete the disposable copy
Exit 0 only if every run passes.
EOF
	exit 0
fi

if [[ $hypervisor == qemu ]]; then
	[[ -n "$ssh_key" && -f "$ssh_key" ]] || { echo "$PROG: --ssh-key is required for qemu (key auth only)" >&2; exit 2; }
fi
for c in ssh scp jq; do command -v "$c" >/dev/null || { echo "$PROG: $c not found" >&2; exit 1; }; done
if [[ $hypervisor == tart ]]; then
	command -v tart >/dev/null || { echo "$PROG: tart not found (brew install cirruslabs/cli/tart)" >&2; exit 1; }
	[[ -n "$vm" ]] || { echo "$PROG: --vm is required for tart" >&2; exit 2; }
	tart list --quiet 2>/dev/null | grep -qx "$vm" || { echo "$PROG: tart VM $vm not found" >&2; exit 1; }
	if [[ -z "$guest_weft" ]]; then
		echo "Building weft-server (release) for the macOS guest…"
		(cd "$repo_root" && rustup run stable cargo build --locked --release -p weft-server)
		host_weft="$repo_root/target/release/weft-server"
		guest_weft="$guest_dir/weft-server"
	fi
else
	command -v qemu-system-aarch64 >/dev/null || { echo "$PROG: qemu-system-aarch64 not found (brew install qemu)" >&2; exit 1; }
	[[ -f "$image" ]] || { echo "$PROG: --image $image not found" >&2; exit 1; }
	[[ -n "$guest_weft" ]] || { echo "$PROG: --guest-weft is required for qemu (Linux weft-server in the image)" >&2; exit 2; }
	efi="$(brew --prefix qemu 2>/dev/null)/share/qemu/edk2-aarch64-code.fd"
	[[ -f "$efi" ]] || { echo "$PROG: UEFI firmware $efi not found" >&2; exit 1; }
fi
mkdir -p "$workdir"

# tart talks to the guest through `tart exec` (the Tart Guest Agent over a
# socket): no SSH, no key, and no host network path to the VM subnet, which
# macOS Local Network privacy can block. QEMU uses SSH on a forwarded port.
ssh_opts=(-i "${ssh_key:-/dev/null}" -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=3 -o LogLevel=ERROR -o BatchMode=yes)
hv_pid=""; clone=""

g_ssh() { # run one shell command line in the guest
	if [[ $hypervisor == tart ]]; then tart exec "$clone" /bin/bash -c "$*"
	else ssh "${ssh_opts[@]}" -p "$QEMU_SSH_PORT" "$ssh_user@127.0.0.1" "$@"; fi
}
g_put() { # $1 = host file, $2 = guest path
	if [[ $hypervisor == tart ]]; then tart exec -i "$clone" /bin/bash -c "cat > $2 && chmod +x $2" <"$1"
	else scp "${ssh_opts[@]}" -P "$QEMU_SSH_PORT" "$1" "$ssh_user@127.0.0.1:$2" >/dev/null; fi
}

boot() { # $1 = run dir, $2 = boot label
	if [[ $hypervisor == tart ]]; then
		tart run --no-graphics "$clone" >"$1/tart-$2.log" 2>&1 &
		hv_pid=$!
	else
		qemu-system-aarch64 -M virt -accel hvf -cpu host -smp 2 -m 4G \
			-drive if=pflash,format=raw,readonly=on,file="$efi" \
			-drive file="$clone",if=virtio,format=qcow2,cache=none \
			-netdev user,id=n0,hostfwd=tcp::${QEMU_SSH_PORT}-:22 -device virtio-net-pci,netdev=n0 \
			-display none -serial file:"$1/serial-$2.log" &
		hv_pid=$!
	fi
	for _ in $(seq 1 180); do g_ssh true 2>/dev/null && return 0; sleep 1; done
	echo "FAIL: guest not reachable ($2 boot)" >&2; return 1
}

power_cut() { kill -9 "$hv_pid" 2>/dev/null || true; wait "$hv_pid" 2>/dev/null || true; hv_pid=""; }

cleanup() {
	[[ -n "$hv_pid" ]] && power_cut
	if [[ -n "$clone" ]]; then
		if [[ $hypervisor == tart ]]; then tart delete "$clone" 2>/dev/null || true; else rm -f "$clone"; fi
	fi
}
trap cleanup EXIT

overall=0
for run in $(seq 1 "$runs"); do
	rdir="$workdir/run-$run"; mkdir -p "$rdir"
	echo "=== run $run/$runs ==="
	if [[ $hypervisor == tart ]]; then
		clone="weft-pl-$$-$run"; tart clone "$vm" "$clone"
	else
		clone="$workdir/run-$run.qcow2"; qemu-img create -q -f qcow2 -F qcow2 -b "$(cd "$(dirname "$image")" && pwd)/$(basename "$image")" "$clone"
	fi
	boot "$rdir" first
	g_ssh "rm -rf $guest_dir $guest_store_parent && mkdir -p $guest_dir"
	g_put "$repo_root/scripts/power-loss-guest.sh" "$guest_dir/power-loss-guest.sh"
	if [[ -n "${host_weft:-}" ]]; then g_put "$host_weft" "$guest_dir/weft-server"; fi
	store="$guest_store_parent/weftdb"
	# The ingest session stays attached from the host; the power cut ends it.
	g_ssh "bash $guest_dir/power-loss-guest.sh ingest $guest_weft $store >$guest_dir/ingest.log 2>&1" >/dev/null 2>&1 &
	sleep "$kill_after"
	acked_live="$(g_ssh "awk '\$1==\"acked\"{v=\$2} END{print v+0}' $guest_store_parent/power-loss-ledger.txt" 2>/dev/null || echo 0)"
	echo "  acked before the cut: $acked_live rows"
	echo "  power cut: kill -9 hypervisor pid $hv_pid"
	power_cut
	if [[ "$acked_live" -eq 0 ]]; then
		echo "  FAIL: ingest acknowledged nothing in ${kill_after}s (see guest ingest.log); the cut proved nothing" >&2
		overall=1; cleanup; clone=""; continue
	fi
	boot "$rdir" second
	g_ssh "bash $guest_dir/power-loss-guest.sh verdict $guest_weft $store" >"$rdir/verdict.json" \
		|| { echo '{"error":"verdict_ssh_failed"}' >"$rdir/verdict.json"; }
	g_ssh "cat $guest_store_parent/weft-server-verdict.log" >"$rdir/guest-weft-server-verdict.log" 2>/dev/null || true
	power_cut
	reasons="$(jq -r '
		if .error then .error else
		[ (if .ready.ready != true then "ready_not_ready" else empty end),
		  (if .ready.incompatible_store != false then "incompatible_store" else empty end),
		  (if .fsck == null then "fsck_failed" elif .fsck.incompatible_store == true then "fsck_incompatible_store" else empty end),
		  (if .quarantine == null then "quarantine_list_failed" elif (.quarantine|length) > 0 then "quarantine_not_empty" else empty end),
		  (if .stats == null then "stats_failed" else empty end),
		  (if (.stats.total_rows // 0) > .ledger_sent then "invented_rows (stats=\(.stats.total_rows) > sent=\(.ledger_sent))" else empty end),
		  (if .ledger_acked > 0 and (.stats.total_rows // 0) == 0 then "all_acked_rows_lost (acked=\(.ledger_acked))" else empty end)
		] | join("; ") end' "$rdir/verdict.json")"
	jq -r '"  rows=\(.stats.total_rows // "?")  sent=\(.ledger_sent // "?")  acked=\(.ledger_acked // "?")  fsck checked=\(.fsck.checked // "?") quarantined=\(.fsck.quarantined // "?")"' "$rdir/verdict.json" 2>/dev/null || true
	lost="$(jq -r 'if (.stats.total_rows // 0) < .ledger_acked then .ledger_acked - .stats.total_rows else 0 end' "$rdir/verdict.json" 2>/dev/null || echo 0)"
	[[ "$lost" != 0 ]] && echo "  NOTE: $lost acknowledged row(s) did not survive the cut"
	if [[ -n "$reasons" ]]; then echo "  run $run FAIL: $reasons"; overall=1; else echo "  run $run PASS"; fi
	cleanup; clone=""
done

echo "========================================"
if [[ $overall -ne 0 ]]; then echo "FAIL: power-loss macOS VM harness ($hypervisor), see $workdir" >&2; exit 1; fi
echo "PASS: power-loss macOS VM harness ($hypervisor), $runs run(s), verdicts in $workdir"
