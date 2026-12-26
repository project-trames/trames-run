#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Extract Linux ABI numbers from linux-raw-sys 0.12.1 general.rs bindings.
Use: python3 scripts/syscalls.py ~/.cargo/registry/src/*/linux-raw-sys-0.12.1
"""
from pathlib import Path
import re
import sys

root = Path(sys.argv[1])
assert 'version = "0.12.1"' in (root / 'Cargo.toml').read_text()
arches = {}
for source in (root / 'src').glob('*/general.rs'):
    arches[source.parent.name] = {
        name: int(number)
        for name, number in re.findall(r'pub const __NR_(\w+): u32 = (\d+);', source.read_text())
        if name not in ('syscalls', 'arch_specific_syscall', 'Linux')
    }
names = set().union(*arches.values())
# Some multiplexed, private and legacy calls have no __NR_ entry.
names.update(('breakpoint', 'cacheflush', 'set_tls', 'get_tls', 'timerfd',
              'syscall', 'swapcontext', 'arm_fadvise64_64', 'arm_sync_file_range',
              'sync_file_range2', 'riscv_hwprobe', 'riscv_flush_icache'))
out = Path(__file__).resolve().parents[1] / 'crates/trames-oci/src/syscalls.tsv'
with out.open('w') as f:
    for name in sorted(names):
        print(name, arches['aarch64'].get(name, '-'), arches['x86_64'].get(name, '-'),
              file=f, sep='\t')
