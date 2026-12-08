#!/usr/bin/env bash
# Engine CPU per GiB, user and system separately, for plain HTTP and HTTPS, to discard and to
# tmpfs. Runs in a private network namespace (`unshare -rn`, no root) with the testkit server on
# loopback, optionally shaped by netem to a fixed rate so reads and wake-ups happen at the sizes a
# real link gives. See bench/RESULTS.md ("Engine CPU per GiB").
#
# Usage: bench/cpu.sh [MiB] [runs] [rate]
#   rate  netem rate for loopback, e.g. 1gbit; "0" (default) leaves loopback unshaped
# Modes (MODES="…", default: discard tmpfs h2-discard h2-tmpfs https-discard https-tmpfs):
#   discard, tmpfs            plain HTTP/1.1
#   h2-discard, h2-tmpfs      HTTPS, HTTP/2, rustls on both sides (`serve --tls`)
#   h1tls-discard             HTTPS, HTTP/1.1, rustls on both sides (`--no-http2`)
#   https-discard, https-tmpfs  HTTPS, HTTP/1.1, through stunnel (OpenSSL, single-threaded: it
#                             tops out around 60 MB/s here)
#   curl, curl-tmpfs, curl-h2, curl-https  one curl connection: what the kernel and TLS cost on
#                             this setup, for reference
# Env: HAUL=… (default target/release/haul; any binary taking `get` works, e.g. the profiling
#      harness), SERVE=…, TMPFS=/dev/shm,
#      WRAP="…" (prefix for the client, e.g. a pid recorder for attaching perf from outside),
#      NETNS=0 (stay in this namespace, unshaped: `perf record` can't sample inside one)
# Output: one row per run, then the median (min–max) per mode. CPU is user + system time of the
# client process (`/usr/bin/time`); Ginstr is user-space instructions retired (`perf stat`), which,
# unlike CPU time, doesn't change with the load on a shared machine.
set -euo pipefail

size=${1:-1024}
runs=${2:-5}
rate=${3:-0}
root=$(cd "$(dirname "$0")/.." && pwd)
haul=${HAUL:-$root/target/release/haul}
serve=${SERVE:-$root/target/release/examples/serve}
tmpfs=${TMPFS:-/dev/shm}
modes=${MODES:-discard tmpfs h2-discard h2-tmpfs https-discard https-tmpfs}

if [ "${INNER:-}" != 1 ] && [ "${NETNS:-1}" != 0 ]; then
    exec env INNER=1 HAUL="$haul" SERVE="$serve" TMPFS="$tmpfs" MODES="$modes" WRAP="${WRAP:-}" \
        unshare -rn "$0" "$size" "$runs" "$rate"
fi

if [ "${NETNS:-1}" != 0 ]; then
    ip link set lo up
    [ "$rate" != 0 ] && tc qdisc replace dev lo root netem rate "$rate" delay 1ms limit 100000
fi
work=$(mktemp -d -p "$tmpfs")
pids=()
trap 'kill "${pids[@]}" 2>/dev/null; rm -rf "$work"' EXIT
export HAUL_HOME=$work/home

