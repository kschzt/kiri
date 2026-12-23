"""Run on Linux: python3 -I ordinary_edit.py WORKER SDK_BIN (isolated feature)."""
import hashlib
import json
import os
import re
from pathlib import Path
import subprocess
import sys
import tempfile

worker, sdk = (Path(arg).resolve(strict=True) for arg in sys.argv[1:])
with tempfile.TemporaryDirectory() as work:
    root = Path(work)
    store = root / 'store'
    store.mkdir(mode=0o700)
    for child in ("entries", "objects"):
        (store/child).mkdir(mode=0o700)
    target = root / 'target'
    (root / 'Cargo.toml').write_text('[workspace]\nresolver="2"\nmembers=["leaf","middle","consumer","peer"]\n[profile.dev]\ndebug=0\n')
    for name in ('leaf', 'middle', 'consumer', 'peer'):
        pkg = root / name
        (pkg / 'src').mkdir(parents=True)
        manifest = f'[package]\nname="{name}"\nversion="0.1.0"\nedition="2021"\n'
        dep = {'middle':'leaf','consumer':'middle'}.get(name)
        if dep:
            manifest += f'[dependencies]\n{dep}={{path="../{dep}"}}\n'
        (pkg / 'Cargo.toml').write_text(manifest)
        (pkg / 'src/lib.rs').write_text('pub fn number()->u32 {' + (dep+'::number()' if dep else '42') + '}\n')
    env = dict(PATH=str(sdk)+':/usr/bin:/bin', HOME=work, CARGO_HOME=str(root/'cargo'), RUSTC=str(sdk/'rustc'),
               CARGO_TARGET_DIR=str(target), CARGO_INCREMENTAL='0', LC_ALL='C', KIRI_BINARY_DEP_DISCOVERY="missing", KIRI_STORE_URL=store.as_uri(), KIRI_ISOLATED_DEPFILE_STORE=str(store))
    def run(cmd, e=env):
        return subprocess.run(cmd, env=e, cwd=root, capture_output=True, check=True).stdout
    run([sdk/'cargo','generate-lockfile','--offline'])
    results = {}
    for arm in ('stock', 'writer', 'peer-edit', 'leaf-edit'):
        if arm.endswith('-edit'):
            (root/arm.split('-')[0]/'src/lib.rs').write_text('pub fn number()->u32 {43}\n')
        events = root / (arm+'.events')
        cmd = [sdk/'cargo','build','--workspace','--offline','--locked','-j4']
        run(cmd if arm == 'stock' else [worker,'--run',*cmd], dict(env,KIRI_STORE_ROLE='writer' if arm=='writer' else 'reader',KIRI_NATIVE_METRICS=str(events)))
        # Newer Cargo gives each unit its own output directory.
        built = [p for p in (target/'debug').rglob('*-*') if p.suffix in ('.rlib','.d','.rmeta')]
        outputs = {p.name:(hashlib.sha256(p.read_bytes()).hexdigest(),p.stat().st_mode & 0o7777) for p in built if 'consumer-' in p.name}
        assert len(outputs)==3
        (root/'check.rs').write_text('fn main(){println!("{}",consumer::number())}\n')
        run([sdk/'rustc','check.rs','--extern','consumer='+str(next(p for p in built if re.fullmatch('libconsumer-.*[.]rlib', p.name))),*sorted({'-Ldependency='+str(p.parent) for p in built}),'-o',root/'check'])
        assert run([root/'check']).strip() == (b'43' if arm=='leaf-edit' else b'42')
        rows = [json.loads(l) for l in events.read_bytes().splitlines()] if events.exists() else []
        results[arm] = (outputs,[e for e in rows if e.get('crate')=='consumer'])
        target.rename(root/(arm+'-target'))
    assert results['stock'][0]==results['writer'][0]==results['peer-edit'][0]!=results['leaf-edit'][0]
    assert any(e['phase']=='ordinary_library_emit' and e.get('published') for e in results['writer'][1])
    assert any(e['phase']=='ordinary_library_hit' for e in results['peer-edit'][1])
    assert all(e['phase']!='ordinary_library_hit' for e in results['leaf-edit'][1])
    print('ordinary library: stock parity, empty reader hit after peer edit, selected-input rebuild and fresh consumer passed')
