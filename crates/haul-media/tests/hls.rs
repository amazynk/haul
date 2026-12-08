//! Downloads generated HLS streams from a local server.

#![allow(clippy::unwrap_used)]

use std::{
    collections::HashMap,
    fmt::Write as _,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use aes::cipher::{BlockModeEncrypt, KeyIvInit, block_padding::Pkcs7};
use haul_http::{Http3, HttpConfig};
use haul_media::{Error, Job, Progress, StreamFormat, download};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::watch,
};

/// Minimal HTTP/1.1 file server: GET with optional `Range: bytes=a-b`, one request per connection.
struct Server {
    base: String,
    hits: Arc<AtomicUsize>,
}

async fn serve(files: HashMap<String, Vec<u8>>) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let files = Arc::new(files);
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let files = Arc::clone(&files);
            let counter = Arc::clone(&counter);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                counter.fetch_add(1, Ordering::SeqCst);
                let head = String::from_utf8_lossy(&buf).into_owned();
                let path =
                    head.split_whitespace().nth(1).unwrap_or("/").split('?').next().unwrap().to_owned();
                let range = head.lines().find_map(|l| {
                    let v = l.strip_prefix("Range: bytes=").or_else(|| l.strip_prefix("range: bytes="))?;
                    let (a, b) = v.trim().split_once('-')?;
                    Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?))
                });
                let response = match (files.get(&path), range) {
                    (None, _) => {
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
                    }
                    (Some(body), Some((a, b))) => {
                        let slice = &body[a..=b.min(body.len() - 1)];
                        let mut r = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            a + slice.len() - 1,
                            body.len(),
                            slice.len()
                        )
                        .into_bytes();
                        r.extend_from_slice(slice);
                        r
                    }
                    (Some(body), None) => {
                        let mut r = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .into_bytes();
                        r.extend_from_slice(body);
                        r
                    }
                };
                let _ = sock.write_all(&response).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    Server { base, hits }
}

fn segment(i: u8, len: usize) -> Vec<u8> {
    (0..len).map(|j| i.wrapping_mul(31).wrapping_add(u8::try_from(j % 251).unwrap())).collect()
}

fn job(url: String, dir: &std::path::Path, name: Option<&str>) -> Job {
    Job {
        http: HttpConfig { http3: Http3::Off, ..HttpConfig::default() },
        name: name.map(Into::into),
        parallel: 4,
        // Tests never depend on what is installed.
        ffmpeg: Some(dir.join("no-ffmpeg-here")),
        ytdlp: Some(dir.join("no-yt-dlp-here")),
        ..Job::new(url, StreamFormat::Hls, dir)
    }
}

async fn run(job: Job) -> (Result<haul_media::Outcome, Error>, Progress) {
    let (tx, rx) = watch::channel(Progress::default());
    let result = tokio::time::timeout(Duration::from_secs(120), download(job, tx, std::future::pending()))
        .await
        .unwrap();
    let last = rx.borrow().clone();
    (result, last)
}

