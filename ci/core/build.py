#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""No-SDK static musl build for rustwrt/sponsorblocktv-core.

35 OpenWrt architectures x 3 binaries, pinned nightly + build-std,
self-built musl 1.2.5 sysroot and static OpenSSL 3.5.10
(openssldir /etc/ssl). No OpenWrt SDK, no dynamic libopenssl.

Modes: --validate | --plan gate|rest | --setup-toolchain |
       --build ARCH --output DIR [--smoke] |
       --aggregate DIR --output DIR --source SHA
"""
import argparse
import hashlib
import json
import os
import re
import shutil
import struct
import subprocess
import sys
import tarfile
import time
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
MATRIX_PATH = ROOT / "ci/core/matrix.json"
LOCK_PATH = ROOT / "ci/core/toolchain.lock.json"
BINARIES = ["sponsorblocktv-cast-bridge", "sponsorblocktv-engine", "sponsorblocktvctl"]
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
GATE_ARCHES = {
    "x86_64", "aarch64_cortex-a53", "armeb_xscale", "arm_fa526",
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


def validate(quiet=False):
    doc = matrix()
    targets = doc["targets"]
    arches = [t["arch"] for t in targets]
    if len(arches) != 35 or set(arches) != EXPECTED_ARCHES:
        fail(f"matrix must hold exactly the 35 OpenWrt arches, got {sorted(arches)}")
    if doc.get("binaries") != BINARIES:
        fail("matrix binaries mismatch")
    gate = {t["arch"] for t in targets if t["gate"]}
    if gate != GATE_ARCHES:
        fail(f"gate must be the 13 canary/hard arches (incl. MT7621 mipsel_24kc + x86_64), got {sorted(gate)}")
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
    lk = lock()
    for section in ("rust", "llvm", "musl", "openssl"):
        if section not in lk:
            fail(f"toolchain.lock.json missing {section}")
    hashes = [lk["rust"]["channel_manifest"]["sha256"],
              lk["llvm"]["sha256"], lk["musl"]["sha256"], lk["openssl"]["sha256"]]
    hashes += [c["sha256"] for c in lk["rust"]["components"]]
    for h in hashes:
        if len(h) != 64 or any(c not in "0123456789abcdef" for c in h):
            fail(f"bad sha256 in toolchain.lock.json: {h}")
    if lk["openssl"].get("openssldir") != "/etc/ssl":
        fail("openssl openssldir must be /etc/ssl")
    if not quiet:
        print(f"validate ok: 35 arch, 17 llvm triples, 7 custom JSON, "
              f"gate {len(gate)}, rest {35 - len(gate)}, lock {lock_hash()[:12]}")
    return doc


def plan(subset):
    doc = validate(quiet=True)
    rows = [t for t in doc["targets"] if t["gate"] == (subset == "gate")]
    print(json.dumps({"include": [{"arch": t["arch"]} for t in rows]}))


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
# generated by ci/core/build.py for {entry['arch']}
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
    # musl 1.2.5 static only.
    musl_archive = src_dir / Path(lk["musl"]["url"]).name
    extract_tar(musl_archive, work)
    musl_src = find_one(work, "musl-*")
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
             "-fno-builtin", "-c", str(ROOT / f"ci/core/{name}.c"), "-o", str(obj)], env=env)
        run([str(llvm_prefix / "bin/llvm-ar"), "rcs",
             str(sysroot / f"usr/lib/{name}.a"), str(obj)], env=env)
    for crt in ("crtbegin.o", "crtend.o", "crtbeginS.o", "crtendS.o"):
        run([str(wrapper), "-c", str(empty_c), "-o",
             str(sysroot / "usr/lib" / crt)], env=env)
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
    """qemu-user smoke for gate/canary arches. Smoke only: it does not
    prove a real router, and the qemu cpu is the nearest model."""
    checks = [("sponsorblocktvctl", ["--json", "core-info"]),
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


def build(arch, output, do_smoke):
    doc = validate()
    entry = next((t for t in doc["targets"] if t["arch"] == arch), None)
    if entry is None:
        fail(f"unknown arch {arch}")
    rust_prefix, llvm_prefix, src_dir = setup_toolchain()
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
        "SBTV_BUILD_REVISION": "0",
    }
    if epoch.isdigit():
        env["SOURCE_DATE_EPOCH"] = epoch
    cargo = str(rust_prefix / "bin/cargo")
    run([cargo, "fetch", "--locked"], env=env, cwd=ROOT)
    target_dir = Path(os.environ.get("SBTV_TARGET_DIR", ROOT / "target"))
    run([cargo, "build", "--release", "--locked",
         "--features", "discovery", "--bins",
         "-Z", "build-std=std,panic_abort", "-Z", "json-target-spec",
         "--target", target_arg, "--target-dir", str(target_dir)],
        env=env, cwd=ROOT)
    built = target_dir / stem / "release"
    output = Path(output)
    shutil.rmtree(output, ignore_errors=True)
    output.mkdir(parents=True)
    identity = {
        "schema": 1, "repository": "rustwrt/sponsorblocktv-core",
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
        "static": True, "binaries": {},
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
    (output / "build-identity.json").write_text(
        json.dumps(identity, indent=2) + "\n")
    total = sum(b["size"] for b in identity["binaries"].values())
    print(f"{arch}: 3 binaries, total {total} bytes -> {output}")


def aggregate(root, output, source_sha):
    doc = validate()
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
        if arch == "105":
            continue
        if arch in found:
            fail(f"duplicate artifact for arch {arch}")
        found[arch] = child
    expected = {t["arch"] for t in doc["targets"]}
    if set(found) != expected:
        fail(f"aggregate arch mismatch: missing {sorted(expected - set(found))}, "
             f"extra {sorted(set(found) - expected)}")
    manifest = {"schema": 1, "repository": "rustwrt/sponsorblocktv-core",
                "source_sha": source_sha, "toolchain_lock_sha256": lock_hash(),
                "arch_count": 35, "binary_count": 105, "targets": {}}
    sums = []
    total = 0
    for entry in doc["targets"]:
        arch = entry["arch"]
        folder = found[arch]
        identity = load_json(folder / "build-identity.json")
        if identity.get("arch") != arch or identity.get("source_sha") != source_sha:
            fail(f"{arch}: build-identity arch/source mismatch")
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
        manifest["targets"][arch] = {
            "target": entry["target"], "llvm_target": entry["llvm_target"],
            "cpu": entry["cpu"], "binaries": bins,
            "total_size": sum(b["size"] for b in bins.values())}
    if len(sums) != 105:
        fail(f"aggregate must hold exactly 105 binaries, got {len(sums)}")
    manifest["total_size"] = total
    output = Path(output)
    shutil.rmtree(output, ignore_errors=True)
    output.mkdir(parents=True)
    for arch, folder in found.items():
        dest = output / arch
        dest.mkdir()
        for name in BINARIES + ["build-identity.json"]:
            shutil.copy2(folder / name, dest / name)
    (output / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    (output / "SHA256SUMS").write_text("\n".join(sorted(sums)) + "\n")
    print(f"aggregate ok: 35 arch x 3 = 105 binaries, total {total} bytes")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--validate", action="store_true")
    parser.add_argument("--plan", choices=["gate", "rest"])
    parser.add_argument("--setup-toolchain", action="store_true")
    parser.add_argument("--build", metavar="ARCH")
    parser.add_argument("--aggregate", metavar="DIR")
    parser.add_argument("--output", metavar="DIR")
    parser.add_argument("--source", metavar="SHA")
    parser.add_argument("--smoke", action="store_true")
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
        build(args.build, args.output, args.smoke)
    elif args.aggregate:
        if not args.output or not args.source:
            fail("--aggregate needs --output and --source")
        aggregate(args.aggregate, args.output, args.source)
    else:
        parser.print_help()
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
