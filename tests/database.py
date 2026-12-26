#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise a local Python/SQLite bundle across process and backend changes."""
import argparse
import json
from pathlib import Path
import select
import sqlite3
import subprocess
import tempfile


APP = r"""
import errno
import mmap
import os
import sqlite3
import sys

role, count = sys.argv[1], int(sys.argv[2])
try:
    open('/opt/unexpected', 'wb')
except OSError as exc:
    assert exc.errno == errno.EROFS, exc
else:
    raise RuntimeError('application grant is writable')

f = open('/tmp/index', 'w+b' if role == 'writer' else 'r+b')
if role == 'writer':
    f.truncate(8192)
shared = mmap.mmap(f.fileno(), 8192, flags=mmap.MAP_SHARED)
if role == 'writer':
    shared[4094:4098] = b'init'
    os.fsync(f.fileno())
    directory = os.open('/tmp', os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)
else:
    assert shared[4094:4098] == b'init'
    shared[4094:4098] = b'exec'
    shared.flush()

db = sqlite3.connect('/tmp/db.sqlite', timeout=0.25)
if role == 'writer':
    assert os.getpid() == 1
    assert db.execute('pragma journal_mode=wal').fetchone()[0] == 'wal'
    db.execute('create table if not exists records (id integer primary key, data blob)')
    assert db.execute('select count(*) from records').fetchone() == (count - 128,)
    with db:
        db.executemany('insert into records values (?,?)',
                       [(i, bytes([i % 256]) * 1024) for i in range(count - 128, count)])
    db.execute("insert into records values (-1, 'pending')")
    print('pending', flush=True)
    assert input() == 'rollback'
    db.rollback()
    assert shared[4094:4098] == b'exec'
else:
    assert role == 'reader'
    assert db.execute('select count(*) from records').fetchone() == (count,)
    assert db.execute('select min(id), max(id) from records').fetchone() == (0, count - 1)
    try:
        db.execute('begin immediate')
    except sqlite3.OperationalError as exc:
        assert exc.sqlite_errorcode == sqlite3.SQLITE_BUSY, exc
    else:
        raise RuntimeError('second writer admitted')
    print('consistent')
db.close()
shared.close()
f.close()
"""


def check(args, bundle, backend, count):
    cli = [args.binary.resolve(), '--root', bundle/'state']
    command = [args.python, '-I', '-S', '-B', '/opt/db.py']
    cfg = json.loads((bundle/'config.json').read_bytes())
    cfg['process']['args'] = [*command, 'writer', str(count)]
    (bundle/'config.json').write_text(json.dumps(cfg))
    name = 'db-' + backend
    with subprocess.Popen([*cli, 'run', '--backend', backend, '--cpus', '2', '-b', bundle, name],
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
        try:
            if not select.select([proc.stdout], [], [], 25)[0] or proc.stdout.readline() != b'pending\n':
                raise RuntimeError('writer did not reach its open transaction')
            assert (bundle/'data/index').read_bytes()[4094:4098] == b'init', 'fsync'
            result = subprocess.check_output([*cli, 'exec', name, *command, 'reader', str(count)], timeout=25)
            if result != b'consistent\n':
                raise RuntimeError(result)
            assert (bundle/'data/index').read_bytes()[4094:4098] == b'exec', 'msync'
            proc.communicate(b'rollback\n', timeout=15)
            if proc.returncode:
                raise RuntimeError(('writer failed', proc.returncode))
        finally:
            if proc.poll() is None:
                subprocess.run([*cli, 'delete', '-f', name], timeout=10)
                proc.wait(timeout=10)
    db = sqlite3.connect((bundle/'data/db.sqlite').as_uri() + '?mode=ro', uri=True)
    try:
        assert db.execute('pragma integrity_check').fetchall() == [('ok',)]
        rows = list(db.execute('select id, data from records order by id'))
        assert rows == [(i, bytes([i % 256]) * 1024) for i in range(count)]
    finally:
        db.close()
    assert not (bundle/'app/unexpected').exists()
    assert not json.loads(subprocess.check_output([*cli, 'list', '-f', 'json'], timeout=10))
    print(backend, count, 'records, fsync, msync, WAL reader, second writer blocked, rollback and integrity OK', flush=True)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--binary', type=Path, required=True)
    p.add_argument('--rootfs', type=Path, required=True, help='trusted rootfs with Python 3.11+, sqlite3, /opt and /tmp')
    p.add_argument('--rootless', action='store_true', help='also request an explicit single-ID user namespace')
    p.add_argument('--python', default='/usr/bin/python3')
    args = p.parse_args()
    with tempfile.TemporaryDirectory(prefix='trames-database-') as folder:
        bundle = Path(folder)
        (bundle/'app').mkdir()
        (bundle/'data').mkdir()
        (bundle/'app/db.py').write_text(APP)
        mode = ['--rootless'] if args.rootless else []
        subprocess.run([args.binary.resolve(), 'spec', *mode, '-b', bundle], check=True)
        path = bundle/'config.json'
        cfg = json.loads(path.read_bytes())
        cfg['root'] = dict(path=str(args.rootfs.resolve()), readonly=True)
        cfg['mounts'] += [
            dict(type='bind', options=['bind', 'ro'], source=str(bundle/'app'), destination='/opt'),
            dict(type='bind', options=['bind', 'rw'], source=str(bundle/'data'), destination='/tmp'),
        ]
        path.write_text(json.dumps(cfg))
        for i, backend in enumerate(['hosted', 'guest', 'hosted'], start=1):
            check(args, bundle, backend, i * 128)


if __name__ == '__main__':
    main()
