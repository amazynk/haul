#!/usr/bin/env bash
# Content guard: fails when tracked files step outside what Haul does. GitHub takes down repos
# and files over DRM handling, code aimed at one site, and copyrighted works, so these stay out:
#
#   1. DRM handling. DRM may only be detected in order to refuse it, in the files allowed below.
#   2. Code aimed at one site's protections (signatures, n-challenge, PO tokens, SABR, per-site
#      yt-dlp extractor arguments). That logic belongs upstream in yt-dlp, never here.
#   3. Platform names in shipped code, UI, docs, packaging and demo data. They belong only in
#      crates/haul-media/data/bulk-policy.toml, the refusal messages built from it (translations)
#      and tests that check Haul refuses.
#   4. Hostnames in non-test code outside the allowlist below. Built-in resolvers exist only for
#      open hosts with nothing to bypass; a new host needs the maintainers' sign-off.
#   5. Real video IDs anywhere. Use placeholders (x, abc123) or openly licensed sources.
#
# Run from anywhere in the repo: .github/scripts/content-guard.sh
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

self=.github/scripts/content-guard.sh
status=0
report() {
    printf '\n%s\n' "$1"
    printf '%s\n' "$2" | sed 's/^/    /'
    if [ -n "${GITHUB_ACTIONS:-}" ]; then printf '::error::%s\n' "$1"; fi
    status=1
}

# Rust tests sit at the bottom of each file, after the first #[cfg(test)]. Matches at or after it
# are test code, which may name a site to check that Haul refuses it.
cutoffs=$(mktemp)
trap 'rm -f "$cutoffs"' EXIT
git grep -n -E '^[[:space:]]*#\[cfg\(test\)\]' -- '*.rs' | awk -F: '!seen[$1]++ { print $1 ":" $2 }' >"$cutoffs" || true
not_tests() { awk -F: 'NR == FNR { cut[$1] = $2; next } !($1 in cut) || $2 + 0 < cut[$1] + 0' "$cutoffs" -; }

# A local AGENTS.md states these rules, so it names what they forbid.
everything=(. ':!third_party' ':!Cargo.lock' ':!*package-lock.json' ":!$self" ':!AGENTS.md')

# 1. DRM: only detect-and-refuse code and its tests may name DRM systems.
drm=$(git grep -n -I -i -E 'widevine|playready|fairplay|pssh|(^|[^a-z])cdm([^a-z]|$)|licen[cs]e[ _-]?server' -- "${everything[@]}" \
    ':!crates/haul-media/src/hls.rs' ':!crates/haul-media/src/dash.rs' ':!crates/haul-media/tests/*' \
    ':!extension/src/media.ts' ':!extension/test/*' || true)
[ -z "$drm" ] || report "[1] DRM terms outside the detect-and-refuse code:" "$drm"

# 2. Site protections: never worked around here.
circumvent=$(git grep -n -I -i -E 'po[_-]?token|(^|[^a-z])sabr([^a-z]|$)|(^|[^a-z])nsig([^a-z]|$)|n[_-]challenge|signature[_-]?cipher|player[_-]?client|extractor[_-]?args' -- "${everything[@]}" || true)
[ -z "$circumvent" ] || report "[2] Code aimed at a site's protections:" "$circumvent"

# 3. Platform names outside the bulk policy, its translated refusals and refusal tests.
platforms='youtube|youtu\.be|tiktok|instagram|pixiv|reddit|patreon|twitter|(^|[^a-z0-9.])x\.com|twitch|vimeo|dailymotion|facebook|soundcloud|bandcamp|bilibili|niconico|nicovideo|nebula\.tv|rumble\.com|odysee|netflix|disney|hulu|spotify|crunchyroll|iplayer|onlyfans|fansly|fakku|skillshare|peacocktv|deviantart|artstation|tumblr'
names=$(git grep -n -I -i -E "$platforms" -- 'crates/*/src/*' 'crates/*/examples/*' 'crates/*/build.rs' 'crates/haul-ui-markup/ui/*' \
    'extension/src/*' 'extension/*.json' 'extension/README.md' 'packaging/*' 'README.md' ':!*package-lock.json' | not_tests || true)
[ -z "$names" ] || report "[3] Platform names in shipped code, UI, docs or demo data:" "$names"

# 4. Hostnames in non-test code: allowlisted hosts and their subdomains only.
allowed_hosts='example\.(com|org|net)|[a-z0-9-]+\.example|localhost|127\.0\.0\.1|host|wpad|zynk\.it|amazynk\.com|github\.com|apps\.apple\.com|apps\.microsoft\.com|speed\.cloudflare\.com|hetzner\.com|proof\.ovh\.net|archive\.org|commons\.wikimedia\.org|huggingface\.co|www\.apple\.com|schemas\.microsoft\.com|scripts\.sil\.org'
hosts=$(git grep -n -I -o -E 'https?://[A-Za-z0-9.-]+|"([a-z0-9-]+\.)+(com|org|net|io|tv|fm|gov|edu|de|jp|it|co|uk)"' -- \
    'crates/*/src/*' 'extension/src/*' 'crates/haul-ui-markup/ui/*' | not_tests |
    OK="^(([a-z0-9-]+\\.)*($allowed_hosts))\$" awk '{ h = $0; sub(/^[^:]+:[0-9]+:/, "", h); sub(/^https?:\/\//, "", h); gsub(/"/, "", h); if (tolower(h) !~ ENVIRON["OK"]) print }' || true)
[ -z "$hosts" ] || report "[4] Hostnames outside the allowlist in non-test code:" "$hosts"

# 5. Real video IDs: a known example, and 11-character IDs after a video host.
ids=$(git grep -n -I -E 'dQw4w9WgXc[Q]|(youtube\.com/(watch\?v=|shorts/|embed/)|youtu\.be/)[A-Za-z0-9_-]{11}([^A-Za-z0-9_-]|$)' -- "${everything[@]}" || true)
[ -z "$ids" ] || report "[5] Real video IDs:" "$ids"

if [ "$status" -eq 0 ]; then echo "content guard: ok"; else printf '\nThe numbered rules are at the top of %s.\n' "$self"; fi
exit "$status"
