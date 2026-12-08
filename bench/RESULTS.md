# Benchmark results

Measured 2026-11-11/12. Rerun with `bench/compare.sh`, `bench/startup.sh`, `bench/io.sh` and `bench/cpu.sh`
(see [README.md](README.md)); an HTML version of the download tables is in
[results.html](results.html), and the raw rows are in [results/](results/).

## Machine

| | |
|---|---|
| CPU | AMD Ryzen AI 7 PRO 350, 8 cores / 16 threads, up to 5.1 GHz |
| RAM | 53 GB |
| OS | Ubuntu 26.10, Linux 7.3.4, ext4 on LVM on NVMe; downloads written to tmpfs (`/dev/shm`) |
| Network | Wi-Fi 6 (5 GHz, 160 MHz) to a fibre box in France; ~400–500 Mbit/s single-stream to European CDNs |
| Load | Shared with other builds; load average 30–60 during the runs. Throttled scenarios are rate-bound, so this mostly shows in CPU columns |
| Tools | Haul (release build, fat LTO), aria2 1.37.0, Axel 2.17.14, GNU Wget2 2.2.0, curl 8.20.0 |

## Method

- Every tool downloads the same file to tmpfs, so the disk isn't part of the measurement; the
  file's SHA-256 is compared with a reference (local: the testkit's deterministic content; public:
  the first complete download), and a mismatch counts as `corrupt`.
- Time is wall time from start to exit; CPU is user + system seconds of the whole process tree
  (`/usr/bin/time`); RSS is peak resident memory. MB/s = 10⁶ bytes per second.
- Each tool uses its usual parallel settings: `aria2c -x16 -s16 -k1M`, `axel -n 16`,
  `wget2 --max-threads=16 --chunk-size=1M`, `curl` (one connection, `-f`), and `haul get`
  (adaptive, up to 16 connections, fresh state each run so no learned host profile). Retries are
  each tool's defaults. `haul-tcp` is `haul get --http3 off`.
- **Local** scenarios: `haul-testkit`'s `serve` over loopback in a private network namespace
  (`unshare -rn`), with `tc netem` for delay/loss/rate. 256 MiB, 3 runs per tool, median of the
  successful runs. A fresh server per run.
- **Public** files: one run per tool (about 1.3 GB per tool in total), tools run back to back on
  the same file. Wi-Fi and the internet vary from minute to minute, so treat these as anecdotes.
- Haul builds: local runs use the build from 2026-11-12 00:16 (with the fontique patch); public
  runs use the build from 2026-11-11 22:41. Other work on the engine landed in between, so each
  table describes its own build.

## Local scenarios (testkit, 256 MiB, 3 runs)

| scenario | link (netem on loopback) | server (`serve` options) |
|---|---|---|
| far-rtt80-2MiBps-per-conn | 80 ms RTT | 2 MiB/s per connection (a far or busy mirror) |
| slow-start-rtt200-loss0.2 | 200 ms RTT, 0.2% loss, 400 Mbit/s | unthrottled (TCP slow start and loss recovery dominate) |
| conn-cap-4-503 | 20 ms RTT | 8 MiB/s per connection, 503 beyond 4 concurrent connections |
| 429-burst-6 | 20 ms RTT | 8 MiB/s per connection, the first 6 requests get 429 with `Retry-After: 1` |
| resets-every-32MiB | 20 ms RTT | 8 MiB/s per connection, every response is reset after 32 MiB |

Median of successful runs: seconds (MB/s); CPU = user + system seconds; RSS = peak MB.

| scenario | haul | aria2c | axel | wget2 | curl |
|---|---|---|---|---|---|
| far-rtt80-2MiBps-per-conn | 11.2 s (24 MB/s) | 15.4 s (17 MB/s) | 14.9 s (18 MB/s) | 174.7 s (2 MB/s) | 133.5 s (2 MB/s) |
| slow-start-rtt200-loss0.2 | 9.8 s (28 MB/s) | 14.8 s (18 MB/s) | 41.7 s (6 MB/s) | 107.5 s (2 MB/s) | 22.1 s (12 MB/s) |
| conn-cap-4-503 | 9.7 s (28 MB/s) | **0/3 ok; failed** | 12.0 s (22 MB/s) | 46.8 s (6 MB/s) | 36.5 s (7 MB/s) |
| 429-burst-6 | 9.6 s (28 MB/s) | **0/3 ok; failed** | **0/3 ok; failed** | **0/3 ok; failed** | **0/3 ok; failed** |
| resets-every-32MiB | 3.4 s (79 MB/s) | 3.8 s (72 MB/s) | 3.7 s (72 MB/s) | 46.8 s (6 MB/s) | **0/3 ok; failed** |

