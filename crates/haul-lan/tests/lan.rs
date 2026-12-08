#![allow(clippy::unwrap_used)]

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use haul_engine::{
    Body, Connection, Download, DynSource, Mirrors, Options, Source, SourceError, Span, Target, Validator,
};
use haul_http::{HttpConfig, HttpSource};
use haul_lan::{Catalog, Config, Error, Node, Peer, Query, Refusal, Shared};
use haul_testkit::{QuirkServer, Quirks, pattern};
use haul_types::{ByteRange, Checksum, HashAlgo};
use sha2::Digest as _;
use tempfile::TempDir;

const MIB: u64 = 1 << 20;

async fn node(dir: &Path, name: &str) -> Node {
    let mut config = Config::new(name, dir.join(name));
    config.bind = "127.0.0.1:0".parse().unwrap();
    config.discovery = false;
    Node::start(config, Catalog::default()).await.unwrap()
}

async fn paired() -> (TempDir, Node, Node) {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (node(dir.path(), "a").await, node(dir.path(), "b").await);
    let code = a.start_pairing().unwrap();
    b.pair(a.addr(), &code).await.unwrap();
    (dir, a, b)
}

fn pattern_bytes(size: u64) -> Vec<u8> {
    let mut data = vec![0; usize::try_from(size).unwrap()];
    pattern::fill(0, &mut data);
    data
}

fn write_file(dir: &Path, name: &str, data: &[u8]) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, data).unwrap();
    path
}

fn sha256(data: &[u8]) -> Checksum {
    Checksum::from_bytes(HashAlgo::Sha256, &sha2::Sha256::digest(data)).unwrap()
}

fn shared(url: &str, path: PathBuf, size: u64, validator: Option<Validator>, have: u64) -> Shared {
    Shared {
        url: url.into(),
        size,
        validator,
        checksum: None,
        name: Some("file.bin".into()),
        path,
        have: std::iter::once(0..have).collect(),
    }
}

fn options() -> Options {
    let mut o = Options::default();
    o.ramp.warm = Duration::from_millis(200);
    o.ramp.window = Duration::from_millis(400);
    o.policy.min_split = 256 << 10;
    o.seed_connections = 4;
    o.adaptive = false;
    o
}

