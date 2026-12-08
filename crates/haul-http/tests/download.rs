#![allow(clippy::unwrap_used)]

use std::{path::Path, sync::Arc, time::Duration};

use haul_engine::{Download, Journal, MemoryJournal, Options, Outcome, Target, part_path};
use haul_http::{HttpConfig, HttpSource};
use haul_testkit::{Load, QuirkServer, Quirks, pattern};

const MIB: u64 = 1 << 20;

/// Throughput tests take turns, so other tests in this file don't skew their timings.
static TIMED: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn fast_options() -> Options {
    let mut o = Options::default();
    o.ramp.warm = Duration::from_millis(200);
    o.ramp.window = Duration::from_millis(400);
    o.policy.min_split = 256 << 10;
    o
}

async fn fetch(srv: &QuirkServer, dest: &Path, options: Options) -> Outcome {
    let source = Arc::new(HttpSource::new(&srv.url(), HttpConfig::default()).unwrap());
    Download::new(source, Target::File(dest.to_owned())).options(options).run().await.unwrap()
}

fn assert_pattern(path: &Path, size: u64) {
    let data = std::fs::read(path).unwrap();
    assert_eq!(data.len() as u64, size);
    assert_eq!(pattern::first_mismatch(0, &data), None);
    assert!(!part_path(path).exists());
}

#[tokio::test]
async fn well_behaved_server() {
    let srv = QuirkServer::start(32 * MIB, Quirks::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    let out = fetch(&srv, &dest, fast_options()).await;
    assert_pattern(&dest, 32 * MIB);
    assert_eq!(out.probe.size, Some(32 * MIB));
    assert_eq!(out.probe.filename.as_deref(), Some("file.bin"));
}

#[tokio::test]
async fn ramps_up_when_connections_are_capped() {
    let _timed = TIMED.lock().await;
    let load = Load::watch();
    let srv = QuirkServer::start(24 * MIB, Quirks { conn_rate: Some(2_000_000), ..Quirks::default() })
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    let out = fetch(&srv, &dest, fast_options()).await;
    assert_pattern(&dest, 24 * MIB);
    assert!(out.peak_connections >= 4, "peak {}", out.peak_connections);
    // One connection would need 12.6 s: a busy machine stretches the 6 s, never to that.
    let allowed = load.allow(Duration::from_secs(6)).min(Duration::from_secs(11));
    assert!(out.elapsed < allowed, "took {:?}, allowed {allowed:?}", out.elapsed);
}

#[tokio::test]
async fn respects_connection_limit() {
    let quirks = Quirks { conn_rate: Some(2_000_000), max_conns: Some(3), ..Quirks::default() };
    let srv = QuirkServer::start(12 * MIB, quirks).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    let out = fetch(&srv, &dest, fast_options()).await;
    assert_pattern(&dest, 12 * MIB);
    assert!(srv.stats().peak_concurrent <= 5, "{:?}", srv.stats());
    let throttle = out.throttle.unwrap();
    assert_eq!(throttle.status, 503);
    assert!(throttle.cap.is_some_and(|c| c <= 3), "{throttle:?}");
}

#[tokio::test]
async fn waits_as_long_as_the_server_asks() {
    let quirks = Quirks { reject_first: 2, retry_after: Some(1), ..Quirks::default() };
    let srv = QuirkServer::start(MIB, quirks).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    let out = fetch(&srv, &dest, fast_options()).await;
    assert_pattern(&dest, MIB);
    assert!(out.elapsed >= Duration::from_secs(2), "took {:?}", out.elapsed);
    assert_eq!(out.throttle.map(|t| (t.status, t.hits)), Some((429, 2)));
}

#[tokio::test]
async fn recovers_after_every_connection_was_refused() {
    // The probe gets through, then every connection is refused for a while.
    let quirks = Quirks { pass_first: 1, reject_first: 6, conn_rate: Some(2_000_000), ..Quirks::default() };
    let srv = QuirkServer::start(24 * MIB, quirks).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    let mut options = fast_options();
    options.ramp.throttle_relax = Duration::from_millis(500);
    options.ramp.reprobe_every = Duration::from_millis(500);
    let source = Arc::new(HttpSource::new(&srv.url(), HttpConfig::default()).unwrap());
    let (tx, mut rx) = tokio::sync::watch::channel(haul_engine::Progress::default());
    let watch = tokio::spawn(async move {
        let mut most = 0;
        while rx.changed().await.is_ok() {
            let p = rx.borrow_and_update().clone();
            if p.throttle.is_some() && p.done > 0 {
                most = most.max(p.connections);
            }
        }
        most
    });
    let out = Download::new(source, Target::File(dest.clone())).options(options).progress(tx).run().await;
    let out = out.unwrap();
    assert_pattern(&dest, 24 * MIB);
    assert_eq!(out.throttle.map(|t| t.status), Some(429));
    let most = watch.await.unwrap();
    assert!(most >= 3, "connections after the refusals: {most}");
}

#[tokio::test]
async fn response_that_never_ends_costs_a_reconnect() {
    let quirks = Quirks { hide_length: true, hold_open: true, ..Quirks::default() };
    let srv = QuirkServer::start(8 * MIB, quirks).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    let options = Options { stall_timeout: Duration::from_secs(3), ..fast_options() };
    let run = fetch(&srv, &dest, options);
    tokio::time::timeout(Duration::from_secs(60), run).await.unwrap();
    assert_pattern(&dest, 8 * MIB);
}

#[tokio::test]
async fn gives_up_on_a_server_that_trickles_then_stalls() {
    // Every response sends one byte, then nothing.
    let srv =
        QuirkServer::start(8 * MIB, Quirks { stall_after: Some(1), ..Quirks::default() }).await.unwrap();
    let source = Arc::new(HttpSource::new(&srv.url(), HttpConfig::default()).unwrap());
    let options = Options { stall_timeout: Duration::from_millis(500), max_failures: 3, ..fast_options() };
    let run = Download::new(source, Target::Discard).options(options).run();
    let err = tokio::time::timeout(Duration::from_secs(30), run).await.unwrap().unwrap_err();
    assert!(err.to_string().contains("no data"), "{err}");
}

#[tokio::test]
async fn gives_up_on_a_server_that_never_answers() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/file.bin", listener.local_addr().unwrap());
    let held = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((tcp, _)) = listener.accept().await {
            held.push(tcp);
        }
    });
    let source = Arc::new(HttpSource::new(&url, HttpConfig::default()).unwrap());
    let options = Options { stall_timeout: Duration::from_secs(1), ..fast_options() };
    let run = Download::new(source, Target::Discard).options(options).run();
    let err = tokio::time::timeout(Duration::from_secs(20), run).await.unwrap().unwrap_err();
    assert!(err.is_transient(), "{err}");
    held.abort();
}

