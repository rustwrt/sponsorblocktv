#!/usr/bin/env python3
"""Build all exact pinned native OpenWrt modes as *trial*, not release assets."""
from __future__ import annotations
import argparse
import hashlib
import json
import os
import re
import shutil
import shlex
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BUILDER = "d6ca272e6922ce120b95a296d02c4853e5d394e3"
BASE_BINS = ("sponsorblocktv-cast-bridge", "sponsorblocktv-engine")
CLI_BIN = "sponsorblocktvctl"
BINS = (*BASE_BINS, CLI_BIN)
MODES = {"apk": ("standard", "apk", "apk-25", "openwrt"),
         "ipk": ("kwrt-opkg", "opkg", "ipk-25", "kwrt")}
SHA = re.compile(r"[0-9a-f]{64}\Z")

def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()

def git(root, *args):
    return subprocess.check_output(["git", "-C", str(root), *args], text=True).strip()

def rows(root=ROOT):
    from trial_manifest import inventory
    data = inventory(root)
    assert sum(row["rust_compiler"] == "sdk-patched-1.96.0" for row in data) == 31
    assert sum(row["rust_compiler"] == "nightly-2026-12-16" for row in data) == 4
    for row in data:
        assert row["firmware"] == "25.12.6" and row["abi_family"] in {"25.x","25.12"}
    return data

def matrix(root=ROOT, subset="all"):
    # Different package managers may change the solved SDK config/ABI. Until
    # this extracted core has measured cold evidence, keep independent jobs.
    if subset not in ("all","gate","rest"):raise ValueError("invalid matrix subset")
    selected=[row for row in rows(root) if subset=="all" or (row["architecture"]=="x86_64")== (subset=="gate")]
    return {"include": [{"architecture": row["architecture"], "format": fmt,
                         "sdk_sha256": row["sdk_sha256"]}
                        for row in selected for fmt in MODES]}

def entry(row, fmt, source):
    if not re.fullmatch("[0-9a-f]{40}", source):
        raise ValueError("invalid immutable source")
    mode, manager, track, vendor = MODES[fmt]
    result = {k: row[k] for k in ("architecture", "sdk_id", "sdk_sha256", "sdk_url",
              "target", "subtarget", "firmware", "abi_family")}
    result.update(format=fmt, sdk_mode=mode, manager=manager, track=track, vendor=vendor,
                  series="25.12", kmod_policy="baseline-v1",
                  id=f"{track}-{row['firmware']}-{row['architecture']}-{row['sdk_sha256'][:10]}")
    fingerprint = hashlib.sha256(json.dumps({"source": source, "builder": BUILDER,
                     "entry": result}, sort_keys=True).encode()).hexdigest()
    result["packages"] = [{"name":"sponsorblocktv", "published_architecture":row["architecture"],
                           "state_key":f"trial|{fmt}|{row['sdk_id']}|sponsorblocktv",
                           "fingerprint":fingerprint}]
    return result

