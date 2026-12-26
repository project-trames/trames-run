<p align="center">
  <img src="https://raw.githubusercontent.com/project-trames/.github/main/assets/trames-icon.png" alt="Trames icon" width="112">
</p>

<h1 align="center">trames-run</h1>

<p align="center">
  An OCI bundle runtime for Linux, powered by KVM and the Trames Rust kernel.
</p>

**Experimental.** The default Hosted backend runs a matching Linux userland on
`amd64` or `aarch64`. The caller supplies a trusted, unpacked OCI bundle and
access to `/dev/kvm`. There is no privileged daemon or host namespace setup
in the basic path. Image distribution, layer assembly and builds belong to the
container engine.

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
python3 runtime/scripts/build-guest-cli.py --arch "$arch"
cargo build --locked --release
```

## Run an unpacked bundle

Place a matching Alpine minirootfs in `bundle/rootfs/`. The generated config
runs `/bin/sh` with a private guest network. Change `process.args` in
`bundle/config.json` to select another program.

```sh
bin="$PWD/target/release/trames-run"
"$bin" spec --bundle bundle
printf 'id; uname -m; echo $$\n' | "$bin" run --bundle bundle alpine
```

For split lifecycle commands, keep the original standard streams attached
to the workload. Redirect them at creation when running a background job.
Use a program that stays alive for `exec` and `kill`.

```sh
"$bin" create --bundle bundle --pid-file alpine.pid alpine < /dev/null >alpine.out 2>alpine.err
"$bin" state alpine
"$bin" start alpine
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

## Engine smoke tests

For an isolated test engine with the runtime already registered, use a trusted
local Alpine image and the engine's default seccomp profile. The test requires
no external network or image pull. The current runtime rejects named AppArmor
profiles. The examples opt out of AppArmor for these disposable test containers
only. Keep production engine policies intact.

```sh
python3 tests/engine.py --engine docker --runtime trames --image trames-smoke:local --no-apparmor
python3 tests/engine.py --engine podman --runtime trames-run --image localhost/trames-smoke:local --no-apparmor
```

## Validation and scope

```sh
cargo test --workspace --locked
python3 tests/bundle.py --binary target/release/trames-run --rootfs bundle/rootfs
```

See [architecture and limits](docs/architecture.md) and the
[hardware results](docs/validation/hosted-oci-20261226.md). The OCI v1.2 target
is a work in progress. Use trusted bundles and workloads only. In particular,
the current file grants and host process restrictions have not been qualified
for running untrusted workloads. Avoid granting host secrets or the runtime
state directory to a container.

[Engineering principles](AGENTS.md) · [Agent consent](AGENT-CONSENT.md) ·
[GPL-3.0-or-later](LICENSE) · [Shared dependency notices](runtime/THIRD_PARTY_NOTICES.txt)
