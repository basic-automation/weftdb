#!/usr/bin/env bash
#
# power-loss-guest.sh — the in-guest half of scripts/power-loss-macos-vm.sh.
# Copied into the VM and run there over SSH. Works in a macOS guest and in a
# Linux guest.
#
#   power-loss-guest.sh ingest  WEFT_BIN STORE_DIR
#       Starts weft-server on STORE_DIR, declares the aspect, and ingests
#       100-row batches forever (the host cuts power mid-ingest). Before each
#       POST it durably appends "sent N" to STORE_DIR/../power-loss-ledger.txt,
#       after each 2xx it appends "acked N". Rows beyond the last "sent" can
#       never legitimately exist after the cut.
#   power-loss-guest.sh verdict WEFT_BIN STORE_DIR
#       After the reboot: opens the store, prints one JSON object with the
#       /ready, fsck, quarantine and stats answers plus the ledger high marks.
#
# The ledger is synced with fsync and, on Apple targets, F_FULLFSYNC (plain
# fsync on macOS does not flush the drive cache, so a ledger synced with it
# could lose a "sent" line the store survived and report a false invented-row
# failure).
set -euo pipefail

mode="$1"; weft_bin="$2"; store="$3"
ledger="$(dirname "$store")/power-loss-ledger.txt"
addr="127.0.0.1:8080"
aspect="pwrloss"

ledger_append() {
	perl -e '
		use IO::Handle; use Fcntl;
		open(my $fh, ">>", $ARGV[0]) or die "ledger: $!";
		print $fh "$ARGV[1]\n"; $fh->flush; $fh->sync or die "fsync: $!";
		if ($^O eq "darwin") { fcntl($fh, 51, 0) or die "F_FULLFSYNC: $!"; }  # 51 = F_FULLFSYNC
		close $fh;' "$ledger" "$1"
}

start_server() {
	mkdir -p "$store"
	# WEFT_DATA_DIR too: its default (~/.weftdb/data) would leave the control
	# plane outside the directory under test.
	mkdir -p "$(dirname "$store")/data"
	WEFT_SEGMENT_STORE_ROOT="$store" WEFT_DATA_DIR="$(dirname "$store")/data" \
		WEFT_SERVER_ADDR="$addr" WEFT_AUTH=disabled \
		"$weft_bin" >"$(dirname "$store")/weft-server-$1.log" 2>&1 &
	for _ in $(seq 1 60); do
		curl -sf "http://$addr/ready" >/dev/null 2>&1 && return 0
		sleep 1
	done
	echo "weft-server did not become ready" >&2
	return 1
}

case "$mode" in
ingest)
	[ ! -e "$ledger" ] || { echo "ledger already exists: refusing to reuse a store" >&2; exit 1; }
	start_server ingest
	curl -sf -X POST "http://$addr/api/v1/storage/aspects" -H 'Content-Type: application/json' \
		-d "{\"name\":\"$aspect\",\"physical_type\":\"f64\",\"timestamp_unit\":\"millis\"}" >/dev/null
	ledger_append "declared"
	ts=0; acked=0; batch=0
	while :; do
		points=""; sep=""
		for _ in $(seq 1 100); do points+="${sep}{\"timestamp\":${ts},\"value\":\"1.0\"}"; sep=","; ts=$((ts + 1)); done
		ledger_append "sent $((acked + 100))"
		if curl -sf -X POST "http://$addr/api/v1/storage/$aspect/points" -H 'Content-Type: application/json' \
			-d "{\"points\":[${points}]}" >/dev/null; then
			acked=$((acked + 100))
			ledger_append "acked $acked"
		else
			ts=$((ts - 100))  # not acknowledged: retry the same timestamps
		fi
		batch=$((batch + 1))
		if (( batch % 20 == 0 )); then
			curl -sf -X POST "http://$addr/api/v1/storage/$aspect/compact" >/dev/null || true
		fi
	done
	;;
verdict)
	[ -d "$store" ] || { echo '{"error":"store_missing"}'; exit 0; }
	start_server verdict || { echo '{"error":"server_not_ready"}'; exit 0; }
	ready="$(curl -sf "http://$addr/ready" || echo null)"
	fsck="$(curl -sf -X POST "http://$addr/api/v1/storage/fsck" || echo null)"
	quarantine="$(curl -sf "http://$addr/api/v1/storage/quarantine" || echo null)"
	stats="$(curl -sf "http://$addr/api/v1/storage/$aspect/stats" || echo null)"
	sent="$(awk '$1=="sent"{v=$2} END{print v+0}' "$ledger" 2>/dev/null || echo 0)"
	acked="$(awk '$1=="acked"{v=$2} END{print v+0}' "$ledger" 2>/dev/null || echo 0)"
	printf '{"ready":%s,"fsck":%s,"quarantine":%s,"stats":%s,"ledger_sent":%s,"ledger_acked":%s}\n' \
		"$ready" "$fsck" "$quarantine" "$stats" "$sent" "$acked"
	;;
*) echo "usage: $0 ingest|verdict WEFT_BIN STORE_DIR" >&2; exit 2 ;;
esac