| scenario | haul CPU s / RSS MB | aria2c CPU s / RSS MB | axel CPU s / RSS MB | wget2 CPU s / RSS MB | curl CPU s / RSS MB |
|---|---|---|---|---|---|
| far-rtt80-2MiBps-per-conn | 0.62 / 78 | 0.39 / 32 | 0.28 / 10 | 0.52 / 20 | 0.57 / 11 |
| slow-start-rtt200-loss0.2 | 0.43 / 52 | 0.41 / 30 | 0.54 / 10 | 0.30 / 21 | 0.25 / 11 |
| conn-cap-4-503 | 0.32 / 42 | 0.18 / – | 0.73 / 10 | 0.24 / 21 | 0.21 / 11 |
| 429-burst-6 | 0.28 / 75 | 0.00 / – | 0.00 / – | 0.00 / – | 0.00 / – |
| resets-every-32MiB | 0.31 / 74 | 0.22 / 31 | 0.21 / 10 | 0.26 / 20 | 0.03 / – |

Notes:

- **Single-connection tools** are bound by the per-connection limit, as expected: curl, and
  wget2, which with `--max-threads=16 --chunk-size=1M` still fetched its chunks one after another
  on a single connection to the host (seen with `wget2 -d`).
- **conn-cap-4-503**: aria2c writes all 268,435,456 bytes but exits with status 1 because some
  of its 16 connections got 503, so it counts as failed here (the checksum isn't checked for
  failed runs), as it would in a script.
- **429-burst-6**: with default settings, aria2c, axel, wget2 and curl give up on the first 429
  (curl has `--retry` for this; not used here). Haul waits for `Retry-After`
  and carries on.
- **resets-every-32MiB**: curl stops at the first reset (`--retry`/`-C -` would resume it);
  the segmented tools re-request the rest.
- Haul has the highest peak RSS of the five (40–85 MB vs 10–33 MB); its CPU is similar to
  aria2c's.

## Public servers (one run each)

Median of successful runs: seconds (MB/s); CPU = user + system seconds; RSS = peak MB.

| scenario | haul | haul-tcp | aria2c | axel | wget2 | curl |
|---|---|---|---|---|---|---|
| cdn-kernel-tarball | 4.9 s (32 MB/s) | 1.6 s (98 MB/s) | 1.7 s (91 MB/s) | 1.6 s (95 MB/s) | 13.9 s (11 MB/s) | 1.5 s (107 MB/s) |
| far-jaist-japan-kernel | 39.2 s (4 MB/s) | 26.1 s (6 MB/s) | 13.7 s (11 MB/s) | 14.8 s (11 MB/s) | **0/1 ok; timeout** | 47.5 s (3 MB/s) |
| hetzner-nuremberg-1GiB | **0/1 ok; timeout** | – | **0/1 ok; failed** | **0/1 ok; failed** | **0/1 ok; nofile** | 17.5 s (61 MB/s) |

| scenario | haul CPU s / RSS MB | haul-tcp CPU s / RSS MB | aria2c CPU s / RSS MB | axel CPU s / RSS MB | wget2 CPU s / RSS MB | curl CPU s / RSS MB |
|---|---|---|---|---|---|---|
| cdn-kernel-tarball | 0.42 / 33 | 0.50 / 39 | 1.11 / 30 | 0.48 / 30 | 1.16 / 25 | 0.43 / 26 |
| far-jaist-japan-kernel | 0.78 / 50 | 0.68 / 55 | 0.84 / 32 | 0.60 / 27 | 0.39 / – | 0.54 / 26 |
| hetzner-nuremberg-1GiB | 3.07 / – | – | 0.02 / – | 0.02 / – | 0.14 / – | 2.02 / 26 |

Notes:

- **cdn.kernel.org (Fastly)**: Haul with defaults switches to HTTP/3 because the server
  advertises it (`alt-svc`), and over this Wi-Fi link QUIC gets ~32 MB/s where TCP gets 95+ MB/s.
  `--http3 off` (haul-tcp) is on par with curl, aria2c and axel. HTTP/3 should only be kept
  when it is measured to be faster.
- **ftp.jaist.ac.jp (Japan, ~250 ms RTT)**: aria2c and axel open 16 connections at once and
  finish in ~14 s; Haul's controller starts at 2–4 connections and doubles after each step
  is judged (≥ 1 s warm), so at this RTT it spends most of the 156 MB ramping (26 s over TCP,
  39 s with defaults).
- **nbg1-speed.hetzner.com**: answered 429 to parallel connections from our address during the
  run. aria2c and axel abort on the first 429, wget2 gave up without a file, curl (one
  connection) succeeds. Haul caps its connection count to the number of *working* connections
  when it sees a 429; with zero working that cap is 0 and it never recovers (240 s, 0 bytes).