async fn read_all(body: &mut impl Body) -> Result<Vec<u8>, SourceError> {
    let mut out = Vec::new();
    while let Some(chunk) = body.chunk().await? {
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

async fn origin_validator(url: &str) -> Option<Validator> {
    HttpSource::new(url, HttpConfig::default()).unwrap().probe().await.unwrap().0.validator
}

#[tokio::test]
async fn pairing_pins_both_sides_once() {
    let (dir, a, b) = paired().await;
    let (on_a, on_b) = (a.peers(), b.peers());
    assert_eq!(on_a.len(), 1);
    assert_eq!((on_a[0].fingerprint, on_a[0].name.as_str()), (b.fingerprint(), "b"));
    assert_eq!(on_a[0].addr, Some(b.addr()), "the address it listens on");
    assert_eq!((on_b[0].fingerprint, on_b[0].addr), (a.fingerprint(), Some(a.addr())));

    let c = node(dir.path(), "c").await;
    let late = c.pair(a.addr(), "000000").await;
    assert!(matches!(late, Err(Error::Refused(Refusal::NotPairing))), "{late:?}");

    // Pairings survive a restart.
    let fingerprint = a.fingerprint();
    drop(a);
    let a = node(dir.path(), "a").await;
    assert_eq!(a.fingerprint(), fingerprint);
    assert_eq!(a.peers()[0].fingerprint, b.fingerprint());
}

#[tokio::test]
async fn wrong_codes_close_the_window() {
    let dir = tempfile::tempdir().unwrap();
    let (a, c) = (node(dir.path(), "a").await, node(dir.path(), "c").await);
    let code = a.start_pairing().unwrap();
    let wrong = format!("{}{}", (code.as_bytes()[0] - b'0' + 1) % 10, &code[1..]);
    for _ in 0..3 {
        let result = c.pair(a.addr(), &wrong).await;
        assert!(matches!(result, Err(Error::Refused(Refusal::WrongCode))), "{result:?}");
    }
    let result = c.pair(a.addr(), &code).await;
    assert!(matches!(result, Err(Error::Refused(Refusal::NotPairing))), "{result:?}");
    assert!(a.peers().is_empty() && c.peers().is_empty());

    let code = a.start_pairing().unwrap();
    a.stop_pairing();
    assert!(matches!(c.pair(a.addr(), &code).await, Err(Error::Refused(Refusal::NotPairing))));
}

#[tokio::test]
async fn nothing_is_served_without_pairing() {
    let (dir, a, b) = paired().await;
    let data = pattern_bytes(MIB);
    let path = write_file(dir.path(), "f.bin", &data);
    let url = "https://example.com/f.bin";
    a.catalog().share(shared(url, path, MIB, Some(Validator::ETag("\"1\"".into())), MIB));
    let query = Query {
        url: url.into(),
        size: Some(MIB),
        validator: Some(Validator::ETag("\"1\"".into())),
        checksum: None,
    };
    let a_peer = Peer { fingerprint: a.fingerprint(), name: "a".into(), addr: Some(a.addr()) };

    assert!(b.ask(&a_peer, &query).await.unwrap().is_some());
    let c = node(dir.path(), "c").await;
    let stranger = c.ask(&a_peer, &query).await;
    assert!(matches!(stranger, Err(Error::Refused(Refusal::NotPaired))), "{stranger:?}");
    assert!(c.sources(&query).await.is_empty());

    // Someone else at a paired peer's address fails the pinned certificate.
    let impostor = Peer { addr: Some(c.addr()), ..a_peer.clone() };
    assert!(matches!(b.ask(&impostor, &query).await, Err(Error::Io(_))));

    assert!(a.unpair(b.fingerprint()).unwrap());
    let unpaired = b.ask(&a_peer, &query).await;
    assert!(matches!(unpaired, Err(Error::Refused(Refusal::NotPaired))), "{unpaired:?}");
}

#[tokio::test]
async fn downloads_from_a_peer_alongside_the_origin() {
    let size = 8 * MIB;
    let origin =
        QuirkServer::start(size, Quirks { conn_rate: Some(2_000_000), ..Quirks::default() }).await.unwrap();
    let validator = origin_validator(&origin.url()).await;
    assert!(validator.is_some());
    let (dir, a, b) = paired().await;
    let data = pattern_bytes(size);
    let path = write_file(dir.path(), "copy.bin", &data);
    a.catalog().share(shared(&origin.url(), path, size, validator.clone(), size));

    let query = Query { url: origin.url(), size: Some(size), validator, checksum: None };
    let peers = b.sources(&query).await;
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].0, "lan://a");
    let origin_source = DynSource::new(HttpSource::new(&origin.url(), HttpConfig::default()).unwrap());
    let mirrors = Arc::new(Mirrors::new(std::iter::once((origin.url(), origin_source)).chain(peers)));
    let dest = dir.path().join("out.bin");
    Download::new(Arc::clone(&mirrors), Target::File(dest.clone()))
        .options(options())
        .checksum(Some(sha256(&data)))
        .run()
        .await
        .unwrap();
    assert!(std::fs::read(&dest).unwrap() == data);
    assert!(mirrors.status().iter().all(|m| m.alive), "{:?}", mirrors.status());
    assert!(a.served() > size / 2, "the unthrottled peer carried most of it: {}", a.served());
}

