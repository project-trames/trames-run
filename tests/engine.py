#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Test a configured local OCI runtime with an already imported Alpine image."""
import argparse
import fcntl
import os
import pty
import select
from pathlib import Path
import struct
import subprocess
import tempfile
import termios
import time
import uuid


def invoke(*args, code=0, data=b''):
    command = [options.client or options.engine, *args]
    result = subprocess.run(command, input=data, capture_output=True, timeout=30)
    if result.returncode != code:
        raise RuntimeError((command, result.returncode, result.stdout, result.stderr))
    return result.stdout


def resize(*args):
    """Follow the client's controlling tty through two engine window changes."""
    def control():
        os.setsid()
        fcntl.ioctl(0, termios.TIOCSCTTY, 0)

    master, slave = pty.openpty()
    output = bytearray()

    def size(rows, columns):
        fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack('HHHH', rows, columns, 0, 0))

    def expect(marker):
        deadline = time.monotonic()+8
        while marker not in output:
            delay = deadline-time.monotonic()
            if delay <= 0 or not select.select([master], [], [], delay)[0]:
                raise RuntimeError((args[0], 'expected', marker, bytes(output)))
            try:
                part = os.read(master, 4096)
            except OSError as error:
                raise RuntimeError((args[0], 'early close', bytes(output))) from error
            if not part:
                raise RuntimeError((args[0], 'eof', bytes(output)))
            output.extend(part)

    # An idle terminal must wake on SIGWINCH without keyboard input.
    script = ('report() { size=$(stty size); echo "window $size."; '
              'if test "$size" = "52 116"; then exit 0; fi; }; '
              'trap report WINCH; report; n=0; '
              'while test "$n" -lt 250; do sleep 0.1; n=$((n+1)); done; exit 70')
    try:
        size(33, 94)
        client = options.client or options.engine
        with subprocess.Popen([client, *args, '/bin/sh', '-ec', script], preexec_fn=control,
                              stdin=slave, stdout=slave, stderr=slave) as p:
            try:
                os.close(slave)
                slave = None
                expect(b'window 33 94.')
                for rows, cols in [(42, 103), (52, 116)]:
                    size(rows, cols)
                    expect(f'window {rows} {cols}.'.encode())
                if p.wait(timeout=8):
                    raise RuntimeError((args[0], p.returncode, bytes(output)))
            finally:
                if p.poll() is None:
                    p.kill()
                    p.wait()
    finally:
        if slave is not None:
            os.close(slave)
        os.close(master)
    print(options.engine, args[0], 'received both terminal size changes')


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
    resize('run', '-it', '--rm', *flags, options.image)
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
        resize('exec', '-it', name)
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
