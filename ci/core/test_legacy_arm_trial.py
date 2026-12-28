import unittest
from pathlib import Path
import tempfile
from unittest.mock import patch
import build

class LegacyArmTrialTests(unittest.TestCase):
    def test_trial_is_no_sdk_but_production_remains_deferred(self):
        doc=build.validate(quiet=True)
        original={t["arch"]:t for t in doc["targets"]}
        for arch,cpu in (("arm_fa526","sa1100"),("armeb_xscale","pxa270")):
            t=build.legacy_arm_trial_entry(original[arch])
            self.assertEqual(t["builder"],"static")
            self.assertEqual(t["qemu"]["cpu"],cpu)
            self.assertEqual(original[arch]["builder"],"openwrt-sdk")
            self.assertEqual(original[arch]["qemu"]["cpu"],"arm926")
        self.assertEqual(len(build.active_targets(doc)),33)
        self.assertEqual(set(build.unsupported_arches(doc)),build.DEFERRED_ARCHES)

    def test_no_active_arch_trial(self):
        t=next(t for t in build.matrix()["targets"] if t["arch"]=="x86_64")
        with self.assertRaises(SystemExit):
            build.legacy_arm_trial_entry(t)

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
                e=build.legacy_arm_trial_entry(next(t for t in build.matrix()["targets"] if t["arch"]=="arm_fa526"))
                build.legacy_arm_runtime_probe(e,root/"cc",root,root/"sysroot",built)
                argv=cmd.call_args.args[0]
                self.assertIn("-nostdlib",argv)
                self.assertIn(str(archive),argv)
                self.assertNotIn("-lgcc",argv)
                self.assertEqual(qemu.call_count,3)

    def test_deferred_default_fails_before_toolchain(self):
        with self.assertRaises(SystemExit):
            build.build("arm_fa526","unused",True)

if __name__=="__main__":
    unittest.main()
