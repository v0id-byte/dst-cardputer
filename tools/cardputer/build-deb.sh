#!/bin/sh
# Build the dst-cardputer .deb for the CardputerZero AppStore.
#
#   tools/cardputer/build-deb.sh <aarch64 dst binary> [out-dir]
#
# The version comes from Cargo.toml. Needs dpkg-deb (Debian, or `brew install
# dpkg` on macOS). Publish with `czdev publish --deb <file>` from the repo root
# (app-builder.json holds the store listing).
set -eu
bin=$1
out=${2:-build}
root=$(cd "$(dirname "$0")/../.." && pwd)
here=$root/tools/cardputer
ver=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)
pkg=dst-cardputer
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
chmod 755 "$stage"   # mktemp makes it 0700; it becomes / in the archive

# The store only allows package-named files in /usr/bin, so dst and the
# launcher wrapper live in /usr/lib/$pkg and /usr/bin/$pkg is a shim. The shim
# execs the real path so the process is still named `dst` (the per-terminal
# instance check matches on it).
lib=/usr/lib/$pkg
install -d "$stage/DEBIAN" "$stage/usr/bin" "$stage$lib" \
    "$stage/usr/share/APPLaunch/applications" "$stage/usr/share/APPLaunch/share/images" \
    "$stage/usr/share/doc/$pkg"
install -m 755 "$bin" "$stage$lib/dst"
install -m 755 "$here/dst-app" "$stage$lib/dst-app"
printf '#!/bin/sh\nexec %s/dst "$@"\n' "$lib" > "$stage/usr/bin/$pkg"
chmod 755 "$stage/usr/bin/$pkg"
install -m 644 "$here/dst.png" "$stage/usr/share/APPLaunch/share/images/$pkg.png"
cat > "$stage/usr/share/APPLaunch/applications/$pkg.desktop" <<DESK
[Desktop Entry]
Name=DeepSeek TUI
Exec=$lib/dst-app
Terminal=true
Icon=share/images/$pkg.png
Type=Application
DESK
chmod 644 "$stage/usr/share/APPLaunch/applications/$pkg.desktop"
cat > "$stage/usr/share/doc/$pkg/copyright" <<COPY
dst-cardputer: unofficial Cardputer Zero terminal client for DeepSeek Harness.
Fork of https://github.com/MarsTechHAN/deepseek-harness-tui-cardputer
Source: https://github.com/v0id-byte/dst-cardputer
Copyright: MarsTechHAN and contributors; v0id-byte
License: GPL-3.0-only (full text: /usr/share/common-licenses/GPL-3)
COPY
chmod 644 "$stage/usr/share/doc/$pkg/copyright"
size=$(du -sk "$stage/usr" | cut -f1)
cat > "$stage/DEBIAN/control" <<CTRL
Package: $pkg
Version: $ver
Architecture: arm64
Maintainer: v0id-byte <v0idqin@gmail.com>
Installed-Size: $size
Depends: dtach, alsa-utils
Section: utils
Priority: optional
Homepage: https://github.com/v0id-byte/dst-cardputer
Description: DeepSeek TUI - DeepSeek Harness (DSH) terminal for Cardputer Zero
 Unofficial terminal coding agent sized for the 53x12 Cardputer Zero panel:
 tools, sub-agents, plan mode, voice input and device hardware tools. Runs
 in the background from the launcher (dtach) and beeps when it needs you.
CTRL
mkdir -p "$out"
deb="$out/${pkg}_${ver}_arm64.deb"
dpkg-deb --root-owner-group -Zxz --build "$stage" "$deb" >/dev/null
echo "$deb"
