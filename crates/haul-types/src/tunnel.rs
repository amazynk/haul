use crate::Credentials;

/// A proxy that relays one TCP connection, for protocols other than HTTP (FTP, SFTP).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tunnel {
    pub kind: TunnelKind,
    pub host: String,
    pub port: u16,
    pub login: Option<Credentials>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TunnelKind {
    /// An HTTP proxy's `CONNECT` method.
    HttpConnect,
    /// SOCKS5; with `remote_dns` the proxy resolves the destination's name.
    Socks5 { remote_dns: bool },
}
