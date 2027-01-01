#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
import copy
import hashlib
import tempfile
import unittest
from pathlib import Path

import refresh_stable


NOW = 1_800_000_000
SOURCE = "673e89e54adaa76e286a1310151608904cf7eec3"


def manifest(sequence=3, issued=NOW - 86400, expires=NOW + 6 * 86400):
    targets = {}
    for arch in ("mipsel_24kc", "x86_64"):
        name = f"sponsorblocktv-core_0.2.0-r2_{arch}.tar.gz"
        targets[arch] = {
            "archive": {"name": name, "size": len(name),
                        "sha256": hashlib.sha256(name.encode()).hexdigest()},
            "binaries": {binary: {"size": 1, "sha256": "0" * 64}
                         for binary in ("bridge", "engine", "ctl")},
        }
    return {
        "schema": 2,
        "repository": "rustwrt/sponsorblocktv-core",
        "channel": "stable",
        "sequence": sequence,
        "issued_at": issued,
        "expires_at": expires,
        "release_tag": "stable",
        "core_version": "0.2.0",
        "build_revision": 2,
        "protocol_api": 1,
        "source_sha": SOURCE,
        "arch_count": 2,
        "binary_count": 6,
        "unsupported_arches": [],
        "targets": targets,
    }


def renewed(old):
    new = copy.deepcopy(old)
    new.update(sequence=old["sequence"] + 1, issued_at=NOW, expires_at=NOW + 7 * 86400)
    return new


def release_and_tag(m, root=None):
    assets = []
    for target in m["targets"].values():
        archive = target["archive"]
        assets.append({"name": archive["name"], "digest": "sha256:" + archive["sha256"]})
    for name in ("manifest.json", "manifest.sig", "SHA256SUMS"):
        digest = hashlib.sha256(name.encode()).hexdigest()
        if root is not None:
            digest = hashlib.sha256((Path(root) / name).read_bytes()).hexdigest()
        assets.append({"name": name, "digest": "sha256:" + digest})
    release = {"tag_name": "stable", "draft": False, "prerelease": False, "assets": assets}
    tag = {"object": {"type": "commit", "sha": SOURCE}}
    return release, tag


class RefreshStableTests(unittest.TestCase):
    def assert_rejected(self, fn):
        with self.assertRaises(SystemExit):
            fn()

    def test_valid_pair(self):
        old = manifest()
        result = refresh_stable.validate_pair(old, renewed(old), NOW)
        self.assertEqual(result["new_sequence"], 4)

    def test_sequence_must_be_exactly_plus_one(self):
        old = manifest()
        new = renewed(old)
        new["sequence"] += 1
        self.assert_rejected(lambda: refresh_stable.validate_pair(old, new, NOW))

    def test_non_freshness_field_rejected(self):
        old = manifest()
        new = renewed(old)
        new["source_sha"] = "0" * 40
        self.assert_rejected(lambda: refresh_stable.validate_pair(old, new, NOW))

    def test_compatibility_api_change_rejected(self):
        old = manifest()
        new = renewed(old)
        new["protocol_api"] = 2
        self.assert_rejected(lambda: refresh_stable.validate_pair(old, new, NOW))

    def test_target_digest_change_rejected(self):
        old = manifest()
        new = renewed(old)
        new["targets"]["mipsel_24kc"]["archive"]["sha256"] = "0" * 64
        self.assert_rejected(lambda: refresh_stable.validate_pair(old, new, NOW))

    def test_field_addition_rejected(self):
        old = manifest()
        new = renewed(old)
        new["extra"] = True
        self.assert_rejected(lambda: refresh_stable.validate_pair(old, new, NOW))

    def test_issued_backwards_rejected(self):
        old = manifest()
        new = renewed(old)
        new["issued_at"] = old["issued_at"] - 1
        self.assert_rejected(lambda: refresh_stable.validate_pair(old, new, NOW))

    def test_issued_too_far_future_rejected(self):
        old = manifest()
        new = renewed(old)
        new["issued_at"] = NOW + 301
        new["expires_at"] = new["issued_at"] + 7 * 86400
        self.assert_rejected(lambda: refresh_stable.validate_pair(old, new, NOW))

    def test_window_over_seven_days_rejected(self):
        old = manifest()
        new = renewed(old)
        new["expires_at"] += 1
        self.assert_rejected(lambda: refresh_stable.validate_pair(old, new, NOW))

    def test_expiry_must_extend(self):
        old = manifest(expires=NOW + 7 * 86400)
        new = renewed(old)
        self.assert_rejected(lambda: refresh_stable.validate_pair(old, new, NOW))

    def test_inventory_valid_with_downloaded_bytes(self):
        m = manifest()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for target in m["targets"].values():
                name = target["archive"]["name"]
                (root / name).write_bytes(name.encode())
            for name in ("manifest.json", "manifest.sig", "SHA256SUMS"):
                (root / name).write_bytes(name.encode())
            release, tag = release_and_tag(m, root)
            result = refresh_stable.validate_inventory(m, release, tag, root)
            self.assertEqual(result["asset_count"], 5)

    def test_inventory_rejects_wrong_tag_target(self):
        m = manifest()
        release, tag = release_and_tag(m)
        tag["object"]["sha"] = "0" * 40
        self.assert_rejected(lambda: refresh_stable.validate_inventory(m, release, tag))

    def test_inventory_rejects_extra_asset(self):
        m = manifest()
        release, tag = release_and_tag(m)
        release["assets"].append({"name": "extra", "digest": "sha256:" + "0" * 64})
        self.assert_rejected(lambda: refresh_stable.validate_inventory(m, release, tag))

    def test_inventory_rejects_archive_digest_mismatch(self):
        m = manifest()
        release, tag = release_and_tag(m)
        release["assets"][0]["digest"] = "sha256:" + "0" * 64
        self.assert_rejected(lambda: refresh_stable.validate_inventory(m, release, tag))

    def test_inventory_rejects_immutable_release(self):
        m = manifest()
        release, tag = release_and_tag(m)
        release["immutable"] = True
        self.assert_rejected(lambda: refresh_stable.validate_inventory(m, release, tag))


if __name__ == "__main__":
    unittest.main()
