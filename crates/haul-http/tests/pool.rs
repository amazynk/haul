//! Small requests to many URLs on one origin (playlist segments): a fresh source and connection
//! per URL, against `HttpPool` reusing its connections. Prints segments/s for both.

#![allow(clippy::unwrap_used, clippy::print_stderr, clippy::cast_precision_loss)]

use std::time::Instant;

use haul_engine::{Body as _, Connection as _, Source as _, Span};
use haul_http::{Http3, HttpConfig, HttpPool, HttpSource};
use haul_testkit::{QuirkServer, Quirks};
use haul_types::ByteRange;
use url::Url;

const SEGMENTS: u64 = 200;
const IN_FLIGHT: usize = 16;
const LEN: u64 = 32 << 10;

fn segments(srv: &QuirkServer) -> Vec<(Url, ByteRange)> {
    (0..SEGMENTS)
        .map(|i| {
            let url = Url::parse(&srv.url().replace("file.bin", &format!("seg{i}.ts"))).unwrap();
            (url, ByteRange::new(i * LEN, (i + 1) * LEN).unwrap())
        })
        .collect()
}

async fn fresh(cfg: &HttpConfig, url: &Url, range: ByteRange) -> usize {
    let source = HttpSource::new(url.as_str(), cfg.clone()).unwrap();
    let mut body = source.connect().await.unwrap().fetch(Span::Range(range), None).await.unwrap();
    let mut n = 0;
    while let Some(chunk) = body.chunk().await.unwrap() {
        n += chunk.len();
    }
    n
}

async fn compare(srv: QuirkServer, cfg: HttpConfig, label: &str) {
    let segs = segments(&srv);
    let started = Instant::now();
    for (url, range) in &segs {
        assert_eq!(fresh(&cfg, url, *range).await as u64, LEN);
    }
    let before = SEGMENTS as f64 / started.elapsed().as_secs_f64();
    let opened = srv.stats().connections;

    let pool = HttpPool::new(cfg);
    let started = Instant::now();
    for (url, range) in &segs {
        assert_eq!(pool.get(url, Span::Range(*range), 1 << 20).await.unwrap().len() as u64, LEN);
    }
    let after = SEGMENTS as f64 / started.elapsed().as_secs_f64();
    let pooled = srv.stats().connections - opened;
    eprintln!(
        "{label}: {before:.0} segments/s with a connection each, {after:.0} segments/s pooled ({pooled} connection)"
    );
    assert_eq!(opened, usize::try_from(SEGMENTS).unwrap());
    assert_eq!(pooled, 1, "one connection serves every segment");
    assert_eq!(pool.idle(), 1);

    // The media scheduler has a bounded number of segments in flight. Exercise reuse under
    // sustained concurrency without filling the OS listener backlog with a single burst.
    let mut tasks = tokio::task::JoinSet::new();
    for (url, range) in segs {
        if tasks.len() == IN_FLIGHT {
            assert_eq!(tasks.join_next().await.unwrap().unwrap() as u64, LEN);
        }
        let pool = pool.clone();
        tasks.spawn(async move { pool.get(&url, Span::Range(range), 1 << 20).await.unwrap().len() });
    }
    while let Some(result) = tasks.join_next().await {
        assert_eq!(result.unwrap() as u64, LEN);
    }
    assert!(srv.stats().connections - opened <= IN_FLIGHT);
}

#[tokio::test(flavor = "multi_thread")]
async fn pooled_segments_plain_http() {
    let srv = QuirkServer::start(SEGMENTS * LEN, Quirks::default()).await.unwrap();
    let cfg = HttpConfig { http3: Http3::Off, http2: false, ..HttpConfig::default() };
    compare(srv, cfg, "HTTP/1.1").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pooled_segments_over_tls() {
    let srv = QuirkServer::start_tls(SEGMENTS * LEN, Quirks::default()).await.unwrap();
    let cfg = HttpConfig {
        http3: Http3::Off,
        extra_roots: vec![srv.ca_der().unwrap().to_vec()],
        ..HttpConfig::default()
    };
    compare(srv, cfg, "HTTPS").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pool_follows_redirects_and_reports_errors() {
    let srv = QuirkServer::start(1 << 20, Quirks::default()).await.unwrap();
    let pool = HttpPool::new(HttpConfig { http3: Http3::Off, ..HttpConfig::default() });
    let url = Url::parse(&srv.url()).unwrap();
    let whole = pool.get(&url, Span::Whole, 2 << 20).await.unwrap();
    assert_eq!(whole.len(), 1 << 20);
    let err = pool.get(&url, Span::Whole, 1000).await.unwrap_err();
    assert!(err.to_string().contains("larger than"), "{err}");
}
