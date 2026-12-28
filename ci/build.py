#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Static musl build for rustwrt/sponsorblocktv-core: 33 active
arches no-SDK. armeb_xscale + arm_fa526 remain in the historical
35-arch matrix but are deferred/known-failing and temporarily
skipped by owner decision 2026-12-27; they do not block aggregate
or stable and are explicitly excluded from the signed manifest.

33 of 35 OpenWrt architectures x 3 binaries = 99, pinned nightly + build-std,
self-built musl 1.2.5 sysroot and static OpenSSL 3.5.10
(openssldir /etc/ssl). No OpenWrt SDK, no dynamic libopenssl.

Modes: --validate | --plan gate|rest | --setup-toolchain |
       --build ARCH --output DIR [--smoke] |
       --aggregate DIR --output DIR --source SHA
           [--release-tag core-vX.Y.Z-rN --sequence N] |
       --check-release DIR --release-tag TAG --sequence N |
       --release-revision TAG

Aggregate always emits the schema 2 manifest (33 per-arch tarballs,
archive + per-role size/sha256). A push to main with a new
version/revision in ci/release.json automatically replaces
the fixed stable tag/release (draft-verified first) and adds
release_tag/sequence and signs the exact manifest.json bytes with the
dedicated Ed25519 usign key (GitHub Actions secret, release job only);
unsigned CI manifests (channel "ci", sequence 0) must not be activated.
"""
import argparse
import gzip
import hashlib
import io
import json
import os
import re
import shutil
import struct
import subprocess
import tempfile
import sys
import tarfile
import time
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
MATRIX_PATH = ROOT / "ci/matrix.json"
LOCK_PATH = ROOT / "ci/toolchain.lock.json"
RELEASE_PATH = ROOT / "ci/release.json"
BINARIES = ["sponsorblocktv-cast-bridge", "sponsorblocktv-engine", "sponsorblocktvctl"]
PROTOCOL_API = 1  # keep in sync with src/identity.rs PROTOCOL_API
RELEASE_TAG = "stable"
MANIFEST_MAX_AGE = 7 * 86400
EXPECTED_ARCHES = {
    "aarch64_cortex-a53", "aarch64_cortex-a72", "aarch64_cortex-a76",
    "aarch64_generic", "arm_arm1176jzf-s_vfp", "arm_arm926ej-s",
    "arm_cortex-a15_neon-vfpv4", "arm_cortex-a5_vfpv4", "arm_cortex-a7",
    "arm_cortex-a7_neon-vfpv4", "arm_cortex-a7_vfpv4", "arm_cortex-a8_vfpv3",
    "arm_cortex-a9", "arm_cortex-a9_neon", "arm_cortex-a9_vfpv3-d16",
    "arm_fa526", "arm_xscale", "armeb_xscale", "i386_pentium-mmx",
    "i386_pentium4", "loongarch64_generic", "mips64_mips64r2",
    "mips64_octeonplus", "mips64el_mips64r2", "mips_24kc", "mips_mips32",
    "mipsel_24kc", "mipsel_24kc_24kf", "mipsel_74kc", "mipsel_mips32",
    "powerpc64_e5500", "powerpc_464fp", "powerpc_8548", "riscv64_generic",
    "x86_64",
}
DEFERRED_ARCHES = {"armeb_xscale", "arm_fa526"}
GATE_ARCHES = {
    "x86_64", "aarch64_cortex-a53",
    "i386_pentium-mmx", "loongarch64_generic", "mips_mips32",
    "mipsel_mips32", "mips64el_mips64r2", "powerpc_464fp",
    "powerpc_8548", "powerpc64_e5500", "mipsel_24kc",
}
OPENSSL_NO = [
    "no-shared", "no-module", "no-engine", "no-dso", "no-tests",
    "no-ssl3", "no-dtls", "no-psk", "no-srp",
    "no-comp", "no-ocsp", "no-cms", "no-ts", "no-ct", "no-legacy",
    "no-secure-memory", "no-seed", "no-idea", "no-camellia", "no-rc5", "no-md2", "no-weak-ssl-ciphers", "no-zlib", "no-ui", "no-apps",
]


def fail(msg):
    raise SystemExit(f"error: {msg}")


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def load_json(path):
    with open(path, encoding="utf-8") as fh:
        return json.load(fh)


def matrix():
    return load_json(MATRIX_PATH)


def lock():
    return load_json(LOCK_PATH)


def lock_hash():
    return sha256_file(LOCK_PATH)


def core_version():
    text = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    match = re.search(r"(?m)^version\s*=\s*\"(\d+\.\d+\.\d+)\"", text)
    if not match:
        fail("cannot parse package version from Cargo.toml")
    return match.group(1)


def release_config():
    cfg = load_json(RELEASE_PATH)
    if set(cfg) != {"version", "revision", "sequence"}:
        fail("release.json fields must be exactly version/revision/sequence")
    if cfg["version"] != core_version():
        fail(f"release.json version {cfg['version']} != Cargo.toml {core_version()}")
    for key in ("revision", "sequence"):
        if not isinstance(cfg[key], int) or isinstance(cfg[key], bool) or cfg[key] < 1:
            fail(f"release.json {key} must be a positive integer")
    cfg["release_tag"] = RELEASE_TAG
    return cfg


def archive_name(version, revision, arch):
    return f"sponsorblocktv-core_{version}-r{revision}_{arch}.tar.gz"


def parse_release_tag(tag):
    if tag != RELEASE_TAG:
        fail(f"release tag must be exactly {RELEASE_TAG!r}, got {tag!r}")
    cfg = release_config()
    return cfg["version"], cfg["revision"]


def build_revision_env():
    raw = os.environ.get("SBTV_BUILD_REVISION", "0")
    if not raw.isdigit() or str(int(raw)) != raw:
        fail(f"SBTV_BUILD_REVISION must be a canonical integer, got {raw!r}")
    return int(raw)


def validate(quiet=False):
    doc = matrix()
    targets = doc["targets"]
    arches = [t["arch"] for t in targets]
    if len(arches) != 35 or set(arches) != EXPECTED_ARCHES:
        fail(f"matrix must hold exactly the 35 OpenWrt arches, got {sorted(arches)}")
    if doc.get("binaries") != BINARIES:
        fail("matrix binaries mismatch")
    sdk = {t["arch"] for t in targets if t.get("builder") == "openwrt-sdk"}
    if sdk != {"armeb_xscale", "arm_fa526"}:
        fail(f"SDK builder must be exactly armeb_xscale+arm_fa526, got {sorted(sdk)}")
    if any(t.get("builder") not in ("static", "openwrt-sdk") for t in targets):
        fail("every target builder must be static or openwrt-sdk")
    deferred = {t["arch"] for t in targets if t.get("status") == "deferred"}
    if deferred != DEFERRED_ARCHES:
        fail(f"deferred arches must be exactly {sorted(DEFERRED_ARCHES)}, got {sorted(deferred)}")
    for t in targets:
        if t["arch"] in DEFERRED_ARCHES:
            if t.get("known_failing") is not True or not t.get("deferred_reason") or t["gate"]:
                fail(f"{t['arch']}: deferred entry must be known_failing, non-gate and carry a reason")
        elif t.get("status") != "active" or t.get("known_failing"):
            fail(f"{t['arch']}: non-deferred entry must be active")
    gate = {t["arch"] for t in targets if t["gate"]}
    if gate != GATE_ARCHES:
        fail(f"gate must be the 11 active gate/hard arches (incl. MT7621 mipsel_24kc + x86_64), got {sorted(gate)}")
    llvm = {t["llvm_target"] for t in targets}
    if len(llvm) != 17:
        fail(f"expected 17 distinct llvm triples, got {len(llvm)}: {sorted(llvm)}")
    custom = [t for t in targets if t["target"].endswith(".json")]
    if len(custom) != 7:
        fail(f"expected 7 custom target JSON, got {len(custom)}")
    for t in custom:
        spec_path = ROOT / t["target"]
        if not spec_path.is_file():
            fail(f"missing custom target {t['target']}")
        spec = load_json(spec_path)
        if spec.get("crt-static-default") is not True:
            fail(f"{t['target']}: crt-static-default must be true")
        if spec.get("panic-strategy") != "abort":
            fail(f"{t['target']}: panic-strategy must be abort")
        if spec.get("llvm-target") != t["llvm_target"]:
            fail(f"{t['target']}: llvm-target {spec.get('llvm-target')} != matrix {t['llvm_target']}")
    release_config()
    lk = lock()
    for section in ("rust", "llvm", "musl", "openssl", "openwrt_sdk"):
        if section not in lk:
            fail(f"toolchain.lock.json missing {section}")
    hashes = [lk["rust"]["channel_manifest"]["sha256"],
              lk["llvm"]["sha256"], lk["musl"]["sha256"], lk["openssl"]["sha256"]]
    hashes += [c["sha256"] for c in lk["rust"]["components"]]
    hashes += [lk["openwrt_sdk"][a]["sha256"] for a in ("arm_fa526", "armeb_xscale")]
    for h in hashes:
        if len(h) != 64 or any(c not in "0123456789abcdef" for c in h):
            fail(f"bad sha256 in toolchain.lock.json: {h}")
    if lk["openssl"].get("openssldir") != "/etc/ssl":
        fail("openssl openssldir must be /etc/ssl")
    if not quiet:
        print(f"validate ok: 33/35 active arch (2 deferred/known-failing: "
              f"{','.join(sorted(DEFERRED_ARCHES))}), 17 llvm triples, 7 custom JSON, "
              f"gate {len(gate)}, rest {33 - len(gate)}, lock {lock_hash()[:12]}")
    return doc


def active_targets(doc):
    return [t for t in doc["targets"] if t["arch"] not in DEFERRED_ARCHES]


def unsupported_arches(doc):
    return sorted(t["arch"] for t in doc["targets"]
                  if t["arch"] in DEFERRED_ARCHES)


def plan(subset):
    doc = validate(quiet=True)
    if subset == "all":
        rows = active_targets(doc)
    else:
        rows = [t for t in active_targets(doc) if t["gate"] == (subset == "gate")]
    print(json.dumps({"include": [{"arch": t["arch"], "smoke": bool(t["gate"])}
                                  for t in rows]}))


def cache_dir():
    return Path(os.environ.get("SBTV_CACHE_DIR", Path.home() / ".cache/sponsorblocktv-core"))


def run(cmd, env=None, cwd=None, check=True):
    print("+", " ".join(str(c) for c in cmd), flush=True)
    merged = dict(os.environ)
    if env:
        merged.update(env)
    proc = subprocess.run([str(c) for c in cmd], env=merged, cwd=cwd)
    if check and proc.returncode != 0:
        fail(f"command failed ({proc.returncode}): {' '.join(str(c) for c in cmd)}")
    return proc.returncode


def download(url, sha256, dest):
    dest.parent.mkdir(parents=True, exist_ok=True)
    if dest.is_file() and sha256_file(dest) == sha256:
        print(f"cached {dest.name}")
        return dest
    tmp = dest.with_suffix(dest.suffix + ".part")
    for attempt in range(1, 5):
        try:
            print(f"download {url} (attempt {attempt})", flush=True)
            req = urllib.request.Request(url, headers={"User-Agent": "sponsorblocktv-core-ci"})
            with urllib.request.urlopen(req, timeout=300) as resp, open(tmp, "wb") as fh:
                shutil.copyfileobj(resp, fh, 1 << 20)
            break
        except Exception as exc:  # noqa: BLE001 - retry then fail closed
            print(f"download error: {exc}", file=sys.stderr)
            if attempt == 4:
                fail(f"download failed: {url}")
            time.sleep(5 * attempt)
    got = sha256_file(tmp)
    if got != sha256:
        tmp.unlink(missing_ok=True)
        fail(f"sha256 mismatch for {url}: got {got}, lock says {sha256}")
    tmp.replace(dest)
    return dest


def extract_tar(archive, dest):
    dest.mkdir(parents=True, exist_ok=True)
    with tarfile.open(archive) as tar:
        tar.extractall(dest, filter="data")


def find_one(base, pattern):
    hits = sorted(base.glob(pattern))
    return hits[0] if hits else None


def setup_toolchain():
    lk = lock()
    base = cache_dir()
    marker = base / f".toolchain-{lock_hash()[:16]}"
    rust_prefix = base / "rust"
    llvm_prefix = base / "llvm"
    src_dir = base / "src"
    if marker.is_file() and (rust_prefix / "bin/rustc").is_file() and (llvm_prefix / "bin/clang").is_file():
        print(f"toolchain cached at {base}")
        return rust_prefix, llvm_prefix, src_dir
    base.mkdir(parents=True, exist_ok=True)
    # Channel manifest first: fail closed if the pinned date moved.
    manifest = lk["rust"]["channel_manifest"]
    download(manifest["url"], manifest["sha256"], src_dir / "channel-rust-nightly.toml")
    # Rust: rustc + cargo + rust-src merged into one prefix (build-std).
    if not (rust_prefix / "bin/rustc").is_file():
        stage = base / "rust-stage"
        shutil.rmtree(stage, ignore_errors=True)
        for comp in lk["rust"]["components"]:
            archive = download(comp["url"], comp["sha256"],
                               src_dir / Path(comp["url"]).name)
            extract_tar(archive, stage)
        rustc_bin = find_one(stage, "*/rustc/bin/rustc")
        cargo_bin = find_one(stage, "*/cargo/bin/cargo")
        rust_src = find_one(stage, "*/rust-src/lib/rustlib/src/rust")
        if not (rustc_bin and cargo_bin and rust_src):
            fail("rust tarball layout unexpected")
        shutil.rmtree(rust_prefix, ignore_errors=True)
        shutil.copytree(rustc_bin.parents[1], rust_prefix)
        shutil.copy2(cargo_bin, rust_prefix / "bin/cargo")
        std_lib = find_one(stage, "*/rust-std-*/lib/rustlib/x86_64-unknown-linux-gnu")
        if std_lib is None:
            fail("rust-std tarball layout unexpected")
        shutil.copytree(std_lib, rust_prefix / "lib/rustlib/x86_64-unknown-linux-gnu",
                        dirs_exist_ok=True)
        src_dest = rust_prefix / "lib/rustlib/src/rust"
        src_dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copytree(rust_src, src_dest)
        shutil.rmtree(stage, ignore_errors=True)
    out = subprocess.run([str(rust_prefix / "bin/rustc"), "--version", "--verbose"],
                         capture_output=True, text=True)
    print(out.stdout)
    if lk["rust"]["rustc_commit"] not in out.stdout:
        fail("rustc commit does not match toolchain.lock.json")
    if f"LLVM version: {lk['rust']['llvm_version']}" not in out.stdout:
        fail("rustc LLVM version does not match toolchain.lock.json")
    # LLVM clang/lld subset (full tarball is >1GB; only driver + tools).
    # The .tar.zst frame uses a long window: stream through zstd --long.
    if not (llvm_prefix / "bin/clang").is_file():
        archive = download(lk["llvm"]["url"], lk["llvm"]["sha256"],
                           src_dir / Path(lk["llvm"]["url"]).name)
        shutil.rmtree(llvm_prefix, ignore_errors=True)
        llvm_prefix.mkdir(parents=True)
        patterns = ["*/bin/clang", "*/bin/clang-23", "*/bin/clang++",
                    "*/bin/ld.lld", "*/bin/lld", "*/bin/llvm-ar",
                    "*/bin/llvm-ranlib", "*/bin/llvm-strip",
                    "*/bin/llvm-objcopy", "*/lib/clang/*",
                    "*/lib/libLLVM*", "*/lib/libclang*", "*/lib/liblld*"]
        zstd = subprocess.Popen(["zstd", "-dc", "--long=31", str(archive)],
                                stdout=subprocess.PIPE)
        proc = subprocess.run(
            ["tar", "--wildcards", "--strip-components=1",
             "-xf", "-", "-C", str(llvm_prefix), *patterns],
            stdin=zstd.stdout, capture_output=True, text=True)
        zstd.wait()
        if proc.returncode != 0 or zstd.returncode != 0:
            print(proc.stdout[-2000:], proc.stderr[-2000:], file=sys.stderr)
            fail(f"llvm extraction failed tar={proc.returncode} zstd={zstd.returncode}")
        for tool in ("clang", "ld.lld", "llvm-ar", "llvm-ranlib"):
            if not (llvm_prefix / "bin" / tool).exists():
                fail(f"llvm subset extraction missing bin/{tool}")
    for tool, needle in (("clang", lk["llvm"]["version"]),
                         ("ld.lld", lk["llvm"]["version"])):
        out = subprocess.run([str(llvm_prefix / "bin" / tool), "--version"],
                             capture_output=True, text=True)
        print(out.stdout.splitlines()[0] if out.stdout else out.stderr)
        if needle not in out.stdout:
            fail(f"{tool} version does not match lock ({needle})")
    # Sources, verified now so per-arch builds stay offline afterwards.
    download(lk["musl"]["url"], lk["musl"]["sha256"], src_dir / Path(lk["musl"]["url"]).name)
    download(lk["openssl"]["url"], lk["openssl"]["sha256"],
             src_dir / Path(lk["openssl"]["url"]).name)
    marker.write_text(lock_hash() + "\n")
    print(f"toolchain ready at {base}")
    return rust_prefix, llvm_prefix, src_dir


def clang_wrapper(entry, llvm_prefix, sysroot, dest):
    """Clang driver pinned to the arch triple/cpu/sysroot, lld linker.

    Filters -m32/-m64 (OpenSSL Configure / rustc emit them for targets
    whose clang driver rejects or misreads them; the triple already
    fixes the word size, x86 keeps them).
    """
    flags = " ".join(entry["clang_flags"])
    keep_m = entry["llvm_target"].startswith(("x86_64", "i586", "i686"))
    m_branch = 'args="$args $a"' if keep_m else ":"
    script = f"""#!/bin/sh
