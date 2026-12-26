#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Measure simultaneous idle and active sandboxes serving real TCP and UDP."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import contextlib
import json
import os
from pathlib import Path
import platform
import select
import shutil
import statistics
import subprocess
import tempfile
import time

from network import echo, fetch
from residency import memory, stats


def serve(args, base, backend):
    root = base / 'state'
    cli = [args.binary.resolve(), '--root', root]
    pids, addresses = {}, []

    def call(*cmd):
        return subprocess.check_output([*cli, *cmd], stdin=subprocess.DEVNULL, timeout=20)

    def sample():
        return sum(memory(pid)['pss_kib'] for pid in pids.values())

    def request(pair):
        fetch(pair[0])

    def finish(pair):
        request(pair)
        echo(pair[1])

    with contextlib.ExitStack() as cleanup:
        for i in range(args.count):
            name = f'web-{i}'
            reader, writer = os.pipe()
            with os.fdopen(reader, 'rb') as ready:
                with os.fdopen(writer, 'wb') as output:
                    subprocess.run([*cli, 'create', '-b', base, '--backend', backend,
                                    '--cpus', str(args.cpus), '--network', 'virtual',
                                    '-p', '0:8080', '-p', '0:8080/udp', name],
                                   stdin=subprocess.DEVNULL, stdout=output, check=True, timeout=20)
                cleanup.callback(call, 'delete', '-f', name)
                call('start', name)
                if not select.select([ready], [], [], 15)[0] or ready.readline() != b'ready\n':
                    raise RuntimeError((name, 'service unavailable'))
            state = json.loads(call('state', name))
            pids[name] = state['pid']
            addresses.append(json.loads(call('ports', '-f', 'json', name)))
        if len(set(pids.values())) != args.count:
            raise RuntimeError('shared sandbox PID')
        # Measure the sandboxes together. A shared code page is apportioned
        # across all current mappings by Linux, including sibling instances.
        with ThreadPoolExecutor(max_workers=args.count) as clients:
            list(clients.map(request, addresses))
            time.sleep(.2)
            before = sum(stats(pid) for pid in pids.values())
            start = time.monotonic()
            time.sleep(args.idle)
            elapsed = time.monotonic()-start
            cpu = (sum(stats(pid) for pid in pids.values())-before)/elapsed*100
            idle = sample()
            list(clients.map(request, addresses))
            warm = sample()
            for name in pids:
                if json.loads(call('ps', '-f', 'json', name)) != [1]:
                    raise RuntimeError((name, 'unexpected guest tasks'))
            list(clients.map(finish, addresses))
        for name in pids:
            if call('wait', name) != b'0\n':
                raise RuntimeError((name, 'bad exit'))
    if json.loads(call('list', '-f', 'json')):
        raise RuntimeError('leaked containers')
    return dict(backend=backend, idle_pss_kib=idle, after_http_pss_kib=warm,
                idle_kib_per_service=idle/args.count, total_idle_cpu_pct=cpu)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--binary', type=Path, required=True)
    p.add_argument('--rootfs', type=Path, required=True)
    p.add_argument('--service', type=Path, required=True)
    p.add_argument('--cpus', type=int, default=2)
    p.add_argument('--count', type=int, default=8)
    p.add_argument('--idle', type=float, default=2.)
    p.add_argument('--rounds', type=int, default=3)
    args = p.parse_args()
    if min(args.cpus, args.count, args.idle, args.rounds) <= 0:
        p.error('sample parameters must be positive')
    rows = []
    with tempfile.TemporaryDirectory(prefix='trames-services-') as folder:
        base = Path(folder)
        shutil.copytree(args.rootfs, base/'rootfs', symlinks=True)
        subprocess.run([args.binary.resolve(), 'spec', '-b', base], check=True)
        config = base/'config.json'
        spec = json.loads(config.read_bytes())
        (base/'rootfs/tmp/service').touch(exist_ok=False)
        spec['root']['readonly'] = True
        spec['process']['args'] = ['/tmp/service']
        spec['mounts'].append(dict(type='bind', options=['bind', 'ro'],
                                   source=str(args.service.resolve()), destination='/tmp/service'))
        config.write_text(json.dumps(spec))
        for i in range(args.rounds):
            for backend in ['hosted', 'guest'][::(-1 if i % 2 else 1)]:
                rows.append(serve(args, base, backend))
    medians = {b: {k:round(statistics.median(r[k] for r in rows if r['backend']==b), 3)
                   for k in rows[0] if k!='backend'} for b in ('hosted', 'guest')}
    print(json.dumps(dict(arch={"x86_64": "amd64"}.get(platform.machine(), platform.machine()), kernel=platform.release(), cpus=args.cpus,
                          services=args.count, idle_seconds=args.idle, medians=medians, results=rows),
                     indent=2))


if __name__ == '__main__':
    main()
