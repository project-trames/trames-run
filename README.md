<p align="center">
  <img src="https://raw.githubusercontent.com/project-trames/.github/main/assets/trames-icon.png" alt="Trames icon" width="112">
</p>

<h1 align="center">trames-run</h1>

<p align="center">
  <strong>A rootless OCI v1.2 container runtime for Linux, powered by KVM and the Trames Rust kernel.</strong>
</p>

<p align="center">
  Hosted KVM (default) &amp; embedded Guest KVM in one static musl binary · <code>amd64</code> &amp; <code>aarch64</code><br>
  Zero root · Zero privileged daemon · Zero host userns, bridge, or cgroup delegation · <code>/dev/kvm</code> only
</p>

<p align="center">
  <a href="https://github.com/project-trames/trames-run/releases/latest"><img src="https://img.shields.io/github/v/release/project-trames/trames-run?style=flat-square&amp;color=f06b45" alt="Latest release"></a>
  <a href="docs/architecture.md"><img src="https://img.shields.io/badge/Linux-amd64%20%7C%20aarch64-30303d?style=flat-square&amp;logo=linux&amp;logoColor=white" alt="Linux amd64 and aarch64"></a>
  <a href="#architecture"><img src="https://img.shields.io/badge/backends-Hosted%20KVM%20%7C%20Guest%20KVM-b65437?style=flat-square" alt="Hosted KVM and Guest KVM"></a>
  <a href="#explicit-user-mappings"><img src="https://img.shields.io/badge/rootless-CapEff%20%3D%200-2e7d32?style=flat-square" alt="Rootless CapEff 0"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-7c5269?style=flat-square" alt="GPL-3.0-or-later"></a>
</p>

<p align="center">
  <a href="#highlights">Highlights</a> ·
  <a href="#architecture">Architecture</a> ·
  <a href="#measured-footprints">Benchmarks &amp; Density</a> ·
  <a href="#check-a-linux-host">Quick Start</a> ·
  <a href="#engine-smoke-tests">Docker &amp; Podman</a> ·
  <a href="#build-on-linux">Build &amp; Package</a> ·
  <a href="#validation-and-scope">Validation</a>
</p>

---

