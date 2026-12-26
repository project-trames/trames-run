#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Build the same-ISA Trames Session for the OCI frontend."""
import argparse
import os
from pathlib import Path
import struct
import subprocess
import sys

PROJECT = Path(__file__).resolve().parent.parent
RUNTIME = PROJECT / 'runtime'
sys.path.insert(0, str(RUNTIME / 'tests/abi/guest'))
import arm_session as session


def compact(image, output):
    # The direct map and per-CPU bootstrap stacks are mostly zero. Store
    # nonempty page ranges, with no RAM-size allocation in the installed CLI.
    with output.open('wb') as f:
        f.write(struct.pack('<8sQ', b'TRMRAM01', len(image)))
        first = None
        for pos in range(0, len(image) + 4096, 4096):
            if pos < len(image) and image[pos:pos+4096] != bytes(4096):
                if first is None:
                    first = pos
            elif first is not None:
                f.write(struct.pack('<QQ', first, pos - first))
                f.write(image[first:pos])
                first = None


def build(arch, cpus, memory):
    amd64 = arch == 'amd64'
    target = 'x86_64-unknown-none' if amd64 else 'aarch64-unknown-none-softfloat'
    folder = PROJECT / 'target/guest' / arch
    folder.mkdir(exist_ok=True, parents=True)
    features = ('guest-amd64,' if amd64 else '') + 'guest-crng,trames-vfs/hostfs'
    args, _ = session.kernel_inputs(target, ['--features', features], full=True, serialization=True)
    for name, src in [('trames_oci', 'trames-oci/src/lib.rs'),
                      ('trames_run_kernel', 'trames-run/src/kernel.rs')]:
        lib = folder / f'lib{name}.rlib'
        subprocess.run([*args, '--crate-type', 'rlib', '--crate-name', name,
                        PROJECT / 'crates' / src, '-o', lib], check=True)
        args += ['--extern', f'{name}={lib}']
    kernel = folder / 'kernel'
    base = session.AMD64_BASE if amd64 else session.ARM_BASE
    subprocess.run([*args, '--cfg', 'session_product', '-Cno-redzone=yes',
                    f'-Clink-arg=--defsym=trames_boot_cpus={cpus}',
                    f'-Clink-arg=--defsym=trames_text={base + 0x200000:#x}',
                    '-Clink-arg=-Tguest/common/session.ld',
                    f'guest/{arch}/session/main.rs', '-o', kernel], check=True,
                   env=dict(os.environ, TRAMES_BOOT_CPUS=str(cpus),
                            TRAMES_SESSION_PRODUCT=str(PROJECT / 'crates/trames-run/guest/launch.rs')))
    isa = 'x86_64' if amd64 else 'aarch64'
    session.inspect_elf(kernel, isa)
    session.inspect_code(kernel, isa, guest=True, cpus=cpus)
    template = session.pack(kernel, b'', memory=memory << 20)
    out = folder / 'session.trm'
    temp = out.with_suffix('.tmp')
    compact(template, temp)
    temp.replace(out)
    print(f'{arch}: {cpus} CPU slots, {memory} MiB addressable, {out.stat().st_size} bytes in {out}')


if __name__ == '__main__':
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--arch', choices=('aarch64', 'amd64'), required=True)
    p.add_argument('--max-cpus', type=int, default=64)
    p.add_argument('--memory-mib', type=int, default=4096)
    args = p.parse_args()
    if args.max_cpus < 1 or args.memory_mib < 1:
        p.error('CPU and memory capacities must be positive')
    os.chdir(RUNTIME)
    build(args.arch, args.max_cpus, args.memory_mib)
