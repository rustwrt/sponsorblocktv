#!/usr/bin/env python3
"""VM TEST ONLY: package two authenticated isolated x86 fixture images.
Never invoke a release publisher; signing is performed by the one lab CI job.
"""
import argparse
import json
import os
import subprocess
import time
from pathlib import Path

import build

ROLES = set(build.BINARIES)


def fail(message):
    raise ValueError(message)


def manifest_for(source, revision, sequence, issued, archive, binaries):
    if revision not in (101, 102) or (revision, sequence) not in ((101,101),(101,102),(102,103)):
        fail("fixture revision/sequence")
    if len(source)!=40 or any(c not in "0123456789abcdef" for c in source):
        fail("fixture source")
    if set(binaries)!=ROLES or archive["name"]!=build.archive_name("0.2.0",revision,"x86_64"):
        fail("fixture inventory")
    return {"schema":2,"repository":"rustwrt/sponsorblocktv-core",
            "channel":"vm-test","release_tag":"vm-test","test_only":True,
            "core_version":"0.2.0","build_revision":revision,"protocol_api":1,
            "source_sha":source,"sequence":sequence,"issued_at":issued,"expires_at":issued+86400,
            "arch_count":1,"binary_count":3,"unsupported_arches":[],
            "targets":{"x86_64":{"archive":archive,"binaries":binaries}}}


def verified_build(folder, revision, source, pin_hash):
    identity=build.load_json(folder/"build-identity.json")
    if (identity.get("test_only") is not True or identity.get("lab_pin_sha256")!=pin_hash or
        identity.get("source_sha")!=source or identity.get("arch")!="x86_64" or
        identity.get("build_revision")!=revision or identity.get("core_version")!="0.2.0" or
        identity.get("protocol_api")!=1 or not identity.get("static") or
        set(identity.get("binaries",{}))!=ROLES):
        fail("fixture build identity")
    entry=next(t for t in build.active_targets(build.matrix()) if t["arch"]=="x86_64")
    checks={"sponsorblocktvctl --json core-info","sponsorblocktv-engine core-info",
            "sponsorblocktv-cast-bridge core-info","sponsorblocktv-cast-bridge self-test"}
    smoke=identity.get("smoke",{})
    if smoke.get("status")!="pass" or set(smoke.get("checks",{}))!=checks or any(
            x.get("rc")!=0 for x in smoke["checks"].values()):
        fail("fixture smoke receipt")
    bins={}
    for role in sorted(ROLES):
        f=folder/role
        e=identity["binaries"][role]
        actual=build.verify_elf(entry,f)
        if f.stat().st_size!=e["size"] or build.sha256_file(f)!=e["sha256"] or actual!=e["elf"]:
            fail("fixture binary digest/ELF")
        args=["--json","core-info"] if role=="sponsorblocktvctl" else ["core-info"]
        cmd=subprocess.run([str(f),*args],capture_output=True,text=True,timeout=15,
                           env={**os.environ,"OPENSSL_CONF":"/dev/null"})
        if cmd.returncode!=0: fail("fixture core-info")
        v=json.loads(cmd.stdout)
        if role=="sponsorblocktvctl": v=v["result"]
        if any(v.get(k)!=x for k,x in {"binary":role,"test_only":True,"build_revision":revision,
                                       "source_sha":source,"build_arch":"x86_64","protocol_api":1}.items()):
            fail("fixture binary identity")
        bins[role]={"size":e["size"],"sha256":e["sha256"]}
    return bins


def assemble(a):
    if subprocess.check_output(["git","rev-parse","HEAD"],text=True).strip()!=a.source:
        fail("fixture checkout mismatch")
    if a.public.resolve()!=Path("ci/vm-test.pub").resolve() or not a.public.is_file():
        fail("fixture public key path")
    pin_hash=build.sha256_file(a.public)
    a.out.mkdir(parents=True,exist_ok=False)
    issued=int(time.time())
    for revision,folder,sequence in ((101,a.old,101),(102,a.new,103)):
        bins=verified_build(folder,revision,a.source,pin_hash)
        target=a.out/f"r{revision}";target.mkdir()
        name=build.archive_name("0.2.0",revision,"x86_64")
        archive_path=target/name
        build.write_tarball(archive_path,"x86_64",folder)
        arc={"name":name,"size":archive_path.stat().st_size,"sha256":build.sha256_file(archive_path)}
        (target/"manifest.json").write_text(json.dumps(manifest_for(a.source,revision,sequence,issued,arc,bins),indent=2)+"\n")
        if revision==101:
            same=a.out/"same-r101";same.mkdir()
            (same/"manifest.json").write_text(json.dumps(manifest_for(a.source,101,102,issued,arc,bins),indent=2)+"\n")
    (a.out/"lab.pub").write_bytes(a.public.read_bytes())
    (a.out/"LAB-ONLY.txt").write_text("VM TEST ONLY x86_64 r101/r102; never install or publish; fixed private paths, empty devices only. Full production coverage unchanged.\n")
    print("VM TEST ONLY verified x86 pair + same-revision manifest")


if __name__=="__main__":
    p=argparse.ArgumentParser()
    p.add_argument("--source",required=True);p.add_argument("--public",type=Path,required=True)
    p.add_argument("--old",type=Path,required=True);p.add_argument("--new",type=Path,required=True)
    p.add_argument("--out",type=Path,required=True)
    assemble(p.parse_args())