#[tokio::test]
async fn a_peer_serving_other_bytes_is_dropped() {
    let size = 4 * MIB;
    let origin = QuirkServer::start(size, Quirks::default()).await.unwrap();
    let validator = origin_validator(&origin.url()).await;
    let (dir, a, b) = paired().await;
    let mut tampered = pattern_bytes(size);
    for byte in &mut tampered {
        *byte = byte.wrapping_add(1);
    }
    let path = write_file(dir.path(), "bad.bin", &tampered);
    a.catalog().share(shared(&origin.url(), path, size, validator.clone(), size));

    let peers = b.sources(&Query { url: origin.url(), size: Some(size), validator, checksum: None }).await;
    let origin_source = DynSource::new(HttpSource::new(&origin.url(), HttpConfig::default()).unwrap());
    let mirrors = Arc::new(Mirrors::new(std::iter::once((origin.url(), origin_source)).chain(peers)));
    let dest = dir.path().join("out.bin");
    Download::new(Arc::clone(&mirrors), Target::File(dest.clone())).options(options()).run().await.unwrap();
    assert!(std::fs::read(&dest).unwrap() == pattern_bytes(size));
    let peer = &mirrors.status()[1];
    assert_eq!(peer.dropped.as_deref(), Some("serves different content"), "{peer:?}");
}

#[tokio::test]
async fn a_partial_copy_serves_what_it_has() {
    let size = 2 * MIB;
    let half = MIB;
    let (dir, a, b) = paired().await;
    let data = pattern_bytes(size);
    let path = write_file(dir.path(), "part.bin", &data[..usize::try_from(half).unwrap()]);
    let checksum = sha256(&data);
    let id = a.catalog().share(Shared {
        checksum: Some(checksum.clone()),
        ..shared("https://elsewhere.example/x", path.clone(), size, None, half)
    });

    let query = Query { url: "https://other.example/y".into(), checksum: Some(checksum), ..Query::default() };
    let peers = b.sources(&query).await;
    assert_eq!(peers.len(), 1, "matched by hash alone");
    let source = &peers[0].1;
    let (probe, mut conn) = source.probe().await.unwrap();
    assert_eq!((probe.size, probe.ranges), (Some(size), true));
    let range = |start, end| Span::Range(ByteRange::new(start, end).unwrap());

    let mut body = conn.fetch(range(0, 300_000), None).await.unwrap();
    assert!(read_all(&mut body).await.unwrap() == data[..300_000]);
    let mut body = conn.fetch(range(half - 10, half + 10), None).await.unwrap();
    assert_eq!(
        read_all(&mut body).await.unwrap(),
        data[usize::try_from(half - 10).unwrap()..usize::try_from(half).unwrap()]
    );
    assert!(matches!(conn.fetch(range(half + 1, half + 100), None).await, Err(SourceError::Truncated)));
    let other = Validator::ETag("\"other\"".into());
    assert!(matches!(conn.fetch(range(0, 10), Some(&other)).await, Err(SourceError::Changed)));

    std::fs::write(&path, &data).unwrap();
    a.catalog().complete(id, path);
    let mut body = conn.fetch(Span::Whole, None).await.unwrap();
    assert!(read_all(&mut body).await.unwrap() == data);
    a.catalog().remove(id);
    assert!(matches!(conn.fetch(range(0, 10), None).await, Err(SourceError::Status(404))));
}

/// Needs multicast on the machine's interfaces.
#[tokio::test]
async fn instances_find_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let start = |name: &'static str| {
        let config = Config::new(name, dir.path().join(name));
        Node::start(config, Catalog::default())
    };
    let (a, b) = (start("desk").await.unwrap(), start("laptop").await.unwrap());
    for _ in 0..100 {
        let (on_a, on_b) = (a.discovered(), b.discovered());
        if on_a.iter().any(|f| f.fingerprint == b.fingerprint())
            && on_b.iter().any(|f| f.fingerprint == a.fingerprint())
        {
            let laptop = on_a.iter().find(|f| f.fingerprint == b.fingerprint()).unwrap();
            assert_eq!(laptop.name, "laptop");
            assert!(laptop.addrs.iter().all(|addr| addr.port() == b.addr().port()));
            assert_ne!(laptop.addrs, []);
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("not found: {:?} / {:?}", a.discovered(), b.discovered());
}
