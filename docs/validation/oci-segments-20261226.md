# Shared virtual Ethernet segments · 2026-12-26

Runtime revision `3a392c5c1330a67414765988c5aa6069dd1fbe3f`. The same Linux hosts and Alpine bundles as the
[dual-backend run](guest-oci-20261226.md) ran with access to KVM and
zero host effective capabilities. No bridge, packet socket, tap interface
or host network namespace setup was needed. Ports and DNS leases belong
to the lifetime of a particular sandbox.

## Reproduction

Compile the static Linux service in `tests/network.rs` as in the README.
Give the matching CLI, Alpine directory and service to `tests/segment.py`.
Run once per IP family by adding `--ipv6` on the second pass. Each
test uses a long private state path. Only the test bundles receive an
explicit read-only resolver config pointing to the Trames DNS service.

| Host | Client and server | IPv4 | IPv6 |
| --- | --- | --- | --- |
| Linux aarch64 | Hosted to Hosted, Guest to Hosted, Hosted to Guest, Guest to Guest | 4/4 | 4/4 |
| Linux amd64 | Hosted to Hosted, Guest to Hosted, Hosted to Guest, Guest to Guest | 4/4 | 4/4 |

In each pairing the client occupied node 2, then a server at node 3
received a live name. A static musl client resolved that name, checked
three independent HTTP responses of 132,113 bytes each, and verified
three UDP echoes including the source address. The server exited 0.
The same name worked on an isolated segment with a different address.
The client could not discover the other segment's peers.

Tests also checked name conflicts across case changes, numeric aliases,
failed-create cleanup, a killed sandbox, address reuse without reviving
old names, and refusal to replace a file or symlink at the socket path.
Six concurrent create calls on one segment obtained six addresses. With
one shared alias only one creation succeeded. The peer records and private
IP addresses never entered the OCI state response. Direct IPv4 and IPv6
port publication passed again on both backends and hosts.

## Kernel and lifecycle checks

The virtualnet test filter passed 89 cases on macOS and 90 on Linux
with one ignored on each. Eight virtio tests passed on each platform.
The unit coverage includes monitor wakeup on a peer frame, filtering of
the sender and destination MAC, delivery of broadcasts and cleanup on
a failed bind. Both generic Session images and both OCI images passed
the freestanding link and instruction checks. The portable workspace
passed 13 tests. Linux cross builds and both Linux CLI lint runs passed.

The 30-case bundle suite covered Hosted with two vCPUs and Guest with
one, two and six vCPUs on each architecture. The first aarch64 Hosted
run had one failure in `test_control_while_blocked`. The test assumed
that a later exec completing meant PID 1 had already created its readiness
file. In a 50-run probe the file appeared 2 and 9 ms later on two runs.
The test now waits for a byte from the original shell after the trap and
file write. With the explicit handshake the affected case passed 50 times
per backend on aarch64 and 20 times per backend on amd64. This change
affects only the test fixture.
