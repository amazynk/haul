#!/usr/bin/env bash
# Haul vs other downloaders: wall time, throughput, CPU, peak RSS, and a checksum of every file.
#
# Usage: bench/compare.sh <out-dir> [far|quirks|public|all]...      (default: far quirks)
#   out-dir   downloads land here; use tmpfs (e.g. /dev/shm/haul-compare) so the disk isn't measured
# Environment:
#   TOOLS="haul aria2c axel wget2 curl"   tools to run (missing ones are skipped); also
#                 haul-tcp (`--http3 off`, for servers that advertise HTTP/3)
#   RUNS=3        runs per tool and local scenario (public: always 1)
#   SIZE=256      MiB served locally
#   LIMIT=180     seconds before a run counts as timed out
#   HAUL=…        haul binary (default target/release/haul); WGET2=…, SERVE=… likewise
#   PUBLIC=regex  only the public files whose name matches
#
# far and quirks run in a private network namespace (`unshare -rn`, no root) with netem on its
# loopback; public uses the real network, one run per tool and file (~1.4 GB per tool).
# Results: <out-dir>/results.tsv (raw), plus a markdown table on stdout.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
out=$(realpath -m "${1:?out dir}")
shift
scenarios=("$@")
[ ${#scenarios[@]} -gt 0 ] || scenarios=(far quirks)
[ "${scenarios[0]}" = all ] && scenarios=(far quirks public)
export HAUL=${HAUL:-$root/target/release/haul}
export WGET2=${WGET2:-wget2}
export TOOLS=${TOOLS:-haul aria2c axel wget2 curl}
export RUNS=${RUNS:-3} SIZE=${SIZE:-256} LIMIT=${LIMIT:-180}
serve=${SERVE:-$root/target/release/examples/serve}
mkdir -p "$out"

# One local scenario: name, netem args for lo, then serve's arguments after the size.
local_scenarios() {
    case $1 in
        far) cat <<'EOF'
far-rtt80-2MiBps-per-conn|delay 40ms|2097152
EOF
        ;;
        quirks) cat <<'EOF'
slow-start-rtt200-loss0.2|delay 100ms loss 0.2% rate 400mbit limit 10000|0
conn-cap-4-503|delay 10ms|8388608 4 --retry-after 1
429-burst-6|delay 10ms|8388608 --reject-first 6 --retry-after 1
resets-every-32MiB|delay 10ms|8388608 --reset-after 33554432
EOF
        ;;
    esac
}

# Command line for a tool: tool url file [extra haul args]
tool_cmd() {
    local tool=$1 url=$2 file=$3
    case $tool in
        haul) echo "$HAUL get $url -o $file" ;;
        haul-tcp) echo "$HAUL get --http3 off $url -o $file" ;;
        aria2c) echo "aria2c -q -x16 -s16 -k1M --file-allocation=falloc --allow-overwrite=true --auto-file-renaming=false -d $(dirname "$file") -o $(basename "$file") $url" ;;
        axel) echo "axel -q -n 16 -o $file $url" ;;
        wget2) echo "$WGET2 -q --max-threads=16 --chunk-size=1M -O $file $url" ;;
        curl) echo "curl -sSf -o $file $url" ;;
    esac
}

have() {
    case $1 in
        haul | haul-tcp) [ -x "$HAUL" ] ;;
        wget2) command -v "$WGET2" >/dev/null ;;
        *) command -v "$1" >/dev/null ;;
    esac
}

