# Standalone SponsorBlockTV Rust core (trial extraction)

The authoritative Rust core repository is `rustwrt/sponsorblocktv-core`
(local directory `sponsorblocktv-core`): this is the **sponsorblock-core**
Rust engine. The OpenWrt backend package keeps the name `sponsorblocktv`
(with `luci-app-sponsorblocktv` and its i18n packages) in `rustwrt/packages`;
package names are unchanged.

This initial tree is the exact 18-file Rust subtree from
`rustwrt/packages@d6ca272e6922ce120b95a296d02c4853e5d394e3` (tree
`80f2dc13f6c56cedbc88a959af9be2c5a4c4b7cb`), with original notices. See
`ci/source-origin.json`. Source migration is not a package migration: the current
package repository, stable packages, and site feed remain untouched.

## Current trial only

An ordinary main push starts Linux x86_64 host tests and release-mode builds of
the two existing runtime binaries and native CLI. A separate x86_64 musl experiment downloads the exact
official 25.12.6 SDK archive from the pinned inventory, builds target OpenSSL,
uses SDK GCC and a locked upstream Rust 1.96.0 distribution, and checks ELF and
both local self-tests via the SDK's dynamic musl loader. Neither is a production
release. The latter is not yet proven equivalent to OpenWrt's patched rust/host.
Both jobs upload short-lived **TRIAL** artifacts with per-file size/SHA256
and source/build metadata; contents permission is read-only, no GitHub Release,
no production signing key or token. Historical origin bytes are verified unchanged; current build identity binds the
clean committed source SHA/tree and resolved inputs. See API-V1.md.

The current core retains its crate name, Cargo.lock, two executable names and
existing JSON/CLI contracts. Standalone Linux builds prove the local codec/TLS
and engine fixture tests, not router functionality. LAN interface discovery
currently depends on fixed OpenWrt UCI/ubus commands; on non-OpenWrt platforms it
must not scan arbitrary interfaces. The existing UCI/ucode pair store,
configuration validator, procd and LuCI remain in packages. Do not launch the
standalone daemon as root on arbitrary configuration until the portable adapter
and bounded Rust configuration validation are separately reviewed. No real TV or
account is contacted by the trial.

## 35 architecture / 70 delivery matrix

`ci/openwrt-matrix.json` records 35 pinned official SDK archive SHA256s, target,
subtarget, package architecture, firmware and paired APK/IPK formats from the
actual existing 70 native build plan. These are inventory identities, not claims
of new core compatibility. 31 archs use the SDK-patched rust/host (1.96.0); four
external targets use pinned nightly 2026-12-16 with build-std:
armeb_xscale, mips64_mips64r2, mips64_octeonplus and mips64el_mips64r2. The
external target JSONs are copied unchanged. SDK rust-values.mk derives the exact
Rust triple, soft/hard-float flags, dynamic musl CRT and linker parameters; do
not infer ARM/PPC float ABI or MIPS endianness from CPU name alone. E.g. PPC
464fp and 8548 require opposite FPU settings despite sharing a Rust triple.
Target OpenSSL headers/libs are explicit and never taken from host/vendored
OpenSSL. AArch64 outline-atomics, ARM EABI/FPU, MIPS ISA/ABI/FPU and i386
instruction-level baselines must be preserved.

The private C HTTP module `sponsorblocktv_uclient.so` remains a package-native
component, linked to actual libucode/libubox and the installed ustream TLS
backend. It must not be shipped as a generic prebuilt Rust release asset.
The Rust bridge/engine use dynamic libssl/libcrypto; the wrapper and binary
contract must agree on ELF class, endian, machine, e_flags, interpreter,
required SONAME/symbol versions, compiler flags and SDK ABI. For each
architecture, compare exact APK/IPK SDK config, target sysroots, output linkage,
native CLI and runtime tests. Identical SDK archive alone is insufficient.
If formats differ, publish two explicitly qualified ABI variants, not a
compromise binary. 70 Rust compiles can become 35 only when paired formats
prove equivalence; future package/UI-only updates then avoid Rust compilation.
This is not a measured wall-time speedup. The current rust/host distribution
canary preserves official patched compiler provenance but does not remove
compilation on source changes or across incompatible SDKs.

