//! Minimal forward proxies for tests: HTTP (`CONNECT` tunnels and absolute-form requests) and
//! SOCKS5 (no auth or user/password). Each stops on drop.

use std::{
    io,
    net::SocketAddr,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
};

use base64::Engine as _;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

/// Connects to `target` (`host:port`), IPv4 first: the test servers listen on 127.0.0.1, and
/// Windows takes two seconds to give up on `[::1]`.
async fn upstream(target: &str) -> io::Result<TcpStream> {
    let mut addresses: Vec<SocketAddr> = tokio::net::lookup_host(target).await?.collect();
    addresses.sort_by_key(SocketAddr::is_ipv6);
    TcpStream::connect(&addresses[..]).await
}

#[derive(Debug, Default)]
struct Seen {
    connections: AtomicUsize,
    /// Destinations asked for, as `host:port`.
    targets: Mutex<Vec<String>>,
    tunnels: AtomicUsize,
    forwarded: AtomicUsize,
}

/// What a proxy has handled so far.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyStats {
    pub connections: usize,
    /// `CONNECT` tunnels (HTTP) or SOCKS connects.
    pub tunnels: usize,
    /// Absolute-form requests forwarded by the HTTP proxy.
    pub forwarded: usize,
    pub targets: Vec<String>,
}

#[derive(Debug)]
pub struct Proxy {
    addr: SocketAddr,
    seen: Arc<Seen>,
    task: JoinHandle<()>,
}

impl Proxy {
    /// An HTTP proxy; with `login`, clients must send it as `Proxy-Authorization: Basic`.
    pub async fn http(login: Option<(&str, &str)>) -> io::Result<Self> {
        let login = login.map(|(u, p)| {
            format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}")))
        });
        Self::start(move |tcp, seen| {
            let login = login.clone();
            async move { http_session(tcp, &seen, login.as_deref()).await }
        })
        .await
    }

    /// A SOCKS5 proxy; with `login`, clients must authenticate with it.
    pub async fn socks5(login: Option<(&str, &str)>) -> io::Result<Self> {
        let login = login.map(|(u, p)| (u.to_owned(), p.to_owned()));
        Self::start(move |tcp, seen| {
            let login = login.clone();
            async move { socks_session(tcp, &seen, login.as_ref()).await }
        })
        .await
    }

    /// A broken HTTP proxy: it accepts connections but answers every request, `CONNECT`
    /// included, with `502 Bad Gateway`.
    pub async fn failing() -> io::Result<Self> {
        Self::start(|mut tcp, seen| async move {
            let head = read_head(&mut tcp).await?;
            let text = String::from_utf8_lossy(&head).into_owned();
            if let Some(target) = text.split(' ').nth(1) {
                seen.target(target);
            }
            tcp.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n").await
        })
        .await
    }

    /// A hung proxy: it accepts connections, then never says anything.
    pub async fn silent() -> io::Result<Self> {
        Self::start(|mut tcp, _| async move {
            let mut sink = [0; 1024];
            while tcp.read(&mut sink).await? > 0 {}
            Ok(())
        })
        .await
    }

    async fn start<F, Fut>(session: F) -> io::Result<Self>
    where
        F: Fn(TcpStream, Arc<Seen>) -> Fut + Send + 'static,
        Fut: Future<Output = io::Result<()>> + Send + 'static,
    {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        let seen = Arc::new(Seen::default());
        let shared = Arc::clone(&seen);
        let task = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                shared.connections.fetch_add(1, Ordering::Relaxed);
                // Client hang-ups mid-transfer are expected.
                tokio::spawn(session(tcp, Arc::clone(&shared)));
            }
        });
        Ok(Self { addr, seen, task })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn stats(&self) -> ProxyStats {
        ProxyStats {
            connections: self.seen.connections.load(Ordering::Relaxed),
            tunnels: self.seen.tunnels.load(Ordering::Relaxed),
            forwarded: self.seen.forwarded.load(Ordering::Relaxed),
            targets: self.seen.targets.lock().unwrap_or_else(PoisonError::into_inner).clone(),
        }
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Seen {
    fn target(&self, target: &str) {
        self.targets.lock().unwrap_or_else(PoisonError::into_inner).push(target.to_owned());
    }
}

async fn http_session(mut client: TcpStream, seen: &Seen, login: Option<&str>) -> io::Result<()> {
    let head = read_head(&mut client).await?;
    let text = String::from_utf8_lossy(&head).into_owned();
    let mut lines = text.split("\r\n");
    let request = lines.next().unwrap_or_default().to_owned();
    let headers: Vec<_> = lines.filter(|l| !l.is_empty()).collect();
    let auth_ok = login.is_none_or(|want| {
        headers.iter().any(|h| {
            h.split_once(':')
                .is_some_and(|(k, v)| k.eq_ignore_ascii_case("proxy-authorization") && v.trim() == want)
        })
    });
    if !auth_ok {
        let refusal = "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"proxy\"\r\nContent-Length: 0\r\n\r\n";
        return client.write_all(refusal.as_bytes()).await;
    }
    let mut parts = request.split(' ');
    let (method, target, version) =
        (parts.next().unwrap_or(""), parts.next().unwrap_or(""), parts.next().unwrap_or("HTTP/1.1"));
    if method == "CONNECT" {
        seen.target(target);
        seen.tunnels.fetch_add(1, Ordering::Relaxed);
        let mut upstream = upstream(target).await?;
        client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await?;
        copy_bidirectional(&mut client, &mut upstream).await?;
        return Ok(());
    }
    let Some(rest) = target.strip_prefix("http://") else {
        return client.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n").await;
    };
    let (authority, path) =
        rest.split_once('/').map_or((rest, "/".to_owned()), |(a, p)| (a, format!("/{p}")));
    let authority = if authority.contains(':') { authority.to_owned() } else { format!("{authority}:80") };
    seen.target(&authority);
    seen.forwarded.fetch_add(1, Ordering::Relaxed);
    let mut upstream = upstream(&authority).await?;
    let mut forward = format!("{method} {path} {version}\r\n");
    for h in headers.iter().filter(|h| !h.to_ascii_lowercase().starts_with("proxy-")) {
        forward.push_str(h);
        forward.push_str("\r\n");
    }
    forward.push_str("\r\n");
    upstream.write_all(forward.as_bytes()).await?;
    copy_bidirectional(&mut client, &mut upstream).await?;
    Ok(())
}

/// Reads up to and including the blank line ending an HTTP request head.
async fn read_head(stream: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut head = Vec::new();
    let mut byte = [0; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).await? == 0 || head.len() > 64 << 10 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        head.push(byte[0]);
    }
    Ok(head)
}

