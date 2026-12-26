#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Test a configured local OCI runtime with an already imported Alpine image."""
import argparse
from pathlib import Path
import tempfile
import subprocess
import uuid


def invoke(*args, code=0, data=b''):
    command = [options.client or options.engine, *args]
    result = subprocess.run(command, input=data, capture_output=True, timeout=30)
    if result.returncode != code:
        raise RuntimeError((command, result.returncode, result.stdout, result.stderr))
    return result.stdout


def run():
    flags = ['--runtime', options.runtime, '--network=none', '--pull=never']
    if options.engine == 'podman':
        flags += ['--cgroups=no-conmon']
    if options.no_apparmor:
        flags += ['--security-opt', 'apparmor=unconfined']
    name = 'trames-smoke-' + uuid.uuid4().hex[:12]
    sh = [options.image, '/bin/sh', '-ec']
    output = invoke('run', '--rm', *flags, *sh,
                    'test "$$" = 1; test -s /etc/hostname; grep Seccomp /proc/self/status; exit 37',
                    code=37)
    if b'Seccomp:\t2' not in output:
        raise RuntimeError(f'expected the engine seccomp filter, got {output!r}')
    print(options.engine, 'run returned 37 and PID 1 has its seccomp filter')
    tty = 'test -t 0; test -t 1; test -t 2; echo terminal'
    if invoke('run', '-t', '--rm', *flags, *sh, tty).strip() != b'terminal':
        raise RuntimeError('missing run PTY')
    with tempfile.TemporaryDirectory(prefix='trames-volume-') as path:
        source = Path(path) / 'input'
        source.write_bytes(b'trames-oci')
        cmd = 'test "$(cat /mnt/input)" = trames-oci; ! touch /mnt/forbidden; echo mounted'
        if invoke('run', '--rm', *flags, '-v', f'{path}:/mnt:ro', *sh, cmd).strip() != b'mounted':
            raise RuntimeError('read-only mount failed')
        if (Path(path) / 'forbidden').exists() or source.read_bytes() != b'trames-oci':
            raise RuntimeError('unexpected host directory mutation')
    print(options.engine, 'run PTY and read-only volume OK')
    invoke('run', '-d', '--name', name, *flags, *sh,
           'trap "exit 42" TERM; echo ready; while :; do sleep 0.1; done')
    try:
        # Read the recorded log or wait for its first line. No timing guess
        # between start and the signal trap in the container.
        client = options.client or options.engine
        with subprocess.Popen([client, 'logs', '--follow', name], stdout=subprocess.PIPE) as p:
            try:
                import select
                if not select.select([p.stdout], [], [], 10)[0] or p.stdout.readline().strip() != b'ready':
                    raise RuntimeError('no readiness marker in the container log')
            finally:
                p.terminate()
                p.wait(timeout=5)
        payload = bytes(range(256)) * 512
        echoed = invoke('exec', '-i', '--user', '3211:1123', '--workdir', '/tmp', '-e', 'CUSTOM=a=b',
                        name, '/bin/sh', '-ec',
                        'test "$(id -u)" = 3211; test "$(id -g)" = 1123; '
                        'test "$PWD" = /tmp; test "$CUSTOM" = a=b; cat; exit 17',
                        code=17, data=payload)
        if echoed != payload:
            raise RuntimeError('exec binary stream mismatch')
        print(options.engine, 'exec returned 17 with numeric credentials, cwd and binary I/O')
        if invoke('exec', '-t', name, '/bin/sh', '-ec', tty).strip() != b'terminal':
            raise RuntimeError('missing exec PTY')
        print(options.engine, 'exec PTY OK')
        invoke('kill', '--signal', 'TERM', name)
        status = invoke('wait', name).strip()
        if status != b'42':
            raise RuntimeError(f'unexpected wait status {status!r}')
        print(options.engine, 'logs, TERM and wait returned 42')
    finally:
        invoke('rm', '-f', name)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--engine', choices=('docker', 'podman'), required=True)
    parser.add_argument('--client', help='optional executable path or local CLI wrapper')
    parser.add_argument('--runtime', default='trames-run')
    parser.add_argument('--image', required=True, help='trusted local Alpine image, never pulled')
    parser.add_argument('--no-apparmor', action='store_true',
                        help='only for an isolated test host, keep engine seccomp enabled')
    options = parser.parse_args()
    run()
