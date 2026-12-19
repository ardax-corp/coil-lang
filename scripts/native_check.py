"""Run at repo root after a host release build of coil and coil-rt."""
import os, pathlib, subprocess, sys, tempfile
from pathlib import Path
host=next(x[6:] for x in subprocess.check_output(['rustc','-vV'],text=True).splitlines() if x.startswith('host: '))
assert host in ('x86_64-apple-darwin','aarch64-apple-darwin','x86_64-pc-windows-gnu'),host
ext='.exe' if os.name=='nt' else ''
release=Path(os.environ.get('CARGO_TARGET_DIR','target')).resolve()/'release'
env=dict(os.environ,COIL_RT_LIB=str(release/'libcoil.a'),COIL_ROOT_PARITY='report',COIL_MAX_WORKER_THREADS='1')
def package(name,signal=''):
    data=Path('tests/'+name+('.coil' if name.startswith('mem/') else '.coil.in')).read_text()
    src=base/'main.coil'
    src.write_text(data.replace('// SIGNAL',signal))
    subprocess.run([release/('coil'+ext),'package','--target',host,'--memory','rc','--no-build-cache','--root',sys.argv[1],src,'-o',exe],check=True,env=env)
def run(expected=None,**overrides):
    result=subprocess.run([exe],capture_output=True,text=True,env={**env,**overrides},timeout=60)
    out,err=result.stdout,result.stderr
    assert (result.returncode==0)==(expected is not None),(result.returncode,out,err)
    if expected is not None: assert out==expected+'\n',(out,err)
    if 'COIL_ROOT_SNAPSHOT_MAX' in overrides:
        assert 'incomplete source=snapshot' in err and 'retain-all' in err,err
    else:
        assert 'parity=ok' in err and all(s not in err for s in ('mismatch','retain-all','coil rc-leaks')),err
    return out,err
with tempfile.TemporaryDirectory() as tmp:
    base=Path(tmp)
    exe=base/('app'+ext)
    package('aot_lifetime')
    _,err=run('ring:ring377:2')
    import re
    assert re.search(r'coil lifetime: active=[1-9]\d* blocked=',err) and ' blocked=1' in err,err
    package('aot_pending')
    run('1234/2',COIL_RC_LEAKS='1')
    package('mem/cycle_roots')
    run('held 15\ndrops 7')
    run('held 15\ndrops 0',COIL_ROOT_SNAPSHOT_MAX='0')
    for notify in (False,True):
        package('stopped_child','task_cond_notify(key); collect();' if notify else '')
        out,err=run(COIL_RC_LEAKS='1')
        assert 'panic: main stopped' in err and sorted(out.splitlines())==['1','10','100'] and ' blocked=3' in err,(out,err)
        if notify: assert ' blocked=0' in err.split(' blocked=3',1)[1],err
    print(host,'packaged lifetime checks passed')