- **proof.ovh.net** was in the original set but started refusing all connections from our
  address (even a single curl request) during the run, after Haul had spent 400 s connected
  without receiving a byte and without logging anything. It is left out of the table; the raw rows
  are in `results/public-raw.tsv`.

## Engine CPU per GiB (1 Gbit/s)

Measured 2026-11-12 evening with `bench/cpu.sh`, whose raw rows are in `results/cpu.tsv`.
The target of under 5% of one core at 1 Gbit/s (0.116 GiB/s) allows **0.43 CPU-seconds per GiB**. At that throughput, 0.1 CPU-s/GiB uses about 1.2% of a core. [Performance targets](../PLAN.md#performance-targets)

**Method**
- `haul get` of 1 GiB from the testkit server, in a private network namespace.
- Loopback is shaped by netem to `rate 1gbit delay 1ms`, so reads and wake-ups come at the
  sizes a real link gives. Unshaped loopback reads ~400 KB per `recv` and costs about half as
  much per GiB, which flatters every client.
- Modes:
  - `discard`/`tmpfs`: plain HTTP/1.1.
  - `h2-*`: HTTPS with HTTP/2, rustls on both sides (`serve --tls`).
  - `h1tls`: the same server, `--no-http2`.
  - `https-*`: HTTP/1.1 through stunnel/OpenSSL, single-threaded, which caps it at 60 MB/s.
- Columns:
  - user and system CPU of the client process, from `/usr/bin/time`;
  - user-space instructions retired, from `perf stat -e instructions:u`.
- **CPU seconds move by 2× with the machine's load** (load 12–45 during these runs, other
  agents building). For example, the same binary measured plain discard at 0.16–0.53 CPU-s/GiB.
  Instruction counts stay within ±2% and are what the user-space changes were judged by.
- `before` is the tree at `ea779b8`; `final` adds the changes below. Both are built as the
  profiling harness (release, fat LTO, symbols). The two builds alternate run by run, 5 runs
  each, and the tables show the median (min–max).
- curl (one connection) is the reference for what the kernel and TLS cost on the same setup.

**Results at 1 Gbit/s, CPU-s per GiB (user / sys / total) and user Ginstr per GiB**

| mode | before | final | curl |
|---|---|---|---|
| plain, discard | 0.06 / 0.11 / **0.17** (0.16–0.24); 0.17 Ginstr | 0.08 / 0.24 / **0.32** (0.15–0.53); **0.14** Ginstr | 0.05 / 0.17 / **0.22**; 0.13 Ginstr |
| plain, tmpfs | 0.04 / 0.46 / **0.49** (0.48–0.53); 0.18 | 0.07 / 0.53 / **0.60** (0.49–1.19); **0.16** | 0.05 / 0.46 / **0.51**; 0.13 |
| HTTP/2 TLS, discard | 0.34 / 0.11 / **0.44** (0.40–0.70); 2.01 | 0.35 / 0.19 / **0.56** (0.38–0.91); **1.64** | 0.34 / 0.21 / **0.57**; 1.94 |
| HTTP/2 TLS, tmpfs | 0.44 / 0.54 / **0.98** (0.73–1.24); 2.03 | 0.36 / 0.55 / **0.92** (0.67–0.93); **1.62** | – |
| HTTP/1.1 TLS (rustls), discard | 0.25 / 0.11 / **0.35** (0.34–0.43); 1.57 | 0.27 / 0.16 / **0.43** (0.33–0.56); 1.55 | – |
| HTTP/1.1 TLS (stunnel), discard | 0.47 / 0.28 / **0.75** (0.64–1.03); 2.12 | 0.47 / 0.28 / **0.75** (0.66–0.88); 2.08 | 0.65 / 0.42 / **1.04**; 1.65 |
| HTTP/1.1 TLS (stunnel), tmpfs | 0.54 / 0.86 / **1.42** (1.05–1.63); 2.06 | 0.37 / 0.69 / **1.05** (0.99–1.25); 2.15 | – |

Unshaped loopback, 2 GiB, 3 alternating runs:

| mode | before | final |
|---|---|---|
| HTTP/2 TLS, discard | 0.73 (0.60–0.84); 1.70 Ginstr | 0.53 (0.44–0.69); **1.32** Ginstr |
| HTTP/2 TLS, tmpfs | 1.20 (0.83–1.28); 1.78 | 1.04 (0.72–1.11); **1.40** |
| plain, discard / tmpfs | 0.17 / 0.90 | 0.17 / 0.52 |

