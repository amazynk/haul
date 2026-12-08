#!/usr/bin/env bash
# Gathers one platform's release files into <out> with versioned names. Velopack's feed files
# (releases.<channel>.json, .nupkg) keep their names: the feed refers to them.
#   packaging/release-collect.sh <version> <rid> <dist> <out>
set -euo pipefail
version=${1:?} rid=${2:?} dist=${3:?} out=${4:?}
mkdir -p "$out"
vp="$dist/velopack"
shopt -s nullglob
for f in "$vp"/*-Setup.exe; do cp "$f" "$out/Haul-$version-$rid-Setup.exe"; done
for f in "$vp"/*-Setup.pkg; do cp "$f" "$out/Haul-$version-$rid.pkg"; done
for f in "$vp"/*-Portable.zip; do cp "$f" "$out/Haul-$version-$rid.zip"; done
python3 "$(dirname "$0")/update-feed.py" "$version" "$vp" "$out" "$rid"
for f in "$vp"/assets."$rid".json "$vp"/RELEASES-"$rid"; do
  if [[ -f $f ]]; then cp "$f" "$out/"; fi
done
for f in "$dist"/*.AppImage "$dist"/*.tar.gz "$dist"/*.deb; do cp "$f" "$out/"; done
ls -l "$out"
