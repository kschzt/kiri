#!/usr/bin/env python3
"""Linux public native-tool controls; one private store and fresh product slots."""
import hashlib
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import unittest

HELPER = Path(__file__).resolve().parents[2] / 'tools/native-cache/helper.py'


@unittest.skipUnless(sys.platform == 'linux' and os.uname().machine == 'x86_64', 'native GNU x86-64 control')
class NativeCache(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.p = Path(self.tmp.name).resolve(); self.out = self.p/'out'; self.out.mkdir()
        self.cache = self.p/'cache'
        self.env = dict(PATH='/usr/bin:/bin', HOME=str(self.p), LC_ALL='C', OUT_DIR=str(self.out), KIRI_NATIVE_CACHE_DIR=str(self.cache))
        (self.p/'input.c').write_text('#include "value.h"\nint value(void){return VALUE;}\n')
        (self.p/'value.h').write_text('#define VALUE 11\n')
        self.obj=self.out/'input.o'; self.lib=self.out/'libvalue.a'
        self.cc=['-O0','-c','input.c','-o',str(self.obj)]

    def run_tool(self,kind,args,mode='read-write',trace=False,tool=None):
        selected=tool or '/usr/bin/'+kind
        cmd=[sys.executable,'-I','-c',HELPER.read_text(),kind,selected,'--',*args]
        if trace:
            cmd=['/usr/bin/strace','-qq','-f','-e','trace=execve','-s','4096','-o',self.p/'exec',*cmd]
        return subprocess.run(cmd,cwd=self.p,env={**self.env,'KIRI_NATIVE_CACHE_MODE':mode},capture_output=True,umask=0o022)

    def executions(self,tool,marker):
        return sum(f'execve("{tool}",' in l and marker in l for l in (self.p/'exec').read_text().splitlines())

    def stock(self,kind,args):
        return subprocess.run(['/usr/bin/'+kind,*args],cwd=self.p,env=self.env,capture_output=True,umask=0o022)

    def test_header_and_archive(self):
        self.assertEqual(self.stock('cc',self.cc).returncode,0); expected=self.obj.read_bytes();self.obj.unlink()
        self.assertEqual(self.run_tool('cc',self.cc,trace=True).returncode,0);self.assertEqual(self.executions('/usr/bin/cc','"-c"'),1);self.assertEqual(self.obj.read_bytes(),expected);self.obj.unlink()
        self.assertEqual(self.run_tool('cc',self.cc,'read-only',True).returncode,0); self.assertEqual(self.executions('/usr/bin/cc','"-c"'),0);self.assertEqual(self.obj.read_bytes(),expected)
        ar=['cqD',str(self.lib),str(self.obj)]
        self.assertEqual(self.stock('ar',ar).returncode,0);archive=self.lib.read_bytes();self.lib.unlink()
        self.assertEqual(self.run_tool('ar',ar).returncode,0);self.assertEqual(self.lib.read_bytes(),archive);self.lib.unlink()
        self.assertEqual(self.run_tool('ar',ar,'read-only',True).returncode,0);self.assertEqual(self.executions('/usr/bin/ar','"cqD"'),0);self.assertEqual(self.lib.read_bytes(),archive)
        self.obj.unlink();(self.p/'value.h').write_text('#define VALUE 12\n');self.assertEqual(self.run_tool('cc',self.cc,'read-only',True).returncode,0);self.assertEqual(self.executions('/usr/bin/cc','"-c"'),1);self.assertNotEqual(self.obj.read_bytes(),expected)

    def test_store_off_and_red(self):
        self.env['KIRI_NATIVE_CACHE_DIR']=str(self.p/'absent'/'cache')
        self.assertEqual(self.run_tool('cc',self.cc,'read-only',True).returncode,0);self.assertFalse((self.p/'absent').exists());self.assertEqual(self.executions('/usr/bin/cc','"-c"'),1)
        self.obj.unlink();(self.p/'input.c').write_text('int broken(\n');ref=self.stock('cc',self.cc);got=self.run_tool('cc',self.cc);self.assertNotEqual(ref.returncode,0);self.assertEqual((got.returncode,got.stdout,got.stderr),(ref.returncode,ref.stdout,ref.stderr));self.assertFalse(self.obj.exists())

    def test_damaged_payload(self):
        self.assertEqual(self.run_tool('cc',self.cc).returncode,0);obj=self.obj.read_bytes();self.obj.unlink();blob=self.cache/'objects'/hashlib.sha256(obj).hexdigest();blob.write_bytes(b'x'+obj[1:]);self.assertEqual(self.run_tool('cc',self.cc,'read-only',True).returncode,0);self.assertEqual(self.executions('/usr/bin/cc','"-c"'),1);self.assertEqual(self.obj.read_bytes(),obj)

    def test_failed_publication_preserves_product(self):
        # Inject an I/O failure at AC-last publication, after the real product.
        prefix="import runpy,sys; m=runpy.run_path(sys.argv.pop(1)); f=m['main']; f.__globals__['immutable']=lambda *a: (_ for _ in ()).throw(OSError('injected')); sys.exit(f(sys.argv[1:]))"
        for kind,words,dest in [('cc',self.cc,self.obj),('ar',['cqD',str(self.lib),str(self.obj)],self.lib)]:
            ref=self.stock(kind,words);expected=dest.read_bytes();dest.unlink()
            got=subprocess.run([sys.executable,'-I','-c',prefix,HELPER,kind,'/usr/bin/'+kind,'--',*words],env={**self.env,'KIRI_NATIVE_CACHE_MODE':'read-write'},cwd=self.p,capture_output=True,umask=0o022)
            self.assertEqual((got.returncode,got.stdout,got.stderr),(ref.returncode,ref.stdout,ref.stderr));self.assertEqual(dest.read_bytes(),expected)
            self.assertFalse(any((self.cache/'entries').iterdir()))

    def test_product_signal_status(self):
        # Use the same delivery boundary as the real compiled-child path. A
        # signal must be visible to waitpid, not confused with normal exit 143.
        code="import runpy,sys; f=runpy.run_path(sys.argv[1])['deliver']; sys.exit(f(-15,b'out',b'err'))"
        q=subprocess.run([sys.executable,'-I','-c',code,HELPER],capture_output=True)
        self.assertEqual((q.returncode,q.stdout,q.stderr),(-signal.SIGTERM,b'out',b'err'))

    def test_selected_nonstandard_tool_and_signal(self):
        tool=self.p/'custom-tool';tool.write_text('#!/bin/sh\nprintf "user tool\\n" >&2\nkill -TERM $$\n');tool.chmod(0o755)
        for kind in ('cc','ar'):
            result=self.run_tool(kind,['unrecognized'],'read-only',tool=str(tool));self.assertEqual(result.returncode,-signal.SIGTERM);self.assertEqual(result.stderr,b'user tool\n')


if __name__=='__main__':unittest.main()
