//! Playing while downloading, and asking yt-dlp about a page, through the host.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stderr, clippy::cast_precision_loss)]

mod common;

use std::{
    process::Command as Process,
    sync::Arc,
    time::{Duration, Instant},
};

use common::*;
use haul_ipc::{AddRequest, Command, State};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

/// Bytes per second each connection gets.
const RATE: usize = 400 << 10;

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
            Some((a.parse::<usize>().ok()?, b.parse::<usize>().map_or(len - 1, |b| b.min(len - 1))))
        });
        let (a, b) = range.unwrap_or((0, len - 1));
        let status = if range.is_some() {
            format!("206 Partial Content\r\nContent-Range: bytes {a}-{b}/{len}")
        } else {
            "200 OK".to_owned()
        };
        let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nETag: \"m1\"\r\n\r\n", b + 1 - a);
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

fn tool(name: &str) -> Option<std::path::PathBuf> {
    let dir = std::env::split_paths(&std::env::var_os("PATH")?).find(|d| d.join(name).is_file())?;
    Some(dir.join(name))
}

/// Video with its index at the end, as cameras write it; a player must seek there first.
fn movie(dir: &std::path::Path) -> Option<Vec<u8>> {
    let out = dir.join("movie.mp4");
    let ok = Process::new(tool("ffmpeg")?)
        .args(["-nostdin", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc2=size=480x270:rate=25"])
        .args(["-t", "8", "-vf", "noise=alls=20:allf=t", "-c:v", "mpeg4", "-q:v", "6"])
        .arg(&out)
        .status()
        .ok()?
        .success();
    ok.then(|| std::fs::read(out).ok()).flatten()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_plays_within_two_seconds() {
    let Some(probe) = tool("ffprobe") else { return };
    let setup = Setup::new();
    let Some(body) = movie(setup.dir.path()) else { return };
    let url = slow_server(Arc::new(body.clone())).await;
    let (mut client, host) = setup.start(3);

    let started = Instant::now();
    client.send(Command::Add(AddRequest { url, ..AddRequest::default() })).unwrap();
    let snap = wait(&mut client, |s| s.tasks.len() == 1).await;
    let id = snap.tasks[0].id;
    client.send(Command::Stream(id)).unwrap();
    let snap = wait(&mut client, |s| s.tasks[0].stream_url.is_some()).await;
    let stream = snap.tasks[0].stream_url.clone().unwrap();
    assert!(stream.starts_with("http://127.0.0.1:") && stream.ends_with("/movie.mp4"), "{stream}");

    let probed = tokio::task::spawn_blocking(move || {
        Process::new(probe)
            .args(["-v", "error", "-show_entries", "stream=codec_type", "-of", "csv=p=0"])
            .arg(&stream)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    let took = started.elapsed();
    assert!(probed.status.success(), "{}", String::from_utf8_lossy(&probed.stderr));
    assert!(String::from_utf8_lossy(&probed.stdout).contains("video"));
    eprintln!("playable {took:?} after adding");
    assert!(took < Duration::from_secs(2), "took {took:?}");
    assert!(client.latest().tasks[0].state != State::Done, "played before the download finished");

    let snap = wait(&mut client, |s| all_done(s, 1)).await;
    assert_eq!(std::fs::read(snap.tasks[0].path.as_ref().unwrap()).unwrap(), body);
    client.send(Command::StopStream(id)).unwrap();
    wait(&mut client, |s| s.tasks[0].stream_url.is_none()).await;
    shut_down(client, host).await;
}

/// ffmpeg-made DASH (separate video and audio, one-second segments) in `dir`.
fn dash(dir: &std::path::Path) -> Option<std::collections::HashMap<String, Vec<u8>>> {
    let ok = Process::new(tool("ffmpeg")?)
        .args(["-nostdin", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=size=160x120:rate=10"])
        .args(["-f", "lavfi", "-i", "sine=frequency=440", "-t", "8", "-c:v", "mpeg4", "-g", "10"])
        .args(["-c:a", "aac", "-seg_duration", "1", "-use_template", "1", "-use_timeline", "0"])
        .args(["-f", "dash", "m.mpd"])
        .current_dir(dir)
        .status()
        .ok()?
        .success();
    if !ok {
        return None;
    }
    let files = std::fs::read_dir(dir).ok()?.filter_map(Result::ok);
    Some(
        files
            .filter_map(|e| {
                Some((format!("/{}", e.file_name().to_string_lossy()), std::fs::read(e.path()).ok()?))
            })
            .collect(),
    )
}

/// Serves `files`; segments from the fifth on wait while `hold` is set.
async fn dash_server(
    files: std::collections::HashMap<String, Vec<u8>>,
    hold: Arc<std::sync::atomic::AtomicBool>,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let files = Arc::new(files);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let (files, hold) = (Arc::clone(&files), Arc::clone(&hold));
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
                    let path = head.split_whitespace().nth(1).unwrap_or("/").to_owned();
                    let late = ["00005", "00006", "00007", "00008"].iter().any(|n| path.contains(n));
                    while late && hold.load(std::sync::atomic::Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    let response = match files.get(&path) {
                        Some(body) => {
                            let mut r = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len())
                                .into_bytes();
                            r.extend_from_slice(body);
                            r
                        }
                        None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec(),
                    };
                    if sock.write_all(&response).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    base
}

#[tokio::test(flavor = "multi_thread")]
async fn a_video_plays_before_it_is_saved() {
    let Some(probe) = tool("ffprobe") else { return };
    let setup = Setup::new();
    let source = setup.dir.path().join("source");
    std::fs::create_dir_all(&source).unwrap();
    let Some(files) = dash(&source) else { return };
    let hold = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let base = dash_server(files, Arc::clone(&hold)).await;
    let (mut client, host) = setup.start(3);

    let media = Some(haul_types::MediaSpec::new(haul_types::StreamFormat::Dash, None));
    let url = format!("{base}/m.mpd");
    client.send(Command::Add(AddRequest { url, media, ..AddRequest::default() })).unwrap();
    let snap = wait(&mut client, |s| s.tasks.len() == 1).await;
    let id = snap.tasks[0].id;
    // Playable once the download has started on its segments.
    let mut stream = None;
    for _ in 0..200 {
        client.send(Command::Stream(id)).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        stream = client.latest().tasks[0].stream_url.clone();
        if stream.is_some() {
            break;
        }
    }
    let stream = stream.expect("a stream URL");
    assert!(
        stream.starts_with("http://127.0.0.1:")
            && std::path::Path::new(&stream).extension().is_some_and(|e| e == "m3u8"),
        "{stream}"
    );

    let probed = tokio::task::spawn_blocking(move || {
        Process::new(probe)
            .args(["-v", "error", "-analyzeduration", "500000", "-probesize", "20000"])
            .args(["-show_entries", "stream=codec_type", "-of", "csv=p=0"])
            .arg(&stream)
            .output()
            .unwrap()
    });
    let probed = tokio::time::timeout(Duration::from_secs(30), probed).await.unwrap().unwrap();
    assert!(probed.status.success(), "{}", String::from_utf8_lossy(&probed.stderr));
    let kinds = String::from_utf8_lossy(&probed.stdout).into_owned();
    assert!(kinds.contains("video") && kinds.contains("audio"), "{kinds}");
    assert!(client.latest().tasks[0].state != State::Done, "played before it was saved");

    hold.store(false, std::sync::atomic::Ordering::SeqCst);
    let snap = wait(&mut client, |s| all_done(s, 1)).await;
    assert!(snap.tasks[0].path.as_ref().unwrap().exists());
    client.send(Command::StopStream(id)).unwrap();
    wait(&mut client, |s| s.tasks[0].stream_url.is_none()).await;
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(windows, ignore = "the stand-in yt-dlp is a shell script")]
async fn resolving_a_page_reports_formats_or_a_missing_ytdlp() {
    let setup = Setup::new();
    let mut config = setup.config(3);
    config.ytdlp = Some(setup.dir.path().join("no-yt-dlp"));
    let (mut client, host) = setup.start_with(config);
    let page = "https://videos.example/watch?v=1".to_owned();
    client.send(Command::ResolveMedia { url: page.clone(), headers: Vec::new() }).unwrap();
    let snap = wait(&mut client, |s| s.totals.pages.iter().any(|p| p.result.is_some())).await;
    assert_eq!(snap.totals.pages[0].url, page);
    assert_eq!(snap.totals.pages[0].result, Some(Err(haul_ipc::Msg::new("ytdlp-missing"))));
    shut_down(client, host).await;

    // A fake yt-dlp answering with fixture JSON; scripts must live where they may run.
    let tools = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let script = tools.path().join("yt-dlp");
    std::fs::write(
        &script,
        "#!/bin/sh\ncat <<'JSON'\n{\"title\":\"Clip\",\"duration\":61.6,\"format_id\":\"22\",\"formats\":[{\"format_id\":\"22\",\"ext\":\"mp4\",\"protocol\":\"https\",\"url\":\"https://cdn/x\",\"vcodec\":\"avc1\",\"acodec\":\"mp4a\",\"height\":720,\"tbr\":1500.4}]}\nJSON\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut config = setup.config(3);
    config.ytdlp = Some(script);
    let (mut client, host) = setup.start_with(config);
    client.send(Command::ResolveMedia { url: page, headers: Vec::new() }).unwrap();
    let snap = wait(&mut client, |s| s.totals.pages.iter().any(|p| p.result.is_some())).await;
    let info = snap.totals.pages[0].result.clone().unwrap().unwrap();
    assert_eq!(
        (info.title.as_deref(), info.duration, info.best.as_deref()),
        (Some("Clip"), Some(62), Some("22"))
    );
    assert_eq!(info.formats[0].height, Some(720));
    assert_eq!(info.formats[0].bitrate, Some(1500));
    assert!(info.formats[0].video && info.formats[0].audio);
    shut_down(client, host).await;
}

/// A VOD HLS stream of six 500-byte MPEG-TS segments; those from the fourth on wait while
/// `hold` is set (with async sleeps, so no runtime worker is blocked). Counts segment requests.
async fn hls_server(
    hold: Arc<std::sync::atomic::AtomicBool>,
    fetched: Arc<std::sync::atomic::AtomicUsize>,
) -> String {
    use std::sync::atomic::Ordering;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let (hold, fetched) = (Arc::clone(&hold), Arc::clone(&fetched));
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
                    let path = head.split_whitespace().nth(1).unwrap_or("/").to_owned();
                    let body = if path == "/film.m3u8" {
                        let mut text =
                            String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-PLAYLIST-TYPE:VOD\n");
                        text.extend((0..6).map(|seq| format!("#EXTINF:2.0,\ns{seq}.ts\n")));
                        text.push_str("#EXT-X-ENDLIST\n");
                        Some(text.into_bytes())
                    } else {
                        path.strip_prefix("/s")
                            .and_then(|p| p.strip_suffix(".ts"))
                            .and_then(|s| s.parse::<u8>().ok())
                            .filter(|&s| s < 6)
                            .map(|seq| vec![seq; 500])
                    };
                    // The test's own URLs: always lower case.
                    if path.starts_with("/s") && path.len() > 2 {
                        fetched.fetch_add(1, Ordering::SeqCst);
                        let late = path.as_str() >= "/s3.ts";
                        while late && hold.load(Ordering::SeqCst) {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                    }
                    let response = match body {
                        Some(body) => {
                            let mut r = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len())
                                .into_bytes();
                            r.extend_from_slice(&body);
                            r
                        }
                        None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec(),
                    };
                    if sock.write_all(&response).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    base
}

/// The body of a 200 from the stream server.
async fn fetch(url: &str) -> Vec<u8> {
    let rest = url.strip_prefix("http://").unwrap();
    let (addr, path) = rest.split_once('/').unwrap();
    let mut sock = TcpStream::connect(addr).await.unwrap();
    let req = format!("GET /{path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    sock.write_all(req.as_bytes()).await.unwrap();
    let mut all = Vec::new();
    sock.read_to_end(&mut all).await.unwrap();
    let split = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    assert!(all.starts_with(b"HTTP/1.1 200"), "{}", String::from_utf8_lossy(&all[..split]));
    all[split..].to_vec()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_video_plays_what_it_saved() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let setup = Setup::new();
    let (hold, fetched) = (Arc::new(AtomicBool::new(true)), Arc::new(AtomicUsize::new(0)));
    let base = hls_server(Arc::clone(&hold), Arc::clone(&fetched)).await;
    let (mut client, host) = setup.start(3);
    let media = Some(haul_types::MediaSpec::new(haul_types::StreamFormat::Hls, None));
    let url = format!("{base}/film.m3u8");
    client.send(Command::Add(AddRequest { url, media, ..AddRequest::default() })).unwrap();
    let snap = wait(&mut client, |s| s.tasks.len() == 1 && s.tasks[0].done >= 1500).await;
    let id = snap.tasks[0].id;
    client.send(Command::Pause(id)).unwrap();
    wait(&mut client, |s| s.tasks[0].state == State::Paused).await;

    // Paused, it serves what's on disk, and stays paused. (Until the stopping download has
    // saved where it got to, it's the download's own view that plays.)
    let before = fetched.load(Ordering::SeqCst);
    let mut found = None;
    for _ in 0..50 {
        client.send(Command::Stream(id)).unwrap();
        let snap = wait(&mut client, |s| s.tasks[0].stream_url.is_some()).await;
        assert_eq!(snap.tasks[0].state, State::Paused);
        let url = snap.tasks[0].stream_url.clone().unwrap();
        let list =
            String::from_utf8(fetch(&format!("{}/_t0.m3u8", url.rsplit_once('/').unwrap().0)).await).unwrap();
        if list.contains("#EXTINF:6.000,") {
            assert!(list.ends_with("#EXT-X-ENDLIST\n"), "{list}");
            found = Some(url);
            break;
        }
        client.send(Command::StopStream(id)).unwrap();
        wait(&mut client, |s| s.tasks[0].stream_url.is_none()).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let paused_url = found.expect("what was saved plays");
    let sibling = |name: &str| format!("{}/{name}", paused_url.rsplit_once('/').unwrap().0);
    let played = fetch(&sibling("_t0_0.ts")).await;
    assert_eq!(played, [vec![0u8; 500], vec![1; 500], vec![2; 500]].concat());
    assert_eq!(fetched.load(Ordering::SeqCst), before, "nothing downloaded to play it");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(client.latest().tasks[0].state, State::Paused);

    // Resumed, it streams the download again rather than what was saved.
    client.send(Command::Resume(id)).unwrap();
    wait(&mut client, |s| matches!(s.tasks[0].state, State::Running | State::Probing)).await;
    let mut fresh = None;
    for _ in 0..200 {
        client.send(Command::Stream(id)).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        fresh = client.latest().tasks[0].stream_url.clone().filter(|u| *u != paused_url);
        if fresh.is_some() {
            break;
        }
    }
    assert!(fresh.is_some(), "a new stream once it runs");
    hold.store(false, Ordering::SeqCst);
    let snap = wait(&mut client, |s| all_done(s, 1)).await;
    assert_eq!(std::fs::read(snap.tasks[0].path.as_ref().unwrap()).unwrap().len(), 3000);
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_manifest_link_is_looked_at_without_ytdlp() {
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    let setup = Setup::new();
    let base = hls_server(Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0))).await;
    let mut config = setup.config(3);
    config.ytdlp = Some(setup.dir.path().join("no-yt-dlp"));
    let (mut client, host) = setup.start_with(config);
    let url = format!("{base}/film.m3u8");
    client.send(Command::ResolveMedia { url: url.clone(), headers: Vec::new() }).unwrap();
    let snap = wait(&mut client, |s| s.totals.pages.iter().any(|p| p.result.is_some())).await;
    assert_eq!(snap.totals.pages[0].url, url);
    let info = snap.totals.pages[0].result.clone().unwrap().unwrap();
    assert_eq!(info.stream, Some(haul_types::StreamFormat::Hls));
    assert_eq!((info.live, info.duration, info.formats.len()), (false, Some(12), 0));
    shut_down(client, host).await;
}
