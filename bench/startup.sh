#!/usr/bin/env bash
# Launch timeline: starts the app N times in a fresh HAUL_HOME, waits for the main window's first
# frame, then quits it. Prints median and min of wall ms and main-thread CPU ms per startup step,
# plus the whole process's CPU at first frame (Linux).
# Usage: bench/startup.sh [runs] [haul-binary]
set -euo pipefail

runs=${1:-5}
root=$(cd "$(dirname "$0")/.." && pwd)
bin=${2:-$root/target/release/haul}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

for i in $(seq "$runs"); do
    state_dir=$tmp/home$i
    mkdir -p "$state_dir"
    HAUL_HOME=$state_dir HAUL_LOG=haul_ui::timing=info NO_COLOR=1 RUST_LOG_STYLE=never \
        "$bin" --gui >"$tmp/run$i.log" 2>&1 &
    pid=$!
    for _ in $(seq 300); do
        grep -q 'step="first frame"' "$tmp/run$i.log" && break
        kill -0 "$pid" 2>/dev/null || break
        sleep 0.02
    done
    # utime + stime of every thread, in ms, read right after the first frame.
    if [ -r "/proc/$pid/stat" ]; then
        awk -v t="$(getconf CLK_TCK)" '{ printf "process cpu %d\n", ($14 + $15) * 1000 / t }' "/proc/$pid/stat" \
            >>"$tmp/run$i.log"
    fi
    kill -TERM "$pid" 2>/dev/null || true
    for _ in $(seq 100); do kill -0 "$pid" 2>/dev/null || break; sleep 0.05; done
    kill -KILL "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
    if ! grep -q 'step="first frame"' "$tmp/run$i.log"; then
        echo "No first frame reported on run $i ($bin)." >&2
        tail -n 10 "$tmp/run$i.log" >&2
        exit 1
    fi
    sleep 0.3
done

# One line per (step, run): name, wall ms, cpu ms. ANSI codes stripped in case the logger adds them.
for f in "$tmp"/run*.log; do
    sed $'s/\033\\[[0-9;]*m//g' "$f" | awk '
        /step="/ { match($0, /step="[^"]*"/); s = substr($0, RSTART + 6, RLENGTH - 7)
                   match($0, /ms="[0-9]+"/); w = substr($0, RSTART + 4, RLENGTH - 5)
                   c = ""; if (match($0, /cpu="[0-9]+"/)) c = substr($0, RSTART + 5, RLENGTH - 6)
                   print s "\t" w "\t" c }
        /^process cpu/ { print "process CPU at first frame\t\t" $3 }'
done >"$tmp/all.tsv"

echo "runs: $runs  binary: $bin"
uptime
printf '%-28s %10s %10s %10s %10s\n' step "wall med" "wall min" "cpu med" "cpu min"
awk -F'\t' '!seen[$1]++ { print $1 }' "$tmp/all.tsv" | while IFS= read -r step; do
    stats() { # column -> "median min"
        awk -F'\t' -v s="$step" -v c="$1" '$1 == s && $c != "" { print $c }' "$tmp/all.tsv" | sort -n |
            awk '{ v[NR] = $1 } END { if (NR == 0) { print "- -"; exit }
                  m = (NR % 2) ? v[(NR + 1) / 2] : (v[NR / 2] + v[NR / 2 + 1]) / 2; print m, v[1] }'
    }
    read -r wm wn <<<"$(stats 2)"
    read -r cm cn <<<"$(stats 3)"
    printf '%-28s %10s %10s %10s %10s\n' "$step" "$wm" "$wn" "$cm" "$cn"
done
