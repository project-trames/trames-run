<p align="center">
  <img src="https://raw.githubusercontent.com/project-trames/.github/main/assets/trames-icon.png" alt="Trames icon" width="112">
</p>

<h1 align="center">trames-run</h1>

<p align="center">
  An OCI bundle runtime for Linux, powered by KVM and the Trames Rust kernel.
</p>

**Experimental.** Hosted (default) and Guest run a matching Linux userland on
`amd64` or `aarch64`. The caller supplies a trusted, unpacked OCI bundle and
access to `/dev/kvm`. There is no privileged daemon or host namespace setup
in the basic path. Image distribution, layer assembly and builds belong to the
container engine.

## Check a Linux host

Use the account that will own the containers. If you have a local archive
and checksum file, unpack them in a fresh directory. The executable
includes the Guest kernel. No other Trames process needs to be running.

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

`doctor` inspects KVM, the host page size, pidfd_open, procfs, openat2,
close_range with CLOEXEC and the embedded image header. It reports the
effective UID, available parallelism and Guest capacity. Failure returns
status 1 and a reason for each failed check. JSON uses `null` for a successful
check. Run this before preparing a bundle. It neither starts the guest nor
creates a state directory. A passing result covers these prerequisites only.
For instance, the caller must still have access to the bundle and enough
space in the chosen state directory.

## Build on Linux

Use the pinned nightly, a native C toolchain, Python 3 and a 4 KiB page host.
The Linux host must provide KVM, pidfds, openat2, close_range with
CLOSE_RANGE_CLOEXEC, and procfs.
The shared Runtime verifies its matching guest CLI artifact at build time.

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

The last Python step links the Rust kernel, inspects the freestanding image,
and packs its initialized pages. Rebuild it when the Runtime pin, OCI model,
kernel policy, or guest entry changes. Both backends travel in one binary.
The default image supports up to 64 vCPUs and 4 GiB of demand-paged RAM.
Use `--max-cpus` and `--memory-mib` at image build time to change its capacity.

## Package a local build

Run the following from the source checkout with the corresponding generated
guest image still in `target/guest/`. The script checks the Runtime pin,
reads the ELF architecture and verifies the embedded image against that file.
It writes an archive and a SHA-256 sidecar per architecture in `target/dist`.

```sh
python3 scripts/package.py --binary target/release/trames-run
(cd target/dist && sha256sum -c trames-run-linux-*.tar.gz.sha256)
```

The manifest identifies the packaging checkout and records hashes of the
executable and guest image. Use binaries built from that checkout. The
default timestamp is the commit time. Set `SOURCE_DATE_EPOCH` to override it.
The archive includes the CLI, Guest launcher, product documentation,
notices and dependency license inventory. Links to the shared kernel's
design and validation records point to that specific Runtime revision.
A dynamically linked build still requires its usual Linux loader and libraries.

## Run an unpacked bundle

Set `bin` using the archive or build instructions above. Place a matching
Alpine minirootfs in `bundle/rootfs/`. The generated config
runs `/bin/sh` with a private guest network. Change `process.args` in
`bundle/config.json` to select another program.

```sh
"$bin" spec --bundle bundle
printf 'id; uname -m; echo $$\n' | "$bin" run --bundle bundle alpine
printf 'id; uname -m; echo $$\n' | "$bin" run --backend guest --cpus 2 --bundle bundle alpine
```

Hosted runs guest instructions on KVM with the shared Rust kernel in the
sandbox process. Guest runs that kernel inside the VM and uses device queues
for granted file handles, stdio and control. Choose the backend at create or
run time. Both default to private loopback. A request for an unavailable
transport fails explicitly.

For split lifecycle commands, keep the original standard streams attached
to the workload. Redirect them at creation when running a background job.
Use a program that stays alive for `exec` and `kill`.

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

The container process runs as guest PID 1. The PID in OCI state is its
host sandbox. State defaults to `$XDG_RUNTIME_DIR/trames-run` for ordinary
users, with a private per-UID fallback. Supply the same `--root` to every
invocation to choose another directory. The CLI returns the guest exit code
for foreground `run` and `exec`. `wait` prints it.

`exec --process process.json ID` accepts an OCI process object. Its environment
replaces the initial one. For a simple command, use `exec -u 1000:1000 --cwd /tmp`
and `--env KEY=value` before the ID. A detached exec publishes a waitable relay
PID only after the common kernel has admitted the command. A detached terminal
also requires a console socket.

