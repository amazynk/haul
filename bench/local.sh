#!/usr/bin/env bash
# Local benchmark: haul vs aria2c / curl against the testkit server.
# Usage: bench/local.sh <out-dir> <size-MiB> [per-conn-bytes/s] [max-conns]
set -euo pipefail

out=${1:?out dir}
size=${2:?size MiB}
rate=${3:-0}
maxc=${4:-}
root=$(cd "$(dirname "$0")/.." && pwd)
bin=$root/target/release

mkdir -p "$out"
"$root/target/release/examples/serve" "$size" "$rate" $maxc >"$out/server.log" &
server=$!
trap 'kill $server 2>/dev/null' EXIT
until [ -s "$out/server.log" ]; do sleep 0.05; done
url=$(head -1 "$out/server.log")

run() {
    local name=$1; shift
    rm -f "$out/$name.bin"*
    local t0 t1
    t0=$(date +%s.%N)
    /usr/bin/time -f "%U %S %M" -o "$out/$name.time" "$@" >/dev/null 2>&1 || echo "$name failed"
    t1=$(date +%s.%N)
    rm -f "$out/$name.bin"*
    read -r user sys rss <"$out/$name.time"
    printf '%-14s %7.2fs  %8.1f MB/s  cpu %5.2fs  rss %6d KB\n' "$name" "$(echo "$t1 - $t0" | bc)" \
        "$(echo "$size * 1.048576 / ($t1 - $t0)" | bc -l)" "$(echo "$user + $sys" | bc)" "$rss"
}

run haul "$bin/haul" get "$url" -o "$out/haul.bin"
run aria2c-x16 aria2c -q -x16 -s16 -k1M --file-allocation=falloc -d "$out" -o aria2c-x16.bin "$url"
run curl curl -s -o "$out/curl.bin" "$url"
