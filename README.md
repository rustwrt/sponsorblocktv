# sponsorblocktv-core

Published from
[`rustwrt/sponsorblocktv-core`](https://github.com/rustwrt/sponsorblocktv-core).
The OpenWrt backend package keeps the name `sponsorblocktv` (with
`luci-app-sponsorblocktv` and its i18n packages) in
[`rustwrt/packages`](https://github.com/rustwrt/packages); that repository
consumes the release artifacts built here and does not rebuild the core.
Package and binary names are unchanged.

## Binaries

| Binary | Role |
|---|---|
| `sponsorblocktv-cast-bridge` | Cast V2 / MDX bridge: `self-test`, `interfaces`, `discover [path]`, `query host [name]`, `query-lan host`, `probe-lan host uuid path` |
| `sponsorblocktv-engine` | Lounge playback and ad handling daemon |
| `sponsorblocktvctl` | Local API v1 CLI (`--json core-info`, `health`, `status`, `devices`, `policy`, `playback`, `watch`, `debug events start|read|stop ID`) |

All three report a common identity via `core-info`: schema, binary role,
core version, build revision, source SHA, build ID, protocol API and
capabilities (including `auto_mute_modes` and `debug_events` limits on
engine/CLI). The build ID is compiled in, not runtime environment data.

## Standalone Linux installation

The Core is a Linux program, not a Windows/macOS executable or an OpenWrt
package. Choose the exact CPU/ABI from the signed release manifest. Verify
the manifest signature with the independently trusted release public key,
its channel, sequence and expiry, then verify the archive and all three
role hashes before extracting. The archive contains only the three
executables; do not add files to it or substitute unsigned CI artifacts.
Install all three together in a user-owned bin directory or a system
prefix. Keep the trusted public key separately from downloaded artifacts.
The platform needs its CA certificate bundle. For the static build use
`OPENSSL_CONF=/dev/null` as for OpenWrt.

Example for an unprivileged Linux user, using an already verified build:

```sh
mkdir -p "$HOME/.local/share"
sponsorblocktv-engine init --default
sponsorblocktv-engine check-config --default
OPENSSL_CONF=/dev/null sponsorblocktv-engine run --default
# In another terminal:
sponsorblocktvctl --socket "${XDG_DATA_HOME:-$HOME/.local/share}/sponsorblocktv/run/engine.sock" health
```

If using XDG_DATA_HOME, create that parent first. The explicit
`--data-dir /absolute/path` alternative works with either a system or user
deployment. Root must provide it explicitly. Paths must be canonical, with no symlink ancestors. The directory must not exist
when running init; no existing file or directory is adopted or overwritten.
Init writes a private 0700 directory and 0600 credential-free configuration
from [the example](examples/standalone-config.json). Failed init is not
silently retried or cleaned up. Review the directory before retrying.
Add only actual, authorized paired screen IDs in the devices array;
do not use placeholder IDs. Each device may specify a name, screen_id
and integer offset in milliseconds. Edit while stopped. This standalone
entry point does not implement Backend configuration management or pairing.
Check-config checks structure, local ownership and policy without connecting
to TVs, writing data, or claiming a screen is online. Run performs that check
then starts the normal daemon. Its foreground socket defaults to
DATA_DIR/run/engine.sock; override with --socket or SBTV_SOCKET and give
the same path to sponsorblocktvctl. No system service is installed
automatically. A data-directory lifetime lock prevents concurrent standalone runs even with different sockets. Do not mix standalone and legacy invocations for one directory. A service manager should run the checked foreground command
as the same dedicated user, with absolute paths and a private data directory.

For upgrading, verify the new signed manifest and all role hashes/identities
before a planned service stop; preserve the private data directory and
config, replace the three matching executables together, run check-config
and check core-info/ctl health after start. Do not stop while an owned
audio restoration or control is outstanding. The engine retains the legacy
positional DATA_DIR invocation and SBTV_SOCKET behavior for Backend-managed
deployments. Never run standalone init on a Backend-owned directory.
The existing signed release format and OpenWrt updater remain unchanged.

## Local API v1

One UTF-8 JSON request on a private Unix socket; the client half-closes its
write side, the server sends one JSON reply and closes. No HTTP/TCP/public
listener. Same effective UID on both ends, `0700` owner directory, `0600`
socket, request limit 8192 bytes, response limit 262144 bytes, malformed
input fails closed.

```json
{"v":1,"id":"client-unique-request","method":"status","params":{}}
```

Methods: `health`, `status`, `device.list`, `device.show`, `policy.get`,
`policy.set`, `debug.events.start|read|stop`, `playback.control`,
`command.status`. `health` reports the IPC limits (request/response
bytes, replay window, debug caps) so the backend can negotiate instead
of guessing. Connection is strictly two-state in legacy RPC, API v1
and the CLI: `connection` is only `connected` or `disconnected`.
It is evidence-based: only a well-formed receiver event (idle state
`-1` counts) marks a TV `connected`; initial/unproven, a full roster
removing the confirmed screen, `loungeScreenDisconnected`, `stop`,
stream loss/expiry, offline and auth failures are all `disconnected`,
and malformed/unknown events never refresh liveness. The detail is
separate, never a third state: `connection_reason`
(`null`|`offline`|`auth_error`|`network_error`, `null` when
connected), `retry_count` (consecutive attempts since the last proven
connection) and `retry_in_ms` (scheduled delay, `0` when an attempt
is due, `null` when connected). `core-info` advertises exactly the
two states plus these reason/retry fields.

## Auto Mute

Per-TV policy `auto_mute_mode`: `off` | `normal` | `aggressive`
(`sponsorblocktvctl policy set ID auto_mute_mode aggressive`). The
legacy `mute_ads` boolean stays compatible (`1` = normal, `0` = off;
explicit enum wins within each config tier, and writes keep both keys
in sync, with `mute_ads=0` for aggressive so an older binary downgrades
to no-mute). Normal mutes ads only. Aggressive also mutes confirmed
idle/paused/buffering playback, but only with a confirmed roster,
exactly one controller, fresh playback+audio samples and no manual or
navigation conflict; a pre-muted TV is never acquired, external
volume/unmute relinquishes ownership and suppresses re-mute until main
playback resumes, and restore waits for confirmed main Playing. Each
TV is independent (multi-TV safe). Anonymous `onVolumeChanged`
matching is inferred ownership, not authenticated attribution.

## Debug events

`debug.events.start|read|stop {id}` (CLI: `debug events start ID`)
captures TV events for 60 s: at most 256 events seen, last 32
sanitized records retained (allowlisted event names, field names/types,
optional normalized bounded playback/ad/audio primitives and relative
elapsed milliseconds; unknown names are per-window keyed labels).
No raw strings or nested values, no
token (exact `{id}` params; same-UID Unix IPC only), no disk log, no
upload. Capture can start for a registered paired TV while disconnected; reader replacement preserves the bounded capture. Connection phases and deviceInfo key/type shapes are recorded without raw identifiers or metadata values; only explicit stop or expiry clears the retained data. Survey/Premium
overlays are recorded shape-only; there is no automatic dismissal
until receiver controls are verified.

## Build: static 35/35 architectures

CI (`.github/workflows/core.yml`) builds all 35 OpenWrt 25.12 architectures
× 3 binaries = 105 static musl binaries without the OpenWrt SDK.
The two legacy ARM CPUs use pinned no-SDK fixes, strict C clock/thread/atomic
and real daemon/CLI IPC checks in addition to QEMU smoke. The release manifest
records `arch_count: 35`, `binary_count: 105` and `unsupported_arches: []`.

- pinned Rust `nightly-2026-12-16` with `build-std` (hash-verified in
  `ci/toolchain.lock.json`),
- self-built musl 1.2.5 sysroot and static OpenSSL 3.5.10
  (`--openssldir=/etc/ssl`, built-in providers only) per architecture,
- 17 LLVM triples and 7 custom target specs in `ci/targets/`,
- one 35-architecture build matrix (no separate gate/canary job);
  the 13 hard CPUs (incl. mipsel_24kc for MT7621-class routers) run
  qemu-user smoke inside their own build job, and all 35 must pass
  before aggregate/stable,
- the aggregate job requires exactly 105 binaries, verifies ELF
  class/endian/machine/flags, no `PT_INTERP` and no `DT_NEEDED`, packs 35
  deterministic per-arch tarballs and emits the schema 2 `manifest.json`
  (channel/sequence/issued/expires ≤7d/release_tag/core_version/
  build_revision/protocol_api/source_sha, per-arch archive + per-role
  size/sha256) + `SHA256SUMS`. Unsigned CI manifests (channel `ci`,
  sequence 0) must never be activated by the backend,
- cache keys cover `build.py`, `matrix.json`, target JSONs, toolchain
  lock and `Cargo.lock`, so a build-logic change cannot reuse a stale
  sysroot/target cache,
- release is stable-only and automatic on push to `main`: fixed tag
  `stable`, fixed manifest URL
  `https://github.com/rustwrt/sponsorblocktv-core/releases/download/stable/manifest.json`,
  with `core_version`/`build_revision` from `ci/release.json` and a
  monotonic `sequence`. All 35 active architectures must pass; assets
  are verified in a pending draft before stable is deleted/recreated
  at the new commit. Any failure keeps the old stable. Manual dispatch
  `publish=true` remains an override. Freshness renewal
  (`.github/workflows/refresh-stable.yml`, daily) re-signs the same
  digests with `sequence+1` and a new <=7-day window without rebuilding
  35 architectures. It compiles the revision into
  core-info, re-verifies the schema 2 manifest against the final
  tarballs, signs the exact `manifest.json` bytes with the dedicated
  Ed25519 usign key whose private half exists only as the
  `CORE_RELEASE_USIGN_PRIVATE_KEY` GitHub Actions secret (materialised
  only in the release job, removed right after signing), verifies
  `manifest.sig` against `ci/core-release.pub`
  (fingerprint `dd28862a9cffb53e`; the backend packages that public key
  at `/usr/share/sponsorblocktv/core-release.pub`), adds a Sigstore
  build-provenance attestation as provenance only, creates a pending draft,
  verifies the exact 38 assets, then deletes/recreates only `stable`;
  any failure before that leaves the previous stable untouched. Backend
  retries the fixed URL during the brief replace window; running Core
  is not interrupted,
- size profile: `opt-level = "z"`, fat LTO, stripped symbols.

Static binaries run on OpenWrt 24.x and 25.x. The package init script must
set `OPENSSL_CONF=/dev/null` so the static OpenSSL does not read the system
`/etc/ssl/openssl.cnf`; CA certificates still come from
`/etc/ssl/certs/ca-certificates.crt`. No `libopenssl`/`libgcc` dependency.

Local entry points:

```sh
python3 ci/build.py --validate
python3 ci/test_build.py
python3 ci/build.py --build x86_64 --output /tmp/sponsorblocktv-core-x86_64 --smoke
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


### Core update while the TV is playing (r8)
The new engine can offer a clean Playing/Paused boundary, close only its
controller transports, join all retained tasks and adopt the next signed
image in the existing process. It never sends a playback stop/pause or
volume mutation to make an update eligible. With multiple TVs, all workers
must offer or park before the online readers detach. An uncertain/muted/ad,
pending-command, active capture or unjoined-task condition remains a deferral:
the backend holds the staged signed payload and retries automatically. A
never-bound receiver with no local ownership can park without pretending
that the remote TV is offline. The optional health readiness hint only
schedules an attempt; it does not authorize the signed handoff. On abort,
the old worker resumes/rebinds. Active video continues independently of a
short controller reconnection, and a real-TV test is needed to quantify
that control gap. An r7-to-r8 transition still obeys the running r7 engine's
older admission rules; stopping service deliberately remains an immediate
alternative.
