#!/usr/bin/env bash
# Builds a Haul AppImage into dist/ from a release build.
#   packaging/appimage.sh            # build, then pack
#   NO_BUILD=1 packaging/appimage.sh # pack target/release as it is
# With VPK set (a command, e.g. "vpk"), velopack packs the AppImage, which then updates itself,
# and writes the release feed into dist/velopack. Otherwise appimagetool (on PATH) packs our own
# AppDir, which doesn't self-update.
# Optional: VPK_CHANNEL (default linux-<arch>), VERSION (default the crate version).
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
arch=$(uname -m)
case "$arch" in
  x86_64) rid=linux-x64 ;;
  aarch64) rid=linux-arm64 ;;
  *) rid="linux-$arch" ;;
esac
version=${VERSION:-$(cargo metadata --no-deps --format-version 1 | python3 -I -c 'import json,sys; print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"] == "haul-app"))')}

if [[ -z ${NO_BUILD:-} ]]; then
  cargo build --release -p haul-app -p haul-native-host --locked
fi
app=target/appimage/Haul.AppDir
rm -rf "$app"
install -Dm755 target/release/haul "$app/usr/bin/haul"
install -Dm755 target/release/haul-native-host "$app/usr/bin/haul-native-host"
install -Dm644 packaging/linux/com.amazynk.Haul.desktop "$app/usr/share/applications/com.amazynk.Haul.desktop"
install -Dm644 packaging/linux/com.amazynk.Haul.metainfo.xml "$app/usr/share/metainfo/com.amazynk.Haul.appdata.xml"
install -Dm644 packaging/linux/com.amazynk.Haul.svg "$app/usr/share/icons/hicolor/scalable/apps/com.amazynk.Haul.svg"
ln -s usr/share/applications/com.amazynk.Haul.desktop "$app/com.amazynk.Haul.desktop"
ln -s usr/share/icons/hicolor/scalable/apps/com.amazynk.Haul.svg "$app/com.amazynk.Haul.svg"
ln -s com.amazynk.Haul.svg "$app/.DirIcon"
cat > "$app/AppRun" <<'RUN'
#!/bin/sh
here=$(dirname "$(readlink -f "$0")")
exec "$here/usr/bin/haul" "$@"
RUN
chmod +x "$app/AppRun"

mkdir -p dist
out="dist/Haul-$version-$arch.AppImage"
if [[ -n ${VPK:-} ]]; then
  # Given a directory named *.AppDir, velopack packs it as it is (adding its updater beside the
  # main exe) instead of building one with a generic .desktop entry, so ours, with its MimeType
  # and actions, is the one the AppImage carries and registers on first run.
  $VPK pack --packId Haul --packVersion "$version" --packDir "$app" --mainExe haul \
    --packTitle Haul --packAuthors "Amazynk" --runtime "$rid" \
    --channel "${VPK_CHANNEL:-$rid}" --icon packaging/linux/com.amazynk.Haul.svg \
    --outputDir dist/velopack
  cp "dist/velopack/Haul-${VPK_CHANNEL:-$rid}.AppImage" "$out"
else
  ARCH=$arch appimagetool --no-appstream "$app" "$out"
fi
echo "$out"
