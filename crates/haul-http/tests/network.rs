#![allow(clippy::unwrap_used)]

use std::{path::Path, sync::Arc, time::Duration};

use haul_engine::{
    Download, DynSource, Error, Mirrors, Options, Outcome, Pieces, SourceError, Target, part_path,
};
use haul_http::{HttpConfig, HttpSource, Proxy};
use haul_testkit::{Login, Proxy as TestProxy, QuirkServer, Quirks, Scheme, pattern};
use haul_types::{Checksum, Credentials, HashAlgo};
use sha2::Digest as _;

const MIB: u64 = 1 << 20;

fn options() -> Options {
    let mut o = Options::default();
    o.ramp.warm = Duration::from_millis(200);
    o.ramp.window = Duration::from_millis(400);
    o.policy.min_split = 256 << 10;
    o.seed_connections = 4;
    o.adaptive = false;
    o
}

fn sha256(size: u64) -> Checksum {
    let mut data = vec![0; usize::try_from(size).unwrap()];
    pattern::fill(0, &mut data);
    Checksum::from_bytes(HashAlgo::Sha256, &sha2::Sha256::digest(&data)).unwrap()
}

fn assert_pattern(path: &Path, size: u64) {
    let data = std::fs::read(path).unwrap();
    assert_eq!(data.len() as u64, size);
    assert_eq!(pattern::first_mismatch(0, &data), None);
    assert!(!part_path(path).exists());
}

fn http(url: &str, cfg: HttpConfig) -> DynSource {
    DynSource::new(HttpSource::new(url, cfg).unwrap())
}

async fn fetch_mirrors(mirrors: Mirrors, dest: &Path, checksum: Option<Checksum>) -> Result<Outcome, Error> {
    Download::new(Arc::new(mirrors), Target::File(dest.to_owned()))
        .options(options())
        .checksum(checksum)
        .run()
        .await
}

async fn fetch(
    url: &str,
    cfg: HttpConfig,
    dest: &Path,
    checksum: Option<Checksum>,
) -> Result<Outcome, Error> {
    let source = Arc::new(HttpSource::new(url, cfg).unwrap());
    Download::new(source, Target::File(dest.to_owned())).options(options()).checksum(checksum).run().await
}

#[tokio::test]
async fn spreads_connections_across_mirrors() {
    let quirks = Quirks { conn_rate: Some(4_000_000), ..Quirks::default() };
    let a = QuirkServer::start(8 * MIB, quirks.clone()).await.unwrap();
    let b = QuirkServer::start(8 * MIB, quirks).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    let mirrors = Mirrors::new([
        (a.url(), http(&a.url(), HttpConfig::default())),
        (b.url(), http(&b.url(), HttpConfig::default())),
    ]);
    fetch_mirrors(mirrors, &dest, Some(sha256(8 * MIB))).await.unwrap();
    assert_pattern(&dest, 8 * MIB);
    assert!(a.stats().connections >= 2 && b.stats().connections >= 2, "{:?} {:?}", a.stats(), b.stats());
}

#[tokio::test]
async fn drops_a_mirror_serving_other_bytes() {
    let good = QuirkServer::start(4 * MIB, Quirks::default()).await.unwrap();
    let bad =
        QuirkServer::start(4 * MIB, Quirks { different_content: true, ..Quirks::default() }).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    let mirrors = Arc::new(Mirrors::new([
        (good.url(), http(&good.url(), HttpConfig::default())),
        (bad.url(), http(&bad.url(), HttpConfig::default())),
    ]));
    let run = Download::new(Arc::clone(&mirrors), Target::File(dest.clone())).options(options());
    run.run().await.unwrap();
    assert_pattern(&dest, 4 * MIB);
    let status = mirrors.status();
    assert!(status[0].alive);
    assert_eq!(status[1].dropped.as_deref(), Some("serves different content"));
}

#[tokio::test]
async fn majority_wins_even_against_the_first_mirror() {
    let bad =
        QuirkServer::start(2 * MIB, Quirks { different_content: true, ..Quirks::default() }).await.unwrap();
    let good: Vec<_> = [
        QuirkServer::start(2 * MIB, Quirks::default()).await.unwrap(),
        QuirkServer::start(2 * MIB, Quirks::default()).await.unwrap(),
    ]
    .into();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    let mut sources = vec![(bad.url(), http(&bad.url(), HttpConfig::default()))];
    sources.extend(good.iter().map(|s| (s.url(), http(&s.url(), HttpConfig::default()))));
    let mirrors = Arc::new(Mirrors::new(sources));
    Download::new(Arc::clone(&mirrors), Target::File(dest.clone())).options(options()).run().await.unwrap();
    assert_pattern(&dest, 2 * MIB);
    assert!(!mirrors.status()[0].alive);
}

