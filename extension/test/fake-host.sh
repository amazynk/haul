#!/bin/sh
# Stand-in for haul-native-host used by the smoke test. POSIX sh only, because a snap-confined
# Chromium runs hosts inside its own base image (no host node/python). Speaks native messaging
# (u32 little-endian length + JSON) and appends each request to the log file given as $1.
log="$1"
reply() {
  n=${#1}
  printf "$(printf '\\%03o\\%03o\\%03o\\%03o' $((n & 255)) $((n >> 8 & 255)) $((n >> 16 & 255)) 0)"
  printf '%s' "$1"
}
while :; do
  len=$(dd bs=4 count=1 2>/dev/null | od -An -tu4 | tr -d ' ')
  [ -n "$len" ] || exit 0
  msg=$(dd bs=1 count="$len" 2>/dev/null)
  printf '%s\n' "$msg" >> "$log"
  case "$msg" in
    *'"type":"ping"'*) reply '{"ok":true,"version":"0.0.0-fake"}' ;;
    *'"type":"review"'*) reply '{"ok":true}' ;;
    *'"type":"add"'*) reply '{"ok":true}' ;;
    *) reply '{"ok":false,"error":"unknown message"}' ;;
  esac
done
