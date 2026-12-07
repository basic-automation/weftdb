#!/usr/bin/env bash
# The SOA-17 calibration (1.0-plan.md section 6 step 4): grow a store on the
# reference volume, run the D-S21 crash matrix against it, run the ~10 h soak,
# and judge the whole run against the frozen acceptance profiles in
# bench/profiles/soa-17-acceptance.json. That file is the frozen profile; this
# script reads its run parameters from it, and any command-line override is
# recorded in the run verdict as an override, never silently applied.
#
# Phases, in order (a phase that fails stops the run with a non-zero exit):
#   0. Preconditions: HEAD descends from the v1.0.0-beta.1 tag, the reference
#      root exists with room, the host is quiesced (1-minute load average
#      below 1.0, performance CPU governor). TMPDIR is pointed under the run
#      directory so the growth store and the failure-test stores land on the
#      reference volume, not on /tmp.
#   1. Growth: `weft-bench --ingest --ingest-growth 1M,10M,100M,1B` on the
#      deterministic UCI household-power corpus tiled end to end, pinned seed,
#      65,536-row batches (frozen profile; see bench/profiles/soa-17-acceptance.json).
#      One BenchReport per checkpoint plus its schema-v24 run manifest; each
#      checkpoint must pass (store accounts for every row, first and last
#      65,536 rows read back exactly) and each manifest must verify.
#   2. Crash: scripts/crash-matrix.sh (D-S21, SOA-9 cells) on the same
#      corpus and seed; every cell must be green. The fault-injection suites
#      run unless --skip-fault-injection is passed (a machinery check only).
#   3. Soak: `weft-bench soak-run` for the frozen duration; the verdict is
#      read off the SoakReport's R1-R8 rules, not its overall outcome (see
#      the profiles file: coverage is Insufficient by construction because
#      the stock soak-run runs no oracle, derived-read, or backup lane).
#      The soak ticks are paced to the clock (SOA-17B) and the phase also
#      gates on the report's recorded elapsed wall-clock reaching the
#      planned duration within one tick interval.
#   4. Drift: with --baseline, `weft-bench soak-compare` judges metric drift
#      against the previous calibration's soak report at the frozen
#      tolerances. Without a baseline this run becomes the baseline and the
#      drift check is recorded as not-yet-applicable, not passed.
#   5. Verdict + staging: verdict.json/verdict.md are written into the run
#      directory and the artifacts are staged flat through EVI-4's
#      scripts/bench/stage-artifacts.sh as the `bench-report` artifact
#      (90-day retention), then tarred for upload. Run artifacts are never
#      committed.
#
# What this script is not: the power-loss matrix. A kill soak cannot see a
# missing fsync, so the privileged power-loss validation (plan decision 20,
# issue #281) stays the owner task, exactly as scripts/crash-matrix.sh
# already states.
#
# Usage:
#   bash scripts/crash-soak.sh [--root DIR] [--stage DIR] [--profile FILE]
#       [--uci FILE] [--seed 0xSEED] [--checkpoints 1M,10M,100M,1B]
#       [--ingest-batch N] [--duration-secs N] [--ticks N] [--window-ticks N]
#       [--crash-rows N] [--crash-reps N] [--crash-seeds N]
#       [--baseline SOAK-REPORT.json] [--skip-fault-injection]
#       [--skip-quiesce-check] [--dry-run]
# Defaults come from bench/profiles/soa-17-acceptance.json. --dry-run prints
# the resolved plan and exits 0 without running anything. --skip-quiesce-check
# lets the run proceed on a busy host, but the verdict then records the run
# as a machinery check only: it is not publishable calibration evidence.
# Exit non-zero if any phase fails, or if a verdict condition fails.
set -euo pipefail

cd "$(dirname "$0")/.."

