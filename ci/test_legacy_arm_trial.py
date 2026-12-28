import unittest
import json
from pathlib import Path
import tempfile
from unittest.mock import patch
import build

class LegacyArmTrialTests(unittest.TestCase):
    def test_legacy_uses_production_no_sdk_gates(self):
        doc=build.validate(quiet=True)
        rows={t["arch"]:t for t in doc["targets"]}
        for arch,cpu,qemu in (("arm_fa526","strongarm","sa1100"),("armeb_xscale","xscale","pxa270")):
            t=rows[arch]
            self.assertEqual(t["builder"],"static")
            self.assertTrue(t["gate"])
            self.assertEqual(t["cpu"],cpu)
            self.assertEqual(t["qemu"]["cpu"],qemu)
        self.assertEqual(len(build.active_targets(doc)),35)
        self.assertEqual(build.unsupported_arches(doc),[])

    def test_legacy_gate_cannot_be_skipped(self):
        with patch("build.setup_toolchain") as setup:
            with self.assertRaises(SystemExit):
                build.build("arm_fa526","unused",False)
            setup.assert_not_called()

    def test_probe_links_exact_musl_and_rust_builtins(self):
        with tempfile.TemporaryDirectory() as td:
            root=Path(td)
            built=root/"built"
            (built/"deps").mkdir(parents=True)
            archive=built/"deps"/"libcompiler_builtins-fixture.rlib"
            archive.touch()
            with patch("build.run") as cmd, patch("build.verify_elf"), patch("build.subprocess.run") as qemu:
                qemu.return_value.returncode=0
                qemu.return_value.stdout="PASS"
                qemu.return_value.stderr=""
                e=next(t for t in build.matrix()["targets"] if t["arch"]=="arm_fa526")
                build.legacy_arm_runtime_probe(e,root/"cc",root,root/"sysroot",archive)
                argv=cmd.call_args.args[0]
                self.assertIn("-nostdlib",argv)
                self.assertIn(str(archive),argv)
                self.assertNotIn("-lgcc",argv)
                self.assertEqual(qemu.call_count,3)

    def test_cargo_uses_actual_target_receipts(self):
        with tempfile.TemporaryDirectory() as td:
            root=Path(td)
            built=root/"custom-target-hash"/"release"
            (built/"deps").mkdir(parents=True)
            archive=built/"deps"/"libcompiler_builtins-fixture.rlib"
            archive.touch()
            lines=[]
            for name in build.BINARIES:
                executable=built/name
                executable.touch()
                lines.append(json.dumps({"reason":"compiler-artifact","target":{"name":name},"executable":str(executable)}))
            lines.append(json.dumps({"reason":"compiler-artifact","target":{"name":"compiler_builtins"},"filenames":[str(archive)]}))
            with patch("build.subprocess.Popen") as popen:
                proc=popen.return_value
                proc.stdout=lines
                proc.wait.return_value=0
                actual,lib=build.legacy_arm_cargo(["cargo","build"],{},root)
            self.assertEqual(actual,built.resolve())
            self.assertEqual(lib,archive.resolve())

    def test_fa526_patch_rejects_unpinned_source(self):
        with tempfile.TemporaryDirectory() as td:
            root=Path(td)
            p=root/"lib/rustlib/src/rust/library/compiler-builtins/compiler-builtins/src/arm.rs"
            p.parent.mkdir(parents=True)
            p.write_bytes(b'"bx lr",')
            with self.assertRaises(SystemExit):
                build.patch_fa526_builtins(root)
            self.assertEqual(p.read_bytes(),b'"bx lr",')

    def test_no_sdk_lock(self):
        self.assertNotIn("openwrt_sdk",build.lock())

if __name__=="__main__":
    unittest.main()
