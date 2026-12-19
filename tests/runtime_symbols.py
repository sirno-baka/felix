#!/usr/bin/env python3
"""A mixed Rust/C executable must contain one allocator, no dynamic host libc."""
import collections
import subprocess
from pathlib import Path
root = Path(__file__).resolve().parents[1]
for binary in [root/'rootfs/bin/runtime-smoke', root/'rootfs/bin/runtime-c-smoke', root/'rootfs/bin/libc-smoke']:
    symbols = subprocess.check_output(['nm', '-a', str(binary)], text=True)
    counts = collections.Counter(line.split()[-1] for line in symbols.splitlines() if line.split())
    for name in ('arenas', 'stats', 'heap_lock', 'malloc', 'free', 'felix_rt_alloc', 'felix_rt_free',
                 '__errno', '__getreent', 'keys', 'keys_lock', 'environ'):
        assert counts[name] == 1, (binary, name, counts[name])
    dynamic = subprocess.check_output(['readelf', '-d', str(binary)], text=True)
    assert '(NEEDED)' not in dynamic, dynamic
    print(f'PASS {binary.name}: one heap/errno/TLS/environment, static runtime')
