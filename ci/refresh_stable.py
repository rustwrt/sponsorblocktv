#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Fail-closed validation for in-place stable manifest freshness renewal.

Renewal replaces only manifest.sig then manifest.json on the existing
stable release.  The tag target, archives, SHA256SUMS and every manifest
field except sequence/issued_at/expires_at must remain identical.
"""
import argparse
import hashlib
import json
import sys
import time
from pathlib import Path

MAX_AGE = 7 * 86400
FRESHNESS_FIELDS = {"sequence", "issued_at", "expires_at"}


def fail(message):
    raise SystemExit(f"error: {message}")


def load_json(path):
    with open(path, encoding="utf-8") as fh:
        return json.load(fh)


def sha256_file(path):
    digest = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def require_int(manifest, field):
    value = manifest.get(field)
    if not isinstance(value, int) or isinstance(value, bool):
        fail(f"manifest {field} must be an integer")
    return value


def validate_pair(old, new, now=None):
    """Validate that new is a freshness-only successor of old."""
    if not isinstance(old, dict) or not isinstance(new, dict):
        fail("manifests must be JSON objects")
    if set(old) != set(new):
        fail("manifest field set changed during freshness renewal")
    changed = {key for key in old if old[key] != new[key]}
    if not changed <= FRESHNESS_FIELDS:
        fail(f"non-freshness manifest fields changed: {sorted(changed - FRESHNESS_FIELDS)}")

    old_sequence = require_int(old, "sequence")
    new_sequence = require_int(new, "sequence")
    old_issued = require_int(old, "issued_at")
    new_issued = require_int(new, "issued_at")
    old_expires = require_int(old, "expires_at")
    new_expires = require_int(new, "expires_at")
    now = int(time.time()) if now is None else int(now)

    if new_sequence != old_sequence + 1:
        fail(f"sequence must increase by exactly one: {old_sequence} -> {new_sequence}")
    if new_issued < old_issued:
        fail("issued_at moved backwards")
    if new_issued > now + 300:
        fail("issued_at is more than 300 seconds in the future")
    if not (0 < new_expires - new_issued <= MAX_AGE):
        fail("new manifest validity window must be positive and at most 7 days")
    if new_expires <= old_expires:
        fail("new expiry does not extend the old expiry")
    if new_expires <= now:
        fail("new manifest is already expired")
    return {
        "old_sequence": old_sequence,
        "new_sequence": new_sequence,
        "issued_at": new_issued,
        "expires_at": new_expires,
    }


def expected_assets(manifest):
    targets = manifest.get("targets")
    if not isinstance(targets, dict) or not targets:
        fail("manifest targets must be a non-empty object")
    archives = {}
    for arch, target in targets.items():
        if not isinstance(arch, str) or not arch or not isinstance(target, dict):
            fail("manifest target entry is invalid")
        archive = target.get("archive")
        binaries = target.get("binaries")
        if not isinstance(archive, dict) or not isinstance(binaries, dict) or len(binaries) != 3:
            fail(f"manifest target archive/binaries are invalid: {arch}")
        name = archive.get("name")
        digest = archive.get("sha256")
        size = archive.get("size")
        if not isinstance(name, str) or not name or "/" in name:
            fail("manifest target archive name is invalid")
        if name in archives:
            fail(f"duplicate manifest archive: {name}")
        if not isinstance(digest, str) or len(digest) != 64:
            fail(f"manifest archive digest is invalid: {name}")
        if not isinstance(size, int) or isinstance(size, bool) or size <= 0:
            fail(f"manifest archive size is invalid: {name}")
        archives[name] = digest
    if manifest.get("arch_count") != len(archives):
        fail("manifest arch_count does not match targets")
    if manifest.get("binary_count") != len(archives) * 3:
        fail("manifest binary_count does not match targets")
    return archives


def validate_inventory(manifest, release, tag_ref, downloaded_dir=None):
    """Validate live release/tag inventory against the signed manifest."""
    if release.get("tag_name") != "stable":
        fail("release tag_name is not stable")
    if release.get("draft") is not False or release.get("prerelease") is not False:
        fail("stable release must be published and not a prerelease")
    if release.get("immutable") is True:
        fail("stable release is immutable; in-place freshness renewal is unavailable")

    source_sha = manifest.get("source_sha")
    tag_object = tag_ref.get("object") if isinstance(tag_ref, dict) else None
    if not isinstance(tag_object, dict) or tag_object.get("sha") != source_sha:
        fail("stable tag target does not equal manifest source_sha")
    if tag_object.get("type") not in ("commit", "tag"):
        fail("stable tag target type is invalid")

    archives = expected_assets(manifest)
    expected_names = set(archives) | {"manifest.json", "manifest.sig", "SHA256SUMS"}
    assets = release.get("assets")
    if not isinstance(assets, list):
        fail("release assets must be a list")
    by_name = {}
    for asset in assets:
        name = asset.get("name") if isinstance(asset, dict) else None
        if not isinstance(name, str) or name in by_name:
            fail("release asset names must be unique strings")
        by_name[name] = asset
    if set(by_name) != expected_names:
        fail(
            "release asset inventory mismatch: "
            f"missing={sorted(expected_names - set(by_name))} "
            f"extra={sorted(set(by_name) - expected_names)}"
        )

    for name, expected_digest in archives.items():
        digest = by_name[name].get("digest")
        if digest != f"sha256:{expected_digest}":
            fail(f"release archive digest mismatch: {name}")

    if downloaded_dir is not None:
        root = Path(downloaded_dir)
        local_names = {path.name for path in root.iterdir() if path.is_file()}
        if local_names != expected_names:
            fail("downloaded asset inventory does not match manifest")
        for name in expected_names:
            local_digest = sha256_file(root / name)
            if name in archives and local_digest != archives[name]:
                fail(f"downloaded archive digest mismatch: {name}")
            remote_digest = by_name[name].get("digest")
            if remote_digest != f"sha256:{local_digest}":
                fail(f"downloaded asset differs from live release digest: {name}")

    return {
        "arch_count": len(archives),
        "asset_count": len(expected_names),
        "source_sha": source_sha,
    }


def main(argv=None):
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest="command", required=True)

    pair = sub.add_parser("validate-pair")
    pair.add_argument("old_manifest")
    pair.add_argument("new_manifest")
    pair.add_argument("--now", type=int)

    inventory = sub.add_parser("validate-inventory")
    inventory.add_argument("manifest")
    inventory.add_argument("release_json")
    inventory.add_argument("tag_ref_json")
    inventory.add_argument("--downloaded-dir")

    args = parser.parse_args(argv)
    if args.command == "validate-pair":
        result = validate_pair(load_json(args.old_manifest), load_json(args.new_manifest), args.now)
    else:
        result = validate_inventory(
            load_json(args.manifest),
            load_json(args.release_json),
            load_json(args.tag_ref_json),
            args.downloaded_dir,
        )
    print(json.dumps(result, sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