**What the numbers say**
- User-space instructions fell 18–22% for HTTP/2 and 10–18% for plain HTTP. Over HTTP/1.1
  with TLS they barely moved (−1 to −2%). The CPU-second deltas are mostly inside the load
  noise; only the HTTP/2 rows clearly improved.
- **Haul with 16 connections now costs about what one curl connection does** on the same link:
  - plain discard: 0.17–0.32 vs 0.22;
  - plain to tmpfs: 0.49–0.60 vs 0.51;
  - HTTP/2: 0.44–0.56 vs 0.57 (curl's OpenSSL against the same rustls server);
  - stunnel HTTPS: 0.75 vs 1.04.
- On a quiet machine:
  - plain HTTP to discard is ~2% of a core at 1 Gbit/s;
  - to tmpfs it is ~6%;
  - HTTPS to discard ~5–6%;
  - HTTPS to a file ~11–12%.
- The "12–19% of a core" in PLAN is HTTPS to a file on the loaded machine.

**Changes**
1. **HTTP/2: SETTINGS_MAX_FRAME_SIZE 256 KiB** instead of the default 16 KiB
   (`haul-http/src/source.rs`).
   - Every DATA frame becomes one body chunk, which goes through h2's stream queue, hyper's
     body channel and the engine. So servers that honour the setting send 16× fewer chunks.
   - Effect: −0.34 to −0.40 Ginstr/GiB, the largest user-space win.
   - It also roughly doubles page faults: h2 holds whole frames, so large frames land in fresh
     allocations. The faults cost less than the saving. With runs alternated on one binary,
     256 KiB beat 16 KiB in all four cells:

     | | 256 KiB frames | 16 KiB frames |
     |---|---|---|
     | h2-discard, 1 Gbit/s | 0.41 | 0.68 |
     | h2-tmpfs, 1 Gbit/s | 0.78 | 0.91 |
     | h2-discard, unshaped | 0.62 | 0.70 |
     | h2-tmpfs, unshaped | 1.11 | 1.17 |
2. **Per-chunk engine path** (`haul-engine/src/download.rs`). The ranged and the
   single-stream loops each used to set up, per chunk:
   - a new `tokio::time::timeout` (timer wheel insert and cancel);
   - a new `watch::Receiver::wait_for` stop future (registered twice);
   - a limiter wait.

   Now each response keeps one stop future and one stall timer (`StallTimer`). The timer only
   moves when it fires early, i.e. once per stall period instead of once per chunk. The stall
   semantics are unchanged: the limit covers each wait for the next chunk, on tokio's clock.
   Batches are also pre-sized, so `Vec<Bytes>` no longer regrows chunk by chunk.
3. **Limiter fast path** (`haul-engine/src/limit.rs`). With no rate set anywhere in the chain
   (the default), `acquire` returns after reading an atomic flag per level. Before, it locked
   the mutex of every level, the global one being shared by all connections of all downloads,
   and created a `Notified`. The flag is set and cleared under the bucket lock in `set_rate`.

**Tried and dropped** (measured, then removed):
- **A read buffer under TLS.** rustls reads the socket a record at a time (≤ 16 KiB, often
  4 KiB): 69 k `recv` per GiB vs 6.8 k for plain HTTP. Serving its small reads from one 64 KiB
  read saved ~0.02 sys-s/GiB and cost an extra copy (+0.05 Ginstr/GiB). Net zero.
- **"Greedy" reads above TLS**, handing hyper every record already decrypted instead of one per
  read:
  - neutral at 1 Gbit/s: context switches stay at 15–16 k/GiB in every variant, because
    they're set by how packets arrive, not by how we read them;
  - unshaped HTTP/2 it was worse: sys 0.67 vs 0.50 s/GiB, from h2's buffer reallocating
    into fresh pages.
- **`SO_RCVBUF`:** not set. A fixed value turns off Linux's receive-window autotuning, which
  far, high-BDP links need.
- **`SO_RCVLOWAT`:** would batch wake-ups, but the last < lowat bytes of a keep-alive response
  don't wake the reader, so every range response would end in a stall.
- **Direct reads into destination buffers for plain HTTP:** there is no user-space copy left to
  remove. hyper hands out slices of its read buffer, and those `Bytes` go to `pwritev`
  unchanged; plain HTTP is 0.14 Ginstr/GiB of user work.

**The floor, and why** (this machine, loaded)
- **Page-cache write**:
  - `dd bs=256K` into fresh tmpfs pages costs **0.39–0.54 sys-s/GiB** (allocating, charging
    and filling 262 k pages);
  - Haul's writer thread spends 0.46 sys-s/GiB, the same work;
  - curl to tmpfs costs 0.51 total.
  - This alone is 4.5–6% of a core at 1 Gbit/s, so **no client can write files under the 5%
    target here**. Only O_DIRECT, on real disks (tmpfs has none), avoids it, at the price of
    aligned buffers and a user-space copy into them. [Disk writer evaluation](IO.md#changes-after-this-measurement)
- **TCP receive**: 0.11–0.17 sys-s/GiB on the shaped link (curl: 0.17). That is the copy out
  of the socket plus TCP/ACK processing, and on loopback part of the sender's softirq work.
  A real NIC with GRO is usually cheaper.
- **TLS** (user):
  - AES-GCM already runs aws-lc's VAES/AVX-512 path (`aes_gcm_decrypt_avx512`; the CPU has
    `aes vaes vpclmulqdq avx512f`) at ~8 GB/s, i.e. ~0.13 s/GiB;
  - rustls's buffered API then copies each decrypted record twice (into its plaintext queue,
    then into hyper's buffer), ~0.1 s/GiB;
  - together these are ~65% of user time on the HTTP/2 path;
  - removing one copy would mean driving rustls's unbuffered API under hyper instead of
    tokio-rustls;
  - ring vs aws-lc was not measured: the AES kernel is already on the fastest instruction
    set.
- **Per-process startup**: aws-lc seeds itself with CPU jitter entropy (`jent_*`), ~8% of the
  samples of a 1 GiB HTTPS download, i.e. ~0.03 s once per process (once per app start, not
  per download).
- So the achievable totals are roughly:

  | target | CPU-s/GiB | share of a core at 1 Gbit/s |
  |---|---|---|
  | plain, discard | 0.15–0.2 | 2% |
  | plain, to a file | 0.5 | 6% |
  | HTTPS, discard | 0.35–0.45 | 4–5% |
  | HTTPS, to a file | 0.8–0.9 | ~10% |

  Haul is at these numbers when the machine is quiet. The rest of the cost is the kernel and
  the cipher.

## App startup (fontique patch)

`bench/startup.sh 5`, before (build of 2026-11-11 22:41, unpatched) and after (2026-11-12 00:16,
with `third_party/fontique.patch`), five interleaved rounds of 5 launches each. CPU
is the UI thread's CPU time; the last row is the whole process.

Medians of 5 launches per round (rounds 1 / 2 / 3 at load 40–55, rounds 4 / 5 at load 21–26),
milliseconds since process start:

| step | wall, before | wall, after | CPU, before | CPU, after |
|---|---|---|---|---|
| gpu device (GPU thread joined) | 179 / 158 / 179 / 93 / 84 | 134 / 169 / 183 / 96 / 98 | 5 / 4 / 5 / 4 / 4 | 4 / 4 / 4 / 4 / 5 |
| gpu ready (Slint backend selected) | 415 / 361 / 440 / 241 / 234 | 221 / 268 / 295 / 195 / 170 | 108 / 84 / 108 / 94 / 96 | 27 / 32 / 24 / 30 / 30 |
| main window built | 453 / 398 / 479 / 268 / 261 | 269 / 335 / 357 / 243 / 214 | 117 / 91 / 116 / 102 / 103 | 47 / 60 / 46 / 53 / 54 |
| first frame | 817 / 703 / 781 / 546 / 480 | 565 / 668 / 699 / 473 / 426 | 183 / 159 / 181 / 158 / 163 | 113 / 124 / 115 / 121 / 111 |
| whole process CPU at first frame | – | – | 250 / 240 / 240 / 230 / 220 | 170 / 190 / 180 / 170 / 160 |

Backend selection alone ("gpu device" → "gpu ready"), rounds 4 and 5: 148 / 150 ms wall and
90 / 92 ms CPU before, 99 / 72 ms wall and 26 / 25 ms CPU after.

For reference, before the machine got busy (load ~13, 2026-11-11 22:45) the unpatched build
measured gpu ready at 150 ms wall / 50 ms CPU and first frame at 270 ms / 98 ms (3 runs).

The step that the patch targets is backend selection, which creates Slint's font collection
("gpu device" → "gpu ready"): **80–103 ms → 20–28 ms of CPU** (round medians). Part of the saving moves to
the first text layout ("main window built"), where Slint resolves the one or two generic families
it uses (~9 ms each). Wall times are dominated by the load on the machine (other builds) and by
GPU setup; the two builds also differ in other agents' UI changes, which affect "main window
built" and "first frame" but not backend selection.

Standalone (`fontique::Collection::new` with system fonts, 1,351 fonts, 10 interleaved runs):

| | `Collection::new` CPU | first `sans-serif` lookup | all 13 generic families afterwards |
|---|---|---|---|
| fontique 0.11.1 | 82–88 ms (median 85) | 0 (precomputed) | 0 |
| patched | 16–19 ms (median 17.5) | 8–10 ms | ~60 ms |

The resolved generic-family lists are byte-identical (all 13 families dumped by name), and
snapshots of the demo app are pixel-identical outside the 0.6% of pixels that change between
two runs of the same build (live speeds, the animated tray icon).

## Comparing with IDM and FDM (Windows, manual)

IDM and FDM are Windows GUI apps without a scriptable benchmark mode, so this page has no
numbers for them. A fair manual comparison on Windows:

1. **Same machine, link and file.** Windows 11 on wired Ethernet (Wi-Fi varies between runs);
   pause Windows Update, OneDrive and other network users. A file of at least 1 GB with range
   support from a server that allows 16 connections per client. For a controlled "far mirror",
   run `serve` from `haul-testkit` on a second machine on the LAN with a per-connection limit,
   e.g. `serve 1024 2097152` (2 MiB/s per connection).
2. **Equal settings.** IDM: Options → Connection → max connections 16 (default 8), speed limiter
   off. FDM: max connections per download 16, no traffic limits. Haul: `haul get <url> -o file`
   (adaptive, up to 16). aria2c as a cross-platform reference: `aria2c -x16 -s16 -k1M`. All save
   to the same local SSD folder, with Defender real-time scanning treated the same for all (folder
   excluded for every tool, or for none).
3. **Clean state per run.** Delete the file and the tool's history entry so nothing resumes; for
   Haul use a fresh `HAUL_HOME` (or report "first run" and "repeat run" separately, because Haul
   learns a per-host connection count).
4. **What to time.** From pressing Start (or Enter) until the file exists under its final name.
   For the GUI apps, record only the app's window (OBS window capture, 30 fps) and read both
   moments from the frames: their own elapsed-time display leaves out preallocation and the final
   assembly/rename step. CPU and peak memory: Process Explorer's "CPU Time" (difference before and
   after) and "Peak Working Set" for all of the app's processes (IDM: `IDMan.exe` and
   `IEMonitor.exe`).
