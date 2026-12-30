#!/usr/bin/env python3
import unittest
import handoff_vm_lab as lab
import build

class VmLabTest(unittest.TestCase):
    def test_fixture_identity_and_sequences(self):
        bins={r:{"size":42,"sha256":"a"*64} for r in lab.ROLES}
        for rev,seq in [(101,101),(101,102),(102,103)]:
            arc={"name":build.archive_name("0.2.0",rev,"x86_64"),"size":42,"sha256":"b"*64}
            v=lab.manifest_for("c"*40,rev,seq,1790000000,arc,bins)
            self.assertEqual((v["channel"],v["arch_count"],v["binary_count"],v["test_only"]),("vm-test",1,3,True))
        for rev,seq in [(13,16),(101,103),(102,102)]:
            with self.assertRaises(ValueError): lab.manifest_for("c"*40,rev,seq,1790000000,arc,bins)
        with self.assertRaises(ValueError): lab.manifest_for("c"*40,102,103,1790000000,arc,{})
        with self.assertRaises(ValueError): lab.manifest_for("invalid",102,103,1790000000,arc,bins)

if __name__=="__main__": unittest.main()
