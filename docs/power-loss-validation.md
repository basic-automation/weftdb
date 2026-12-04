# Power-loss validation

## What this document is

This runbook describes two harnesses for privileged power-loss durability
testing of WeftDB.  Neither has been executed on this development host or in
CI — both are owner-gated and require hardware or virtualisation capabilities
the development host does not provide (see [Host gaps](#host-gaps)).

The roadmap line (Phase 12 — Close the pre-beta lanes) reads:

> - [ ] Run D-S21's privileged power-loss validation (sudo: dm-log-writes or
>   a QEMU hard reset) *(owner)*

This document is the owner's handbook for completing that line.

## What power-loss validation is for

The [crash-matrix CI](crash-matrix.yml) (D-S21, SOA-9 `crash_kill9`) runs
subprocess SIGKILL soaks and the fault-injection crash matrix.  A kill soak
keeps the host page cache, so a missing `fsync` or `sync_dir` passes every
time.  The workflow's own disclaimer — quoted from `.github/workflows/crash-matrix.yml:17-18`:

> What this workflow does not claim: power-loss durability. A kill soak
> cannot see a missing fsync; the privileged power-loss validation stays the
> owner task the 1.0 plan names (decision 20).

Power-loss validation closes that gap.  Two approaches are provided:

1. **dm-log-writes harness** — loop-device backed, logs every write, replays
   to a checkpoint and checks recoverability via `weft-server`'s own HTTP
   verdict surface (`/ready`, `POST /api/v1/storage/fsck`,
   `GET /api/v1/storage/quarantine`, `GET /api/v1/storage/{aspect}/stats`).
2. **QEMU hard-reset harness** — a real VM with `cache=none` disks, killed
   with `SIGKILL` (no guest cooperation), then the raw disk is checked via
   the same HTTP verdict surface.

Each approach observes a different slice of the write path.  The owner should
run both eventually, but the QEMU harness is the closer approximation to a
real power cut.

## How the harnesses work

Both harnesses drive **`weft-server` over its own real HTTP surface**, with
the segment store rooted on the device under test.  They do not use
`weft-bench` (which has no store-location option) or a nonexistent
`weftdb fsck` binary.  The design:

1. Build only `-p weft-server` (there is no `weftdb` binary — `weftdb` is a
   library crate; the workspace's only `[[bin]]` is `weft-server`).
2. Start `weft-server` with `WEFT_SEGMENT_STORE_ROOT=<mount>/weftdb` and a
   loopback `WEFT_SERVER_ADDR`.
3. Declare the test aspect via `POST /api/v1/storage/aspects`.
4. Ingest rows in a loop with `curl`, keeping an ack-rows ledger.
5. Call `POST /api/v1/storage/{aspect}/compact` periodically so a
   maintenance window is open when power goes.
6. Cut power (dm-log-writes: `kill -9` the server mid-workload once the cut
row count is reached, mark the log there, then `umount -l` and remove the
dm device; QEMU: `kill -9` the QEMU process).
7. Verdict phase — start a **fresh** `weft-server` against the replayed
   store on a verify-only port, and check:

   | Check | Route | What it asserts |
   |---|---|---|
   | Server is ready | `GET /ready` | `200`, `ready == true`, `incompatible_store == false` |
   | Store is recoverable | `POST /api/v1/storage/fsck` | `200` with a `RecoveryReport` (counts only); `incompatible_store == false` |
   | No unexpected corruption | `GET /api/v1/storage/quarantine` | Empty, or only records the runbook operator allows |
   | No invented rows | `GET /api/v1/storage/{aspect}/stats` | `total_rows <= ack-ledger` — never more rows than were acknowledged |
   | Loss is measured, not assumed | same route, plus the ack ledger | rows acknowledged but not durable are reported as a shortfall; whether a given ack must survive is the store's `fsync` policy, which the harness does not assume |

## Verdict surface reference

The following routes (all grep-confirmed at `weft-server/src/routes.rs`) are
used to read the verdict after replay:

| Route | File:Line |
|---|---|
| `GET /ready` | `routes.rs:808` |
| `POST /api/v1/storage/fsck` | `routes.rs:967` |
| `GET /api/v1/storage/quarantine` | `routes.rs:968` |
| `GET /api/v1/storage/{aspect}/stats` | `routes.rs:935` |

Environment variables used:

| Variable | File:Line |
|---|---|
| `WEFT_SEGMENT_STORE_ROOT` | `settings.rs:177` |
| `WEFT_SERVER_ADDR` | `settings.rs:179` |
| `WEFT_AUTH` | `settings.rs:100` |

## Prerequisites (required on the owner's workstation)

### Common

- `sudo` access (`sudo -n true` must succeed or the user must have a
  passwordless sudo rule)
- Linux with `losetup`, `dmsetup`, `blockdev`, `curl`, `jq`
- The `dm-log-writes` kernel module (`modprobe dm-log-writes`)
- The project's Rust build toolchain and a `--release` build of `weft-server`

### QEMU harness additional

- `qemu-system-x86_64` (or the architecture-specific binary)
- A bootable guest image with `weft-server` installed, plus `curl`, and a
  startup script that runs the workload against the data disk
- `/dev/kvm` for acceleration
- SSH access to the guest (the harness forwards host port `QEMU_SSH_PORT`
  (default `2222`) to guest port 22)

## Host gaps (this development host)

The development host on which these scripts were written cannot run them:

- `sudo -n true` prints `"sudo: a password is required"` — passwordless sudo
  is not configured
- `qemu-system-x86_64`, `qemu-img`, and the `dm-log-writes` tools are not
  installed
- `/dev/kvm` is `crw-rw-rw- root kvm` but there are no QEMU binaries or a
  guest image
- `shellcheck` is not installed either (the scripts were written without
  shellcheck verification — the CI workflow at `.github/workflows/ci.yml:566`
  runs it, and a PR push to this branch will catch any lint issues)
- Free RAM is ~25 GB with the local model server resident — no cargo build is
  allowed (two other Rust agents are building concurrently)

The scripts are nonetheless written and ready for the owner.

## Running the dm-log-writes harness

```bash
# 1. Build the weft-server binary (release, relaxed codegen).
cd /path/to/weftdb
cargo build --locked --release -p weft-server
# 2. Run the harness with sudo.
sudo ./scripts/power-loss-dmlogwrites.sh \
    --workdir /tmp/pl-dmlog-test \
    --image /tmp/pl-dmlog-test/backing.img
```

What happens:

1. A sparse 8 GB backing file is created and attached to a loop device.
2. A dm-log-writes target is stacked on top, with a 4 GB log device.
3. The device is formatted ext4 (no journal) and mounted.
4. `weft-server` starts with the store on the dm device.
5. **Aspect declaration**: `POST /api/v1/storage/aspects` creates the test
   aspect `pwrloss` (f64, millis).
6. **Ingest loop**: 10,000 rows in batches of 100 via
   `POST /api/v1/storage/pwrloss/points`, with an ack-rows ledger.
7. **Periodic compact**: `POST /api/v1/storage/pwrloss/compact` every 2,000
   rows.
8. At `--cut-at-rows` (6,000 acked rows by default) the server is `SIGKILL`ed
   with writes in flight, the log is marked `cut`, and the dm device is
   removed — no clean shutdown, no flush.  Marks named `c<rows>` are also
   written at each compact boundary.
9. The log is replayed up to the `cut` mark into a fresh copy of the backing
   image with `replay-log` — the out-of-tree log-writes userspace tool
   (https://github.com/josefbacik/log-writes); the kernel target has no
   replay counterpart.
10. The replayed filesystem is mounted and a **fresh** `weft-server` is
    started on the verdict port.
11. Verdict phase (see table above).
12. Exit code 0 = PASS.

### Dry-run mode

```bash
./scripts/power-loss-dmlogwrites.sh --dry-run
```

Prints the complete command sequence, the environment variables and routes
used, and exits without touching any device.

## Running the QEMU hard-reset harness

### Preparing the guest image

1. Create a Debian/Ubuntu or other Linux VM image with:
   - OpenSSH server
   - `curl` and `jq` (for the HTTP ingest loop)
   - The `weft-server` binary (same commit) installed at a known path,
     with the release binary pre-built
2. Configure the guest to auto-start a script at boot that:
   ```bash
   #!/bin/bash
   set -euo pipefail
   mkfs.ext4 /dev/vdb
   mount /dev/vdb /mnt/store
   mkdir -p /mnt/store/weftdb
   # Start weft-server with the store on the data disk.
   WEFT_SEGMENT_STORE_ROOT=/mnt/store/weftdb \
     WEFT_SERVER_ADDR=0.0.0.0:8080 \
     WEFT_AUTH=disabled \
     /path/to/weft-server &
   # Wait for /ready
   for i in $(seq 1 30); do
     curl -sf http://127.0.0.1:8080/ready >/dev/null && break
     sleep 1
   done
   # Declare the aspect
   curl -X POST http://127.0.0.1:8080/api/v1/storage/aspects \
     -H 'Content-Type: application/json' \
     -d '{"name":"pwrloss","physical_type":"f64","timestamp_unit":"millis"}'
   # Ingest 10000 rows
   ts=0
   for batch in $(seq 1 100); do
     points="["
     sep=""
     for p in $(seq 1 100); do
       points+="${sep}{\"timestamp\":${ts},\"value\":\"1.0\"}"
       sep=","
       ts=$((ts + 1))
     done
     points+="]"
     curl -X POST http://127.0.0.1:8080/api/v1/storage/pwrloss/points \
       -H 'Content-Type: application/json' \
       -d "{\"points\":${points}}"
     # Compact every 2000 rows
     if (( (batch * 100) % 2000 == 0 )); then
       curl -X POST http://127.0.0.1:8080/api/v1/storage/pwrloss/compact
     fi
   done
   # Signal completion
   touch /tmp/workload-done
   # Stay alive so the host can decide whether to SIGKILL
   sleep 9999
   ```
3. Convert the VM disk to qcow2, install it on the host, and point
   `scripts/power-loss-qemu-hard-reset.sh --image /path/to/guest.qcow2` at it.

### Running

```bash
sudo ./scripts/power-loss-qemu-hard-reset.sh \
    --workdir /tmp/pl-qemu-test \
    --image /path/to/guest.qcow2
```

What happens:

1. A second sparse 8 GB data disk (`cache=none`, O_DIRECT) is created.
2. The guest is booted with the main image and the data disk attached.
3. The harness waits for the guest to become reachable via SSH.
4. It waits for the workload to complete (the `/tmp/workload-done` signal).
5. The QEMU process is killed with `SIGKILL` — no ACPI, no guest flush.
   (`system_powerdown` is graceful ACPI and must not be used for a power-loss
   test because the guest flushes every device before the power-off; the script
   avoids it.)
6. The raw data disk is mounted read-write via loopback — a disposable copy,
and opening an existing store writes metadata — and a fresh
`weft-server` is started on the verdict port.  The in-guest workload is
expected to append its acknowledged row counts to `power-loss-ack.txt` at
the data-disk root so the verdict can name what was lost.
7. Verdict phase (same as dm-log-writes).
8. Exit code 0 = PASS.

### Dry-run mode

```bash
sudo ./scripts/power-loss-qemu-hard-reset.sh --dry-run --image /dev/null
```

## The CI gap

The repository has **no** self-hosted or privileged runner label in any
existing workflow.  Adding `runs-on: self-hosted` or a privileged label to an
always-on workflow would require the owner to provision and register a runner
first.

Therefore there is no always-on power-loss CI workflow.  The job below is
ready for the owner to insert into `.github/workflows/power-loss.yml` once
a privileged self-hosted runner (capable of `sudo`, `dmsetup`, `losetup`, and
optionally QEMU) is available:

```yaml
# .github/workflows/power-loss.yml — owner job for privileged power-loss
# validation.  Workflow_dispatch only (no push, no pull_request, no schedule)
# because this runner does not exist yet.
name: power-loss

on:
  workflow_dispatch:

permissions:
  contents: read

env:
  CARGO_TERM_COLOR: always
  CARGO_INCREMENTAL: 0
  RUSTFLAGS: -D warnings

jobs:
  dm-log-writes:
    name: dm-log-writes
    runs-on: self-hosted   # Replace with the privileged runner label
    timeout-minutes: 120
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7
      - name: Read the release toolchain
        id: toolchain
        shell: bash
        run: echo "version=$(tr -d '[:space:]' < .github/release-toolchain)" >> "$GITHUB_OUTPUT"
      - uses: dtolnay/rust-toolchain@7e38f4b43b4db5c8dd498af069a4f6196df1d067
        with:
          toolchain: ${{ steps.toolchain.outputs.version }}
      - uses: Swatinem/rust-cache@e9d7b9f1e587218970671bac74e5511ed9506e6a
      - name: Build (relaxed codegen)
        shell: bash
        run: |
          export CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
          export CARGO_PROFILE_RELEASE_LTO=false
          export CARGO_PROFILE_RELEASE_DEBUG=false
          cargo build --locked --release -p weft-server
      - name: Run dm-log-writes harness
        shell: bash
        run: |
          sudo ./scripts/power-loss-dmlogwrites.sh \
            --workdir /tmp/pl-dmlog-ci \
            --image /tmp/pl-dmlog-ci/backing.img
        # Never executed (no runner) until the owner provisions one.

  qemu-hard-reset:
    name: QEMU hard reset
    runs-on: self-hosted   # Replace with the privileged runner label
    timeout-minutes: 120
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7
      - name: Read the release toolchain
        id: toolchain
        shell: bash
        run: echo "version=$(tr -d '[:space:]' < .github/release-toolchain)" >> "$GITHUB_OUTPUT"
      - uses: dtolnay/rust-toolchain@7e38f4b43b4db5c8dd498af069a4f6196df1d067
        with:
          toolchain: ${{ steps.toolchain.outputs.version }}
      - uses: Swatinem/rust-cache@e9d7b9f1e587218970671bac74e5511ed9506e6a
      - name: Build (relaxed codegen)
        shell: bash
        run: |
          export CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
          export CARGO_PROFILE_RELEASE_LTO=false
          export CARGO_PROFILE_RELEASE_DEBUG=false
          cargo build --locked --release -p weft-server
      - name: Run QEMU hard-reset harness
        shell: bash
        run: |
          sudo ./scripts/power-loss-qemu-hard-reset.sh \
            --workdir /tmp/pl-qemu-ci \
            --image /path/to/guest.qcow2
        # Never executed (no runner, no guest image); the guest image must
        # be provisioned on the self-hosted runner before dispatching.
```

## What each harness observes and what it does not

| Harness | Can observe | Cannot observe |
|---|---|---|
| dm-log-writes | What the device had recorded at the moment power was cut: the workload is killed with `SIGKILL` mid-run and the recorded log is replayed up to the `cut` mark (marks are also written at each maintenance boundary, `c<rows>`). Whether `POST /api/v1/storage/fsck` recovers from that replayed state. | Writes the kernel/page cache drops before dm-log-writes ever sees them — the log records what reached the device, not what the process asked for. Reordering inside a device's own volatile cache (the kernel target records completion order; `replay-log` has no wrong-order mode). |
| QEMU hard reset | Whether the state on the data disk — host cache removed by `cache=none` — opens and verifies after an unannounced power cut. Whether `POST /api/v1/storage/fsck` recovers from a raw disk image after that reset. | Storage-array power loss with a lying RAID write-back cache. A multi-fault scenario (disk + controller simultaneous failure). Whether the *guest* page cache or the emulated device's cache was flushed: a hard reset destroys those too, so their loss is folded into the observed result rather than isolated. |

## What this does not claim

This validation does **not** claim any of the following, either in the
documentation or in the scripts:

- That power-loss durability is verified, tested, or validated by CI.
- That any of these harnesses have been executed on this development host or
  any other workstation (they are owner-gated and unexecuted).
- That `weftdb fsck` is a working CLI command (it is not — there is no
  `weftdb` binary).
- That the crash-matrix workload writes to the store under test (`weft-bench`
  has no store-location option).
- That the ROADMAP Phase 12 power-loss box is ticked (it stays unchecked
  until the owner runs the harnesses).

The only durability validation CI enforces is the process-crash
(subprocess SIGKILL) and fault-injection crash matrix (`scripts/crash-matrix.sh`,
`.github/workflows/crash-matrix.yml`).  See the crash-matrix workflow's
disclaimer at `.github/workflows/crash-matrix.yml:17-18` for its scope.

## Order of execution

1. **dm-log-writes first** — fast, no VM needed, exercises the replay
   infrastructure.
2. **QEMU hard reset second** — more realistic, requires a guest image and
   QEMU installation.

## Failure interpretation

- **fsck reports quarantined or suspected rows** — a section of the store's
  data did not survive power loss.  Likely causes: missing `fsync`, missing
  `sync_dir`, wrong ordering constraint in the store's write path.
- **Replay image not mountable** — the filesystem metadata itself is
  corrupt; the replay checkpoint may have been taken at an inopportune
  moment, or the workload wrote without journaling (expected — the dm device
  is formatted `-O ^has_journal`).
- **Data disk not mountable after QEMU kill** — the guest may have been in
  the middle of a write.  Check whether `cache=none` is effective and whether
  the guest kernel had enough time to flush critical metadata before the
  `SIGKILL`.
- **stats total_rows < ack ledger** — acknowledged rows were lost.  That is
  reported, not failed: the harness does not assume which acknowledged
  writes the store promised to make durable.  Read it together with
  `durability_class` and `previous_clean_shutdown` from `GET /ready`, and
  with the `fsync` policy in force for the run.
- **stats total_rows > ack ledger** (`invented_rows`) — a real defect: the
  store is reporting rows the server never acknowledged.  This is the failure
  the harness exists to catch.
## macOS hosts

WeftDB makes the same durability guarantees on macOS as on Linux, but the two
harnesses above are Linux-only by construction: `dm-log-writes` is a Linux
device-mapper target, and the QEMU harness needs `/dev/kvm` and `losetup`.
On a Mac use `scripts/power-loss-macos-vm.sh`, which cuts power by
`SIGKILL`ing the hypervisor mid-ingest, boots the same disk again, and runs
the verdict inside the guest (`scripts/power-loss-guest.sh`), so the host
never mounts the guest filesystem.

- `--hypervisor tart` (default): a macOS guest on Apple's Virtualization
  framework running the host's own `aarch64-apple-darwin` `weft-server`. This
  is the only harness that exercises the Apple durability path: plain `fsync`
  on macOS does not flush the drive cache, so WeftDB issues `F_FULLFSYNC`
  (std's `sync_all`) and requires `PRAGMA fullfsync=ON`
  (`weftdb/src/types/durable/control_plane.rs`).
- `--hypervisor qemu`: a Linux aarch64 guest under `qemu-system-aarch64 -accel
  hvf`, disk `cache=none`: the Linux QEMU check, run from a Mac.

The guest keeps a durable `sent`/`acked` ledger (synced with `fsync` and, on
Apple targets, `F_FULLFSYNC`). Pass needs `total_rows <= sent`: a row the
workload never sent is a real defect. Acknowledged rows lost by the cut are
reported, not failed, as in the Linux harnesses.

One-time setup (tart):

```bash
brew install cirruslabs/cli/tart
tart clone ghcr.io/cirruslabs/macos-sequoia-base:latest weft-pl-base
# the Cirrus Labs images ship the Tart Guest Agent; the harness drives the guest with tart exec (no SSH, no password)
```

Run:

```bash
./scripts/power-loss-macos-vm.sh --dry-run
./scripts/power-loss-macos-vm.sh --vm weft-pl-base --runs 3
```

No `sudo` is needed. Each run works on a `tart clone` that is deleted
afterwards; the base VM is never written.

The SOA-17 kill soak (`scripts/crash-soak.sh`) also runs on macOS: it picks
`bench/profiles/soa-17-acceptance-darwin.json` (same thresholds, reference
volume `/Volumes/weftbench`), gates on AC power and Low Power Mode off instead
of a CPU governor, and re-execs itself under `caffeinate -dimsu` so the Mac
cannot sleep during the ~10 h run.
