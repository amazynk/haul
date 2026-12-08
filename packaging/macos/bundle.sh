#!/usr/bin/env bash
# Assembles Haul.app from release binaries, for velopack to sign, notarise and pack.
#   packaging/macos/bundle.sh <bin-dir> <version> <out-dir>
# <bin-dir> holds haul and haul-native-host (e.g. target/aarch64-apple-darwin/release).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
bin=${1:?usage: bundle.sh <bin-dir> <version> <out-dir>}
version=${2:?usage: bundle.sh <bin-dir> <version> <out-dir>}
out=${3:?usage: bundle.sh <bin-dir> <version> <out-dir>}
app="$out/Haul.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
install -m755 "$bin/haul" "$bin/haul-native-host" "$app/Contents/MacOS/"
install -m644 "$here/Haul.icns" "$app/Contents/Resources/Haul.icns"
sed "s|{{VERSION}}|$version|g" "$here/Info.plist" > "$app/Contents/Info.plist"
printf 'APPL????' > "$app/Contents/PkgInfo"
if command -v plutil >/dev/null; then
  plutil -lint "$app/Contents/Info.plist"
fi
echo "$app"
