# Benchmarks

Build first (release, fat LTO, so allow 10–20 minutes):

```sh
cargo build --release -p haul-app
cargo build --release -p haul-testkit --example serve
```

| Script | What it measures |
|---|---|
| `compare.sh <out> [far\|quirks\|public\|all]` | Haul vs aria2c, axel, wget2 and curl: time, MB/s, CPU, peak RSS, SHA-256 of every file |
| `startup.sh [runs] [binary]` | Launch timeline of the app to its first frame: median/min wall and CPU ms per step |
| `local.sh <out> <MiB> [rate] [conns]` | Quick localhost run: haul vs aria2c vs curl |
| `wan.sh <out> <MiB> [name:rtt:loss:rate …]` | Emulated links (netem), haul over TCP and HTTP/3 vs aria2c and curl |
| `io.sh [MiB] [runs] [disk-dir]` | Engine CPU per GiB at loopback speed: discard, tmpfs, disk, HTTPS (stunnel), per thread |
| `cpu.sh [MiB] [runs] [rate]` | Engine CPU and user instructions per GiB on loopback shaped by netem (e.g. `1gbit`): plain HTTP, HTTP/2 and HTTP/1.1 over TLS, discard or tmpfs, with curl as a reference |
| `threadcpu.sh <cmd…>` | User/system CPU per thread name of one command (e.g. writer thread vs network workers) |
| `gate.py [--write-baseline]` | CI regression gate: fixed throttled scenarios and a CPU ratio vs curl, against `baseline.json`; fails on >25% worse |
| `render.py --markdown\|--html results.tsv` | Tables or a self-contained HTML page from `compare.sh` results |

Results and methodology: [RESULTS.md](RESULTS.md), [results.html](results.html). Disk-path and
io_uring evaluation: [IO.md](IO.md).

## gate.py

CI's `benchmark gate` job builds `haul` (headless) and the testkit server with release
optimisation but thin LTO, then runs `bench/gate.py`. Each scenario runs five times and the
median is compared with `bench/baseline.json`; any metric more than its tolerance (default 25%)
worse fails the job. All metrics are lower-is-better:

- `ramp_128MiB_4MBps_per_conn`, `capped_64MiB_4MBps_4_conns`: wall seconds against a server that
  throttles each connection (and refuses more than 4 in the second). The server sets the pace, so
  these measure the connection controller and 503 handling, not the machine.
- `cpu_ratio_vs_curl_1GiB`: Haul's CPU seconds for an unthrottled 1 GiB download divided by curl's
  for the same download, which cancels most of the difference between machines.

```sh
cargo build --profile bench-gate -p haul-app --no-default-features -p haul-testkit --bin haul --example serve \
  --config 'profile.bench-gate.inherits="release"' --config 'profile.bench-gate.lto="thin"' \
  --config 'profile.bench-gate.codegen-units=16'
bench/gate.py                    # compare with the baseline
bench/gate.py --write-baseline   # after an intended change; keeps per-metric tolerances
```

A metric's `tolerance` in `baseline.json` overrides the default for that metric.

## compare.sh

```sh
bench/compare.sh /dev/shm/haul-compare            # far + quirks, 3 runs each, ~70 min (curl/wget2 are slow)
bench/compare.sh /dev/shm/haul-compare public     # real servers, one run per tool, ~1.4 GB per tool
bench/render.py --html /dev/shm/haul-compare/results.tsv --machine "…" > bench/results.html
```

- Point `<out>` at tmpfs: the disk would otherwise be part of the measurement, and nothing large
  is left behind (each file is hashed and deleted after its run).
- `far` and `quirks` run in a private network namespace (`unshare -rn`, no root) with `tc netem`
  on its loopback. Scenarios are listed at the top of the script; each run gets a fresh server
  (so 429 counters start over) and a fresh `HAUL_HOME` (no learned host profile).
- Tools: whichever of `TOOLS="haul aria2c axel wget2 curl"` are installed. wget2 without root on
  Debian/Ubuntu: `apt-get download wget2 libwget3`, `dpkg-deb -x` both into a directory, and point
  `WGET2` at a wrapper that sets `LD_LIBRARY_PATH` to its `usr/lib/x86_64-linux-gnu`.
- Each tool runs with its own parallel settings: `aria2c -x16 -s16 -k1M`, `axel -n 16`,
  `wget2 --max-threads=16 --chunk-size=1M`, `curl` (one connection) and `haul get` (adaptive,
  up to 16). Retries are each tool's defaults.

## startup.sh

```sh
bench/startup.sh 5                       # target/release/haul
bench/startup.sh 5 target/macos/Haul.app/Contents/MacOS/haul  # packaged macOS build
```

Use a graphical desktop and the GPU renderer for this measurement. Each run uses a fresh
`HAUL_HOME`, waits for the main window's first frame and terminates the app. On macOS the
script reports wall time. On Linux it also reports UI-thread CPU time from
`/proc/thread-self/schedstat` and whole-process CPU at first frame. To check the under-150 ms
target, run `cargo test --release --locked -p haul-app --test startup -- --ignored --nocapture`
on a quiet desktop. [Latest packaged measurement](../PLAN.md#release-readiness)

## Profiling the engine

`perf_event_paranoid=2` allows user-space sampling of processes you start, but no kernel
samples and, on this machine's kernel, no call graphs (`-g` is refused); a flat profile by symbol
still shows where user time goes. `strace -f -c <cmd>` counts syscalls (attaching to a running
process is blocked, launching one is fine):

```sh
cargo build --profile profiling -p haul-app --no-default-features   # release + symbols
perf record -F 4000 -e cpu-clock:u -o perf.data target/profiling/haul get <url> --discard
perf report -i perf.data --no-children --sort dso,sym
```