#[tokio::test]
async fn survives_dead_and_mismatched_mirrors() {
    let good = QuirkServer::start(4 * MIB, Quirks { conn_rate: Some(2_000_000), ..Quirks::default() })
        .await
        .unwrap();
    let smaller = QuirkServer::start(3 * MIB, Quirks::default()).await.unwrap();
    // A server that resets every response early.
    let flaky = QuirkServer::start(4 * MIB, Quirks { reset_after: Some(64 << 10), ..Quirks::default() })
        .await
        .unwrap();
    let dead = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}/file.bin", listener.local_addr().unwrap())
    };
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    let urls = [dead, good.url(), smaller.url(), flaky.url()];
    let mirrors = Arc::new(Mirrors::new(urls.iter().map(|u| (u.clone(), http(u, HttpConfig::default())))));
    let mut opts = options();
    opts.max_failures = 40;
    Download::new(Arc::clone(&mirrors), Target::File(dest.clone())).options(opts).run().await.unwrap();
    assert_pattern(&dest, 4 * MIB);
    let status = mirrors.status();
    assert!(!status[0].alive && status[1].alive && !status[2].alive, "{status:?}");
}

#[tokio::test]
async fn verifies_checksums() {
    let srv = QuirkServer::start(3 * MIB, Quirks::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    let out = fetch(&srv.url(), HttpConfig::default(), &dest, Some(sha256(3 * MIB))).await.unwrap();
    assert_eq!(out.verified, Some(sha256(3 * MIB)));
    assert_pattern(&dest, 3 * MIB);

    let wrong = Checksum::new(HashAlgo::Sha256, &"0".repeat(64)).unwrap();
    let dest = dir.path().join("b.bin");
    let err = fetch(&srv.url(), HttpConfig::default(), &dest, Some(wrong)).await.unwrap_err();
    assert!(matches!(err, Error::ChecksumMismatch), "{err}");
    assert!(!dest.exists());
}

#[tokio::test]
async fn verifies_a_single_stream() {
    let srv = QuirkServer::start(MIB, Quirks { ignore_ranges: true, ..Quirks::default() }).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let out =
        fetch(&srv.url(), HttpConfig::default(), &dir.path().join("a"), Some(sha256(MIB))).await.unwrap();
    assert!(out.verified.is_some());
    let md5 = Checksum::new(HashAlgo::Md5, &"0".repeat(32)).unwrap();
    let err = fetch(&srv.url(), HttpConfig::default(), &dir.path().join("b"), Some(md5)).await.unwrap_err();
    assert!(matches!(err, Error::ChecksumMismatch), "{err}");
}

#[tokio::test]
async fn uses_the_servers_repr_digest() {
    use base64::Engine as _;
    let sum = sha256(2 * MIB);
    let bytes: Vec<u8> =
        (0..32).map(|i| u8::from_str_radix(&sum.hex[i * 2..i * 2 + 2], 16).unwrap()).collect();
    let header = format!("sha-256=:{}:", base64::engine::general_purpose::STANDARD.encode(bytes));
    let quirks = Quirks { headers: vec![("Repr-Digest".into(), header)], ..Quirks::default() };
    let srv = QuirkServer::start(2 * MIB, quirks.clone()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let out = fetch(&srv.url(), HttpConfig::default(), &dir.path().join("a"), None).await.unwrap();
    assert_eq!(out.verified, Some(sum));

    // A server whose bytes don't match its own digest.
    let liar = QuirkServer::start(2 * MIB, Quirks { different_content: true, ..quirks }).await.unwrap();
    let err = fetch(&liar.url(), HttpConfig::default(), &dir.path().join("b"), None).await.unwrap_err();
    assert!(matches!(err, Error::ChecksumMismatch), "{err}");
}

#[tokio::test]
async fn logs_in_with_basic_and_digest() {
    for scheme in [Scheme::Basic, Scheme::Digest] {
        let quirks = Quirks { login: Some(Login::new(scheme, "ann", "s3cret")), ..Quirks::default() };
        let srv = QuirkServer::start(2 * MIB, quirks).await.unwrap();
        let dir = tempfile::tempdir().unwrap();

        let err = fetch(&srv.url(), HttpConfig::default(), &dir.path().join("none"), None).await.unwrap_err();
        assert!(matches!(err, Error::Source(SourceError::Status(401))), "{scheme:?}: {err}");

        let wrong =
            HttpConfig { credentials: Some(Credentials::new("ann", "nope")), ..HttpConfig::default() };
        let err = fetch(&srv.url(), wrong, &dir.path().join("wrong"), None).await.unwrap_err();
        assert!(matches!(err, Error::Source(SourceError::Status(401))), "{scheme:?}: {err}");

        let cfg =
            HttpConfig { credentials: Some(Credentials::new("ann", "s3cret")), ..HttpConfig::default() };
        let dest = dir.path().join("cfg.bin");
        fetch(&srv.url(), cfg, &dest, None).await.unwrap();
        assert_pattern(&dest, 2 * MIB);

        let in_url = srv.url().replace("http://", "http://ann:s3cret@");
        let dest = dir.path().join("url.bin");
        fetch(&in_url, HttpConfig::default(), &dest, None).await.unwrap();
        assert_pattern(&dest, 2 * MIB);
    }
}

#[tokio::test]
async fn through_an_http_proxy() {
    let srv = QuirkServer::start(2 * MIB, Quirks::default()).await.unwrap();
    let proxy = TestProxy::http(Some(("p", "q"))).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cfg =
        HttpConfig { proxy: Proxy::Url(format!("http://p:q@{}", proxy.addr())), ..HttpConfig::default() };
    let dest = dir.path().join("a.bin");
    fetch(&srv.url(), cfg, &dest, None).await.unwrap();
    assert_pattern(&dest, 2 * MIB);
    let stats = proxy.stats();
    assert!(stats.forwarded >= 1 && stats.tunnels == 0, "{stats:?}");

    let anonymous =
        HttpConfig { proxy: Proxy::Url(format!("http://{}", proxy.addr())), ..HttpConfig::default() };
    assert!(fetch(&srv.url(), anonymous, &dir.path().join("b.bin"), None).await.is_err());
}

#[tokio::test]
async fn tunnels_https_through_connect() {
    let srv = QuirkServer::start_tls(2 * MIB, Quirks::default()).await.unwrap();
    let proxy = TestProxy::http(None).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cfg = HttpConfig {
        proxy: Proxy::Url(format!("http://{}", proxy.addr())),
        extra_roots: vec![srv.ca_der().unwrap().to_vec()],
        ..HttpConfig::default()
    };
    let dest = dir.path().join("a.bin");
    let out = fetch(&srv.url(), cfg, &dest, None).await.unwrap();
    assert_pattern(&dest, 2 * MIB);
    assert!(proxy.stats().tunnels >= 1, "{:?}", proxy.stats());
    assert_eq!(out.probe.size, Some(2 * MIB));
}

#[tokio::test]
async fn through_socks5() {
    let srv = QuirkServer::start(2 * MIB, Quirks::default()).await.unwrap();
    let tls = QuirkServer::start_tls(MIB, Quirks::default()).await.unwrap();
    let proxy = TestProxy::socks5(Some(("u", "pw"))).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    for scheme in ["socks5", "socks5h"] {
        let cfg = HttpConfig {
            proxy: Proxy::Url(format!("{scheme}://u:pw@{}", proxy.addr())),
            extra_roots: vec![tls.ca_der().unwrap().to_vec()],
            ..HttpConfig::default()
        };
        let dest = dir.path().join(format!("{scheme}.bin"));
        fetch(&srv.url(), cfg.clone(), &dest, None).await.unwrap();
        assert_pattern(&dest, 2 * MIB);
        if scheme == "socks5h" {
            // The proxy resolves `localhost`, and TLS still checks the certificate end to end.
            let dest = dir.path().join("tls.bin");
            fetch(&tls.url(), cfg, &dest, None).await.unwrap();
            assert_pattern(&dest, MIB);
        }
    }
    let stats = proxy.stats();
    assert!(stats.targets.iter().any(|t| t.starts_with("localhost:")), "{stats:?}");
    assert!(stats.targets.iter().any(|t| t.starts_with("127.0.0.1:")), "{stats:?}");

    let wrong =
        HttpConfig { proxy: Proxy::Url(format!("socks5://u:bad@{}", proxy.addr())), ..HttpConfig::default() };
    assert!(fetch(&srv.url(), wrong, &dir.path().join("x.bin"), None).await.is_err());
}

#[tokio::test]
async fn pac_fails_over_to_the_next_proxy_and_remembers_dead_ones() {
    let tls = QuirkServer::start_tls(MIB, Quirks::default()).await.unwrap();
    let plain = QuirkServer::start(MIB, Quirks::default()).await.unwrap();
    // Nothing listens there any more: connections are refused.
    let refused = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let failing = TestProxy::failing().await.unwrap();
    let silent = TestProxy::silent().await.unwrap();
    let good = TestProxy::http(None).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let pac = dir.path().join("proxy.pac");
    let answer = format!(
        "PROXY {refused}; PROXY {}; PROXY {}; PROXY {}; DIRECT",
        failing.addr(),
        silent.addr(),
        good.addr()
    );
    std::fs::write(&pac, format!("function FindProxyForURL(url, host) {{ return \"{answer}\"; }}")).unwrap();
    let cfg = HttpConfig {
        proxy: Proxy::Pac(pac.display().to_string()),
        extra_roots: vec![tls.ca_der().unwrap().to_vec()],
        connect_timeout: Duration::from_secs(1),
        ..HttpConfig::default()
    };
    let dest = dir.path().join("a.bin");
    fetch(&tls.url(), cfg.clone(), &dest, None).await.unwrap();
    assert_pattern(&dest, MIB);
    assert!(good.stats().tunnels >= 1, "{:?}", good.stats());
    let (failed, hung) = (failing.stats(), silent.stats());
    assert!(
        failed.connections >= 1 && failed.targets.iter().all(|t| t.starts_with("localhost:")),
        "{failed:?}"
    );
    assert!(hung.connections >= 1, "{hung:?}");

    // Later downloads go straight to the proxy that works, over CONNECT or forwarding.
    let dest = dir.path().join("b.bin");
    fetch(&tls.url(), cfg.clone(), &dest, None).await.unwrap();
    assert_pattern(&dest, MIB);
    let after_b = (good.stats(), failing.stats(), silent.stats());
    let dest = dir.path().join("c.bin");
    fetch(&plain.url(), cfg, &dest, None).await.unwrap();
    assert_pattern(&dest, MIB);
    assert!(
        good.stats().forwarded >= 1,
        "good {:?}, failing {:?}, silent {:?}; after the second download {after_b:?}; first {failed:?} {hung:?}; {} {} {answer}",
        good.stats(),
        failing.stats(),
        silent.stats(),
        tls.url(),
        plain.url()
    );
    assert_eq!(failing.stats().connections, failed.connections, "skipped while down");
    assert_eq!(silent.stats().connections, hung.connections, "skipped while down");
}

#[tokio::test]
async fn per_host_proxy_overrides() {
    let srv = QuirkServer::start(MIB, Quirks::default()).await.unwrap();
    let proxy = TestProxy::http(None).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cfg = HttpConfig {
        proxy: Proxy::Url(format!("http://{}", proxy.addr())),
        host_proxies: vec![("127.0.0.1".into(), Proxy::None)],
        ..HttpConfig::default()
    };
    fetch(&srv.url(), cfg, &dir.path().join("a.bin"), None).await.unwrap();
    assert_eq!(proxy.stats().connections, 0);
}

#[tokio::test]
async fn piece_hashes_catch_a_mirror_with_a_damaged_copy() {
    const PIECE: u64 = 256 << 10;
    let size = 4 * MIB;
    // Damaged away from the middle, where mirrors are compared before the download.
    let bad =
        QuirkServer::start(size, Quirks { corrupt: Some((0, MIB)), ..Quirks::default() }).await.unwrap();
    let good = QuirkServer::start(size, Quirks::default()).await.unwrap();
    let mut data = vec![0; usize::try_from(size).unwrap()];
    pattern::fill(0, &mut data);
    let hashes = data
        .chunks(usize::try_from(PIECE).unwrap())
        .map(|piece| Checksum::from_bytes(HashAlgo::Sha256, &sha2::Sha256::digest(piece)).unwrap())
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    let mirrors = Arc::new(Mirrors::new([
        (bad.url(), http(&bad.url(), HttpConfig::default())),
        (good.url(), http(&good.url(), HttpConfig::default())),
    ]));
    Download::new(Arc::clone(&mirrors), Target::File(dest.clone()))
        .options(options())
        .pieces(Some(Pieces { length: PIECE, hashes }))
        .run()
        .await
        .unwrap();
    assert_pattern(&dest, size);
    let status = mirrors.status();
    assert!(status[0].dropped.as_deref().is_some_and(|d| d.contains("failed verification")), "{status:?}");
    assert!(status[1].alive);
}
