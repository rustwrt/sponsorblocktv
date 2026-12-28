#!/usr/bin/env python3
"""Fixture checks for policy-only cache warming; no network or real cache changes."""
import hashlib
import importlib.util
import json
import pathlib
import tempfile
import unittest

ROOT=pathlib.Path(__file__).resolve().parents[2]
CORE=ROOT/".github/workflows/core.yml"
WARM=ROOT/".github/workflows/warm-core-cache.yml"
spec=importlib.util.spec_from_file_location("verify_cache",ROOT/".github/scripts/verify-core-toolchain.py")
verify_cache=importlib.util.module_from_spec(spec)
spec.loader.exec_module(verify_cache)

class Policy(unittest.TestCase):
    def test_policy_only_push_never_runs_release_workflow(self):
        core=CORE.read_text()
        push=core.split("  push:\n",1)[1].split("  pull_request:",1)[0]
        self.assertIn("branches: [main]",push)
        self.assertNotIn(".github/",push)
        self.assertNotIn("research/legacy-arm-no-sdk",core)
        warm=WARM.read_text()
        triggers=warm.split("\non:\n",1)[1].split("\npermissions:",1)[0]
        self.assertEqual(triggers.strip(),"workflow_dispatch:")
        self.assertNotIn("\n  scope:",warm)
        self.assertIn("github.event_name == 'workflow_dispatch'",warm)
        self.assertNotIn("--build ",warm)
        self.assertNotIn("contents: write",warm)
        self.assertNotIn("release create",warm)
    def test_shared_cache_has_single_writer_and_equal_restore_paths(self):
        core=CORE.read_text()
        plan,build=core.split("\n  build:\n",1)
        build=build.split("\n  aggregate:\n",1)[0]
        self.assertEqual(plan.count("name: Save compact toolchain once"),1)
        self.assertEqual(plan.count("name: Save locked Cargo registry once"),1)
        self.assertNotIn("sbtv-rustup-v3-",build.split("actions/upload-artifact",1)[1])
        self.assertNotIn("sbtv-cargo-v1-",build.split("actions/upload-artifact",1)[1])
        self.assertIn("steps.sysroot-cache.outputs.cache-hit != 'true'",build)
        self.assertIn("steps.target-cache.outputs.cache-hit != 'true'",build)
        import re
        pattern=r"path: \|\n((?:            .+\n)+)          key: sbtv-rustup-v3-"
        lists=re.findall(pattern,core+WARM.read_text())
        self.assertEqual(len(lists),5)
        self.assertTrue(all(x==lists[0] for x in lists))
        for name in ("/rust\n","/llvm\n","/.toolchain-*\n","/src/channel-rust-nightly.toml\n","/src/musl-*.tar.gz\n","/src/openssl-*.tar.gz\n"):
            self.assertIn(name,lists[0])
        self.assertNotIn("rust-stage",lists[0])
        self.assertNotIn("src/*",lists[0])
        self.assertIn("sbtv-rustup-v2-",core)
        self.assertIn("sbtv-rustup-v2-",WARM.read_text())
    def test_native_cache_keys_unchanged(self):
        core=CORE.read_text()
        self.assertIn("sbtv-sysroot-v2-${{ matrix.arch }}-${{ hashFiles('ci/toolchain.lock.json', 'ci/matrix.json', 'ci/build.py', 'ci/targets/*.json') }}",core)
        self.assertIn("sbtv-target-v2-${{ matrix.arch }}-${{ hashFiles('ci/toolchain.lock.json', 'Cargo.lock', 'ci/matrix.json', 'ci/build.py', 'ci/targets/*.json') }}",core)

class Verify(unittest.TestCase):
    def setUp(self):
        self.tmp=tempfile.TemporaryDirectory(prefix="core-cache-fixture-")
        self.addCleanup(self.tmp.cleanup)
        self.root=pathlib.Path(self.tmp.name);self.cache=self.root/"cache";self.cache.mkdir()
        (self.cache/"src").mkdir()
        for rel in ("rust/bin","llvm/bin","rust/lib/rustlib/src/rust/library"):
            (self.cache/rel).mkdir(parents=True)
        files={"channel-rust-nightly.toml":b"channel","musl-1.tar.gz":b"musl","openssl-1.tar.gz":b"ssl"}
        for name,b in files.items():(self.cache/"src"/name).write_bytes(b)
        def item(name):
            return {"url":"https://example.invalid/"+name,"sha256":hashlib.sha256(files[name]).hexdigest()}
        self.lock=self.root/"lock.json"
        self.lock.write_text(json.dumps({"rust":{"rustc_commit":"exact-commit","llvm_version":"23.1.7","channel_manifest":item("channel-rust-nightly.toml")},"llvm":{"version":"23.1.7"},"musl":item("musl-1.tar.gz"),"openssl":item("openssl-1.tar.gz")}))
        digest=hashlib.sha256(self.lock.read_bytes()).hexdigest()
        self.marker=self.cache/(".toolchain-"+digest[:16]);self.marker.write_text(digest+"\n")
        for tool in ("rustc","cargo"):
            p=self.cache/"rust/bin"/tool;p.write_text("#!/bin/sh\nprintf 'exact-commit\\nLLVM version: 23.1.7\\n'\n");p.chmod(0o755)
        for tool in ("clang","clang++","ld.lld","llvm-ar","llvm-ranlib","llvm-strip","llvm-objcopy"):
            p=self.cache/"llvm/bin"/tool;p.write_text("#!/bin/sh\nprintf '23.1.7\\n'\n");p.chmod(0o755)
    def test_valid_compact_cache(self):verify_cache.verify(self.cache,self.lock)
    def test_wrong_source(self):
        (self.cache/"src/musl-1.tar.gz").write_text("changed")
        with self.assertRaisesRegex(ValueError,"source archive mismatch"):verify_cache.verify(self.cache,self.lock)
    def test_wrong_marker(self):
        self.marker.write_text("wrong")
        with self.assertRaisesRegex(ValueError,"marker"):verify_cache.verify(self.cache,self.lock)
    def test_missing_tool(self):
        (self.cache/"llvm/bin/llvm-ar").unlink()
        with self.assertRaisesRegex(ValueError,"missing LLVM"):verify_cache.verify(self.cache,self.lock)

if __name__=="__main__":unittest.main()
