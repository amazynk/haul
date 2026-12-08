# Disk path and io_uring: evaluation

This evaluation measured the writer before vectored writes and Linux direct I/O. At about 16 Gbit/s on loopback, per-call syscall overhead accounted for about 1% of engine CPU. The largest costs were moving the payload and populating the page cache. Those measurements led Haul to keep positional writes. [Current disk writer](../crates/haul-engine/src/sink.rs) · [Subsequent measurements](RESULTS.md#o_direct-writes-2026-11-21)

## Setup

- Machine: AMD Ryzen AI 7 PRO 350 (8 cores / 16 threads, up to 5.1 GHz), 53 GB RAM, Linux 7.3,
  ext4 on LVM on NVMe, `/dev/shm` tmpfs. Shared with other builds: load average 40–60 during
  the runs, so wall times are noisy; CPU seconds per GiB are the numbers to compare.
- Server: `haul-testkit`'s `serve` example on loopback, unthrottled, 4 GiB (2 GiB for the disk
  run), no netem. HTTPS: stunnel 5.80 (OpenSSL) in front of it, with a throwaway CA passed via
  `--ca-cert`.
- Client: `haul get` release build (fat LTO), default adaptive connection count.
- Per-thread CPU: `bench/threadcpu.sh` samples `/proc/<pid>/task/*/stat`. "net" is the tokio
  workers (receive, HTTP, TLS, scheduler, plus `spawn_blocking` threads, which share the name);
  "wr" is the `haul-writer` thread (pwrite).
- Syscall counts: `strace -f -c` (launching the child is allowed; attaching is blocked). Its time
  column is inflated by tracing; only the counts are used.
- `perf_event_paranoid=2`: user-space samples only (`perf record` of a child), no kernel stacks.
  Kernel time is therefore split by thread and by reference measurements instead of by symbol.

