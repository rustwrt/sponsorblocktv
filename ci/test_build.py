#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Unit tests for the core matrix/ELF/aggregate logic (no builds)."""
import importlib.util
import json
import struct
import tempfile
import unittest
from unittest import mock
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
    def test_legacy_empty_status_resource_contract(self):
        for cpu, rss in [(None, None), (None, 8847360), (0, 1), (137.25, 123456)]:
            payload = {"devices": [], "resources": {"cpu_percent": cpu,
                                                    "memory_rss_bytes": rss}}
            self.assertTrue(build_arch.valid_empty_status(payload), payload)
        invalid = [
            {"devices": []}, {"devices": [], "resources": {}},
            {"devices": [], "resources": {"cpu_percent": None}},
            {"devices": [], "resources": {"cpu_percent": True, "memory_rss_bytes": 1}},
            {"devices": [], "resources": {"cpu_percent": -1, "memory_rss_bytes": 1}},
            {"devices": [], "resources": {"cpu_percent": float("nan"), "memory_rss_bytes": 1}},
            {"devices": [], "resources": {"cpu_percent": float("inf"), "memory_rss_bytes": 1}},
            {"devices": [], "resources": {"cpu_percent": 0, "memory_rss_bytes": False}},
            {"devices": [], "resources": {"cpu_percent": 0, "memory_rss_bytes": 0}},
            {"devices": [], "resources": {"cpu_percent": 0, "memory_rss_bytes": 1.5}},
            {"devices": [], "resources": {"cpu_percent": 0, "memory_rss_bytes": 2**64}},
            {"devices": [{}], "resources": {"cpu_percent": None, "memory_rss_bytes": None}},
            {"devices": [], "resources": {"cpu_percent": None, "memory_rss_bytes": None, "extra": 1}},
        ]
        for payload in invalid:
            self.assertFalse(build_arch.valid_empty_status(payload), payload)

    def test_validate(self):
        doc = build_arch.validate(quiet=True)
        self.assertEqual(len(doc["targets"]), 35)
        self.assertEqual(sum(t["gate"] for t in doc["targets"]), 13)
        self.assertEqual({t["status"] for t in doc["targets"]}, {"active"})
        self.assertEqual({t["builder"] for t in doc["targets"]}, {"static"})
        self.assertEqual(len({t["llvm_target"] for t in doc["targets"]}), 17)
        self.assertEqual(sum(t["target"].endswith(".json")
                             for t in doc["targets"]), 7)

    def test_release_config(self):
        cfg = build_arch.release_config()
        self.assertEqual(cfg["version"], build_arch.core_version())
        self.assertGreaterEqual(cfg["revision"], 1)
        self.assertGreaterEqual(cfg["sequence"], 1)
        self.assertEqual(cfg["release_tag"], "stable")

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

    def make_artifacts(self, root, source, revision=None):
        if revision is None:
            revision = build_arch.release_config()["revision"]
        doc = build_arch.validate(quiet=True)
        for entry in build_arch.active_targets(doc):
            folder = root / f"sponsorblocktv-core-{entry['arch']}-{source}"
            folder.mkdir(parents=True)
            identity = {"arch": entry["arch"], "source_sha": source,
                        "core_version": build_arch.core_version(),
                        "build_revision": revision,
                        "protocol_api": build_arch.PROTOCOL_API,
                        "builder": "static", "toolchain_lock_sha256": build_arch.lock_hash(),
                        "cpu": entry["cpu"], "target": entry["target"],
                        "binaries": {}}
            if entry["gate"]:
                identity["smoke"] = {"status": "pass", "checks": {
                    name: {"rc": 0} for name in ("sponsorblocktvctl --json core-info", "sponsorblocktv-engine core-info",
                        "sponsorblocktv-cast-bridge core-info", "sponsorblocktv-cast-bridge self-test")}}
            if entry["arch"] in build_arch.LEGACY_ARM_ARCHES:
                identity["c_smoke"] = {"status": "pass", "checks": ["clock","threads","atomic"]}
                identity["ipc_smoke"] = {"status": "pass", "checks": ["health","status","rpcd","debug_unknown","duplicate_lock","original_daemon"]}
            elf = entry["elf"]
            for name in build_arch.BINARIES:
                blob = fake_elf(elf["class"], elf["endian"], elf["machine"],
                                elf["flags_value"])
                (folder / name).write_bytes(blob)
                identity["binaries"][name] = {
                    "size": len(blob),
                    "sha256": build_arch.hashlib.sha256(blob).hexdigest()}
            (folder / "build-identity.json").write_text(json.dumps(identity))

    def test_aggregate_requires_105_of_35(self):
        source = "1" * 40
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "artifacts"; root.mkdir()
            self.make_artifacts(root, source)
            out = Path(tmp) / "out"
            build_arch.aggregate(root, out, source)
            manifest = json.loads((out / "manifest.json").read_text())
            self.assertEqual(manifest["schema"], 2)
            self.assertEqual(manifest["channel"], "ci")
            self.assertEqual(manifest["sequence"], 0)
            self.assertEqual(manifest["binary_count"], 105)
            self.assertEqual(len(manifest["targets"]), 35)
            self.assertEqual(len((out / "SHA256SUMS").read_text().splitlines()), 105)
            for arch, target in manifest["targets"].items():
                archive = out / target["archive"]["name"]
                self.assertEqual(target["archive"]["name"],
                                 f"sponsorblocktv-core_{build_arch.core_version()}"
                                 f"-r{build_arch.release_config()['revision']}_{arch}.tar.gz")
                self.assertEqual(target["archive"]["size"], archive.stat().st_size)
                self.assertEqual(target["archive"]["sha256"],
                                 build_arch.sha256_file(archive))
                self.assertEqual(set(target["binaries"]), set(build_arch.BINARIES))

    def test_aggregate_release_schema2_and_check(self):
        source = "2" * 40
        tag = "stable"
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "artifacts"; root.mkdir()
            self.make_artifacts(root, source)
            out = Path(tmp) / "out"
            build_arch.aggregate(root, out, source, release_tag=tag,
                                 sequence=1, issued_at=1800000000)
            manifest = json.loads((out / "manifest.json").read_text())
            self.assertEqual(
                {k: manifest[k] for k in ("schema", "channel", "sequence",
                 "release_tag", "build_revision", "protocol_api",
                 "arch_count", "binary_count")},
                {"schema": 2, "channel": "stable", "sequence": 1,
                 "release_tag": tag, "protocol_api": build_arch.PROTOCOL_API,
                 "build_revision": build_arch.release_config()["revision"],
                 "arch_count": 35, "binary_count": 105})
            self.assertEqual(manifest["unsupported_arches"], [])
            self.assertEqual(manifest["expires_at"] - manifest["issued_at"],
                             7 * 86400)
            build_arch.check_release(out, tag, 1, now=1800000100)
            with self.assertRaises(SystemExit):  # wrong sequence
                build_arch.check_release(out, tag, 2, now=1800000100)
            with self.assertRaises(SystemExit):  # expired
                build_arch.check_release(out, tag, 1, now=1800604801)

    def test_aggregate_release_revision_mismatch_rejected(self):
        source = "3" * 40
        tag = "stable"
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "artifacts"; root.mkdir()
            self.make_artifacts(root, source, revision=build_arch.release_config()["revision"] + 1)
            with self.assertRaises(SystemExit):
                build_arch.aggregate(root, Path(tmp) / "out", source,
                                     release_tag=tag, sequence=1)

    def test_aggregate_rejects_missing_legacy_gate(self):
        source = "5" * 40
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "artifacts"; root.mkdir()
            self.make_artifacts(root, source)
            path=root/f"sponsorblocktv-core-arm_fa526-{source}"/"build-identity.json"
            identity=json.loads(path.read_text())
            identity.pop("ipc_smoke")
            path.write_text(json.dumps(identity))
            with self.assertRaises(SystemExit):
                build_arch.aggregate(root,Path(tmp)/"out",source)

    def test_legacy_partition_only_renewal(self):
        source="6"*40
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp)/"artifacts";root.mkdir()
            self.make_artifacts(root,source)
            out=Path(tmp)/"out";renewed=Path(tmp)/"renewed"
            build_arch.aggregate(root,out,source,release_tag="stable",sequence=1,issued_at=1800000000)
            m=json.loads((out/"manifest.json").read_text())
            for arch in build_arch.LEGACY_ARM_ARCHES:
                (out/m["targets"].pop(arch)["archive"]["name"]).unlink()
            m.update(arch_count=33,binary_count=99,protocol_api=1,unsupported_arches=sorted(build_arch.LEGACY_ARM_ARCHES))
            (out/"manifest.json").write_text(json.dumps(m))
            sums=(out/"SHA256SUMS").read_text().splitlines()
            (out/"SHA256SUMS").write_text("\n".join(line for line in sums if not any(f"  {arch}/" in line for arch in build_arch.LEGACY_ARM_ARCHES))+"\n")
            with self.assertRaises(SystemExit):
                build_arch.check_release(out,"stable",1,now=1800000001)
            with mock.patch.object(build_arch.subprocess,"run",side_effect=OSError("missing original proof")):
                with self.assertRaises(SystemExit):
                    build_arch.refresh_manifest(out,renewed,2,issued_at=1800000001)
            with mock.patch.object(build_arch,"verify_legacy_refresh_signature") as verified:
                new=build_arch.refresh_manifest(out,renewed,2,issued_at=1800000001)
                verified.assert_called_once_with(out)
            self.assertEqual(new["protocol_api"],1)
            with self.assertRaises(SystemExit):
                build_arch.check_release(renewed,"stable",2,now=1800000001)
            self.assertEqual(new["arch_count"],33)
            self.assertEqual(new["targets"],m["targets"])

    def test_refresh_manifest_same_digests(self):
        source = "4" * 40
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "artifacts"; root.mkdir()
            self.make_artifacts(root, source)
            out = Path(tmp) / "out"; renewed = Path(tmp) / "renewed"
            build_arch.aggregate(root, out, source, release_tag="stable",
                                 sequence=1, issued_at=1800000000)
            old = json.loads((out / "manifest.json").read_text())
            build_arch.refresh_manifest(out, renewed, 2, issued_at=1800500000)
            new = json.loads((renewed / "manifest.json").read_text())
            self.assertEqual(new["sequence"], 2)
            for arch in old["targets"]:
                self.assertEqual(new["targets"][arch]["archive"]["name"],
                                 f"sponsorblocktv-core_{build_arch.core_version()}"
                                 f"-r{build_arch.release_config()['revision']}_{arch}.tar.gz")
                self.assertEqual(new["targets"][arch]["archive"]["sha256"],
                                 old["targets"][arch]["archive"]["sha256"])
                self.assertEqual(new["targets"][arch]["binaries"],
                                 old["targets"][arch]["binaries"])
            self.assertEqual(new["source_sha"], old["source_sha"])
            self.assertEqual(new["expires_at"] - new["issued_at"], 7 * 86400)


if __name__ == "__main__":
    unittest.main()
