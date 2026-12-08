#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use haul_engine::{
    Connection as _, Download, Limiter, MemoryJournal, Options, Source as _, SourceError, Span, Target,
    part_path,
};
use haul_ftp::{FtpConfig, FtpSource};
use haul_testkit::pattern;
use haul_types::{ByteRange, Credentials, Rate, Tunnel, TunnelKind};
use libunftp::ServerBuilder;
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
use tokio::{net::TcpListener, sync::watch};
use unftp_core::auth::{AuthenticationError, Authenticator, Principal};
use unftp_sbe_fs::Filesystem;

const MIB: u64 = 1 << 20;

#[derive(Debug)]
struct Password(&'static str, &'static str);

#[async_trait::async_trait]
impl Authenticator for Password {
    async fn authenticate(
        &self,
        user: &str,
        creds: &unftp_core::auth::Credentials,
    ) -> Result<Principal, AuthenticationError> {
        if user == self.0 && creds.password.as_deref() == Some(self.1) {
            Ok(Principal { username: user.to_owned() })
        } else {
            Err(AuthenticationError::BadPassword)
        }
    }
}

#[derive(Clone, Default)]
struct Setup {
    login: Option<(&'static str, &'static str)>,
    /// PEM certificate chain and key files.
    tls: Option<(PathBuf, PathBuf)>,
}

/// Serves `root` on a fresh localhost port; returns the port.
async fn serve(root: &Path, setup: Setup) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let root = root.to_owned();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let root = root.clone();
            let mut builder = ServerBuilder::new(Box::new(move || Filesystem::new(root.clone()).unwrap()))
                .greeting("test server")
                .passive_ports(40_000..=60_000);
            if let Some((user, password)) = setup.login {
                builder = builder.authenticator(Arc::new(Password(user, password)));
            }
            if let Some((cert, key)) = &setup.tls {
                builder = builder.ftps(cert.clone(), key.clone());
            }
            let server = builder.build().unwrap();
            tokio::spawn(server.service(stream));
        }
    });
    port
}

fn pattern_file(dir: &Path, name: &str, size: u64) {
    let mut data = vec![0; usize::try_from(size).unwrap()];
    pattern::fill(0, &mut data);
    std::fs::write(dir.join(name), data).unwrap();
}

fn assert_pattern(path: &Path, size: u64) {
    let data = std::fs::read(path).unwrap();
    assert_eq!(data.len() as u64, size);
    assert_eq!(pattern::first_mismatch(0, &data), None);
    assert!(!part_path(path).exists());
}

fn options(connections: usize) -> Options {
    let mut o = Options {
        seed_connections: connections,
        max_connections: connections,
        adaptive: false,
        stall_timeout: Duration::from_secs(60),
        ..Options::default()
    };
    o.policy.min_split = 256 << 10;
    o
}

fn config() -> FtpConfig {
    FtpConfig { connect_timeout: Duration::from_secs(60), ..FtpConfig::default() }
}

async fn read_all<B: haul_engine::Body>(body: &mut B) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(chunk) = body.chunk().await.unwrap() {
        out.extend_from_slice(&chunk);
    }
    out
}

#[tokio::test]
async fn whole_file_reuses_the_control_connection() {
    let dir = tempfile::tempdir().unwrap();
    pattern_file(dir.path(), "file.bin", 3 * MIB + 17);
    let port = serve(dir.path(), Setup::default()).await;
    let source = FtpSource::new(&format!("ftp://127.0.0.1:{port}/file.bin"), config()).unwrap();
    let (probe, mut conn) = source.probe().await.unwrap();
    assert_eq!(probe.size, Some(3 * MIB + 17));
    assert!(probe.ranges);
    assert!(probe.validator.is_some());
    assert_eq!(probe.filename.as_deref(), Some("file.bin"));
    assert_eq!(conn.protocol(), Some("FTP"));
    for _ in 0..2 {
        let mut body = conn.fetch(Span::Whole, probe.validator.as_ref()).await.unwrap();
        let data = read_all(&mut body).await;
        assert_eq!(data.len() as u64, 3 * MIB + 17);
        assert_eq!(pattern::first_mismatch(0, &data), None);
    }
}