# Host platform. Linux and macOS are both reference platforms; each has its
# own frozen profile (same thresholds, its own reference volume) and its own
# quiesce gate. See bench/profiles/soa-17-acceptance-darwin.json.
host_os="$(uname -s)"
case "$host_os" in
	Linux) profile="bench/profiles/soa-17-acceptance.json" ;;
	Darwin) profile="bench/profiles/soa-17-acceptance-darwin.json" ;;
	*) echo "crash-soak: unsupported host OS $host_os (Linux and Darwin only)" >&2; exit 2 ;;
esac

# macOS: keep the machine awake for the whole run (idle, display, disk and
# system sleep; -s holds only on AC power, which the quiesce gate requires).
# Re-exec under caffeinate once so every phase, including the ~10 h soak, is
# covered and the assertion drops when the script exits.
if [ "$host_os" = "Darwin" ] && [ -z "${WEFT_CAFFEINATED:-}" ]; then
	case " $* " in *" --dry-run "*) : ;; *)
		export WEFT_CAFFEINATED=1
		exec caffeinate -dimsu bash "$0" "$@"
	;; esac
fi
root=""
stage=""
uci=""
seed=""
checkpoints=""
ingest_batch=""
duration_secs=""
ticks=""
window_ticks=""
crash_rows=""
crash_reps=""
crash_seeds=""
baseline=""
skip_fault=0
skip_quiesce=0
dry_run=0

while [ $# -gt 0 ]; do
	case "$1" in
		--profile) [ $# -ge 2 ] || { echo "crash-soak: --profile needs a file" >&2; exit 2; }; profile="$2"; shift 2 ;;
		--root) [ $# -ge 2 ] || { echo "crash-soak: --root needs a directory" >&2; exit 2; }; root="$2"; shift 2 ;;
		--stage) [ $# -ge 2 ] || { echo "crash-soak: --stage needs a directory" >&2; exit 2; }; stage="$2"; shift 2 ;;
		--uci) [ $# -ge 2 ] || { echo "crash-soak: --uci needs a file" >&2; exit 2; }; uci="$2"; shift 2 ;;
		--seed) [ $# -ge 2 ] || { echo "crash-soak: --seed needs a value" >&2; exit 2; }; seed="$2"; shift 2 ;;
		--checkpoints) [ $# -ge 2 ] || { echo "crash-soak: --checkpoints needs a list" >&2; exit 2; }; checkpoints="$2"; shift 2 ;;
		--ingest-batch) [ $# -ge 2 ] || { echo "crash-soak: --ingest-batch needs a number" >&2; exit 2; }; ingest_batch="$2"; shift 2 ;;
		--duration-secs) [ $# -ge 2 ] || { echo "crash-soak: --duration-secs needs a number" >&2; exit 2; }; duration_secs="$2"; shift 2 ;;
		--ticks) [ $# -ge 2 ] || { echo "crash-soak: --ticks needs a number" >&2; exit 2; }; ticks="$2"; shift 2 ;;
		--window-ticks) [ $# -ge 2 ] || { echo "crash-soak: --window-ticks needs a number" >&2; exit 2; }; window_ticks="$2"; shift 2 ;;
		--crash-rows) [ $# -ge 2 ] || { echo "crash-soak: --crash-rows needs a number" >&2; exit 2; }; crash_rows="$2"; shift 2 ;;
		--crash-reps) [ $# -ge 2 ] || { echo "crash-soak: --crash-reps needs a number" >&2; exit 2; }; crash_reps="$2"; shift 2 ;;
		--crash-seeds) [ $# -ge 2 ] || { echo "crash-soak: --crash-seeds needs a number" >&2; exit 2; }; crash_seeds="$2"; shift 2 ;;
		--baseline) [ $# -ge 2 ] || { echo "crash-soak: --baseline needs a soak report" >&2; exit 2; }; baseline="$2"; shift 2 ;;
		--skip-fault-injection) skip_fault=1; shift ;;
		--skip-quiesce-check) skip_quiesce=1; shift ;;
		--dry-run) dry_run=1; shift ;;
		*) echo "crash-soak: unknown option $1" >&2; exit 2 ;;
	esac
