#!/usr/bin/env python3
"""Offline stable-release contract validator. NOT called by trial workflow."""
import argparse, hashlib, json, re, subprocess
from pathlib import Path
SHA=re.compile('[a-f0-9]{64}')
COMMIT=re.compile('[a-f0-9]{40}')
SAFE=re.compile('[A-Za-z0-9_.+-]{1,180}')
def digest(path):
    with path.open('rb') as stream:return hashlib.file_digest(stream,'sha256').hexdigest()
def strict_json(raw):
    def object_pairs(items):
        out={}
        for k,v in items:
            if k in out:raise ValueError('duplicate manifest field')
            out[k]=v
        return out
    return json.loads(raw,object_pairs_hook=object_pairs)
def exact(value,pattern,label):
    if not isinstance(value,str) or not pattern.fullmatch(value):raise ValueError('invalid '+label)
def verify_manifest(manifest,matrix,assetdir):
    if manifest.get('schema')!=1 or manifest.get('channel')!='stable' or manifest.get('repository')!='rustwrt/sponsorblocktv-core':raise ValueError('not a stable core release manifest')
    exact(manifest.get('source_sha'),COMMIT,'source commit')
    exact(manifest.get('matrix_sha256'),SHA,'matrix digest')
    exact(manifest.get('signing_key_id'),SHA,'signing key id')
    version=manifest.get('core_version');exact(version,re.compile('[0-9]+\\.[0-9]+\\.[0-9]+'),'core version')
    rev=manifest.get('build_revision');api=manifest.get('protocol_api')
    if type(rev) is not int or rev<=0 or type(api) is not int or api<=0:raise ValueError('invalid revision/API')
    if manifest['tag']!=f'core-v{version}-r{rev}':raise ValueError('invalid immutable version tag')
    if manifest['matrix_sha256']!=digest(matrix):raise ValueError('wrong architecture inventory')
    targets=json.loads(matrix.read_text())['targets'];expected={e['architecture']:e for e in targets}
    if len(expected)!=35:raise ValueError('incomplete architecture inventory')
    covered=set();names=set();variants=set()
    for r in manifest['variants']:
        arch=r['architecture'];e=expected.get(arch)
        if not e or any(r.get(k)!=e[k] for k in ('sdk_sha256','firmware','target','subtarget','abi_family','libc')):raise ValueError('variant SDK/ABI mismatch')
        exact(r.get('abi_id'),SHA,'ABI identity');exact(r.get('qualification_sha256'),SHA,'qualification evidence')
        if r.get('qualification')!='qualified' or (arch,r['abi_id']) in variants:raise ValueError('unqualified or duplicate ABI variant')
        variants.add((arch,r['abi_id']))
        formats=r['formats']
        if not isinstance(formats,list) or not formats or len(formats)!=len(set(formats)) or set(formats)-{'apk','ipk'}:raise ValueError('invalid qualified formats')
        exact(r.get('build_id'),SHA,'compiled bundle identity')
        proofs=r.get('format_proofs')
        if not isinstance(proofs,dict) or set(proofs)!=set(formats):raise ValueError('missing per-format qualification proof')
        for proof in proofs.values():exact(proof,SHA,'format qualification proof')
        for f in formats:
            if (arch,f) in covered:raise ValueError('ambiguous compatible variant')
            covered.add((arch,f))
        abi=r['abi']
        # Exact machine/loader/flags declared by qualified native evidence;
        # router must compare actual runtime ABI and never infer from arch alone.
        if abi.get('elf_class') not in (32,64) or abi.get('endian') not in ('little','big') or abi.get('libc')!='musl' or not isinstance(abi.get('elf_machine'),str) or not abi.get('interpreter','').startswith('/lib/ld-musl-') or not isinstance(abi.get('needed'),list) or not all(isinstance(n,str) and SAFE.fullmatch(n) for n in abi['needed']) or len(set(abi['needed']))!=len(abi['needed']):raise ValueError('invalid ELF ABI')
        for key in ('config_sha256','toolchain_sha256','openssl_abi_sha256','rust_inputs_sha256'):exact(abi.get(key),SHA,key)
        exact(abi.get('elf_flags'),re.compile('0x[0-9a-f]+'),'ELF flags')
        identity=hashlib.sha256(json.dumps({'architecture':arch,'sdk_sha256':r['sdk_sha256'],'abi':abi},sort_keys=True,separators=(',',':')).encode()).hexdigest()
        if r['abi_id']!=identity:raise ValueError('ABI identity digest mismatch')
        pair=r['binaries']
        if set(pair)!= {'sponsorblocktv-cast-bridge','sponsorblocktv-engine','sponsorblocktvctl'}:raise ValueError('incomplete binary bundle')
        for role,entry in pair.items():
            name=entry['name'];exact(name,SAFE,'asset name');exact(entry['sha256'],SHA,'asset digest')
            if name in names or not name.startswith(role+'-') or type(entry['size']) is not int or not 0<entry['size']<=32*1024*1024:raise ValueError('unsafe/duplicate asset')
            names.add(name);p=assetdir/name
            if p.is_symlink() or not p.is_file() or p.stat().st_size!=entry['size'] or digest(p)!=entry['sha256']:raise ValueError('missing or bad release payload')
    if covered!={(a,f) for a in expected for f in ('apk','ipk')}:raise ValueError('incomplete qualified 35x2 architecture/format coverage')
    actual={p.name for p in assetdir.iterdir()}
    if actual!=names:raise ValueError('extra or missing release assets')
    return len(variants),len(names)
def verify_signature(manifest,sig,pub,expected_key):
    exact(expected_key,SHA,'pinned key ID')
    der=subprocess.run(['openssl','pkey','-pubin','-in',str(pub),'-outform','DER'],capture_output=True,check=True,timeout=10).stdout
    if len(der)!=44 or not der.startswith(bytes.fromhex('302a300506032b6570032100')):raise ValueError('not an Ed25519 public key')
    key=hashlib.sha256(der).hexdigest()
    if key!=expected_key:raise ValueError('untrusted signing key')
    if sig.stat().st_size!=64:raise ValueError('invalid Ed25519 signature length')
    subprocess.run(['openssl','pkeyutl','-verify','-pubin','-inkey',str(pub),'-rawin','-in',str(manifest),'-sigfile',str(sig)],check=True,timeout=10)
    return key
def main():
    p=argparse.ArgumentParser();p.add_argument('--manifest',type=Path,required=True);p.add_argument('--signature',type=Path,required=True);p.add_argument('--public-key',type=Path,required=True);p.add_argument('--expected-key-id',required=True);p.add_argument('--matrix',type=Path,required=True);p.add_argument('--assets',type=Path,required=True);a=p.parse_args()
    key=verify_signature(a.manifest,a.signature,a.public_key,a.expected_key_id)
    data=strict_json(a.manifest.read_bytes())
    if data.get('signing_key_id')!=key:raise ValueError('manifest key identity mismatch')
    variants,assets=verify_manifest(data,a.matrix,a.assets)
    print('Stable manifest verified:',variants,'qualified ABI variants,',assets,'exact binaries')
if __name__=='__main__':main()
