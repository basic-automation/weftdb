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
   to a checkpoint and checks recoverability.
2. **QEMU hard-reset harness** — a real VM with `cache=none` disks, killed
   with `SIGKILL` (no guest cooperation), then the raw disk is checked.

Each approach observes a different slice of the write path.  The owner should
run both eventually, but the QEMU harness is the closer approximation to a
real power cut.

## Prerequisites (required on the owner's workstation)

### Common

- `sudo` access (`sudo -n true` must succeed or the user must have a
  passwordless sudo rule)
- Linux with `losetup`, `dmsetup`, `blockdev`
- The `dm-log-writes` kernel module (`modprobe dm-log-writes`)
- The project's Rust build toolchain and a `--release` build of `weft-bench`
  and `weftdb` (run `cargo build --locked --release -p weft-bench -p weftdb`
  first, with the relaxed codegen profile: `CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
  CARGO_PROFILE_RELEASE_LTO=false`)

### QEMU harness additional

- `qemu-system-x86_64` (or the architecture-specific binary)
- A bootable guest image with the weftdb build installed and an
  auto-start workload script that runs `weft-bench --ingest --crash-matrix`
  and touches `/tmp/workload-done` on completion
- `/dev/kvm` for acceleration
- SSH access to the guest (the harness forwards host port 2222 to guest port 22)

## Host gaps (this development host)

The development host on which these scripts were written cannot run them:

- `sudo -n true` prints `"sudo: a password is required"` — passwordless sudo
  is not configured
- `qemu-system-x86_64`, `qemu-img`, and the `dm-log-writes` tools are not
  installed
- `/dev/kvm` is `crw-rw-rw- root kvm` but there are no QEMU binaries or a
  guest image
- Free RAM is ~25 GB with the local model server resident — no cargo build is
  allowed (two other Rust agents are building concurrently)

The scripts are nonetheless written and ready for the owner.

## Running the dm-log-writes harness

```bash
# 1. Build the weft-bench binary (release, relaxed codegen).
cd /path/to/weftdb
cargo build --locked --release -p weft-bench -p weftdb
# 2. Run the harness with sudo.
sudo ./scripts/power-loss-dmlogwrites.sh \
    --workdir /tmp/pl-dmlog-test \
    --image /tmp/pl-dmlog-test/backing.img
```

What happens:

1. A sparse 8 GB backing file is created and attached to a loop device.
2. A dm-log-writes target is stacked on top, with a 4 GB log device.
3. The device is formatted ext4 (no journal) and mounted.
4. The crash-matrix workload (reusing the exact `weft-bench` command from
   `scripts/crash-matrix.sh`) runs on the mounted filesystem.
5. After the workload completes, a mark is set in the dm-log-writes log.
6. The dm device is force-detached without any flush — simulating power loss.
7. The log is replayed back to the mark onto a fresh loop device.
8. The replayed filesystem is mounted read-only and `weftdb fsck` is run
   to verify the store's recoverability.
9. Exit code 0 = PASS.

## Running the QEMU hard-reset harness

### Preparing the guest image

1. Create a Debian/Ubuntu or other Linux VM image with:
   - OpenSSH server
   - `qemu-guest-agent` (optional, for monitoring)
   - The weftdb build (same commit) installed at a known path,
     with the release binary pre-built
2. Configure the guest to auto-start a script at boot that:
   ```bash
   #!/bin/bash
   set -euo pipefail
   mkfs.ext4 /dev/vdb
   mount /dev/vdb /mnt/store
   cd /path/to/weftdb
   # The same weft-bench command from scripts/crash-matrix.sh:
   ./target/release/weft-bench --ingest \
       --uci /path/to/uci.txt \
       --crash-matrix --crash-matrix-seeds 3 \
       --failure-rows 100000 --failure-reps 2 --seed 0x5EED \
       --out-dir /mnt/store/results
   touch /tmp/workload-done
   ```
3. Convert the VM disk to qcow2, install it on the host, and point
   `scripts/power-loss-qemu-hard-reset.sh --image /path/to/guest.qcow2` at it.

### Running

```bash
# Adjust variables at the top of the script if needed.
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
6. The raw data disk is mounted read-only and checked with `weftdb fsck`.
7. Exit code 0 = PASS.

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
          cargo build --locked --release -p weft-bench -p weftdb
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
    needs: dm-log-writes   # Optional: run in sequence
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
          cargo build --locked --release -p weft-bench -p weftdb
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
| dm-log-writes | Whether every fsynced write reaches the log and replays correctly. Whether `fsck` recovers from a replay at any checkpoint. | Writes that the kernel/page cache drops before dm-log-writes sees them. The guest OS's own page cache behaviour (mitigated by O_DIRECT in the QEMU harness). |
| QEMU hard reset | Whether committed writes survive a VM power cut with `cache=none`. Whether `fsck` recovers from a raw disk image after an unannounced power cut. | Storage-array power loss with a lying RAID write-back cache. A multi-fault scenario (disk + controller simultaneous failure). |

## Order of execution

1. **dm-log-writes first** — fast, no VM needed, exercises the replay
   infrastructure.
2. **QEMU hard reset second** — more realistic, requires a guest image and
   QEMU installation.

## Failure interpretation

- **fsck fails after replay/reset** — a committed write did not survive power
  loss.  Likely causes: missing `fsync`, missing `sync_dir`, wrong
  ordering constraint in the store's write path.
- **Replay image not mountable** — the filesystem metadata itself is
  corrupt; the replay checkpoint may have been taken at an inopportune
  moment, or the workload wrote without journaling (expected — the dm device
  is formatted `-O ^has_journal`).
- **Data disk not mountable after QEMU kill** — the guest may have been in
  the middle of a write.  Check whether `cache=none` is effective and whether
  the guest kernel had enough time to flush critical metadata before the
  `SIGKILL`.