#[tokio::test]
async fn gives_up_on_long_retry_after() {
    let quirks = Quirks { reject_first: 1, retry_after: Some(3600), ..Quirks::default() };
    let srv = QuirkServer::start(MIB, quirks).await.unwrap();
    let source = Arc::new(HttpSource::new(&srv.url(), HttpConfig::default()).unwrap());
    let err = Download::new(source, Target::Discard).options(fast_options()).run().await.unwrap_err();
    assert!(err.to_string().contains("429"), "{err}");
}

#[tokio::test]
async fn no_range_support_falls_back_to_one_stream() {
    let srv = QuirkServer::start(4 * MIB, Quirks { ignore_ranges: true, ..Quirks::default() }).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    let out = fetch(&srv, &dest, fast_options()).await;
    assert_pattern(&dest, 4 * MIB);
    assert!(!out.probe.ranges);
    assert_eq!(out.peak_connections, 1);
}

#[tokio::test]
async fn chunked_responses_still_split() {
    let srv = QuirkServer::start(8 * MIB, Quirks { hide_length: true, ..Quirks::default() }).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    let out = fetch(&srv, &dest, fast_options()).await;
    assert_pattern(&dest, 8 * MIB);
    assert!(out.probe.ranges);
}

#[tokio::test]
async fn survives_connection_resets() {
    let srv = QuirkServer::start(8 * MIB, Quirks { reset_after: Some(3 * MIB), ..Quirks::default() })
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    fetch(&srv, &dest, fast_options()).await;
    assert_pattern(&dest, 8 * MIB);
}