async fn socks_session(
    mut client: TcpStream,
    seen: &Seen,
    login: Option<&(String, String)>,
) -> io::Result<()> {
    let mut greeting = [0; 2];
    client.read_exact(&mut greeting).await?;
    let mut methods = vec![0; usize::from(greeting[1])];
    client.read_exact(&mut methods).await?;
    let wanted = if login.is_some() { 2 } else { 0 };
    if greeting[0] != 5 || !methods.contains(&wanted) {
        return client.write_all(&[5, 0xff]).await;
    }
    client.write_all(&[5, wanted]).await?;
    if let Some((user, password)) = login {
        let mut version = [0; 2];
        client.read_exact(&mut version).await?;
        let mut name = vec![0; usize::from(version[1])];
        client.read_exact(&mut name).await?;
        let len = client.read_u8().await?;
        let mut pass = vec![0; usize::from(len)];
        client.read_exact(&mut pass).await?;
        let ok = name == user.as_bytes() && pass == password.as_bytes();
        client.write_all(&[1, u8::from(!ok)]).await?;
        if !ok {
            return Ok(());
        }
    }
    let mut request = [0; 4];
    client.read_exact(&mut request).await?;
    let host = match request[3] {
        1 => {
            let mut ip = [0; 4];
            client.read_exact(&mut ip).await?;
            std::net::Ipv4Addr::from(ip).to_string()
        }
        3 => {
            let len = client.read_u8().await?;
            let mut name = vec![0; usize::from(len)];
            client.read_exact(&mut name).await?;
            String::from_utf8_lossy(&name).into_owned()
        }
        4 => {
            let mut ip = [0; 16];
            client.read_exact(&mut ip).await?;
            format!("[{}]", std::net::Ipv6Addr::from(ip))
        }
        _ => return client.write_all(&[5, 8, 0, 1, 0, 0, 0, 0, 0, 0]).await,
    };
    let port = client.read_u16().await?;
    let target = format!("{host}:{port}");
    seen.target(&target);
    seen.tunnels.fetch_add(1, Ordering::Relaxed);
    let Ok(mut upstream) = upstream(&target).await else {
        return client.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).await;
    };
    client.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
    copy_bidirectional(&mut client, &mut upstream).await?;
    Ok(())
}
