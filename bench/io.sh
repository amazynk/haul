#!/usr/bin/env bash
# Engine CPU at loopback speed (unthrottled testkit server, no netem): where does `haul get` spend
# CPU per GiB, per thread, for discard / tmpfs / a real disk / HTTPS (stunnel in front)?
# See bench/IO.md.
# Usage: bench/io.sh [MiB] [runs] [disk-dir]
#   disk-dir  a directory on a real disk (default: target/bench-io); skipped if free space is short
# Env: HAUL=… (default target/release/haul), SERVE=…, TMPFS=/dev/shm
set -euo pipefail

size=${1:-4096}
runs=${2:-3}
root=$(cd "$(dirname "$0")/.." && pwd)
disk=${3:-$root/target/bench-io}
haul=${HAUL:-$root/target/release/haul}
serve=${SERVE:-$root/target/release/examples/serve}
tmpfs=${TMPFS:-/dev/shm}
work=$(mktemp -d -p "$tmpfs")
pids=()
trap 'kill "${pids[@]}" 2>/dev/null; rm -rf "$work" "$disk/io.bin"*' EXIT
export HAUL_HOME=$work/home

"$serve" "$size" >"$work/serve.log" &
pids+=($!)
until [ -s "$work/serve.log" ]; do sleep 0.05; done
url=$(head -1 "$work/serve.log")
port=${url##*:}; port=${port%%/*}

https=
if command -v stunnel >/dev/null && command -v openssl >/dev/null; then
    (
        cd "$work"
        openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout ca.key -out ca.pem \
            -days 2 -subj /CN=bench-ca -addext basicConstraints=critical,CA:TRUE \
            -addext keyUsage=critical,keyCertSign
        openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout key.pem -out leaf.csr \
            -subj /CN=localhost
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
fi

modes=(discard tmpfs)
mkdir -p "$disk"
free=$(( $(stat -f -c '%a * %S' "$disk") / 1048576 ))
if [ "$free" -gt $((size + 6144)) ]; then modes+=(disk); else echo "# disk skipped: ${free} MiB free" >&2; fi
[ -n "$https" ] && modes+=(https-discard)

echo "# $size MiB, $runs runs, load $(cut -d' ' -f1-3 /proc/loadavg), $(nproc) CPUs"
printf '%-14s %4s %7s %8s %8s %8s %8s %10s\n' mode run wall MB/s "net usr" "net sys" "wr sys" "CPU s/GiB"
for mode in "${modes[@]}"; do
    for run in $(seq "$runs"); do
        rm -rf "$HAUL_HOME" "$tmpfs/io.bin"* "$disk/io.bin"*
        case $mode in
            discard) args=("$url" --discard) ;;
            tmpfs) args=("$url" -o "$tmpfs/io.bin") ;;
            disk) args=("$url" -o "$disk/io.bin") ;;
            https-discard) args=("$https" --ca-cert "$work/ca.pem" --discard) ;;
        esac
        "$root/bench/threadcpu.sh" "$haul" get "${args[@]}" >"$work/t" 2>&1 || true
        awk -v m="$mode" -v r="$run" -v mib="$size" '
            /^tokio-rt-worker/ { nu = $3 + 0; ns = $5 + 0 }
            /^haul-writer/ { ws = $5 + 0 }
            /^TOTAL/ { tu = $3 + 0; ts = $5 + 0 }
            /^wall/ { w = $2 + 0 }
            END { printf "%-14s %4d %6.2fs %8.0f %7.2fs %7.2fs %7.2fs %10.2f\n", m, r, w, mib * 1.048576 / w,
                  nu, ns, ws, (tu + ts) / (mib / 1024) }' "$work/t"
    done
done
rm -rf "$tmpfs/io.bin"* "$disk/io.bin"*