An OCI exec has a parent outside the container and sees PPID 0. Its caller
receives the exit status. Even a PID 1 that never waits can run repeated
execs without accumulating their zombies. A workload remains responsible
for its own children and for any orphans it adopts.

### Observe and signal the workload

`ps ID` lists the process leaders in the container's PID namespace. It shows
effective IDs and command names. `ps -f json ID` returns the sorted numeric
PIDs. These are guest PIDs. Use `state ID` for the host sandbox PID.

`stats -f json ID` returns a single sample. Both commands require a running
container. They work without a guest procfs mount or a utility in the image.
They do not add a process to the results.

| Field | Meaning |
| --- | --- |
| `processes`, `threads` | Process and task counts visible in the container |
| `cpus`, `cpu_ms` | Virtual CPU count and total busy time, measured in 10 ms ticks per CPU |
| `uptime_ms`, `context_switches` | Elapsed Session time and switch count |
| `resident_bytes` | Guest user memory, counted once per distinct address space |
| `memory_limit` | Session memory budget in bytes, or `null` under host management |

Threads sharing memory contribute one address space. Two different address
spaces may both count a shared page. To measure the cost of the whole
sandbox, including the kernel and execution machinery, use the host-side
PSS probe in `tests/residency.py`.

`kill ID TERM` targets the original guest PID 1. Use `kill --all ID TERM` to
signal every live process, including separate exec jobs. Signal 0 probes
liveness. KILL terminates the sandbox and yields status 137.

Check `trames-run features` for the supported configuration keys. Review
hooks before running a bundle. `prestart`, `createRuntime`, `poststart` and
`poststop` can execute **host programs as the runtime caller**. The two
container hooks run through Trames. `createContainer` sees the mounted tree
under `/rootfs` and runs a pinned executable from the runtime namespace.
`startContainer` resolves its executable inside the final container root.

## Explicit user mappings

Running a bundle as an ordinary user works with the default spec. For an
engine-style user namespace, generate `config.json` in a fresh bundle with

```sh
"$bin" spec --rootless -b bundle
```

This maps container UID and GID 0 to the caller's real IDs. In this
single-ID namespace an exec requesting an additional user will fail.
To use more identities, supply non-overlapping `linux.uidMappings` and
`linux.gidMappings` ranges in the bundle. Both maps must include root.
The kernel checks process IDs, supplementary groups and mount ownership.
A mapped ID gives the process no additional access to native files.
Host file operations still run as the runtime caller. Trames does not invoke
host user namespace tools or change host credentials.

## Set resource limits

Both backends use the Trames cgroup v2 tree. A bundle can set the typed
limits in `linux.resources` or use the string values in `unified`. For
example, the following `linux.resources` object gives the application a
128 MiB memory budget, at most eight tasks and half a CPU on virtual CPU 1.

```json
{
  "cpu": {"quota": 50000, "period": 100000, "cpus": "1"},
  "pids": {"limit": 8},
  "unified": {"memory.max": "134217728", "memory.high": "100663296"}
}
```

Use `--cpus 2` for this example. CPU numbers refer to virtual slots inside
the sandbox. With no explicit count, the runtime sizes the pool using the
available parallelism, the quota and the requested CPU numbers. A placement
outside the active slots fails at create. A quota limits execution time even
when the pool has more slots.

The runtime enables controllers in its own hierarchy. It rejects duplicate
typed and unified settings, unsupported files and writes to membership or
lifecycle controls. With a cgroup namespace and a cgroup2 mount the process
can inspect its subtree. A read-only mount lets it observe the configured
limits. `stats -f json` reports the page-aligned Session memory budget.
Neither backend needs permission to write the host cgroup filesystem.
These controls apply to the guest workload. The monitor and other host
allocations remain subject to the caller's host resource limits.

## Publish a service as an ordinary user

Configure a trusted bundle to listen on TCP port 8080 on the container's
network interface. Use the container's wildcard address for the matching
address family. To give it outbound networking and a local listener, run

```sh
"$bin" create --network virtual --publish 0:8080 --bundle bundle web
"$bin" ports -f json web
"$bin" start web
"$bin" ports web
"$bin" kill web TERM
"$bin" wait web
"$bin" delete web
```

Use `-p [IP:]HOST:PORT[/tcp|udp]` once per listener. The default is IPv4
loopback and TCP. Host port 0 asks the OS to choose a free port. For example,
`-p 127.0.0.1:5053:53/udp` and `-p '[::1]:8443:443'` each grant one local
listener. A non-loopback host address may expose the service to other
machines. The sandbox owns the listeners from create through exit.
`--network virtual` also enables egress. Publishing requires this option
on either backend. The runtime does not install host firewall rules.

