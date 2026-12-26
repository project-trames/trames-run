#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise the installed OCI CLI on a native Linux KVM host, without Docker."""
import argparse
import array
import concurrent.futures
import copy
import fcntl
import json
import os
from pathlib import Path
import select
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import termios
import time
import unittest


class Bundle(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.temp = tempfile.TemporaryDirectory(prefix='trames-oci-')
        cls.base = Path(cls.temp.name)
        cls.bundle = cls.base / 'alpine'
        cls.rootfs = cls.bundle / 'rootfs'
        cls.state = cls.base / 'private-state-with-a-long-path'
        shutil.copytree(options.rootfs, cls.rootfs, symlinks=True)
        cls.cli = [str(options.binary.resolve()), '--root', str(cls.state)]
        subprocess.run([*cls.cli, 'spec', '-b', cls.bundle], check=True)
        cls.config = cls.bundle / 'config.json'
        cls.template = json.loads(cls.config.read_bytes())
        cls.template['annotations'] = {'test.owner': 'bundle.py'}
        cls.template['process']['args'] = ['/bin/sh', '-ec', 'exit 37']

    @classmethod
    def tearDownClass(cls):
        cls.temp.cleanup()

    def setUp(self):
        self.name = '1' * 64
        self.spec = copy.deepcopy(self.template)
        self.pidfile = self.base / 'pid'
        self.log = self.base / 'output'
        self.opts = ['--backend', options.backend, '--cpus', str(options.cpus), '-b', self.bundle]
        self.save()

    def tearDown(self):
        if (self.state / self.name).exists():
            self.call('delete', '-f', self.name)

    def save(self, script=None):
        if script is not None:
            self.spec['process']['args'] = ['/bin/sh', '-ec', script]
        self.config.write_text(json.dumps(self.spec))

    def call(self, *args, code=0, data=b'', output=None):
        result = subprocess.run([*self.cli, *args], input=data, stdout=output or subprocess.PIPE,
                                stderr=output or subprocess.PIPE, timeout=15)
        if code is None:
            self.assertNotEqual(result.returncode, 0, args)
        else:
            self.assertEqual(result.returncode, code,
                             (args, result.stdout, result.stderr, self.log.read_bytes() if self.log.exists() else None))
        return result

    def create(self, *args, code=0):
        with self.log.open('wb') as output:
            return self.call('create', *self.opts, '--pid-file', self.pidfile,
                             *args, self.name, code=code, output=output)

    def state_is(self, status):
        info = json.loads(self.call('state', self.name).stdout)
        self.assertEqual(info['id'], self.name)
        self.assertEqual(info['bundle'], str(self.bundle))
        self.assertEqual(info['annotations'], self.spec['annotations'])
        self.assertEqual(info['status'], status)
        if status in ('running', 'created'):
            self.assertEqual(info['pid'], int(self.pidfile.read_text()))
        if status == 'stopped':
            self.assertNotIn('pid', info)
        return info

    def test_engine_backend_is_a_creation_default(self):
        prefix = ['--backend', options.backend]
        other = ['--backend', 'guest' if options.backend == 'hosted' else 'hosted']
        info = json.loads(self.call(*prefix, 'features').stdout)
        self.assertEqual(info['annotations']['org.trames.runtime.default'], options.backend)
        self.save('echo running; exec sleep 120')
        with self.log.open('wb') as output:
            self.call(*prefix, 'create', '-b', self.bundle, '--cpus', str(options.cpus),
                      '--pid-file', self.pidfile, self.name, output=output)
        saved = self.state / self.name / 'state.json'
        self.assertEqual(json.loads(saved.read_bytes())['backend'], options.backend)
        self.call(*other, 'start', self.name)
        self.assertEqual(json.loads(self.call(*other, 'state', self.name).stdout)['status'], 'running')
        echoed = self.call(*prefix, 'exec', self.name, '/bin/echo', 'create', 'run', '--backend')
        self.assertEqual(echoed.stdout, b'create run --backend\n')
        self.assertEqual(json.loads(saved.read_bytes())['backend'], options.backend)
        self.call(*other, 'delete', '-f', self.name)

    def test_features_and_runtime_hooks(self):
        features = json.loads(self.call('features').stdout)
        self.assertEqual(features['ociVersionMax'], '1.2.0')
        self.assertTrue(features['linux']['seccomp']['enabled'])
        self.assertFalse(features['linux']['apparmor']['enabled'])
        self.assertIn('SECCOMP_FILTER_FLAG_TSYNC', features['linux']['seccomp']['supportedFlags'])
        self.assertEqual(features['annotations']['org.trames.runtime.default'], 'hosted')
        self.assertIn('createContainer', features['hooks'])
        self.assertIn('startContainer', features['hooks'])
        log = self.base / 'hooks'
        log.write_text('')
        hooks = self.spec['hooks'] = {}
        for phase, names in [('prestart', ['early']), ('createRuntime', ['one', 'two']),
                             ('poststart', ['warn', 'started']), ('poststop', ['warn', 'gone'])]:
            self.assertIn(phase, features['hooks'])
            hooks[phase] = [{
                'path': '/bin/sh',
                'args': ['shell', '-ec',
                         'test "$0" = custom; test "$VALUE" = "a=b"; '
                         'if test "$1" = warn; then exit 14; fi; '
                         'printf "%s " "$1" >>"$2"; /bin/cat >>"$2"; '
                         'if test "$1" = gone; then test ! -d "$3"; fi',
                         'custom', name, str(log), str(self.state / self.name)],
                'env': ['VALUE=a=b'], 'timeout': 5
            } for name in names]
        self.spec['annotations']['large'] = 'x' * 131072
        self.save()
        self.create()
        state = self.state_is('created')
        self.assertFalse(set(state) & {'poststart', 'poststop', 'hooks'})
        pid = state['pid']
        self.config.write_text('{}')
        self.assertIn(b'warning: poststart[0]', self.call('start', self.name).stderr)
        self.assertEqual(self.call('wait', self.name).stdout, b'37\n')
        r = self.call('delete', self.name)
        self.assertIn(b'warning: poststop[0]', r.stderr)
        self.assertNotIn(b'warning: poststop[1]', r.stderr)
        self.call('delete', '-f', self.name)
        rows = [line.split(' ', 1) for line in log.read_text().splitlines()]
        self.assertEqual([k for k, _ in rows], ['early', 'one', 'two', 'started', 'gone'])
        for (k, raw), status in zip(rows, ['creating']*3 + ['running', 'stopped']):
            state = json.loads(raw)
            self.assertEqual(state['status'], status, k)
            self.assertEqual(state['id'], self.name)
            self.assertEqual(state['bundle'], str(self.bundle))
            self.assertEqual(state['annotations'], self.spec['annotations'])
            self.assertEqual(state.get('pid'), None if k == 'gone' else pid)

    def test_hook_failure_cleanup_and_timeout(self):
        marker = self.base / 'hook-failure'
        marker.write_text('')
        self.spec['hooks'] = {
            'createRuntime': [{'path': '/bin/sh', 'args': ['sh', '-c', 'exit 8']},
                              {'path': '/bin/sh', 'args': ['sh', '-c', 'echo bad >> "$0"', str(marker)]}],
            'poststop': [{'path': '/bin/sh', 'args': ['sh', '-c', 'echo stopped >> "$0"', str(marker)]}]
        }
        self.save()
        self.create(code=None)
        self.assertIn(b'createRuntime[0]', self.log.read_bytes())
        self.assertFalse((self.state / self.name).exists())
        self.spec['hooks']['createRuntime'][0].update(
            args=['sh', '-c', 'sleep 30 & wait'], timeout=1)
        self.save()
        start = time.monotonic()
        self.create(code=None)
        self.assertLess(time.monotonic() - start, 6)
        self.assertIn(b'timeout', self.log.read_bytes())
        self.assertEqual(marker.read_text(), 'stopped\nstopped\n')
        self.assertFalse((self.state / self.name).exists())

    def test_start_hooks_use_container_namespace(self):
        first = '/tmp/oci-hook-state'
        self.spec['hooks'] = {'startContainer': [
            {'path': '/bin/sh', 'args': ['sh', '-ec',
                'test "$VALUE" = "a b"; test -f /etc/alpine-release; '
                'cat > /tmp/oci-hook-state; echo "$VALUE" > /dev/shm/flag; echo hidden'],
             'env': ['PATH=/bin:/usr/bin', 'VALUE=a b'], 'timeout': 5},
            {'path': '/bin/sh', 'args': ['sh', '-ec',
                'test "$(cat /dev/shm/flag)" = "a b"; echo second >> /dev/shm/flag']}]}
        self.save('test "$$" = 1; cat /dev/shm/flag; cat; exit 37')
        payload = b'app\x00input\n'
        result = self.call('run', *self.opts, self.name, data=payload, code=37)
        state = json.loads((self.rootfs / first.lstrip('/')).read_bytes())
        self.assertEqual((state['id'], state['status']), (self.name, 'created'))
        self.assertEqual(result.stdout, b'a b\nsecond\n' + payload)
        self.assertEqual(result.stderr, b'')

    def test_start_hook_failure_and_timeout(self):
        marker = self.rootfs / 'tmp/never'
        for script in ('exit 6', 'sleep 30', 'while :; do :; done'):
            with self.subTest(script=script):
                self.spec['hooks'] = {'startContainer': [
                    {'path': '/bin/sh', 'args': ['sh', '-ec', script], 'timeout': 1}]}
                self.save('touch /tmp/never')
                self.create()
                self.state_is('created')
                start = time.monotonic()
                result = self.call('start', self.name, code=None)
                self.assertLess(time.monotonic() - start, 6)
                self.assertIn(b'startContainer[0]', result.stderr)
                if not script.startswith('exit'):
                    self.assertIn(b'timeout', result.stderr)
                self.assertFalse(marker.exists())
                self.state_is('stopped')
                self.call('delete', self.name)

    def test_create_hooks_before_pivot_and_start(self):
        root = self.rootfs
        exe = self.base / 'pinned-tool'
        shutil.copy2(root / 'bin/busybox', exe)
        mark = root / 'tmp/created-state'
        mark.unlink(missing_ok=True)
        init = root / 'tmp/started-state'
        init.unlink(missing_ok=True)
        hooks = self.spec['hooks'] = {}
        hooks['createContainer'] = [
            {'path': str(exe), 'args': ['sh', '-ec',
                'test -d /rootfs/dev/shm; test ! -f /etc/alpine-release; '
                'test -f /rootfs/etc/alpine-release; '
                'test "$VALUE" = one; /bin/cat > /rootfs/tmp/created-state; '
                'echo "$VALUE" > /rootfs/dev/shm/created'],
             'env': ['VALUE=one'], 'timeout': 5},
            {'path': str(exe), 'args': ['sh', '-ec',
                'test -s /rootfs/tmp/created-state; echo two >> /rootfs/dev/shm/created']}]
        hooks['startContainer'] = [
            {'path': '/bin/sh', 'args': ['sh', '-ec',
                'test ! -d /rootfs; test -s /dev/shm/created; '
                '/bin/cat > /tmp/started-state; echo three >>/dev/shm/created']}]
        self.save('test "$$" = 1; cat /dev/shm/created; exit 37')
        self.create()
        state = self.state_is('created')
        self.assertEqual(json.loads(mark.read_bytes()), dict(state, status='creating'))
        self.assertFalse(init.exists())
        exe.unlink()
        self.assertEqual(self.log.read_bytes(), b'')
        self.call('start', self.name)
        self.assertEqual(self.call('wait', self.name).stdout, b'37\n')
        self.assertEqual(self.log.read_bytes(), b'one\ntwo\nthree\n')
        self.assertEqual(json.loads(init.read_bytes()), state)
        self.call('delete', self.name)

    def test_create_hook_failure_and_early_delete(self):
        exe = self.rootfs / 'bin/busybox'
        marker = self.rootfs / 'tmp/create-never'
        self.spec['hooks'] = {'createContainer': [
            {'path': str(exe), 'args': ['sh', '-ec', 'exit 12']}]}
        self.save('touch /tmp/create-never')
        self.create(code=None)
        self.assertIn(b'createContainer[0]', self.log.read_bytes())
        self.assertFalse(marker.exists())
        self.assertFalse((self.state / self.name).exists())
        self.spec['hooks']['createContainer'][0]['args'][-1] = 'exit 0'
        self.save()
        self.create()
        self.state_is('created')
        self.call('kill', self.name, '0')
        self.call('kill', self.name, 'TERM')
        self.assertEqual(self.call('wait', self.name).stdout, b'143\n')
        self.call('delete', self.name)
        self.assertFalse(marker.exists())
        self.assertFalse((self.state / self.name).exists())

    def test_last_output_waits_for_reader(self):
        # Delay the last transport ACK until the original process is gone.
        # Both split output rings must wake the final drain without stdin,
        # another command or a periodic timer.
        for stream, other in [(1, 2), (2, 1)]:
            with self.subTest(stream=stream):
                self.save(f'printf ready >&{other}; printf late >&{stream}; exit 17')
                reader, writer = os.pipe()
                try:
                    n = fcntl.fcntl(writer, fcntl.F_GETPIPE_SZ)
                    self.assertEqual(os.write(writer, b'x'*n), n)
                    outputs = [writer, subprocess.PIPE] if stream == 1 else [subprocess.PIPE, writer]
                    p = subprocess.Popen([*self.cli, 'run', *self.opts, self.name],
                                         stdin=subprocess.DEVNULL, stdout=outputs[0], stderr=outputs[1])
                    os.close(writer)
                    writer = None
                    try:
                        ready = p.stderr if stream == 1 else p.stdout
                        self.assertTrue(select.select([ready], [], [], 5)[0])
                        self.assertEqual(ready.read(5), b'ready')
                        # The writer cannot deliver 'late' while the pipe is full.
                        with self.assertRaises(subprocess.TimeoutExpired):
                            p.wait(timeout=.12)
                        self.assertEqual(os.read(reader, n), b'x'*n)
                        self.assertEqual(p.wait(timeout=5), 17)
                        self.assertEqual(os.read(reader, 4), b'late')
                    finally:
                        if p.poll() is None:
                            if (self.state / self.name).exists():
                                self.call('delete', '-f', self.name)
                            p.terminate()
                            p.wait(timeout=5)
                        ready.close()
                finally:
                    if writer is not None:
                        os.close(writer)
                    os.close(reader)

    def test_rootless_generate_and_ingress(self):
        with tempfile.TemporaryDirectory(dir=self.base) as stage:
            self.call('spec', '--rootless', '--bundle', stage)
            self.spec = json.loads((Path(stage)/'config.json').read_bytes())
        self.spec['annotations'] = self.template['annotations']
        linux = self.spec['linux']
        for field, owner in [('uidMappings', os.getuid()), ('gidMappings', os.getgid())]:
            self.assertEqual(linux[field], [{'containerID':0, 'hostID':owner, 'size':1}])
        # Like runc spec --rootless. Resolve this pseudo-filesystem within the sandbox.
        self.spec['mounts'][-1] = {
            'destination':'/sys', 'source':'/sys', 'type':'none',
            'options':['rbind','nosuid','nodev','noexec','ro']}
        self.save('id -u; id -g; stat -c "%u:%g" / /bin/busybox; '
                  'cat /proc/self/uid_map /proc/self/gid_map; '
                  'grep " /sys sysfs " /proc/mounts >/dev/null; '
                  'printf mapped >/tmp/inside; cat /tmp/inside')
        out = self.call('run', *self.opts, self.name).stdout.splitlines()
        self.assertEqual(out[:4], [b'0',b'0',b'0:0',b'0:0'])
        self.assertEqual(out[4].split(), [b'0', str(os.getuid()).encode(), b'1'])
        self.assertEqual(out[5].split(), [b'0', str(os.getgid()).encode(), b'1'])
        self.assertEqual(out[6], b'mapped')
        self.assertEqual((self.rootfs/'tmp/inside').stat().st_uid, os.getuid())

    def test_multirange_and_exec_identities(self):
        linux = self.spec['linux']
        linux['namespaces'].append({'type':'user'})
        linux['uidMappings'] = [{'containerID':0,'hostID':os.getuid(),'size':1},
                                {'containerID':50,'hostID':150000,'size':20}]
        linux['gidMappings'] = [{'containerID':0,'hostID':os.getgid(),'size':1},
                                {'containerID':50,'hostID':250000,'size':20}]
        self.spec['process']['user'] = {'uid':51,'gid':54,'additionalGids':[56]}
        shm = next(m for m in self.spec['mounts'] if m['destination'] == '/dev/shm')
        shm['options'].extend(['uid=55','gid=56'])
        self.save('id -u; id -g; id -G; stat -c "%u:%g" / /dev/shm; '
                  'printf data >/dev/shm/user; stat -c "%u:%g" /dev/shm/user')
        out = self.call('run', *self.opts, self.name).stdout.splitlines()
        self.assertEqual(out, [b'51', b'54', b'54 56',b'0:0', b'55:56', b'51:54'])
        self.spec['process']['user'] = {'uid':0,'gid':0}
        self.save('/bin/sleep 45')
        self.create()
        self.call('start', self.name)
        out = self.call('exec','-u','51:56',self.name,'/bin/sh','-ec','id -u; id -g').stdout
        self.assertEqual(out,b'51\n56\n')
        self.call('exec','-u','71:56',self.name,'/bin/true',code=None)
        self.call('exec','-u','51:72',self.name,'/bin/true',code=None)
        child = copy.deepcopy(self.spec['process'])
        child.update(user={'uid':55,'gid':56,'additionalGids':[60]},args=['/usr/bin/id','-G'])
        process = self.base/'mapped-process.json'
        process.write_text(json.dumps(child))
        args = ['exec','--process',process,self.name]
        self.assertEqual(self.call(*args).stdout,b'56 60\n')
        child['user']['additionalGids'].append(2)
        process.write_text(json.dumps(child))
        self.call(*args, code=None)
        self.state_is('running')

    def test_user_map_rejections_at_create(self):
        linux = self.spec['linux']
        root = {'containerID':0, 'hostID':os.getuid(), 'size':1}
        linux['namespaces'].append({'type':'user'})
        linux['gidMappings'] = [{'containerID':0, 'hostID':os.getgid(), 'size':1}]
        for uids in ([], [root,root], [root,dict(root,containerID=1)],
                     [dict(root,containerID=i,hostID=i) for i in range(341)],
                     [dict(root,containerID=i,hostID=i+1000000000) for i in range(340)]):
            linux['uidMappings'] = uids
            self.save()
            self.create(code=None)
            self.assertFalse((self.state/self.name).exists())
        linux['uidMappings'] = [root]
        linux['devices'] = [dict(path='/dev/my-null', type='c', major=1,minor=3,gid=1)]
        self.save()
        self.create(code=None)
        self.assertFalse((self.state/self.name).exists())

    def test_original_task_inspection_without_procfs(self):
        self.spec['mounts'] = [m for m in self.spec['mounts'] if m['destination'] != '/proc']
        linux = self.spec['linux']
        linux['namespaces'].append({'type':'user'})
        linux['uidMappings'] = [{'containerID':0,'hostID':os.getuid(),'size':1},
                                {'containerID':50,'hostID':150000,'size':10}]
        linux['gidMappings'] = [{'containerID':0,'hostID':os.getgid(),'size':1},
                                {'containerID':50,'hostID':250000,'size':10}]
        linux['resources'] = {'memory':{'limit':256*1024*1024}}
        self.spec['process']['args'] = ['/bin/sleep','60']
        self.save()
        self.create()
        for command in ['ps','stats']:
            self.call(command, self.name, code=None)
        self.call('start', self.name)

        def query(command):
            return json.loads(self.call(command, '-f', 'json', self.name).stdout)

        # Each read must observe the same original workload. No ps process.
        for _ in range(3):
            self.assertEqual(query('ps'), [1])
        first = query('stats')
        self.assertEqual(first['processes'], 1)
        self.assertEqual(first['threads'], 1)
        self.assertEqual(first['cpus'], options.cpus)
        self.assertGreater(first['resident_bytes'], 0)
        self.assertEqual(first['memory_limit'], 256*1024*1024)
        # A detached command keeps its caller-provided output descriptors.
        with self.log.open('ab') as log:
            self.call('exec', '-d', '-u', '51:54', self.name, '/bin/sleep', '45', output=log)
        pids = query('ps')
        self.assertEqual(len(pids), 2)
        self.assertEqual(pids[0], 1)
        rows = self.call('ps', self.name).stdout.decode().splitlines()
        self.assertEqual(len(rows), 3, rows)
        user = rows[2].split()
        self.assertEqual(user[0], str(pids[1]))
        self.assertEqual(user[1:5], ['0','51','54','1'], rows)
        self.assertIn('sleep', rows[2])
        second = query('stats')
        self.assertEqual(second['processes'], 2)
        self.assertGreater(second['resident_bytes'], first['resident_bytes'])
        self.assertGreaterEqual(second['uptime_ms'], first['uptime_ms'])
        self.assertGreaterEqual(second['cpu_ms'], first['cpu_ms'])
        self.assertIn(b'RESIDENT_BYTES', self.call('stats', self.name).stdout)
        self.call('pause', self.name)
        for command in ['ps','stats']:
            self.call(command, self.name, code=None)
        self.call('resume', self.name)
        self.assertEqual(query('ps'), pids)
        self.call('kill', self.name, 'KILL')
        self.call('wait', self.name)
        self.call('stats', self.name, code=None)

    def test_signal_all_before_start(self):
        self.save('echo should-never-run')
        self.create()
        self.call('kill', '-a', self.name, '0')
        self.call('kill', '--all', self.name, 'CONT')
        self.state_is('created')
        self.call('kill', '--all', self.name, 'TERM')
        self.assertEqual(self.call('wait', self.name).stdout, b'143\n')
        self.assertEqual(self.log.read_bytes(), b'')
        self.state_is('stopped')

    def test_signal_all_reaches_separate_exec_groups(self):
        # Each shell installs its own handlers. The sleep children may
        # also receive a broadcast, independently of their shell.
        def script(label):
            return (f'trap "echo {label} >>/tmp/got-usr" USR1; '
                    f'trap "echo {label} >>/tmp/got-term" TERM; '
                    f'echo ready >/tmp/{label}.up; '
                    'while :; do sleep 0.1 || :; done')

        def wait_for(path, labels):
            limit = time.monotonic()+6
            while True:
                data = path.read_text().splitlines() if path.is_file() else []
                if sorted(data) == sorted(labels):
                    return
                if time.monotonic() > limit:
                    self.fail((path, data, labels, self.log.read_bytes()[-400:]))
                time.sleep(.01)

        folder = self.rootfs/'tmp'
        for name in ['got-usr', 'got-term', 'init.up', 'a.up', 'b.up']:
            (folder/name).unlink(missing_ok=True)
        self.save(script('init'))
        self.create()
        self.call('start', self.name)
        labels = ['init', 'a', 'b']
        with self.log.open('ab') as output:
            for label in labels[1:]:
                self.call('exec', '-d', self.name, '/bin/sh', '-ec', script(label), output=output)
        for name in labels:
            wait_for(folder/(name+'.up'), ['ready'])
        self.call('kill', '--all', self.name, '0')
        self.call('kill', self.name, 'USR1')
        wait_for(folder/'got-usr', ['init'])
        self.call('kill', '-a', self.name, 'SIGUSR1')
        wait_for(folder/'got-usr', ['init', *labels])
        self.call('kill', '--all', self.name, 'TERM')
        wait_for(folder/'got-term', labels)
        self.call('kill', '--all', self.name, 'KILL')
        self.assertEqual(self.call('wait', self.name).stdout, b'137\n')

    def test_snapshot_and_last_status(self):
        self.save('echo "started $$"; exit 37')
        self.create()
        self.state_is('created')
        self.assertEqual(self.log.read_bytes(), b'')
        self.call('delete', self.name, code=None)
        self.call('kill', self.name, '0')
        self.config.write_text('invalid')
        self.call('start', self.name)
        self.assertEqual(self.call('wait', self.name).stdout, b'37\n')
        self.state_is('stopped')
        self.assertEqual(self.log.read_bytes(), b'started 1\n')
        self.call('start', self.name, code=None)
        self.call('kill', self.name, 'KILL', code=None)
        self.call('delete', self.name)
        self.assertEqual(json.loads(self.call('list', '-f', 'json').stdout), [])

    def test_real_process_and_binary_streams(self):
        self.spec['process']['env'] = ['PATH=/bin:/usr/bin', 'LANG=C', 'X=a b=c']
        self.spec['process']['cwd'] = '/tmp'
        self.spec['process']['args'] = ['sh','-ec',
            'test "$X" = "a b=c"; test "$1" = ""; test "$2" = "c d"; '
            'test "$$" = 1; test "$PWD" = /tmp; cat; echo independent >&2; exit 19',
            'literal', '', 'c d']
        self.save()
        payload = bytes(range(256)) * 1024
        r = self.call('run', *self.opts, self.name, data=payload, code=19)
        self.assertEqual((r.stdout, r.stderr), (payload, b'independent\n'))
        self.assertFalse((self.state / self.name).exists())
        self.spec['process'].update(args=['/usr/bin/env'], env=[])
        self.save()
        self.assertEqual(self.call('run', *self.opts, self.name).stdout, b'')

    def test_path_script(self):
        program = self.rootfs / 'usr/bin/script-test'
        program.write_text('#!/bin/sh\necho "script: $1"\n')
        program.chmod(0o755)
        self.spec['process']['args'] = ['script-test', 'a b']
        self.save()
        self.assertEqual(self.call('run', *self.opts, self.name).stdout, b'script: a b\n')

    def test_control_while_blocked(self):
        # Start reports admission. Neither that ACK nor another process's
        # exit orders the shell's successful trap installation and file write.
        (self.rootfs/'tmp/ready').unlink(missing_ok=True)
        self.save('trap "exit 42" TERM; touch /tmp/ready; printf R; while :; do sleep 0.1; done')
        reader, writer = os.pipe()
        self.addCleanup(os.close, reader)
        with os.fdopen(writer, 'wb') as output:
            self.call('create', *self.opts, '--pid-file', self.pidfile, self.name, output=output)
        self.call('start', self.name)
        self.state_is('running')
        self.call('start', self.name, code=None)
        self.assertTrue(select.select([reader], [], [], 5)[0])
        self.assertEqual(os.read(reader, 1), b'R')
        data = bytes(range(256)) * 512
        r = self.call('exec', '--cwd=/tmp', '-e', 'X=a b', self.name, '/bin/sh', '-ec',
                      'test "$X" = "a b"; test "$PWD" = /tmp; cat; echo done >&2; exit 17',
                      data=data, code=17)
        self.assertEqual((r.stdout, r.stderr), (data, b'done\n'))
        self.assertTrue((self.rootfs / 'tmp/ready').exists())
        self.call('pause', self.name)
        self.state_is('paused')
        self.call('pause', self.name, code=None)
        self.call('exec', self.name, 'true', code=None)
        self.call('resume', self.name)
        self.call('kill', self.name, 'SIGTERM')
        self.assertEqual(self.call('wait', self.name).stdout, b'42\n')
        self.state_is('stopped')

    def test_exec_is_reaped_without_workload_wait(self):
        # PID 1 deliberately never calls wait. One additional task fits.
        self.spec['linux']['resources'] = {'pids': {'limit': 2}}
        self.spec['process']['args'] = ['/bin/sleep', '90']
        self.save()
        self.create()
        self.call('start', self.name)
        command = ['/bin/sh', '-ec', 'echo "$PPID"; exit 23']
        path = self.base / 'outside.json'
        path.write_text(json.dumps(dict(self.spec['process'], args=command)))
        for args in [(self.name, *command), ('-u', '0:0', self.name, *command),
                     ('--process', path, self.name)]:
            result = self.call('exec', *args, code=23)
            self.assertEqual(result.stdout, b'0\n')
            self.assertEqual(json.loads(self.call('ps','-f','json',self.name).stdout), [1])
        self.call('exec', self.name, '/bin/sh', '-c', 'kill -TERM $$', code=143)
        for _ in range(12):
            self.call('exec', self.name, '/bin/true')
        self.assertEqual(json.loads(self.call('ps','-f','json',self.name).stdout), [1])
        stats = json.loads(self.call('stats','-f','json',self.name).stdout)
        self.assertEqual((stats['processes'], stats['threads']), (1, 1))

    def test_exec_children_keep_their_guest_wait_status(self):
        self.spec['process']['args'] = ['/bin/sleep', '90']
        self.save()
        self.create()
        self.call('start', self.name)
        # Only the outer command belongs to the external caller.
        command = '(exit 31) & child=$!; wait "$child"; echo "$?"; exit 19'
        result = self.call('exec', self.name, '/bin/sh', '-c', command, code=19)
        self.assertEqual(result.stdout, b'31\n')
        with self.log.open('ab') as log:
            self.call('exec', '-d', self.name, '/bin/sh', '-ec',
                      'echo done >/tmp/exec-finished', output=log)
        deadline = time.monotonic() + 5
        while True:
            pids = json.loads(self.call('ps','-f','json',self.name).stdout)
            if pids == [1] and (self.rootfs / 'tmp/exec-finished').exists():
                break
            self.assertLess(time.monotonic(), deadline, pids)
            time.sleep(.02)

    def test_exec_process_attributes_and_failed_admission(self):
        self.spec['process']['env'].append('INIT_ONLY=secret')
        self.save('/bin/sleep 30')
        self.create()
        self.call('start', self.name)
        path = self.base / 'process.json'
        command = {'args':['/bin/sh','-ec',
            'test -z "$INIT_ONLY"; test "$EXACT" = "a=b"; test "$PWD" = /tmp; '
            'id; ulimit -Sn; ulimit -Hn; cat /proc/self/oom_score_adj; umask; exit 23'],
            'env':['EXACT=a=b','PATH=/bin:/usr/bin'], 'cwd':'/tmp',
            'user':{'uid':3211,'gid':1123,'additionalGids':[2,11],'umask':63},
            'noNewPrivileges':True, 'oomScoreAdj':243,
            'rlimits':[{'type':'RLIMIT_NOFILE','soft':27,'hard':53}]}
        path.write_text(json.dumps(command))
        result = self.call('exec', '--process', path, self.name, code=23)
        self.assertIn(b'uid=3211', result.stdout)
        self.assertIn(b'gid=1123', result.stdout)
        self.assertIn(b'groups=2', result.stdout)
        self.assertEqual(result.stdout.splitlines()[-4:], [b'27', b'53', b'243', b'0077'])
        preserved = self.call('exec', self.name, '/bin/sh', '-ec',
                              'test "$INIT_ONLY" = secret; test "$PWD" = /; id -u; ulimit -Sn')
        self.assertEqual(preserved.stdout.splitlines()[0], b'0')
        self.assertNotEqual(preserved.stdout.splitlines()[1], b'27')
        numeric = self.call('exec', '-u', '1111:2222', self.name, '/usr/bin/id')
        self.assertIn(b'uid=1111 gid=2222', numeric.stdout)
        self.call('exec', '-u', '1111:2222', '--cwd', '/root', self.name,
                  '/bin/true', code=126)
        pidfile = self.base / 'missing-exec.pid'
        self.call('exec', '--pid-file', pidfile, self.name, '/absent', code=127)
        self.assertFalse(pidfile.exists())
        command['args'] = ['/absent']
        path.write_text(json.dumps(command))
        self.call('exec','--detach','--pid-file',pidfile,'--process',path,self.name,code=None)
        self.assertFalse(pidfile.exists())
        self.state_is('running')
        self.call('kill', self.name, 'KILL')
        self.assertEqual(self.call('wait', self.name).stdout, b'137\n')

    def test_detached_exec_terminal(self):
        self.spec['linux']['resources'] = {'devices': [{'allow':False, 'access':'rwm'}]}
        self.save('/bin/sleep 30')
        self.create()
        self.call('start', self.name)
        pidfile = self.base / 'exec.pid'
        path = str(self.base / 'exec-console.sock')
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener:
            listener.settimeout(5)
            listener.bind(path)
            listener.listen()
            process = self.base / 'tty-exec.json'
            p = copy.deepcopy(self.spec['process'])
            p['args'] = ['/bin/sh', '-ec', 'test -t 0; test -t 1; test -t 2; '
                         'if (exec 4<>/dev/ptmx); then exit 51; fi; '
                         'read x; echo "reply-$x"']
            process.write_text(json.dumps(p))
            self.call('exec', '--tty', '--process', process, self.name, code=None)
            p['terminal'] = True
            process.write_text(json.dumps(p))
            self.call('exec', '-d', '--tty', '--console-socket', path, '--pid-file', pidfile,
                      '--process', process, self.name)
            peer, _ = listener.accept()
            with peer:
                _, ancillary, _, _ = peer.recvmsg(256, socket.CMSG_SPACE(4))
            self.assertEqual(ancillary[0][:2], (socket.SOL_SOCKET, socket.SCM_RIGHTS))
            master = struct.unpack('i', ancillary[0][2][:4])[0]
        pid = int(pidfile.read_text())
        self.assertNotEqual(pid, int(self.pidfile.read_text()))
        watcher = os.pidfd_open(pid)
        try:
            os.write(master,b'hello\n')
            self.assertTrue(select.select([watcher],[],[],6)[0])
            self.assertIn(b'reply-hello', os.read(master,4096))
            self.state_is('running')
        finally:
            os.close(watcher)
            os.close(master)

    def test_foreground_signals(self):
        self.save('trap "exit 43" TERM; echo ready; while :; do sleep 0.1; done')
        with subprocess.Popen([*self.cli, 'run', *self.opts, self.name],
                              stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as p:
            try:
                self.assertTrue(select.select([p.stdout], [], [], 5)[0])
                self.assertEqual(p.stdout.readline(), b'ready\n')
                p.send_signal(signal.SIGTERM)
                self.assertEqual(p.wait(timeout=5), 43)
            finally:
                if p.poll() is None:
                    p.kill()

    def test_invalid_and_missing_process(self):
        self.call('create', *self.opts, '../invalid', code=None)
        self.spec['linux']['namespaces'].append({'type':'pid'})
        self.save()
        self.create(code=None)
        self.assertFalse((self.state / self.name).exists())
        self.spec = copy.deepcopy(self.template)
        self.spec.pop('process')
        self.save()
        self.create()
        self.call('start', self.name, code=None)
        self.call('wait', self.name)
        self.state_is('stopped')
        self.call('delete', self.name)
        self.spec = copy.deepcopy(self.template)
        self.spec['process']['args'] = ['/does/not/exist']
        self.save()
        bad_pid = self.base / 'failed.pid'
        self.call('run', *self.opts, '--pid-file', bad_pid, self.name, code=None)
        self.assertFalse(bad_pid.exists())
        self.assertFalse((self.state / self.name).exists())

    def test_interrupted_state_publication(self):
        path = self.state / self.name
        path.mkdir(mode=0o700, parents=True)
        (path / '.trames-123.tmp').write_bytes(b'partial')
        self.call('delete', '-f', self.name)
        self.assertFalse(path.exists())
        self.create()
        (path / '.trames-456.tmp').write_bytes(b'partial')
        self.call('delete', '-f', self.name)
        self.assertFalse(path.exists())
        self.call('run', *self.opts, self.name, code=37)

    def test_duplicate_create_and_crash(self):
        def once(_):
            return subprocess.run([*self.cli, 'create', *self.opts, '--pid-file', self.pidfile, self.name],
                                  stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                  stderr=subprocess.DEVNULL, timeout=10).returncode
        with concurrent.futures.ThreadPoolExecutor(max_workers=6) as pool:
            codes = list(pool.map(once, range(6)))
        self.assertEqual(codes.count(0), 1, codes)
        pid = self.state_is('created')['pid']
        with open('/proc/%d/status' % pid, encoding='utf-8') as f:
            status = f.read()
            self.assertIn('NoNewPrivs:\t1', status)
            self.assertIn(f'Uid:\t{os.getuid()}\t', status)
        fd = os.pidfd_open(pid)
        try:
            signal.pidfd_send_signal(fd, signal.SIGKILL)
            self.assertTrue(select.select([fd], [], [], 5)[0])
        finally:
            os.close(fd)
        self.state_is('stopped')
        self.call('delete', self.name)
        self.create()
        self.call('delete', '--force', self.name)
        self.call('delete', '--force', self.name)

    def test_guest_credentials(self):
        self.spec['process']['user'] = {'uid':3211, 'gid':1123, 'additionalGids':[2,11], 'umask':63}
        self.save('id; umask; grep -E "^(CapEff|NoNewPrivs)" /proc/self/status')
        r = self.call('run', *self.opts, self.name)
        for expected in (b'uid=3211', b'gid=1123', b'groups=2', b'11(', b'0077',
                         b'NoNewPrivs:\t1', b'CapEff:\t0000000000000000'):
            self.assertIn(expected, r.stdout)

    def mount_controls(self):
        self.spec['mounts'].append({'source':'cgroup','type':'cgroup2',
                                    'destination':'/sys/fs/cgroup','options':['ro','nodev','nosuid']})

    def test_doctor_and_guest_capacity(self):
        root = self.base / 'unused-state-dir'
        result = subprocess.run([str(options.binary.resolve()), '--root', str(root),
                                 'doctor', '-f', 'json'], capture_output=True, timeout=10)
        self.assertEqual(result.returncode, 0, (result.stdout, result.stderr))
        info = json.loads(result.stdout)
        self.assertTrue(info['ok'])
        self.assertEqual(info['uid'], os.geteuid())
        self.assertEqual(info['arch'], {'x86_64':'amd64','aarch64':'aarch64'}[os.uname().machine])
        self.assertEqual(info['page_size'], 4096)
        self.assertEqual(info['kvm_api'], 12)
        self.assertGreaterEqual(info['guest_max_cpus'], 1)
        self.assertGreater(info['guest_memory_bytes'], 0)
        self.assertEqual(set(info['checks']), {'kvm','guest_image','openat2','pidfd_open',
                                               'procfs','close_range_cloexec'})
        self.assertTrue(all(error is None for error in info['checks'].values()))
        self.assertFalse(root.exists())
        self.assertIn(b'Guest image', self.call('doctor').stdout)
        self.call('create', '--backend', 'guest', '--cpus', str(info['guest_max_cpus']+1),
                  '-b', self.bundle, self.name, code=None)
        self.assertFalse((self.state/self.name).exists())

    def test_cpuset_uses_active_slots(self):
        self.mount_controls()
        # The final slot can be different from the boot CPU and image capacity.
        cpu = str(options.cpus-1)
        self.spec['linux']['resources'] = {'cpu':{'cpus':cpu, 'mems':'0', 'quota':50000}}
        self.save('cat /sys/fs/cgroup/cpuset.cpus /sys/fs/cgroup/cpuset.cpus.effective; '
                  'grep Cpus_allowed_list /proc/self/status; nproc')
        result = self.call('run', *self.opts, self.name)
        self.assertEqual(result.stdout.decode().splitlines(), [cpu, cpu, 'Cpus_allowed_list:\t'+cpu, '1'])
        self.spec['linux']['resources']['cpu']['cpus'] = str(options.cpus)
        self.save()
        self.create(code=None)
        self.assertFalse((self.state/self.name).exists())

    def test_placement_across_hooks_and_exec(self):
        self.mount_controls()
        cpu = '1,3' if options.cpus >= 4 else str(options.cpus-1)
        self.spec['linux']['resources'] = {'unified':{
            'cpuset.cpus':cpu, 'memory.max':'128M', 'pids.max':'8'}}
        def probe(prefix=''):
            return (f'/bin/grep Cpus_allowed_list {prefix}/proc/self/status; '
                    f'/bin/cat {prefix}/sys/devices/system/cpu/online; '
                    f'/bin/grep MemTotal {prefix}/proc/meminfo; '
                    f'/bin/cat {prefix}/sys/fs/cgroup/cpuset.cpus.effective')
        self.spec['hooks'] = {
            'createContainer':[{'path':str(self.rootfs/'bin/busybox'), 'timeout':5, 'args':[
                'sh', '-ec', '{ '+probe('/rootfs')+'; } >/rootfs/dev/shm/created']}],
            'startContainer':[{'path':'/bin/sh', 'timeout':5, 'args':[
                'sh', '-ec', '{ '+probe()+'; } >/dev/shm/started']}]}
        self.save('{ '+probe()+'; } >/dev/shm/init.tmp; mv /dev/shm/init.tmp /dev/shm/init; exec sleep 30')
        self.create()
        self.call('start', self.name)
        cmd = ('for i in $(seq 1 100); do test ! -s /dev/shm/init || break; sleep 0.01; done; '
               'cat /dev/shm/created /dev/shm/started /dev/shm/init; '+probe())
        lines = self.call('exec', self.name, '/bin/sh', '-ec', cmd).stdout.decode().splitlines()
        self.assertEqual(len(lines), 16, lines)
        for n in range(0,16,4):
            self.assertEqual(lines[n], 'Cpus_allowed_list:\t'+cpu, lines)
            self.assertEqual(lines[n+1], '0' if options.cpus==1 else f'0-{options.cpus-1}', lines)
            self.assertIn('131072 kB', lines[n+2], lines)
            self.assertEqual(lines[n+3], cpu, lines)
        self.call('kill', self.name, 'KILL')
        self.assertEqual(self.call('wait', self.name).stdout, b'137\n')

    def test_pid_limit_after_short_hooks(self):
        self.spec['linux']['resources'] = {'pids':{'limit':1}}
        self.spec['hooks'] = {
            'createContainer':[{'path':str(self.rootfs/'bin/busybox'), 'args':['true']}],
            'startContainer':[{'path':'/bin/true'}, {'path':'/bin/true'}]}
        self.spec['process']['args'] = ['/bin/sleep','30']
        self.save()
        self.create()
        self.call('start', self.name)
        self.call('exec', self.name, '/bin/true', code=None)
        self.assertEqual(json.loads(self.call('ps','-f','json',self.name).stdout), [1])
        self.call('kill', self.name, 'KILL')
        self.assertEqual(self.call('wait', self.name).stdout, b'137\n')

    def test_virtual_io_controller(self):
        self.mount_controls()
        self.spec['linux']['resources'] = {'unified':{
            'io.max':'253:1 rbps=2097152 wiops=120\n 253:1 wbps=1048576'}}
        self.save('cat /sys/fs/cgroup/io.max')
        expected = b'253:1 rbps=2097152 wbps=1048576 riops=max wiops=120\n'
        self.assertEqual(self.call('run', *self.opts, self.name).stdout, expected)
        self.spec['linux']['resources']['unified']['io.max'] += '\n 253:2 wiops=3'
        self.save()
        self.create(code=None)
        self.assertFalse((self.state/self.name).exists())

    def test_unified_controller_admission(self):
        self.mount_controls()
        mask = '0' if options.cpus == 1 else f'0-{options.cpus-1}'
        self.spec['linux']['cgroupsPath'] = '/engine/demo/leaf'
        self.spec['linux']['resources'] = {
            'unified': {'cpu.max':'75000 100000','cpu.weight':'230','cpuset.cpus':mask,
                        'memory.max':'134217729','memory.high':'96M','memory.oom.group':'1',
                        'pids.max':'9','cgroup.max.depth':'6'}}
        self.save('cd /sys/fs/cgroup; cat cpu.max cpu.weight cpuset.cpus.effective '
                  'memory.max memory.high memory.oom.group pids.max cgroup.max.depth; '
                  'grep MemTotal /proc/meminfo; cat /proc/self/cgroup')
        result = self.call('run', *self.opts, self.name)
        lines = result.stdout.decode().splitlines()
        self.assertEqual(lines[:8], ['75000 100000','230',mask,'134217728','100663296','1','9','6'])
        self.assertIn('131072 kB', lines[8])
        self.assertEqual(lines[9], '0::/')
        self.spec['process']['args'] = ['/bin/sleep', '30']
        self.spec['linux']['resources']['unified']['pids.max'] = '1'
        self.save()
        self.create()
        self.call('start', self.name)
        self.assertEqual(json.loads(self.call('stats','-f','json',self.name).stdout)['memory_limit'], 128*1024*1024)
        self.call('exec', self.name, '/bin/true', code=None)
        self.assertEqual(json.loads(self.call('ps','-f','json',self.name).stdout), [1])
        self.call('kill', self.name, 'KILL')
        self.assertEqual(self.call('wait', self.name).stdout, b'137\n')

    def test_unified_failure_rollback(self):
        for name, value in [('cpuset.cpus',str(options.cpus)), ('cpuset.mems','1'),
                            ('cpu.weight','10001'), ('cpu.max','0 1'), ('memory.max','1'),
                            ('pids.max','0'), ('unknown.max','5'), ('cpu.invalid','5'),
                            ('cpu.stat','1'), ('cgroup.procs','0'), ('../cpu.max','max')]:
            with self.subTest(name=name):
                self.spec['linux']['resources'] = {'unified':{name:value}}
                self.save()
                self.create(code=None)
                self.assertFalse((self.state/self.name).exists())
        self.spec['linux']['resources'] = {'unified':{'pids.max':'16','memory.max':'max'}}
        self.save('echo ok')
        self.assertEqual(self.call('run', *self.opts, self.name).stdout, b'ok\n')

    def test_guest_limits(self):
        self.spec['linux']['resources'] = {
            'pids': {'limit':2}, 'memory': {'limit':67108864},
            'cpu': {'quota':50000,'period':100000}}
        self.save('cat /proc/self/cgroup; grep MemTotal /proc/meminfo; sleep 2 & echo child; /bin/true; echo unexpected')
        r = self.call('run', *self.opts, self.name, code=None)
        self.assertIn(b'65536 kB', r.stdout)
        self.assertIn(b'child', r.stdout)
        self.assertNotIn(b'unexpected', r.stdout)
        self.assertIn(b'fork', r.stderr)

    def test_initial_filter_sysctls_and_private_cgroup(self):
        self.spec['process']['oomScoreAdj'] = 234
        self.spec['process']['rlimits'] = [{'type':'RLIMIT_NPROC', 'soft':4194304, 'hard':4194304}]
        self.spec['linux'].update(
            sysctl={'net.ipv4.ip_unprivileged_port_start':'0', 'net.ipv4.ping_group_range':'0 2147483647'},
            cgroupsPath='/engines/test/leaf',
            resources={'pids': {'limit':32}, 'cpu':{'shares':1024, 'quota':50000, 'period':100000}},
            seccomp={
                'defaultAction':'SCMP_ACT_ALLOW', 'syscalls':[
                    {'names':[name], 'action':'SCMP_ACT_ERRNO', 'errnoRet':1,
                     'args':[{'index':index, 'op':'SCMP_CMP_MASKED_EQ', 'value':64, 'valueTwo':64}]}
                    for name,index in [('open',1), ('openat',2)]]})
        self.spec['mounts'].append({'source':'cgroup','type':'cgroup','destination':'/sys/fs/cgroup',
                                     'options':['nosuid','noexec','nodev','ro']})
        self.save('cat /proc/self/oom_score_adj /proc/self/cgroup /proc/sys/net/ipv4/ip_unprivileged_port_start; '
                  'cat /sys/fs/cgroup/pids.max; grep Seccomp /proc/self/status; '
                  'if echo blocked >/tmp/create-blocked; then exit 22; fi; '
                  '/bin/sh -c "if echo blocked >/tmp/child-blocked; then exit 23; fi"; '
                  'cat /etc/alpine-release')
        r = self.call('run', *self.opts, self.name)
        self.assertEqual(r.stdout.splitlines()[:4], [b'234', b'0::/', b'0', b'32'])
        self.assertIn(b'Seccomp:\t2', r.stdout)
        self.assertEqual(r.stderr.count(b'Operation not permitted'), 2)
        for target in ('create-blocked', 'child-blocked'):
            self.assertFalse((self.rootfs / 'tmp' / target).exists())
        self.spec['linux']['seccomp']['syscalls'][0]['names'] = ['unknown_syscall_name']
        self.save()
        self.create(code=None)

    def test_rlimits_and_device_rules(self):
        self.spec['process']['rlimits'] = [{'type':'RLIMIT_NOFILE','soft':19,'hard':31}]
        self.spec['linux']['devices'] = [
            {'type':'c', 'major':1, 'minor':3, 'path':'/dev/another-null',
             'fileMode':0o666, 'uid':0, 'gid':0}]
        self.spec['linux']['resources'] = {'devices': [
            {'allow': False, 'access':'rwm'},
            {'allow': True, 'type':'c', 'major':1, 'minor':3, 'access':'rw'},
            {'allow': False, 'type':'c', 'major':1, 'minor':3, 'access':'w'}]}
        self.save('ulimit -Sn; ulimit -Hn; cat /dev/another-null; '
                  'if echo forbidden > /dev/null; then exit 41; fi; '
                  'if head -c1 /dev/zero; then exit 42; fi; '
                  'if ulimit -Sn 32; then exit 43; fi; /bin/sh -c "ulimit -Sn"')
        r = self.call('run', *self.opts, self.name)
        self.assertEqual(r.stdout.splitlines(), [b'19', b'31', b'19'])
        self.assertGreaterEqual(r.stderr.count(b'Operation not permitted'), 2)
        self.spec['process']['rlimits'][0]['hard'] = 12
        self.save()
        self.create(code=None)

    def test_tmpfs_page_reuse(self):
        self.spec['mounts'].append({'source': 'tmpfs', 'type': 'tmpfs',
                                     'destination': '/work', 'options': ['size=32m']})
        # A partial EOF page, exact page boundaries and bytes that change
        # on every pass expose stale reads after discard and reuse.
        self.save('cd /work; for i in 1 2 3; do '
                  'head -c 4198400 >file; '
                  'exec 3<file; rm file; cat <&3; exec 3<&-; done; '
                  'cat >tail; cat tail')
        data = b''.join(bytes((n,))*4096*1025 for n in (17, 0, 187)) + b'abc\x00xyz'
        r = self.call('run', *self.opts, self.name, data=data)
        self.assertEqual(len(r.stdout), len(data))
        self.assertTrue(r.stdout == data)

    def test_pause_and_kill_busy_init(self):
        progress = self.rootfs / 'tmp/progress'
        self.save('exec 3>/tmp/progress; while :; do printf x >&3; done')
        self.create()
        self.call('start', self.name)

        def advance(after):
            until = time.monotonic() + 5
            while time.monotonic() < until:
                if progress.exists() and progress.stat().st_size > after:
                    return
                time.sleep(.01)
            self.fail(('no writes from init', self.log.read_bytes()))

        advance(0)
        self.call('pause', self.name)
        size = progress.stat().st_size
        time.sleep(.1)
        self.assertEqual(progress.stat().st_size, size)
        self.call('resume', self.name)
        advance(size)
        self.call('pause', self.name)
        self.call('kill', self.name, 'KILL')
        self.assertEqual(self.call('wait', self.name).stdout, b'137\n')
        self.state_is('stopped')

    def test_directory_grant_lifetime(self):
        old = self.base / 'pinned'
        current = self.base / 'shared'
        current.mkdir()
        (current / 'config').write_text('original\n')
        self.spec['mounts'].append({'source': str(current), 'destination': '/mnt',
                                     'options': ['bind', 'rw']})
        self.save('cd /mnt; exec 3<config; rm config; mkdir -p sub/tree; '
                  'cat <&3 >sub/tree/file; ln sub/tree/file sub/hard; '
                  'ln -s tree/file sub/sym; mv sub renamed; '
                  'test "$(cat renamed/sym)" = original; '
                  'test "$(ls renamed | wc -l)" = 3; echo new >>renamed/hard')
        self.create()
        current.rename(old)
        current.mkdir()
        (current / 'config').write_text('replacement')
        self.call('start', self.name)
        self.assertEqual(self.call('wait', self.name).stdout, b'0\n', self.log.read_bytes())
        self.assertEqual((old / 'renamed/tree/file').read_text(), 'original\nnew\n')
        self.assertTrue(os.path.samefile(old / 'renamed/hard', old / 'renamed/tree/file'))
        self.assertEqual((current / 'config').read_text(), 'replacement')
        self.assertFalse((current / 'renamed').exists())

    def test_pinned_regular_bind(self):
        original = self.base / 'config'
        moved = self.base / 'config-moved'
        original.write_text('original')
        self.spec['mounts'] += [
            {'type': 'bind', 'source': str(original), 'destination': '/etc/hosts',
             'options': ['rbind', 'ro', 'noexec']},
            {'source': str(original), 'destination': '/tmp/bound/config',
             'options': ['bind', 'rw']}]
        self.save('cat /etc/hosts; if echo bad > /etc/hosts; then exit 9; fi; '
                  'printf changed > /tmp/bound/config; cat /etc/hosts')
        self.create()
        original.rename(moved)
        original.write_text('replacement')
        self.call('start', self.name)
        self.assertEqual(self.call('wait', self.name).stdout, b'0\n', self.log.read_bytes())
        self.assertTrue(self.log.read_bytes().startswith(b'original'))
        self.assertTrue(self.log.read_bytes().endswith(b'changed'))
        self.assertEqual(moved.read_text(), 'changed')
        self.assertEqual(original.read_text(), 'replacement')
        self.assertEqual((self.rootfs / 'tmp/bound/config').read_bytes(), b'')

    def test_readonly_and_volatile_mounts(self):
        grant = self.base / 'grant'
        grant.mkdir()
        (grant / 'data').write_text('bound')
        self.spec['root']['readonly'] = True
        self.spec['mounts'].append({'type':'bind','source':str(grant),'destination':'/mnt',
                                     'options':['rbind','ro','nosuid','nodev','noexec']})
        self.spec['linux']['maskedPaths'] = ['/etc/alpine-release']
        self.save('cat /mnt/data; test -z "$(cat /etc/alpine-release)"; touch /dev/shm/ok; '
                  'if touch /mnt/bad || touch /tmp/bad; then exit 9; fi')
        r = self.call('run', *self.opts, self.name)
        self.assertEqual(r.stdout, b'bound')
        self.assertEqual(r.stderr.count(b'Read-only file system'), 2)
        self.assertFalse((grant / 'bad').exists())
        self.assertFalse((self.rootfs / 'dev/shm/ok').exists())

    def test_console_socket(self):
        self.spec['process'].update(terminal=True,consoleSize={'height':31,'width':91})
        self.save('test -t 0; test -t 1; stty size; read name; echo "hello $name"; stty size')
        path = str(self.base / 'console.sock')
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener:
            listener.settimeout(5)
            listener.bind(path)
            listener.listen()
            self.create('--console-socket',path)
            peer, _ = listener.accept()
            with peer:
                _, ancillary, _, _ = peer.recvmsg(64, socket.CMSG_SPACE(4))
                fds = array.array('i')
                self.assertEqual(ancillary[0][:2], (socket.SOL_SOCKET,socket.SCM_RIGHTS))
                fds.frombytes(ancillary[0][2])
                self.assertEqual(len(fds),1)
                master = fds[0]
        try:
            self.call('start',self.name)
            self.assertTrue(select.select([master],[],[],5)[0])
            self.assertIn(b'31 91',os.read(master,4096))
            fcntl.ioctl(master,termios.TIOCSWINSZ,struct.pack('HHHH',42,103,0,0))
            os.write(master,b'world\n')
            self.assertEqual(self.call('wait',self.name).stdout,b'0\n')
            data = os.read(master,4096)
            self.assertIn(b'hello world',data)
            self.assertIn(b'42 103',data)
        finally:
            os.close(master)


if __name__ == '__main__':
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument('--binary', type=Path, required=True)
    args.add_argument('--rootfs', type=Path, required=True, help='unpacked native Alpine minirootfs')
    args.add_argument('--cpus', type=int, default=2)
    args.add_argument('--backend', choices=['hosted','guest'], default='hosted')
    options, remaining = args.parse_known_args()
    unittest.main(argv=[sys.argv[0], *remaining], verbosity=2)
