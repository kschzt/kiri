"""Opt-in single-slot GNU C/ar cache for a private, stable local build view.

Embedded by the launcher (python3 -I -c). Arguments are KIND TOOL -- ARG...
Only ordinary ELF objects and deterministic GNU archives are admitted. Caller
must own the output exclusively; unsupported tools or options execute unchanged.
"""
import hashlib
import json
import os
import platform
import re
import signal
import stat
import subprocess
import sys
import tempfile
from pathlib import Path


LIMIT = 128 << 20
STREAM = 1 << 20


class Local(Exception):
    pass


def need(ok):
    if not ok:
        raise Local()


def digest(b):
    return hashlib.sha256(b).hexdigest()


def encode(x):
    return json.dumps(x, separators=(',', ':'), sort_keys=True).encode()


def read(p, limit=LIMIT):
    fd = os.open(p, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
    with os.fdopen(fd, 'rb') as f:
        before = os.fstat(fd)
        need(stat.S_ISREG(before.st_mode) and before.st_size <= limit)
        b = f.read(before.st_size + 1)
        after = os.stat(p, follow_symlinks=False)
        need(len(b) == before.st_size and os.path.samestat(before, after)
             and before.st_ctime_ns == after.st_ctime_ns)
        return b, stat.S_IMODE(before.st_mode)


def file_id(p):
    p = Path(p)
    real = p.resolve(strict=True)
    b, mode = read(real)
    need(p.resolve(strict=True) == real)
    return [str(p), str(real), mode, digest(b)]


def probe(cmd):
    z = subprocess.run(cmd, capture_output=True, close_fds=False)
    need(z.returncode == 0 and not z.stderr)
    return z.stdout


def identity(tools):
    files = set(map(Path, tools))
    for t in tools:
        libs = probe(['/usr/bin/ldd', t]).decode()
        need('not found' not in libs)
        for l in libs.splitlines():
            v = l.strip().split(' => ')[-1].split(' (')[0]
            if v.startswith('/'):
                files.add(Path(v))
    return [file_id(f) for f in sorted(files)]


def parent_ok(p):
    s = p.stat()
    need(p.is_absolute() and p.resolve(strict=True) == p and stat.S_ISDIR(s.st_mode)
         and s.st_uid == os.geteuid() and stat.S_IMODE(s.st_mode) == 0o700)


def cache_root(writer):
    p = Path(os.environ['KIRI_NATIVE_CACHE_DIR'])
    need(p.is_absolute() and p.resolve(strict=False) == p)
    # Never create a parent on a reader; never chmod or accept another owner's root.
    if writer:
        p.mkdir(mode=0o700, exist_ok=True)
    parent_ok(p)
    for sub in ('objects', 'entries'):
        d = p / sub
        if writer:
            d.mkdir(mode=0o700, exist_ok=True)
        parent_ok(d)
    return p


def immutable(p, b):
    with tempfile.NamedTemporaryFile(dir=p.parent) as f:
        f.write(b)
        f.flush()
        os.fsync(f.fileno())
        try:
            os.link(f.name, p)
        except FileExistsError:
            need(read(p, len(b))[0] == b)


def slot(p, suffix):
    root = Path(os.environ['OUT_DIR'])
    need(root.is_absolute() and root.resolve(strict=True) == root and p.is_absolute()
         and p.is_relative_to(root) and p.parent.resolve(strict=True) == p.parent
         and p.suffix == suffix)


def object_bytes(b):
    return b[:7] == b'\x7fELF\x02\x01\x01' and b[16:20] == b'\x01\x00\x3e\x00' and b'.gnu.lto_' not in b


def archive_bytes(b):
    if not b.startswith(b'!<arch>\n'):
        return False
    i = 8
    while i < len(b):
        hdr = b[i:i+60]
        need(len(hdr) == 60 and hdr[58:] == b'`\n')
        size = int(hdr[48:58].strip())
        start = i + 60
        need(0 <= size <= len(b)-start)
        if hdr[:16].strip() not in (b'/', b'//', b'/SYM64/') and not object_bytes(b[start:start+size]):
            return False
        i = start + size + size % 2
    return i == len(b)


SIMPLE = set('-O0 -O2 -ffunction-sections -fdata-sections -fPIC -g -gdwarf-4 -fno-omit-frame-pointer -mno-omit-leaf-frame-pointer -m64 -march=x86-64 -w -fvisibility=hidden'.split())


def c_plan(tool, args, post=False):
    src = out = None
    flags = []
    it = iter(args)
    for x in it:
        if x == '-o' and out is None:
            out = Path(next(it))
        elif x == '-c' and src is None:
            src = next(it)
        elif x in ('-I', '-D', '-U'):
            v = next(it)
            need(v and not v.startswith(('@', '-')))
            flags.extend([x, v])
        elif x in SIMPLE or (len(x) > 2 and x[:2] in ('-D','-U')):
            flags.append(x)
        else:
            raise Local()
    need(src and re.fullmatch(r'[\w./+-]+\.c', src) and not src.startswith('-') and out is not None)
    slot(out, '.o')
    need(post or not os.path.lexists(out))
    with tempfile.TemporaryDirectory() as temp:
        deps = Path(temp)/'headers.d'
        text = probe([tool,*flags,'-Werror=date-time','-E','-MD','-MF',str(deps),'-MT','obj','-o','-',src])
        need(text and not any(w in text for w in (b'.incbin',b'.include')))
        clean = re.sub(rb'(?m)^#pragma GCC diagnostic (?:push|pop|ignored "-W[a-z-]+")$', b'',text)
        need(b'#pragma' not in clean)
        clean = re.sub(rb'(?<=\))\s*__asm__\s*\(\s*""\s*"[A-Za-z_][A-Za-z_0-9]*"\s*\)',b'',clean)
        need(not re.search(rb'\b(?:__asm__|__asm|asm)\s*(?:volatile|__volatile__|goto|inline|\()',clean))
        lhs, sep, body = deps.read_text().replace('\\\n',' ').partition(':')
        paths = body.split()
        need(lhs=='obj' and sep and paths and all(re.fullmatch(r'[\w./+-]+',n) for n in paths))
        observed = [file_id(Path.cwd()/n) for n in paths]
    tools = [tool]
    for name in ('cc1','as'):
        v = os.fsdecode(probe([tool,'-print-prog-name='+name]).strip())
        if not os.path.isabs(v):
            import shutil
            need(v == name and shutil.which(v) is not None)
            v = shutil.which(v)
        need(Path(v).resolve().is_relative_to('/usr'))
        tools.append(v)
    return out, None, [digest(text),observed,identity(tools),digest(probe([tool,'-dumpspecs']))]


def ar_plan(tool,args):
    need(len(args)>=2 and ((args[0]=='cqD' and len(args)>2) or (args[0]=='sD' and len(args)==2)))
    out = Path(args[1]);slot(out,'.a');prior = None
    if os.path.lexists(out):
        b,mode=read(out);need(archive_bytes(b) and out.stat().st_nlink==1);prior=(digest(b),mode)
    else:
        need(args[0]!='sD')
    members=[]
    for name in args[2:]:
        p=Path(name);slot(p,'.o');b,mode=read(p);need(object_bytes(b));members.append([name,digest(b),mode])
    return out, prior, [identity([tool]),members]


def plan(kind,tool,args,post=False):
    need(sys.platform=='linux' and platform.machine()=='x86_64' and kind in ('cc','ar'))
    need(Path(tool).is_absolute() and os.path.samefile(tool,'/usr/bin/'+kind))
    need(not any(k.startswith(('GCC_', 'LD_', 'COMPILER_PATH','DEPENDENCIES_OUTPUT','SUNPRO_DEPENDENCIES')) for k in os.environ if k!='LD_LIBRARY_PATH'))
    # Only the standard tool installation. A custom search prefix or loader
    # directory containing another executable/library is not this profile.
    need(os.environ.get('LC_ALL')=='C')
    if kind=='cc':
        need(probe([tool,'-dumpmachine']).strip()==b'x86_64-linux-gnu')
        import shutil
        assembler=shutil.which('as')
        need(assembler is not None and os.path.samefile(assembler,'/usr/bin/as'))
    elif kind=='ar':
        need(probe([tool,'--version']).startswith(b'GNU ar '))
    facts=c_plan(tool,args,post) if kind=='cc' else ar_plan(tool,args)
    mask=int(next(l.split()[1] for l in Path('/proc/self/status').read_text().splitlines() if l.startswith('Umask:')),8)
    mode=facts[1][1] if facts[1] else 0o666 & ~mask
    need(mode in (0o600,0o644) and 'system.posix_acl_default' not in os.listxattr(facts[0].parent))
    # Only the key is stored, not raw environment values or input paths.
    env={k:v for k,v in os.environ.items() if k not in ('KIRI_NATIVE_CACHE_MODE','KIRI_NATIVE_CACHE_DIR')}
    return facts[0],facts[1],mode,digest(encode(['native-tool/1',kind,tool,args,os.getcwd(),mask,env,facts[1:]])),facts[2]


def restore(root,key,out,prior,mode,kind,guard):
    manifest=read(root/'entries'/key,64)[0].decode('ascii')
    need(re.fullmatch('[a-f0-9]{64}',manifest))
    record=read(root/'objects'/manifest,4096)[0];need(digest(record)==manifest);m=json.loads(record)
    need(isinstance(m,dict) and set(m)=={'key','mode','object','stdout','stderr'} and m['key']==key and m['mode']==mode)
    def fetch(k,limit):
        h=m[k];need(isinstance(h,str) and re.fullmatch('[a-f0-9]{64}',h));data=read(root/'objects'/h,limit)[0];need(digest(data)==h);return data
    b=fetch('object',LIMIT);stdout=fetch('stdout',STREAM);stderr=fetch('stderr',STREAM)
    need((object_bytes if kind=='cc' else archive_bytes)(b))
    with tempfile.NamedTemporaryFile(dir=out.parent,delete=False) as f:
        tmp=Path(f.name)
        try:
            f.write(b);f.flush();os.fchmod(f.fileno(),mode);os.fsync(f.fileno());need(guard())
            if prior is None:os.link(tmp,out)
            else:os.replace(tmp,out)
        finally:
            # Cleanup cannot turn an installed hit into a second native invocation.
            try:tmp.unlink(missing_ok=True)
            except OSError:pass
    return stdout,stderr


def deliver(rc,stdout,stderr):
    try:
        sys.stdout.buffer.write(stdout);sys.stdout.buffer.flush();sys.stderr.buffer.write(stderr);sys.stderr.buffer.flush()
    finally:
        if rc<0:
            sig=-rc
            if sig not in (signal.SIGKILL,signal.SIGSTOP):signal.signal(sig,signal.SIG_DFL)
            signal.pthread_sigmask(signal.SIG_UNBLOCK,{sig});os.kill(os.getpid(),sig)
    return rc


def main(argv):
    if len(argv)<3 or argv[2]!='--':return 64
    kind,tool,_,*args=argv
    def stock():os.execv(tool,[tool,*args])
    cachemode=os.environ.get('KIRI_NATIVE_CACHE_MODE');writer=cachemode=='read-write'
    if not writer and cachemode!='read-only':stock()
    try:
        out,prior,mode,key,inputs=plan(kind,tool,args);root=cache_root(writer)
    except (OSError,ValueError,TypeError,KeyError,StopIteration,Local):stock()
    try:
        streams=restore(root,key,out,prior,mode,kind,lambda:plan(kind,tool,args)==(out,prior,mode,key,inputs))
    except FileNotFoundError:
        # Only an absent AC entry is a miss. Do not repair dangling CAS refs.
        try:
            if os.path.lexists(root/'entries'/key):stock()
        except OSError:stock()
    except (OSError,ValueError,TypeError,KeyError,IndexError,RecursionError,Local):stock()
    else:return deliver(0,*streams)
    if not writer:stock()
    # Exactly one product command. Cache errors after success must not change its verdict.
    z=subprocess.run([tool,*args],capture_output=True,close_fds=False)
    if z.returncode==0:
        try:
            b,m=read(out);need(m==mode and (object_bytes if kind=='cc' else archive_bytes)(b) and max(len(z.stdout),len(z.stderr))<=STREAM)
            # The prior archive was an input to the original key, not the new
            # archive. Recheck all independently readable inputs before admission.
            if kind=='cc':need(plan(kind,tool,args,True)==(out,prior,mode,key,inputs))
            else:need(ar_plan(tool,args)[2]==inputs)
            for data in (b,z.stdout,z.stderr):immutable(root/'objects'/digest(data),data)
            record=encode(dict(key=key,mode=mode,object=digest(b),stdout=digest(z.stdout),stderr=digest(z.stderr)))
            immutable(root/'objects'/digest(record),record)
            immutable(root/'entries'/key,digest(record).encode('ascii'))
        except Exception:pass
    return deliver(z.returncode,z.stdout,z.stderr)


if __name__=='__main__':sys.exit(main(sys.argv[1:]))
