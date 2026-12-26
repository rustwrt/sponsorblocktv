import json
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch
from native_matrix_trial import matrix,rows,entry,verify_abi,verify_identity,aggregate,native_rustc
class Trial(unittest.TestCase):
    def test_exact(self):
        data=matrix()["include"]
        self.assertEqual(len(data),70)
        self.assertEqual(len({(r["architecture"],r["format"]) for r in data}),70)
        self.assertEqual(len({r["sdk_sha256"] for r in data}),35)
        gate=matrix(subset="gate")["include"];rest=matrix(subset="rest")["include"]
        self.assertEqual(len(gate),2);self.assertEqual(len(rest),68)
        self.assertEqual({r["architecture"] for r in gate},{"x86_64"})
        self.assertEqual(sorted(gate+rest,key=str),sorted(data,key=str))
    def test_entry(self):
        for row in rows():
            for mode in ("apk","ipk"):
                e=entry(row,mode,"a"*40)
                self.assertEqual(e["sdk_sha256"],row["sdk_sha256"])
                self.assertEqual(e["format"],mode)
                self.assertEqual(e["sdk_mode"],"standard" if mode=="apk" else "kwrt-opkg")
                self.assertEqual(e["kmod_policy"],"baseline-v1")
            self.assertNotEqual(entry(row,"apk","a"*40)["packages"][0]["fingerprint"],entry(row,"ipk","a"*40)["packages"][0]["fingerprint"])
            self.assertNotEqual(entry(row,"apk","a"*40)["packages"][0]["fingerprint"],entry(row,"apk","b"*40)["packages"][0]["fingerprint"])
    def test_probe(self):
        good=dict(machine="x",data="big endian",interpreter="/lib/ld-musl-x.so.1",**{"class":"ELF32"})
        verify_abi(good,good)
        for key in good:
            with self.assertRaises(ValueError):verify_abi({**good,key:"bad"},good)
    def test_identity(self):
        info=dict(schema=1,binary="sponsorblocktvctl",protocol_api=1,source_sha="a"*40,build_id="b"*64,build_revision=0)
        verify_identity(info,"sponsorblocktvctl","a"*40,"b"*64)
        for key in info:
            with self.assertRaises(ValueError):
                verify_identity({**info,key:None},"sponsorblocktvctl","a"*40,"b"*64)
    def test_native_rust_prefix(self):
        with TemporaryDirectory() as tmp:
            sdk=Path(tmp);target=sdk/"staging_dir/target-test";usr=target/"usr";usr.mkdir(parents=True)
            wrong=sdk/"staging_dir/hostpkg/bin/rustc";wrong.parent.mkdir(parents=True);wrong.touch()
            with self.assertRaisesRegex(RuntimeError,"missing SDK target-local"):native_rustc(sdk,usr)
            rust=target/"host/bin/rustc";rust.parent.mkdir(parents=True);rust.touch()
            self.assertEqual(native_rustc(sdk,usr),rust)
    def test_missing_matrix(self):
        with TemporaryDirectory() as tmp, patch("native_matrix_trial.git",return_value=""):
            with self.assertRaisesRegex(ValueError,"missing trial targets"):
                aggregate(Path(tmp),"a"*40)
if __name__=="__main__":unittest.main()
