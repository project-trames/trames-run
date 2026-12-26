#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check competing creates on a writable OCI grant and a private tmpfs."""
import argparse
import json
from pathlib import Path
import shutil
import subprocess
import tempfile


def run(args):
    with tempfile.TemporaryDirectory(prefix='trames-append-') as folder:
        base = Path(folder)
        bundle = base / 'bundle'
        shutil.copytree(args.rootfs, bundle/'rootfs', symlinks=True)
        dest = bundle/'rootfs/tmp/append-check'
        dest.touch(exist_ok=False)
        cli = [args.binary.resolve(), '--root', base/'state']
        subprocess.run([*cli, 'spec', '-b', bundle], check=True)
        config = bundle/'config.json'
        spec = json.loads(config.read_bytes())
        spec['mounts'].append(dict(type='bind', options=['bind','ro'],
                                   source=str(args.writer.resolve()), destination='/tmp/append-check'))
        for backend in ('hosted', 'guest'):
            for mode, directory in [('new','/tmp'), ('existing','/tmp'),
                                    ('exclusive','/tmp'), ('new','/dev/shm')]:
                name = f'writers-{backend}-{mode}-{directory.split("/")[-1]}'
                spec['process']['args'] = ['/tmp/append-check', f'{directory}/{name}',
                                           str(args.writers), str(args.rounds), mode]
                config.write_text(json.dumps(spec))
                print(name, flush=True)
                subprocess.run([*cli, 'run', '--backend', backend, '--cpus', str(args.cpus),
                                '-b', bundle, name], check=True, timeout=90)
        if json.loads(subprocess.check_output([*cli, 'list', '-f', 'json'])):
            raise RuntimeError('leaked containers')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, required=True)
    parser.add_argument('--rootfs', type=Path, required=True)
    parser.add_argument('--writer', type=Path, required=True)
    parser.add_argument('--cpus', type=int, default=2)
    parser.add_argument('--writers', type=int, default=4)
    parser.add_argument('--rounds', type=int, default=120)
    options = parser.parse_args()
    if min(options.cpus, options.writers, options.rounds) <= 0:
        parser.error('specify positive CPU, writer and file counts')
    run(options)
