#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Test rootless port grants on loopback with the native Linux network.rs fixture."""
import argparse
import http.client
import json
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
import time


BODY = (bytes(range(256))*517)[:132113]


def fetch(tcp):
    c = http.client.HTTPConnection(tcp['host'], timeout=10)
    try:
        c.request('GET', '/binary')
        r = c.getresponse()
        if r.status != 200 or r.read() != BODY:
            raise RuntimeError(('invalid response', tcp, r.status))
    finally:
        c.close()


def echo(udp):
    host, port = udp['host'].rsplit(':', 1)
    family = socket.AF_INET6 if host.startswith('[') else socket.AF_INET
    with socket.socket(family, socket.SOCK_DGRAM) as client:
        client.settimeout(5)
        client.connect((host.strip('[]'), int(port)))
        for data in [b'first', bytes(range(256)) * 5, b'a\x00b']:
            client.send(data)
            if client.recv(2048) != data:
                raise RuntimeError(('invalid echo', udp))


def check(args, backend, work):
    bundle = work / 'bundle'
    output = work / 'service.log'
    root = work / 'run'
    binary = str(args.binary.resolve())

    def run(*cmd, out=subprocess.PIPE, fails=False):
        result = subprocess.run([binary, '--root', str(root), *map(str, cmd)],
                                stdin=subprocess.DEVNULL, stdout=out, stderr=out if out != subprocess.PIPE
                                else subprocess.PIPE, timeout=15)
        if (result.returncode == 0) == fails:
            raise RuntimeError((cmd, result.returncode, result.stdout, result.stderr))
        return result.stdout

    name = 'web-' + backend
    host = '[::1]' if args.ipv6 else '127.0.0.1'
    tcp_spec = f'{host}:0:8080' if args.ipv6 else "0:8080"
    opts = ['--backend', backend, '--cpus', str(args.cpus), '-b', bundle]
    try:
        run('create', *opts, '-p', '0:8080', name, fails=True)
        with output.open('wb') as log:
            run('create', *opts, '--network', 'virtual', '-p', tcp_spec,
                '-p', f'{host}:0:8080/udp', name, out=log)
        tcp, udp = json.loads(run('ports', '-f', 'json', name))
        for item, proto in [(tcp, 'tcp'), (udp, 'udp')]:
            assert item['protocol'] == proto and item['port'] == 8080
            assert item['host'].startswith(host + ':') and not item['host'].endswith(':0')
            assert f"8080/{proto} -> {item['host']}" in run('ports', name).decode()
        assert 'ports' not in json.loads(run('state', name))
        with output.open('ab') as log:
            run('create', *opts, '--network', 'virtual', '-p', tcp['host'] + ':8080',
                'conflict', out=log, fails=True)
        assert not (root / 'conflict').exists()
        run('start', name)
        until = time.monotonic() + 10
        while b'ready\n' not in output.read_bytes():
            if time.monotonic() > until:
                raise RuntimeError('service did not start')
            time.sleep(.01)
        for _ in range(3):
            fetch(tcp)
        echo(udp)
        assert run('wait', name) == b'0\n'
        assert json.loads(run('ports', '-f', 'json', name)) == []
        run('delete', name)
        # The previous sandbox must no longer retain the listening socket.
        with output.open('ab') as log:
            run('create', *opts, '--network', 'virtual', '-p', tcp['host'] + ':8080', name, out=log)
        run('delete', '-f', name)
        print(backend, host, 'HTTP 200 x3, UDP x3, duplicate rejection and reuse OK', flush=True)
    except BaseException:
        print(output.read_text(errors='replace') if output.exists() else 'no output')
        raise
    finally:
        for item in [name, 'conflict']:
            if (root / item).exists():
                run('delete', '-f', item)


def main():
    p = argparse.ArgumentParser()
    p.add_argument('--binary', type=Path, required=True)
    p.add_argument('--rootfs', type=Path, required=True)
    p.add_argument('--service', type=Path, required=True)
    p.add_argument('--ipv6', action='store_true')
    p.add_argument('--backend', choices=['hosted', 'guest'])
    p.add_argument('--cpus', type=int, default=2)
    args = p.parse_args()
    with tempfile.TemporaryDirectory(prefix='trames-ports-') as stage:
        work = Path(stage)
        bundle = work / 'bundle'
        shutil.copytree(args.rootfs, bundle / 'rootfs', symlinks=True)
        subprocess.run([str(args.binary.resolve()), 'spec', '-b', bundle], check=True)
        config = bundle / 'config.json'
        spec = json.loads(config.read_bytes())
        spec['process']['args'] = ['/tmp/service', 'v6' if args.ipv6 else 'v4']
        spec['mounts'].append(dict(type='bind', options=['bind', 'ro'],
                                   source=str(args.service.resolve()), destination='/tmp/service'))
        config.write_text(json.dumps(spec))
        for backend in ([args.backend] if args.backend else ['hosted', 'guest']):
            check(args, backend, work)


if __name__ == '__main__':
    main()
