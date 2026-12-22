"""Independent compiler boundary acceptance test; --child is the Cargo-like parent."""
import hashlib,json,os,pathlib,re,signal,subprocess as sp,sys,tempfile
P=pathlib.Path
if sys.argv[1]=='--child':
 cmd=json.loads(P(sys.argv[2]).read_bytes());p=sp.Popen([os.environ['RUSTC_WRAPPER'],*cmd],stdout=sp.PIPE,stderr=sp.PIPE);o,e=p.communicate();base=P(sys.argv[3]);(base/'out').write_bytes(o);(base/'err').write_bytes(e);(base/'status').write_text(str(p.returncode));sys.exit(0)
root=P(sys.argv[1]).resolve(); sdk=P(sp.check_output([P.home()/'.cargo/bin/rustup','which','rustc'],text=True).strip()).parent;w=root/'fault-worker';d=P(tempfile.mkdtemp(dir=root,prefix='controls.'));H=lambda b:hashlib.sha256(b).hexdigest();res={}
engine=d/'engine.rs';engine.write_text('pub fn part()->u32{17}\n');library=d/'libengine.rlib'
sp.run([sdk/'rustc','--crate-name','engine','--crate-type','rlib',engine,'-o',library],check=True)
for role in ('lib','harness'):
 out=d/'target/debug/deps';out.mkdir(parents=True,exist_ok=True);source=d/'unit.rs';name='example_unit';argv=[str(sdk/'rustc'),'--crate-name',name,'--edition=2021',str(source),'--error-format=json','--json=diagnostic-rendered-ansi,artifacts,future-incompat',*(['--crate-type','lib','--emit=dep-info,metadata,link'] if role=='lib' else ['--test','--emit=dep-info,link']),'-C','embed-bitcode=no','-C','metadata=6ccd0cb2ccafdd15','-C','extra-filename=-c9f266b8088ad8de','--out-dir',str(out),'-C','strip=debuginfo','-L','dependency='+str(out)];
 if role=='harness':argv+=['--extern','engine='+str(library)];
 (d/'args').write_text(json.dumps(argv));env=dict(PATH=str(sdk)+':/usr/bin:/bin',HOME=str(d),RUSTC=str(sdk/'rustc'),CARGO_MANIFEST_DIR=str(d),CARGO=os.path.realpath(sys.executable),KIRI_STORE_ROLE='writer',LC_ALL='C');
 for fault,red in [('pre_spawn',False),('after_wait',False),('after_wait',True),('store_emit',True),('publication',False),('signal_after_wait',False),('none',False)]:
  source.write_text(('pub fn value()->u32{17}' if role=='lib' else '#[test] fn check(){assert_eq!(engine::part(),17)}')+(' const X:u32="wrong";' if red else '')+'\n');case=d/(role+'-'+fault+str(red));case.mkdir();store=case/'store';store.mkdir(mode=0o700);(store/'objects').mkdir();(store/'entries').mkdir();base=dict(env,KIRI_STORE_URL=store.as_uri(),KIRI_ISOLATED_DEPFILE_STORE=str(store),KIRI_NATIVE_METRICS=str(case/'events'),KIRI_TEST_COMPLETION_FAULT=fault);rows=[]
  for arm in ('stock','wrapped'):
   for f in out.iterdir():f.unlink()
   if arm=='stock':
    p=sp.Popen(argv,env=base,cwd=d,stdout=sp.PIPE,stderr=sp.PIPE)
    if fault=='signal_after_wait':p.send_signal(signal.SIGTERM)
    o,e=p.communicate();rc=p.returncode
   else:
    trace=case/'exec';q=sp.run(['strace','-qq','-ff','-s','4096','-e','trace=execve','-o',trace,'--',w,'--run',sys.executable,'-I',__file__,'--child',d/'args',case],env=base,cwd=d,capture_output=True,timeout=140);assert q.returncode==0,(q.returncode,q.stderr[-500:]);o=(case/'out').read_bytes();e=(case/'err').read_bytes();rc=int((case/'status').read_text());count=sum(l.startswith('execve("'+str(sdk/'rustc')+'"') and '"--crate-name", "example_unit"' in l and l.endswith('= 0') for f in case.glob('exec.*') for l in f.read_text(errors='replace').splitlines());assert count==1,count
   rows.append(dict(rc=rc,stdout=H(o),stderr=H(e),slots={p.name:[H(p.read_bytes()),p.stat().st_mode&0o7777] for p in out.iterdir()}));assert not red or b'E0308' in e
  events=list(map(json.loads,(case/'events').read_bytes().splitlines())) if (case/'events').exists() else [];print(role,fault,red,rows[0]==rows[1],rows[1]['rc'],[(e['phase'],e.get('reason') or e.get('refusal')) for e in events],flush=True);assert rows[0]==rows[1] and rows[1]['rc']==(-15 if fault=='signal_after_wait' else 1 if red else 0);assert fault=='none' or any('control fault: '+fault in str(e) for e in events),events;res[case.name]=dict(stock=rows[0],result=rows[1],compiler_execs=count,events=events);p=d/'receipt.json';p.write_text(json.dumps(res,sort_keys=True));
print(p,H(p.read_bytes()))
