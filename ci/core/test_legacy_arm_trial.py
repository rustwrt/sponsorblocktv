import unittest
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

    def test_deferred_default_fails_before_toolchain(self):
        with self.assertRaises(SystemExit):
            build.build("arm_fa526","unused",True)

if __name__=="__main__":
    unittest.main()
