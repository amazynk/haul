#!/usr/bin/env bash
# Runs a command and reports user/system CPU per thread name (sampled from /proc every 0.2 s, so
# threads that live under 0.2 s are missed), plus wall time. Linux only.
# Usage: bench/threadcpu.sh <command> [args...]
set -euo pipefail

tick=$(getconf CLK_TCK)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
t0=$(date +%s.%N)
"$@" >/dev/null 2>"$tmp/stderr" &
pid=$!
while kill -0 "$pid" 2>/dev/null; do
    for t in /proc/"$pid"/task/*; do
        # comm can contain spaces; the fields after its closing paren are fixed.
        line=$(cat "$t/stat" 2>/dev/null) || continue
        name=${line#*(}; name=${name%)*}
        rest=${line##*) }
        read -r -a f <<<"$rest"
        echo "${t##*/} ${name// /_} ${f[11]} ${f[12]}"
    done >"$tmp/snap.new" 2>/dev/null
    [ -s "$tmp/snap.new" ] && cat "$tmp/snap.new" >>"$tmp/all"
    sleep 0.2
done
status=0
wait "$pid" || status=$?
t1=$(date +%s.%N)
[ "$status" = 0 ] || { echo "command failed ($status):" >&2; tail -5 "$tmp/stderr" >&2; }
# Last sample per thread id, then summed per name.
awk -v t="$tick" '{ u[$1] = $3; s[$1] = $4; n[$1] = $2 }
    END { for (i in u) { U[n[i]] += u[i]; S[n[i]] += s[i] }
          for (k in U) { printf "%-18s user %6.2fs  sys %6.2fs\n", k, U[k] / t, S[k] / t; tu += U[k]; ts += S[k] }
          printf "%-18s user %6.2fs  sys %6.2fs\n", "TOTAL", tu / t, ts / t }' "$tmp/all" | sort -k1,1
printf 'wall %.2fs\n' "$(echo "$t1 - $t0" | bc)"
exit "$status"
