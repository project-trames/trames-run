#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Verify that stats counts one dirty address space exactly once."""
import argparse
import json
from pathlib import Path
import select
import shutil
import subprocess
import tempfile


def check(args, backend, work):
    cli = [args.binary.resolve(), '--root', work / 'state']
    run = subprocess.Popen([*cli, 'run', '--backend', backend, '-b', work, '--cpus',
                            str(args.cpus), 'probe'], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    try:
        samples = []
        for threads in [1, 5, 1]:
            assert select.select([run.stdout], [], [], 15)[0], 'waiting for task barrier'
            assert run.stdout.readline() == b'ready\n'
            pids = json.loads(subprocess.check_output([*cli, 'ps', '-f', 'json', 'probe'], timeout=10))
            assert pids == [1], pids
            stats = json.loads(subprocess.check_output([*cli, 'stats', '-f', 'json', 'probe'], timeout=10))
            assert stats['threads'] == threads and stats['processes'] == 1, stats
            samples.append(stats['resident_bytes'])
            run.stdin.write(b'go\n')
            run.stdin.flush()
        assert run.wait(timeout=10) == 0
        assert min(samples) >= 32*1024*1024, samples
        assert max(samples) - min(samples) < 8*1024*1024, samples
        print(backend, 'threads 1/5/1, resident bytes', samples, flush=True)
    finally:
        if run.poll() is None:
            run.stdin.close()
            subprocess.run([*cli, 'delete', '-f', 'probe'], timeout=10)
            run.wait(timeout=10)
        run.stdout.close()
        run.stdin.close()


def main():
    p = argparse.ArgumentParser()
    p.add_argument('--binary', type=Path, required=True)
    p.add_argument('--rootfs', type=Path, required=True)
    p.add_argument('--tasks', type=Path, required=True)
    p.add_argument('--backend', choices=['hosted', 'guest'])
    p.add_argument('--cpus', type=int, default=2)
    args = p.parse_args()
    with tempfile.TemporaryDirectory(prefix='trames-tasks-') as stage:
        work = Path(stage)
        shutil.copytree(args.rootfs, work / 'rootfs', symlinks=True)
        subprocess.run([args.binary.resolve(), 'spec', '-b', work], check=True)
        path = work / 'config.json'
        cfg = json.loads(path.read_bytes())
        cfg['process']['args'] = ['/tmp/tasks']
        cfg['mounts'].append(dict(type='bind', options=['bind', 'ro'],
                                  source=str(args.tasks.resolve()), destination='/tmp/tasks'))
        path.write_text(json.dumps(cfg))
        for backend in ([args.backend] if args.backend else ['hosted', 'guest']):
            check(args, backend, work)


if __name__ == '__main__':
    main()
