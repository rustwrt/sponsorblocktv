#!/usr/bin/env python3
"""Create trial compile-time identity from committed source and resolved inputs."""
import argparse, hashlib, json, os, re, subprocess, tomllib
from pathlib import Path
ROOT=Path(__file__).resolve().parents[1]
def digest(p):
    with p.open('rb') as f:return hashlib.file_digest(f,'sha256').hexdigest()
def canonical(value):return json.dumps(value,sort_keys=True,separators=(',',':')).encode()
def command(*args):return subprocess.check_output(args,text=True,cwd=ROOT,timeout=30).strip()
def source_identity(sha):
    if not re.fullmatch('[a-f0-9]{40}',sha) or command('git','rev-parse','HEAD')!=sha:raise ValueError('source commit mismatch')
    if command('git','status','--porcelain','--untracked-files=no'):raise ValueError('tracked source changed')
    return command('git','rev-parse','HEAD^{tree}')
def create(a):
    tree=source_identity(a.source_sha)
    lib={n:digest((a.libdir/n).resolve()) for n in ('libssl.so','libcrypto.so')}
    headers={}
    for directory in (a.includedir/'openssl',a.includedir/'x86_64-linux-gnu/openssl'):
        if directory.is_dir():
            for f in sorted(directory.rglob('*')):
                if f.is_file():headers[str(f.relative_to(a.includedir))]=digest(f.resolve())
    if not headers:raise ValueError('missing OpenSSL headers')
    cc=a.cc.resolve()
    value=dict(schema=1,source_sha=a.source_sha,source_tree=tree,core_version=tomllib.loads((ROOT/'Cargo.toml').read_text())['package']['version'],
      build_revision=0,target=a.target,profile='release',features=['discovery'],cargo_lock_sha256=digest(ROOT/'Cargo.lock'),
      rustc=command('rustc','+1.96.0','-Vv'),cargo=command('cargo','+1.96.0','--version'),
      gcc=command(str(cc),'--version'),gcc_sha256=digest(cc),sdk_sha256=a.sdk_sha,config_sha256=digest(a.config) if a.config else None,
      feeds_sha256=digest(a.feeds) if a.feeds else None,openssl_libraries=lib,openssl_headers_sha256=hashlib.sha256(canonical(headers)).hexdigest(),
      rustflags=a.rustflags)
    pair=hashlib.sha256(canonical(value)).hexdigest()
    a.output.write_text(json.dumps({**value,'build_id':pair},indent=2)+'\n')
    print(pair)
def main():
    p=argparse.ArgumentParser()
    p.add_argument('--source-sha',required=True);p.add_argument('--target',required=True);p.add_argument('--libdir',type=Path,required=True)
    p.add_argument('--includedir',type=Path,required=True);p.add_argument('--cc',type=Path,required=True);p.add_argument('--sdk-sha');p.add_argument('--config',type=Path)
    p.add_argument('--feeds',type=Path);p.add_argument('--rustflags',default='');p.add_argument('--output',type=Path,required=True)
    a=p.parse_args()
    if a.target=='x86_64-unknown-linux-musl':
        if not a.sdk_sha or not re.fullmatch('[a-f0-9]{64}',a.sdk_sha) or not a.config or not a.feeds:raise ValueError('missing SDK identity')
    elif a.target!='x86_64-unknown-linux-gnu' or any((a.sdk_sha,a.config,a.feeds)):raise ValueError('invalid trial target')
    create(a)
if __name__=='__main__':main()
