#!/usr/bin/env python3
"""Validate the pinned cache payload without changing the native build/cache keys."""
import hashlib
import json
import subprocess
import sys
from pathlib import Path

def sha(path):
    h=hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda:f.read(1<<20),b""):
            h.update(chunk)
    return h.hexdigest()

def verify(cache, lock_path):
    raw=lock_path.read_bytes()
    spec=json.loads(raw)
    digest=hashlib.sha256(raw).hexdigest()
    marker=cache/(".toolchain-"+digest[:16])
    if not marker.is_file() or marker.is_symlink() or marker.read_text().strip()!=digest:
        raise ValueError("toolchain marker does not match exact lock")
    src=cache/"src"
    artifacts=[(spec["rust"]["channel_manifest"],"channel-rust-nightly.toml")]
    for name in ("musl","openssl"):
        entry=spec[name];artifacts.append((entry,entry["url"].rsplit("/",1)[-1]))
    for entry,name in artifacts:
        path=src/name
        if not path.is_file() or path.is_symlink() or sha(path)!=entry["sha256"]:
            raise ValueError("pinned source archive mismatch: "+name)
    rust=cache/"rust";llvm=cache/"llvm"
    for tool in ("rustc","cargo"):
        if not (rust/"bin"/tool).is_file():raise ValueError("missing rust tool: "+tool)
    for tool in ("clang","clang++","ld.lld","llvm-ar","llvm-ranlib","llvm-strip","llvm-objcopy"):
        if not (llvm/"bin"/tool).is_file():raise ValueError("missing LLVM tool: "+tool)
    if not (rust/"lib/rustlib/src/rust/library").is_dir():
        raise ValueError("missing rust-src")
    def version(exe,*args):
        return subprocess.run([str(exe),*args],check=True,text=True,capture_output=True,timeout=30).stdout
    rust_version=version(rust/"bin/rustc","--version","--verbose")
    if spec["rust"]["rustc_commit"] not in rust_version or "LLVM version: "+spec["rust"]["llvm_version"] not in rust_version:
        raise ValueError("rustc version mismatch")
    version(rust/"bin/cargo","--version")
    for tool in ("clang","ld.lld"):
        if spec["llvm"]["version"] not in version(llvm/"bin"/tool,"--version"):
            raise ValueError(tool+" version mismatch")
    print("Verified cache marker, pinned sources, rustc/cargo and LLVM")

if __name__=="__main__":
    if len(sys.argv)!=3:raise SystemExit("usage: verify-core-toolchain.py CACHE LOCK")
    verify(Path(sys.argv[1]),Path(sys.argv[2]))
