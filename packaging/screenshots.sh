#!/usr/bin/env bash
# Regenerates the screenshots that ship with the repository from the demo, which draws them
# offscreen with made-up downloads (no window, Dock icon or notification):
#   packaging/linux/screenshots/{library,course}.png   1600 x 1000, for AppStream
#   .github/assets/screenshots/*.webp                  1600 x 1000, for the README
#   .github/assets/icon.png                            256 x 256, from the Linux SVG
# Run it after the desktop interface changes. Needs ImageMagick, cwebp and rsvg-convert, and
# a display scale of 2 so the pictures are scaled down, never up.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

(cd "$root" && cargo build --locked --quiet -p haul-ui --example demo)
demo="$root/target/debug/examples/demo"
appstream="$root/packaging/linux/screenshots"
readme="$root/.github/assets/screenshots"
mkdir -p "$appstream" "$readme"

# shot NAME THEME [SWITCH=VALUE...]: one 1600 x 1000 PNG in $work.
shot() {
  local name=$1 theme=$2; shift 2
  mkdir -p "$work/$name"
  env HOME=/home/demo HAUL_HOME="$work/$name/home" HAUL_DEMO_THEME="$theme" \
    HAUL_DEMO_SIZE=1600x1000 HAUL_DEMO_SNAPSHOT="$work/$name/raw" "$@" "$demo" \
    >/dev/null 2>"$work/$name/log" || { echo "failed: $name" >&2; cat "$work/$name/log" >&2; return 1; }
  local raws=("$work/$name"/raw-main-*.rgba) raw dims
  raw=${raws[0]}
  dims=${raw##*-main-}
  dims=${dims%.rgba}
  if [ "${dims%x*}" -lt 1600 ]; then
    echo "failed: $name is only $dims" >&2
    return 1
  fi
  magick -size "$dims" -depth 8 "rgba:$raw" -resize 1600x1000 -strip "$work/$name.png"
}

jobs=()
shot library light HAUL_DEMO_VIEW=library HAUL_DEMO_FIRST=inter & jobs+=($!)
shot link light HAUL_DEMO_VIEW=library HAUL_DEMO_FIRST=inter \
  HAUL_DEMO_TYPE=https://mirror.example.net/maps/terrain-map.zip & jobs+=($!)
shot saving light HAUL_DEMO_VIEW=saving HAUL_DEMO_FIRST=ubuntu HAUL_DEMO_SNAPSHOT_AFTER=6 & jobs+=($!)
shot course dark HAUL_DEMO_VIEW=group:7 & jobs+=($!)
failed=0
for job in "${jobs[@]}"; do
  wait "$job" || failed=1
done
[ "$failed" -eq 0 ] || exit 1

for name in library course; do
  cp "$work/$name.png" "$appstream/$name.png"
  echo "$appstream/$name.png"
done
for name in library link saving course; do
  cwebp -quiet -q 86 "$work/$name.png" -o "$readme/$name.webp"
  echo "$readme/$name.webp"
done
rsvg-convert --width 256 --keep-aspect-ratio "$root/packaging/linux/com.amazynk.Haul.svg" \
  --output "$root/.github/assets/icon.png"
echo "$root/.github/assets/icon.png"
