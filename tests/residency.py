#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare both KVM backends on one host with the same Alpine root and argv."""
import argparse
import json
import os
from pathlib import Path
import platform
import shutil
import statistics
import subprocess
import tempfile
import time


def memory(pid):
    fields = {}
    for row in Path(f'/proc/{pid}/smaps_rollup').read_text().splitlines():
        key, _, value = row.partition(':')
        if key in ('Pss', 'Rss', 'Private_Clean', 'Private_Dirty'):
            fields[key] = int(value.split()[0])
    return {'pss_kib': fields['Pss'], 'rss_kib': fields['Rss'],
            'private_kib': fields['Private_Clean'] + fields['Private_Dirty']}


def stats(pid):
    fields = Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()
    return (int(fields[11]) + int(fields[12])) / os.sysconf('SC_CLK_TCK')


def sample(binary, base, backend, cpus, size, idle, cycles):
    root = base / 'state'
    name = f'sample-{backend}'
    cli = [str(binary), '--root', str(root)]
    pidfile = base / 'init.pid'
    pidfile.unlink(missing_ok=True)

    def call(*args):
        return subprocess.run([*cli, *args], stdin=subprocess.DEVNULL,
                              capture_output=True, timeout=20, check=True).stdout

    with (base / 'output').open('wb') as f:
        start = time.monotonic()
        subprocess.run([*cli, 'create', '--backend', backend, '--cpus', str(cpus),
                        '--pid-file', pidfile, '-b', base, name],
                       stdin=subprocess.DEVNULL, stdout=f, stderr=f, timeout=20, check=True)
        created = time.monotonic()
        try:
            pid = int(pidfile.read_text())
            state = json.loads((root / name / 'state.json').read_bytes())
            if state['backend'] != backend:
                raise RuntimeError(state)
            init = memory(pid)
            call('start', name)
            until = time.monotonic() + 10
            while not (base / 'output').read_bytes().startswith(b'ready\n'):
                if time.monotonic() >= until:
                    raise RuntimeError((base / 'output').read_bytes())
                time.sleep(.001)
            ready = time.monotonic()
            time.sleep(.1)
            before = stats(pid)
            t0 = time.monotonic()
            time.sleep(idle)
            cpu = (stats(pid) - before) / (time.monotonic() - t0) * 100
            baseline = memory(pid)
            t0 = time.monotonic()
            result = call('exec', name, '/bin/sh', '-ec', 'printf exec')
            latency = time.monotonic() - t0
            if result != b'exec':
                raise RuntimeError(result)
            path = '/work/file'
            history = []
            for _ in range(cycles):
                call('exec', name, '/bin/dd', 'if=/dev/zero', f'of={path}', 'bs=65536', f'count={size*16}')
                length = int(call('exec', name, '/bin/sh', '-ec', f'wc -c < {path}'))
                if length != size * 1024 * 1024:
                    raise RuntimeError(length)
                filled = memory(pid)
                call('exec', name, '/bin/rm', path)
                time.sleep(.3)
                released = memory(pid)
                history.append(dict(filled=filled['pss_kib'], released=released['pss_kib']))
            call('kill', name, 'KILL')
            if call('wait', name) != b'137\n':
                raise RuntimeError('bad exit status')
        finally:
            call('delete', '-f', name)
    row = dict(backend=backend, create_ms=1000*(created-start), start_ms=1000*(ready-created),
               exec_ms=1000*latency, idle_cpu_pct=cpu)
    for phase, current in [('created', init), ('idle', baseline), ('filled', filled), ('released', released)]:
        row.update({phase+'_'+k:v for k,v in current.items()})
    if cycles > 1:
        row["cycle_pss_kib"] = history
    return row


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, required=True)
    parser.add_argument('--rootfs', type=Path, required=True)
    parser.add_argument('--cpus', type=int, default=2)
    parser.add_argument('--rounds', type=int, default=5)
    parser.add_argument('--mib', type=int, default=32)
    parser.add_argument('--idle', type=float, default=1.)
    parser.add_argument('--cycles', type=int, default=1,
                        help='repeat fill and unlink on each sandbox, reporting per-cycle PSS and final medians')
    args = parser.parse_args()
    if min(args.cpus, args.rounds, args.mib, args.idle, args.cycles) <= 0:
        parser.error('sample parameters must be positive')
    binary = args.binary.resolve()
    results = []
    with tempfile.TemporaryDirectory(prefix='trames-residency-') as folder:
        base = Path(folder)
        shutil.copytree(args.rootfs, base/'rootfs', symlinks=True)
        subprocess.run([binary, 'spec', '-b', base], check=True)
        path = base/'config.json'
        cfg = json.loads(path.read_bytes())
        cfg['process']['args'] = ['/bin/sh', '-ec', 'echo ready; exec sleep 3600']
        cfg['mounts'].append(dict(type='tmpfs', source='tmpfs', destination='/work',
                                  options=['nosuid','nodev',f'size={2*args.mib}m']))
        path.write_text(json.dumps(cfg))
        for i in range(args.rounds):
            for backend in ['hosted', 'guest'][::(-1 if i % 2 else 1)]:
                results.append(sample(binary, base, backend, args.cpus, args.mib, args.idle, args.cycles))
    medians = {b: {k:round(statistics.median(r[k] for r in results if r['backend']==b), 3)
                   for k in results[0] if k not in ('backend','cycle_pss_kib')} for b in ('hosted', 'guest')}
    print(json.dumps(dict(arch={"x86_64": "amd64"}.get(platform.machine(), platform.machine()), kernel=platform.release(), cpus=args.cpus,
                          mib=args.mib, idle_seconds=args.idle, medians=medians, results=results),
                     indent=2))


if __name__ == '__main__':
    main()
