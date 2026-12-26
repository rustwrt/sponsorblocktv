#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "$0")/build-openwrt-x86-trial.sh"
fixture=$(mktemp -d)
trap 'rm -rf "$fixture"' EXIT
cd "$fixture"
cat > Makefile <<'MAKE'
.PHONY: defconfig
defconfig:
	@echo defconfig >> calls
	@test -f .config || printf 'CONFIG_USE_APK=y\n# CONFIG_PACKAGE_libopenssl is not set\n' > .config
MAKE
# Live failure: feeds installed successfully but .config does not exist.
test ! -e .config
configure_sdk_openssl
test "$(wc -l < calls)" -eq 2
test "$(grep -c '^CONFIG_PACKAGE_libopenssl=m$' .config)" -eq 1
grep -qx 'CONFIG_USE_APK=y' .config
# Existing config may already have conflicting lines; normalize only required symbol.
printf 'CONFIG_PACKAGE_libopenssl=y\n# CONFIG_PACKAGE_libopenssl is not set\nCONFIG_FIXTURE_KEEP=y\n' >> .config
configure_sdk_openssl
test "$(wc -l < calls)" -eq 4
test "$(grep -c '^CONFIG_PACKAGE_libopenssl=' .config)" -eq 1
grep -qx 'CONFIG_PACKAGE_libopenssl=m' .config
grep -qx 'CONFIG_FIXTURE_KEEP=y' .config
# An SDK rejecting this package must fail; never pretend dependency selected.
cat > Makefile <<'MAKE'
.PHONY: defconfig
defconfig:
	@printf '# CONFIG_PACKAGE_libopenssl is not set\n' > .config
MAKE
if configure_sdk_openssl; then echo 'Expected Kconfig rejection to fail' >&2; exit 1; fi
echo 'SDK config fixture: fresh / existing / rejected PASS'
