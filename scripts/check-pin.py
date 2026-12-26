#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check the declared, indexed and checked-out shared kernel identity."""
import json
from pathlib import Path
import subprocess

root = Path(__file__).resolve().parents[1]


def git(*args):
    return subprocess.check_output(['git', *args], cwd=root, text=True).strip()


pin = json.loads((root / 'runtime-version.json').read_bytes())
url = git('config', '-f', '.gitmodules', '--get', 'submodule.runtime.url')
index = git('ls-files', '--stage', '--', 'runtime').split()
actual = git('-C', 'runtime', 'rev-parse', 'HEAD')
if not (pin['repository'] == url and index[0] == '160000'
        and index[1] == actual == pin['revision']):
    raise SystemExit(f"Runtime mismatch: {url} index={index} checkout={actual} declared={pin}")
if git('-C', 'runtime', 'status', '--porcelain'):
    raise SystemExit('Dirty Runtime checkout')
print('Runtime pin verified:', actual)
