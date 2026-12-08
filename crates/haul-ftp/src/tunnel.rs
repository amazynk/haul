//! TCP connections through an HTTP `CONNECT` or SOCKS5 proxy.

use std::{fmt::Write as _, io, net::IpAddr};

use base64::Engine as _;
use haul_types::{Tunnel, TunnelKind};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpStream,
};

/// A proxy's reply headers larger than this are refused.
const MAX_REPLY: usize = 16 << 10;

/// A TCP stream to `host:port`, directly or through `via`.
pub(crate) async fn connect(via: Option<&Tunnel>, host: &str, port: u16) -> io::Result<TcpStream> {
    let Some(via) = via else { return TcpStream::connect((host, port)).await };
    if via.kind == (TunnelKind::Socks5 { remote_dns: false }) {
        let addresses = tokio::net::lookup_host((host, port)).await?;
        return haul_engine::connect_addrs(addresses, |addr| async move {
            let mut tcp = TcpStream::connect((via.host.as_str(), via.port)).await?;
            socks5(&mut tcp, via, host, port, Some(addr.ip())).await?;
            Ok(tcp)
        })
        .await;
    }
    let mut tcp = TcpStream::connect((via.host.as_str(), via.port)).await?;
    match via.kind {
        TunnelKind::HttpConnect => http_connect(&mut tcp, via, host, port).await?,
        TunnelKind::Socks5 { .. } => socks5(&mut tcp, via, host, port, host.parse().ok()).await?,
    }
    Ok(tcp)
}

fn refused(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionRefused, why.into())
}

async fn http_connect(tcp: &mut TcpStream, via: &Tunnel, host: &str, port: u16) -> io::Result<()> {
    let authority = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
    let mut request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(login) = &via.login {
        let token =
            base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", login.user, login.password));
        let _ = write!(request, "Proxy-Authorization: Basic {token}\r\n");
    }
    request.push_str("\r\n");
    tcp.write_all(request.as_bytes()).await?;
    // Byte by byte: whatever follows the reply already belongs to the tunnelled protocol.
    let mut reply = Vec::new();
    while !reply.ends_with(b"\r\n\r\n") {
        if reply.len() >= MAX_REPLY {
            return Err(refused("proxy reply too long"));
        }
        reply.push(tcp.read_u8().await?);
    }
    let status = String::from_utf8_lossy(&reply).lines().next().unwrap_or_default().to_owned();
    match status.split_whitespace().nth(1) {
        Some(code) if code.starts_with('2') => Ok(()),
        _ => Err(refused(format!("proxy refused the tunnel: {status}"))),
    }
}

async fn socks5(
    tcp: &mut TcpStream,
    via: &Tunnel,
    host: &str,
    port: u16,
    ip: Option<IpAddr>,
) -> io::Result<()> {
    let methods: &[u8] = if via.login.is_some() { &[0, 2] } else { &[0] };
    let mut hello = vec![5, u8::try_from(methods.len()).unwrap_or(1)];
    hello.extend_from_slice(methods);
    tcp.write_all(&hello).await?;
    let mut choice = [0; 2];
    tcp.read_exact(&mut choice).await?;
    match (choice, &via.login) {
        ([5, 0], _) => {}
        ([5, 2], Some(login)) => {
            let field = |s: &str| u8::try_from(s.len()).map_err(|_| refused("SOCKS login too long"));
            let mut auth = vec![1, field(&login.user)?];
            auth.extend_from_slice(login.user.as_bytes());
            auth.push(field(&login.password)?);
            auth.extend_from_slice(login.password.as_bytes());
            tcp.write_all(&auth).await?;
            let mut status = [0; 2];
            tcp.read_exact(&mut status).await?;
            if status[1] != 0 {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "SOCKS proxy refused the login"));
            }
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "SOCKS proxy wants an unsupported login method",
            ));
        }
    }
    let mut request = vec![5, 1, 0];
    match ip {
        Some(IpAddr::V4(v4)) => {
            request.push(1);
            request.extend_from_slice(&v4.octets());
        }
        Some(IpAddr::V6(v6)) => {
            request.push(4);
            request.extend_from_slice(&v6.octets());
        }
        None => {
            request.push(3);
            request.push(u8::try_from(host.len()).map_err(|_| refused("host name too long"))?);
            request.extend_from_slice(host.as_bytes());
        }
    }
    request.extend_from_slice(&port.to_be_bytes());
    tcp.write_all(&request).await?;
    let mut head = [0; 4];
    tcp.read_exact(&mut head).await?;
    if head[1] != 0 {
        return Err(refused(format!("SOCKS proxy could not connect (code {})", head[1])));
    }
    let skip = match head[3] {
        1 => 4,
        4 => 16,
        3 => usize::from(tcp.read_u8().await?),
        _ => return Err(refused("bad SOCKS reply")),
    };
    let mut bound = vec![0; skip + 2];
    tcp.read_exact(&mut bound).await?;
    Ok(())
}
