#!/usr/bin/env bash
# Fills the package-manager templates (Homebrew, AUR, winget, Flathub) for a release and writes
# them to dist/packaging/.
#   packaging/fill-release.sh <tag> <SHA256SUMS> [commit]
# <SHA256SUMS> is the file attached to the GitHub release (`sha256sum` format). REPO_URL and
# HOMEPAGE can be overridden in the environment.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
tag=${1:?usage: fill-release.sh <tag> <SHA256SUMS> [commit]}
sums=${2:?usage: fill-release.sh <tag> <SHA256SUMS> [commit]}
commit=${3:-$(git -C "$root" rev-parse --verify "$tag^{commit}")}
version=${tag#v}
repo=${REPO_URL:-https://github.com/amazynk/haul}
homepage=${HOMEPAGE:-https://amazynk.com}
release_url="$repo/releases/download/$tag"
out="$root/dist/packaging"
if [[ ! $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[[:alnum:].-]+)?$ || ! $commit =~ ^[0-9a-f]{40}$ ]]; then
  echo "expected a version tag and a full commit hash" >&2
  exit 1
fi
if [[ ! $repo =~ ^https://[[:alnum:]./-]+$ || ! $homepage =~ ^https://[[:alnum:]./-]+$ ]]; then
  echo "expected an HTTPS repository and homepage" >&2
  exit 1
fi
if [[ ! -s $root/packaging/linux/cargo-sources.json ]]; then
  echo "run packaging/flatpak-sources.sh to prepare the offline Flathub sources" >&2
  exit 1
fi

sum() {
  local hash
  hash=$(awk -v f="$1" '{ n = $2; sub(/^\*/, "", n) } n == f { print $1 }' "$sums")
  if [[ ! $hash =~ ^[[:xdigit:]]{64}$ ]]; then
    echo "expected exactly one SHA-256 for $1 in $sums" >&2
    return 1
  fi
  printf '%s' "$hash"
}

mac_arm=$(sum "Haul-$version-osx-arm64.zip")
mac_x64=$(sum "Haul-$version-osx-x64.zip")
win_arm=$(sum "Haul-$version-win-arm64-Setup.exe")
win_x64=$(sum "Haul-$version-win-x64-Setup.exe")
linux_arm=$(sum "haul-$version-linux-aarch64.tar.gz")
linux_x64=$(sum "haul-$version-linux-x86_64.tar.gz")

fill() {
  local src=$1 dst=$2
  mkdir -p "$(dirname "$dst")"
  sed -e "s|{{VERSION}}|$version|g" \
      -e "s|{{TAG}}|$tag|g" \
      -e "s|{{COMMIT}}|$commit|g" \
      -e "s|{{REPO_URL}}|$repo|g" \
      -e "s|{{HOMEPAGE}}|$homepage|g" \
      -e "s|{{RELEASE_URL}}|$release_url|g" \
      -e "s|{{RELEASE_PAGE}}|$repo/releases/tag/$tag|g" \
      -e "s|{{SHA256_OSX_ARM64_ZIP}}|$mac_arm|g" \
      -e "s|{{SHA256_OSX_X64_ZIP}}|$mac_x64|g" \
      -e "s|{{SHA256_WIN_X64_SETUP}}|$win_x64|g" \
      -e "s|{{SHA256_WIN_ARM64_SETUP}}|$win_arm|g" \
      -e "s|{{SHA256_LINUX_X86_64_TAR}}|$linux_x64|g" \
      -e "s|{{SHA256_LINUX_AARCH64_TAR}}|$linux_arm|g" \
      "$src" > "$dst"
  if grep -q '{{' "$dst"; then
    echo "error: unfilled placeholder in $dst" >&2
    exit 1
  fi
}

p="$root/packaging"
fill "$p/homebrew/haul.rb" "$out/homebrew/haul.rb"
fill "$p/aur/haul-bin/PKGBUILD" "$out/aur/haul-bin/PKGBUILD"
fill "$p/aur/haul-bin/.SRCINFO" "$out/aur/haul-bin/.SRCINFO"
for f in "$p"/winget/*.yaml; do
  fill "$f" "$out/winget/manifests/a/Amazynk/Haul/$version/$(basename "$f")"
done
fill "$p/linux/flathub/com.amazynk.Haul.yml" "$out/flathub/com.amazynk.Haul.yml"
cp "$p/linux/cargo-sources.json" "$out/flathub/cargo-sources.json"
echo "wrote $out"