def overlay(core, packages, source):
    if git(core,"rev-parse","HEAD") != source or git(core,"diff","HEAD","--name-only"):
        raise RuntimeError("core checkout differs from requested commit")
    if git(packages,"rev-parse","HEAD") != BUILDER or git(packages,"status","--porcelain"):
        raise RuntimeError("unexpected package builder checkout")
    crate = packages / "utils/sponsorblocktv/rust"
    recipe = crate.parent / "Makefile"
    # Overlay only tracked Rust crate inputs, never CI or an untrusted
    # artifact. The builder checkout is disposable and not used for release.
    old = recipe.read_text()
    marker = "$(CP) ./rust/src $(PKG_BUILD_DIR)/rust/"
    if old.count(marker) != 1:
        raise RuntimeError("unexpected pinned Build/Prepare recipe")
    shutil.rmtree(crate)
    crate.mkdir()
    files = git(core,"ls-files","--","Cargo.toml","Cargo.lock","LICENSE","build.rs","src").splitlines()
    if not {"Cargo.toml","Cargo.lock","LICENSE"} <= set(files) or not any(x.startswith("src/") for x in files):
        raise RuntimeError("incomplete tracked core source")
    for name in files:
        src = core / name
        if src.is_symlink() or not src.is_file() or ".." in Path(name).parts:
            raise RuntimeError("unsafe core source input")
        dst = crate / name
        dst.parent.mkdir(parents=True,exist_ok=True)
        shutil.copy2(src,dst)
    if "build.rs" in files:
        old=old.replace(marker, marker+"\n\t$(CP) ./rust/build.rs $(PKG_BUILD_DIR)/rust/")
    # CLI must be declared explicitly in the merged source and must be built
    # by the identical native or external Rust path, not copied from host.
    names={b["name"] for b in tomllib.loads((core/"Cargo.toml").read_text()).get("bin",[])}
    if not set(BINS)<=names:
        raise RuntimeError("merged core must declare the exact CLI binary")
    replacements={
        "--bin sponsorblocktv-cast-bridge --bin sponsorblocktv-engine":
            "--bin sponsorblocktv-cast-bridge --bin sponsorblocktv-engine --bin "+CLI_BIN,
        "$(INSTALL_BIN) $(SPONSORBLOCKTV_PREBUILT_DIR)/sponsorblocktv-engine $(PKG_INSTALL_DIR)/bin/":
            "$(INSTALL_BIN) $(SPONSORBLOCKTV_PREBUILT_DIR)/sponsorblocktv-engine $(PKG_INSTALL_DIR)/bin/\n\t$(INSTALL_BIN) $(SPONSORBLOCKTV_PREBUILT_DIR)/"+CLI_BIN+" $(PKG_INSTALL_DIR)/bin/",
        "chmod 0755 $(1)/etc/init.d/sponsorblocktv $(1)/usr/sbin/sponsorblocktv-* $(1)/usr/libexec/rpcd/sponsorblocktv.live":
            "chmod 0755 $(1)/etc/init.d/sponsorblocktv $(1)/usr/sbin/sponsorblocktv-* $(1)/usr/libexec/rpcd/sponsorblocktv.live $(1)/usr/sbin/"+CLI_BIN,
        "$(INSTALL_BIN) $(PKG_INSTALL_DIR)/bin/sponsorblocktv-engine $(1)/usr/sbin/sponsorblocktv-engine":
            "$(INSTALL_BIN) $(PKG_INSTALL_DIR)/bin/sponsorblocktv-engine $(1)/usr/sbin/sponsorblocktv-engine\n\t$(INSTALL_BIN) $(PKG_INSTALL_DIR)/bin/"+CLI_BIN+" $(1)/usr/sbin/"+CLI_BIN,
    }
    for needle,replacement in replacements.items():
        if old.count(needle)!=1:raise RuntimeError("unexpected trial recipe layout")
        old=old.replace(needle,replacement)
    recipe.write_text(old)
    # The exact pinned external prebuild originally handles the two legacy
    # binaries. Extend its local allowlist and Cargo argv only in this
    # disposable trial checkout, leaving native flags and target specs intact.
    builder=packages/"ci/build_sdk.py"
    text=builder.read_text()
    for needle,replacement in {
        '("sponsorblocktv-cast-bridge", "sponsorblocktv-engine")':
            '("sponsorblocktv-cast-bridge", "sponsorblocktv-engine", "'+CLI_BIN+'")',
        '"--bin", "sponsorblocktv-cast-bridge", "--bin", "sponsorblocktv-engine",':
            '"--bin", "sponsorblocktv-cast-bridge", "--bin", "sponsorblocktv-engine", "--bin", "'+CLI_BIN+'",',
    }.items():
        if text.count(needle)!= (2 if needle.startswith("(") else 1):
            raise RuntimeError("unexpected external Rust builder layout")
        text=text.replace(needle,replacement)
    builder.write_text(text)
    return {name:digest(core/name) for name in files}

def run(*args):
    return subprocess.run(list(map(str,args)),check=True,capture_output=True,text=True,timeout=120).stdout

def elf(path):
    if path.is_symlink() or not path.is_file() or not 0 < path.stat().st_size <= 32*1024*1024:
        raise ValueError("bad native binary")
    h = run("readelf","-h",path)
    p = run("readelf","-lW",path)
    d = run("readelf","-dW",path)
    fields = {}
    for key in ("Class","Data","Machine","Flags"):
        found = re.findall(r"^\s*"+key+r":\s*(.+)$",h,re.M)
        if len(found)!=1:
            raise ValueError("missing ELF "+key)
        fields[key] = found[0].strip()
    interpreter = re.findall(r"Requesting program interpreter: ([^\]]+)",p)
    needed = sorted(re.findall(r"\(NEEDED\).*?\[([^\]]+)\]",d))
    if len(interpreter)!=1 or not interpreter[0].startswith("/lib/ld-musl-") or not needed or "libc.so.6" in needed:
        raise ValueError("not dynamically linked target musl")
    if "(RPATH)" in d or "(RUNPATH)" in d or "GLIBC_" in run("readelf","--version-info",path):
        raise ValueError("host/RPATH linkage")
    return {"class":fields["Class"],"data":fields["Data"],"machine":fields["Machine"],
            "flags":fields["Flags"],"interpreter":interpreter[0],"needed":needed,
            "size":path.stat().st_size,"sha256":digest(path)}