/// Two connections at 2 MB/s each: slow enough to interrupt mid-way.
fn slow_resumable() -> Options {
    Options {
        max_connections: 2,
        seed_connections: 2,
        checkpoint_every: Duration::from_millis(200),
        boot_id: Some("test-boot".into()),
        ..fast_options()
    }
}

#[tokio::test]
async fn recovers_from_stalled_connections() {
    let srv = QuirkServer::start(8 * MIB, Quirks { stall_after: Some(3 * MIB), ..Quirks::default() })
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    let options = Options { stall_timeout: Duration::from_millis(500), ..fast_options() };
    fetch(&srv, &dest, options).await;
    assert_pattern(&dest, 8 * MIB);
}

#[tokio::test]
async fn resumes_after_crash() {
    let srv = QuirkServer::start(12 * MIB, Quirks { conn_rate: Some(2_000_000), ..Quirks::default() })
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    let journal = Arc::new(MemoryJournal::default());
    let start = || {
        let source = Arc::new(HttpSource::new(&srv.url(), HttpConfig::default()).unwrap());
        Download::new(source, Target::File(dest.clone()))
            .journal(journal.clone(), "a")
            .options(slow_resumable())
            .run()
    };

    // Dropping the future mid-download is the in-process equivalent of a kill -9.
    assert!(tokio::time::timeout(Duration::from_millis(1500), start()).await.is_err());
    let out = start().await.unwrap();
    assert!(out.resumed >= 2 * MIB, "resumed only {}", out.resumed);
    assert_eq!(out.resumed + out.bytes, 12 * MIB);
    assert_pattern(&dest, 12 * MIB);
}

#[tokio::test]
async fn stop_saves_everything_received() {
    let srv = QuirkServer::start(12 * MIB, Quirks { conn_rate: Some(2_000_000), ..Quirks::default() })
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    let journal = Arc::new(MemoryJournal::default());
    let download = || {
        let source = Arc::new(HttpSource::new(&srv.url(), HttpConfig::default()).unwrap());
        // A different boot id forces the resume to rely on synced bytes alone.
        let options = Options { boot_id: None, ..slow_resumable() };
        Download::new(source, Target::File(dest.clone())).journal(journal.clone(), "a").options(options)
    };

    let stopped = download().stop_when(tokio::time::sleep(Duration::from_millis(1500))).run().await;
    assert!(matches!(stopped, Err(haul_engine::Error::Stopped)));
    let saved = haul_engine::Journal::load(&*journal, "a").unwrap().unwrap();
    assert_eq!(saved.synced, saved.written, "stopping syncs everything");

    let out = download().run().await.unwrap();
    assert_eq!(out.resumed, saved.written.covered());
    assert_pattern(&dest, 12 * MIB);
}

#[tokio::test]
async fn replaced_and_truncated_partials_restart_from_zero() {
    let size = 6 * MIB;
    let srv =
        QuirkServer::start(size, Quirks { conn_rate: Some(2_000_000), ..Quirks::default() }).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("file.bin");
    let part = part_path(&dest);
    let journal = Arc::new(MemoryJournal::default());
    let download = || {
        let source = Arc::new(HttpSource::new(&srv.url(), HttpConfig::default()).unwrap());
        Download::new(source, Target::Directory(dir.path().to_owned()))
            .journal(journal.clone(), "a")
            .options(slow_resumable())
    };
    let (progress, mut rx) = tokio::sync::watch::channel(haul_engine::Progress::default());
    let stopped = download()
        .progress(progress)
        .stop_when(async move {
            let _ = rx.wait_for(|p| p.done >= MIB).await;
        })
        .run()
        .await;
    assert!(matches!(stopped, Err(haul_engine::Error::Stopped)));
    let checkpoint = journal.load("a").unwrap().unwrap();
    assert!(checkpoint.synced.covered() >= MIB);

    let original = dir.path().join("original-part");
    std::fs::rename(&part, &original).unwrap();
    std::fs::File::create(&part).unwrap().set_len(size).unwrap();
    let fresh = download().run().await.unwrap();
    let other = dir.path().join("file (1).bin");
    assert_eq!(fresh.path.as_deref(), Some(other.as_path()));
    assert_eq!(fresh.resumed, 0);
    assert_pattern(&other, size);
    assert!(std::fs::read(&part).unwrap().iter().all(|&b| b == 0));

    std::fs::remove_file(&part).unwrap();
    std::fs::rename(&original, &part).unwrap();
    std::fs::File::options().write(true).open(&part).unwrap().set_len(1).unwrap();
    journal.save("a", &checkpoint).unwrap();
    let fresh = download().run().await.unwrap();
    assert_eq!(fresh.resumed, 0);
    assert_pattern(&dest, size);
}