#[tokio::test]
async fn ranges_abort_and_keep_the_connection() {
    let dir = tempfile::tempdir().unwrap();
    pattern_file(dir.path(), "file.bin", 8 * MIB);
    let port = serve(dir.path(), Setup::default()).await;
    let source = FtpSource::new(&format!("ftp://127.0.0.1:{port}/file.bin"), config()).unwrap();
    let (_, mut conn) = source.probe().await.unwrap();
    // The first range stops mid-file, so the transfer is aborted; the last runs to the end.
    for (start, end) in [(1000, 70_000), (MIB, 2 * MIB + 5), (8 * MIB - 10, 8 * MIB)] {
        let mut body = conn.fetch(Span::Range(ByteRange::new(start, end).unwrap()), None).await.unwrap();
        let data = read_all(&mut body).await;
        assert_eq!(data.len() as u64, end - start);
        assert_eq!(pattern::first_mismatch(start, &data), None);
    }
}

#[tokio::test]
async fn ranged_download_over_several_connections() {
    let dir = tempfile::tempdir().unwrap();
    pattern_file(dir.path(), "big file.bin", 12 * MIB);
    let port = serve(dir.path(), Setup::default()).await;
    let source =
        Arc::new(FtpSource::new(&format!("ftp://127.0.0.1:{port}/big%20file.bin"), config()).unwrap());
    let out_dir = tempfile::tempdir().unwrap();
    let out = Download::new(source, Target::Directory(out_dir.path().to_owned()))
        .options(options(4))
        .run()
        .await
        .unwrap();
    let dest = out_dir.path().join("big file.bin");
    assert_pattern(&dest, 12 * MIB);
    assert_eq!(out.probe.size, Some(12 * MIB));
    assert!(out.peak_connections >= 2, "peak {}", out.peak_connections);
}

#[tokio::test]
async fn resumes_with_rest() {
    let dir = tempfile::tempdir().unwrap();
    pattern_file(dir.path(), "file.bin", 8 * MIB);
    let port = serve(dir.path(), Setup::default()).await;
    let out_dir = tempfile::tempdir().unwrap();
    let dest = out_dir.path().join("file.bin");
    let journal = Arc::new(MemoryJournal::default());
    let url = format!("ftp://127.0.0.1:{port}/file.bin");
    let download = |options: Options| {
        let source = Arc::new(FtpSource::new(&url, config()).unwrap());
        Download::new(source, Target::File(dest.clone())).journal(journal.clone(), "a").options(options)
    };

    let slow = Options {
        limiter: Limiter::new(Some(Rate(2 * MIB))),
        checkpoint_every: Duration::from_millis(100),
        boot_id: Some("test-boot".into()),
        ..options(2)
    };
    let (tx, mut rx) = watch::channel(haul_engine::Progress::default());
    let stopped = download(slow)
        .progress(tx)
        .stop_when(async move {
            let _ = rx.wait_for(|p| p.done >= MIB).await;
        })
        .run()
        .await;
    assert!(matches!(stopped, Err(haul_engine::Error::Stopped)), "{stopped:?}");

    let out = download(Options { boot_id: Some("test-boot".into()), ..options(2) }).run().await.unwrap();
    assert!(out.resumed >= MIB, "resumed only {}", out.resumed);
    assert_eq!(out.resumed + out.bytes, 8 * MIB);
    assert_pattern(&dest, 8 * MIB);
}

#[tokio::test]
async fn login_failures_are_401_and_missing_files_404() {
    let dir = tempfile::tempdir().unwrap();
    pattern_file(dir.path(), "file.bin", 1000);
    let port = serve(dir.path(), Setup { login: Some(("alice", "s3cret")), ..Setup::default() }).await;

    let wrong = FtpSource::new(&format!("ftp://alice:nope@127.0.0.1:{port}/file.bin"), config()).unwrap();
    assert!(matches!(wrong.probe().await, Err(SourceError::Status(401))));
    let anonymous = FtpSource::new(&format!("ftp://127.0.0.1:{port}/file.bin"), config()).unwrap();
    assert!(matches!(anonymous.probe().await, Err(SourceError::Status(401))));

    let cfg = FtpConfig { credentials: Some(Credentials::new("alice", "s3cret")), ..config() };
    let right = FtpSource::new(&format!("ftp://127.0.0.1:{port}/file.bin"), cfg.clone()).unwrap();
    let (probe, mut conn) = right.probe().await.unwrap();
    assert_eq!(probe.size, Some(1000));
    assert_eq!(read_all(&mut conn.fetch(Span::Whole, None).await.unwrap()).await.len(), 1000);

    let missing = FtpSource::new(&format!("ftp://127.0.0.1:{port}/nope.bin"), cfg).unwrap();
    let (probe, mut conn) = missing.probe().await.unwrap();
    assert_eq!(probe.size, None);
    // A refused RETR leaves the control connection usable.
    for _ in 0..2 {
        let refused = refusal(&mut conn).await;
        assert!(matches!(refused, SourceError::Status(404)), "{refused:?}");
    }
}