def verify_abi(actual, probe):
    for key in ("class","data","machine","interpreter"):
        if actual[key]!=probe[key]:
            raise ValueError("binary differs from SDK compiler "+key)
    # Record flags verbatim; flags may differ between C and Rust compiler.
    # No runtime qualification or cross-format equivalence is claimed.

def native_rustc(sdk,usr):
    target=usr.parent
    if target.parent!=sdk/"staging_dir" or not target.name.startswith("target-"):
        raise RuntimeError("unexpected target staging prefix")
    rust=target/"host/bin/rustc"
    if not rust.is_file() or not rust.resolve().is_relative_to(target.resolve()):
        raise RuntimeError("missing SDK target-local Rust host compiler")
    return rust

def capture(sdk, package, tool, fmt, row, output, package_formats, source, build_id):
    gccs = [p for p in sdk.glob("staging_dir/toolchain-*/bin/*-openwrt-linux-*-gcc") if "musl" in p.name]
    roots = list(sdk.glob("staging_dir/target-*/usr/include/openssl/ssl.h"))
    if len(gccs)!=1 or len(roots)!=1:
        raise RuntimeError("ambiguous target compiler/openssl ABI")
    gcc = gccs[0]
    usr = roots[0].parents[2]
    tc = gcc.parent.parent
    cfg=sdk/".config"
    config=cfg.read_text()
    if f'CONFIG_TARGET_ARCH_PACKAGES="{row["architecture"]}"' not in config.splitlines():
        raise RuntimeError("resolved SDK package architecture mismatch")
    if ('CONFIG_USE_APK=y' in config.splitlines()) != (fmt=="apk"):
        raise RuntimeError("resolved SDK package manager mismatch")
    opts=re.findall(r'^CONFIG_TARGET_OPTIMIZATION="([^"]*)"$',config,re.M)
    if len(opts)!=1:raise RuntimeError("missing target optimization config")
    flags=shlex.split(opts[0])
    with tempfile.TemporaryDirectory(prefix="trial-package-") as tmp:
        tmp=Path(tmp)
        c=tmp/"probe.c"; c.write_text("#include <stdio.h>\nint main(void){puts(\"probe\");return 0;}\n")
        probe=tmp/"probe"
        env={**os.environ,"STAGING_DIR":str(sdk/"staging_dir")}
        subprocess.run([str(gcc),*flags,str(c),"-o",str(probe)],check=True,timeout=120,env=env)
        expected=elf(probe)
        if fmt=="ipk":
            _, data=package_formats.unpack_ipk(package,tmp/"extract")
        else:
            if tool is None:
                raise RuntimeError("missing verified SDK APK tool")
            data=tmp/"extract";data.mkdir()
            # Local outputs are unsigned test packages; never treat this
            # package extraction as stable signature validation.
            run(tool,"--allow-untrusted","extract","--no-chown","--destination",data,package)
        receipt={}
        for name in BINS:
            binary=data/"usr/sbin"/name
            if not binary.resolve().is_relative_to(data.resolve()):
                raise ValueError("unsafe package binary path")
            if binary.stat().st_mode & 0o111 != 0o111:
                raise ValueError("non-executable native payload")
            actual=elf(binary);verify_abi(actual,expected)
            payload=binary.read_bytes()
            if source.encode() not in payload or build_id.encode() not in payload:
                raise ValueError("compiled trial identity not present in binary")
            shutil.copy2(binary,output/name);receipt[name]=actual
        ssl={}
        for stem in ("libssl.so","libcrypto.so"):
            p=usr/"lib"/stem
            if not p.is_file() or not p.resolve().is_relative_to(sdk.resolve()):
                raise ValueError("missing target OpenSSL library")
            ssl[stem]=digest(p.resolve())
        if row["architecture"]=="x86_64":
            loaders={p.resolve() for p in tc.rglob(expected["interpreter"].split("/")[-1]) if p.is_file()}
            if len(loaders)!=1:
                raise RuntimeError("ambiguous x86 target loader")
            loader=next(iter(loaders))
            if not loader.is_relative_to(tc.resolve()):
                raise RuntimeError("loader outside SDK")
            for name in BINS:
                argv=["--json","core-info"] if name==CLI_BIN else ["core-info"]
                raw=run(loader,"--library-path",f"{usr}/lib:{tc}/lib:{tc}/usr/lib",output/name,*argv)
                info=json.loads(raw)
                if name==CLI_BIN:
                    if info.get("ok") is not True:raise ValueError("CLI core-info failed")
                    info=info["result"]
                verify_identity(info,name,source,build_id)
                (output/(name+".core-info.json")).write_text(json.dumps(info,sort_keys=True)+"\n")
            for name in BASE_BINS:
                raw=run(loader,"--library-path",f"{usr}/lib:{tc}/lib:{tc}/usr/lib",output/name,"self-test")
                if json.loads(raw).get("ok") is not True:
                    raise RuntimeError("native self-test failed")
                (output/(name+".self-test.json")).write_text(raw)
        # Pinned OpenWrt rust Host/Install uses --prefix=$(STAGING_DIR)/host;
        # STAGING_DIR is the target staging dir, not staging_dir/hostpkg.
        if row["rust_compiler"].startswith("nightly-"):
            compiler=run("rustup","run",row["rust_compiler"],"rustc","-Vv")
        else:
            compiler=run(native_rustc(sdk,usr),"-Vv")
        feed=git(sdk/"feeds/packages","rev-parse","HEAD")
        return dict(binaries=receipt, compiler_probe=expected,
                    gcc=run(gcc,"-dumpmachine").strip(),gcc_flags=flags,gcc_sha256=digest(gcc.resolve()),
                    rustc=compiler,openssl=ssl,config_sha256=digest(cfg),
                    packages_feed_commit=feed,runtime_self_test=row["architecture"]=="x86_64")

