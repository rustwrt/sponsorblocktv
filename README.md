# sponsorblocktv-core

Rust core for SponsorBlockTV on OpenWrt, published from
[`rustwrt/sponsorblocktv-core`](https://github.com/rustwrt/sponsorblocktv-core).
The OpenWrt backend package keeps the name `sponsorblocktv` (with
`luci-app-sponsorblocktv` and its i18n packages) in
[`rustwrt/packages`](https://github.com/rustwrt/packages); that repository
consumes the release artifacts built here and does not rebuild the core.
Package and binary names are unchanged.

## Binaries

| Binary | Role |
|---|---|
| `sponsorblocktv-cast-bridge` | Cast V2 / YouTube MDX bridge: `self-test`, `interfaces`, `discover [path]`, `query host [name]`, `query-lan host`, `probe-lan host uuid path` |
| `sponsorblocktv-engine` | Lounge playback and ad handling daemon |
| `sponsorblocktvctl` | Local API v1 CLI (`--json core-info`, `health`, `status`, `devices`, `policy`, `playback`, `watch`) |

All three report a common identity via `core-info`: schema, binary role,
core version, build revision, source SHA, build ID, protocol API and
capabilities. The build ID is compiled in, not runtime environment data.

## Local API v1

One UTF-8 JSON request on a private Unix socket; the client half-closes its
write side, the server sends one JSON reply and closes. No HTTP/TCP/public
listener. Same effective UID on both ends, `0700` owner directory, `0600`
socket, request limit 8192 bytes, response limit 262144 bytes, malformed
input fails closed.

```json
{"v":1,"id":"client-unique-request","method":"status","params":{}}
```

## Build: static, no SDK, 35 architectures

CI (`.github/workflows/core.yml`) builds all 35 OpenWrt 25.12 architectures
× 3 binaries = 105 static musl binaries without the OpenWrt SDK:

- pinned Rust `nightly-2026-12-16` with `build-std` (hash-verified in
  `ci/core/toolchain.lock.json`),
- self-built musl 1.2.5 sysroot and static OpenSSL 3.5.10
  (`--openssldir=/etc/ssl`, built-in providers only) per architecture,
- 17 LLVM triples and 7 custom target specs in `ci/core/targets/`,
- a 13-architecture gate (x86_64 and aarch64_cortex-a53 canaries, the
  hard armeb/fa526/i586/loongarch/mips32/mips64el/powerpc/powerpc64
  targets and mipsel_24kc for MT7621-class routers, with qemu-user smoke
  tests) must pass before the remaining 22
  architectures fan out,
- the aggregate job requires exactly 105 binaries, verifies ELF
  class/endian/machine/flags, no `PT_INTERP` and no `DT_NEEDED`, and emits
  `manifest.json` + `SHA256SUMS`,
- size profile: `opt-level = "z"`, fat LTO, stripped symbols.

Static binaries run on OpenWrt 24.x and 25.x. The package init script must
set `OPENSSL_CONF=/dev/null` so the static OpenSSL does not read the system
`/etc/ssl/openssl.cnf`; CA certificates still come from
`/etc/ssl/certs/ca-certificates.crt`. No `libopenssl`/`libgcc` dependency.

Local entry points:

```sh
python3 ci/core/build.py --validate
python3 ci/core/test_build.py
python3 ci/core/build.py --build x86_64 --output /tmp/sponsorblocktv-core-x86_64 --smoke
cargo test --locked --features discovery
```

## Notes

- Discovery uses fixed `/sbin/uci` and `/bin/ubus` commands with bounded
  time/output; IPv6-only receivers are not supported by that flow.
- Cast TLS accepts self-signed receiver certificates; Cast device
  authentication is not implemented.
- qemu-user smoke tests are not a substitute for a real-router test.

## Provenance and license

Extracted from `rustwrt/packages@d6ca272e6922ce120b95a296d02c4853e5d394e3`.
The implementation is informed by Cast V2 / MDX protocol references
(cast-sender, oxicast, PyChromecast) and originated from iSponsorBlockTV by
dmunozv04. GPL-3.0-or-later; see `LICENSE`. Cargo dependencies retain their
own licenses, pinned in `Cargo.lock`.
