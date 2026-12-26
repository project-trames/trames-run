# Persistent applications, exec lifecycle and engine tests · 2026-12-26

The paired Runtime revision is `53a1fd1107e506d7e211a8f0f0fb5b6fb91a0082`. The
[preceding grant tests](oci-grants-20261226.md) use an older build. The
application, engine, bundle and memory results here refer to the new
pin unless explicitly identified as a comparison.

## What changed

A real Python process opening a SQLite database in WAL mode hit
`SQLITE_IOERR_SHMMAP` on Hosted. SQLite's 32 KiB shared index file
existed. The native mapping policy rejected the shared mapping. The
other backend could run this transaction, but a cross-page write and
an immediate host read showed that its file sync could complete before
the mapped data reached disk. A separate directory sync returned EIO
because opening a directory had retained a path-only descriptor.

Shared mappings now use the Session's per-inode file pages. Both file
sync paths submit the mapped bytes before the native barrier. An open
directory uses a new description for the original directory, even when
the name has since changed. The private-only demand-read path remains
in place. The shared page and locking domain is one sandbox and one
granted filesystem. Stop external and independent writers before
mapping. Hand off the volume only after close and exit.

At the preceding `c41b88cd` revision the focused VFS run covered host filesystems, file work, mappings,
storage, file data and file I/O. It passed 243 tests on macOS and 256
on Linux, each with one ignored. Tests included hard-link aliases,
private COW, read-only grants, append visibility, truncate, regrowth,
sync on an independent reader, FD close and path replacement. The
Linux directory regression calls sync on the accepted inode after a
rename. Library Clippy passed on both hosts.

## Application procedure

