#!/usr/bin/env python3
"""Generate and locally verify expressly non-production core CI artifacts."""
import argparse, hashlib, json, os, re, subprocess
from pathlib import Path
NAMES=('sponsorblocktv-cast-bridge','sponsorblocktv-engine')
def digest(path):
    with path.open('rb') as stream:return hashlib.file_digest(stream,'sha256').hexdigest()
def output(*args):
    return subprocess.run(args,check=True,text=True,capture_output=True,timeout=60).stdout
def inventory(root):
    data=json.loads((root/'ci/openwrt-matrix.json').read_text())
    rows=data['targets']
    assert data['schema']==1 and len(rows)==35 and len({r['architecture'] for r in rows})==35 and len({r['sdk_sha256'] for r in rows})==35
    for r in rows:
        assert r['formats']==['apk','ipk'] and r['libc']=='musl' and r['qualification']=='pending'
        assert re.fullmatch('[a-f0-9]{64}',r['sdk_sha256']) and r['sdk_url'].startswith('https://downloads.openwrt.org/releases/'+r['firmware']+'/targets/')
        if r['rust_target'].endswith('.json'):assert (root/r['rust_target']).is_file()
    return rows
def verify_origin(root):
    origin=json.loads((root/'ci/source-origin.json').read_text())
    for row in origin['files']:
        p=root/row['path']
        if p.is_symlink() or not p.is_file() or p.stat().st_size!=row['size'] or digest(p)!=row['sha256']:raise ValueError('extracted source differs: '+row['path'])
    version=next(line.split('"')[1] for line in (root/'Cargo.toml').read_text().splitlines() if line.startswith('version = '))
    return version
def make(root,directory,mode,sha,toolchain,sdk=None):
    if not re.fullmatch('[a-f0-9]{40}',sha):raise ValueError('invalid source commit')
    version=verify_origin(root);rows=inventory(root)
    if mode not in ('linux-host','openwrt-x86_64-trial'):raise ValueError('unknown mode')
    artifacts=[]
    for name in NAMES:
        p=directory/name
        if p.is_symlink() or not p.is_file() or not 0<p.stat().st_size<=32*1024*1024:raise ValueError('invalid output')
        header=output('readelf','-h',str(p));program=output('readelf','-l',str(p));dynamic=output('readelf','-d',str(p))
        if 'ELF64' not in header or 'Advanced Micro Devices X86-64' not in header or 'little endian' not in header:raise ValueError('wrong ELF architecture')
        interpreter=re.search(r'Requesting program interpreter: ([^\]]+)',program)
        libraries=re.findall(r'\(NEEDED\).*?\[([^\]]+)\]',dynamic)
        if not interpreter or not libraries or '(RPATH)' in dynamic or '(RUNPATH)' in dynamic:raise ValueError('invalid linkage')
        if mode=='openwrt-x86_64-trial':
            if interpreter[1]!='/lib/ld-musl-x86_64.so.1' or any('libc.so.6'==lib for lib in libraries) or 'GLIBC_' in output('readelf','--version-info',str(p)):raise ValueError('OpenWrt trial is not musl')
        elif 'ld-linux-x86-64.so.2' not in interpreter[1]:raise ValueError('host trial must not masquerade as OpenWrt')
        artifacts.append(dict(name=name,size=p.stat().st_size,sha256=digest(p),elf_class=64,machine='x86_64',endianness='little',interpreter=interpreter[1],needed=libraries))
    target=next(r for r in rows if r['architecture']=='x86_64') if mode=='openwrt-x86_64-trial' else None
    if target is not None and sdk!=target['sdk_sha256']:raise ValueError('wrong SDK digest')
    result=dict(schema=1,channel='trial',production_eligible=False,source_sha=sha,core_version=version,protocol_api='not-yet-qualified',mode=mode,rustc=toolchain,source_origin_sha256=digest(root/'ci/source-origin.json'),matrix_sha256=digest(root/'ci/openwrt-matrix.json'),sdk=target,artifacts=artifacts)
    (directory/'trial-manifest.json').write_text(json.dumps(result,indent=2)+'\n')
    return result
def main():
    p=argparse.ArgumentParser();p.add_argument('--check-source',action='store_true');p.add_argument('--mode',choices=('linux-host','openwrt-x86_64-trial'));p.add_argument('--output',type=Path);p.add_argument('--source-sha');p.add_argument('--sdk-sha');p.add_argument('--rustc');a=p.parse_args()
    root=Path(__file__).resolve().parents[1]
    if a.check_source:print('Verified exact source',verify_origin(root),'and',len(inventory(root)),'pinned SDKs');return
    if not all((a.mode,a.output,a.source_sha,a.rustc)):p.error('missing manifest arguments')
    make(root,a.output,a.mode,a.source_sha,a.rustc,a.sdk_sha)
if __name__=='__main__':main()
