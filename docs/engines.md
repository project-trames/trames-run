# Using trames-run from an OCI engine

The package includes two engine entry points for the same binary. Register
them under distinct names if both backends are useful. Choose **Hosted**
by default. To start a Guest container, select the second entry point.

| Engine entry point | New container | Additional dependency |
| --- | --- | --- |
| `bin/trames-run` | Hosted KVM | None for the static build |
| `bin/trames-run-guest` | Guest KVM | `/bin/sh` and the adjacent `trames-run` |

Keep both files in the same directory. Register absolute paths owned by
the engine administrator. The account running the runtime needs KVM and
bundle access. A privileged engine runs host hooks with its own permissions.
Only use trusted bundles. For direct use as an ordinary user, see the
[CLI instructions](../README.md#run-an-unpacked-bundle).

The Guest script prepends `--backend guest` to every invocation. A global
backend is a default for `create` and `run`. A command-local launch option
can override it. Commands addressing an existing container always use the
sandbox created for its ID and state root. A literal `run` or `create` in
an exec payload has no effect on backend selection.

## Check the paths

Here `/opt/trames` is an example installation directory. Run these as the
account that will invoke the runtime.

```sh
/opt/trames/bin/trames-run doctor
/opt/trames/bin/trames-run features
/opt/trames/bin/trames-run-guest features
```

Check `annotations["org.trames.runtime.default"]` in each features document.
It should be `hosted` for the executable and `guest` for the launcher.

## Docker

For a disposable Docker test daemon, pass a name and absolute path with
`--add-runtime`. The following flags register two entries and leave the
engine's ordinary runtime selection intact.

```text
--add-runtime trames=/opt/trames/bin/trames-run
--add-runtime trames-guest=/opt/trames/bin/trames-run-guest
```

With a trusted local Alpine image named `trames-smoke:local`, run the smoke
test from the source checkout with the client connected to that test daemon.

```sh
python3 tests/engine.py --engine docker --image trames-smoke:local --runtime trames --resources --no-apparmor
python3 tests/engine.py --engine docker --image trames-smoke:local --runtime trames-guest --resources --no-apparmor
```

## Podman

An example section for a disposable test engine's `containers.conf` follows.
Preserve any other entries in its existing arrays and tables. The test
engine uses the cgroupfs manager. Trames applies the workload controls
inside the sandbox.

```toml
[engine]
runtime_supports_nocgroups = ["trames-run", "trames-run-guest"]
runtime_supports_json = ["trames-run", "trames-run-guest"]

[engine.runtimes]
trames-run = ["/opt/trames/bin/trames-run"]
trames-run-guest = ["/opt/trames/bin/trames-run-guest"]
```

Use a trusted local Alpine image tagged `localhost/trames-smoke:local`.

```sh
python3 tests/engine.py --engine podman --image localhost/trames-smoke:local --runtime trames-run --resources --no-apparmor
python3 tests/engine.py --engine podman --image localhost/trames-smoke:local --runtime trames-run-guest --resources --no-apparmor
```

## What the tests cover

Both tests use `--pull=never` and `--network=none`. They check the engine's
default seccomp policy in guest PID 1, exit status, read-only volumes, PTYs,
resizing, binary exec I/O, credentials, logs, signals and wait. The optional
resource checks require CPU 1 and verify CPU, task and memory settings seen
by the application. Podman also sends v2 settings through `--cgroup-conf`.

The named AppArmor profile path remains unsupported. The test commands
explicitly disable it for these disposable containers only. Keep production
engine policy intact. The checks cover individual containers. They do not
qualify host bridge networking, engine port forwarding, rootless engines,
multi-container Pods or untrusted workloads. For private segments and user
port publication use the [direct virtual network](../README.md#publish-a-service-as-an-ordinary-user).