5. **Repetitions.** Five runs per tool, interleaved (IDM, FDM, Haul, aria2c, IDM, …) so changes in
   the link hit every tool alike; report median and minimum with date, time and ISP. Verify each
   file with `certutil -hashfile <file> SHA256`.
6. **Quirks.** Repeat against `serve 1024 0 4` (503 beyond 4 connections), `serve 1024 8388608
   --reject-first 6 --retry-after 1` (429 burst) and `--reset-after 33554432` (connection resets).
   Record whether each tool finishes without help, how long it takes, and whether the file is
   intact.

## Raw rows

Local (`results/local.tsv`):

```tsv
scenario	tool	run	seconds	cpu_s	rss_kb	status	bytes
far-rtt80-2MiBps-per-conn	haul	1	11.21	0.62	81088	ok	268435456
far-rtt80-2MiBps-per-conn	aria2c	1	15.43	0.45	32804	ok	268435456
far-rtt80-2MiBps-per-conn	axel	1	14.91	0.24	10484	ok	268435456
far-rtt80-2MiBps-per-conn	wget2	1	174.73	0.52	21092	ok	268435456
far-rtt80-2MiBps-per-conn	curl	1	133.54	0.57	11628	ok	268435456
far-rtt80-2MiBps-per-conn	haul	2	11.20	0.55	79648	ok	268435456
far-rtt80-2MiBps-per-conn	aria2c	2	15.38	0.37	33024	ok	268435456
far-rtt80-2MiBps-per-conn	axel	2	14.86	0.29	10524	ok	268435456
far-rtt80-2MiBps-per-conn	wget2	2	174.68	0.52	20868	ok	268435456
far-rtt80-2MiBps-per-conn	curl	2	133.75	0.60	11532	ok	268435456
far-rtt80-2MiBps-per-conn	haul	3	11.04	0.63	75604	ok	268435456
far-rtt80-2MiBps-per-conn	aria2c	3	15.04	0.39	32720	ok	268435456
far-rtt80-2MiBps-per-conn	axel	3	14.91	0.28	10440	ok	268435456
far-rtt80-2MiBps-per-conn	wget2	3	174.41	0.64	20724	ok	268435456
far-rtt80-2MiBps-per-conn	curl	3	133.28	0.48	11844	ok	268435456
slow-start-rtt200-loss0.2	haul	1	9.90	0.43	50296	ok	268435456
slow-start-rtt200-loss0.2	aria2c	1	14.27	0.41	30056	ok	268435456
slow-start-rtt200-loss0.2	axel	1	41.67	0.48	10508	ok	268435456
slow-start-rtt200-loss0.2	wget2	1	107.45	0.33	21208	ok	268435456
slow-start-rtt200-loss0.2	curl	1	24.28	0.18	11632	ok	268435456
slow-start-rtt200-loss0.2	haul	2	8.99	0.24	69184	ok	268435456
slow-start-rtt200-loss0.2	aria2c	2	14.76	0.24	30996	ok	268435456
slow-start-rtt200-loss0.2	axel	2	38.57	0.54	10320	ok	268435456
slow-start-rtt200-loss0.2	wget2	2	107.77	0.30	21184	ok	268435456
slow-start-rtt200-loss0.2	curl	2	22.14	0.28	11784	ok	268435456
slow-start-rtt200-loss0.2	haul	3	9.76	0.45	53084	ok	268435456
slow-start-rtt200-loss0.2	aria2c	3	16.30	0.51	30276	ok	268435456
slow-start-rtt200-loss0.2	axel	3	47.47	0.60	10384	ok	268435456
slow-start-rtt200-loss0.2	wget2	3	107.53	0.21	21208	ok	268435456
slow-start-rtt200-loss0.2	curl	3	20.38	0.25	11680	ok	268435456
conn-cap-4-503	haul	1	9.52	0.32	45152	ok	268435456
conn-cap-4-503	aria2c	1	14.37	0.18	20352	failed	268435456
conn-cap-4-503	axel	1	12.34	0.88	10548	ok	268435456
conn-cap-4-503	wget2	1	46.92	0.39	20912	ok	268435456
conn-cap-4-503	curl	1	36.78	0.36	11524	ok	268435456
conn-cap-4-503	haul	2	9.74	0.36	40728	ok	268435456
conn-cap-4-503	aria2c	2	14.58	0.22	20660	failed	268435456
conn-cap-4-503	axel	2	11.95	0.73	10196	ok	268435456
conn-cap-4-503	wget2	2	46.84	0.24	21168	ok	268435456
conn-cap-4-503	curl	2	36.55	0.21	11596	ok	268435456
conn-cap-4-503	haul	3	9.65	0.29	42912	ok	268435456
conn-cap-4-503	aria2c	3	14.31	0.16	20388	failed	268435456
conn-cap-4-503	axel	3	12.00	0.64	10404	ok	268435456
conn-cap-4-503	wget2	3	46.81	0.23	21120	ok	268435456
conn-cap-4-503	curl	3	36.51	0.20	11572	ok	268435456
429-burst-6	haul	1	9.70	0.28	76776	ok	268435456
429-burst-6	aria2c	1	0.08	0.00	17424	failed	0
429-burst-6	axel	1	0.06	0.00	10420	failed	0
429-burst-6	wget2	1	0.09	0.00	19792	failed	0
429-burst-6	curl	1	0.05	0.00	11940	failed	0
429-burst-6	haul	2	9.58	0.24	72380	ok	268435456
429-burst-6	aria2c	2	0.07	0.01	17580	failed	0
429-burst-6	axel	2	0.05	0.00	10360	failed	0
429-burst-6	wget2	2	0.08	0.00	19948	failed	0
429-burst-6	curl	2	0.05	0.00	11652	failed	0
429-burst-6	haul	3	9.59	0.29	84444	ok	268435456
429-burst-6	aria2c	3	0.06	0.00	17612	failed	0
429-burst-6	axel	3	0.05	0.00	10632	failed	0
429-burst-6	wget2	3	0.08	0.00	20196	failed	0
429-burst-6	curl	3	0.05	0.00	11588	failed	0
resets-every-32MiB	haul	1	3.36	0.30	75308	ok	268435456
resets-every-32MiB	aria2c	1	3.73	0.20	32136	ok	268435456
resets-every-32MiB	axel	1	3.70	0.21	10516	ok	268435456
resets-every-32MiB	wget2	1	46.81	0.22	20816	ok	268435456
resets-every-32MiB	curl	1	4.63	0.02	11628	failed	33488896
resets-every-32MiB	haul	2	3.41	0.31	77468	ok	268435456
resets-every-32MiB	aria2c	2	3.75	0.22	32064	ok	268435456
resets-every-32MiB	axel	2	3.72	0.19	10612	ok	268435456
resets-every-32MiB	wget2	2	46.83	0.46	20736	ok	268435456
resets-every-32MiB	curl	2	4.79	0.07	11744	failed	33488896
resets-every-32MiB	haul	3	3.79	0.44	65180	ok	268435456
resets-every-32MiB	aria2c	3	4.18	0.34	32124	ok	268435456
resets-every-32MiB	axel	3	3.97	0.22	10500	ok	268435456
resets-every-32MiB	wget2	3	46.91	0.26	21096	ok	268435456
resets-every-32MiB	curl	3	4.62	0.03	11724	failed	33488896
```