/// The error a `RETR` ends with, whether the server refuses it at once or after opening the data channel.
async fn refusal(conn: &mut haul_ftp::FtpConn) -> SourceError {
    use haul_engine::Body as _;
    match conn.fetch(Span::Whole, None).await {
        Err(e) => e,
        Ok(mut body) => loop {
            match body.chunk().await {
                Ok(Some(_)) => {}
                Ok(None) => panic!("a missing file was served"),
                Err(e) => break e,
            }
        },
    }
}

/// A CA certificate (DER) and PEM files for a `localhost` certificate it signed.
fn certificates(dir: &Path) -> (Vec<u8>, PathBuf, PathBuf) {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    // Windows finds an issuer by name, so the CA must not share the leaf's default one.
    ca_params.distinguished_name.push(DnType::CommonName, "Haul test CA");
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca_params, ca_key);
    let key = KeyPair::generate().unwrap();
    let leaf =
        CertificateParams::new(vec!["localhost".to_owned()]).unwrap().signed_by(&key, &issuer).unwrap();
    let (cert_file, key_file) = (dir.join("cert.pem"), dir.join("key.pem"));
    std::fs::write(&cert_file, leaf.pem()).unwrap();
    std::fs::write(&key_file, key.serialize_pem()).unwrap();
    (ca.der().to_vec(), cert_file, key_file)
}

#[tokio::test]
async fn ftps_with_explicit_tls() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let certs = tempfile::tempdir().unwrap();
    pattern_file(dir.path(), "file.bin", 6 * MIB);
    let (ca, cert, key) = certificates(certs.path());
    let port = serve(dir.path(), Setup { tls: Some((cert, key)), ..Setup::default() }).await;
    let url = format!("ftps://localhost:{port}/file.bin");

    let untrusted = FtpSource::new(&url, config()).unwrap();
    assert!(untrusted.probe().await.is_err());

    let cfg = FtpConfig { extra_roots: vec![ca], ..config() };
    let source = Arc::new(FtpSource::new(&url, cfg).unwrap());
    let out_dir = tempfile::tempdir().unwrap();
    let dest = out_dir.path().join("file.bin");
    let (tx, rx) = watch::channel(haul_engine::Progress::default());
    Download::new(source, Target::File(dest.clone())).options(options(3)).progress(tx).run().await.unwrap();
    assert_pattern(&dest, 6 * MIB);
    assert_eq!(rx.borrow().protocol, Some("FTPS"));
}

#[tokio::test]
async fn control_and_data_go_through_the_proxy() {
    let dir = tempfile::tempdir().unwrap();
    pattern_file(dir.path(), "file.bin", 6 * MIB);
    let port = serve(dir.path(), Setup::default()).await;
    let http = haul_testkit::Proxy::http(Some(("u", "p"))).await.unwrap();
    let socks = haul_testkit::Proxy::socks5(None).await.unwrap();
    let via = |kind, proxy: &haul_testkit::Proxy, login| Tunnel {
        kind,
        host: "127.0.0.1".into(),
        port: proxy.addr().port(),
        login,
    };
    let tunnels = [
        via(TunnelKind::HttpConnect, &http, Some(Credentials::new("u", "p"))),
        via(TunnelKind::Socks5 { remote_dns: false }, &socks, None),
        via(TunnelKind::Socks5 { remote_dns: true }, &socks, None),
    ];
    for tunnel in tunnels {
        let cfg = FtpConfig { proxy: Some(tunnel), ..config() };
        let source = Arc::new(FtpSource::new(&format!("ftp://localhost:{port}/file.bin"), cfg).unwrap());
        let out_dir = tempfile::tempdir().unwrap();
        let dest = out_dir.path().join("file.bin");
        Download::new(source, Target::File(dest.clone())).options(options(2)).run().await.unwrap();
        assert_pattern(&dest, 6 * MIB);
    }
    for proxy in [&http, &socks] {
        let stats = proxy.stats();
        // At least a control and a data connection each.
        assert!(stats.tunnels >= 2, "{stats:?}");
        assert!(
            stats.targets.iter().all(|t| t.starts_with("localhost:")
                || t.parse::<std::net::SocketAddr>().is_ok_and(|a| a.ip().is_loopback())),
            "{stats:?}"
        );
    }
}