# generated by ci/build.py for {entry['arch']}
args=""
for a in "$@"; do
  case "$a" in
    --target=*) : ;;
    -m32|-m64) {m_branch} ;;
    *) args="$args $a" ;;
  esac
done
exec "{llvm_prefix}/bin/clang" --target={entry['llvm_target']} {flags} \\
  --sysroot="{sysroot}" -fuse-ld=lld -B"{llvm_prefix}/bin" \\
  -L"{sysroot}/usr/lib" $args
"""
    dest.parent.mkdir(parents=True, exist_ok=True)
    dest.write_text(script)
    dest.chmod(0o755)
    return dest



def build_sysroot_sdk(entry, llvm_prefix, src_dir, sysroot, work, env, wrapper):
    """armeb/fa526: musl/crt/libgcc/libatomic from the pinned OpenWrt
    SDK sysroot instead of clang-built musl. OpenSSL still built
    static here; final ELF stays static with no PT_INTERP/DT_NEEDED."""
    lk = lock()
    sdk = lk["openwrt_sdk"][entry["arch"]]
    archive = download(sdk["url"], sdk["sha256"],
                       cache_dir() / "downloads" / Path(sdk["url"]).name)
    extract = work / "sdk"
    extract.mkdir(parents=True, exist_ok=True)
    run(["tar", "--zstd", "-xf", str(archive), "-C", str(extract),
         "--wildcards", "*/staging_dir/*", "--strip-components=1"], env=env)
    staging = extract / "staging_dir"
    target_usr = find_one(staging, "target-*/usr")
    if target_usr is None:
        fail(f"SDK staging target usr not found under {staging}")
    print(f"SDK {entry['arch']}: target_usr={target_usr}")
    if (target_usr / "include").is_dir():
        shutil.copytree(target_usr / "include", sysroot / "usr/include",
                        dirs_exist_ok=True)
    # musl headers live in the toolchain dir.
    for inc in staging.glob("toolchain-*/include"):
        print(f"SDK headers from {inc}")
        shutil.copytree(inc, sysroot / "usr/include", dirs_exist_ok=True)
    # Static musl lives in the toolchain sysroot, not target usr/lib
    # (shared only there). Search the whole staging tree.
    wanted = ("libc.a", "libm.a", "libpthread.a", "librt.a", "libdl.a",
              "libutil.a", "crt1.o", "Scrt1.o", "rcrt1.o", "crti.o",
              "crtn.o")
    found_static = {}
    for path in staging.rglob("*"):
        if path.is_file() and path.name in wanted:
            found_static.setdefault(path.name, path)
    print("SDK static libs:", {k: str(v) for k, v in sorted(found_static.items())})
    for name, src in found_static.items():
        shutil.copy2(src, sysroot / "usr/lib" / name)
        print(f"SDK copy {name} from {src}")
    if not (sysroot / "usr/lib/libc.a").is_file():
        fail("SDK sysroot did not provide usr/lib/libc.a")
    # gcc crt + libgcc_eh (unwind) + libatomic from the SDK toolchain.
    found = {}
    for path in staging.rglob("*"):
        if path.is_file() and path.name in (
                "crtbegin.o", "crtend.o", "crtbeginS.o", "crtendS.o",
                "libgcc.a", "libgcc_eh.a", "libatomic.a"):
            found.setdefault(path.name, path)
    print("SDK toolchain libs:", {k: str(v) for k, v in sorted(found.items())})
    for crt in ("crtbegin.o", "crtend.o", "crtbeginS.o", "crtendS.o"):
        if crt in found:
            shutil.copy2(found[crt], sysroot / "usr/lib" / crt)
    if "libgcc_eh.a" in found:
        shutil.copy2(found["libgcc_eh.a"], sysroot / "usr/lib/libunwind.a")
    if "libatomic.a" in found:
        shutil.copy2(found["libatomic.a"], sysroot / "usr/lib/libatomic.a")
    if "libgcc.a" in found:
        shutil.copy2(found["libgcc.a"], sysroot / "usr/lib/libgcc.a")
    # SDK libatomic lacks __sync_* libcalls LLVM emits for ARMv4/v5;
    # build ours (kuser cmpxchg spinlock) against the SDK musl.
    obj = work / "libatomic.o"
    run([str(wrapper), "-Os", "-ffunction-sections", "-fdata-sections",
         "-fno-asynchronous-unwind-tables", "-fno-unwind-tables",
         "-fno-builtin", "-c", str(ROOT / "ci/libatomic.c"),
         "-o", str(obj)], env=env)
    run([str(llvm_prefix / "bin/llvm-ar"), "rcs",
         str(sysroot / "usr/lib/libatomic.a"), str(obj)], env=env)
    for lib in ("libunwind.a", "libatomic.a"):
        if not (sysroot / "usr/lib" / lib).is_file():
            fail(f"SDK toolchain did not provide {lib}")


def build_sysroot(entry, llvm_prefix, src_dir, sysroot):
    lk = lock()
    marker = sysroot / ".sysroot-ok"
    stamp = hashlib.sha256(json.dumps(
        [lock_hash(), entry["arch"], entry["clang_flags"],
         entry["openssl_target"], entry["openssl_no_asm"],
         entry["openssl_cflags"], OPENSSL_NO], sort_keys=True).encode()).hexdigest()
    if marker.is_file() and marker.read_text().strip() == stamp:
        print(f"sysroot cached for {entry['arch']}")
        return
    shutil.rmtree(sysroot, ignore_errors=True)
    (sysroot / "usr/lib").mkdir(parents=True)
    (sysroot / "usr/include").mkdir(parents=True)
    work = sysroot.parent / f"work-{entry['arch']}"
    shutil.rmtree(work, ignore_errors=True)
    work.mkdir(parents=True)
    wrapper = clang_wrapper(entry, llvm_prefix, sysroot, work / "cc")
    env = {
        "CC": str(wrapper), "AR": str(llvm_prefix / "bin/llvm-ar"),
        "RANLIB": str(llvm_prefix / "bin/llvm-ranlib"),
        "PATH": f"{llvm_prefix}/bin:{os.environ['PATH']}",
    }
    jobs = str(os.cpu_count() or 4)
    if entry.get("builder") == "openwrt-sdk":
        build_sysroot_sdk(entry, llvm_prefix, src_dir, sysroot, work, env,
                          wrapper)
    else:
        build_sysroot_musl(entry, llvm_prefix, src_dir, sysroot, work, env,
                           wrapper, jobs)
    # OpenSSL 3.5.10 static, built-in providers only, openssldir /etc/ssl.
    ossl_archive = src_dir / Path(lk["openssl"]["url"]).name
    extract_tar(ossl_archive, work)
    ossl_src = find_one(work, "openssl-*")
    configure = ["perl", "./Configure", entry["openssl_target"], *OPENSSL_NO,
                 "--prefix=/usr", "--openssldir=/etc/ssl", "--libdir=lib",
                 "-Os", "-fPIE", "-ffunction-sections", "-fdata-sections",
                 "-fno-asynchronous-unwind-tables", "-fno-unwind-tables",
                 *entry["openssl_cflags"]]
    if entry["openssl_no_asm"]:
        configure.append("no-asm")
    print("openssl configure:", " ".join(configure))
    run(configure, env=env, cwd=ossl_src)
    run(["make", f"-j{jobs}", "build_libs"], env=env, cwd=ossl_src)
    run(["make", f"DESTDIR={sysroot}", "install_dev"], env=env, cwd=ossl_src)
    for lib in ("libssl.a", "libcrypto.a"):
        if not (sysroot / "usr/lib" / lib).is_file():
            fail(f"openssl install did not produce usr/lib/{lib}")
    shutil.rmtree(work, ignore_errors=True)
    marker.write_text(stamp + "\n")
    print(f"sysroot ready for {entry['arch']}: {sysroot}")


def build_sysroot_musl(entry, llvm_prefix, src_dir, sysroot, work, env,
                       wrapper, jobs):
    lk = lock()
    # musl 1.2.5 static only.
    musl_archive = src_dir / Path(lk["musl"]["url"]).name
    extract_tar(musl_archive, work)
    musl_src = find_one(work, "musl-*")
    if entry["arch"] in DEFERRED_ARCHES:
        # QEMU old CPU traces enter an incompatible Thumb VDSO clock
        # trampoline. Use musl's existing time64 syscall path on only
        # these two unsigned trial targets; preserve its ENOSYS fallback.
        header = musl_src / "arch/arm/syscall_arch.h"
        raw = header.read_bytes()
        lines = (b'#define VDSO_CGT32_SYM "__vdso_clock_gettime"\n',
                 b'#define VDSO_CGT32_VER "LINUX_2.6"\n',
                 b'#define VDSO_CGT_SYM "__vdso_clock_gettime64"\n',
                 b'#define VDSO_CGT_VER "LINUX_2.6"\n',
                 b'#define VDSO_CGT_WORKAROUND 1\n')
        if not all(raw.count(line) == 1 for line in lines):
            fail("unexpected pinned musl ARM VDSO definitions")
        for line in lines:
            raw = raw.replace(line, b"")
        header.write_bytes(raw)
        print("legacy ARM: clock_gettime uses musl time64 syscall path")
    if entry["arch"] == "arm_fa526":
        # FA526 is ARMv4 without Thumb/BX; musl arm asm returns via bx.
        for asm in list(musl_src.rglob("*.s")) + list(musl_src.rglob("*.S")):
            text = asm.read_text()
            fixed = re.sub(r"\bbx\s+(r\d+|lr|ip|sp)\b", r"mov pc, \1", text)
            fixed = re.sub(r"\bblx\s+(r\d+)\b", r"mov lr, pc\n\tmov pc, \1", fixed)
            if fixed != text:
                asm.write_text(fixed)
                print(f"fa526 bx fix: {asm.relative_to(musl_src)}")
        for hdr in musl_src.rglob("*.h"):
            text = hdr.read_text(errors="ignore")
            if "mov lr,pc" in text and "bx" in text:
                hdr.write_text(text.replace(
                    '"mov lr,pc\\n\\tbx"', '"mov lr,pc\\n\\tmov pc,"'))
                print(f"fa526 BLX fix: {hdr.relative_to(musl_src)}")
    run(["./configure", f"--target={entry['gnu_tuple']}",
         f"--prefix={sysroot}/usr", "--disable-shared"],
        env={**env, "CFLAGS": "-Os -ffunction-sections -fdata-sections -fno-asynchronous-unwind-tables -fno-unwind-tables"},
        cwd=musl_src)
    run(["make", f"-j{jobs}"], env=env, cwd=musl_src)
    run(["make", "install"], env=env, cwd=musl_src)
    if not (sysroot / "usr/lib/libc.a").is_file():
        fail("musl install did not produce usr/lib/libc.a")
    # clang/musl sysroot has no gcc crtbegin/crtend; musl crt1 handles
    # .init_array, so empty objects satisfy the rust target spec.
    empty_c = work / "empty.c"
    empty_c.write_text("")
    for name in ("libatomic", "libunwind"):
        obj = work / f"{name}.o"
        run([str(wrapper), "-Os", "-ffunction-sections", "-fdata-sections",
             "-fno-asynchronous-unwind-tables", "-fno-unwind-tables",
             "-fno-builtin", "-c", str(ROOT / f"ci/{name}.c"), "-o", str(obj)], env=env)
        run([str(llvm_prefix / "bin/llvm-ar"), "rcs",
             str(sysroot / f"usr/lib/{name}.a"), str(obj)], env=env)
    for crt in ("crtbegin.o", "crtend.o", "crtbeginS.o", "crtendS.o"):
        run([str(wrapper), "-c", str(empty_c), "-o",
             str(sysroot / "usr/lib" / crt)], env=env)



def elf_info(path):
    data = Path(path).read_bytes()
    if len(data) < 64 or data[:4] != b"\x7fELF":
        fail(f"{path}: not an ELF file")
    elf_class = {1: 32, 2: 64}[data[4]]
    endian = {1: "little", 2: "big"}[data[5]]
    fmt = "<" if endian == "little" else ">"
    e_type, e_machine = struct.unpack_from(fmt + "HH", data, 16)
    if elf_class == 64:
        e_flags = struct.unpack_from(fmt + "I", data, 48)[0]
        e_phoff = struct.unpack_from(fmt + "Q", data, 32)[0]
        e_phentsize, e_phnum = struct.unpack_from(fmt + "HH", data, 54)
    else:
        e_flags = struct.unpack_from(fmt + "I", data, 36)[0]
        e_phoff = struct.unpack_from(fmt + "I", data, 28)[0]
        e_phentsize, e_phnum = struct.unpack_from(fmt + "HH", data, 42)
    interp = False
    needed = []
    for i in range(e_phnum):
        off = e_phoff + i * e_phentsize
        p_type = struct.unpack_from(fmt + "I", data, off)[0]
        if p_type == 3:  # PT_INTERP
            interp = True
        if p_type == 2:  # PT_DYNAMIC
            if elf_class == 64:
                p_offset, p_filesz = struct.unpack_from(fmt + "QQ", data, off + 8)[0], \
                    struct.unpack_from(fmt + "Q", data, off + 32)[0]
                entsize, tag_fmt = 16, fmt + "qQ"
            else:
                p_offset = struct.unpack_from(fmt + "I", data, off + 4)[0]
                p_filesz = struct.unpack_from(fmt + "I", data, off + 16)[0]
                entsize, tag_fmt = 8, fmt + "iI"
            strtab = None
            entries = []
            for j in range(p_filesz // entsize):
                tag, val = struct.unpack_from(tag_fmt, data, p_offset + j * entsize)
                entries.append((tag, val))
                if tag == 5:  # DT_STRTAB (vaddr; static-pie vaddr == offset base 0)
                    strtab = val
            for tag, val in entries:
                if tag == 1 and strtab is not None:  # DT_NEEDED
                    start = strtab + val
                    # vaddr may differ from file offset; scan from both.
                    for base in (start, val):
                        if 0 <= base < len(data):
                            end = data.find(b"\x00", base)
                            name = data[base:end].decode("utf-8", "replace")
                            if name and all(32 <= ord(c) < 127 for c in name):
                                needed.append(name)
                                break
                    else:
                        needed.append("<unresolved>")
    return {"class": elf_class, "endian": endian, "machine": e_machine,
            "flags": e_flags, "type": e_type, "interp": interp,
            "needed": needed, "size": len(data)}


def verify_elf(entry, path):
    info = elf_info(path)
    want = entry["elf"]
    problems = []
    if info["class"] != want["class"]:
        problems.append(f"class {info['class']} != {want['class']}")
    if info["endian"] != want["endian"]:
        problems.append(f"endian {info['endian']} != {want['endian']}")
    if info["machine"] != want["machine"]:
        problems.append(f"machine {info['machine']} != {want['machine']}")
    if info["flags"] & want["flags_mask"] != want["flags_value"]:
        problems.append(f"e_flags {info['flags']:#x} masked != {want['flags_value']:#x}")
    if info["machine"] == 8 and info["flags"] & 0xF00 == 0x400:
        problems.append("MIPS hard-float ABI (EF_MIPS_FLOAT_ABI=hard); "
                        "all OpenWrt MIPS targets here are soft-float")
    if info["interp"]:
        problems.append("PT_INTERP present (not static)")
    if info["needed"]:
        problems.append(f"DT_NEEDED present: {info['needed']}")
    if problems:
        fail(f"{entry['arch']} {Path(path).name}: " + "; ".join(problems))
    return info


def smoke(entry, out_dir):
    """qemu-user smoke for gate arches. Smoke only: it does not
    prove a real router, and the qemu cpu is the nearest model."""
    checks = [("sponsorblocktvctl", ["--json", "core-info"]),
              ("sponsorblocktv-cast-bridge", ["core-info"]),
              ("sponsorblocktv-cast-bridge", ["self-test"]),
              ("sponsorblocktv-engine", ["core-info"])]
    qemu = entry.get("qemu")
    results = {}
    for name, args in checks:
        binary = out_dir / name
        if entry["arch"] == "x86_64":
            cmd = [str(binary), *args]
        elif qemu:
            cmd = [qemu["bin"], "-cpu", qemu["cpu"], str(binary), *args]
        else:
            return {"status": "skipped", "reason": "not a gate arch"}
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=30,
                              env={**os.environ, "OPENSSL_CONF": "/dev/null"})
        # No qemu cpu fallback: silently dropping -cpu would mask an
        # ABI/CPU mismatch (e.g. hard-float on MT7621) instead of
        # failing the gate. Fix the matrix cpu model if qemu rejects it.
        print(f"smoke {entry['arch']} {name} {' '.join(args)}: "
              f"rc={proc.returncode} out={proc.stdout.strip()[:200]} err={proc.stderr.strip()[:200]}")
        if proc.returncode != 0:
            if qemu and entry["arch"] != "x86_64":
                trace = subprocess.run(
                    [qemu["bin"], "-strace", "-cpu", qemu["cpu"], str(binary), *args],
                    capture_output=True, text=True, timeout=30,
                    env={**os.environ, "OPENSSL_CONF": "/dev/null"})
                tail = trace.stderr.strip().splitlines()[-40:]
                print("strace tail:\n" + "\n".join(tail))
            fail(f"smoke failed {entry['arch']} {name}: rc={proc.returncode} {proc.stderr[:300]}")
        if name != "sponsorblocktv-cast-bridge":
            try:
                info = json.loads(proc.stdout)
                if name == "sponsorblocktvctl":
                    info = info["result"]
            except (ValueError, KeyError, TypeError):
                fail(f"smoke {entry['arch']} {name}: core-info is not valid JSON")
            if info.get("auto_mute_modes") != ["off", "normal", "aggressive"] \
                    or "debug.events.start" not in info.get("capabilities", []):
                fail(f"smoke {entry['arch']} {name}: missing auto-mute/debug capability")
        results[name] = {"rc": 0, "stdout": proc.stdout.strip()[:500]}
    return {"status": "pass", "qemu": qemu, "checks": results}


def legacy_arm_ipc_probe(entry, out_dir):
    """Exercise the real engine, CLI and rpcd on the exact QEMU CPU.
    Empty device configuration means no TV or external network activity.
    """
    qemu = entry["qemu"]
    prefix = [qemu["bin"], "-cpu", qemu["cpu"]]
    engine = str(out_dir / "sponsorblocktv-engine")
    ctl = str(out_dir / "sponsorblocktvctl")
    with tempfile.TemporaryDirectory(prefix="sbtv-arm-ipc-") as scratch:
        folder = Path(scratch)
        sock = folder / "engine.sock"
        (folder / "config.json").write_text('{"devices":[]}')
        env = {**os.environ, "SBTV_SOCKET": str(sock), "OPENSSL_CONF": "/dev/null"}
        log = folder / "engine.log"
        def call(args, expected=0):
            result = subprocess.run(prefix + args, env=env, capture_output=True, text=True, timeout=15)
            if result.returncode != expected:
                fail(f"legacy ARM IPC {args[1:]} rc={result.returncode}: {result.stderr[-500:]}")
            try:
                return json.loads(result.stdout)
            except ValueError:
                fail(f"legacy ARM IPC invalid JSON: {result.stdout[:300]}")
        with log.open("w") as fp:
            child = subprocess.Popen(prefix + [engine, str(folder)], env=env, stdout=fp, stderr=fp)
            try:
                deadline = time.monotonic() + 15
                while not sock.is_socket() or not (folder / "controller-id").is_file():
                    if child.poll() is not None or time.monotonic() >= deadline:
                        fail("legacy ARM engine did not become ready")
                    time.sleep(.05)
                if sock.stat().st_mode & 0o777 != 0o600 or (folder / "controller-id").stat().st_mode & 0o777 != 0o600:
                    fail("legacy ARM IPC socket/seed permissions incorrect")
                health = call([ctl, "--json", "--socket", str(sock), "health"])
                if health.get("ok") is not True or health["result"].get("service") != "running" or health["result"].get("limits", {}).get("request_bytes") != 8192:
                    fail("legacy ARM IPC health mismatch")
                status = call([ctl, "--json", "--socket", str(sock), "status"])
                if status.get("ok") is not True or status["result"].get("devices") != []:
                    fail("legacy ARM IPC status mismatch")
                if call([engine, "rpcd", "call", "status"]) != {"devices": []}:
                    fail("legacy ARM rpcd status mismatch")
                rejected = call([ctl, "--json", "--socket", str(sock), "debug", "events", "start", "nope"], 3)
                if rejected.get("error", {}).get("code") != "NOT_FOUND":
                    fail("legacy ARM IPC unknown device mismatch")
                duplicate = subprocess.run(prefix + [engine, str(folder)], env=env, capture_output=True, text=True, timeout=15)
                if duplicate.returncode == 0 or child.poll() is not None:
                    fail("legacy ARM daemon lock failed")
                if call([ctl, "--json", "--socket", str(sock), "status"])["result"].get("devices") != []:
                    fail("legacy ARM original daemon status failed")
                print(f"legacy ARM IPC {entry['arch']}: health/status/rpcd/debug guard/duplicate lock PASS")
                return {"status": "pass", "checks": ["health", "status", "rpcd", "debug_unknown", "duplicate_lock", "original_daemon"]}
            finally:
                if child.poll() is None:
                    child.terminate()
                    try:
                        child.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        child.kill()
                        child.wait(timeout=5)
                print("legacy ARM engine log:", log.read_text(errors="replace")[-4000:])


def legacy_arm_trial_entry(entry):
    """Isolated unsigned research only; leave production matrix deferred."""
    if entry["arch"] not in DEFERRED_ARCHES:
        fail("legacy ARM trial only accepts the two deferred CPUs")
    trial = dict(entry)
    trial["builder"] = "static"
    trial["qemu"] = dict(entry["qemu"])
    if entry["arch"] == "arm_fa526":
        # ARMv4 (not ARMv4T): avoid LLVM producing BX/Thumb instructions.
        trial["cpu"] = "strongarm"
        trial["qemu"]["cpu"] = "sa1100"
    else:
        trial["qemu"]["cpu"] = "pxa270"
    return trial


def patch_fa526_builtins(rust_prefix):
    # Pinned Rust source; ARMv4 non-Thumb returns cannot use BX.
    # This is a runner-local research copy, never written to the toolchain cache.
    p = rust_prefix / "lib/rustlib/src/rust/library/compiler-builtins/compiler-builtins/src/arm.rs"
    raw = p.read_bytes()
    if hashlib.sha256(raw).hexdigest() != "78ee3a86f5197a4fe800ebc61601c4877433aecac66fecf45f0516834b64466d":
        fail("unexpected pinned compiler-builtins ARM source; refuse patch")
    if raw.count(b'"bx lr",') != 12:
        fail("unexpected ARM return instruction count")
    patched = raw.replace(b'"bx lr",', b'"mov pc, lr",')
    p.write_bytes(patched)
    print(f"FA526: patched 12 ARM return instructions, source sha256={hashlib.sha256(patched).hexdigest()}")


def legacy_arm_cargo(cmd, env, target_dir):
    # Ask Cargo for exact artifact paths rather than assuming its directory
    # layout for a custom target JSON, which can differ by Rust version.
    binaries = {}
    builtins = set()
    proc = subprocess.Popen([*cmd, "--message-format=json-render-diagnostics"],
                            cwd=ROOT, env={**os.environ, **env},
                            stdout=subprocess.PIPE, text=True)
    for line in proc.stdout:
        try:
            msg = json.loads(line)
        except ValueError:
            print(line.rstrip())
            continue
        if msg.get("reason") == "compiler-message":
            print(msg.get("message", {}).get("rendered") or "")
        if msg.get("reason") != "compiler-artifact":
            continue
        name = msg.get("target", {}).get("name")
        if name in BINARIES and msg.get("executable"):
            binaries[name] = Path(msg["executable"])
        if name == "compiler_builtins":
            builtins.update(Path(f) for f in msg.get("filenames", []) if f.endswith(".rlib"))
    if proc.wait():
        fail("legacy ARM cargo build failed")
    if set(binaries) != set(BINARIES):
        fail(f"missing Cargo binary receipts: {sorted(binaries)}")
    # All three bin receipts must be from the same exact target output.
    parents = {b.resolve().parent for b in binaries.values()}
    if len(parents) != 1 or not all(b.is_file() and b.resolve().is_relative_to(target_dir.resolve()) for b in binaries.values()):
        fail("unexpected Cargo binary locations")
    built = next(iter(parents))
    # Rust may place intermediate rlibs outside release/deps. If Cargo did
    # not expose build-std artifacts, look only inside this target namespace.
    if not builtins:
        builtins = set(built.rglob("libcompiler_builtins-*.rlib"))
    builtins = {x.resolve() for x in builtins if x.is_file() and x.resolve().is_relative_to(built)}
    if len(builtins) != 1:
        print("compiler-builtins candidates in trial target:", list(target_dir.rglob("*compiler_builtins*"))[:30])
        fail(f"expected one exact target compiler_builtins archive, got {sorted(builtins)}")
    print("Cargo target receipts:", {k:str(v) for k,v in binaries.items()}, "builtins", next(iter(builtins)))
    return built, next(iter(builtins))


def legacy_arm_runtime_probe(entry, wrapper, work, sysroot, builtins, built=None):
    """Use exactly the musl CRT and Rust-built compiler runtime, not GCC SDK."""
    probe = work / "legacy-arm-runtime-probe"
    libs = sysroot / "usr/lib"
    run([str(wrapper), "-O2", "-static", "-nostdlib", "-pthread",
         str(libs / "crt1.o"), str(libs / "crti.o"), str(libs / "crtbegin.o"),
         str(ROOT / "ci/legacy_arm_runtime_probe.c"),
         "-Wl,--start-group", str(libs / "libatomic.a"),
         str(libs / "libc.a"), str(builtins), str(libs / "libunwind.a"),
         "-Wl,--end-group", str(libs / "crtend.o"), str(libs / "crtn.o"),
         "-o", str(probe)])
    verify_elf(entry, probe)
    qemu = entry["qemu"]
    for mode in ("clock", "threads", "atomic"):
        cmd = [qemu["bin"], "-cpu", qemu["cpu"], str(probe), mode]
        result = subprocess.run(cmd, capture_output=True, text=True, timeout=30)
        print(f"legacy ARM probe {entry['arch']} {mode}: rc={result.returncode}")
        print(result.stdout, result.stderr)
        if result.returncode:
            trace = subprocess.run([qemu["bin"], "-strace", *cmd[1:]],
                                   capture_output=True, text=True, timeout=30)
            print("strace tail:\n" + "\n".join(trace.stderr.splitlines()[-40:]))
            # A signal before any clock syscall is a startup failure, not
            # proof of a clock ABI defect. Preserve symbol and instruction
            # evidence and test the actual Rust binaries independently; still
            # fail the qualification gate regardless of diagnostic results.
            if mode == "clock":
                evidence = Path(os.environ.get("RUNNER_TEMP", "/tmp")) / "legacy-arm-evidence"
                evidence.mkdir(parents=True, exist_ok=True)
                with (evidence / "probe-elf.txt").open("w") as fp:
                    subprocess.run(["readelf", "-aW", str(probe)], stdout=fp, stderr=subprocess.STDOUT, timeout=30)
                trace_path = evidence / "probe-startup-instructions.txt"
                try:
                    subprocess.run([qemu["bin"], "-d", "in_asm,cpu", "-D", str(trace_path), *cmd[1:]],
                                   capture_output=True, text=True, timeout=10)
                except subprocess.TimeoutExpired:
                    print("startup instruction trace timed out")
                if trace_path.is_file():
                    with trace_path.open("rb") as fp:
                        fp.seek(max(0, trace_path.stat().st_size - 16000))
                        print("startup instruction trace tail:\n" + fp.read().decode(errors="replace"))
                if built is not None:
                    for name, args in (("sponsorblocktvctl", ["--json", "core-info"]),
                                       ("sponsorblocktv-engine", ["core-info"]),
                                       ("sponsorblocktv-cast-bridge", ["core-info"])):
                        binary = built / name
                        verify_elf(entry, binary)
                        try:
                            actual = subprocess.run([qemu["bin"], "-strace", "-cpu", qemu["cpu"], str(binary), *args],
                                                    capture_output=True, text=True, timeout=30)
                            print(f"independent Rust diagnostic {name}: rc={actual.returncode} out={actual.stdout[:500]} trace={actual.stderr[-2000:]}")
                        except subprocess.TimeoutExpired:
                            print(f"independent Rust diagnostic {name}: timeout")
            fail(f"legacy ARM {mode} probe failed")


def build(arch, output, do_smoke, deferred_trial=False):
    if arch in DEFERRED_ARCHES and not deferred_trial:
        fail(f"{arch} is deferred/known-failing and temporarily skipped")
    doc = validate()
    entry = next((t for t in doc["targets"] if t["arch"] == arch), None)
    if entry is None:
        fail(f"unknown arch {arch}")
    if deferred_trial:
        if os.environ.get("GITHUB_ACTIONS") == "true" and os.environ.get("GITHUB_REF") != "refs/heads/research/legacy-arm-no-sdk":
            fail("legacy ARM trial is restricted to its research branch")
        if build_revision_env() != 0:
            fail("legacy ARM trial must be unsigned revision zero")
        if not do_smoke:
            fail("legacy ARM trial requires QEMU smoke")
        entry = legacy_arm_trial_entry(entry)
    rust_prefix, llvm_prefix, src_dir = setup_toolchain()
    if deferred_trial and arch == "arm_fa526":
        patch_fa526_builtins(rust_prefix)
    sysroot = Path(os.environ.get(
        "SBTV_SYSROOT_DIR", cache_dir() / f"sysroot-{arch}"))
    build_sysroot(entry, llvm_prefix, src_dir, sysroot)
    work = Path(os.environ.get("RUNNER_TEMP", "/tmp")) / f"sbtv-build-{arch}"
    work.mkdir(parents=True, exist_ok=True)
    wrapper = clang_wrapper(entry, llvm_prefix, sysroot, work / "cc")
    target_arg = entry["target"]
    stem = Path(target_arg).stem
    if target_arg.endswith(".json"):
        target_arg = str(ROOT / target_arg)
    source_sha = os.environ.get("GITHUB_SHA", "")
    if len(source_sha) != 40:
        out = subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT,
                             capture_output=True, text=True)
        source_sha = out.stdout.strip()
    build_id = hashlib.sha256(
        f"{source_sha}:{arch}:{lock_hash()}".encode()).hexdigest()
    revision = build_revision_env()
    try:
        epoch = subprocess.run(["git", "log", "-1", "--format=%ct"], cwd=ROOT,
                               capture_output=True, text=True).stdout.strip()
    except Exception:  # noqa: BLE001
        epoch = ""
    rustflags = [f"-Ctarget-cpu={entry['cpu']}", "-Ctarget-feature=+crt-static"]
    if entry["rust_features"]:
        rustflags.append(f"-Ctarget-feature={entry['rust_features']}")
    rustflags += ["-Crelocation-model=static", "-Cforce-unwind-tables=no",
                  "-Clink-arg=-Wl,--gc-sections",
                  "-Clink-arg=-Wl,--icf=all", "-Clink-arg=-s"]
    env = {
        "PATH": f"{rust_prefix}/bin:{llvm_prefix}/bin:{os.environ['PATH']}",
        "RUSTC": str(rust_prefix / "bin/rustc"),
        "CARGO_INCREMENTAL": "0",
        "OPENSSL_STATIC": "1", "OPENSSL_NO_VENDOR": "1",
        "OPENSSL_DIR": str(sysroot / "usr"),
        "OPENSSL_LIB_DIR": str(sysroot / "usr/lib"),
        "OPENSSL_INCLUDE_DIR": str(sysroot / "usr/include"),
        "PKG_CONFIG": "/bin/false",
        "CC": str(wrapper), "AR": str(llvm_prefix / "bin/llvm-ar"),
        "RANLIB": str(llvm_prefix / "bin/llvm-ranlib"),
        f"CC_{stem.replace('-', '_')}": str(wrapper),
        f"AR_{stem.replace('-', '_')}": str(llvm_prefix / "bin/llvm-ar"),
        f"CARGO_TARGET_{stem.upper().replace('-', '_')}_LINKER": str(wrapper),
        "RUSTFLAGS": " ".join(rustflags),
        "SBTV_BUILD_SOURCE_SHA": source_sha,
        "SBTV_BUILD_ID": build_id,
        "SBTV_BUILD_REVISION": str(revision),
    }
    if epoch.isdigit():
        env["SOURCE_DATE_EPOCH"] = epoch
    cargo = str(rust_prefix / "bin/cargo")
    run([cargo, "fetch", "--locked"], env=env, cwd=ROOT)
    target_dir = Path(os.environ.get("SBTV_TARGET_DIR", ROOT / "target"))
    cmd = [cargo, "build", "--release", "--locked",
           "--features", "discovery", "--bins",
           "-Z", "build-std=std,panic_abort", "-Z", "json-target-spec",
           "--target", target_arg, "--target-dir", str(target_dir)]
    if deferred_trial:
        built, builtins = legacy_arm_cargo(cmd, env, target_dir)
        legacy_arm_runtime_probe(entry, wrapper, work, sysroot, builtins, built)
    else:
        run(cmd, env=env, cwd=ROOT)
        built = target_dir / stem / "release"
    output = Path(output)
    shutil.rmtree(output, ignore_errors=True)
    output.mkdir(parents=True)
    identity = {
        "schema": 1, "repository": "rustwrt/sponsorblocktv-core",
        "core_version": core_version(), "build_revision": revision,
        "protocol_api": PROTOCOL_API,
        "source_sha": source_sha, "arch": arch, "target": entry["target"],
        "llvm_target": entry["llvm_target"], "cpu": entry["cpu"],
        "rust_features": entry["rust_features"],
        "clang_flags": entry["clang_flags"],
        "openssl_configure": [entry["openssl_target"], *OPENSSL_NO,
                              "--prefix=/usr", "--openssldir=/etc/ssl",
                              "--libdir=lib", "-Os", "-fPIE"]
                             + (["no-asm"] if entry["openssl_no_asm"] else []),
        "toolchain_lock_sha256": lock_hash(),
        "musl": lock()["musl"]["version"],
        "openssl": lock()["openssl"]["version"],
        "static": True, "builder": entry.get("builder", "static"),
        "binaries": {},
    }
    for name in BINARIES:
        src = built / name
        if not src.is_file():
            fail(f"built binary missing: {src}")
        dest = output / name
        shutil.copy2(src, dest)
        dest.chmod(0o755)
        info = verify_elf(entry, dest)
        identity["binaries"][name] = {
            "size": info["size"], "sha256": sha256_file(dest), "elf": info}
        print(f"{arch} {name}: {info['size']} bytes static "
              f"ELF{info['class']} {info['endian']} machine={info['machine']}")
    if do_smoke:
        identity["smoke"] = smoke(entry, output)
    if deferred_trial:
        identity["ipc_smoke"] = legacy_arm_ipc_probe(entry, output)
    (output / "build-identity.json").write_text(
        json.dumps(identity, indent=2) + "\n")
    total = sum(b["size"] for b in identity["binaries"].values())
    print(f"{arch}: 3 binaries, total {total} bytes -> {output}")


def write_tarball(path, arch, folder):
    """Deterministic sponsorblocktv-core_<version>-r<revision>_<arch>.tar.gz: <arch>/<role>
    x3 + <arch>/build-identity.json, uid/gid 0, mtime 0."""
    with open(path, "wb") as raw:
        with gzip.GzipFile(filename="", mode="wb", fileobj=raw,
                           compresslevel=9, mtime=0) as gz:
            with tarfile.open(fileobj=gz, mode="w",
                              format=tarfile.USTAR_FORMAT) as tar:
                info = tarfile.TarInfo(f"{arch}/")
                info.type, info.mode, info.mtime = tarfile.DIRTYPE, 0o755, 0
                tar.addfile(info)
                for name in BINARIES + ["build-identity.json"]:
                    data = (folder / name).read_bytes()
                    info = tarfile.TarInfo(f"{arch}/{name}")
                    info.size, info.mtime = len(data), 0
                    info.mode = 0o644 if name.endswith(".json") else 0o755
                    info.uid = info.gid = 0
                    info.uname = info.gname = ""
                    tar.addfile(info, io.BytesIO(data))


def aggregate(root, output, source_sha, release_tag="", sequence=0,
              channel=None, issued_at=None):
    doc = validate()
    if release_tag:
        version, revision = parse_release_tag(release_tag)
        if not isinstance(sequence, int) or sequence < 1:
            fail("release aggregate needs --sequence >= 1 (monotonic)")
        channel = channel or "stable"
        if channel != "stable":
            fail("release manifest channel must be stable")
    else:
        version, revision = core_version(), None
        if sequence != 0:
            fail("sequence is only valid with --release-tag")
        channel = channel or "ci"
    issued = int(time.time()) if issued_at is None else int(issued_at)
    root = Path(root)
    found = {}
    for child in sorted(root.iterdir()) if root.is_dir() else []:
        if not child.is_dir():
            continue
        name = child.name
        prefix = "sponsorblocktv-core-"
        suffix = f"-{source_sha}"
        if not (name.startswith(prefix) and name.endswith(suffix)):
            continue
        arch = name[len(prefix):-len(suffix)]
        if arch in ("99", "105"):
            continue
        if arch in found:
            fail(f"duplicate artifact for arch {arch}")
        found[arch] = child
    expected = {t["arch"] for t in active_targets(doc)}
    if set(found) != expected:
        fail(f"aggregate arch mismatch: missing {sorted(expected - set(found))}, "
             f"extra {sorted(set(found) - expected)}")
    sums, total, targets, revisions = [], 0, {}, set()
    for entry in active_targets(doc):
        arch = entry["arch"]
        folder = found[arch]
        identity = load_json(folder / "build-identity.json")
        if identity.get("arch") != arch or identity.get("source_sha") != source_sha:
            fail(f"{arch}: build-identity arch/source mismatch")
        if identity.get("core_version") != version \
                or identity.get("protocol_api") != PROTOCOL_API \
                or not isinstance(identity.get("build_revision"), int):
            fail(f"{arch}: build-identity version/protocol/revision mismatch")
        revisions.add(identity["build_revision"])
        bins = {}
        for name in BINARIES:
            path = folder / name
            if not path.is_file():
                fail(f"{arch}: missing binary {name}")
            info = verify_elf(entry, path)
            digest = sha256_file(path)
            recorded = identity["binaries"][name]
            if recorded["sha256"] != digest or recorded["size"] != info["size"]:
                fail(f"{arch} {name}: sha256/size differs from build-identity")
            bins[name] = {"size": info["size"], "sha256": digest}
            sums.append(f"{digest}  {arch}/{name}")
            total += info["size"]
        extra = {p.name for p in folder.iterdir()} - set(BINARIES) - {"build-identity.json"}
        if extra:
            fail(f"{arch}: unexpected files in artifact: {sorted(extra)}")
        targets[arch] = {"binaries": bins}
    if len(sums) != 99:
        fail(f"aggregate must hold exactly 99 binaries (33/35 arch), got {len(sums)}")
    if len(revisions) != 1:
        fail(f"build_revision differs across arches: {sorted(revisions)}")
    built_revision = revisions.pop()
    if revision is not None and built_revision != revision:
        fail(f"binaries built with revision {built_revision}, "
             f"release tag needs {revision}; rebuild, do not relabel")
    output = Path(output)
    shutil.rmtree(output, ignore_errors=True)
    output.mkdir(parents=True)
    for arch, folder in found.items():
        dest = output / arch
        dest.mkdir()
        for name in BINARIES + ["build-identity.json"]:
            shutil.copy2(folder / name, dest / name)
        archive = output / archive_name(version, built_revision, arch)
        write_tarball(archive, arch, dest)
        targets[arch] = {
            "archive": {"name": archive.name, "size": archive.stat().st_size,
                        "sha256": sha256_file(archive)},
            "binaries": targets[arch]["binaries"]}
    manifest = {
        "schema": 2, "repository": "rustwrt/sponsorblocktv-core",
        "channel": channel, "sequence": sequence,
        "issued_at": issued, "expires_at": issued + MANIFEST_MAX_AGE,
        "release_tag": release_tag, "core_version": version,
        "build_revision": built_revision, "protocol_api": PROTOCOL_API,
        "source_sha": source_sha, "arch_count": 33, "binary_count": 99,
        "unsupported_arches": unsupported_arches(doc),
        "targets": {t["arch"]: targets[t["arch"]] for t in active_targets(doc)}}
    (output / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    (output / "SHA256SUMS").write_text("\n".join(sorted(sums)) + "\n")
    print(f"aggregate ok: schema 2, channel {channel}, sequence {sequence}, "
          f"tag {release_tag or '-'}, revision {built_revision}, "
          f"33/35 arch x 3 = 99 binaries, unsupported {sorted(DEFERRED_ARCHES)}, total {total} bytes")


def check_release(directory, release_tag, sequence, now=None, allow_expired=False):
    """Re-verify a schema 2 release manifest against the tarballs in
    directory before signing/publishing. Fails closed on any drift."""
    if release_tag != RELEASE_TAG:
        fail(f"release tag must be exactly {RELEASE_TAG!r}, got {release_tag!r}")
    if not isinstance(sequence, int) or sequence < 1:
        fail("check-release needs --sequence >= 1")
    directory = Path(directory)
    manifest = load_json(directory / "manifest.json")
    fields = {"schema", "repository", "channel", "sequence", "issued_at",
              "expires_at", "release_tag", "core_version", "build_revision",
              "protocol_api", "source_sha", "arch_count", "binary_count",
              "unsupported_arches", "targets"}
    if set(manifest) != fields:
        fail(f"manifest fields mismatch: {sorted(set(manifest) ^ fields)}")
    now = int(time.time()) if now is None else int(now)
    expected = {"schema": 2, "repository": "rustwrt/sponsorblocktv-core",
                "channel": "stable", "sequence": sequence,
                "release_tag": release_tag, "protocol_api": PROTOCOL_API,
                "arch_count": 33, "binary_count": 99}
    for key, value in expected.items():
        if manifest.get(key) != value:
            fail(f"manifest {key}={manifest.get(key)!r}, expected {value!r}")
    if not re.fullmatch(r"[0-9a-f]{40}", manifest.get("source_sha", "")):
        fail("manifest source_sha is not a 40-hex commit")
    if not (0 < manifest["expires_at"] - manifest["issued_at"] <= MANIFEST_MAX_AGE):
        fail("manifest validity window must be within 7 days")
    if not re.fullmatch(r"\d+\.\d+\.\d+", str(manifest.get("core_version", ""))):
        fail("manifest core_version is invalid")
    if not isinstance(manifest.get("build_revision"), int) or manifest["build_revision"] < 1:
        fail("manifest build_revision must be a positive integer")
    if manifest["issued_at"] > now + 300 or (manifest["expires_at"] <= now and not allow_expired):
        fail("manifest is not currently valid (issued/expires)")
    doc = validate(quiet=True)
    if manifest.get("unsupported_arches") != unsupported_arches(doc):
        fail("manifest unsupported_arches must be exactly [arm_fa526, armeb_xscale]")
    if set(manifest["targets"]) != {t["arch"] for t in active_targets(doc)}:
        fail("manifest targets are not exactly the 33 active arches (33/35)")
    for arch, target in manifest["targets"].items():
        archive = target.get("archive", {})
        name = archive_name(manifest["core_version"], manifest["build_revision"], arch)
        path = directory / name
        legacy_name = f"sponsorblocktv-core-{arch}.tar.gz"
        actual_name = archive.get("name")
        if allow_expired and actual_name == legacy_name:
            name = legacy_name; path = directory / name
        if actual_name != name or not path.is_file() \
                or archive.get("size") != path.stat().st_size \
                or archive.get("sha256") != sha256_file(path):
            fail(f"{arch}: archive name/size/sha256 mismatch")
        if set(target.get("binaries", {})) != set(BINARIES):
            fail(f"{arch}: binaries are not exactly the 3 roles")
        with tarfile.open(path, "r:gz") as tar:
            members = {m.name: m for m in tar.getmembers() if m.isfile()}
            want = {f"{arch}/{n}" for n in BINARIES + ["build-identity.json"]}
            if set(members) != want:
                fail(f"{arch}: tarball members {sorted(members)} != {sorted(want)}")
            for role in BINARIES:
                data = tar.extractfile(members[f"{arch}/{role}"]).read()
                record = target["binaries"][role]
                if record.get("size") != len(data) or record.get("sha256") \
                        != hashlib.sha256(data).hexdigest():
                    fail(f"{arch} {role}: size/sha256 mismatch in tarball")
    print(f"check-release ok: {release_tag} sequence {sequence}, "
          f"33 tarballs / 99 binaries match manifest.json (33/35; unsupported {sorted(DEFERRED_ARCHES)})")


def refresh_manifest(directory, output, sequence, issued_at=None):
    """Renew freshness without rebuilding: same source/version/revision/
    targets and archive/binary digests, new sequence and <=7d window."""
    directory, output = Path(directory), Path(output)
    old = load_json(directory / "manifest.json")
    if not isinstance(sequence, int) or sequence <= old.get("sequence", 0):
        fail("refresh sequence must exceed the current manifest sequence")
    check_release(directory, RELEASE_TAG, old["sequence"], now=old["issued_at"], allow_expired=True)
    issued = int(time.time()) if issued_at is None else int(issued_at)
    manifest = json.loads(json.dumps(old))
    manifest.update({"sequence": sequence, "issued_at": issued,
                     "expires_at": issued + MANIFEST_MAX_AGE})
    shutil.rmtree(output, ignore_errors=True)
    output.mkdir(parents=True)
    for arch, target in old["targets"].items():
        old_name = target["archive"]["name"]
        name = archive_name(old["core_version"], old["build_revision"], arch)
        shutil.copy2(directory / old_name, output / name)
        manifest["targets"][arch]["archive"]["name"] = name
    shutil.copy2(directory / "SHA256SUMS", output / "SHA256SUMS")
    (output / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    check_release(output, RELEASE_TAG, sequence, now=issued)
    print(f"refresh ok: stable sequence {old['sequence']} -> {sequence}, "
          f"same source {old['source_sha']} and digests, no rebuild")
    return manifest


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--validate", action="store_true")
    parser.add_argument("--plan", choices=["all", "gate", "rest"])
    parser.add_argument("--setup-toolchain", action="store_true")
    parser.add_argument("--build", metavar="ARCH")
    parser.add_argument("--aggregate", metavar="DIR")
    parser.add_argument("--output", metavar="DIR")
    parser.add_argument("--source", metavar="SHA")
    parser.add_argument("--smoke", action="store_true")
    parser.add_argument("--deferred-trial", action="store_true")
    parser.add_argument("--release-tag", default="")
    parser.add_argument("--sequence", type=int, default=0)
    parser.add_argument("--check-release", metavar="DIR")
    parser.add_argument("--release-revision", metavar="TAG")
    parser.add_argument("--release-config", action="store_true")
    parser.add_argument("--refresh-manifest", metavar="DIR")
    args = parser.parse_args()
    if args.validate:
        validate()
    elif args.plan:
        plan(args.plan)
    elif args.setup_toolchain:
        validate()
        setup_toolchain()
    elif args.build:
        if not args.output:
            fail("--build needs --output")
        build(args.build, args.output, args.smoke, args.deferred_trial)
    elif args.aggregate:
        if not args.output or not args.source:
            fail("--aggregate needs --output and --source")
        aggregate(args.aggregate, args.output, args.source,
                  release_tag=args.release_tag, sequence=args.sequence)
    elif args.check_release:
        check_release(args.check_release, args.release_tag, args.sequence)
    elif args.release_revision:
        print(parse_release_tag(args.release_revision)[1])
    elif args.release_config:
        print(json.dumps(release_config(), sort_keys=True))
    elif args.refresh_manifest:
        if not args.output:
            fail("--refresh-manifest needs --output and --sequence")
        refresh_manifest(args.refresh_manifest, args.output, args.sequence)
    else:
        parser.print_help()
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
