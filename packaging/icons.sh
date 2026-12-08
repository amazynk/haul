#!/usr/bin/env bash
# Regenerates packaging/macos/Haul.icns, packaging/windows/haul.ico and the browser extension's
# icons (extension/static/icons) from the Linux SVG.
# The SVG is the Hoist mark.
# Needs inkscape or rsvg-convert, and Python with Pillow. The outputs are committed; rerun after
# changing the SVG.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
svg="$root/packaging/linux/com.amazynk.Haul.svg"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# macOS icons sit on Apple's grid: an 824 px body centred in 1024 px.
sed -e 's|viewBox="0 0 256 256">|viewBox="0 0 256 256"><g transform="translate(25.6 25.6) scale(0.8)">|' \
    -e 's|</svg>|</g></svg>|' "$svg" > "$work/mac.svg"
# render SVG WIDTH PNG
render() {
    if command -v inkscape >/dev/null 2>&1; then
        inkscape "$1" --export-type=png --export-width="$2" --export-filename="$3" 2>/dev/null
    else
        rsvg-convert --width "$2" --keep-aspect-ratio "$1" --output "$3"
    fi
}
render "$work/mac.svg" 1024 "$work/mac.png"
render "$svg" 256 "$work/win.png"
# The extension's toolbar and store sizes, each rendered at its own size.
mkdir -p "$root/extension/static/icons"
for size in 16 32 48 128; do
    render "$svg" "$size" "$root/extension/static/icons/icon-$size.png"
done

python3 -I - "$work" "$root/packaging" <<'PY'
import sys
from PIL import Image
work, out = sys.argv[1], sys.argv[2]
mac = Image.open(f"{work}/mac.png").convert("RGBA")
mac.save(f"{out}/macos/Haul.icns", sizes=[(16, 16), (32, 32), (64, 64), (128, 128), (256, 256), (512, 512), (1024, 1024)])
win = Image.open(f"{work}/win.png").convert("RGBA")
win.save(f"{out}/windows/haul.ico", sizes=[(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)])
PY
echo "wrote packaging/macos/Haul.icns, packaging/windows/haul.ico and extension/static/icons"