> **Status: `0.1.0` (Experimental).** `trames-run` targets [OCI Runtime Specification v1.2](https://github.com/opencontainers/runtime-spec/blob/v1.2.0/runtime.md) for **trusted bundles and workloads**. Image pulling, layer assembly, and builds remain the job of the container engine. See [Validation and scope](#validation-and-scope) for current boundaries.

## Highlights

- **Two KVM Isolation Backends in One Static Binary**: Choose **Hosted KVM** (default—guest userland runs on KVM while the shared Rust kernel serves syscalls in the sandbox process) or **Guest KVM** (`--backend guest` / `bin/trames-run-guest`—the same freestanding Rust kernel boots inside the VM over virtio/device queues). Both ship inside one self-contained static musl executable for `amd64` and `aarch64`.
- **True Rootless Execution (`CapEff = 0`)**: Ordinary users (verified even as `UID 65534` with `no_new_privs`) only need access to `/dev/kvm` and the bundle. No privileged daemon, no host `CLONE_NEWUSER` / `newuidmap`, no host cgroup write permissions, and no host bridge, TAP, or firewall rules.
- **High Service Density & Active Memory Reclaim**: Measured across 16 concurrent HTTP+UDP server sandboxes on Linux release builds, Hosted averages **4.3 MiB/server** on `aarch64` (**5.0 MiB** on `amd64`) and Guest averages **21.6 MiB/VM** (**26.1 MiB** on `amd64`). Freed 2 MiB chunks return to the host via `MADV_DONTNEED`, holding steady across 64 × 32 MiB (2 GiB cumulative) write/unlink cycles.
- **Substantial OCI v1.2 Feature Set**: Full lifecycle (`create`/`start`/`state`/`exec`/`kill`/`pause`/`resume`/`wait`/`delete`), 6-stage OCI hooks (including pre-pivot `createContainer`), `runc spec` & `runc spec --rootless` user namespaces, OCI seccomp compiled to classic BPF, private cgroup v2 (`linux.resources` + `unified` map), `openat2` inode-pinned file grants, `pidfd` process tracking, procfs-free `ps` & `stats`, and PPID-0 external exec reaping (512 sequential execs with zero zombies and flat FD/mapping counts).
- **Stateful Storage & SQLite WAL Handoff**: Supports shared file mappings, `msync`/`fsync` barriers, and directory sync across renames—verified with live CPython + SQLite WAL concurrent readers/writers handing a 384-row database cleanly across Hosted → Guest → Hosted restarts.
- **Rootless Virtual Networking**: Built on [`trames-tcpip`](https://github.com/project-trames/trames-tcpip), supporting unprivileged TCP/UDP port publishing (`-p`) and named private L2 segments (`--segment` + `.trames` DNS) where Hosted and Guest containers communicate over IPv4 and IPv6 without host privileges.
- **Side-by-Side Docker & Podman Integration**: Packaged with both `bin/trames-run` (Hosted) and `bin/trames-run-guest` (Guest) entry points; verified on Docker 29.1.3 and Podman 4.9.3 with resource limits, PTY window resizing, default seccomp, read-only binds, and binary exec streams.

---

## Architecture

<p align="center">
  <img src="docs/assets/architecture.svg" alt="trames-run architecture" width="900">
</p>

| Aspect | Hosted KVM *(default)* | Guest KVM *(`--backend guest`)* |
| --- | --- | --- |
| **Where the Rust kernel runs** | Inside the unprivileged sandbox process | Inside the KVM virtual machine (embedded freestanding image) |
| **Guest capacity (default image)** | Host-managed memory / vCPU slots | Up to **64 vCPUs** and **4 GiB** demand-paged RAM *(configurable at build)* |
| **Host I/O & networking boundary** | Direct host grants + `trames-net` fabric | Virtio/device queues for stdio, pinned file grants, and Ethernet |
| **Created / Idle PSS (2 vCPU)** | `11.0–11.9 MiB` / `24.7–27.0 MiB` | `4.8–5.5 MiB` *(deferred boot)* / `29.1–34.2 MiB` |
| **16 concurrent services (per instance)** | **4.3 MiB** (`aarch64`) / **5.0 MiB** (`amd64`) | **21.6 MiB** (`aarch64`) / **26.1 MiB** (`amd64`) |

---

## Measured Footprints

All figures below are median Linux `smaps_rollup` **PSS (MiB)** on static release builds at 2 vCPUs per sandbox (see [oci-database-20261226.md](docs/validation/oci-database-20261226.md) for exact hashes, test harnesses, and methodology).

### 16-Server Concurrency Density (`tests/services.py`, HTTP + UDP server per sandbox)

| Host | Servers | Hosted total | **Hosted / server** | Guest total | **Guest / server** |
| :--- | ---: | ---: | ---: | ---: | ---: |
| `aarch64` (`7.0.0-44-generic`) | 1 | 22.4 MiB | 22.4 MiB | 29.1 MiB | 29.1 MiB |
| `aarch64` (`7.0.0-44-generic`) | 8 | 44.4 MiB | 5.5 MiB | 176.5 MiB | 22.1 MiB |
| `aarch64` (`7.0.0-44-generic`) | 16 | 69.5 MiB | **4.3 MiB** | 344.9 MiB | **21.6 MiB** |
| `amd64` (`6.14.8-2-pve`) | 1 | 24.8 MiB | 24.8 MiB | 33.7 MiB | 33.7 MiB |
| `amd64` (`6.14.8-2-pve`) | 8 | 51.6 MiB | 6.5 MiB | 214.3 MiB | 26.8 MiB |
| `amd64` (`6.14.8-2-pve`) | 16 | 79.9 MiB | **5.0 MiB** | 417.9 MiB | **26.1 MiB** |

### Memory Reclaim & Repeated 512-Exec / 2 GiB tmpfs Endurance

- **32 MiB tmpfs write & reclaim** (300 ms after unlink, 5 trials):
  - `aarch64`: Hosted `24.7 → 64.7 → 29.5 MiB` · Guest `29.3 → 68.1 → 38.2 MiB`
  - `amd64`: Hosted `27.0 → 67.0 → 31.4 MiB` · Guest `34.2 → 73.0 → 43.0 MiB`
- **64 cycles × 32 MiB (2 GiB cumulative tmpfs write/unlink)**: Final post-unlink PSS stays bounded at **33.6–34.4 MiB** (Hosted) and **39.1–43.9 MiB** (Guest).
- **512 sequential `exec /bin/true` against sleeping PID 1** (`tests/exec_lifetime.py`): Ends at **1 task** (zero zombies), **26–30 host FDs**, and **27–34 host mappings** on both backends and architectures.

---

## Check a Linux host

Use the account that will own the containers. Download the matching release archive and `.sha256` sidecar from [Releases](https://github.com/project-trames/trames-run/releases/latest) and unpack them into a fresh directory. The executable embeds the Guest kernel; no background daemon is needed.

```sh
case "$(uname -m)" in
  x86_64) arch=amd64 ;;
  aarch64) arch=aarch64 ;;
  *) exit 1 ;;
esac
pkg="trames-run-linux-$arch"
sha256sum -c "$pkg.tar.gz.sha256" && tar -xzf "$pkg.tar.gz"
bin="$PWD/$pkg/bin/trames-run"
"$bin" doctor
"$bin" doctor -f json
"$bin" features
```

`doctor` checks KVM, the 4 KiB host page size, `pidfd_open`, `procfs`, `openat2`, `close_range(CLOSE_RANGE_CLOEXEC)`, and the embedded Guest image header without starting a VM or creating a state directory. Failure returns status `1` with per-check reasons.

---

## Run an unpacked bundle

Set `bin` using the unpacked archive or a local build below. Place a matching Alpine minirootfs in `bundle/rootfs/`. The generated config runs `/bin/sh` with a private guest network; edit `process.args` in `bundle/config.json` to run another program.

```sh
"$bin" spec --bundle bundle
printf 'id; uname -m; echo $$\n' | "$bin" run --bundle bundle alpine
printf 'id; uname -m; echo $$\n' | "$bin" run --backend guest --cpus 2 --bundle bundle alpine
```

For split lifecycle commands, keep the original standard streams attached to the workload (or redirect them at `create` for background jobs):

```sh
"$bin" create --bundle bundle --pid-file alpine.pid alpine < /dev/null >alpine.out 2>alpine.err
"$bin" state alpine
"$bin" start alpine
"$bin" ps alpine
"$bin" stats -f json alpine
"$bin" exec alpine /bin/uname -a
"$bin" kill alpine TERM
"$bin" wait alpine
"$bin" delete alpine
```

- The container process runs as guest PID 1; OCI `state` reports its host sandbox PID.
- State defaults to `$XDG_RUNTIME_DIR/trames-run` with a private per-UID fallback (override with `--root` consistently across commands).
- `exec --process process.json ID` accepts a full OCI process object; simple overrides use `exec -u 1000:1000 --cwd /tmp --env KEY=value ID cmd...`. Detached execs publish a waitable relay PID only after admission and require `--console-socket` for detached PTYs.
- OCI execs have an external parent (`PPID 0`), so even a PID 1 that never calls `wait()` can run repeated execs without accumulating zombies.

### Observe and signal the workload

`ps ID` and `stats -f json ID` inspect a running container without requiring guest `procfs` or tools inside the image:

| `stats` field | Meaning |
| --- | --- |
| `processes`, `threads` | Process and task counts visible in the container |
| `cpus`, `cpu_ms` | Virtual CPU count and total busy time (10 ms ticks per CPU) |
| `uptime_ms`, `context_switches` | Elapsed Session time and context switch count |
| `resident_bytes` | Guest user memory, counted once per distinct address space |
| `memory_limit` | Session memory budget in bytes, or `null` under host management |

- `kill ID TERM` signals guest PID 1; `kill --all ID TERM` broadcasts to every live guest process (including separate execs); signal `0` probes liveness; `KILL` yields exit status `137`.
- **Hooks**: Review bundle hooks before running. `prestart`, `createRuntime`, `poststart`, and `poststop` execute **host programs as the runtime caller**. `createContainer` (mounted tree under `/rootfs`) and `startContainer` (final container root) run inside Trames.

---

## Explicit user mappings

Ordinary users can run the default spec directly. For an engine-style user namespace mapping container UID/GID 0 to the caller's real IDs:

```sh
"$bin" spec --rootless -b bundle
```

For multiple identities, supply non-overlapping `linux.uidMappings` and `linux.gidMappings` ranges (both must include root). Mappings are enforced inside the Trames kernel; host file operations remain bound by the caller's real credentials, and Trames never invokes host UID mapping helpers or host user namespace creation.

---

## Set resource limits

Both backends enforce typed `linux.resources` fields and the OCI v1.2 `unified` cgroup v2 map inside Trames's private hierarchy—without needing write access to host cgroups:

```json
{
  "cpu": {"quota": 50000, "period": 100000, "cpus": "1"},
  "pids": {"limit": 8},
  "unified": {"memory.max": "134217728", "memory.high": "100663296"}
}
```

Use `--cpus 2` for this example (CPU indices refer to virtual slots inside the sandbox). Duplicate typed/unified keys, unsupported controllers, or out-of-range CPU placements fail at `create`.

---

## Publish a service as an ordinary user

Configure a trusted bundle to listen on TCP port `8080` on the container's interface, then grant outbound virtual networking and local port forwarding without host firewall rules:

```sh
"$bin" create --network virtual --publish 0:8080 --bundle bundle web
"$bin" ports -f json web
"$bin" start web
"$bin" ports web
"$bin" kill web TERM
"$bin" wait web
"$bin" delete web
```

Pass `-p [IP:]HOST:PORT[/tcp|udp]` once per listener (defaults to IPv4 loopback TCP; host port `0` allocates an ephemeral port). Examples: `-p 127.0.0.1:5053:53/udp`, `-p '[::1]:8443:443'`. Listeners are owned by the sandbox from `create` through exit.

---

## Connect two containers

Join sandboxes onto a named rootless L2 segment (`--segment`) with built-in `.trames` DNS (`10.0.0.1` / `fd00::1`, configured via a read-only `/etc/resolv.conf` bind):

```sh
"$bin" run -d -b database --network virtual --segment dev --alias db database </dev/null >db.log 2>&1
"$bin" network -f json database
"$bin" run -b client --backend guest --network virtual --segment dev client
"$bin" delete -f database
```

The Guest client resolves `db.trames` (or numeric `envN.trames`) directly over IPv4 or IPv6 without port publication. Segments live under the caller's `--root` and are isolated from other segments; treat members of the same segment as trusted LAN peers.

---

## Persist an application database

Grant a writable directory holding the database, WAL, and shared index together (with read-only binds for rootfs and application code). Processes spawned via `exec` inside the same sandbox share file pages and record locks; stop the sandbox cleanly before handing the volume to another sandbox or host reader.

```sh
python3 tests/database.py --binary "$bin" --rootfs path/to/python-rootfs --rootless
```

This runs Hosted → Guest → Hosted sequentially over one SQLite WAL database (128 rows per stage, concurrent `exec` reader + `SQLITE_BUSY` + rollback + cross-page `msync`/`fsync` + host `PRAGMA integrity_check`).

---

## Engine smoke tests

See [docs/engines.md](docs/engines.md) for registering `bin/trames-run` (Hosted) and `bin/trames-run-guest` (Guest) side by side in Docker and Podman.

```sh
python3 tests/engine.py --engine docker --runtime trames --image trames-smoke:local --resources --no-apparmor
python3 tests/engine.py --engine docker --runtime trames-guest --image trames-smoke:local --resources --no-apparmor
python3 tests/engine.py --engine podman --runtime trames-run --image localhost/trames-smoke:local --resources --no-apparmor
python3 tests/engine.py --engine podman --runtime trames-run-guest --image localhost/trames-smoke:local --resources --no-apparmor
```

`--no-apparmor` opts out of named AppArmor profiles for these disposable test containers only (the current runtime explicitly rejects named AppArmor profiles).

---

## Build on Linux

Requires the pinned Rust nightly ([`rust-toolchain.toml`](rust-toolchain.toml)), a native C toolchain, Python 3, and a 4 KiB page Linux host with KVM, `pidfd_open`, `openat2`, `close_range(CLOSE_RANGE_CLOEXEC)`, and `procfs`.

```sh
git submodule update --init runtime
case "$(uname -m)" in
  x86_64) arch=amd64 ;;
  aarch64) arch=aarch64 ;;
  *) exit 1 ;;
esac
rustup component add llvm-tools-preview
case "$arch" in
  amd64) rustup target add x86_64-unknown-none ;;
  aarch64) rustup target add aarch64-unknown-none-softfloat ;;
esac
python3 runtime/scripts/build-guest-cli.py --arch "$arch"
python3 scripts/build-guest.py --arch "$arch"
cargo build --locked --release
bin="$PWD/target/release/trames-run"
"$bin" doctor
```

Rebuild `scripts/build-guest.py` whenever the Runtime pin, OCI policy, or guest entry changes (pass `--max-cpus` and `--memory-mib` to customize Guest image capacity).

## Package a local build

With the matching guest image in `target/guest/<arch>/session.trm`, package a reproducible tarball and `.sha256` sidecar in `target/dist`:

```sh
python3 scripts/package.py --binary target/release/trames-run
(cd target/dist && sha256sum -c trames-run-linux-*.tar.gz.sha256)
```

See [RELEASING.md](RELEASING.md) for dual-architecture static musl release packaging, manifest verification, and publishing GitHub Releases.

---

## Validation and scope

```sh
cargo test --workspace --locked
for backend in hosted guest; do
  python3 tests/bundle.py --binary target/release/trames-run --rootfs bundle/rootfs --backend "$backend"
done
target="$(uname -m)-unknown-linux-musl"
rustup target add "$target"
rustc --target "$target" --edition=2021 -O tests/append.rs -o target/append
python3 tests/append.py --binary target/release/trames-run --rootfs bundle/rootfs --writer target/append
rustc --target "$target" --edition=2021 -O tests/tasks.rs -o target/tasks
python3 tests/tasks.py --binary target/release/trames-run --rootfs bundle/rootfs --tasks target/tasks
rustc --target "$target" --edition=2021 -O tests/network.rs -o target/service
python3 tests/network.py --binary target/release/trames-run --rootfs bundle/rootfs --service target/service
python3 tests/segment.py --binary target/release/trames-run --rootfs bundle/rootfs --service target/service
python3 tests/segment.py --binary target/release/trames-run --rootfs bundle/rootfs --service target/service --ipv6
python3 tests/exec_lifetime.py --binary target/release/trames-run --rootfs bundle/rootfs
python3 tests/residency.py --binary target/release/trames-run --rootfs bundle/rootfs
python3 tests/residency.py --binary target/release/trames-run --rootfs bundle/rootfs --rounds 1 --cycles 24
python3 tests/services.py --binary target/release/trames-run --rootfs bundle/rootfs --service target/service
```

### Documentation & Validation Reports

| Topic | Document |
| --- | --- |
| Architecture & boundaries | [docs/architecture.md](docs/architecture.md) |
| Docker & Podman setup | [docs/engines.md](docs/engines.md) |
| Release packaging | [RELEASING.md](RELEASING.md) |
| Hosted & dual-backend KVM | [hosted-oci-20261226.md](docs/validation/hosted-oci-20261226.md) · [guest-oci-20261226.md](docs/validation/guest-oci-20261226.md) |
| Hooks, ports, userns & segments | [oci-hooks-20261226.md](docs/validation/oci-hooks-20261226.md) · [oci-ports-20261226.md](docs/validation/oci-ports-20261226.md) · [oci-rootless-20261226.md](docs/validation/oci-rootless-20261226.md) · [oci-segments-20261226.md](docs/validation/oci-segments-20261226.md) |
| Inspection, resources, grants & SQLite | [oci-inspection-20261226.md](docs/validation/oci-inspection-20261226.md) · [oci-resources-20261226.md](docs/validation/oci-resources-20261226.md) · [oci-grants-20261226.md](docs/validation/oci-grants-20261226.md) · [oci-database-20261226.md](docs/validation/oci-database-20261226.md) |

### Current Scope & Known Limitations

- **Trusted workloads only**: File grants and host sandbox process restrictions have not yet been qualified as a hostile multi-tenant security boundary. Do not grant host secrets or the runtime state directory to a container, and audit host-side OCI hooks.
- **Not yet integrated**: Named AppArmor profiles, seccomp `SCMP_ACT_NOTIFY`, rootless Docker/Podman engine networking (CNI / bridge / engine port forwarding), Kubernetes multi-container Pod shared sandboxes (`containerd-shim`), and explicit GPU/Vulkan passthrough grants.

---

## Contributing, AI Agent Consent & License

- **Engineering Principles**: See [`AGENTS.md`](AGENTS.md).
- **AI Agent Consent**: AI agents interacting with this repository are requested to read and respect [`AGENT-CONSENT.md`](AGENT-CONSENT.md) (ARCP).
- **License**: Licensed under [GPL-3.0-or-later](LICENSE). Third-party notices live in [`runtime/THIRD_PARTY_NOTICES.txt`](runtime/THIRD_PARTY_NOTICES.txt).

---

<p align="center">
  Part of <a href="https://github.com/project-trames">Project Trames</a> · KVM-isolated Linux environments powered by a shared Rust kernel.
</p>