done

[ -f "$profile" ] || { echo "crash-soak: frozen profile not found: $profile" >&2; exit 2; }
command -v python3 >/dev/null || { echo "crash-soak: python3 is required (profile reads and verdict checks)" >&2; exit 2; }

# Read one value out of the frozen profile by dotted key (e.g. store.root).
profile_get() {
	python3 -c 'import json,sys; d=json.load(open(sys.argv[1]))
for k in sys.argv[2].split("."):
	d=d[k]
print(d if isinstance(d,str) else json.dumps(d))' "$profile" "$1"
}

# Resolve every run parameter from the frozen profile, then apply CLI
# overrides. An override is not an error, but it is recorded in the verdict.
profile_seed="$(profile_get seed)"
profile_checkpoints="$(profile_get store.growth_checkpoints_rows | tr -d '[] ')"
profile_ingest_batch="$(profile_get store.ingest_batch_rows)"
profile_duration="$(profile_get soak.duration_secs)"
profile_ticks="$(profile_get soak.ticks)"
profile_window_ticks="$(profile_get soak.window_ticks)"
profile_crash_rows="$(profile_get crash.rows)"
profile_crash_reps="$(profile_get crash.reps)"
profile_crash_seeds="$(profile_get crash.seeds)"
profile_root="$(profile_get store.root)"
profile_run_dir="$(profile_get store.run_dir_name)"
profile_tag="$(profile_get beta_tag)"
profile_min_free_gb="$(profile_get store.min_free_gb)"

overrides=()
note_override() { # $1 = name, $2 = frozen value, $3 = effective value
	if [ "$2" != "$3" ]; then
		overrides+=("$1: frozen $2, run used $3")
	fi
}

[ -n "$seed" ] || seed="$profile_seed"
[ -n "$checkpoints" ] || checkpoints="$profile_checkpoints"
[ -n "$ingest_batch" ] || ingest_batch="$profile_ingest_batch"
[ -n "$duration_secs" ] || duration_secs="$profile_duration"
[ -n "$ticks" ] || ticks="$profile_ticks"
[ -n "$window_ticks" ] || window_ticks="$profile_window_ticks"
[ -n "$crash_rows" ] || crash_rows="$profile_crash_rows"
[ -n "$crash_reps" ] || crash_reps="$profile_crash_reps"
[ -n "$crash_seeds" ] || crash_seeds="$profile_crash_seeds"
[ -n "$root" ] || root="$profile_root"
[ -n "$stage" ] || stage="$root/$profile_run_dir"
note_override "seed" "$profile_seed" "$seed"
note_override "checkpoints" "$profile_checkpoints" "$checkpoints"
note_override "ingest_batch_rows" "$profile_ingest_batch" "$ingest_batch"
note_override "duration_secs" "$profile_duration" "$duration_secs"
note_override "ticks" "$profile_ticks" "$ticks"
note_override "window_ticks" "$profile_window_ticks" "$window_ticks"
note_override "crash_rows" "$profile_crash_rows" "$crash_rows"
note_override "crash_reps" "$profile_crash_reps" "$crash_reps"
note_override "crash_seeds" "$profile_crash_seeds" "$crash_seeds"
note_override "root" "$profile_root" "$root"
if [ "$skip_fault" -eq 1 ]; then
	overrides+=("fault-injection suites skipped (--skip-fault-injection): crash phase covers the SIGKILL cells only")
fi
if [ "$skip_quiesce" -eq 1 ]; then
	overrides+=("quiesce gate skipped (--skip-quiesce-check): run is a machinery check, not publishable calibration")
fi

