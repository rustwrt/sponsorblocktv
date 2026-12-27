#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Unit tests for the core matrix/ELF/aggregate logic (no builds)."""
import importlib.util
import json
import struct
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("build_arch", HERE / "build.py")
build_arch = importlib.util.module_from_spec(spec)
spec.loader.exec_module(build_arch)


def fake_elf(elf_class=64, endian="little", machine=62, flags=0, interp=False):
    fmt = "<" if endian == "little" else ">"
    ident = b"\x7fELF" + bytes([2 if elf_class == 64 else 1,
                                 1 if endian == "little" else 2, 1, 0]) + b"\x00" * 8
    phnum = 1 if interp else 0
    if elf_class == 64:
        header = struct.pack(fmt + "HHIQQQIHHHHHH", 2, machine, 1, 0, 64, 0,
                             flags, 64, 56, phnum, 0, 0, 0)
        phdr = struct.pack(fmt + "IIQQQQQQ", 3, 4, 0, 0, 0, 0, 0, 0) if interp else b""
    else:
        header = struct.pack(fmt + "HHIIIIIHHHHHH", 2, machine, 1, 0, 52, 0,
                             flags, 52, 32, phnum, 0, 0, 0)
        phdr = struct.pack(fmt + "IIIIIIII", 3, 0, 0, 0, 0, 0, 4, 0) if interp else b""
    blob = ident + header + phdr
    return blob + b"\x00" * max(0, 128 - len(blob))


class MatrixTest(unittest.TestCase):
    def test_validate(self):
        doc = build_arch.validate(quiet=True)
        self.assertEqual(len(doc["targets"]), 35)
        self.assertEqual(sum(t["gate"] for t in doc["targets"]), 13)
        self.assertEqual(len({t["llvm_target"] for t in doc["targets"]}), 17)
        self.assertEqual(sum(t["target"].endswith(".json")
                             for t in doc["targets"]), 7)

    def test_elf_static_ok(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "bin"
            path.write_bytes(fake_elf())
            info = build_arch.elf_info(path)
            self.assertFalse(info["interp"])
            self.assertEqual(info["needed"], [])
            self.assertEqual(info["machine"], 62)

    def test_elf_interp_rejected(self):
        entry = {"arch": "x86_64", "elf": {"class": 64, "endian": "little",
                                           "machine": 62, "flags_mask": 0,
                                           "flags_value": 0}}
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "bin"
            path.write_bytes(fake_elf(interp=True))
            with self.assertRaises(SystemExit):
                build_arch.verify_elf(entry, path)

    def test_gate_includes_mt7621_and_x86_64(self):
        doc = build_arch.validate(quiet=True)
        gate = {t["arch"]: t for t in doc["targets"] if t["gate"]}
        self.assertIn("x86_64", gate)
        self.assertIn("mipsel_24kc", gate)  # MT7621 class
        # Exact CPU model, no FPU: 74Kf would hide hard-float ABI bugs.
        self.assertEqual(gate["mipsel_24kc"]["qemu"],
                         {"bin": "qemu-mipsel-static", "cpu": "24Kc"})
        for arch, entry in gate.items():
            if arch != "x86_64":
                self.assertTrue(entry.get("qemu"), arch)

    def test_mips_hard_float_rejected_soft_ok(self):
        entry = {"arch": "mipsel_24kc",
                 "elf": {"class": 32, "endian": "little", "machine": 8,
                         "flags_mask": 0xF0001000, "flags_value": 0x70001000}}
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "bin"
            path.write_bytes(fake_elf(32, "little", 8, 0x70001400))  # hard-float
            with self.assertRaises(SystemExit):
                build_arch.verify_elf(entry, path)
            path.write_bytes(fake_elf(32, "little", 8, 0x70001800))  # soft-float
            build_arch.verify_elf(entry, path)
            # Wrong endian/machine/flags are rejected too (armeb/fa526 class).
            path.write_bytes(fake_elf(32, "big", 8, 0x70001800))
            with self.assertRaises(SystemExit):
                build_arch.verify_elf(entry, path)

    def test_aggregate_requires_105(self):
        doc = build_arch.validate(quiet=True)
        source = "1" * 40
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "artifacts"
            for entry in doc["targets"]:
                folder = root / f"sponsorblocktv-core-{entry['arch']}-{source}"
                folder.mkdir(parents=True)
                identity = {"arch": entry["arch"], "source_sha": source,
                            "binaries": {}}
                elf = entry["elf"]
                for name in build_arch.BINARIES:
                    blob = fake_elf(elf["class"], elf["endian"], elf["machine"],
                                    elf["flags_value"])
                    (folder / name).write_bytes(blob)
                    identity["binaries"][name] = {
                        "size": len(blob),
                        "sha256": build_arch.hashlib.sha256(blob).hexdigest()}
                (folder / "build-identity.json").write_text(json.dumps(identity))
            out = Path(tmp) / "out"
            build_arch.aggregate(root, out, source)
            manifest = json.loads((out / "manifest.json").read_text())
            self.assertEqual(manifest["binary_count"], 105)
            self.assertEqual(len((out / "SHA256SUMS").read_text().splitlines()), 105)


if __name__ == "__main__":
    unittest.main()
