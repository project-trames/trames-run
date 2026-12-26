#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise private Trames Ethernet, DNS and crash recovery with network.rs."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile
import time


def exercise(args, work, server, client):
    bundle = work / 'bundle'
    root = work / ('long-state-path-' * 9)
    log = work / 'sandbox.log'
    binary = args.binary.resolve()

    def run(*cmd, output=None, fails=False):
        result = subprocess.run([binary, '--root', root, *cmd], stdin=subprocess.DEVNULL,
                                stdout=output or subprocess.PIPE, timeout=25,
                                stderr=subprocess.STDOUT if output else subprocess.PIPE)
        if (result.returncode == 0) == fails:
            raise RuntimeError((cmd, result.returncode, result.stdout, result.stderr))
        return result.stdout

    def create(ident, mode, alias, segment='suite', service=False, fails=False):
        path = bundle / 'config.json'
        spec = json.loads((work / 'base.json').read_bytes())
        spec['process']['args'] = (['/tmp/service', 'v6' if args.ipv6 else 'v4']
                                   if service else ['/bin/sleep', '300'])
        path.write_text(json.dumps(spec))
        opts = ['--network', 'virtual', '--segment', segment]
        if alias is not None:
            opts += ['--alias', alias]
        with log.open('ab') as out:
            run('create', '-b', bundle, '--backend', mode, '--cpus', str(args.cpus),
                *opts, ident, output=out, fails=fails)
        if fails:
            assert not (root / ident).exists(), ident
            return None
        assert 'network' not in json.loads(run('state', ident))
        address = json.loads(run('network', '-f', 'json', ident))
        assert address['segment'] == segment
        assert address['name'].encode() in run('network', ident)
        return address

    def lookup(ident, name, expected='absent'):
        run('exec', ident, '/tmp/service', 'resolve', name, expected)

    try:
        # Pin node 2 first so that a server assigned node 3 cannot assume
        # the legacy single-endpoint address, MAC or DNS identity.
        app = create('app', client, 'App')
        assert app['name'] == 'app.trames' and app['ipv4'] == '10.0.0.2'
        run('start', 'app')
        db = create('db', server, 'db', service=True)
        assert db['ipv4'] == '10.0.0.3' and db['ipv6'] == 'fd00::3'
        create('conflict', client, 'DB', fails=True)
        other = create('other', server, 'DB', segment='isolated')
        assert other['ipv4'] == app['ipv4']
        run('start', 'other')
        lookup('other', 'db.trames', other['ipv4'])
        lookup('other', 'app.trames')
        lookup('app', 'env3.trames', db['ipv4'])
        run('delete', '-f', 'other')
        run('start', 'db')
        until = time.monotonic() + 8
        while b'ready\n' not in log.read_bytes():
            if time.monotonic() > until:
                raise RuntimeError('server did not bind')
            time.sleep(.02)
        address = db['ipv6' if args.ipv6 else 'ipv4']
        run('exec', 'app', '/tmp/service', 'client', 'db.trames', address)
        assert run('wait', 'db') == b'0\n'
        assert json.loads(run('network', '-f', 'json', 'db')) is None
        run('delete', 'db')
        lookup('app', 'db.trames')
        # A native sandbox crash leaves a stale socket inode. DNS must
        # drop the lease immediately and the next sandbox may reuse it.
        assert create('db', client, 'old')['ipv4'] == db['ipv4']
        lookup('app', 'old.trames', db['ipv4'])
        pid = json.loads(run('state', 'db'))['pid']
        os.kill(pid, signal.SIGKILL)
        run('wait', 'db', fails=True)
        lookup('app', 'old.trames')
        run('delete', '-f', 'db')
        fresh = create('db', server, None)
        assert fresh['name'] == 'env3.trames' and fresh['ipv4'] == db['ipv4']
        lookup('app', 'old.trames')
        lookup('app', 'env3.trames', fresh['ipv4'])
        assert len(json.loads(run('list', '-f', 'json'))) == 2
        # A failed reservation must not replace arbitrary state files.
        segment = root / '@segments' / 'suite'
        marker = segment / 'p4'
        marker.write_bytes(b'keep')
        create('conflict', client, None, fails=True)
        assert marker.read_bytes() == b'keep'
        marker.unlink()
        marker.symlink_to('id-3')
        create('conflict', client, None, fails=True)
        assert marker.is_symlink()
        marker.unlink()
        if not args.ipv6 and server == client == 'hosted':
            race = [f'join-{i}' for i in range(6)]

            def join(ident, alias):
                mode = 'guest' if int(ident[-1]) % 2 else 'hosted'
                return subprocess.run(
                    [binary, '--root', root, 'create', '-b', bundle, '--backend', mode,
                     '--cpus', '1', '--network', 'virtual', '--segment', 'race',
                     '--alias', alias, ident],
                    stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                    timeout=18).returncode

            for shared in [False, True]:
                try:
                    names = ['shared'] * len(race) if shared else race
                    with ThreadPoolExecutor(max_workers=len(race)) as pool:
                        codes = list(pool.map(join, race, names))
                    active = [ident for ident, rc in zip(race, codes) if rc == 0]
                    assert len(active) == (1 if shared else len(race)), codes
                    addresses = {json.loads(run('network', '-f', 'json', ident))['ipv4']
                                 for ident in active}
                    assert len(addresses) == len(active)
                    assert all((root / ident).exists() == (ident in active) for ident in race)
                finally:
                    for ident in race:
                        if (root / ident).exists():
                            run('delete', '-f', ident)
        print(client, '->', server, address, 'DNS, TCP x3, UDP x3, isolation and reuse OK', flush=True)
    except BaseException:
        print(log.read_text(errors='replace')[-2000:] if log.exists() else 'no log')
        raise
    finally:
        for ident in ['app', 'db', 'other', 'conflict']:
            if (root / ident).exists():
                run('delete', '-f', ident)
        log.unlink(missing_ok=True)


def main():
    p = argparse.ArgumentParser()
    p.add_argument('--binary', type=Path, required=True)
    p.add_argument('--rootfs', type=Path, required=True)
    p.add_argument('--service', type=Path, required=True)
    p.add_argument('--ipv6', action='store_true')
    p.add_argument('--cpus', type=int, default=2)
    p.add_argument('--server', choices=['guest', 'hosted'])
    p.add_argument('--client', choices=['guest', 'hosted'])
    args = p.parse_args()
    with tempfile.TemporaryDirectory(prefix='trames-segment-') as stage:
        work = Path(stage)
        bundle = work / 'bundle'
        shutil.copytree(args.rootfs, bundle / 'rootfs', symlinks=True)
        subprocess.run([args.binary.resolve(), 'spec', '-b', bundle], check=True)
        spec = json.loads((bundle / 'config.json').read_bytes())
        resolver = work / 'resolv.conf'
        resolver.write_text('nameserver 10.0.0.1\noptions timeout:1 attempts:1\n')
        for file, path in [(args.service.resolve(), '/tmp/service'), (resolver, '/etc/resolv.conf')]:
            spec['mounts'].append(dict(type='bind', options=['bind', 'ro'], source=str(file), destination=path))
        (work / 'base.json').write_text(json.dumps(spec))
        for server in ([args.server] if args.server else ['hosted', 'guest']):
            for client in ([args.client] if args.client else ['hosted', 'guest']):
                exercise(args, work, server, client)


if __name__ == '__main__':
    main()
