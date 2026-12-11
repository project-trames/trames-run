# Public KVM prerequisite pin

2026-12-11. The sole Runtime submodule advances to published `01248276`, with
matching `runtime-version.json`. Runtime now owns both `trames-aarch64` and
`trames-kvm`, so Phase 0 can reference `runtime/crates/trames-kvm` directly.
No second runtime checkout or OCI frontend implementation is introduced.

KVM libraries are Linux-only, and the normal transport dependency closure
excludes Session, interpreter/JIT and product/CLI crates. Common Kernel/Memory/
Session/Host never depend on the transport. The promoted KVM retains its tested
private tables; v6 shared KVM tables remain the following stages. See Runtime's
`docs/validation/kvm-v6-stage0-20261211.md` and `kvm-v6-stage1-20261211.md` for
8+66 shared ARM/HVF cases, 3025 default Linux cases, 13 actual amd64 KVM cases,
cross-platform checks and explicit ARM hardware coverage limits.