started() { until [ -s "$1" ]; do sleep 0.05; done; head -1 "$1"; }
"$serve" "$size" >"$work/serve.log" &
pids+=($!)
url=$(started "$work/serve.log")
port=${url##*:}; port=${port%%/*}
"$serve" --tls "$work/rustls-ca.der" "$size" >"$work/serve-tls.log" &
pids+=($!)
h2=$(started "$work/serve-tls.log")

(
    cd "$work"
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout ca.key -out ca.pem \
        -days 2 -subj /CN=bench-ca -addext basicConstraints=critical,CA:TRUE -addext keyUsage=critical,keyCertSign
    openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout key.pem -out leaf.csr -subj /CN=localhost
    printf 'subjectAltName=IP:127.0.0.1\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n' >ext
    openssl x509 -req -in leaf.csr -CA ca.pem -CAkey ca.key -CAcreateserial -out cert.pem -days 2 -extfile ext
) >/dev/null 2>&1
tport=$((20000 + RANDOM % 20000))
printf 'foreground = yes\npid =\n[https]\naccept = 127.0.0.1:%s\nconnect = 127.0.0.1:%s\ncert = %s\nkey = %s\n' \
    "$tport" "$port" "$work/cert.pem" "$work/key.pem" >"$work/stunnel.conf"
stunnel "$work/stunnel.conf" >"$work/stunnel.log" 2>&1 &
pids+=($!)
sleep 0.5
https=https://127.0.0.1:$tport/file.bin

count=()
perf stat -x, -e instructions:u -o /dev/null true 2>/dev/null && count=(perf stat -x, -e instructions:u -o "$work/ps")

gib=$(echo "$size / 1024" | bc -l)
echo "# $size MiB, $runs runs, loopback rate ${rate}, load $(cut -d' ' -f1-3 /proc/loadavg), $(nproc) CPUs"
echo "# $haul"
printf '%-16s %3s %7s %7s %8s %8s %8s %10s %8s %8s\n' mode run wall MB/s "usr/GiB" "sys/GiB" "cpu/GiB" \
    "Ginstr/GiB" minflt ctxsw
for mode in $modes; do
    for run in $(seq "$runs"); do
        rm -rf "$HAUL_HOME" "$work"/out.bin* "$work/ps"
        case $mode in
            discard) cmd=("$haul" get "$url" --discard) ;;
            tmpfs) cmd=("$haul" get "$url" -o "$work/out.bin") ;;
            h2-discard) cmd=("$haul" get "$h2" --ca-cert "$work/rustls-ca.der" --discard) ;;
            h2-tmpfs) cmd=("$haul" get "$h2" --ca-cert "$work/rustls-ca.der" -o "$work/out.bin") ;;
            h1tls-discard) cmd=("$haul" get "$h2" --ca-cert "$work/rustls-ca.der" --no-http2 --discard) ;;
            https-discard) cmd=("$haul" get "$https" --ca-cert "$work/ca.pem" --discard) ;;
            https-tmpfs) cmd=("$haul" get "$https" --ca-cert "$work/ca.pem" -o "$work/out.bin") ;;
            curl) cmd=(curl -sf -o /dev/null "$url") ;;
            curl-tmpfs) cmd=(curl -sf -o "$work/out.bin" "$url") ;;
            # OpenSSL won't take the testkit's self-signed leaf as a trust anchor; verifying is a
            # one-off handshake cost anyway.
            curl-h2) cmd=(curl -sfk --http2 -o /dev/null "$h2") ;;
            curl-https) cmd=(curl -sf --cacert "$work/ca.pem" -o /dev/null "$https") ;;
            *) echo "unknown mode $mode" >&2; exit 2 ;;
        esac
        # shellcheck disable=SC2086
        if ! /usr/bin/time -f '%e %U %S %R %c %w' -o "$work/t" ${WRAP:-} "${count[@]}" "${cmd[@]}" \
            >/dev/null 2>"$work/err"; then
            echo "$mode run $run failed: $(tail -2 "$work/err")" >&2
            continue
        fi
        read -r wall user sys minflt inv vol <"$work/t"
        instr=$(awk -F, '/instructions/ { print $1 }' "$work/ps" 2>/dev/null || true)
        awk -v m="$mode" -v r="$run" -v w="$wall" -v u="$user" -v s="$sys" -v f="$minflt" -v c=$((inv + vol)) \
            -v i="${instr:-0}" -v g="$gib" -v mib="$size" 'BEGIN {
                printf "%-16s %3d %6.2fs %7.0f %8.3f %8.3f %8.3f %10.2f %8d %8d\n",
                m, r, w, mib * 1.048576 / w, u / g, s / g, (u + s) / g, i / 1e9 / g, f, c }'
    done | tee -a "$work/rows"
done
echo "# median (min-max) per GiB: user s, system s, CPU s, user Ginstr"
for mode in $modes; do
    printf '%-16s' "$mode"
    for col in 5 6 7 8; do
        awk -v m="$mode" -v c="$col" '$1 == m { print $c }' "$work/rows" | sort -n | awk '{ v[NR] = $1 }
            END { if (NR) printf " %.3f (%.3f-%.3f)", (NR % 2 ? v[(NR + 1) / 2] : (v[NR / 2] + v[NR / 2 + 1]) / 2), v[1], v[NR] }'
    done
    echo
done
rm -rf "$work"/out.bin*