Run the commands in [the README](../../README.md#persist-an-application-database)
with and without `--rootless`. The test uses a trusted read-only root,
a read-only application directory and an independent writable data
directory. It runs two vCPUs with the default private network. An
isolated fixture used the local distribution's interpreter, standard
library modules and their shared libraries. No application image was
pulled.

1. Hosted writes 128 deterministic 1 KiB records and begins a transaction
   containing one extra row. A concurrent Python reader launched with
   `exec` sees only committed rows. Its `BEGIN IMMEDIATE` returns
   `SQLITE_BUSY`. The first process rolls back its pending insert.
2. The test also maps a separate 8192-byte file, writes across the
   4096-byte boundary and calls fsync on the file and its directory.
   The host checks those bytes while the writer is alive. The second
   process updates the same region, calls msync and exits. Both the
   host and the initial process observe the update.
3. After the container exits, a read-only host connection checks
   `PRAGMA integrity_check` and the exact payload of every row. Guest
   opens the same database and repeats the procedure up to 256 rows.
   Hosted resumes from there and reaches 384 rows. This exercises
   clean handoff and rollback, without simulating a power loss.

## Hardware results

Each archive was verified and unpacked on matching hardware. Both
static release executables include their release Guest kernels. Host
processes had access to KVM and zero effective capabilities.

| Architecture | Linux kernel | Static executable SHA-256 |
| --- | --- | --- |
| amd64 | 6.14.8-2-pve | `b6bccb12caac3b2094e4e48edf380a682537e61d21a8699a566f70cc0663aaac` |
| aarch64 | 7.0.0-44-generic | `910e17f1be7e06e1dc9cdedfe72ce377cfaf5e46fd13bf8b649445363c649bde` |

The Alpine 3.22.6 tests used two vCPUs on Hosted and two, one and six
on Guest on each machine. All eight configurations passed 43/43
`bundle.py` cases. In particular, using a different default backend for
start, state and delete correctly retained the backend chosen at create.
Both machines also ran the packaged Guest launcher against a rootless
bundle, saw guest PID 1 and returned the requested exit status.

- The Linux amd64 caller had UID 65534 and CPython 3.13.5 with SQLite
  3.46.1. The aarch64 caller had UID 502 and CPython 3.12.3 with SQLite
  3.45.1. Each passed both identity configurations and verified all
  384 rows at the end of each run.
- Both passed the thread and resident-memory test and all 120 rounds
  of the four creation workloads on each backend at both writer counts.
  Both passed direct HTTP and UDP port tests and all four backend pairs
  on a private segment with IPv4 and IPv6.
- The native aarch64 GNU release also passed 43/43 at two vCPUs on
  both backends and both Python database cases. Cross-target static
  builds passed Clippy. The macOS frontend tests passed 16/16.

## Engine and rootless checks on aarch64

[Both engine entry points](../engines.md) were registered side by side.
The packaged executable and launcher were copied into the private test
environment and their SHA-256 digests checked. Each selection passed
`tests/engine.py --resources` with a trusted local Alpine image.

| Engine | Hosted | Guest |
| --- | --- | --- |
| Docker 29.1.3 | `trames` passed | `trames-guest` passed |
| Podman 4.9.3 | `trames-run` passed | `trames-run-guest` passed |

All four runs checked the effective CPU set, quota, memory, PID limit,
PID 1, default seccomp filter, PTY and resize during run and exec,
read-only bind, binary streams, working directory, user and group,
logs and TERM. Expected exit codes were 37, 17 and 42. Podman also
set the CPU weight and memory high watermark through unified controls.
The engines ran as root with isolated temporary storage, private
namespaces, a read-only host cgroup mount, networking disabled and
AppArmor explicitly disabled for those test containers.

Separately, an ordinary user ran an unmodified `runc spec --rootless`
bundle with both backends. The container saw root mapped to real UID
502 and GID 1000 and returned 53. With no KVM grant, the packaged
doctor returned 1 and reported permission denied without creating state.

These checks do not cover rootless engine mode, engine bridge networking,
untrusted containers, multi-container Pods or full OCI conformance.

## An external exec has a single waiter

The earlier build at `c41b88cde75765e3653e2dbce24bb1e29b2171ff` sent the
status of a completed OCI exec to the calling client and also left a
guest zombie for PID 1. The problem was visible when PID 1 was just
`sleep`. A test that only checked the CLI exit status missed this.

OCI now opts into a parent outside the guest PID namespace. Each exec
reports PPID 0. The original group completion publishes the status and
automatically retires that command. Init continues to supply the launch
resources, including the cgroup used for admission. Normal workload
children, adoption by PID 1, debugger wait events and the default host
launch policy have their usual lifecycle.

The new regression cases first failed on both earlier aarch64 backends.
They exercise a two-task limit, three kinds of process configuration,
a wait from inside the external command, exit by signal, detached exec,
and inspecting a live command without procfs. The shared kernel's 514
unit tests and the library checks passed on macOS and Linux.

For a longer comparison run the following with the same Alpine tree.

```sh
python3 tests/exec_lifetime.py --binary "$bin" --rootfs bundle/rootfs --count 512
```

This runs 512 sequential `/bin/true` commands per backend against a
single rootless sandbox with two vCPUs and a sleeping PID 1. It samples
300 ms after the indicated commands. Task counts come from the guest
process list. Open file descriptors, memory mappings and PSS (MiB)
belong to the host sandbox process. PSS includes apportioned shared
pages and can vary with other activity on the host.

In the comparison build on aarch64, executable
`c43ace4a69390d2e5a2d72099b7afedcf506379be3d6e39bd8be5b354209dfb5`,
both backends ended with 513 processes. Hosted grew from 28 to 542
descriptors and 26 to 545 mappings. Guest kept 26 descriptors and
26 mappings, with its 512 zombies inside the VM.

The current build reported only PID 1 at every sample.

| Host | Backend | Tasks at 512 | FDs at start | FDs at 16 | FDs at 512 | Maps at start | Maps at 512 | Initial PSS | Final PSS |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| amd64 | hosted | 1 | 28 | 30 | 30 | 28 | 34 | 23.6 | 30.7 |
| amd64 | guest | 1 | 26 | 26 | 26 | 29 | 29 | 32.2 | 34.5 |
| aarch64 | hosted | 1 | 28 | 30 | 30 | 26 | 32 | 21.4 | 28.5 |
| aarch64 | guest | 1 | 26 | 26 | 26 | 27 | 27 | 27.6 | 29.7 |

## Memory on the same release executables

The procedure matches the [previous measurements](oci-grants-20261226.md#memory-at-two-vcpus).
Each sandbox had two vCPUs. Values below are median Linux PSS in MiB.
These are short samples for these machines, workload and builds.

Five trials per backend used a sleeping process and a 32 MiB file on
guest tmpfs. Sampling after unlink waited 300 ms.

| Host | Backend | Created | Idle | Filled | Unlinked |
| --- | --- | ---: | ---: | ---: | ---: |
| amd64 | hosted | 11.9 | 27.0 | 67.0 | 31.4 |
| amd64 | guest | 5.5 | 34.2 | 73.0 | 43.0 |
| aarch64 | hosted | 11.0 | 24.7 | 64.7 | 29.5 |
| aarch64 | guest | 4.8 | 29.3 | 68.1 | 38.2 |

Three trials per group used separate live HTTP and UDP servers sharing
a read-only image and a service executable. The driver warmed each
server over HTTP and sampled it after a two-second idle interval.
It then checked further HTTP requests, UDP and exit. Totals sum the
sandbox PSS, including runtime pages and the proportional share of
mapped code. They exclude engine and driver processes. Per-service
values divide the total by the service count.

| Host | Services | Hosted total | Hosted each | Guest total | Guest each |
| --- | ---: | ---: | ---: | ---: | ---: |
| amd64 | 1 | 24.8 | 24.8 | 33.7 | 33.7 |
| amd64 | 8 | 51.6 | 6.5 | 214.3 | 26.8 |
| amd64 | 16 | 79.9 | 5.0 | 417.9 | 26.1 |
| aarch64 | 1 | 22.4 | 22.4 | 29.1 | 29.1 |
| aarch64 | 8 | 44.4 | 5.5 | 176.5 | 22.1 |
| aarch64 | 16 | 69.5 | 4.3 | 344.9 | 21.6 |

The tests measure the local service in `tests/network.rs` and do not
establish resource use for other servers or sustained request loads.

### Repeated allocation on one sandbox

One additional run per host and backend kept its original sandbox
alive for 24 fill, length check and unlink cycles. Each cycle wrote
32 MiB, for 768 MiB of cumulative file data. These are individual PSS
samples in MiB taken 300 ms after each unlink. The last column is the
highest post-unlink sample among all 24 cycles.

```sh
python3 tests/residency.py --binary "$bin" --rootfs bundle/rootfs --rounds 1 --cycles 24
```

| Host | Backend | Idle | Cycle 1 | Cycle 8 | Cycle 16 | Cycle 24 | Max after unlink |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| amd64 | hosted | 26.7 | 31.6 | 34.2 | 36.8 | 35.2 | 38.4 |
| amd64 | guest | 34.2 | 43.0 | 43.7 | 43.7 | 43.7 | 43.7 |
| aarch64 | hosted | 24.7 | 26.8 | 32.0 | 30.8 | 31.9 | 36.0 |
| aarch64 | guest | 29.3 | 38.2 | 41.1 | 41.1 | 41.1 | 41.1 |

A separate run with `--cycles 64` started from a fresh sandbox on each
backend. Each wrote 2 GiB cumulatively. The sampling delay and units
are the same as above.

| Host | Backend | Idle | Cycle 1 | Cycle 16 | Cycle 32 | Cycle 48 | Cycle 64 | Max after unlink |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| amd64 | hosted | 26.8 | 31.9 | 36.1 | 38.2 | 36.3 | 33.6 | 38.7 |
| amd64 | guest | 34.2 | 43.0 | 43.7 | 43.8 | 43.8 | 43.9 | 43.9 |
| aarch64 | hosted | 24.7 | 29.4 | 30.9 | 32.0 | 34.3 | 34.4 | 37.7 |
| aarch64 | guest | 29.3 | 38.2 | 39.1 | 39.1 | 39.1 | 39.1 | 51.1 |

In both of these runs, Hosted ended below Guest on each machine.
Both backends retained more than the initial idle sample. The last
sample can also differ from the peak. In the earlier build, the final
64-cycle samples were 54.5 and 51.0 MiB on amd64 and 49.8 and 56.4 MiB
on aarch64, in Hosted and Guest order. Those measurements included
the unreaped execs described above. The separate command-only test
isolates the task and descriptor counts. The tmpfs samples alone cannot
attribute every retained page to a subsystem or predict a long-term
memory bound.