# Validate the resolved parameters before anything runs.
case "$seed" in 0x[0-9a-fA-F][0-9a-fA-F]*|[0-9][0-9]*) : ;; *) echo "crash-soak: bad seed $seed" >&2; exit 2 ;; esac
case "$checkpoints" in *[!0-9,]*) echo "crash-soak: bad checkpoints $checkpoints" >&2; exit 2 ;; esac
for n in "$duration_secs" "$ticks" "$window_ticks" "$crash_rows" "$crash_reps" "$crash_seeds" "$ingest_batch"; do
	case "$n" in *[!0-9]*|'') echo "crash-soak: expected a number, got '$n'" >&2; exit 2 ;; esac
done
python3 -c 'import sys; c=[int(x) for x in sys.argv[1].split(",")]
sys.exit(0 if len(c) >= 2 and all(b > a for a, b in zip(c, c[1:])) else 1)' "$checkpoints" \
	|| { echo "crash-soak: checkpoints must be at least 2 and strictly rising: $checkpoints" >&2; exit 2; }

if [ "$dry_run" -eq 1 ]; then
	cat <<EOF
crash-soak: dry run (nothing will execute)
  host        : $host_os$( [ "$host_os" = Darwin ] && echo " (run is wrapped in caffeinate -dimsu)")
  profile     : $profile
  beta tag    : $profile_tag
  root        : $root
  stage       : $stage
  seed        : $seed
  checkpoints : $checkpoints
  ingest-batch: ${ingest_batch} rows
  soak        : ${duration_secs}s, ${ticks} ticks, ${window_ticks} ticks/window
  crash       : ${crash_rows} rows, ${crash_reps} reps, ${crash_seeds} seeds
  baseline    : ${baseline:-none (this run becomes the baseline)}
  uci         : ${uci:-generated fixture}
  overrides   : ${overrides[*]:-none}
EOF
	exit 0
fi

# --- Phase 0: preconditions -----------------------------------------------
echo "crash-soak: phase 0: preconditions"
git rev-parse --git-dir >/dev/null 2>&1 || { echo "crash-soak: not a git checkout, cannot verify the beta tag" >&2; exit 1; }
git merge-base --is-ancestor "$profile_tag" HEAD \
	|| { echo "crash-soak: HEAD does not descend from $profile_tag (run on the beta-tagged store)" >&2; exit 1; }
git_sha="$(git rev-parse HEAD)"
echo "crash-soak: beta tag $profile_tag is an ancestor of $git_sha"
[ -d "$root" ] || { echo "crash-soak: reference root not found: $root (reference volume for $host_os, see $profile)" >&2; exit 1; }
free_gb="$(python3 -c 'import shutil,sys; print(shutil.disk_usage(sys.argv[1]).free // 2**30)' "$root")"
[ "${free_gb:-0}" -ge "$profile_min_free_gb" ] \
	|| { echo "crash-soak: only ${free_gb:-?} GB free under $root, need $profile_min_free_gb GB" >&2; exit 1; }
echo "crash-soak: ${free_gb} GB free under $root"
mkdir -p "$stage" "$stage/tmp" "$stage/growth" "$stage/crash" "$stage/soak"
export TMPDIR="$stage/tmp"
echo "crash-soak: TMPDIR=$TMPDIR (growth and failure-test stores land on the reference volume)"

quiesce_status="passed"
# os.getloadavg reads /proc/loadavg on Linux and sysctl vm.loadavg on macOS.
if load1="$(python3 -c 'import os; print(f"{os.getloadavg()[0]:.2f}")' 2>/dev/null)"; then
	if python3 -c 'import sys; sys.exit(0 if float(sys.argv[1]) < 1.0 else 1)' "$load1"; then
		echo "crash-soak: 1-minute load average $load1 (< 1.0)"
	else
		quiesce_status="FAILED: 1-minute load average $load1 (need < 1.0)"
	fi
else
	quiesce_status="unavailable: load average unreadable"
fi
# No other cargo/rustc/weft processes (the profile's host requirement).
busy="$(pgrep -lx 'cargo|rustc|weft-bench|weft-server' 2>/dev/null | grep -v "^$$ " || true)"
if [ -n "$busy" ]; then
	quiesce_status="FAILED: other build/weft processes running: $(echo "$busy" | tr '\n' ' ')"