## Connect two containers

Join a named segment explicitly on each `create` or `run` command. For
example, give a database a stable name and start a client on the other
backend. Both bundles must configure a resolver that queries `10.0.0.1`
or `fd00::1` to use the built-in DNS records. One option is a read-only
OCI bind of a caller-supplied `resolv.conf` containing
`nameserver 10.0.0.1` at `/etc/resolv.conf`.

```sh
"$bin" run -d -b database --network virtual --segment dev --alias db database </dev/null >db.log 2>&1
"$bin" network -f json database
"$bin" run -b client --backend guest --network virtual --segment dev client
"$bin" delete -f database
```

Use `db.trames` from the client. Every active node also has a numeric
`envN.trames` name. The segment and case-insensitive alias live under
the same owner's `--root`. Treat segment members as trusted LAN peers.
Local names do not require port publication. A segment retains the
outbound access of `--network virtual`. Leave out `--segment` for a
private virtual network, or leave out both flags for isolated loopback.

When mounting a file or directory below a read-only root, include the mount
point in the bundle or make the parent a writable guest mount first. Creating
a missing target on a read-only filesystem fails.

## Persist an application database

Grant a writable directory for the database, WAL and shared index together.
A read-only bind can supply the application code. Within the sandbox,
processes opened through `exec` share the same file pages and record locks.
Separate sandboxes, separate grants and host writers have independent
caches and locks. Close the database and stop its sandbox before handing
the directory to another sandbox. Avoid external writes and truncation
while a file is mapped.

With a trusted Linux rootfs containing Python 3.11 or newer, the standard
`sqlite3` and `mmap` modules, and existing `/opt` and `/tmp` directories,
run the following from the source checkout. Use `--python` to select the
interpreter path inside that rootfs. Omit `--rootless` to use the default
identity configuration.

```sh
python3 tests/database.py --binary "$bin" --rootfs path/to/python-rootfs --rootless
```

The test runs Hosted, Guest and Hosted in turn with one temporary volume.
Each writer commits 128 records. A concurrent exec reads only committed
rows and attempts a conflicting write. The test checks rollback, shared
file sync and database integrity after each handoff.

## Engine smoke tests

See [engine registration](docs/engines.md) for the two package entry
points. `bin/trames-run` defaults to Hosted. The optional
`bin/trames-run-guest` shell launcher selects Guest for new containers.
It requires `/bin/sh`. Keep the two files together.

For an isolated test engine with the runtime already registered, use a trusted
local Alpine image and the engine's default seccomp profile. The test requires
no external network or image pull. The current runtime rejects named AppArmor
profiles. The examples opt out of AppArmor for these disposable test containers
only. Keep production engine policies intact.

```sh
python3 tests/engine.py --engine docker --runtime trames --image trames-smoke:local --no-apparmor
python3 tests/engine.py --engine podman --runtime trames-run --image localhost/trames-smoke:local --no-apparmor
```

Add `--resources` to the engine tests on a host with CPU 1 available. They
also check the values the workload sees for CPU, memory and task limits.
Podman additionally passes two v2 settings through `--cgroup-conf`.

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

See [architecture and limits](docs/architecture.md) and the validation notes
for [Hosted](docs/validation/hosted-oci-20261226.md),
[both KVM backends](docs/validation/guest-oci-20261226.md),
[hooks and features](docs/validation/oci-hooks-20261226.md),
[ports, terminals and output drain](docs/validation/oci-ports-20261226.md),
[rootless bundles](docs/validation/oci-rootless-20261226.md),
[shared segments](docs/validation/oci-segments-20261226.md),
[process inspection and signals](docs/validation/oci-inspection-20261226.md),
[resource placement](docs/validation/oci-resources-20261226.md),
[concurrent creation and host checks](docs/validation/oci-grants-20261226.md)
and [SQLite, engine entry points and release memory measurements](docs/validation/oci-database-20261226.md).

The OCI v1.2 target
is a work in progress. Use trusted bundles and workloads only. In particular,
the current file grants and host process restrictions have not been qualified
for running untrusted workloads. Avoid granting host secrets or the runtime
state directory to a container.

[Engineering principles](AGENTS.md) · [Agent consent](AGENT-CONSENT.md) ·
[GPL-3.0-or-later](LICENSE) · [Shared dependency notices](runtime/THIRD_PARTY_NOTICES.txt)
