//! A local HTTP/1.1 server for the media tests: keep-alive, `Range`, and a handler deciding
//! each response, so playlists can change over time. Handlers run on blocking threads, so one
//! may wait (to hold a segment back) without stalling the runtime.

#![allow(clippy::unwrap_used, clippy::many_single_char_names, dead_code, unreachable_pub)]

use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use haul_http::{Http3, HttpConfig};
use haul_media::{Job, StreamFormat};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

/// A body, or an error status.
pub type Handler = Arc<dyn Fn(&str) -> Result<Vec<u8>, u16> + Send + Sync>;

pub struct Server {
    pub base: String,
    /// Requests per path.
    pub hits: Arc<Mutex<HashMap<String, usize>>>,
    /// Connections accepted.
    pub conns: Arc<Mutex<usize>>,
}

impl Server {
    pub fn hits(&self, path: &str) -> usize {
        self.hits.lock().unwrap().get(path).copied().unwrap_or(0)
    }
}

pub async fn files(files: HashMap<String, Vec<u8>>) -> Server {
    let files = Arc::new(files);
    serve(Arc::new(move |path| files.get(path).cloned().ok_or(404))).await
}

pub async fn serve(handler: Handler) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let hits: Arc<Mutex<HashMap<String, usize>>> = Arc::default();
    let conns: Arc<Mutex<usize>> = Arc::default();
    let (h, c) = (Arc::clone(&hits), Arc::clone(&conns));
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            *c.lock().unwrap() += 1;
            let (handler, hits) = (Arc::clone(&handler), Arc::clone(&h));
            tokio::spawn(async move {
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
                    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                    buf.drain(..end);
                    let path =
                        head.split_whitespace().nth(1).unwrap_or("/").split('?').next().unwrap().to_owned();
                    *hits.lock().unwrap().entry(path.clone()).or_default() += 1;
                    let range = head.lines().find_map(|l| {
                        let v = l.to_ascii_lowercase();
                        let (a, b) = v.strip_prefix("range: bytes=")?.trim().split_once('-')?;
                        Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()))
                    });
                    // Handlers may block (holding a segment back); off the runtime's workers,
                    // so a blocked one can't stall the IO and timer driver for every task.
                    let answer = {
                        let (handler, path) = (Arc::clone(&handler), path.clone());
                        tokio::task::spawn_blocking(move || handler(&path)).await.unwrap()
                    };
                    let response = match answer {
                        Err(status) => {
                            format!("HTTP/1.1 {status} Nope\r\nContent-Length: 0\r\n\r\n").into_bytes()
                        }
                        Ok(body) => match range {
                            Some((a, b)) if a < body.len() => {
                                let b = b.unwrap_or(body.len() - 1).min(body.len() - 1);
                                let mut r = format!(
                                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{b}/{}\r\nContent-Length: {}\r\n\r\n",
                                    body.len(),
                                    b + 1 - a
                                )
                                .into_bytes();
                                r.extend_from_slice(&body[a..=b]);
                                r
                            }
                            _ => {
                                let mut r =
                                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len())
                                        .into_bytes();
                                r.extend_from_slice(&body);
                                r
                            }
                        },
                    };
                    if sock.write_all(&response).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    Server { base, hits, conns }
}

pub fn job(url: String, format: StreamFormat, dir: &Path, name: Option<&str>) -> Job {
    Job {
        http: HttpConfig { http3: Http3::Off, ..HttpConfig::default() },
        name: name.map(Into::into),
        parallel: 4,
        ffmpeg: Some(dir.join("no-ffmpeg-here")),
        ytdlp: Some(dir.join("no-yt-dlp-here")),
        ..Job::new(url, format, dir)
    }
}

pub async fn run(job: Job) -> (Result<haul_media::Outcome, haul_media::Error>, haul_media::Progress) {
    let (tx, rx) = tokio::sync::watch::channel(haul_media::Progress::default());
    let result =
        tokio::time::timeout(Duration::from_secs(120), haul_media::download(job, tx, std::future::pending()))
            .await
            .unwrap();
    let last = rx.borrow().clone();
    (result, last)
}

/// Runs `ffmpeg` with `args`; false if it isn't installed or failed.
pub fn ffmpeg(args: &[&str], cwd: &Path) -> bool {
    let Some(ffmpeg) = haul_media::ffmpeg::find() else { return false };
    std::process::Command::new(ffmpeg)
        .args(["-nostdin", "-loglevel", "error", "-y"])
        .args(args)
        .current_dir(cwd)
        .status()
        .is_ok_and(|s| s.success())
}

/// Every file in `dir`, keyed `/<name>`.
pub fn read_dir(dir: &Path) -> HashMap<String, Vec<u8>> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (format!("/{}", e.file_name().to_string_lossy()), std::fs::read(e.path()).unwrap())
        })
        .collect()
}

/// Streams in `path`, from ffprobe; empty without it.
pub fn streams(path: &Path) -> Vec<String> {
    let Some(ffmpeg) = haul_media::ffmpeg::find() else { return Vec::new() };
    let probe = ffmpeg.with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let out = std::process::Command::new(probe)
        .args(["-v", "error", "-show_entries", "stream=codec_type", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).lines().map(|l| l.trim_end_matches(',').to_owned()).collect()
}
