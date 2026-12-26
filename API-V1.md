# Core local API v1 (trial)

This is additive to existing SponsorBlockTV package integration. The old UCI,
ucode pairing/discovery, private native HTTP module, procd, rpcd status/control/
policy shapes and six Cast CLI command shapes are unchanged. Engine self-test
keeps the old keys `ok`, `version` but now reports the actual shared Cargo
core version (0.2.0 rather than the obsolete package revision 0.2.0-r3). Cast
self-test remains unchanged. The third native executable is `sponsorblocktvctl`.

## Identity and update detection

Engine and bridge `core-info` produce one JSON object without requiring a live
daemon/TV; CLI `--json core-info` wraps the same metadata in its success envelope.
Fields: schema=1, binary role, core_version, build_revision, source_sha, common
build_id, protocol_api=1, supported_protocols=[0,1] (shared contract baseline),
ipc_protocols (engine [0,1], CLI [1], bridge []), capabilities. The build ID is
compiled in, not runtime-environment data. Source/build/revision absent for
unidentified developer builds, and revision 0 marks current CI trial builds.
The three executables must agree on version/revision/commit/build ID and
protocol; this is identity, **not** a signature or qualified release.
Future backend update discovery verifies a separately signed monotonic release
index and signed immutable manifest, exact compatible ABI + all three binary
digests, then stages/tests/atomically activates the bundle. No update downloader
or runtime networking to GitHub is added by this change. An unverified trial
cannot be selected. Existing package production remains untouched.

## Wire contract

One UTF-8 JSON request on the private Unix socket, client half-closes write
(EOF), server sends one JSON reply and closes. No HTTP/TCP/public listener or
remote credentials. Same Linux effective UID is required on both ends; private
0700 owner directory, 0600 socket, owner/no-follow lock and nonblocking flock
prevent a second new daemon; never unlink a live or ambiguous legacy socket.
Canonical trusted ancestor validation permits the normal /var/run→/run and
private sticky /tmp test directories. Legacy valid request/response shapes are
unchanged. Request size 8192 bytes and absolute read budget 1 second. v1
response maximum 262144 bytes, never silently truncated; 1 second write budget.
Malformed JSON/duplicate fields/invalid IDs/schema fail closed. Error replies
may use null id when no valid request id is recoverable.

Request:
```json
{"v":1,"id":"client-unique-request","method":"status","params":{}}
```
Response success:
```json
{"v":1,"id":"client-unique-request","ok":true,"result":{"devices":[]}}
```
Error:
```json
{"v":1,"id":"client-unique-request","ok":false,"error":{"code":"OFFLINE","message":"Device not connected","retryable":true}}
```
IDs are 1..64 ASCII letters/digits/_.:-, no control characters. Methods and
exact parameter shapes are validated. Error codes INVALID_ARGUMENT, NOT_FOUND,
PERMISSION_DENIED, BUSY, CONFLICT, OFFLINE, TIMEOUT, UNSUPPORTED, VERSION,
RESOURCE_LIMIT, INTERNAL and RESPONSE_TOO_LARGE use sanitized stable messages.

Implemented methods:
- health: running daemon, epoch, capabilities/core identity, limits;
- status/device.list: public allowlisted state snapshots, no raw credential
  fields; device.show with id; connection state is actual connected/disconnected/
  connecting, not guessed from service availability; policy and stats fields
  retain current runtime semantics (stats visible only when enabled).
- policy.get {id}; policy.set {id,key,value}: booleans, integer min skip length,
  controller enum, category array or "none"; existing policy validation/storage.
  Returned policy values remain legacy strings; no arbitrary paths.
- playback.control {id,action,value?,text?}: exact existing player action syntax
  and state validation. Acceptance returns command_id; never claim TV executed.
- command.status {id,command_id}: pending, sent (confirmed existing player event),
  delivered (transport-only e.g. dpad), unconfirmed, failed. Old command
  status cannot be reattributed to a later legacy/v1 command; stale queued
  tickets do not execute as a new pending command.

Mutation requests with the same valid request ID and exact method/params replay
the original response for up to 300 seconds in the same daemon epoch; changed
payload with same ID is CONFLICT. Bounded 256 retained entries: live records
are not evicted merely for incoming mutations. Read-only requests are not
cached; use a fresh request ID per read. No exactly-once execution guarantee
across daemon restart/expiry/network interruption. CLI never automatically
retries mutations; ambiguous transport errors retain the request ID when
available. Do not blindly resubmit an unconfirmed action. Device online/command
delivery and UI service availability are separate.

`sponsorblocktvctl` provides version/core-info, health/status/watch (polls
read-only status; JSON mode finite ≤10 polls), devices list/show, policy get/set,
playback and command status. Exit codes 0 success, 2 invalid, 3 not found,
4 denied, 5 busy/conflict/resource limit, 6 offline/network, 7 timeout/
unconfirmed, 8 unsupported/version, 1 other errors. Native three-binary test
artifacts are still trial-only. Scan/pair/device mutations/config/service/
stats-as-separate-operation are explicitly UNSUPPORTED until actual adapter/
parity implementation and review; do not fake them by calling arbitrary shell.
Portable Linux discovery, bounded standalone config/data-directory validation and
real TV integration remain separate work. No new package/UI production writes.

## Qualification boundary

35 distinct SDK architectures × two formats must each have real independent
qualification evidence. Stable manifest validator requires an exact per-format
proof digest and common build ID for every variant. If both formats have
verified identical ABI/config/toolchain and behavior, one triple of binaries
can cover them (35×3 = 105 assets only if all pairs qualify). Otherwise produce
separate ABI variants (up to 70×3 = 210 assets). No artifact count alone proves
compatibility, and no stable signing/publication from this trial.