Public (`results/public-raw.tsv`, including the OVH rows):

```tsv
scenario	tool	run	seconds	cpu_s	rss_kb	status	bytes
cdn-kernel-tarball	haul	1	4.89	0.42	34044	ok	156067644
cdn-kernel-tarball	aria2c	1	1.71	1.11	31012	ok	156067644
cdn-kernel-tarball	axel	1	1.65	0.48	30720	ok	156067644
cdn-kernel-tarball	wget2	1	13.93	1.16	25868	ok	156067644
cdn-kernel-tarball	curl	1	1.46	0.43	26516	ok	156067644
ovh-roubaix-1GiB	haul	1	240.02	1.84	32120	timeout	0
ovh-roubaix-1GiB	aria2c	1	0.27	0.01	18476	failed	0
ovh-roubaix-1GiB	axel	1	139.56	4.35	354692	failed	0
ovh-roubaix-1GiB	wget2	1	135.05	0.02	20188	failed	0
ovh-roubaix-1GiB	curl	1	135.00	0.02	11868	failed	0
far-jaist-japan-kernel	haul	1	39.23	0.78	50852	ok	156067644
far-jaist-japan-kernel	aria2c	1	13.71	0.84	32316	ok	156067644
far-jaist-japan-kernel	axel	1	14.78	0.60	28032	ok	156067644
far-jaist-japan-kernel	wget2	1	240.06	0.39	25704	timeout	103952875
far-jaist-japan-kernel	curl	1	47.45	0.54	26548	ok	156067644
hetzner-nuremberg-1GiB	haul	1	240.05	3.07	32048	timeout	0
hetzner-nuremberg-1GiB	aria2c	1	0.21	0.02	18472	failed	0
hetzner-nuremberg-1GiB	axel	1	0.19	0.02	10980	failed	0
hetzner-nuremberg-1GiB	wget2	1	192.42	0.14	24504	nofile	0
hetzner-nuremberg-1GiB	curl	1	17.46	2.02	26424	ok	1073741824
cdn-kernel-tarball	haul-tcp	1	1.60	0.50	39620	ok	156067644
far-jaist-japan-kernel	haul-tcp	1	26.08	0.68	56772	ok	156067644
```