## Stable release contract and future automatic pipeline

After each ABI is qualified, ordinary release-version pushes (or protected
immutable version tags) will:
1. plan exact source commit, Cargo.lock, toolchain + SDK + feed commits, config,
   target/ABI, OpenSSL dependency digests and features;
2. build each **distinct qualified ABI identity** in parallel with exact
   input-keyed SDK/compiler/cargo caches, never share compiled output by name
   across ABI or untrusted source; verify every restored asset digest;
3. run native/QEMU smoke and package-wrapper protocol compatibility tests;
   retain provenance, SBOM/attestations and exact APK/IPK compatibility evidence;
4. stage a draft immutable GitHub Release in this repo, collect every current
   target's two binaries, and create one canonical manifest (below);
5. verify all 35x2 architecture/format slots, unique assets, exact bytes and
   signed manifest using a separately pinned offline production key before
   promoting the draft. Check GitHub release asset digests after promotion;
   never overwrite an old tag/asset. No stable release from canary, partial,
   missing, unsupported or unqualified matrix.

The production signing key is not configured in this trial, and automatic
stable publishing is intentionally not active. The future signer may be an
offline approval service or dedicated restricted signing workflow. GitHub
artifact attestations supplement but do not replace the router's pinned-key
signature validation. `ci/release_gate.py` is an offline contract validator for
a complete signed inventory; it is not a complete attestation or ELF verifier,
and it does not publish. All build/qualification evidence must be independently
verified before signing. No existing site/package signing secrets are reused.

The future release is named `core-v<semver>-r<revision>` with immutable binary
assets (three per qualified ABI variant), `core-manifest.json`, and detached
Ed25519 `core-manifest.sig` signing the exact UTF-8 manifest bytes. The manifest
has schema=1, repository, channel=stable, source SHA, core version/revision,
protocol_api (explicit integer contract, not the current hardcoded self-test
version), matrix SHA256, signing_key_id (SHA256 of pinned public-key DER), tag
and variants. Each variant has exact architecture/target/subtarget, firmware SDK
version, ABI family, SDK digest, musl, qualified formats, ABI ID and qualification
evidence digest, plus ABI details (ELF class/endian/machine/e_flags/interpreter,
NEEDED, OpenSSL ABI hash, config/toolchain/Rust input digests) and a map of all three
binary roles to exact asset name, size and SHA256. Never alias a mutable latest
release or select only by CPU family.

## Future router downloader (not implemented)

The user chose a runtime downloader in packages. Keep the private C module and
wrapper locally package-managed, and pin a trusted production public key and
supported manifest/API version. Use explicit stable immutable version/tag and
compatible ABI/format mapping; download manifest/signature with TLS verification,
verify signature before interpreting any untrusted URLs/paths, and derive exact
GitHub asset URLs from the pinned repository/tag/safe filenames. Enforce size
and SHA256, architecture/ELF loader/SONAME, required API, and no executable
symlink/owned writable directories. Stage all three binaries in a private persistent
root-owned slot, verify bundle together and self-test before atomic active-slot
switch; transport/signature/hash/ABI failure leaves the last working pair,
never deletes it, never falls back to arbitrary newer or reversed-downgrade
versions. Retain prior verified compatible pair for explicit rollback, use
a lock to prevent concurrent downloads, limit disk use, no provider tokens or
credentials in URLs/logs, no download on each start. Router startup should
continue offline on verified cached pair; fresh install without a valid pair
fails visibly rather than running a partial/unverified executable. Verify the
actual native Ed25519 verification utility and signature format on OpenWrt
25.12 APK and IPK before integration, and ensure key rotation requires an
independent trusted transition. Test a stock/new VM, router, interrupted download,
wrong architecture, missing OpenSSL, bad signature/digest, incompatible API and
rollback before publishing package integration.

The safer alternative is downloading this same immutable signed release at
package build time (preserves offline installs and package-manager trust), but
runtime download is the selected design and is deferred until the stable core
release and updater verification are ready.

API v1 and native CLI are additive trial functionality; see [API-V1.md](API-V1.md). Stable release gate requires explicit proof for every architecture/format slot. Only if both formats qualify as equivalent for all35 does the triple count become105; separate ABI variants may require up to210 binaries.