#[tokio::test]
async fn an_exact_output_can_retry_a_late_collision_without_refetching() {
    let size = 3 * MIB;
    let srv =
        QuirkServer::start(size, Quirks { conn_rate: Some(2_000_000), ..Quirks::default() }).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out.bin");
    let journal = Arc::new(MemoryJournal::default());
    let download = || {
        let source = Arc::new(HttpSource::new(&srv.url(), HttpConfig::default()).unwrap());
        Download::new(source, Target::File(dest.clone()))
            .journal(journal.clone(), "a")
            .options(slow_resumable())
    };
    let (progress, mut rx) = tokio::sync::watch::channel(haul_engine::Progress::default());
    let collision = async {
        let _ = rx.wait_for(|p| p.path.is_some()).await.unwrap();
        std::fs::write(&dest, b"user file").unwrap();
    };
    let (result, ()) = tokio::join!(download().progress(progress).run(), collision);
    assert!(
        matches!(result, Err(haul_engine::Error::Disk(e)) if e.kind() == std::io::ErrorKind::AlreadyExists)
    );
    assert_eq!(std::fs::read(&dest).unwrap(), b"user file");
    std::fs::remove_file(&dest).unwrap();
    let out = download().run().await.unwrap();
    assert_eq!((out.resumed, out.bytes), (size, 0));
    assert_pattern(&dest, size);
}

