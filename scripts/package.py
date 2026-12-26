#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Package a Linux executable together with the matching guest image metadata."""
import argparse
import gzip
import hashlib
import io
import json
import os
import re
from pathlib import Path
import struct
import subprocess
import sys
import tarfile
import tempfile

ROOT = Path(__file__).resolve().parents[1]
# An engine can register this path alongside the ordinary Hosted default.
# The sibling executable handles the command and all OCI argument parsing.
GUEST_LAUNCHER = b'''#!/bin/sh
exec "${0%/*}/trames-run" --backend guest "$@"
'''
FILES = [
    'LICENSE', 'README.md', 'AGENTS.md', 'AGENT-CONSENT.md', 'runtime-version.json',
    'runtime/THIRD_PARTY_NOTICES.txt', 'runtime/docs/security/dependencies.md',
    'runtime/third-party/licenses.json',
    'runtime/crates/trames-native/upstream/musl-1.2.5/COPYRIGHT',
    'runtime/crates/trames-native/upstream/bionic-android13/NOTICE.txt',
    'runtime/crates/trames-wayland/data/COPYING.xkeyboard-config',
    'runtime/crates/trames-wayland/data/COPYING.xim-rs',
]


def git(*args):
    return subprocess.check_output(['git', *args], cwd=ROOT, text=True).strip()


def digest(data):
    return hashlib.sha256(data).hexdigest()


def architecture(data):
    if len(data) < 64 or data[:7] != b'\x7fELF\x02\x01\x01':
        raise ValueError('expected a little-endian ELF64 executable')
    kind, machine = struct.unpack_from('<HH', data, 16)
    if kind not in (2, 3) or machine not in (62, 183):
        raise ValueError('expected an amd64 or aarch64 executable')
    return 'amd64' if machine == 62 else 'aarch64'


def package(binary, output):
    executable = binary.read_bytes()
    arch = architecture(executable)
    image = (ROOT / 'target/guest' / arch / 'session.trm').read_bytes()
    if not image.startswith(b'TRMRAM01') or image not in executable:
        raise ValueError(f'rebuild {binary} with the current {arch} guest image')
    pin = json.loads((ROOT / 'runtime-version.json').read_bytes())
    metadata = {
        'arch': arch, 'os': 'linux', 'binary_sha256': digest(executable),
        'guest_launcher_sha256': digest(GUEST_LAUNCHER),
        'guest_image_sha256': digest(image), 'runtime_revision': pin['revision'],
        'checkout': git('rev-parse', 'HEAD'),
        'modified': bool(git('status', '--porcelain', '--untracked-files=no')),
    }
    epoch = int(os.environ.get('SOURCE_DATE_EPOCH') or git('show', '-s', '--format=%ct', 'HEAD'))
    name = 'trames-run-linux-' + arch
    output.mkdir(parents=True, exist_ok=True)
    dest = output / (name + '.tar.gz')
    with tempfile.TemporaryDirectory(dir=output) as work:
        path = Path(work) / dest.name
        with path.open('wb') as f, gzip.GzipFile(filename='', mode='wb', fileobj=f, mtime=epoch) as gz:
            with tarfile.open(fileobj=gz, mode='w|') as tar:
                def add(file, data, mode=0o644):
                    info = tarfile.TarInfo(name + '/' + file)
                    info.mode, info.mtime, info.size = mode, epoch, len(data)
                    tar.addfile(info, io.BytesIO(data))

                add('bin/trames-run', executable, 0o755)
                add('bin/trames-run-guest', GUEST_LAUNCHER, 0o755)
                add('manifest.json', (json.dumps(metadata, indent=2) + '\n').encode())
                # Shared kernel design and historical evidence live in the
                # pinned repository. Keep their links useful outside Git.
                repo = pin['repository'].removesuffix('.git')
                docs = f"{repo}/blob/{pin['revision']}/docs/".encode()
                for file in FILES + sorted(git('ls-files', 'docs').splitlines()):
                    data = (ROOT / file).read_bytes()
                    if file.endswith('.md') and not file.startswith('runtime/'):
                        data = re.sub(rb'\]\((?:\.\./)*runtime/docs/', b'](' + docs, data)
                    add(file, data)
        checksum = digest(path.read_bytes()) + '  ' + dest.name + '\n'
        sidecar = Path(work) / (dest.name + '.sha256')
        sidecar.write_text(checksum)
        path.replace(dest)
        sidecar.replace(output / sidecar.name)
    print(checksum, end='')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, default=ROOT / 'target/release/trames-run')
    parser.add_argument('--output', type=Path, default=ROOT / 'target/dist')
    args = parser.parse_args()
    subprocess.run([sys.executable, ROOT / 'scripts/check-pin.py'], check=True)
    try:
        package(args.binary, args.output)
    except (OSError, ValueError) as error:
        parser.error(str(error))