#[tokio::test(flavor = "multi_thread")]
async fn ts_segments_join_in_order_with_aes_and_variants() {
    let key = [9u8; 16];
    let segs: Vec<_> = (0..12u8).map(|i| segment(i, 3000 + usize::from(i) * 17)).collect();
    let mut files = HashMap::new();
    let mut media =
        String::from("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:5\n");
    for (i, s) in segs.iter().enumerate() {
        // The first half is clear, the second encrypted with the sequence-number IV.
        if i == 6 {
            media.push_str("#EXT-X-KEY:METHOD=AES-128,URI=\"/k/key.bin\"\n");
        }
        writeln!(media, "#EXTINF:2.0,\nseg{i}.ts").unwrap();
        let body = if i >= 6 {
            let iv = u128::try_from(5 + i).unwrap().to_be_bytes();
            cbc::Encryptor::<aes::Aes128>::new(&key.into(), &iv.into()).encrypt_padded_vec::<Pkcs7>(s)
        } else {
            s.clone()
        };
        files.insert(format!("/hi/seg{i}.ts"), body);
    }
    media.push_str("#EXT-X-ENDLIST\n");
    files.insert("/hi/index.m3u8".into(), media.into_bytes());
    files.insert("/lo/index.m3u8".into(), b"#EXTM3U\n#EXTINF:1,\nnope.ts\n#EXT-X-ENDLIST\n".to_vec());
    files.insert("/k/key.bin".into(), key.to_vec());
    files.insert(
        "/master.m3u8".into(),
        b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=300000\nlo/index.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=1280x720\nhi/index.m3u8\n".to_vec(),
    );
    let server = serve(files).await;
    let dir = tempfile::tempdir().unwrap();

    let (result, progress) =
        run(job(format!("{}/master.m3u8?sig=1", server.base), dir.path(), Some("My clip.mp4"))).await;
    let outcome = result.unwrap();
    assert_eq!(outcome.path, dir.path().join("My clip.ts"));
    let expected: Vec<u8> = segs.concat();
    assert_eq!(std::fs::read(&outcome.path).unwrap(), expected);
    assert_eq!(outcome.bytes, expected.len() as u64);
    assert_eq!((progress.segments, progress.segments_done), (12, 12));
    assert_eq!(progress.estimate, Some(expected.len() as u64));
    assert!(server.hits.load(Ordering::SeqCst) >= 15);

    // Same name again: a fresh file beside it, no leftovers.
    let (again, _) = run(job(format!("{}/master.m3u8", server.base), dir.path(), Some("My clip.mp4"))).await;
    assert_eq!(again.unwrap().path, dir.path().join("My clip (1).ts"));
    let mut names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    names.sort();
    assert_eq!(names, ["My clip (1).ts", "My clip.ts"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn fmp4_init_and_byte_ranges_make_one_mp4() {
    let init = b"ftypisom-moov-init".to_vec();
    let body: Vec<u8> = (0..40_000u32).map(|i| u8::try_from(i % 253).unwrap()).collect();
    let mut files = HashMap::new();
    let mut all = init.clone();
    all.extend_from_slice(&body);
    files.insert("/v/all.mp4".into(), all.clone());
    let playlist = format!(
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MAP:URI=\"all.mp4\",BYTERANGE=\"{}@0\"\n\
         #EXTINF:1,\n#EXT-X-BYTERANGE:15000@{}\nall.mp4\n#EXTINF:1,\n#EXT-X-BYTERANGE:25000\nall.mp4\n",
        init.len(),
        init.len()
    );
    files.insert("/v/stream.m3u8".into(), playlist.into_bytes());
    let server = serve(files).await;
    let dir = tempfile::tempdir().unwrap();
    let (result, _) = run(job(format!("{}/v/stream.m3u8", server.base), dir.path(), None)).await;
    let outcome = result.unwrap();
    assert_eq!(outcome.path, dir.path().join("stream.mp4"));
    assert_eq!(std::fs::read(&outcome.path).unwrap(), all);
}

#[tokio::test(flavor = "multi_thread")]
async fn separate_audio_without_ffmpeg_keeps_both_and_says_so() {
    let mut files = HashMap::new();
    files.insert(
        "/master.m3u8".into(),
        b"#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"en\",DEFAULT=YES,URI=\"a.m3u8\"\n\
          #EXT-X-STREAM-INF:BANDWIDTH=1,AUDIO=\"a\"\nv.m3u8\n"
            .to_vec(),
    );
    files.insert(
        "/v.m3u8".into(),
        b"#EXTM3U\n#EXTINF:1,\nv0.ts\n#EXTINF:1,\nv1.ts\n#EXT-X-ENDLIST\n".to_vec(),
    );
    files.insert("/a.m3u8".into(), b"#EXTM3U\n#EXTINF:1,\na0.aac\n#EXT-X-ENDLIST\n".to_vec());
    for (name, fill) in [("/v0.ts", 1u8), ("/v1.ts", 2), ("/a0.aac", 3)] {
        files.insert(name.into(), vec![fill; 700]);
    }
    let server = serve(files).await;
    let dir = tempfile::tempdir().unwrap();
    let (result, _) = run(job(format!("{}/master.m3u8", server.base), dir.path(), Some("talk"))).await;
    let outcome = result.unwrap();
    assert_eq!(outcome.path, dir.path().join("talk.video.ts"));
    assert_eq!(outcome.extra, [dir.path().join("talk.audio.ts")]);
    assert!(outcome.note.unwrap().contains("ffmpeg"));
    assert_eq!(std::fs::read(&outcome.extra[0]).unwrap(), vec![3; 700]);
}

#[tokio::test(flavor = "multi_thread")]
async fn drm_and_failures_leave_nothing_behind() {
    let mut files = HashMap::new();
    files.insert(
        "/drm.m3u8".into(),
        b"#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://x\",KEYFORMAT=\"com.apple.streamingkeydelivery\"\n#EXTINF:1,\na.ts\n#EXT-X-ENDLIST\n".to_vec(),
    );
    files.insert(
        "/gone.m3u8".into(),
        b"#EXTM3U\n#EXTINF:1,\nok.ts\n#EXTINF:1,\nmissing.ts\n#EXT-X-ENDLIST\n".to_vec(),
    );
    files.insert("/ok.ts".into(), vec![1; 100]);
    files.insert("/drm.mpd".into(), b"<?xml version=\"1.0\"?><MPD><Period><AdaptationSet><ContentProtection schemeIdUri=\"urn:uuid:edef8ba9\"/></AdaptationSet></Period></MPD>".to_vec());
    let server = serve(files).await;
    let dir = tempfile::tempdir().unwrap();

    let (drm, _) = run(job(format!("{}/drm.m3u8", server.base), dir.path(), None)).await;
    assert!(matches!(drm, Err(Error::Drm(_))), "{drm:?}");
    let mut dash = job(format!("{}/drm.mpd", server.base), dir.path(), None);
    dash.format = StreamFormat::Dash;
    let (drm, _) = run(dash).await;
    assert!(matches!(drm, Err(Error::Drm(_))), "{drm:?}");
    let (missing, _) = run(job(format!("{}/gone.m3u8", server.base), dir.path(), None)).await;
    assert!(matches!(missing, Err(Error::Http(..))), "{missing:?}");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

/// With ffmpeg installed, separate audio is muxed into one `.mp4` (skipped without it).
#[tokio::test(flavor = "multi_thread")]
async fn separate_audio_with_ffmpeg_makes_one_mp4() {
    let Some(ffmpeg) = haul_media::ffmpeg::find() else { return };
    let src = tempfile::tempdir().unwrap();
    let make = |input: &[&str], codec: &[&str], name: &str| {
        let status = std::process::Command::new(&ffmpeg)
            .args(["-nostdin", "-loglevel", "error", "-f", "lavfi"])
            .args(input)
            .args(["-t", "2"])
            .args(codec)
            .args(["-f", "hls", "-hls_time", "1", "-hls_playlist_type", "vod", "-hls_segment_filename"])
            .arg(src.path().join(format!("{name}%d.ts")))
            .arg(src.path().join(format!("{name}.m3u8")))
            .status()
            .unwrap();
        assert!(status.success());
    };
    make(&["-i", "testsrc=size=64x48:rate=10"], &["-c:v", "mpeg2video"], "v");
    make(&["-i", "sine=frequency=440"], &["-c:a", "mp2"], "a");
    let mut files: HashMap<String, Vec<u8>> = std::fs::read_dir(src.path())
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (format!("/{}", e.file_name().to_string_lossy()), std::fs::read(e.path()).unwrap())
        })
        .collect();
    files.insert(
        "/master.m3u8".into(),
        b"#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"en\",DEFAULT=YES,URI=\"a.m3u8\"\n\
          #EXT-X-STREAM-INF:BANDWIDTH=1,AUDIO=\"a\"\nv.m3u8\n"
            .to_vec(),
    );
    let server = serve(files).await;
    let dir = tempfile::tempdir().unwrap();
    let mut with_ffmpeg = job(format!("{}/master.m3u8", server.base), dir.path(), Some("clip"));
    with_ffmpeg.ffmpeg = None;
    let (result, _) = run(with_ffmpeg).await;
    let outcome = result.unwrap();
    assert_eq!(outcome.path, dir.path().join("clip.mp4"));
    assert_eq!((outcome.extra.len(), outcome.note), (0, None));
    let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names, ["clip.mp4"], "raw tracks are cleaned up");
    let mp4 = std::fs::read(&outcome.path).unwrap();
    assert_eq!(&mp4[4..8], b"ftyp");
}
