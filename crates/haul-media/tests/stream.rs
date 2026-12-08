//! Playing a file while it downloads from a slow server: a player (ffprobe) must get going
//! within 2 s, long before the download finishes.

#![allow(clippy::unwrap_used, clippy::print_stderr, clippy::cast_precision_loss)]

use std::{
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};

use haul_engine::{Download, Options, Playhead, Target};
use haul_http::{Http3, HttpConfig, HttpSource};
use haul_media::serve::{PartialFile, StreamServer};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

/// Bytes per second each connection gets.
const RATE: usize = 400 << 10;

/// HTTP/1.1 with ranges and keep-alive, throttled per connection.
async fn slow_server(body: Arc<Vec<u8>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/movie.mp4", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else { return };
            tokio::spawn(serve(sock, Arc::clone(&body)));
        }
    });
    url
}

async fn serve(mut sock: TcpStream, body: Arc<Vec<u8>>) {
    let mut buf = Vec::new();
    loop {
        let end = loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            let mut chunk = [0; 4096];
            match sock.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        };
        let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
        buf.drain(..end);
        let len = body.len();
        let range = head.lines().find_map(|l| {
            let (a, b) = l.strip_prefix("range: bytes=")?.trim().split_once('-')?;
            let a: usize = a.parse().ok()?;
            let b = b.parse::<usize>().map_or(len - 1, |b| b.min(len - 1));
            Some((a, b))
        });
        let (a, b) = range.unwrap_or((0, len - 1));
        let status = if range.is_some() {
            format!("206 Partial Content\r\nContent-Range: bytes {a}-{b}/{len}")
        } else {
            "200 OK".to_owned()
        };
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nETag: \"m1\"\r\nAccept-Ranges: bytes\r\n\r\n",
            b + 1 - a
        );
        if sock.write_all(head.as_bytes()).await.is_err() {
            return;
        }
        for piece in body[a..=b].chunks(RATE / 20) {
            if sock.write_all(piece).await.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// A few seconds of MPEG-4 video with its index (`moov`) at the end, as cameras write it:
/// a player has to seek there before it can start.
fn movie(dir: &std::path::Path) -> Option<Vec<u8>> {
    let ffmpeg = haul_media::ffmpeg::find()?;
    let out = dir.join("movie.mp4");
    let status = Command::new(ffmpeg)
        .args(["-nostdin", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc2=size=480x270:rate=25"])
        .args(["-f", "lavfi", "-i", "sine=frequency=440"])
        .args([
            "-t",
            "8",
            "-vf",
            "noise=alls=20:allf=t",
            "-c:v",
            "mpeg4",
            "-q:v",
            "6",
            "-c:a",
            "aac",
            "-shortest",
        ])
        .arg(&out)
        .status()
        .ok()?;
    status.success().then(|| std::fs::read(out).ok()).flatten()
}

fn ffprobe() -> Option<std::path::PathBuf> {
    let ffmpeg = haul_media::ffmpeg::find()?;
    let probe = ffmpeg.with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    probe.is_file().then_some(probe)
}

#[tokio::test(flavor = "multi_thread")]
async fn plays_within_two_seconds_of_starting() {
    let (Some(probe), Ok(src)) = (ffprobe(), tempfile::tempdir()) else { return };
    let Some(body) = movie(src.path()) else { return };
    let size = body.len();
    let full_download = Duration::from_secs_f64(size as f64 / (RATE * 4) as f64);
    assert!(full_download > Duration::from_secs(3), "the download must be slow: {size} bytes");
    let url = slow_server(Arc::new(body.clone())).await;
    let dest = src.path().join("out").join("movie.mp4");
    std::fs::create_dir_all(dest.parent().unwrap()).unwrap();

    let started = Instant::now();
    let playhead = Playhead::new();
    let server = StreamServer::start().unwrap();
    let stream_url = server.add("movie.mp4", Arc::new(PartialFile::new(playhead.clone(), "movie.mp4")));
    let probe_url = stream_url.clone();
    let http = HttpConfig { http3: Http3::Off, ..HttpConfig::default() };
    let source = Arc::new(HttpSource::new(&url, http).unwrap());
    let mut options =
        Options { seed_connections: 4, max_connections: 4, adaptive: false, ..Options::default() };
    options.policy.min_split = 256 << 10;
    options.policy.request_min = 256 << 10;
    options.playhead = Some(playhead);
    let download = tokio::spawn(Download::new(source, Target::File(dest.clone())).options(options).run());

    let probed = tokio::task::spawn_blocking(move || {
        Command::new(probe)
            .args(["-v", "error", "-show_entries", "stream=codec_type", "-of", "csv=p=0"])
            .arg(&probe_url)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    let took = started.elapsed();
    let out = String::from_utf8_lossy(&probed.stdout);
    assert!(probed.status.success(), "ffprobe: {}", String::from_utf8_lossy(&probed.stderr));
    assert!(out.contains("video") && out.contains("audio"), "{out}");
    eprintln!("playable after {took:?}; the whole download takes about {full_download:?}");
    assert!(took < Duration::from_secs(2), "took {took:?}");
    assert!(!download.is_finished(), "played before the download finished");

    // A read anywhere waits for those bytes, which are fetched next.
    let path = path_of(&stream_url);
    let at = size * 3 / 4;
    let got = get_range(server.addr(), &path, at, at + 99_999).await;
    assert_eq!(got, body[at..at + 100_000]);
    download.await.unwrap().unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), body);
    // Once finished, the stream reads the renamed file.
    assert_eq!(get_range(server.addr(), &path, 0, 999).await, body[..1000]);
}

fn path_of(url: &str) -> String {
    url.split_once("://").unwrap().1.split_once('/').unwrap().1.to_owned()
}

async fn get_range(addr: std::net::SocketAddr, path: &str, a: usize, b: usize) -> Vec<u8> {
    let mut sock = TcpStream::connect(addr).await.unwrap();
    let req = format!("GET /{path} HTTP/1.1\r\nHost: x\r\nRange: bytes={a}-{b}\r\nConnection: close\r\n\r\n");
    sock.write_all(req.as_bytes()).await.unwrap();
    let mut all = Vec::new();
    sock.read_to_end(&mut all).await.unwrap();
    let split = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let head = String::from_utf8_lossy(&all[..split]);
    assert!(head.starts_with("HTTP/1.1 206"), "{head}");
    all[split..].to_vec()
}
