#!/usr/bin/env bash
# Proof only: direct upstream Rust distribution + verified x86 SDK sysroot.
# Not equivalent to patched SDK rust/host until native comparison qualifies it.
# A pristine official SDK may not have .config after feeds install. Always
# initialize through the SDK's normal Kconfig target before editing symbols.
configure_sdk_openssl() {
  make defconfig || return
  [ -f .config ] || { echo 'SDK defconfig did not create .config' >&2; return 1; }
  sed -i '/^CONFIG_PACKAGE_libopenssl=/d;/^# CONFIG_PACKAGE_libopenssl is not set$/d' .config || return
  printf 'CONFIG_PACKAGE_libopenssl=m\n' >> .config || return
  make defconfig || return
  grep -Eq '^CONFIG_PACKAGE_libopenssl=[my]$' .config || { echo 'SDK Kconfig rejected required libopenssl' >&2; return 1; }
}
# Sourcing this file exposes only the configuration helper for offline tests.
if [[ "${BASH_SOURCE[0]}" != "$0" ]]; then return; fi
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
work=${RUNNER_TEMP:?}/sponsor-core-sdk-trial
out=${RUNNER_TEMP:?}/sponsor-core-openwrt-trial
mkdir -p "$work" "$out"
readarray -t metadata < <(python3 - "$root/ci/openwrt-matrix.json" <<'PY'
import json,sys
r=next(x for x in json.load(open(sys.argv[1]))['targets'] if x['architecture']=='x86_64')
print(r['sdk_url']);print(r['sdk_sha256'])
PY
)
url=${metadata[0]};sha=${metadata[1]}
cache=${RUNNER_TEMP}/sponsor-core-sdk-cache
mkdir -p "$cache"
archive="$cache/$sha.tar.zst"
if ! [ -f "$archive" ] || ! printf '%s  %s\n' "$sha" "$archive" | sha256sum -c --status; then
  rm -f "$archive.tmp"
  curl --fail --location --retry 3 --retry-max-time 180 --connect-timeout 20 --max-time 900 "$url" -o "$archive.tmp"
  printf '%s  %s\n' "$sha" "$archive.tmp" | sha256sum -c -
  mv "$archive.tmp" "$archive"
fi
printf '%s  %s\n' "$sha" "$archive" | sha256sum -c -
mkdir "$work/sdk"
tar --no-same-owner -xf "$archive" --strip-components=1 -C "$work/sdk"
sdk="$work/sdk"
cd "$sdk"
# Official 25.12.6 archive pins all feed commits; only use exact archive inputs.
./scripts/feeds update -a
./scripts/feeds install -p packages openssl
# Select only the required target OpenSSL package using normal Kconfig.
configure_sdk_openssl
make package/feeds/base/openssl/compile -j4 V=sc
shopt -s nullglob
gccs=("$sdk"/staging_dir/toolchain-*/bin/x86_64-openwrt-linux-musl-gcc)
headers=("$sdk"/staging_dir/target-*/usr/include/openssl/ssl.h)
if [ "${#gccs[@]}" != 1 ] || [ "${#headers[@]}" != 1 ]; then echo 'Ambiguous/missing SDK compiler or OpenSSL staging headers'; exit 1; fi
gcc=${gccs[0]}
usr=${headers[0]%/include/openssl/ssl.h}
tc=${gcc%/bin/*}
export PATH="$tc/bin:$PATH" STAGING_DIR="$sdk/staging_dir"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="$gcc"
export CC_x86_64_unknown_linux_musl="$gcc"
export AR_x86_64_unknown_linux_musl="${gcc%-gcc}-ar"
export OPENSSL_NO_VENDOR=1 OPENSSL_STATIC=0 OPENSSL_DIR="$usr"
export OPENSSL_INCLUDE_DIR="$usr/include" OPENSSL_LIB_DIR="$usr/lib"
export RUSTFLAGS='-Ctarget-feature=-crt-static'
export CARGO_TARGET_DIR="$work/cargo-target"
cd "$root"
export SBTV_BUILD_SOURCE_SHA="$GITHUB_SHA" SBTV_BUILD_REVISION=0
SBTV_BUILD_ID=$(python3 ci/build_identity.py --source-sha "$GITHUB_SHA" --target x86_64-unknown-linux-musl --libdir "$usr/lib" --includedir "$usr/include" --cc "$gcc" --sdk-sha "$sha" --config "$sdk/.config" --feeds "$sdk/feeds.conf.default" --rustflags="$RUSTFLAGS" --output "$out/build-identity.json")
export SBTV_BUILD_ID
rustup target add --toolchain 1.96.0 x86_64-unknown-linux-musl
cargo +1.96.0 fetch --locked --target x86_64-unknown-linux-musl
cargo +1.96.0 build --locked --offline --release --features discovery --bins --target x86_64-unknown-linux-musl
for bin in sponsorblocktv-cast-bridge sponsorblocktv-engine sponsorblocktvctl; do
  install -m0755 "$CARGO_TARGET_DIR/x86_64-unknown-linux-musl/release/$bin" "$out/$bin"
done
# Run actual musl binaries on the same CPU using the verified SDK's loader
# and target libs, not the runner's glibc/libssl.
mapfile -t loaders < <(find "$tc" -name ld-musl-x86_64.so.1 \( -type f -o -type l \) -exec readlink -f {} \; | sort -u)
if [ "${#loaders[@]}" != 1 ]; then echo 'Expected exactly one musl loader'; printf '%s\n' "${loaders[@]}"; exit 1; fi
loader=${loaders[0]}
case "$loader" in "$tc"/*) ;; *) echo "Musl loader outside verified SDK"; exit 1;; esac
for bin in sponsorblocktv-cast-bridge sponsorblocktv-engine sponsorblocktvctl; do
  if [ "$bin" = sponsorblocktvctl ]; then
    timeout 30 "$loader" --library-path "$usr/lib:$tc/lib:$tc/usr/lib" "$out/$bin" --json core-info | tee "$out/$bin.core-info.json"
  else
    timeout 30 "$loader" --library-path "$usr/lib:$tc/lib:$tc/usr/lib" "$out/$bin" self-test | tee "$out/$bin.self-test.json"
    timeout 30 "$loader" --library-path "$usr/lib:$tc/lib:$tc/usr/lib" "$out/$bin" core-info | tee "$out/$bin.core-info.json"
  fi
done
python3 ci/trial_manifest.py --mode openwrt-x86_64-trial --output "$out" --source-sha "$GITHUB_SHA" --sdk-sha "$sha" --rustc "$(rustc +1.96.0 -Vv)"