def verify_identity(info,name,source,build_id):
    if (info.get("schema"),info.get("binary"),info.get("protocol_api"),
        info.get("source_sha"),info.get("build_id"),info.get("build_revision")) != (1,name,1,source,build_id,0):
        raise ValueError("native runtime identity mismatch")

def build(core, packages, architecture, fmt, source, output):
    row=next(r for r in rows(core) if r["architecture"]==architecture)
    e=entry(row,fmt,source)
    files=overlay(core,packages,source)
    build_id=e["packages"][0]["fingerprint"]
    os.environ["SBTV_BUILD_SOURCE_SHA"]=source
    os.environ["SBTV_BUILD_ID"]=build_id
    os.environ["SBTV_BUILD_REVISION"]="0"
    sys.path.insert(0,str(packages/"ci"))
    import build_sdk
    import package_formats
    if (build_sdk.external_rust_spec(architecture) is not None) != row["rust_compiler"].startswith("nightly-"):
        raise RuntimeError("inventory and pinned native builder Rust selection differ")
    if row["rust_compiler"].startswith("nightly-") and build_sdk.EXTERNAL_RUST_TOOLCHAIN!=row["rust_compiler"]:
        raise RuntimeError("wrong external Rust toolchain")
    output.mkdir(parents=True,exist_ok=False)
    evidence=[]
    collect=build_sdk.collect_package
    def wrapped(sdk,name,extension,arch,version,before,tool):
        package,info=collect(sdk,name,extension,arch,version,before,tool)
        if name!="sponsorblocktv" or extension!=fmt or arch!=architecture or evidence:
            raise RuntimeError("unexpected native build output")
        evidence.append(capture(sdk,package,tool,fmt,row,output,package_formats,source,build_id))
        return package,info
    build_sdk.collect_package=wrapped
    with tempfile.TemporaryDirectory(prefix="native-core-result-") as tmp:
        tmp=Path(tmp)
        result=build_sdk.build(e,packages,tmp)
        if result["unsupported"] or len(result["built"])!=1 or len(evidence)!=1:
            raise RuntimeError("native matrix target did not build exactly")
        record=result["built"][0]
        if record["sha256"]!=digest(tmp/"packages"/record["asset"]):
            raise RuntimeError("native package digest mismatch")
        receipt=dict(schema=1,channel="trial",production_eligible=False,
                     source_sha=source,builder_sha=BUILDER,core_version=tomllib.loads((core/"Cargo.toml").read_text())["package"]["version"],trial_build_id=build_id,identity_kind="trial-source-sdk-mode",matrix_sha256=digest(core/"ci/openwrt-matrix.json"),
                     source_files=files,entry=e,package=record,**evidence[0])
        (output/"native-trial.json").write_text(json.dumps(receipt,sort_keys=True,indent=2)+"\n")

