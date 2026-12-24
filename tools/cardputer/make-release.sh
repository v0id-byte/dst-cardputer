#!/bin/sh
# Lay out the assets of a GitHub release as the self-updater expects them.
# It only writes files; publishing is `gh release create vX.Y.Z <out>/*`.
#
#   tools/cardputer/make-release.sh <aarch64 dst> [x86_64 dst] [out-dir]
#
# Tag: vX.Y.Z (X.Y.Z = Cargo.toml version). Assets:
#   dst-cardputer_X.Y.Z_arm64.deb   for package installs
#   dst-linux-aarch64               for bare-binary installs
#   dst-linux-x86_64                (when given)
#   SHA256SUMS                      covers all of the above; required
set -eu
arm=$1
x86=${2:-}
out=${3:-dist}
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out"
[ "$arm" -ef "$out/dst-linux-aarch64" ] || cp "$arm" "$out/dst-linux-aarch64"
if [ -n "$x86" ]; then
    [ "$x86" -ef "$out/dst-linux-x86_64" ] || cp "$x86" "$out/dst-linux-x86_64"
fi
sh "$here/build-deb.sh" "$out/dst-linux-aarch64" "$out" >/dev/null
cd "$out"
if command -v sha256sum >/dev/null 2>&1; then
    sha256sum dst-* > SHA256SUMS
else
    shasum -a 256 dst-* > SHA256SUMS
fi
cat SHA256SUMS
