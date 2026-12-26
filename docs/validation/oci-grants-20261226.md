# Concurrent grant creation and host checks · 2026-12-26

Runtime `56a023c72f9d8e6e8d142a543b8f391555a8ed25`.

## Reproducing a failed TERM record

In the [resource validation](oci-resources-20261226.md), the TERM handler
ran but could not create its output. A concurrent creator held the virtual
filesystem's namespace transaction. A guest worker needed to suspend its
open request. The native grant path lost that internal wait and reported
EAGAIN to the application.

On aarch64, a separate static Rust workload synchronized writers before
each new file and checked every 8-byte tag. It delivered no signals.
For 120 fresh files in a writable grant, four writers on two Guest CPUs
observed 71 open failures in 480 attempts. Six writers on six CPUs saw
93 failures in 720 attempts. The same four writers saw no failure opening
existing grant files, working on Guest tmpfs or creating files on Hosted.

The fix hands the original resolved path, flags, mode and FD reservation
to the existing open continuation. It subscribes to the contested object.
Before committing a create, a resumed request checks for a competing
entry and rechecks permissions. No retry loop, new worker or guest-side
exception handling is needed. A deterministic VFS test covers cancellation,
the original FD number, appending to the winner and O_EXCL returning EEXIST.

## Verification

- With the fix, both failing workloads produced zero open or write errors
  and zero missing or corrupted records. The GNU release additionally ran
  the four cases of `tests/append.py` with both backends, two and six vCPUs
  and four and six writers respectively.
- In the GNU development build, eight writers on six vCPUs exercised fresh
  creates, existing files, exclusive create and private tmpfs for 320 rounds
  each on both backends. All 2560 files matched the expected records.
- On the aarch64 GNU release, the original Guest signal case passed 24/24
  at two vCPUs and 24/24 at six. Each group recorded USR1 and TERM.
- macOS passed 82 host filesystem and file work tests. Linux passed 57
  host filesystem tests and another 37 file work tests. Both passed Clippy
  for the VFS library.

## Preflight

`doctor -f json` passed as Linux UID 502 with KVM API 12, 4096-byte pages
and a Guest image declaring 64 slots and 4294967296 addressable bytes.
The same development binary under UID 65534 with no supplementary groups or
capabilities returned status 1 and an explicit /dev/kvm permission error.
The other five checks succeeded. Neither invocation created a state directory.
A plain Guest create requesting more slots than the image holds also failed
without publishing a container. This guard reads the embedded section table
without allocating the VM.

## Static release binaries

The packaged executable passed a SHA-256 comparison with the manifest on
each host. The packager also refused a binary built with a different
embedded kernel. The following hashes identify the executable in each
candidate, excluding archive documentation and timestamps.

| Linux host | Executable SHA-256 |
| --- | --- |
| amd64 6.14.8-2-pve | `83be39ba6ddd55f97a1783e218491f8a6ce1a245b01b38c4bacd9f6d23b850a6` |
| aarch64 7.0.0-44-generic | `572e75aa3ba4d2255aff0c0b8f4f5e2e680f66767167a253f92a7e9313bab019` |

Both used the release profile with musl and a freestanding release kernel.
The users had KVM access and zero effective capabilities. With Alpine
3.22.6, each host passed all 40 bundle tests on Hosted at two vCPUs and
Guest at two, one and six vCPUs. The native GNU aarch64 build passed
both two-vCPU sets too. These are project tests. The full OCI suite and
untrusted workloads remain outside this result.

- Task counts followed 1, 5, 1 while the process retained 32 MiB. On both
  hosts and backends all four concurrent create cases passed 120 rounds
  with four writers on two vCPUs and six writers on six vCPUs.
- Both hosts passed HTTP and UDP port publication, reuse and conflict
  tests over IPv4 and IPv6. Private DNS, isolation and TCP and UDP traffic
  worked on all four ordered backend pairs in both address families.
- On aarch64 each backend ran an unmodified `runc spec --rootless` bundle,
  reported UID 0 mapped to 502, GID 0 mapped to 1000 and returned 53.
  Running the packaged doctor without KVM group access returned 1.
- The [isolated engine setup](hosted-oci-20261226.md) on aarch64 passed
  `tests/engine.py --resources` for Docker 29.1.3 and Podman 4.9.3 on each
  backend. The engines ran as root with a local image, a read-only host
  cgroup mount, no external network, default seccomp and AppArmor disabled
  for the test containers. This covers resource controls, PTY resizes,
  read-only grants, binary exec I/O, credentials, logs, TERM and wait.
  Rootless engine integration was not tested.

## Memory at two vCPUs

Median sandbox PSS in MiB from Linux `smaps_rollup`. The first test
used five runs of `tests/residency.py`. After starting an idle sleep,
the test wrote 32 MiB to a guest tmpfs and sampled again 300 ms after
unlinking the file. The created Guest had deferred its VM boot.

| Host | Backend | Created | Idle | Filled | Unlinked |
| --- | --- | ---: | ---: | ---: | ---: |
| amd64 | hosted | 12.2 | 26.9 | 67.2 | 31.6 |
| amd64 | guest | 5.4 | 33.9 | 72.8 | 42.8 |
| aarch64 | hosted | 10.5 | 24.4 | 64.5 | 28.6 |
| aarch64 | guest | 4.7 | 29.1 | 68.0 | 38.1 |

For `tests/services.py` each sandbox had its own PID, HTTP and UDP
listeners on loopback and one guest process. They shared the read-only
Alpine tree and the static service executable. Three runs per count
alternated backend order. After the first HTTP request to each service,
the test measured the idle group over two seconds, then checked two more
requests, UDP and clean exit. Totals include the sandbox runtime and the
proportional share of mapped code. They exclude the test driver and
engines. The per-service values divide each group total by the count.

| Host | Services | Hosted total | Hosted each | Guest total | Guest each |
| --- | ---: | ---: | ---: | ---: | ---: |
| amd64 | 1 | 24.6 | 24.6 | 33.8 | 33.8 |
| amd64 | 8 | 51.8 | 6.5 | 214.6 | 26.8 |
| amd64 | 16 | 80.2 | 5.0 | 418.1 | 26.1 |
| aarch64 | 1 | 21.8 | 21.8 | 28.9 | 28.9 |
| aarch64 | 8 | 43.8 | 5.5 | 176.0 | 22.0 |
| aarch64 | 16 | 68.9 | 4.3 | 344.0 | 21.5 |

The median CPU tick delta in the short idle windows was zero for both
backends. This gives no bound on long-term CPU use or throughput.

A separate CPython workload exposed an unsupported shared mapping on
Hosted while opening a SQLite WAL index. The [next release build](oci-database-20261226.md) fixes this and covers the database handoff.