fi
governor="unavailable"
if [ "$host_os" = "Darwin" ]; then
	# macOS has no CPU governor. Its equivalent of "performance": on AC power,
	# Low Power Mode off, and sleep held off by caffeinate (re-exec above).
	lpm="$(pmset -g | awk '/lowpowermode/ {print $2}')"
	power_src="$(pmset -g batt | head -1 | sed -n "s/.*'\(.*\)'.*/\1/p")"
	governor="darwin: power=${power_src:-unknown} lowpowermode=${lpm:-unknown} caffeinate=${WEFT_CAFFEINATED:-no}"
	if [ "${lpm:-1}" != "0" ]; then
		quiesce_status="FAILED: Low Power Mode is on (sudo pmset -a lowpowermode 0)"
	elif [ "$power_src" != "AC Power" ]; then
		quiesce_status="FAILED: running on ${power_src:-unknown power} (need AC Power)"
	else
		echo "crash-soak: $governor"
	fi
elif [ -r /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor ]; then
	governor="$(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor)"
	if [ "$governor" != "performance" ]; then
		quiesce_status="FAILED: CPU governor is $governor (need performance)"
	else
		echo "crash-soak: CPU governor performance"
	fi
else
	echo "crash-soak: CPU governor unreadable, skipping that check"
fi
if [ "$quiesce_status" != "passed" ]; then
	if [ "$skip_quiesce" -eq 1 ]; then
		echo "crash-soak: WARNING: quiesce gate $quiesce_status, continuing as a machinery check (--skip-quiesce-check)"
	else
		echo "crash-soak: quiesce gate $quiesce_status" >&2
		echo "crash-soak: quiesce the host (no other cargo/rustc/weft processes, loadavg < 1, performance governor) or pass --skip-quiesce-check for a machinery check only" >&2
		exit 1
	fi
fi

# --- Build ---------------------------------------------------------------
export PATH="$HOME/.cargo/bin:$PATH"
if [ -n "${RUSTUP_TOOLCHAIN:-}" ]; then
	cargo_cmd="cargo"
else
	cargo_cmd="rustup run stable cargo"
fi
# Same memory-hungry-knob relaxation as scripts/crash-matrix.sh: the crash
# behaviour under test does not depend on codegen, and the tight release
# profile SIGTERMs the build on memory-constrained hosts.
export CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
export CARGO_PROFILE_RELEASE_LTO=false
export CARGO_PROFILE_RELEASE_DEBUG=false
echo "crash-soak: building weft-bench (release)"
# shellcheck disable=SC2086
$cargo_cmd build --locked --release -p weft-bench -j 2

# --- Corpus ---------------------------------------------------------------
if [ -z "$uci" ]; then
	uci="$stage/uci.txt"
	{
		printf '%s\n' "Date;Time;Global_active_power;Global_reactive_power;Voltage;Global_intensity;Sub_metering_1;Sub_metering_2;Sub_metering_3"
		printf '%s\n' "16/12/2006;17:24:00;4.216;0.418;234.840;18.400;0.000;1.000;17.000"
		printf '%s\n' "16/12/2006;17:25:00;5.360;0.436;233.630;23.000;0.000;1.000;16.000"
		printf '%s\n' "16/12/2006;17:26:00;5.374;0.498;233.290;23.000;0.000;2.000;17.000"
		printf '%s\n' "16/12/2006;17:27:00;5.388;0.502;233.740;23.000;0.000;1.000;17.000"
		printf '%s\n' "16/12/2006;17:28:00;3.666;0.528;235.680;15.800;0.000;1.000;17.000"
	} > "$uci"
	echo "crash-soak: generated deterministic UCI fixture at $uci (same five-row household-power shape scripts/crash-matrix.sh uses)"
else
	[ -f "$uci" ] || { echo "crash-soak: --uci file not found: $uci" >&2; exit 2; }
