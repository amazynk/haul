//! A minimal HTTP tracker on localhost, so tests can swarm without DHT or the internet.

use std::{
    collections::BTreeSet,
    io,
    net::{Ipv4Addr, SocketAddrV4},
    sync::{Arc, Mutex, PoisonError},
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

/// Answers every announce with every peer that has announced so far (all on 127.0.0.1), for
/// any torrent.
#[derive(Debug)]
pub struct Tracker {
    url: String,
    serving: JoinHandle<()>,
}

impl Tracker {
    pub async fn start() -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let url = format!("http://{}/announce", listener.local_addr()?);
        let peers = Arc::new(Mutex::new(BTreeSet::new()));
        let serving = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(answer(stream, Arc::clone(&peers)));
            }
        });
        Ok(Self { url, serving })
    }

    pub fn url(&self) -> &str {
        &self.url
    }
}

impl Drop for Tracker {
    fn drop(&mut self) {
        self.serving.abort();
    }
}

async fn answer(mut stream: TcpStream, peers: Arc<Mutex<BTreeSet<SocketAddrV4>>>) {
    let mut request = Vec::new();
    let mut buf = [0; 4096];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => request.extend_from_slice(&buf[..n]),
        }
    }
    let line = String::from_utf8_lossy(&request);
    let port = line
        .split(['?', '&', ' '])
        .find_map(|kv| kv.strip_prefix("port="))
        .and_then(|p| p.parse::<u16>().ok());
    let known = {
        let mut peers = peers.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(port) = port.filter(|&p| p != 0) {
            peers.insert(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
        }
        peers.clone()
    };
    let mut compact = Vec::new();
    for peer in &known {
        compact.extend_from_slice(&peer.ip().octets());
        compact.extend_from_slice(&peer.port().to_be_bytes());
    }
    let mut body = format!("d8:intervali1e12:min intervali1e5:peers{}:", compact.len()).into_bytes();
    body.extend_from_slice(&compact);
    body.push(b'e');
    let mut response =
        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())
            .into_bytes();
    response.extend_from_slice(&body);
    let _ = stream.write_all(&response).await;
    let _ = stream.shutdown().await;
}