def aggregate(directory,source,root=ROOT):
    expected={(r["architecture"],fmt):r for r in rows(root) for fmt in MODES}
    tracked=git(root,"ls-files","--","Cargo.toml","Cargo.lock","LICENSE","build.rs","src").splitlines()
    files={name:digest(root/name) for name in tracked}
    seen=set()
    for directory_item in directory.iterdir():
        if directory_item.is_symlink() or not directory_item.is_dir():
            raise ValueError("unexpected downloaded artifact directory")
        manifest=directory_item/"native-trial.json"
        record=json.loads(manifest.read_text())
        e=record["entry"]; key=(e["architecture"],e["format"])
        row=expected.get(key)
        if (row is None or key in seen or e!=entry(row,key[1],source)
            or record["source_sha"]!=source or record["builder_sha"]!=BUILDER
            or record["channel"]!="trial" or record["production_eligible"] is not False
            or record["source_files"]!=files or record["trial_build_id"]!=e["packages"][0]["fingerprint"]
            or record["core_version"]!=tomllib.loads((root/"Cargo.toml").read_text())["package"]["version"]
            or record["matrix_sha256"]!=digest(root/"ci/openwrt-matrix.json")
            or directory_item.name!=f"sponsor-core-TRIAL-{key[0]}-{key[1]}-{source}"):
            raise ValueError("unexpected/duplicate trial identity")
        if not SHA.fullmatch(record["package"]["sha256"]) or set(record["binaries"])!=set(BINS):
            raise ValueError("incomplete artifact receipt")
        actual_files={x.name for x in directory_item.iterdir()}
        expected_files={"native-trial.json",*BINS}
        if row["architecture"]=="x86_64":
            expected_files.update(name+".self-test.json" for name in BASE_BINS)
            expected_files.update(name+".core-info.json" for name in BINS)
        if actual_files!=expected_files:raise ValueError("unexpected trial files")
        for name in BINS:
            binary=directory_item/name
            evidence=elf(binary)
            if evidence!=record["binaries"][name]:raise ValueError("binary evidence mismatch")
            verify_abi(evidence,record["compiler_probe"])
            payload=binary.read_bytes()
            if source.encode() not in payload or record["trial_build_id"].encode() not in payload:
                raise ValueError("compiled trial identity mismatch")
            if key[0]=="x86_64":
                verify_identity(json.loads((directory_item/(name+".core-info.json")).read_text()),name,source,record["trial_build_id"])
        for name in BASE_BINS if key[0]=="x86_64" else ():
            if json.loads((directory_item/(name+".self-test.json")).read_text()).get("ok") is not True:
                raise ValueError("missing verified native x86 self-test")
        seen.add(key)
    missing=set(expected)-seen
    print(f"Verified native trial coverage: {len(seen)}/70 architecture-format records; {len(seen)*len(BINS)} binaries")
    if missing:raise ValueError("missing trial targets: "+", ".join("/".join(x) for x in sorted(missing)))
    print("Build/ELF evidence only; no production authorization, signing or non-x86 runtime qualification.")

def main():
    p=argparse.ArgumentParser();p.add_argument("--plan",action="store_true");p.add_argument("--subset",choices=("all","gate","rest"),default="all")
    p.add_argument("--packages",type=Path);p.add_argument("--architecture");p.add_argument("--format",choices=MODES)
    p.add_argument("--source");p.add_argument("--output",type=Path);p.add_argument("--aggregate",type=Path);a=p.parse_args()
    if a.plan:print(json.dumps(matrix(subset=a.subset),separators=(",",":")));return
    if a.aggregate:
        if not a.source:p.error("missing source")
        aggregate(a.aggregate,a.source);return
    if not all((a.packages,a.architecture,a.format,a.source,a.output)):p.error("missing build argument")
    build(ROOT,a.packages.resolve(),a.architecture,a.format,a.source,a.output.resolve())
if __name__=="__main__":main()