fi
if command -v sha256sum >/dev/null; then
	corpus_sha="$(sha256sum "$uci" | cut -d' ' -f1)"
else
	corpus_sha="$(shasum -a 256 "$uci" | cut -d' ' -f1)"
fi

# --- Phase 1: growth ------------------------------------------------------
echo "crash-soak: phase 1: growth to $checkpoints rows (seed $seed)"
growth_dir="$stage/growth"
if ! ./target/release/weft-bench --ingest --uci "$uci" \
		--ingest-growth "$checkpoints" --seed "$seed" \
		--ingest-batch "$ingest_batch" --out-dir "$growth_dir"; then
	echo "crash-soak: phase 1 FAILED: growth run exited non-zero" >&2
	exit 1
fi
# Every checkpoint needs its report plus a verifying manifest, and the
# report's correctness must pass (output_count_ok and values_finite, the
# same gate `finish` uses) at exactly its checkpoint row count.
if ! python3 - "$growth_dir" "$checkpoints" <<'PY' > "$growth_dir/growth-summary.json"
import glob, json, os, sys
growth_dir, checkpoints = sys.argv[1], [int(x) for x in sys.argv[2].split(",")]
reports = sorted(p for p in glob.glob(os.path.join(growth_dir, "*__weftdb.json")) if not p.endswith(".manifest.json"))
found = {}
for path in reports:
    doc = json.load(open(path))
    result = doc["results"][0]
    rows = result["growth"]["rows_total"]
    passed = bool(result["correctness"]["output_count_ok"] and result["correctness"]["values_finite"])
    found[rows] = {"report": os.path.basename(path), "passed": passed,
                   "rows_verified": result["growth"]["rows_verified"],
                   "segments": result["growth"]["segments"],
                   "bytes_per_point": result["growth"]["bytes_per_point"]}
missing = [c for c in checkpoints if c not in found]
failed = [c for c in checkpoints if c in found and not found[c]["passed"]]
if missing or failed:
    print(json.dumps({"ok": False, "missing": missing, "failed": failed, "found": found}, indent=2))
    sys.exit(1)
print(json.dumps({"ok": True, "checkpoints": found}, indent=2))
PY
then
	echo "crash-soak: phase 1 FAILED: a checkpoint report is missing or did not pass (see $growth_dir/growth-summary.json)" >&2
	exit 1