# Runs one download; appends "scenario tool run seconds cpu-s rss-KB status bytes" to results.tsv.
measure() {
    local scenario=$1 tool=$2 run=$3 url=$4 want=$5
    local file=$out/dl.$tool.bin status=ok code=0 t0 t1 user=0 sys=0 rss=0 bytes=0
    rm -rf "$file"* "$out/home"
    LAST_SHA=
    t0=$(date +%s.%N)
    # `time` outside `timeout`, so it also counts a killed run's CPU.
    # shellcheck disable=SC2046
    HAUL_HOME=$out/home /usr/bin/time -f '%U %S %M' -o "$out/time" timeout "$LIMIT" \
        $(tool_cmd "$tool" "$url" "$file") >/dev/null 2>"$out/err.$tool" || code=$?
    t1=$(date +%s.%N)
    read -r user sys rss < <(tail -1 "$out/time")
    case $code in 0) ;; 124 | 137) status=timeout ;; *) status=failed ;; esac
    if [ -f "$file" ]; then
        bytes=$(stat -c %s "$file")
        if [ "$status" = ok ]; then
            LAST_SHA=$(sha256sum <"$file" | cut -d' ' -f1)
            [ -z "$want" ] || [ "$LAST_SHA" = "$want" ] || status=corrupt
        fi
    elif [ "$status" = ok ]; then
        status=nofile
    fi
    rm -rf "$file"* "$out/home"
    printf '%s\t%s\t%s\t%.2f\t%.2f\t%s\t%s\t%s\n' "$scenario" "$tool" "$run" "$(echo "$t1 - $t0" | bc)" \
        "$(echo "$user + $sys" | bc)" "$rss" "$status" "$bytes" >>"$out/results.tsv"
    tail -1 "$out/results.tsv" >&2
}

run_local() { # inside the namespace
    ip link set lo up
    rm -f "$out/ref.log"
    "$serve" "$SIZE" >"$out/ref.log" &
    local ref=$!
    until [ -s "$out/ref.log" ]; do sleep 0.05; done
    local want
    want=$(curl -s "$(head -1 "$out/ref.log")" | sha256sum | cut -d' ' -f1)
    kill $ref
    for group in "$@"; do
        while IFS='|' read -r name netem args; do
            [ -n "$name" ] || continue
            # shellcheck disable=SC2086
            tc qdisc replace dev lo root netem $netem
            for run in $(seq "$RUNS"); do
                for tool in $TOOLS; do
                    have "$tool" || continue
                    # A fresh server per run, so request counters (429s) start over.
                    rm -f "$out/serve.log"
                    # shellcheck disable=SC2086
                    "$serve" "$SIZE" $args >"$out/serve.log" &
                    local pid=$!
                    until [ -s "$out/serve.log" ]; do sleep 0.05; done
                    measure "$name" "$tool" "$run" "$(head -1 "$out/serve.log")" "$want"
                    kill $pid; wait $pid 2>/dev/null || true
                done
            done
            tc qdisc del dev lo root 2>/dev/null || true
        done < <(local_scenarios "$group")
    done
}

# Public files: name|url. Polite: one run per tool, about 1.4 GB per tool in total.
public_files() {
    cat <<'EOF'
cdn-kernel-tarball|https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.19.tar.xz
hetzner-nuremberg-1GiB|https://nbg1-speed.hetzner.com/1GB.bin
far-jaist-japan-kernel|https://ftp.jaist.ac.jp/pub/Linux/kernel.org/linux/kernel/v6.x/linux-6.19.tar.xz
EOF
}

run_public() {
    while IFS='|' read -r name url; do
        [[ $name =~ ${PUBLIC:-.} ]] || continue
        local want=""
        for tool in $TOOLS; do
            have "$tool" || continue
            measure "$name" "$tool" 1 "$url" "$want"
            # The first complete download is the reference for the others.
            [ -n "$want" ] || want=$LAST_SHA
        done
    done < <(public_files)
}

if [ "${1:-}" = --inner ]; then
    shift
    run_local "$@"
    exit
fi

[ -f "$out/results.tsv" ] || printf 'scenario\ttool\trun\tseconds\tcpu_s\trss_kb\tstatus\tbytes\n' >"$out/results.tsv"
locals=()
for s in "${scenarios[@]}"; do
    case $s in
        far | quirks) locals+=("$s") ;;
        public) ;;
        *) echo "unknown scenario $s" >&2; exit 2 ;;
    esac
done
if [ ${#locals[@]} -gt 0 ]; then
    [ -x "$serve" ] || { echo "build first: cargo build --release -p haul-testkit --example serve" >&2; exit 1; }
    out=$out unshare -rn "$0" "$out" --inner "${locals[@]}"
fi
for s in "${scenarios[@]}"; do
    [ "$s" = public ] && run_public
done
"$root/bench/render.py" --markdown "$out/results.tsv"
