"""What the controls share, and what they need to know about Linux and macOS."""
import multiprocessing
from multiprocessing.connection import wait
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time

MAC = sys.platform == 'darwin'
SHARED = '.dylib' if MAC else '.so'
# Paths of sockets are short there, and those of temporary folders long.
TEMPORARY = '/private/tmp' if MAC else None
# Apple's ar has no option for archives without times, only the variable ZERO_AR_DATE.
CRS = 'crs' if MAC else 'crsD'
# An assembler block with constant data, and what C calls a symbol.
RODATA, C = ('__DATA,__const', '_') if MAC else ('.rodata', '')
# Takes a moment to compile, but nothing with state. Many more steps, and rustc would warn.
SLOW = '#[allow(long_running_const_eval)] pub const %s: u64 = {let (mut x, mut i) = (%s, 0u64); while i < 300_000 {x = x ^ (x << 1) ^ i; i += 1;} x};\n'
# Kiri may not see the state of a compile without this. It is a small part of slow work, so on
# any machine the state still saves most of the compile.
QUICK = SLOW.replace('300_000', '100_000')


def empty_own_store(home, only=''):
    """Remove what `kiri` keeps by itself for the user with this home folder, or `only` one folder of it."""
    shutil.rmtree(home / ('Library/Caches' if MAC else '.cache') / 'kiri' / only, ignore_errors=True)


def static_library(name, *objects, cwd):
    subprocess.run(['ar', CRS, name, *objects], cwd=cwd, check=True, env=dict(os.environ, ZERO_AR_DATE='1'))


def running(variables=(), program=None):
    """The processes that have all these variables, or that run `program`, a file or anything in a folder."""
    is_it = lambda path: path == str(program) or path.startswith(f'{program}/')
    if MAC:
        what = ['-o', 'pid=,stat=,comm='] if program else ['-E', '-o', 'pid=,stat=,command=']
        rows = subprocess.run(['ps', '-xww', *what], capture_output=True, text=True, errors='replace', check=True).stdout
        rows = [row.split(maxsplit=2) for row in rows.splitlines()]
        return [int(pid) for pid, state, text in rows if not state.startswith('Z')
                and (is_it(text.strip()) if program else all(f' {v} ' in text + ' ' for v in variables))]
    pids = []
    for p in Path('/proc').glob('[0-9]*'):
        try:
            if program:
                found = is_it(os.readlink(p / 'exe'))
            else:
                env = (p / 'environ').read_bytes()
                found = all(f'{v}\0'.encode() in env for v in variables)
            if found and b'Z' not in (p / 'stat').read_bytes().rsplit(b')', 1)[1][:3]:
                pids.append(int(p.name))
        except OSError:
            pass
    return pids


def side_by_side(cases):
    """Run each case in a process of its own, as many at once as there are processors. The longest should come first."""
    processors = len(os.sched_getaffinity(0)) if hasattr(os, 'sched_getaffinity') else os.cpu_count()
    waiting, working, failed = list(cases), {}, []
    while waiting or working:
        while waiting and len(working) < processors:
            name = waiting.pop(0)
            process = multiprocessing.get_context('fork').Process(target=cases[name])
            sys.stdout.flush()
            process.start()
            working[process.sentinel] = name, process, time.monotonic()
        for done in wait(working):
            name, process, began = working.pop(done)
            process.join()
            print(f'{name}: {"failed" if process.exitcode else "done"} after {time.monotonic() - began:.0f} s', flush=True)
            if process.exitcode:
                failed.append(name)
    assert not failed, ('failed', failed)