fi
for manifest in "$growth_dir"/*.manifest.json; do
	./target/release/weft-bench verify "$manifest" >/dev/null \
		|| { echo "crash-soak: phase 1 FAILED: manifest did not verify: $manifest" >&2; exit 1; }
done
echo "crash-soak: phase 1 PASS: all ${checkpoints} checkpoints passed, manifests verified"

# --- Phase 2: crash matrix ------------------------------------------------
echo "crash-soak: phase 2: crash matrix (${crash_rows} rows, ${crash_reps} reps, ${crash_seeds} seeds)"
crash_args=(--uci "$uci" --rows "$crash_rows" --reps "$crash_reps" --seeds "$crash_seeds" --seed "$seed" --stage "$stage/crash")
if [ "$skip_fault" -eq 1 ]; then
	crash_args+=(--skip-fault-injection)
fi
if ! bash scripts/crash-matrix.sh "${crash_args[@]}"; then
	echo "crash-soak: phase 2 FAILED: a crash-matrix cell failed" >&2
	exit 1
fi
echo "crash-soak: phase 2 PASS: every crash-matrix cell green"

# --- Phase 3: soak ---------------------------------------------------------
echo "crash-soak: phase 3: soak run (${duration_secs}s, ${ticks} ticks, ${window_ticks} ticks/window)"
soak_report="$stage/soak/soak-report.json"
if ! ./target/release/weft-bench soak-run \
		--name soa-17-calibration --seed "$seed" \
		--duration-secs "$duration_secs" --ticks "$ticks" --window-ticks "$window_ticks" \
		--out-dir "$stage/soak" --report "$soak_report" --honesty "$stage/soak/honesty.md"; then
	echo "crash-soak: phase 3 FAILED: soak-run exited non-zero" >&2
	exit 1
fi
# The verdict reads the rules, not the report's overall outcome: coverage is
# Insufficient by construction (the stock soak-run runs no oracle,
# derived-read, or backup lane), so the overall outcome would fail every
# calibration. Pass needs R7 Pass and no evaluated rule Fail — and, since
# SOA-17B, the soak must actually have occupied its planned duration: the
# report's `run.elapsed_secs` (wall-clock from harness start to finish)
# must reach `duration_secs` within one tick interval. The tolerance is one
# interval because the last tick starts one interval before the planned
# end; a run that paced exactly but was cut at the last tick's start still
# counts. A report with no `elapsed_secs` (a pre-v9 binary) fails the gate
# rather than passing on an unmeasured duration.
if ! python3 - "$soak_report" "$duration_secs" "$ticks" <<'PY' > "$stage/soak/soak-summary.json"
import json, sys
doc = json.load(open(sys.argv[1]))
duration_secs = float(sys.argv[2])
ticks = int(sys.argv[3])
rules = {r["id"]: r["outcome"] for r in doc["slo"]["rules"]}
failed = sorted(rid for rid, outcome in rules.items() if outcome == "fail")
not_evaluated = sorted(rid for rid, outcome in rules.items() if outcome == "not-evaluated")
elapsed = doc["run"].get("elapsed_secs")
tolerance = duration_secs / ticks if ticks else 0.0
min_elapsed = duration_secs - tolerance
elapsed_ok = elapsed is not None and elapsed >= min_elapsed
ok = not failed and rules.get("R7") == "pass" and elapsed_ok
print(json.dumps({"ok": ok, "rules": rules, "failed": failed,
                  "not_evaluated": not_evaluated,
                  "elapsed_secs": elapsed, "duration_secs": duration_secs,
                  "min_elapsed_secs": min_elapsed,
                  "overall_outcome": doc["slo"]["outcome"],
                  "overall_summary": doc["slo"]["summary"]}, indent=2))
sys.exit(0 if ok else 1)
PY
then
	echo "crash-soak: phase 3 FAILED: a soak rule failed, R7 did not pass, or the soak did not occupy its planned duration (see $stage/soak/soak-summary.json)" >&2
	exit 1
fi
echo "crash-soak: phase 3 PASS: R7 passed, no evaluated rule failed, soak elapsed covers its planned duration (NotEvaluated rules are recorded in the verdict, not counted as passes)"

# --- Phase 4: drift against the baseline ----------------------------------
drift_status="no baseline: this run becomes the baseline; the drift check starts on the next run"
compare_verdict=""
if [ -n "$baseline" ]; then
	[ -f "$baseline" ] || { echo "crash-soak: --baseline file not found: $baseline" >&2; exit 2; }
	if ./target/release/weft-bench soak-compare "$baseline" "$soak_report" \
			--markdown "$stage/soak/compare-verdict.md" --json "$stage/soak/compare-verdict.json"; then
		drift_status="within frozen tolerances (soak-compare exit 0)"
		compare_verdict="$stage/soak/compare-verdict.json"
	else
		echo "crash-soak: phase 4 FAILED: soak-compare found a regression or refused the comparison" >&2
		exit 1
	fi
	echo "crash-soak: phase 4 PASS: $drift_status"
else
	echo "crash-soak: phase 4: $drift_status"
fi

# --- Verdict + staging -----------------------------------------------------
python3 - "$stage" "$profile" "$git_sha" "$corpus_sha" "$quiesce_status" "$governor" "$drift_status" "$compare_verdict" ${overrides[@]+"${overrides[@]}"} <<'PY'
import hashlib, json, sys
stage, profile, git_sha, corpus_sha, quiesce, governor, drift, compare_verdict = sys.argv[1:9]
overrides = sys.argv[9:]
growth = json.load(open(f"{stage}/growth/growth-summary.json"))
soak = json.load(open(f"{stage}/soak/soak-summary.json"))
profile_doc = json.load(open(profile))
profile_sha = hashlib.sha256(open(profile, "rb").read()).hexdigest()
quiesce_passed = quiesce == "passed"
publishable = growth["ok"] and soak["ok"] and quiesce_passed and not overrides
verdict = {
    "slice": "SOA-17",
    "profile": {"file": profile, "sha256": profile_sha, "schema_version": profile_doc["schema_version"]},
    "beta_tag": profile_doc["beta_tag"],
    "git_sha": git_sha,
    "seed": profile_doc["seed"],
    "corpus_sha256": corpus_sha,
    "growth": growth,
    "crash": {"passed": True, "staged_in": f"{stage}/crash"},
    "soak": soak,
    "drift": drift,
    "compare_verdict": compare_verdict or None,
    "quiesce": {"status": quiesce, "governor": governor},
    "overrides": overrides,
    "publishable": publishable,
    "overall": "PASS" if publishable else "PASS (machinery check only — not publishable calibration: quiesce gate skipped or overrides recorded)",
}
json.dump(verdict, open(f"{stage}/verdict.json", "w"), indent=2)
md = ["# SOA-17 calibration verdict", "",
      f"- profile: `{profile}` (sha256 `{profile_sha[:12]}`)",
      f"- beta tag: `{verdict['beta_tag']}` at `{git_sha}`",
      f"- seed: `{verdict['seed']}`, corpus sha256 `{corpus_sha[:12]}`",
      f"- growth: {'PASS' if growth['ok'] else 'FAIL'} ({', '.join(str(c) for c in growth['checkpoints'])} rows)",
      "- crash: PASS (every cell green)",
      f"- soak: R7 {'Pass' if soak['rules'].get('R7') == 'pass' else soak['rules'].get('R7')}, failed: {soak['failed'] or 'none'}, not evaluated: {', '.join(soak['not_evaluated']) or 'none'}, elapsed: {soak.get('elapsed_secs')}s of {soak.get('duration_secs')}s planned",
      f"- drift: {drift}",
      f"- quiesce: {quiesce} (governor {governor})",
      f"- overrides: {'; '.join(overrides) if overrides else 'none'}",
      "",
      f"## Overall: {verdict['overall']}", ""]
open(f"{stage}/verdict.md", "w").write("\n".join(md))
print(json.dumps({"publishable": publishable, "overall": verdict["overall"]}, indent=2))
PY

# Stage the artifacts flat through EVI-4's pipeline (bench-report artifact,
# 90-day retention). The staged directory is the artifact; run artifacts are
# never committed.
bench_report_dir="$stage/bench-report"
mkdir -p "$bench_report_dir"
extras=("$stage/verdict.md" "$stage/growth/growth-summary.json" "$stage/soak/soak-summary.json" "$stage/soak/soak-report.json" "$stage/soak/honesty.md")
for f in "$stage"/growth/*__weftdb.json "$stage"/growth/*.manifest.json "$stage"/crash/*; do
	[ -f "$f" ] && extras+=("$f")
done
[ -n "$compare_verdict" ] && extras+=("$compare_verdict" "$stage/soak/compare-verdict.md")
bash scripts/bench/stage-artifacts.sh --report "$stage/verdict.json" --out "$bench_report_dir" -- ${extras[@]+"${extras[@]}"}
tar -czf "$stage/soa-17-calibration.tar.gz" -C "$stage" bench-report
echo "crash-soak: verdict: $(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["overall"])' "$stage/verdict.json")"
echo "crash-soak: staged artifacts in $bench_report_dir (tarball $stage/soa-17-calibration.tar.gz)"
echo "crash-soak: publish by uploading the tarball as an asset on the $profile_tag release (or by hand from the staged directory):"
echo "crash-soak:   gh release upload $profile_tag $stage/soa-17-calibration.tar.gz"