## O_DIRECT writes (2026-11-21)

`haul-engine/src/sink.rs`: on Linux, when the part file is on a block device that reports
`queue/rotational = 0` (SSD, NVMe, LVM over them; not tmpfs, network or FUSE file systems),
the writer thread opens a second `O_DIRECT` handle. Each batch's page-aligned middle is copied
into a 4096-aligned buffer (`Vec` + `align_offset`, no `unsafe`) and written past the page cache;
the unaligned head and tail (≤ 4 KiB each of a ~256 KiB batch) go through the cache as before.
A file system that refuses an `O_DIRECT` write falls back to the cache for the rest. Elsewhere
(macOS, Windows, rotating disks) nothing changed.

`bench/cpu.sh`, 1 GiB, loopback shaped to 1 Gbit/s, output on the real disk (ext4 on LVM over
SSD), the two builds alternating, 3 runs each, load 4–16. CPU-s per GiB (user / sys / total):

| mode | page cache | O_DIRECT |
|---|---|---|
| HTTPS (HTTP/2, rustls) to a file | 0.28–0.32 / 0.41–0.51 / **0.71–0.82** | 0.29–0.31 / 0.25–0.29 / **0.56–0.58** |
| plain HTTP to a file | 0.04–0.05 / 0.52–0.54 / **0.57–0.58** | 0.13–0.14 / 0.25–0.26 / **0.39** |

System time halves (no page-cache fill); the copy into the aligned buffer adds ~0.05 Ginstr and
0.01–0.09 user-s/GiB. HTTPS to a file goes from ~9% to ~6.7% of a core at 1 Gbit/s; plain to a
file from ~7% to ~4.5%. Throughput at 1 Gbit/s is the same (119 MB/s).

Unshaped (2 GiB, ~2 GB/s on loopback), most runs matched (1.07–1.41 s vs 1.13–1.29 s), but
two of six O_DIRECT runs took 6–10.6 s while another build used the disk: direct writes are
synchronous with the device, so a busy or slow disk limits the download at once instead of
after the dirty-page limit. That is why rotating disks (where many connections' scattered writes
need the cache's sorting) and file systems without a block device keep the page cache.

Not done: rustls's unbuffered API under hyper (the other copy, ~0.05 s/GiB of user time) would
mean replacing tokio-rustls with an own I/O adapter; the O_DIRECT saving is several times larger.
