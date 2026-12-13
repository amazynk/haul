#!/usr/bin/env bash
# Writes packaging/linux/cargo-sources.json (the offline crate sources the Flatpak build needs)
# from Cargo.lock. Rerun whenever Cargo.lock changes. Fetches flatpak-cargo-generator and its
# Python dependencies into target/flatpak-tools.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
tools="$root/target/flatpak-tools"
mkdir -p "$tools"
if [[ ! -x "$tools/venv/bin/python" ]]; then
  python3 -m venv "$tools/venv"
  # Isolated like the run below, so a PYTHONPATH that already has these (the Flatpak build
  # container's does) doesn't keep them out of the venv.
  "$tools/venv/bin/python" -I -m pip install --quiet aiohttp tomlkit
fi
gen="$tools/flatpak-cargo-generator.py"
if [[ ! -f "$gen" ]]; then
  curl -fsSL -o "$gen" \
    https://raw.githubusercontent.com/flatpak/flatpak-builder-tools/master/cargo/flatpak-cargo-generator.py
fi
"$tools/venv/bin/python" -I "$gen" "$root/Cargo.lock" -o "$root/packaging/linux/cargo-sources.json"
echo "wrote packaging/linux/cargo-sources.json"
