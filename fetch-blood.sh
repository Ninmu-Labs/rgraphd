#!/usr/bin/env bash
# Installs the version of Blood that this repository needs into ~/.blood, unless it is there.
set -euo pipefail
version=0.0.25
commit=eec87c7c41066a7962c51a349c190f0d2c645cfa
sum=274a4dcb8b763c0f565110f77aa764f26b1d46dd071cbed569ecf195ede8adb3
[ -x ~/.blood/toolchains/v$version/blood ] && exit
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
curl -fsSL -o "$tmp/install.sh" "https://raw.githubusercontent.com/anomalyco/blood/$commit/tools/install/install.sh"
echo "$sum  $tmp/install.sh" | sha256sum -c --quiet
# It checks the toolchain against the checksums of its release.
sh "$tmp/install.sh" --version $version
