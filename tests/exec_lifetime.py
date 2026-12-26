#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check repeated OCI exec on a rootless sandbox whose PID 1 never calls wait."""
import argparse
import json
from pathlib import Path
import platform
import shutil
import subprocess
import tempfile
import time

from residency import memory


def measure(cli, folder, backend, cpus, count):
    name = 'probe'

    def call(*args):
        return subprocess.check_output([*cli, *args], stdin=subprocess.DEVNULL, timeout=20)

    subprocess.run([*cli, 'create', '--cpus', str(cpus), '--backend', backend, '-b', folder, name],
                   stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, check=True, timeout=20)
    try:
        call('start', name)
        pid = json.loads(call('state', name))['pid']
        proc = Path('/proc') / str(pid)
        samples = []
        for i in range(count + 1):
            if i:
                output = call('exec', name, '/bin/true')
                if output:
                    raise RuntimeError(output)
            # Sample after powers of two and at completion. Keep taking
            # samples on a regression so the shape of the growth is visible.
            if i != count and i & (i - 1):
                continue
            time.sleep(.3)
            pids = json.loads(call('ps', '-f', 'json', name))
            samples.append(dict(commands=i, tasks=len(pids), init=pids[:1] == [1],
                                fds=len(list((proc/'fd').iterdir())),
                                mappings=len((proc/'maps').read_bytes().splitlines()),
                                **memory(pid)))
        return dict(backend=backend, samples=samples)
    finally:
        call('delete', '-f', name)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--binary', type=Path, required=True)
    p.add_argument('--rootfs', type=Path, required=True)
    p.add_argument('--cpus', type=int, default=2)
    p.add_argument('--count', type=int, default=512)
    args = p.parse_args()
    if min(args.cpus, args.count) <= 0:
        p.error('both cpus and count must be positive')
    with tempfile.TemporaryDirectory(prefix='trames-exec-') as stage:
        base = Path(stage)
        cli = [args.binary.resolve(), '--root', base/'state']
        shutil.copytree(args.rootfs, base/'rootfs', symlinks=True)
        subprocess.run([*cli, 'spec', '--rootless', '-b', base], check=True)
        config = base/'config.json'
        spec = json.loads(config.read_bytes())
        spec['process']['args'] = ['/bin/sleep', '3600']
        config.write_text(json.dumps(spec))
        results = [measure(cli, base, b, args.cpus, args.count) for b in ('hosted', 'guest')]
    arch = {'x86_64': 'amd64'}.get(platform.machine(), platform.machine())
    print(json.dumps(dict(arch=arch, kernel=platform.release(), cpus=args.cpus,
                          count=args.count, results=results), indent=2))
    if not all(s['tasks'] == 1 and s['init'] for r in results for s in r['samples']):
        raise SystemExit('exec left extra tasks in the PID namespace')


if __name__ == '__main__':
    main()
