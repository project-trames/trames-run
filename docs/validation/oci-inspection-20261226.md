# Live processes, signals and shared costs · 2026-12-26

Runtime `61b021d19770ce5390fa2c58a3f8d969767c00cb`. Hosts and Alpine 3.22.6
bundles match the [first dual-backend run](guest-oci-20261226.md).
The direct KVM runs used an ordinary account with access to the device,
no effective capabilities and no system daemon. The shared dependency
fast-forward before publishing moved a KVM binding ahead of its test module
without changing its contents, and updated benchmark tooling and notes.

## Process observation and lifetime

On each architecture, the Linux musl development build with opt-level 1
passed all 33 bundle cases with Hosted at 2 vCPUs and Guest at 1, 2 and 6.
The native aarch64 GNU release also passed 33/33 for each backend at 2 vCPUs.
The guest kernels were built in release mode throughout.

- Without a procfs mount, successive `ps -f json` calls returned only PID 1.
  A detached exec appeared under its guest UID 51 and GID 54. Inspection
  failed before start, during pause and after exit. It recovered on resume.
- The static musl workload in `tests/tasks.rs` touched 32 MiB. Explicitly
  joining four workers established the final observation point. Every sample
  reported a single process. Both backends on aarch64 and amd64 reported
  1, 5, 1 threads. The largest change in user residency was below 64 KiB
  at 2 vCPUs.
- A PID 1 shell and two detached shells recorded USR1 and TERM notifications.
  Only PID 1 received the default directed request. Each shell received the
  broadcast. KILL yielded 137. Before start, CONT preserved the created state
  and broadcast TERM returned 143 without running the program.
- The kernel test sends a real-time signal to distinct processes, including
  one with two threads. Removing a single queued entry empties each shared
  inbox. A retired task and an independent Session receive none.
- On macOS and Linux, 163 kernel signal tests and 16 host transport tests
  passed. Generic Session and OCI kernel images passed both ISA inspections.
  The merged network code passed TCP, UDP, DNS and alias reuse in all four
  client/server backend combinations over IPv4 and IPv6 on both hosts.

## Native release and engines

The pinned nightly built the guest command, kernel and aarch64
`cargo build --release --locked` binary in a clean Linux directory.
Cargo used an offline copy of the exact Git dependency at
`c457af64a1dc38c74a6b378f7e9e37256ddd9c3b`. The CLI SHA-256 was
`fefab8911271d07ab75d9129fbb9acc25080d004a14de6d23b031555b9b505b1`.

Docker 29.1.3 and Podman 4.9.3 passed `tests/engine.py` on both backends.
The clients acquired controlling PTYs. Applications in `run -it` and
`exec -it` reported 33×94, then 42×103 and 52×116 after two window changes
with no keyboard input. Seccomp stayed active, a read-only bind remained
unchanged, 128 KiB of exec input matched byte-for-byte, and run, exec and
TERM/wait returned 37, 17 and 42.

These disposable engines ran as root inside the isolated Linux setup
[described here](hosted-oci-20261226.md). They used local images, no
external network and an explicit AppArmor opt-out. This does not establish
rootless engine compatibility or support for named host policies.

## Host memory

`tests/residency.py` alternated backends in five rounds at 2 vCPUs on
aarch64 GNU release. All values below are median sandbox PSS in MiB.

| Backend | Created | Sleeping | 32 MiB tmpfs file | 300 ms after unlink |
| --- | ---: | ---: | ---: | ---: |
| Hosted | 11.8 | 25.1 | 65.3 | 30.0 |
| Guest | 6.3 | 31.3 | 70.1 | 52.4 |

`tests/services.py` starts separate sandboxes on distinct ephemeral IPv4
loopback ports, with a common read-only Alpine tree and the static service
from `tests/network.rs`. Each instance serves three HTTP responses of
132,113 bytes and three UDP echoes and must exit successfully. After the
first response and two idle seconds, the probe sums the Linux
`smaps_rollup` PSS values across all live sandbox PIDs. Each row is the
median of three alternating rounds, with 2 vCPUs per instance.

| Host and build | Servers | Hosted total MiB | Hosted per server MiB | Guest total MiB | Guest per server MiB |
| --- | ---: | ---: | ---: | ---: | ---: |
| aarch64 GNU release | 1 | 22.5 | 22.5 | 29.5 | 29.5 |
| aarch64 GNU release | 8 | 47.4 | 5.9 | 179.3 | 22.4 |
| aarch64 GNU release | 16 | 75.4 | 4.7 | 350.3 | 21.9 |
| amd64 musl dev | 1 | 26.0 | 26.0 | 37.1 | 37.1 |
| amd64 musl dev | 8 | 56.0 | 7.0 | 220.6 | 27.6 |
| amd64 musl dev | 16 | 87.6 | 5.5 | 427.4 | 26.7 |

The total includes mapped code apportioned across the concurrent processes.
The averages are specific to this workload and the other mappings present
during the run. They omit host kernel allocations, engine processes and the
test clients. The short idle CPU intervals cannot establish steady-state CPU
usage. Use a matched build on each host to compare backend costs.
