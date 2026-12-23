"""What the controls need to know about Linux and macOS."""
import os
from pathlib import Path
import shutil
import subprocess
import sys

MAC = sys.platform == 'darwin'
SHARED = '.dylib' if MAC else '.so'
# Paths of sockets are short there, and those of temporary folders long.
TEMPORARY = '/private/tmp' if MAC else None
# Apple's ar has no option for archives without times, only the variable ZERO_AR_DATE.
CRS = 'crs' if MAC else 'crsD'
# An assembler block with constant data, and what C calls a symbol.
RODATA, C = ('__DATA,__const', '_') if MAC else ('.rodata', '')


def empty_own_store(home):
    """Remove what `kiri` keeps by itself for the user with this home folder."""
    shutil.rmtree(home / ('Library/Caches' if MAC else '.cache') / 'kiri', ignore_errors=True)


def static_library(name, *objects, cwd):
    subprocess.run(['ar', CRS, name, *objects], cwd=cwd, check=True, env=dict(os.environ, ZERO_AR_DATE='1'))


def running(variables=(), program=None):
    """Whether a process runs that has all these variables, or that runs `program`, a file or anything in a folder."""
    is_it = lambda path: path == str(program) or path.startswith(f'{program}/')
    if MAC:
        what = ['-o', 'stat=,comm='] if program else ['-E', '-o', 'stat=,command=']
        rows = subprocess.run(['ps', '-xww', *what], capture_output=True, text=True, errors='replace', check=True).stdout
        for row in rows.splitlines():
            state, _, text = row.strip().partition(' ')
            if not state.startswith('Z') and (is_it(text.strip()) if program else all(f' {v} ' in text + ' ' for v in variables)):
                return True
        return False
    for p in Path('/proc').glob('[0-9]*'):
        try:
            if program:
                found = is_it(os.readlink(p / 'exe'))
            else:
                env = (p / 'environ').read_bytes()
                found = all(f'{v}\0'.encode() in env for v in variables)
            if found and b'Z' not in (p / 'stat').read_bytes().rsplit(b')', 1)[1][:3]:
                return True
        except OSError:
            pass
    return False
