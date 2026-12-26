#!/usr/bin/env python3
"""Generate and locally verify expressly non-production core CI artifacts."""
import argparse, hashlib, json, os, re, subprocess, tomllib
from build_identity import source_identity, canonical
from pathlib import Path
NAMES=('sponsorblocktv-cast-bridge','sponsorblocktv-engine','sponsorblocktvctl')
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
    # Historical extraction record is immutable provenance, not a prohibition
    # against independently developing the new authoritative repository.
    path=root/'ci/source-origin.json'
    if digest(path)!='03b0493e657a6d46387142e9b934f80b7022e9029b7d2085e92482f6e7e0084f':raise ValueError('historic origin bytes changed')
    origin=json.loads(path.read_text())
    if origin['schema']!=1 or origin['commit']!='d6ca272e6922ce120b95a296d02c4853e5d394e3' or origin['rust_tree']!='80f2dc13f6c56cedbc88a959af9be2c5a4c4b7cb':raise ValueError('historic origin mismatch')
    rows=origin['files']
    if len(rows)!=19 or len({r['path'] for r in rows})!=19 or any(not re.fullmatch('[a-f0-9]{64}',r['sha256']) for r in rows):raise ValueError('historic origin malformed')
    return tomllib.loads((root/'Cargo.toml').read_text())['package']['version']
def verify_infos(directory,identity,version):
    for name in NAMES:
        raw=json.loads((directory/(name+'.core-info.json')).read_text())
        info=raw['result'] if name=='sponsorblocktvctl' else raw
        expected=dict(schema=1,binary=name,core_version=version,build_revision=identity['build_revision'],source_sha=identity['source_sha'],build_id=identity['build_id'],protocol_api=1,supported_protocols=[0,1])
        if any(info.get(k)!=v for k,v in expected.items()) or not isinstance(info.get('capabilities'),list):raise ValueError('binary identity mismatch: '+name)
        if name!='sponsorblocktvctl':
            test=json.loads((directory/(name+'.self-test.json')).read_text())
            if test.get('ok') is not True or test.get('version')!=version:raise ValueError('self-test version mismatch: '+name)
    return True
def make(root,directory,mode,sha,toolchain,sdk=None):
    if not re.fullmatch('[a-f0-9]{40}',sha):raise ValueError('invalid source commit')
    version=verify_origin(root);rows=inventory(root)
    tree=source_identity(sha)
    identity=json.loads((directory/'build-identity.json').read_text())
    expected_id=hashlib.sha256(canonical({k:v for k,v in identity.items() if k!='build_id'})).hexdigest()
    if identity.get('source_sha')!=sha or identity.get('source_tree')!=tree or identity.get('build_id')!=expected_id or identity.get('sdk_sha256')!=sdk or identity.get('core_version')!=version or identity.get('rustc')!=toolchain:raise ValueError('trial build identity mismatch')
    verify_infos(directory,identity,version)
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
    result=dict(schema=1,channel='trial',production_eligible=False,source_sha=sha,core_version=version,protocol_api=1,qualification='trial-only',build_revision=identity['build_revision'],build_id=identity['build_id'],source_tree=tree,mode=mode,rustc=toolchain,source_origin_sha256=digest(root/'ci/source-origin.json'),matrix_sha256=digest(root/'ci/openwrt-matrix.json'),sdk=target,artifacts=artifacts)
    (directory/'trial-manifest.json').write_text(json.dumps(result,indent=2)+'\n')
    return result
def main():
    p=argparse.ArgumentParser();p.add_argument('--check-source',action='store_true');p.add_argument('--mode',choices=('linux-host','openwrt-x86_64-trial'));p.add_argument('--output',type=Path);p.add_argument('--source-sha');p.add_argument('--sdk-sha');p.add_argument('--rustc');a=p.parse_args()
    root=Path(__file__).resolve().parents[1]
    if a.check_source:
        sha=os.environ.get('GITHUB_SHA')
        if sha:source_identity(sha)
        print('Verified historic origin and current version',verify_origin(root),'with',len(inventory(root)),'pinned SDKs');return
    if not all((a.mode,a.output,a.source_sha,a.rustc)):p.error('missing manifest arguments')
    make(root,a.output,a.mode,a.source_sha,a.rustc,a.sdk_sha)
if __name__=='__main__':main()