#[tokio::test]
async fn a_checkpoint_from_an_older_version_cannot_credit_an_unidentified_file() {
    use haul_engine::{Checkpoint, Source};
    use haul_types::{ByteRange, RangeSet};

    let size = MIB;
    let srv = QuirkServer::start(size, Quirks::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out.bin");
    std::fs::File::create(part_path(&dest)).unwrap().set_len(size).unwrap();
    let source = Arc::new(HttpSource::new(&srv.url(), HttpConfig::default()).unwrap());
    let (probe, _) = source.probe().await.unwrap();
    let mut all = RangeSet::new();
    all.insert(ByteRange::up_to(size));
    let legacy = Checkpoint {
        url: probe.url,
        size,
        validator: probe.validator.unwrap(),
        synced: all.clone(),
        written: all,
        boot_id: None,
        file: None,
    };
    let journal = Arc::new(MemoryJournal::default());
    journal.save("a", &legacy).unwrap();
    let out = Download::new(source, Target::File(dest.clone())).journal(journal, "a").run().await.unwrap();
    assert_eq!(out.resumed, 0);
    let saved = std::fs::read(&dest).unwrap();
    assert_eq!(saved.len() as u64, size);
    assert_eq!(pattern::first_mismatch(0, &saved), None);
    assert!(std::fs::read(part_path(&dest)).unwrap().iter().all(|&b| b == 0));
}

#[tokio::test]
async fn speed_test_finds_parallel_capacity() {
    use haul_engine::speedtest::{self, SpeedTestConfig};
    let _timed = TIMED.lock().await;

    let srv = QuirkServer::start(256 * MIB, Quirks { conn_rate: Some(2_000_000), ..Quirks::default() })
        .await
        .unwrap();
    let source = Arc::new(HttpSource::new(&srv.url(), HttpConfig::default()).unwrap());
    let mut cfg = SpeedTestConfig {
        single: Duration::from_millis(1500),
        multi: Duration::from_secs(5),
        ..Default::default()
    };
    cfg.ramp.warm = Duration::from_millis(200);
    cfg.ramp.window = Duration::from_millis(400);
    let report = speedtest::run(source, cfg, None).await.unwrap();

    // The server's limit is 2 MB/s; Windows timers are coarse enough to pace it at about 1.4.
    assert!((1_200_000..2_500_000).contains(&report.single.0), "single {}", report.single);
    assert!(report.multi.0 > 3 * report.single.0, "multi {} vs single {}", report.multi, report.single);
    assert!(report.connections >= 4, "{report:?}");
    assert!(report.idle_latency < Duration::from_millis(100));
    assert!(report.loaded_latency.is_some(), "{report:?}");
}

#[tokio::test]
async fn stop_keeps_buffered_bytes() {
    let srv = QuirkServer::start(32 * MIB, Quirks { conn_rate: Some(2_000_000), ..Quirks::default() })
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    let journal = Arc::new(MemoryJournal::default());
    let source = Arc::new(HttpSource::new(&srv.url(), HttpConfig::default()).unwrap());
    // Large write buffers: most received bytes are still buffered when the stop comes.
    let options = Options { write_buffer: 8 << 20, ..slow_resumable() };
    let (tx, rx) = tokio::sync::watch::channel(haul_engine::Progress::default());
    let stopped = Download::new(source, Target::File(dest.clone()))
        .journal(journal.clone(), "a")
        .options(options)
        .progress(tx)
        .stop_when(tokio::time::sleep(Duration::from_millis(1500)))
        .run()
        .await;
    assert!(matches!(stopped, Err(haul_engine::Error::Stopped)));
    let shown = rx.borrow().done;
    let saved = haul_engine::Journal::load(&*journal, "a").unwrap().unwrap();
    assert!(shown >= MIB, "made progress: {shown}");
    assert!(saved.written.covered() >= shown, "kept {} of {shown} shown", saved.written.covered());
}

#[tokio::test(flavor = "multi_thread")]
async fn global_limit_holds_total_rate() {
    let _timed = TIMED.lock().await;
    let load = Load::watch();
    let srv = QuirkServer::start(4 * MIB, Quirks::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let limiter = haul_engine::Limiter::new(Some(haul_types::Rate(2_000_000)));
    // Sources first: loading the platform's roots takes a while and isn't transfer time.
    let downloads = ["a.bin", "b.bin"].map(|name| {
        let source = Arc::new(HttpSource::new(&srv.url(), HttpConfig::default()).unwrap());
        let options = Options { limiter: limiter.clone(), ..fast_options() };
        Download::new(source, Target::File(dir.path().join(name))).options(options)
    });
    let started = std::time::Instant::now();
    let runs = downloads.map(|download| {
        let (tx, rx) = tokio::sync::watch::channel(haul_engine::Progress::default());
        (tokio::spawn(download.progress(tx).run()), rx)
    });
    for (run, rx) in runs {
        let out = run.await.unwrap().unwrap();
        assert!(out.peak_connections <= Options::default().seed_connections, "{}", out.peak_connections);
        assert_eq!(rx.borrow().protocol, Some("HTTP/1.1"));
        assert_pattern(&out.path.unwrap(), 4 * MIB);
    }
    #[expect(clippy::cast_precision_loss)]
    let rate = (8 * MIB) as f64 / started.elapsed().as_secs_f64();
    // The cap is strict; the floor allows for setup and fsync time, and for the load.
    assert!(rate <= 2e6 * 1.15, "over the limit: {rate:.0} B/s");
    let floor = load.floor(2e6 * 0.6);
    assert!(
        rate >= floor,
        "far under the limit: {rate:.0} B/s (floor {floor:.0} at {:.1}× load)",
        load.stretch()
    );
}

/// Culling switched off, so only the endgame can rescue a tail held by a slow connection.
fn no_culling() -> Options {
    let mut o = fast_options();
    o.policy.cull_ratio = 0.0;
    o.policy.trickle_ratio = 0.0;
    o
}

#[tokio::test]
async fn endgame_races_a_slow_connections_tail() {
    let _timed = TIMED.lock().await;
    let load = Load::watch();
    // The probe's connection (the first) trickles; at 32 kB/s its last piece alone takes ~16 s.
    let quirks = Quirks { slow_conn: Some((0, 32_000)), ..Quirks::default() };
    let srv = QuirkServer::start(8 * MIB, quirks).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    let source = Arc::new(HttpSource::new(&srv.url(), HttpConfig::default()).unwrap());
    let out = Download::new(source, Target::File(dest.clone())).options(no_culling()).run().await.unwrap();
    assert_pattern(&dest, 8 * MIB);
    // Every other connection is unthrottled, so a raced tail ends at once: 8 s, stretched by a
    // busy machine but never to the 16 s an unraced tail takes.
    let allowed = load.allow(Duration::from_secs(8)).min(Duration::from_secs(14));
    assert!(out.elapsed < allowed, "took {:?}, allowed {allowed:?}", out.elapsed);
}

#[tokio::test]
async fn drops_a_trickling_connection_and_moves_its_range() {
    let _timed = TIMED.lock().await;
    let load = Load::watch();
    let quirks = Quirks { conn_rate: Some(2_000_000), slow_conn: Some((0, 20_000)), ..Quirks::default() };
    let srv = QuirkServer::start(24 * MIB, quirks).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    let mut options = no_culling();
    options.policy.trickle_ratio = 0.1;
    options.policy.trickle_after = Duration::from_secs(1);
    options.policy.endgame_after = Duration::from_secs(3600);
    // A trim of the connection count would retire the slowest first and beat the trickle rule
    // to it (moving the range just the same, but not as a cull): hold the count.
    options.adaptive = false;
    options.seed_connections = 6;
    let source = Arc::new(HttpSource::new(&srv.url(), HttpConfig::default()).unwrap());
    let (tx, mut rx) = tokio::sync::watch::channel(haul_engine::Progress::default());
    let culls = tokio::spawn(async move {
        let mut culls = Vec::new();
        while rx.changed().await.is_ok() {
            culls.clone_from(&rx.borrow_and_update().culls);
        }
        culls
    });
    let out = Download::new(source, Target::File(dest.clone())).options(options).progress(tx).run().await;
    let out = out.unwrap();
    assert_pattern(&dest, 24 * MIB);
    let culls = culls.await.unwrap();
    assert_eq!(culls.first().map(|c| c.conn), Some(0), "{culls:?}");
    assert!(culls[0].rate.0 < culls[0].median.0 / 10);
    // Left to finish its range, the slow connection would need minutes.
    let allowed = load.allow(Duration::from_secs(20)).min(Duration::from_mins(1));
    assert!(out.elapsed < allowed, "took {:?}, allowed {allowed:?}", out.elapsed);
}

/// Over HTTP/2 the server may send DATA frames larger than the 16 KiB default, so a body
/// arrives in fewer, larger chunks: each chunk costs a trip through h2, hyper and the engine
/// (bench/RESULTS.md, "Engine CPU per GiB"). The testkit sends its body in 64 KiB pieces.
#[tokio::test]
async fn http2_accepts_large_frames() {
    use haul_engine::{Body as _, Connection as _, Source as _, Span};
    use haul_http::{Http3, Version};

    let srv = QuirkServer::start_tls(4 * MIB, Quirks::default()).await.unwrap();
    let cfg = HttpConfig {
        extra_roots: vec![srv.ca_der().unwrap().to_vec()],
        http3: Http3::Off,
        ..HttpConfig::default()
    };
    let source = HttpSource::new(&srv.url(), cfg).unwrap();
    let mut conn = source.connect().await.unwrap();
    assert_eq!(conn.version(), Version::Http2);
    let mut body = conn.fetch(Span::Whole, None).await.unwrap();
    let (mut total, mut largest) = (0, 0);
    while let Some(chunk) = body.chunk().await.unwrap() {
        total += chunk.len();
        largest = largest.max(chunk.len());
    }
    assert_eq!(total as u64, 4 * MIB);
    assert!(largest > 16 << 10, "largest chunk: {largest} bytes");
}
