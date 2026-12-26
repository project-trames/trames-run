# OCI user namespaces and rootless bundles · 2026-12-26

Runtime revision for the paired change is `d712c658e36853a7dcfc24b2805c65f7b37be016`. Native Linux tests
used the [dual-backend setup](guest-oci-20261226.md). KVM was accessible
to a regular account with zero effective host capabilities. Neither
trames-run backend used host user namespace creation, host cgroup
delegation or a privileged ID mapping helper.

## Compatibility

On aarch64, generate a fresh bundle with the engine's installed runc,
leaving the generated config unchanged. Use an Alpine rootfs owned by
the invoking user. From the bundle directory, with `bin` set to an
absolute path:

```sh
runc spec --rootless
for mode in hosted guest; do
  result=0
  printf 'id; stat -c "%%u:%%g" / /bin/busybox; cat /proc/self/uid_map /proc/self/gid_map; exit 53\n' |
    "$bin" --root "$PWD/state" run --backend "$mode" --cpus 2 -b . sample || result=$?
  test "$result" = 53
done
```

Both aarch64 runs reported UID and GID zero. The two stat results were `0:0`
and the maps each held one entry, UID 0 to 502 and GID 0 to 1000.
The exact read-only bind of `/sys` resolves to Trames sysfs. This
exception does not grant access to the host's sysfs.

## Regression coverage

- The portable workspace passed 12 tests including validation of both
  sides of mapping intervals, representability and map size.
- Shared Runtime tests passed for trames-vfs with hostfs enabled
  (1,632 on macOS, 1,644 on Linux, two ignored on each) and trames-host
  (15 on each platform). The subsequent fast-forward of the shared
  memory, interpreter and worker code was checked on macOS and the
  final Linux kernel images and monitors were rebuilt.
- On aarch64 and amd64, each of Hosted with two vCPUs and Guest with
  one, two and six vCPUs passed all 30 cases of `tests/bundle.py`.
  These include `spec --rootless`, owner presentation, a write to an
  ordinary file grant, distinct UID and GID ranges for 50 through 69,
  supplementary groups, a tmpfs at 55:56 and an inode at 51:54, numeric
  and OCI process exec, unmapped device IDs and failed-create cleanup.

The amd64 test account was UID and GID 65534, in the KVM group with
zero effective capabilities. It used the generated Trames spec and
bundle cases. The external runc generator was available on aarch64.

The maps operate inside the Trames kernel. They grant no corresponding
host identity. Ordinary file creation and host ownership changes still
depend on the caller's native file permissions. This test does not
qualify rootless Docker or Podman setup on the host.
