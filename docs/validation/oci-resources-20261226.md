# OCI resource placement · 2026-12-26

The resource changes are pinned at Runtime
`d9939e0b15b114ea36c3a4c2f2a51ccc31caa749`. For the
[OCI v1.2 unified map](https://github.com/opencontainers/runtime-spec/blob/v1.2.0/config-linux.md#unified),
the implementation enables the named controllers along the path and sends
file writes to the Trames kernel. It never forwards paths to host cgroups.

## Regression cases

- Before the first task refresh, the VFS had no CPU count. Even valid CPU 1
  requests could fail with ERANGE. After correcting the count, a single
  runnable task restricted to CPU 1 could still sit at zero CPU time and
  zero switches. Session selected a worker from the requested affinity
  while the live queue enforced the effective mask. Initial placement now
  consults the same effective mask.
- A setup hook consumed the initial cgroup membership. The next hook,
  workload and exec saw CPUs 0–1 although the controller reported CPU 1.
  Fresh admission in the original group restores the restriction. The
  tests also cover migration during setup, deletion and recreation of the
  group, a late exit, and a tightened task limit.
- The last active CPU works with a half-CPU quota. For six slots, the
  four stages see CPUs 1 and 3, all six online slots and 128 MiB total.
  With a single allowed task, three consecutive hooks and PID 1 succeed
  while a further exec is rejected.
- Under `/engine/demo/leaf`, a requested 134217729-byte hard limit reads
  back as 134217728 bytes. The Session, procfs and statistics agree.
  Multi-line writes to the virtual device 253:1 preserve the two commands.
  An unknown device on a later line aborts creation. This checks controller
  configuration only. It does not measure native bind-mount throughput.
- Unsupported controllers, nonexistent or read-only files, invalid values,
  membership writes and paths outside the group fail before publication.
  The same ID can be used again after the failure.

## Evidence

The musl development CLI and optimized guest image passed all 39 bundle
tests on both [Linux KVM hosts](guest-oci-20261226.md) with Hosted at
2 vCPUs and Guest at 1, 2 and 6 vCPUs. The thread test reported 1, 5, 1
on both backends on both hosts. The aarch64 GNU development build passed
the five placement and admission tests on each backend with 1, 2 and 6
vCPUs. The native release passed the additional virtual IO case on each.

macOS and Linux each passed 37 cgroup tests, the host execution check
and Clippy for the affected libraries. The standalone preemption harness
passed four tests on macOS and seven on Linux with one ignored.
The Runtime fast-forward incorporated IPv6 interface controls after the
first images were built. Both hosts passed the two affected VFS tests.

Docker 29.1.3 and Podman 4.9.3 on aarch64 generated OCI configurations
with CPU 1, quota 50000, period 100000, eight tasks and 128 MiB of memory.
Both backends read back all limits. Podman additionally supplied CPU
weight 333 and memory.high 100663296 via `--cgroup-conf`. The setup used
local Alpine images, a read-only host cgroup mount, default seccomp and a
per-container AppArmor opt-out inside disposable root-run engines.
Direct KVM tests ran without effective capabilities.

In one separate GNU release run, the Guest signal broadcast test lost
one TERM log record. A four-writer workload reproduced EAGAIN while
concurrently creating previously absent files in a granted directory,
without sending any signal. The [grant creation follow-up](oci-grants-20261226.md)
records the fix and both repeat runs.