Rerun: `bench/io.sh 4096 3` (discard, tmpfs, disk if there's room, HTTPS through stunnel).

## Results (4 GiB, 3 runs each)

| mode | wall | MB/s | net user | net sys | writer sys | CPU s per GiB |
|---|---|---|---|---|---|---|
| discard (HTTP) | 2.2–2.4 s | 1,780–1,980 | 0.64–0.93 s | 0.97–1.38 s | – | 0.40–0.58 |
| HTTPS, discard (stunnel) | 3.0–3.2 s | 1,360–1,430 | 2.16–2.45 s | 1.66–2.00 s | – | 0.97–1.13 |
| tmpfs file | 7.6–9.4 s | 456–566 | 0.89–1.24 s | 2.85–2.93 s | 1.44–1.47 s | 1.30–1.42 |
| ext4 file (2 GiB, before reboot) | 17–19 s | 113–126 | 0.55–0.79 s | 1.43–1.78 s | 1.21–1.38 s | 1.6–2.0 |

- **Discard: ~16 Gbit/s at 0.4–0.6 CPU-seconds per GiB**, i.e. 5–7% of one core at 1 Gbit/s.
  60–65% of it is kernel time.
- **Writing to a file** costs 1.3–2.0 CPU-seconds per GiB, i.e. 15–23% of a core at 1 Gbit/s,
  above the CPU target. Preallocation contributed to the tmpfs figure, and the ext4 run was under higher load. [Performance targets](../PLAN.md#performance-targets)
- **HTTPS** adds ~1.4 user-seconds per GiB (AES-GCM decrypt and record handling in rustls /
  aws-lc), which is where user time goes once TLS is on. stunnel (single-threaded OpenSSL on the
  sending side) limits that run to ~1.4 GB/s.
- **tmpfs**: half the wall time is `fallocate`: preallocating 4 GiB on tmpfs zero-fills every
  page synchronously, 3.7 s measured with `strace -T`, before the first byte is written. That
  also shows up as "net sys" (it runs on a `spawn_blocking` thread). The data phase itself
  runs at ~0.9–1 GB/s.
- **ext4**: limited by the (shared, busy) NVMe and the final `sync_all`, ~120 MB/s; the CPU cost
  is the same shape as tmpfs.

### Syscalls

`strace -f -c`, 4 GiB to tmpfs: 41.5 k syscalls in total: 15.8 k futex, 10.8 k recvfrom
(~400 KB per call), 7.1 k epoll_wait, 3.6 k pwrite64 (~1.1 MiB per call), 1.3 k write, the rest
memory management. Discard: 10.7 k recvfrom, 7.2 k futex, 5.1 k epoll_wait.

At roughly 0.5–1 µs of entry/exit overhead per call (with the usual mitigations), 41.5 k calls
cost 20–40 ms per 4 GiB, **about 1% of the 5–6 CPU-seconds** the download takes. Batching
those through a ring is what io_uring saves.

The kernel time inside the calls is the actual work, and io_uring does it too:

- **pwrite**: the writer thread spends 1.44 s of system time per 4 GiB, all in copying into the
  page cache. A plain `dd bs=1M` into a preallocated tmpfs file takes 0.55 s for the same 4 GiB,
  from a hot buffer. Haul's buffers are cold by the time they are written: up to 16 × 1 MiB are
  queued, which is more than the L3 cache. An io_uring write (`IORING_OP_WRITE`) copies the same
  bytes, either inline or on an io-wq worker.
- **recv**: TCP receive processing and the copy out of the socket buffer. On loopback the
  sender's half of the TCP stack also partly runs in our context (softirq). iperf3 receiving
  4 GiB over loopback at 11.5 Gbit/s on the same machine is ~97% system time as well. io_uring
  `RECV` does the same copy; zero-copy receive (`IORING_OP_RECV_ZC`) needs NIC header-split
  support and a page-pool setup, not something a desktop download manager can count on.
- **futex / epoll_wait**: tokio's parking and the writer's channel. Counts are low (a wake-up
  per ~250 KB) and most of their strace time is time spent blocked.

### User space (perf, profiling build)

`perf record -e cpu-clock:u` of a symbolised build of the same code: an out-of-tree harness
that calls `haul_cli::run` with the release profile but no stripping (the workspace's
`--profile profiling` does the same for the app). Call graphs (`-g`, `--call-graph dwarf`) are
refused at `perf_event_paranoid=2` on this kernel, so this is a flat profile by symbol.

| share of user time | discard (HTTP) | tmpfs (HTTP) | HTTPS discard |
|---|---|---|---|
| `memmove` (libc) | **91%** | **88%** | **67%** |
| AES-GCM + rustls (aws-lc) | – | – | 24% |
| hyper (HTTP/1.1 parsing, body channel) | 1.6% | ~1.5% | 1.2% |
| tokio (scheduler, timers, IO driver) | 3.6% | ~4% | ~2% |
| haul engine and haul-http | 2.6% | ~3% | ~1.5% |
| malloc/free | ~0.6% | ~1% | ~1.5% |

So, **for plain HTTP, user time is almost entirely one memcpy of every payload byte.** It is
`Pending::push` in `haul-engine/src/download.rs`: each connection's chunks (hyper hands out
`Bytes` slices of its read buffer, without copying) are `extend_from_slice`d into a `BytesMut` of
`write_buffer` (1 MiB) and then `split().freeze()`d for the writer. That happens even with
`--discard`. After each split, `reserve(limit)` allocates a fresh 1 MiB buffer, and the kernel
has to fault in and zero its pages: `/usr/bin/time` counts **~280 k minor page faults per
4 GiB** (about 1.1 GB of freshly zeroed memory), which is part of the "net sys" column. HTTP
parsing is negligible. With TLS, rustls decrypts into its own buffer and copies the plaintext out
(inherent to its buffered API); the engine's copy comes on top.

Putting the parts together for the 4 GiB discard download (≈ 2.3 CPU-s at the medians above):
user-space copy ≈ 35%, page faults for the fresh buffers ≈ 10–15% (estimated: 280 k faults at
~0.5 µs plus zeroing), receive path in the kernel (TCP + copy out of the socket buffer) ≈ 40%,
HTTP + scheduler + engine logic ≈ 5%, per-call syscall overhead ≈ 1%.

## Is there a safe io_uring crate?

Our crates are `forbid(unsafe_code)`, so the crate's own API has to be safe, with the
submission/completion lifetime problem (the kernel writes into a buffer the program could free)
solved by owned buffers.

| Crate | Latest (crates.io, 2026-11) | Safe API? | Fallback when io_uring is blocked | Verdict |
|---|---|---|---|---|
| `io-uring` (tokio-rs) | 0.7.16, 2026-11-09 | No: `SubmissionQueue::push` is `unsafe` | – | Low-level only |
| `rustix-uring` | 0.6.0, 2025-04 | No: same design as `io-uring` | – | Unusable for us |
| `tokio-uring` | 0.5.0, 2024-05 | Yes (owned buffers) | None: panics/errors without io_uring; separate runtime | Stalled for 2.5 years |
| `monoio` | 0.2.4, 2024-08 | Yes | Legacy (epoll) driver as an alternative | Thread-per-core runtime; no release since 2024 |
| `glommio` | 0.9.0, 2024-03 | Yes | None | Needs io_uring; stalled |
| `compio` / `compio-driver` / `compio-fs` | 0.19.2 / 0.12.5 / 0.12.1, 2026-09 | **Yes**: `File::write_at(buf: impl IoBuf, pos)` returns the buffer back; `bytes::Bytes` is an `IoBuf` | **Yes**: with features `io-uring` + `polling` the "fusion" driver probes io_uring (`IORING_REGISTER_PROBE`) at runtime and falls back to a polling driver with a thread pool for files | **Acceptable** |
| `safer-ring`, `lio-uring` | 0.0.1 / 0.3.1 | partly | – | Experimental, tiny user base |

How it would fit if the numbers ever justify it (e.g. many concurrent downloads to fast NVMe at
25+ Gbit/s, or O_DIRECT): in `sink.rs`, the writer thread runs a compio runtime instead of the
blocking loop, behind a `uring` cargo feature on `haul-engine`, Linux only. compio's fusion
driver handles the seccomp/`io_uring_disabled` case by itself; we'd still check the
`DriverType` at startup and keep today's `pwrite` loop as the default fallback, since the
polling driver's thread pool would only add a hop. The rest of the engine stays on tokio. Cost:
compio's runtime and driver crates (~15 crates), and a second async runtime in the binary.

## Windows and macOS

- **Windows: IoRing** (`ioringapi.h`, Windows 11 build 22000+; writes and flush from 22H2) is
  Microsoft's io_uring analogue, with registered buffers and files. No safe Rust wrapper exists,
  only raw bindings in `windows`/`windows-sys`, so it's out for us. **IOCP** with overlapped
  `WriteFile` is the established async path, and compio's IOCP driver wraps it safely. The same
  reasoning applies, though: our writes are already off the network threads and large (1–4 MiB),
  so the syscall count is small. On Windows the bigger costs are elsewhere: Defender scanning
  `.haulpart` files on close, and NTFS preallocation: `fs4::allocate` sets `FileAllocationInfo`
  and `sink.rs` then sets the length, so NTFS zero-fills up to the valid data length when a write
  lands past it, and an early write near the end of a large file can stall while it does.
- **macOS**: there is no io_uring equivalent. kqueue has no general async file I/O (`EVFILT_AIO`
  covers POSIX AIO, which on macOS is implemented with kernel threads and capped at a small
  number of outstanding requests). compio uses a thread pool for files there. `pwrite` on a
  dedicated thread is what everyone does; `F_PREALLOCATE` + `ftruncate` is the preallocation path
  (fs4 does this).

## Changes after this measurement

The writer now batches received chunks for positional vectored writes and skips preallocation on tmpfs. On Linux it uses aligned direct writes on supported nonrotating disks and cached writes for unaligned edges. The later SSD runs measured HTTPS-to-file at about 6.7% of a core at 1 Gbit/s, down from about 9%. [Writer implementation](../crates/haul-engine/src/sink.rs) · [Direct I/O results](RESULTS.md#o_direct-writes-2026-11-21)
