#!/usr/bin/env bash
# Records and encodes the demo video: the real app (engine host, main window, tray) downloading
# from shaped servers on localhost, filmed from Haul's own windows only (never the screen).
# Usage: packaging/demo.sh [out-dir]   (default dist/demo; needs ffmpeg with libx264 and libwebp,
# python3 with Pillow, a graphical session for the windows, and about 8 GB free in $TMPDIR)
# Writes haul-demo.mp4 (1920x1080, 30 fps, H.264), haul-demo-preview.webp and .gif.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
out=${1:-$root/dist/demo}
mkdir -p "$out"
work=$(mktemp -d "${TMPDIR:-/tmp}/haul-demo.XXXXXX")
trap 'rm -rf "$work"' EXIT

cargo build --release -p haul-app --example record --manifest-path "$root/Cargo.toml"
target=$(cargo metadata --format-version 1 --no-deps --manifest-path "$root/Cargo.toml" |
    python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')

# A throwaway home: no real downloads, settings, autostart entries or browser registrations.
mkdir -p "$work"/{home,config,data,cache,state}
printf 'XDG_DOWNLOAD_DIR="%s/home/Downloads"\n' "$work" >"$work/config/user-dirs.dirs"
HAUL_HOME=$work/home XDG_CONFIG_HOME=$work/config XDG_DATA_HOME=$work/data \
    XDG_CACHE_HOME=$work/cache XDG_STATE_HOME=$work/state \
    "$target/release/examples/record" "$work/frames"
# The downloads only fed the frames.
rm -rf "${work:?}/home"

compose=(python3 "$root/packaging/demo_compose.py" "$work/frames" "$root/crates/haul-ui-markup/ui/fonts")
read -r width height count < <("${compose[@]}" --info)
echo "composing $count frames"
"${compose[@]}" | ffmpeg -hide_banner -loglevel warning -y \
    -f rawvideo -pix_fmt rgb24 -s "${width}x${height}" -r 30 -i - \
    -c:v libx264 -preset slow -crf 18 -pix_fmt yuv420p -movflags +faststart "$out/haul-demo.mp4"
rm -rf "$work/frames"

# Previews: the lanes ramping up, then the throttled server recovering.
ffmpeg -hide_banner -loglevel warning -y -ss 2 -t 10 -i "$out/haul-demo.mp4" \
    -vf "fps=15,scale=960:-2:flags=lanczos" -c:v libwebp_anim -quality 70 -loop 0 \
    "$out/haul-demo-preview.webp"
ffmpeg -hide_banner -loglevel warning -y -ss 2 -t 8 -i "$out/haul-demo.mp4" \
    -vf "fps=10,scale=720:-2:flags=lanczos,split[a][b];[a]palettegen=max_colors=128[p];[b][p]paletteuse=dither=bayer" \
    -loop 0 "$out/haul-demo-preview.gif"
ls -la "$out"
