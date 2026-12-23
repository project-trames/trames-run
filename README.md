<p align="center">
  <img src="https://raw.githubusercontent.com/project-trames/.github/main/assets/trames-icon.png" alt="Trames icon" width="112">
</p>

<h1 align="center">trames-run</h1>

<p align="center">
  <strong>An OCI container runtime powered by KVM and the pure-Rust Trames userspace Linux kernel.</strong>
</p>

<p align="center">
  Drop-in <a href="https://github.com/opencontainers/runtime-spec">OCI Runtime Spec v1.2</a> alternative to gVisor <code>runsc</code> and <code>runc</code> for Docker, Podman, containerd, and Kubernetes.<br>
  Hardware-isolated <code>amd64</code> &amp; <code>aarch64</code> execution with zero guest kernel, zero GC overhead, <code>openat2</code> direct hostfs isolation, userspace networking, and shared Vulkan/GPU passthrough.
</p>

<p align="center">
  <a href="docs/architecture.md"><img src="https://img.shields.io/badge/status-architecture%20ready-f0ad43?style=flat-square" alt="Architecture Ready"></a>
  <a href="docs/architecture.md"><img src="https://img.shields.io/badge/OCI-Runtime%20Spec%20v1.2-30303d?style=flat-square" alt="OCI Runtime Spec v1.2"></a>
  <a href="docs/architecture.md"><img src="https://img.shields.io/badge/execution-KVM-7c5269?style=flat-square" alt="KVM execution"></a>
  <a href="docs/architecture.md"><img src="https://img.shields.io/badge/host-Linux%20amd64%20%7C%20aarch64-30303d?style=flat-square&amp;logo=linux&amp;logoColor=white" alt="Linux amd64 or aarch64 host"></a>
  <a href="rust-toolchain.toml"><img src="https://img.shields.io/badge/Rust-nightly-b65437?style=flat-square&amp;logo=rust&amp;logoColor=white" alt="Rust nightly"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-7c5269?style=flat-square" alt="GPL-3.0-or-later"></a>
</p>

---

## Overview

`trames-run` implements the OCI container runtime interface directly—without reimplementing image pulling, layer storage, or higher-level Docker/Podman/Kubernetes orchestration:

* **Pure-Rust Userspace Kernel + KVM Isolation**: Unmodified Linux container images execute on matching `amd64` or `aarch64` KVM vCPUs while syscalls, VFS, signals, futexes, cgroups, and networking are serviced by `trames-runtime` with no guest Linux kernel and no Go garbage collector.
* **Fast & Contained Filesystem Access**: Default pre-opened `O_PATH` directory anchors with kernel-enforced `openat2(RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS)` avoid cross-process Gofer RPC overhead while preventing traversal and symlink escapes (with an optional standalone Gofer mode planned for multi-tenant high-isolation deployments).
* **Drop-in Docker / CNI Networking**: Default `--network=sandbox` attaches to the container `netns` via `AF_PACKET` and runs the entire TCP/UDP/ICMP stack in userspace (`smoltcp`), keeping full compatibility with Docker `-p` port publishing, custom bridges, and Kubernetes CNI while isolating the host kernel network stack. `--network=host` and `--network=none` are also supported.
* **Shared GPU Compute & Graphics**: Opt-in shared Vulkan / CUDA passthrough lets isolated containers share host GPUs without exclusive VFIO passthrough.
* **Defense in Depth**: Sandbox processes drop all capabilities, enable `PR_SET_NO_NEW_PRIVS`, `pivot_root` into an empty read-only root, and apply a strict host `seccomp-bpf` allowlist before starting guest PID 1.

---

## Target Usage

```sh
# Docker (/etc/docker/daemon.json registers "trames-run")
docker run --rm --runtime=trames-run alpine uname -a
docker run --rm --runtime=trames-run -p 8080:80 nginx:alpine

# Podman
podman run --rm --runtime /usr/local/bin/trames-run alpine uname -a
```

---

## Documentation

* [Architecture & Implementation Roadmap](docs/architecture.md) — Complete design covering OCI lifecycle, `config.json` mapping, `openat2` / Gofer filesystem models, `AF_PACKET` + `smoltcp` CNI networking, host jail hardening, `containerd-shim-trames-v1`, and phased acceptance gates.
* [Engineering Principles](AGENTS.md) — Shared Project Trames concurrency, memory, and development rules.
* [AI Agent Consent (ARCP)](AGENT-CONSENT.md) — Maintainers' preferences regarding AI agent participation.

---

## License

`trames-run` is licensed under the **GNU General Public License v3.0 or later** ([GPL-3.0-or-later](LICENSE)).

---

<p align="center">
  Part of <a href="https://github.com/project-trames">Project Trames</a> · A portable userspace Linux runtime with pluggable execution engines.
</p>
