#![allow(clippy::unwrap_used)]

use std::{path::Path, sync::Arc, time::Duration};

use haul_engine::{Connection, Download, Options, Outcome, Source, Span, Target};
use haul_http::{Http3, HttpConfig, HttpSource, Version};
use haul_testkit::{Load, QuirkServer, Quirks, pattern};
use haul_types::ByteRange;

const MIB: u64 = 1 << 20;

fn source(srv: &QuirkServer) -> Arc<HttpSource> {
    let cfg = HttpConfig {
        http3: Http3::Only,
        extra_roots: vec![srv.ca_der().unwrap().to_vec()],
        ..HttpConfig::default()
    };
    Arc::new(HttpSource::new(&srv.url(), cfg).unwrap())
}

fn options() -> Options {
    let mut o = Options::default();
    o.ramp.warm = Duration::from_millis(200);
    o.ramp.window = Duration::from_millis(400);
    o.policy.min_split = 256 << 10;
    o
}

async fn fetch(srv: &QuirkServer, dest: &Path) -> Outcome {
    Download::new(source(srv), Target::File(dest.to_owned())).options(options()).run().await.unwrap()
}

fn assert_pattern(path: &Path, size: u64) {
    let data = std::fs::read(path).unwrap();
    assert_eq!(data.len() as u64, size);
    assert_eq!(pattern::first_mismatch(0, &data), None);
}

#[tokio::test]
async fn speaks_http3() {
    let srv = QuirkServer::start_h3(MIB, Quirks::default()).unwrap();
    let source = source(&srv);
    let (probe, mut conn) = source.probe().await.unwrap();
    assert_eq!(conn.version(), Version::Http3);
    assert_eq!(probe.size, Some(MIB));
    assert!(probe.ranges);
    // Several requests share one QUIC connection.
    for start in [0, 1000, 500_000] {
        let mut body =
            conn.fetch(Span::Range(ByteRange::new(start, start + 10).unwrap()), None).await.unwrap();
        let mut got = Vec::new();
        while let Some(chunk) = haul_engine::Body::chunk(&mut body).await.unwrap() {
            got.extend_from_slice(&chunk);
        }
        assert_eq!(pattern::first_mismatch(start, &got), None);
        assert_eq!(got.len(), 10);
    }
}

#[tokio::test]
async fn downloads_over_several_quic_connections() {
    let srv =
        QuirkServer::start_h3(16 * MIB, Quirks { conn_rate: Some(2_000_000), ..Quirks::default() }).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    let out = fetch(&srv, &dest).await;
    assert_pattern(&dest, 16 * MIB);
    assert!(out.peak_connections >= 4, "peak {}", out.peak_connections);
    assert!(srv.stats().connections >= 4, "{:?}", srv.stats());
}

#[tokio::test]
async fn survives_stream_resets() {
    let srv =
        QuirkServer::start_h3(8 * MIB, Quirks { reset_after: Some(3 * MIB), ..Quirks::default() }).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    fetch(&srv, &dest).await;
    assert_pattern(&dest, 8 * MIB);
}

#[tokio::test]
async fn respects_connection_limit() {
    let quirks = Quirks { conn_rate: Some(2_000_000), max_conns: Some(3), ..Quirks::default() };
    let srv = QuirkServer::start_h3(8 * MIB, quirks).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    let out = fetch(&srv, &dest).await;
    assert_pattern(&dest, 8 * MIB);
    assert_eq!(out.throttle.map(|t| t.status), Some(503));
}

/// The same file over TCP+TLS (advertising HTTP/3) and over QUIC, each at its own speed per
/// connection, downloaded in `Auto` mode. Returns the protocol of the last connection used.
async fn race(tcp_rate: u64, quic_rate: u64) -> Option<&'static str> {
    race_with(Quirks { conn_rate: Some(tcp_rate), ..Quirks::default() }, quic_rate).await.0
}

/// [`race`], with the TCP server's other quirks given. Also returns the bytes served over QUIC.
async fn race_with(tcp: Quirks, quic_rate: u64) -> (Option<&'static str>, u64) {
    let h3 =
        QuirkServer::start_h3(48 * MIB, Quirks { conn_rate: Some(quic_rate), ..Quirks::default() }).unwrap();
    let port = h3.url().split(':').nth(2).unwrap().split('/').next().unwrap().to_owned();
    let quirks = Quirks { headers: vec![("alt-svc".into(), format!("h3=\":{port}\""))], ..tcp };
    let tcp = QuirkServer::start_tls(48 * MIB, quirks).await.unwrap();
    let cfg = HttpConfig {
        http3: Http3::Auto,
        extra_roots: vec![tcp.ca_der().unwrap().to_vec(), h3.ca_der().unwrap().to_vec()],
        ..HttpConfig::default()
    };
    let source = Arc::new(HttpSource::new(&tcp.url(), cfg).unwrap());
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    let (tx, rx) = tokio::sync::watch::channel(haul_engine::Progress::default());
    Download::new(source, Target::File(dest.clone())).options(options()).progress(tx).run().await.unwrap();
    assert_pattern(&dest, 48 * MIB);
    assert!(h3.stats().connections >= 1, "HTTP/3 was tried: {:?}", h3.stats());
    (rx.borrow().protocol, h3.stats().bytes)
}

#[tokio::test]
async fn auto_drops_http3_that_is_slower_than_tcp() {
    assert_ne!(race(4_000_000, 1_000_000).await, Some("HTTP/3"));
}

#[tokio::test]
async fn auto_keeps_http3_that_keeps_up() {
    // At a rate a debug build's QUIC reaches even on a busy machine: what's checked is that equal
    // speeds keep HTTP/3, not how fast QUIC can go.
    assert_eq!(race(1_500_000, 1_500_000).await, Some("HTTP/3"));
}

#[tokio::test]
async fn auto_keeps_http3_when_tcp_is_slow_to_connect() {
    // TCP connects just after QUIC is started as its fallback: QUIC hasn't had time to connect,
    // and that isn't held against it.
    let tcp = Quirks {
        conn_rate: Some(1_500_000),
        handshake_delay: Some(Duration::from_millis(270)),
        ..Quirks::default()
    };
    // Judged by where the bytes came from: this may leave too few TCP connections to compare
    // with, and then one of them can be the last used.
    let (_, over_quic) = race_with(tcp, 1_500_000).await;
    assert!(over_quic > 24 * MIB, "most of the file came over HTTP/3: {over_quic} bytes");
}

#[tokio::test]
async fn auto_does_not_wait_for_a_dead_http3_port() {
    let load = Load::watch();
    let dead = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let quirks = Quirks { headers: vec![("alt-svc".into(), format!("h3=\":{dead}\""))], ..Quirks::default() };
    let tcp = QuirkServer::start_tls(8 * MIB, quirks).await.unwrap();
    let cfg = HttpConfig {
        http3: Http3::Auto,
        extra_roots: vec![tcp.ca_der().unwrap().to_vec()],
        // Trying QUIC first would stall every connection for this long.
        quic_timeout: Duration::from_secs(60),
        ..HttpConfig::default()
    };
    let source = Arc::new(HttpSource::new(&tcp.url(), cfg).unwrap());
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    let out = Download::new(source, Target::File(dest.clone())).options(options()).run().await.unwrap();
    assert_pattern(&dest, 8 * MIB);
    // Never near the 60 s a wait for QUIC would cost.
    let allowed = load.allow(Duration::from_secs(20)).min(Duration::from_secs(50));
    assert!(out.elapsed < allowed, "took {:?}, allowed {allowed:?}", out.elapsed);
}
