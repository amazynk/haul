#!/usr/bin/env bash
# WAN benchmark: haul (TCP and HTTP/3) vs aria2c / curl over emulated links (Linux, netem).
# Runs in a private network namespace (`unshare -rn`), so no root and no host changes.
# Usage: bench/wan.sh <out-dir> <size-MiB> [name:rtt-ms:loss-%:rate-mbit ...]
set -euo pipefail

if [ -z "${HAUL_NETNS:-}" ]; then
    exec env HAUL_NETNS=1 unshare -rn "$0" "$@"
fi

out=$(realpath -m "${1:?out dir}")
size=${2:?size MiB}
shift 2
scenarios=("$@")
[ ${#scenarios[@]} -gt 0 ] || scenarios=(
    "metro:10:0:500"
    "continental:40:0.1:200"
    "intercontinental:150:0.5:200"
    "lossy-wifi:20:2:100"
)
root=$(cd "$(dirname "$0")/.." && pwd)
bin=$root/target/release
limit=${HAUL_BENCH_TIMEOUT:-180}

ip link set lo up mtu 1500
mkdir -p "$out"
rm -f "$out/tcp.log" "$out/h3.log"
"$bin/examples/serve" "$size" >"$out/tcp.log" &
tcp=$!
"$bin/examples/serve" --h3 "$out/ca.der" "$size" >"$out/h3.log" &
h3=$!
trap 'kill $tcp $h3 2>/dev/null' EXIT
until [ -s "$out/tcp.log" ] && [ -s "$out/h3.log" ]; do sleep 0.05; done
tcp_url=$(head -1 "$out/tcp.log")
h3_url=$(head -1 "$out/h3.log")
export HAUL_HOME=$out/state

# Prints seconds, or a marker if it failed or ran out of time.
run() {
    local name=$1; shift
    rm -f "$out/$name.bin"*
    local t0 t1 status=0
    t0=$(date +%s.%N)
    timeout "$limit" "$@" >/dev/null 2>&1 || status=$?
    t1=$(date +%s.%N)
    rm -f "$out/$name.bin"*
    case $status in
        0) printf '%.1f' "$(echo "$t1 - $t0" | bc)" ;;
        124) printf '>%s' "$limit" ;;
        *) printf 'failed' ;;
    esac
}

echo "| link | RTT | loss | rate | haul (TCP) | haul (HTTP/3) | aria2c -x16 | curl |"
echo "|---|---|---|---|---|---|---|---|"
for s in "${scenarios[@]}"; do
    IFS=: read -r name rtt loss rate <<<"$s"
    # netem on lo delays each direction, so half the RTT each way; the queue holds ~100 ms.
    queue=$(( rate * 1000000 / 8 / 10 / 1500 + 100 ))
    tc qdisc replace dev lo root netem delay "$(echo "$rtt / 2" | bc -l)ms" loss "$loss%" \
        rate "${rate}mbit" limit "$queue"
    rm -rf "$HAUL_HOME"
    a=$(run haul "$bin/haul" get --http3 off "$tcp_url" -o "$out/haul.bin")
    rm -rf "$HAUL_HOME"
    b=$(run haul-h3 "$bin/haul" get --http3 only --ca-cert "$out/ca.der" "$h3_url" -o "$out/haul-h3.bin")
    c=$(run aria2c aria2c -q -x16 -s16 -k1M --file-allocation=falloc -d "$out" -o aria2c.bin "$tcp_url")
    d=$(run curl curl -s -o "$out/curl.bin" "$tcp_url")
    echo "| $name | ${rtt} ms | $loss% | $rate Mbit/s | $a s | $b s | $c s | $d s |"
done
tc qdisc del dev lo root 2>/dev/null || true
