#!/usr/bin/env python3
"""Linux native-tool controls: python3 -I native_cc_ar.py WORKER (isolated feature).

One private store and fresh product slots.
"""
import hashlib
import os
from pathlib import Path
import resource
import signal
import subprocess
import sys
import tempfile
import unittest

WORKER = str(Path(sys.argv.pop(1)).resolve(strict=True))


@unittest.skipUnless(sys.platform == 'linux' and os.uname().machine in ('x86_64', 'aarch64'), 'native GNU control')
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

    def run_tool(self,kind,args,trace=False,tool=None,**kw):
        selected=tool or '/usr/bin/'+kind
        cmd=[WORKER,'--native-tool',kind,selected,'--',*args]
        if trace:
            cmd=['/usr/bin/strace','-qq','-f','-e','trace=execve','-s','4096','-o',self.p/'exec',*cmd]
        return subprocess.run(cmd,cwd=self.p,env=self.env,capture_output=True,umask=0o022,**kw)

    def executions(self,tool,marker):
        return sum(f'execve("{tool}",' in l and marker in l for l in (self.p/'exec').read_text().splitlines())

    def stock(self,kind,args,**kw):
        return subprocess.run(['/usr/bin/'+kind,*args],cwd=self.p,env=self.env,capture_output=True,umask=0o022,**kw)

    def test_header_and_archive(self):
        self.assertEqual(self.stock('cc',self.cc).returncode,0); expected=self.obj.read_bytes();self.obj.unlink()
        self.assertEqual(self.run_tool('cc',self.cc,trace=True).returncode,0);self.assertEqual(self.executions('/usr/bin/cc','"-c"'),1);self.assertEqual(self.obj.read_bytes(),expected);self.obj.unlink()
        self.assertEqual(self.run_tool('cc',self.cc,trace=True).returncode,0); self.assertEqual(self.executions('/usr/bin/cc','"-c"'),0);self.assertEqual(self.obj.read_bytes(),expected)
        ar=['cqD',str(self.lib),str(self.obj)]
        self.assertEqual(self.stock('ar',ar).returncode,0);archive=self.lib.read_bytes();self.lib.unlink()
        self.assertEqual(self.run_tool('ar',ar).returncode,0);self.assertEqual(self.lib.read_bytes(),archive);self.lib.unlink()
        self.assertEqual(self.run_tool('ar',ar,trace=True).returncode,0);self.assertEqual(self.executions('/usr/bin/ar','"cqD"'),0);self.assertEqual(self.lib.read_bytes(),archive)
        self.obj.unlink();(self.p/'value.h').write_text('#define VALUE 12\n');self.assertEqual(self.run_tool('cc',self.cc,trace=True).returncode,0);self.assertEqual(self.executions('/usr/bin/cc','"-c"'),1);self.assertNotEqual(self.obj.read_bytes(),expected)

    def test_store_off_and_red(self):
        self.env['KIRI_NATIVE_CACHE_DIR']=''
        for _ in range(2):
            self.assertEqual(self.run_tool('cc',self.cc,trace=True).returncode,0);self.assertEqual(self.executions('/usr/bin/cc','"-c"'),1);self.obj.unlink()
        self.assertEqual(sorted(p.name for p in self.p.iterdir()),['exec','input.c','out','value.h'])
        self.env['KIRI_NATIVE_CACHE_DIR']=str(self.cache)
        (self.p/'input.c').write_text('int broken(\n');ref=self.stock('cc',self.cc);got=self.run_tool('cc',self.cc);self.assertNotEqual(ref.returncode,0);self.assertEqual((got.returncode,got.stdout,got.stderr),(ref.returncode,ref.stdout,ref.stderr));self.assertFalse(self.obj.exists())

    def test_damaged_payload(self):
        self.assertEqual(self.run_tool('cc',self.cc).returncode,0);obj=self.obj.read_bytes();self.obj.unlink();blob=self.cache/'objects'/hashlib.sha256(obj).hexdigest();blob.write_bytes(b'x'+obj[1:]);self.assertEqual(self.run_tool('cc',self.cc,trace=True).returncode,0);self.assertEqual(self.executions('/usr/bin/cc','"-c"'),1);self.assertEqual(self.obj.read_bytes(),obj)

    def test_failed_publication_preserves_product(self):
        # The store path is a file, so nothing can be written there.
        self.cache.write_text('')
        for kind,words,dest in [('cc',self.cc,self.obj),('ar',['cqD',str(self.lib),str(self.obj)],self.lib)]:
            ref=self.stock(kind,words);expected=dest.read_bytes();dest.unlink()
            got=self.run_tool(kind,words)
            self.assertEqual((got.returncode,got.stdout,got.stderr),(ref.returncode,ref.stdout,ref.stderr));self.assertEqual(dest.read_bytes(),expected)

    def test_shared_directory_and_retained_output(self):
        # An open cache directory, no OUT_DIR, any locale, and an output that already exists.
        self.cache.mkdir();self.cache.chmod(0o777);del self.env['OUT_DIR'];self.env['LC_ALL']='C.UTF-8'
        self.assertEqual(self.run_tool('cc',self.cc).returncode,0);expected=self.obj.read_bytes()
        self.obj.write_bytes(b'old')
        self.assertEqual(self.run_tool('cc',self.cc,trace=True).returncode,0);self.assertEqual(self.executions('/usr/bin/cc','"-c"'),0);self.assertEqual(self.obj.read_bytes(),expected)

    def test_damaged_object_is_replaced(self):
        self.assertEqual(self.run_tool('cc',self.cc).returncode,0);obj=self.obj.read_bytes();blob=self.cache/'objects'/hashlib.sha256(obj).hexdigest();blob.write_bytes(b'x')
        self.obj.unlink();self.assertEqual(self.run_tool('cc',self.cc).returncode,0);self.assertEqual(blob.read_bytes(),obj)

    def test_link_name_selects_the_tool(self):
        link=self.p/'kiri-native-tool';link.symlink_to(WORKER)
        for _ in range(2):
            q=subprocess.run([link,'cc','/usr/bin/cc','--',*self.cc],cwd=self.p,env=self.env,capture_output=True,umask=0o022)
            self.assertEqual(q.returncode,0,q.stderr);self.obj.unlink()
        self.assertTrue(any((self.cache/'entries').iterdir()))

    def test_changed_member_and_include_stay_correct(self):
        # An assembler input is invisible to the header list, so it stays local.
        (self.p/'data').write_text('x');(self.p/'input.c').write_text('__asm__(".INCBIN \\"data\\"");\n')
        self.assertEqual(self.run_tool('cc',self.cc).returncode,0);self.assertFalse((self.cache/'entries').exists() and any((self.cache/'entries').iterdir()))

    def test_product_signal_status(self):
        # ar exceeds its file limit and is killed after the cache missed. The
        # signal must be visible to waitpid, not confused with a normal exit.
        self.assertEqual(self.stock('cc',self.cc).returncode,0)
        limit=lambda:resource.setrlimit(resource.RLIMIT_FSIZE,(64,64))
        words=['cqD',str(self.lib),str(self.obj)]
        ref=self.stock('ar',words,preexec_fn=limit);self.lib.unlink(missing_ok=True)
        got=self.run_tool('ar',words,preexec_fn=limit)
        self.assertEqual(ref.returncode,-signal.SIGXFSZ)
        self.assertEqual((got.returncode,got.stdout,got.stderr),(ref.returncode,ref.stdout,ref.stderr))

    def test_selected_nonstandard_tool_and_signal(self):
        tool=self.p/'custom-tool';tool.write_text('#!/bin/sh\nprintf "user tool\\n" >&2\nkill -TERM $$\n');tool.chmod(0o755)
        for kind in ('cc','ar'):
            result=self.run_tool(kind,['unrecognized'],tool=str(tool));self.assertEqual(result.returncode,-signal.SIGTERM);self.assertEqual(result.stderr,b'user tool\n')


if __name__=='__main__':unittest.main()
