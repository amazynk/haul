//! Live DASH and HLS recording with separate audio, and playing segmented video while it
//! downloads, against local servers only.

#![allow(clippy::unwrap_used, clippy::print_stderr, clippy::cast_precision_loss)]

mod common;

use std::{
    collections::HashMap,
    fmt::Write as _,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use common::*;
use haul_media::{Growing, GrowingStream, StreamFormat, View, serve::StreamServer};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

fn mp4_box(kind: [u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = u32::try_from(body.len() + 8).unwrap().to_be_bytes().to_vec();
    out.extend_from_slice(&kind);
    out.extend_from_slice(body);
    out
}

/// A stand-in initialisation section for `track`.
fn init(track: u8) -> Vec<u8> {
    [mp4_box(*b"ftyp", b"isom\0\0\0\x01"), mp4_box(*b"moov", &[track; 16])].concat()
}

/// A stand-in fragment: `track`'s segment `n`, saying which it is.
fn fragment(track: u8, n: u64) -> Vec<u8> {
    let mut id = vec![track];
    id.extend_from_slice(&n.to_be_bytes());
    [mp4_box(*b"moof", &id), mp4_box(*b"mdat", &vec![track ^ 0x5a; 300])].concat()
}

/// Top-level boxes of an MP4 file, which must fill it exactly.
fn boxes(data: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let size = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
        assert!(size >= 8 && pos + size <= data.len(), "a whole box at {pos}");
        out.push((
            String::from_utf8_lossy(&data[pos + 4..pos + 8]).into_owned(),
            data[pos + 8..pos + size].to_vec(),
        ));
        pos += size;
    }
    out
}

/// The segment numbers of `track`'s fragments in an MP4 file, checking its structure: the
/// initialisation section, then whole moof+mdat pairs.
fn fragments(data: &[u8], track: u8) -> Vec<u64> {
    let all = boxes(data);
    assert_eq!(all[0].0, "ftyp");
    assert_eq!((all[1].0.as_str(), all[1].1[0]), ("moov", track));
    all[2..]
        .chunks(2)
        .map(|pair| {
            assert_eq!((pair[0].0.as_str(), pair[1].0.as_str()), ("moof", "mdat"));
            assert_eq!(pair[0].1[0], track);
            u64::from_be_bytes(pair[0].1[1..9].try_into().unwrap())
        })
        .collect()
}

fn unix_now() -> f64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs_f64()
}

/// A live DASH stream of one-second segments: video by `$Number$` from the clock (no
/// timeline), audio by `$Time$` from a growing timeline. `before` segments are available at
/// the start; with `last`, it ends after that many and the manifest turns static.
fn live_dash(before: u64, last: Option<u64>) -> Handler {
    // The presentation started `before` seconds ago, on a whole second.
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "test clock")]
    let start = unix_now().floor() as u64 - before;
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "test clock")]
    let available = move || {
        let n = (unix_now() - start as f64).floor() as u64;
        last.map_or(n, |l| n.min(l))
    };
    Arc::new(move |path: &str| {
        let n = available();
        if path == "/live.mpd" {
            let ended = last.is_some_and(|l| n >= l);
            let kind = if ended {
                "static\" mediaPresentationDuration=\"PT"
            } else {
                "dynamic\" minimumUpdatePeriod=\"PT1S"
            };
            let first = n.saturating_sub(5);
            let mut timeline = String::new();
            if n > first {
                write!(timeline, r#"<S t="{}" d="1000" r="{}"/>"#, first * 1000, n - first - 1).unwrap();
            }
            // A finished presentation's length counts from its start, before the period.
            let length = if ended { format!("{}S", start + n) } else { "1S".to_owned() };
            let text = format!(
                r#"<?xml version="1.0"?>
<MPD type="{kind}{length}" availabilityStartTime="1970-01-01T00:00:00Z" timeShiftBufferDepth="PT5S">
  <Period id="p" start="PT{start}S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="1000" startNumber="1" initialization="v-init.mp4" media="v-$Number$.m4s"/>
      <Representation id="v" bandwidth="1000" width="160" height="120"/>
    </AdaptationSet>
    <AdaptationSet contentType="audio" mimeType="audio/mp4">
      <SegmentTemplate timescale="1000" initialization="a-init.mp4" media="a-$Time$.m4s">
        <SegmentTimeline>{timeline}</SegmentTimeline>
      </SegmentTemplate>
      <Representation id="a" bandwidth="100"/>
    </AdaptationSet>
  </Period>
</MPD>"#
            );
            return Ok(text.into_bytes());
        }
        match path {
            "/v-init.mp4" => return Ok(init(1)),
            "/a-init.mp4" => return Ok(init(2)),
            _ => {}
        }
        let number = |prefix: &str| path.strip_prefix(prefix)?.strip_suffix(".m4s")?.parse::<u64>().ok();
        if let Some(k) = number("/v-") {
            // Segment k covers [k-1, k) seconds.
            return if (1..=n).contains(&k) { Ok(fragment(1, k)) } else { Err(404) };
        }
        if let Some(t) = number("/a-") {
            let k = t / 1000;
            return if k < n { Ok(fragment(2, k)) } else { Err(404) };
        }
        Err(404)
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn live_dash_records_both_tracks_until_the_stream_ends() {
    let server = serve(live_dash(4, Some(7))).await;
    let dir = tempfile::tempdir().unwrap();
    let job = job(format!("{}/live.mpd", server.base), StreamFormat::Dash, dir.path(), Some("news"));
    let (result, progress) = run(job).await;
    let outcome = result.unwrap();
    // Without ffmpeg the tracks are kept apart, and it says so.
    assert_eq!(outcome.path, dir.path().join("news.video.mp4"));
    assert_eq!(outcome.extra, [dir.path().join("news.audio.mp4")]);
    assert!(outcome.note.unwrap().contains("ffmpeg"));
    // Video from three back from the live edge (segment 4, or 5 if a second passed) to the
    // end; audio from the same moment (its segment k covers k to k+1 s, video's k-1 to k).
    let video = fragments(&std::fs::read(&outcome.path).unwrap(), 1);
    let audio = fragments(&std::fs::read(&outcome.extra[0]).unwrap(), 2);
    assert!([2, 3].contains(&video[0]), "{video:?}");
    assert_eq!(video, (video[0]..=7).collect::<Vec<_>>());
    assert_eq!(audio, video.iter().map(|k| k - 1).collect::<Vec<_>>());
    assert_eq!(progress.recorded, Some(Duration::from_secs(video.len() as u64)));
    assert!(server.hits("/live.mpd") >= 2, "the manifest was fetched as it changed");
    assert_eq!(server.hits("/v-1.m4s"), 0, "nothing older than where it started");
    assert_eq!(server.hits("/v-8.m4s"), 0, "nothing after the end");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_live_segment_not_there_yet_is_fetched_again() {
    // The server is a little behind this clock: the newest segment is missing at first.
    let inner = live_dash(4, Some(7));
    let refused = Arc::new(AtomicBool::new(false));
    let r = Arc::clone(&refused);
    let server = serve(Arc::new(move |path: &str| {
        if path == "/v-6.m4s" && !r.swap(true, Ordering::SeqCst) {
            return Err(404);
        }
        inner(path)
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let outcome =
        run(job(format!("{}/live.mpd", server.base), StreamFormat::Dash, dir.path(), None)).await.0.unwrap();
    assert!(refused.load(Ordering::SeqCst));
    let video = fragments(&std::fs::read(&outcome.path).unwrap(), 1);
    assert_eq!(video, (video[0]..=7).collect::<Vec<_>>(), "nothing lost");
    assert!(server.hits("/v-6.m4s") >= 2, "fetched again after the 404");
}

#[tokio::test(flavor = "multi_thread")]
async fn live_dash_stops_at_the_duration_asked_for() {
    let server = serve(live_dash(4, None)).await;
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(format!("{}/live.mpd", server.base), StreamFormat::Dash, dir.path(), Some("clip"));
    job.record_for = Some(Duration::from_secs(4));
    let started = Instant::now();
    let outcome = run(job).await.0.unwrap();
    let video = fragments(&std::fs::read(&outcome.path).unwrap(), 1);
    let audio = fragments(&std::fs::read(&outcome.extra[0]).unwrap(), 2);
    assert_eq!(video, (video[0]..video[0] + 4).collect::<Vec<_>>());
    assert_eq!(audio, video.iter().map(|k| k - 1).collect::<Vec<_>>());
    assert!(started.elapsed() >= Duration::from_millis(500), "it waited for more segments");
}

/// HLS live: a master playlist with separate audio, both windows moving every second; it
/// ends after `last`.
fn live_hls(started: Instant, last: u64) -> Handler {
    let segment = |track: u8, seq: u64| -> Vec<u8> {
        (0..500).map(|j| track ^ u8::try_from((seq * 13 + j) % 251).unwrap()).collect()
    };
    Arc::new(move |path: &str| {
        let now = (started.elapsed().as_secs() + 10).min(last);
        let playlist = |name: &str| {
            let first = now.saturating_sub(3);
            let mut text = format!("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{first}\n");
            for seq in first..=now {
                writeln!(text, "#EXTINF:1.0,\n{name}{seq}.ts").unwrap();
            }
            if now >= last {
                text.push_str("#EXT-X-ENDLIST\n");
            }
            Ok(text.into_bytes())
        };
        match path {
            "/master.m3u8" => {
                return Ok(b"#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"en\",DEFAULT=YES,URI=\"audio.m3u8\"\n\
                    #EXT-X-STREAM-INF:BANDWIDTH=100000,AUDIO=\"a\"\nvideo.m3u8\n"
                    .to_vec());
            }
            "/video.m3u8" => return playlist("v"),
            "/audio.m3u8" => return playlist("a"),
            _ => {}
        }
        let name = path.strip_prefix('/').and_then(|p| p.strip_suffix(".ts")).ok_or(404u16)?;
        let (track, seq) = name.split_at(1);
        let seq: u64 = seq.parse().map_err(|_| 404u16)?;
        if seq > now {
            return Err(404);
        }
        Ok(segment(if track == "v" { 1 } else { 2 }, seq))
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn live_hls_with_separate_audio_records_and_plays_as_it_goes() {
    let server = serve(live_hls(Instant::now(), 13)).await;
    let dir = tempfile::tempdir().unwrap();
    let growing = Growing::new();
    let mut job = job(format!("{}/master.m3u8", server.base), StreamFormat::Hls, dir.path(), Some("show"));
    job.growing = growing.clone();
    let (tx, _rx) = tokio::sync::watch::channel(haul_media::Progress::default());
    let recording = tokio::spawn(haul_media::download(job, tx, std::future::pending()));

    // While it records, a player gets the segments recorded so far.
    assert!(eventually(Duration::from_secs(10), || growing.playable()).await);
    let stream = StreamServer::start().unwrap();
    let url = stream.add("show.m3u8", Arc::new(GrowingStream::new(growing.clone())));
    let master = String::from_utf8(get(&url).await.unwrap()).unwrap();
    assert!(master.contains("TYPE=AUDIO") && master.contains("URI=\"_t1.m3u8\""), "{master}");
    let video = String::from_utf8(get(&sibling(&url, "_t0.m3u8")).await.unwrap()).unwrap();
    assert!(video.contains("#EXTINF:1.000,\n_t0_0.ts") && !video.contains("ENDLIST"), "{video}");
    let first = get(&sibling(&url, "_t0_0.ts")).await.unwrap();

    let outcome = recording.await.unwrap().unwrap();
    assert_eq!(outcome.path, dir.path().join("show.video.ts"));
    assert_eq!(outcome.extra, [dir.path().join("show.audio.ts")]);
    let (v, a) = (std::fs::read(&outcome.path).unwrap(), std::fs::read(&outcome.extra[0]).unwrap());
    assert_eq!(v.len(), a.len(), "the same segments of each");
    assert_eq!(v[..500], first[..]);
    assert_eq!(v.len() % 500, 0);
    // The recording ended: the playlist says so, and what was served is still there.
    let video = String::from_utf8(get(&sibling(&url, "_t0.m3u8")).await.unwrap()).unwrap();
    assert!(video.ends_with("#EXT-X-ENDLIST\n"), "{video}");
    assert_eq!(video.matches("#EXTINF").count(), v.len() / 500);
    assert_eq!(get(&sibling(&url, "_t0_0.ts")).await.unwrap(), first);
}

/// ffmpeg-made DASH (separate fMP4 video and audio, one-second segments); `None` without ffmpeg.
fn real_dash(secs: u32) -> Option<HashMap<String, Vec<u8>>> {
    let src = tempfile::tempdir().unwrap();
    let secs = secs.to_string();
    let args = [
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=160x120:rate=10",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440",
        "-t",
        &secs,
        "-c:v",
        "mpeg4",
        "-g",
        "10",
        "-c:a",
        "aac",
        "-seg_duration",
        "1",
        "-use_template",
        "1",
        "-use_timeline",
        "0",
        "-f",
        "dash",
        "m.mpd",
    ];
    ffmpeg(&args, src.path()).then(|| read_dir(src.path()))
}

fn ffprobe(args: &[&str], target: &str) -> Option<String> {
    let ffmpeg = haul_media::ffmpeg::find()?;
    let probe = ffmpeg.with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let out = std::process::Command::new(probe).args(["-v", "error"]).args(args).arg(target).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn reads_dash_manifests() -> bool {
    let Some(ffmpeg) = haul_media::ffmpeg::find() else { return false };
    let probe = ffmpeg.with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    std::process::Command::new(probe).args(["-hide_banner", "-demuxers"]).output().is_ok_and(|out| {
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|line| line.split_whitespace().nth(1) == Some("dash"))
    })
}

fn duration(path: &Path) -> f64 {
    let text =
        ffprobe(&["-show_entries", "format=duration", "-of", "csv=p=0"], &path.to_string_lossy()).unwrap();
    text.trim().parse().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_live_dash_recording_stopped_midway_plays() {
    let Some(files) = real_dash(30) else { return };
    let files = Arc::new(files);
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "test clock")]
    let start = unix_now().floor() as u64 - 4;
    let server = serve(Arc::new(move |path: &str| {
        if path == "/live.mpd" {
            let mpd = String::from_utf8(files["/m.mpd"].clone()).unwrap();
            let mpd = mpd.replace("type=\"static\"", "type=\"dynamic\" minimumUpdatePeriod=\"PT1S\" availabilityStartTime=\"1970-01-01T00:00:00Z\"");
            return Ok(mpd.replace("mediaPresentationDuration=\"PT30.0S\"", "").replace("start=\"PT0.0S\"", &format!("start=\"PT{start}S\"")).into_bytes());
        }
        files.get(path).cloned().ok_or(404)
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(format!("{}/live.mpd", server.base), StreamFormat::Dash, dir.path(), Some("live"));
    job.ffmpeg = None;
    let (tx, _rx) = tokio::sync::watch::channel(haul_media::Progress::default());
    let outcome =
        haul_media::download(job, tx, tokio::time::sleep(Duration::from_millis(2500))).await.unwrap();
    assert_eq!(outcome.path, dir.path().join("live.mp4"));
    assert_eq!(streams(&outcome.path), ["video", "audio"]);
    let secs = duration(&outcome.path);
    assert!((2.5..=9.0).contains(&secs), "{secs} s recorded");
    let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names, ["live.mp4"], "nothing left over");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn on_demand_dash_plays_before_it_is_saved() {
    let Some(files) = real_dash(8) else { return };
    let source = files.clone();
    // Segments from the fifth on wait until released.
    let hold = Arc::new(AtomicBool::new(true));
    let h = Arc::clone(&hold);
    let server = serve(Arc::new(move |path: &str| {
        let late = ["00005", "00006", "00007", "00008"].iter().any(|n| path.contains(n));
        while late && h.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(20));
        }
        files.get(path).cloned().ok_or(404)
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let growing = Growing::new();
    let mut job = job(format!("{}/m.mpd", server.base), StreamFormat::Dash, dir.path(), Some("film"));
    job.ffmpeg = None;
    job.growing = growing.clone();
    let (tx, _rx) = tokio::sync::watch::channel(haul_media::Progress::default());
    let download = tokio::spawn(haul_media::download(job, tx, std::future::pending()));

    assert!(eventually(Duration::from_secs(10), || growing.playable()).await);
    let stream = StreamServer::start().unwrap();
    let url = stream.add("film.m3u8", Arc::new(GrowingStream::new(growing.clone())));
    // Every segment is listed from the start, so players see the whole length.
    let video = String::from_utf8(get(&sibling(&url, "_t0.m3u8")).await.unwrap()).unwrap();
    assert!(video.contains("#EXT-X-PLAYLIST-TYPE:VOD") && video.ends_with("#EXT-X-ENDLIST\n"), "{video}");
    assert_eq!(video.matches("#EXTINF:1.000,").count(), 8, "{video}");
    assert_eq!(get(&sibling(&url, "_t0_init.mp4")).await.unwrap(), source["/init-stream0.m4s"]);
    assert_eq!(get(&sibling(&url, "_t1_0.mp4")).await.unwrap(), source["/chunk-stream1-00001.m4s"]);

    // A player opens it while the download is held up.
    let probe_url = url.clone();
    let probed = tokio::task::spawn_blocking(move || {
        // Probing only the start, which is downloaded.
        let args =
            ["-analyzeduration", "500000", "-probesize", "20000", "-show_entries", "stream=codec_type"];
        ffprobe(&[&args[..], &["-of", "csv=p=0"]].concat(), &probe_url)
    });
    let probed = tokio::time::timeout(Duration::from_secs(30), probed).await.unwrap().unwrap().unwrap();
    let kinds: Vec<_> = probed.lines().map(|l| l.trim_end_matches(',')).collect();
    assert!(kinds.contains(&"video") && kinds.contains(&"audio"), "{probed}");
    assert!(!download.is_finished(), "played before it was saved");

    // A segment not downloaded yet is served once it is.
    let later = tokio::spawn({
        let url = sibling(&url, "_t0_6.mp4");
        async move { get(&url).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!later.is_finished());
    hold.store(false, Ordering::SeqCst);
    assert_eq!(later.await.unwrap().unwrap(), source["/chunk-stream0-00007.m4s"]);

    let outcome = download.await.unwrap().unwrap();
    assert_eq!(outcome.path, dir.path().join("film.mp4"));
    assert_eq!(streams(&outcome.path), ["video", "audio"]);
    // The part files were muxed and deleted, and what a player was given still reads.
    assert_eq!(get(&sibling(&url, "_t0_7.mp4")).await.unwrap(), source["/chunk-stream0-00008.m4s"]);
    // A player reading it through gets all of it, picture and sound.
    let copy = tempfile::tempdir().unwrap();
    let out = copy.path().to_owned();
    let copied = tokio::task::spawn_blocking(move || ffmpeg(&["-i", &url, "-c", "copy", "copy.mp4"], &out));
    assert!(copied.await.unwrap());
    assert_eq!(streams(&copy.path().join("copy.mp4")), ["video", "audio"]);
    let secs = duration(&copy.path().join("copy.mp4"));
    assert!((7.5..=8.5).contains(&secs), "{secs} s");
}

/// Lets held segments go when dropped, so a failing test doesn't leave server threads waiting.
struct Release(Arc<AtomicBool>);

impl Drop for Release {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Serves `files`; `slow`'s body stops after its first `at` bytes until `hold` is cleared.
/// Without `sized`, bodies have no length: they end with the connection.
async fn holding_server(
    files: HashMap<&'static str, Vec<u8>>,
    slow: &'static str,
    at: usize,
    hold: Arc<AtomicBool>,
    sized: bool,
) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let files = Arc::new(files);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let (files, hold) = (Arc::clone(&files), Arc::clone(&hold));
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if sock.read(&mut byte).await.unwrap_or(0) == 0 {
                        return;
                    }
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let path = head.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let Some(body) = files.get(path.as_str()) else {
                    let _ = sock
                        .write_all(b"HTTP/1.1 404 Nope\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                };
                let length =
                    if sized { format!("Content-Length: {}\r\n", body.len()) } else { String::new() };
                let reply = format!("HTTP/1.1 200 OK\r\n{length}Connection: close\r\n\r\n");
                let split = if path == slow { at.min(body.len()) } else { body.len() };
                if sock.write_all(reply.as_bytes()).await.is_err()
                    || sock.write_all(&body[..split]).await.is_err()
                {
                    return;
                }
                while path == slow && hold.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                let _ = sock.write_all(&body[split..]).await;
            });
        }
    });
    base
}

/// A DASH video that's one MP4 file (picture and sound) with no index, fetched whole: it's
/// written as it arrives, and a player gets the file itself while the rest is held back.
#[tokio::test(flavor = "multi_thread")]
async fn single_file_dash_plays_before_it_is_saved() {
    let src = tempfile::tempdir().unwrap();
    let args = [
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=160x120:rate=10",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440",
        "-t",
        "6",
        "-c:v",
        "mpeg4",
        "-c:a",
        "aac",
        "-movflags",
        "+faststart",
        "film.mp4",
    ];
    if !ffmpeg(&args, src.path()) {
        return;
    }
    let film = std::fs::read(src.path().join("film.mp4")).unwrap();
    let mpd = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT6S">
  <Period><AdaptationSet contentType="video" mimeType="video/mp4">
    <Representation id="0" bandwidth="500000"><BaseURL>film.mp4</BaseURL></Representation>
  </AdaptationSet></Period>
</MPD>"#;
    let hold = Arc::new(AtomicBool::new(true));
    let files = HashMap::from([("/m.mpd", mpd.as_bytes().to_vec()), ("/film.mp4", film.clone())]);
    let base = holding_server(files, "/film.mp4", film.len() / 2, Arc::clone(&hold), true).await;
    let _release = Release(Arc::clone(&hold));
    let dir = tempfile::tempdir().unwrap();
    let growing = Growing::new();
    let mut job = job(format!("{base}/m.mpd"), StreamFormat::Dash, dir.path(), Some("film"));
    job.growing = growing.clone();
    let (tx, _rx) = tokio::sync::watch::channel(haul_media::Progress::default());
    let download = tokio::spawn(haul_media::download(job, tx, std::future::pending()));

    assert!(eventually(Duration::from_mins(1), || growing.playable()).await);
    assert_eq!((growing.view(), growing.view_ext()), (View::File, "mp4"));
    let stream = StreamServer::start().unwrap();
    let url = stream.add("film.mp4", Arc::new(GrowingStream::new(growing.clone())));
    // A player opens it while the second half is held back.
    let probe_url = url.clone();
    let probed = tokio::task::spawn_blocking(move || {
        ffprobe(&["-show_entries", "stream=codec_type", "-of", "csv=p=0"], &probe_url)
    });
    let probed = tokio::time::timeout(Duration::from_mins(1), probed).await.unwrap().unwrap().unwrap();
    let kinds: Vec<_> = probed.lines().map(|l| l.trim_end_matches(',')).collect();
    assert!(kinds.contains(&"video") && kinds.contains(&"audio"), "{probed}");
    assert!(!download.is_finished(), "played before it was saved");

    // Reading on past what's here waits for it.
    let whole = tokio::spawn({
        let url = url.clone();
        async move { get(&url).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!whole.is_finished());
    hold.store(false, Ordering::SeqCst);
    assert!(whole.await.unwrap().unwrap() == film, "the whole file, as it landed");
    let outcome = tokio::time::timeout(Duration::from_mins(2), download).await.unwrap().unwrap().unwrap();
    assert_eq!(outcome.path, dir.path().join("film.mp4"));
    assert!(std::fs::read(&outcome.path).unwrap() == film);
}

/// The same with a server that gives the file no length: it's served as it lands, without one,
/// rather than held back until the download ends.
#[tokio::test(flavor = "multi_thread")]
async fn single_file_dash_without_a_length_plays_before_it_is_saved() {
    let film: Vec<u8> = (0..200_000u32).map(|n| (n % 251) as u8).collect();
    let mpd = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT6S">
  <Period><AdaptationSet contentType="video" mimeType="video/mp4">
    <Representation id="0" bandwidth="500000"><BaseURL>film.mp4</BaseURL></Representation>
  </AdaptationSet></Period>
</MPD>"#;
    let hold = Arc::new(AtomicBool::new(true));
    let files = HashMap::from([("/m.mpd", mpd.as_bytes().to_vec()), ("/film.mp4", film.clone())]);
    let half = film.len() / 2;
    let base = holding_server(files, "/film.mp4", half, Arc::clone(&hold), false).await;
    let _release = Release(Arc::clone(&hold));
    let dir = tempfile::tempdir().unwrap();
    let growing = Growing::new();
    let mut job = job(format!("{base}/m.mpd"), StreamFormat::Dash, dir.path(), Some("film"));
    job.growing = growing.clone();
    let (tx, _rx) = tokio::sync::watch::channel(haul_media::Progress::default());
    let download = tokio::spawn(haul_media::download(job, tx, std::future::pending()));

    assert!(eventually(Duration::from_mins(1), || growing.playable()).await);
    assert_eq!(growing.view(), View::File);
    let stream = StreamServer::start().unwrap();
    let url = stream.add("film.mp4", Arc::new(GrowingStream::new(growing.clone())));
    let rest = url.strip_prefix("http://").unwrap();
    let (addr, path) = rest.split_once('/').unwrap();
    let mut sock = TcpStream::connect(addr).await.unwrap();
    let req = format!("GET /{path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    sock.write_all(req.as_bytes()).await.unwrap();
    // The first half comes while the rest is held back.
    let mut all = Vec::new();
    let mut chunk = vec![0; 64 << 10];
    let split = loop {
        let split = all.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4);
        if let Some(split) = split.filter(|s| all.len() >= s + half) {
            break split;
        }
        let n = tokio::time::timeout(Duration::from_mins(1), sock.read(&mut chunk))
            .await
            .expect("the first half, before the download ends")
            .unwrap();
        assert!(n > 0, "closed early");
        all.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&all[..split]).to_ascii_lowercase();
    assert!(head.starts_with("http/1.1 200") && !head.contains("content-length"), "{head}");
    assert!(!download.is_finished(), "played before it was saved");
    hold.store(false, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_mins(1), sock.read_to_end(&mut all)).await.unwrap().unwrap();
    assert!(all[split..] == film[..], "the whole file, as it landed");
    let outcome = tokio::time::timeout(Duration::from_mins(2), download).await.unwrap().unwrap().unwrap();
    assert!(std::fs::read(&outcome.path).unwrap() == film);
}

/// `WebM` DASH (VP9 and Opus in their own tracks), which HLS can't carry: served as a local DASH
/// manifest naming each track's file as it lands, so a player starts before it's saved.
#[tokio::test(flavor = "multi_thread")]
async fn webm_dash_plays_before_it_is_saved() {
    let src = tempfile::tempdir().unwrap();
    // A player's DASH reader takes its first 32 KiB of a track before it looks: the three
    // segments let through are more than that, as any real video's are.
    let input =
        ["-f", "lavfi", "-i", "testsrc=size=320x240:rate=25", "-f", "lavfi", "-i", "sine=frequency=440"];
    let codecs = ["-t", "6", "-c:v", "libvpx-vp9", "-deadline", "realtime", "-b:v", "800k", "-g", "25"];
    let audio = ["-c:a", "libopus", "-b:a", "128k"];
    let dash =
        ["-seg_duration", "1", "-use_template", "1", "-use_timeline", "0", "-dash_segment_type", "webm"];
    let args = [&input[..], &codecs, &audio, &dash, &["-f", "dash", "m.mpd"]].concat();
    if !ffmpeg(&args, src.path()) {
        eprintln!("no ffmpeg with VP9 and Opus; skipped");
        return;
    }
    let files = read_dir(src.path());
    // Segments from the fourth on wait until released (and are, if the test fails first).
    let hold = Arc::new(AtomicBool::new(true));
    let _release = Release(Arc::clone(&hold));
    let h = Arc::clone(&hold);
    let server = serve(Arc::new(move |path: &str| {
        let late = ["00004", "00005", "00006", "00007"].iter().any(|n| path.contains(n));
        while late && h.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(20));
        }
        files.get(path).cloned().ok_or(404)
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let growing = Growing::new();
    let mut job = job(format!("{}/m.mpd", server.base), StreamFormat::Dash, dir.path(), Some("film"));
    job.ffmpeg = None;
    job.growing = growing.clone();
    let (tx, _rx) = tokio::sync::watch::channel(haul_media::Progress::default());
    let download = tokio::spawn(haul_media::download(job, tx, std::future::pending()));

    assert!(eventually(Duration::from_mins(1), || growing.playable()).await);
    assert_eq!((growing.view(), growing.view_ext()), (View::Dash, "mpd"));
    let stream = StreamServer::start().unwrap();
    let url = stream.add("film.mpd", Arc::new(GrowingStream::new(growing.clone())));
    let manifest = String::from_utf8(get(&url).await.unwrap()).unwrap();
    assert!(manifest.contains(r#"mediaPresentationDuration="PT6.000S""#), "{manifest}");
    assert!(
        manifest.contains("<BaseURL>_t0.webm</BaseURL>") && manifest.contains("<BaseURL>_t1.webm</BaseURL>")
    );
    assert!(manifest.contains(r#"mimeType="video/webm""#) && manifest.contains(r#"mimeType="audio/webm""#));

    // A player opens it while the download is held up.
    // Some ffmpeg builds can mux DASH but lack its XML demuxer. Probe both manifest tracks
    // directly with those builds and exercise the complete presentation with a DASH reader.
    let dash_reader = reads_dash_manifests();
    let inputs = if dash_reader {
        vec![url.clone()]
    } else {
        vec![sibling(&url, "_t0.webm"), sibling(&url, "_t1.webm")]
    };
    let probe_inputs = inputs.clone();
    let probed = tokio::task::spawn_blocking(move || {
        let args =
            ["-analyzeduration", "500000", "-probesize", "20000", "-show_entries", "stream=codec_name"];
        let args = [&args[..], &["-of", "csv=p=0"]].concat();
        probe_inputs
            .iter()
            .map(|url| ffprobe(&args, url))
            .collect::<Option<Vec<_>>>()
            .map(|parts| parts.join("\n"))
    });
    let probed = tokio::time::timeout(Duration::from_mins(1), probed).await.unwrap().unwrap().unwrap();
    let codecs: Vec<_> = probed.lines().map(|l| l.trim_end_matches(',')).collect();
    assert!(codecs.contains(&"vp9") && codecs.contains(&"opus"), "{probed}");
    assert!(!download.is_finished(), "played before it was saved");

    hold.store(false, Ordering::SeqCst);
    let outcome = tokio::time::timeout(Duration::from_mins(2), download).await.unwrap().unwrap().unwrap();
    assert_eq!(outcome.path, dir.path().join("film.mkv"));
    assert_eq!(streams(&outcome.path), ["video", "audio"]);
    // What a player was given still reads once the part files are merged away, all of it.
    let copy = tempfile::tempdir().unwrap();
    let out = copy.path().to_owned();
    let copied = tokio::task::spawn_blocking(move || {
        let mut args: Vec<_> = inputs.iter().flat_map(|url| ["-i", url.as_str()]).collect();
        args.extend(["-c", "copy", "copy.mkv"]);
        ffmpeg(&args, &out)
    });
    assert!(copied.await.unwrap());
    assert_eq!(streams(&copy.path().join("copy.mkv")), ["video", "audio"]);
    let secs = duration(&copy.path().join("copy.mkv"));
    assert!((5.5..=6.5).contains(&secs), "{secs} s");
}

fn sibling(url: &str, name: &str) -> String {
    format!("{}/{name}", url.rsplit_once('/').unwrap().0)
}

/// GETs `url` from the stream server; the body of a 200. Gives up after a minute, so a stream
/// that never ends fails the test instead of hanging it.
async fn get(url: &str) -> Result<Vec<u8>, String> {
    tokio::time::timeout(Duration::from_mins(1), get_now(url))
        .await
        .unwrap_or_else(|_| Err(format!("GET {url} timed out")))
}

async fn get_now(url: &str) -> Result<Vec<u8>, String> {
    let rest = url.strip_prefix("http://").unwrap();
    let (addr, path) = rest.split_once('/').unwrap();
    let mut sock = TcpStream::connect(addr).await.map_err(|e| e.to_string())?;
    let req = format!("GET /{path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    sock.write_all(req.as_bytes()).await.map_err(|e| e.to_string())?;
    // Read up to the end of the body by its length (or to the close without one), so a server
    // slow to close doesn't hold the test.
    let mut all = Vec::new();
    let mut chunk = vec![0; 64 << 10];
    loop {
        if let Some(split) = all.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4) {
            let head = String::from_utf8_lossy(&all[..split]).into_owned();
            let length = head.lines().find_map(|l| {
                let (name, value) = l.split_once(':')?;
                name.eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().ok())?
            });
            if length.is_some_and(|n| all.len() >= split + n) {
                if !head.starts_with("HTTP/1.1 200") {
                    return Err(head);
                }
                return Ok(all[split..split + length.unwrap_or(0)].to_vec());
            }
        }
        match sock.read(&mut chunk).await.map_err(|e| e.to_string())? {
            0 => break,
            n => all.extend_from_slice(&chunk[..n]),
        }
    }
    let split = all.windows(4).position(|w| w == b"\r\n\r\n").ok_or("no head")? + 4;
    let head = String::from_utf8_lossy(&all[..split]);
    if !head.starts_with("HTTP/1.1 200") {
        return Err(head.into_owned());
    }
    Ok(all[split..].to_vec())
}

async fn eventually(limit: Duration, ok: impl Fn() -> bool) -> bool {
    let started = Instant::now();
    while started.elapsed() < limit {
        if ok() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    ok()
}

/// `secs` since 1970 as an `xs:dateTime`.
#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "test clock")]
fn iso(secs: f64) -> String {
    let whole = secs.floor() as i64;
    let (days, rest) = (whole.div_euclid(86_400), whole.rem_euclid(86_400));
    // Civil date from days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let millis = ((secs - secs.floor()) * 1000.0) as u32;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        rest / 3600,
        rest / 60 % 60,
        rest % 60
    )
}

/// A live DASH stream of one-second segments in two periods: the first plays presentation
/// seconds 0 to 7 (`before` of them gone by at the start), the second 7 to 10, after which
/// the manifest turns static. With `same`, the second period has the first's codecs and
/// initialisation sections (under other URLs); else it's in another format. With `audio`,
/// both periods have audio too.
fn two_periods(before: u64, same: bool, audio: bool) -> Handler {
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "test clock")]
    let start = unix_now().floor() as u64 - before;
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "test clock")]
    let elapsed = move || ((unix_now() - start as f64).floor() as u64).min(10);
    // Each period's tracks: (name, content type, codecs, track byte in the content).
    let tracks = move |period: u8| {
        let mut out = vec![("v", "video", if period == 2 && !same { "hvc1.1" } else { "avc1.1" }, 1u8)];
        if audio {
            out.push(("a", "audio", if period == 2 && !same { "opus" } else { "mp4a.40.2" }, 2));
        }
        out.into_iter()
            .map(move |(n, kind, codecs, t)| (n, kind, codecs, if period == 2 && !same { t + 2 } else { t }))
    };
    Arc::new(move |path: &str| {
        let n = elapsed();
        if path == "/live.mpd" {
            let period = |id: u8, attrs: &str| {
                let mut text = format!("<Period id=\"p{id}\" {attrs}>");
                for (name, kind, codecs, _) in tracks(id) {
                    write!(
                        text,
                        r#"<AdaptationSet contentType="{kind}" mimeType="{kind}/mp4" codecs="{codecs}"><SegmentTemplate timescale="1" duration="1" startNumber="1" initialization="p{id}-{name}-init.mp4" media="p{id}-{name}-$Number$.m4s"/><Representation id="{name}{id}" bandwidth="1000"/></AdaptationSet>"#
                    )
                    .unwrap();
                }
                text + "</Period>"
            };
            let kind = if n >= 10 {
                format!("static\" mediaPresentationDuration=\"PT{}S", start + 10)
            } else {
                "dynamic\" minimumUpdatePeriod=\"PT1S".to_owned()
            };
            let mut periods =
                period(1, &format!("start=\"PT{start}S\"{}", if n >= 7 { " duration=\"PT7S\"" } else { "" }));
            if n >= 7 {
                periods += &period(2, "");
            }
            let text = format!(
                r#"<MPD type="{kind}" availabilityStartTime="1970-01-01T00:00:00Z" timeShiftBufferDepth="PT5S">{periods}</MPD>"#
            );
            return Ok(text.into_bytes());
        }
        let name = path.strip_prefix("/p").ok_or(404u16)?;
        let (period, rest) = name.split_at(1);
        let period: u8 = period.parse().map_err(|_| 404u16)?;
        let rest = rest.strip_prefix('-').ok_or(404u16)?;
        let (track, rest) = rest.split_at(1);
        let byte = tracks(period).find(|t| t.0 == track).ok_or(404u16)?.3;
        if rest == "-init.mp4" {
            // The same bytes in both periods when `same`.
            return Ok(init(byte));
        }
        let k: u64 = rest
            .strip_prefix('-')
            .and_then(|r| r.strip_suffix(".m4s"))
            .and_then(|k| k.parse().ok())
            .ok_or(404u16)?;
        // Segment k covers k-1 to k seconds into its period.
        let available = if period == 1 { n.min(7) } else { n.saturating_sub(7) };
        if !(1..=available).contains(&k) {
            return Err(404);
        }
        Ok(fragment(byte, if period == 1 { k } else { 100 + k }))
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_live_dash_period_in_the_same_format_carries_on_in_the_same_file() {
    let server = serve(two_periods(4, true, false)).await;
    let dir = tempfile::tempdir().unwrap();
    let job = job(format!("{}/live.mpd", server.base), StreamFormat::Dash, dir.path(), Some("news"));
    let (result, progress) = run(job).await;
    let outcome = result.unwrap();
    assert_eq!((outcome.path.clone(), outcome.extra.clone()), (dir.path().join("news.mp4"), Vec::new()));
    assert_eq!(outcome.note, None);
    // One initialisation section, the first period from near its live edge, then all of the
    // second from its start.
    let video = fragments(&std::fs::read(&outcome.path).unwrap(), 1);
    assert!([2, 3].contains(&video[0]), "{video:?}");
    let wanted: Vec<u64> = (video[0]..=7).chain(101..=103).collect();
    assert_eq!(video, wanted);
    assert_eq!(progress.recorded, Some(Duration::from_secs(video.len() as u64)));
    assert_eq!(server.hits("/p2-v-init.mp4"), 1, "checked against the first period's");
    let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names, ["news.mp4"], "nothing left over");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_live_dash_period_in_another_format_is_recorded_into_new_files() {
    let server = serve(two_periods(4, false, true)).await;
    let dir = tempfile::tempdir().unwrap();
    let job = job(format!("{}/live.mpd", server.base), StreamFormat::Dash, dir.path(), Some("news"));
    let outcome = run(job).await.0.unwrap();
    let at = |name: &str| dir.path().join(name);
    assert_eq!(outcome.path, at("news.video.mp4"));
    assert_eq!(outcome.extra, [at("news.audio.mp4"), at("news (2).video.mp4"), at("news (2).audio.mp4")]);
    let note = outcome.note.unwrap();
    assert!(note.contains("ffmpeg") && note.contains("2 recordings"), "{note}");
    // Each file is whole on its own: its own initialisation section, then its own segments.
    let first = fragments(&std::fs::read(at("news.video.mp4")).unwrap(), 1);
    assert!([2, 3].contains(&first[0]), "{first:?}");
    assert_eq!(first, (first[0]..=7).collect::<Vec<_>>());
    assert_eq!(fragments(&std::fs::read(at("news.audio.mp4")).unwrap(), 2), first);
    assert_eq!(fragments(&std::fs::read(at("news (2).video.mp4")).unwrap(), 3), [101, 102, 103]);
    assert_eq!(fragments(&std::fs::read(at("news (2).audio.mp4")).unwrap(), 4), [101, 102, 103]);
    let mut names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    names.sort();
    assert_eq!(names.len(), 4, "no part files left: {names:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_live_dash_recording_with_its_period_split_stops_at_the_length_asked_for() {
    let server = serve(two_periods(4, false, false)).await;
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(format!("{}/live.mpd", server.base), StreamFormat::Dash, dir.path(), Some("clip"));
    // Counted across both parts: 5 or 6 seconds of the first period, then the second's.
    job.record_for = Some(Duration::from_secs(7));
    let outcome = run(job).await.0.unwrap();
    let a = fragments(&std::fs::read(&outcome.path).unwrap(), 1);
    assert_eq!(outcome.extra, [dir.path().join("clip (2).mp4")]);
    let b = fragments(&std::fs::read(&outcome.extra[0]).unwrap(), 3);
    assert_eq!(a.len() + b.len(), 7, "{a:?} {b:?}");
    assert_eq!(b, (101..101 + b.len() as u64).collect::<Vec<_>>());
}

/// A live DASH stream, as `live_dash` without audio, from a server whose clock is `behind`
/// seconds behind this one; its `UTCTiming` (`scheme`) says what time it is there.
fn skewed(before: u64, behind: f64, scheme: &'static str) -> Handler {
    let server_now = move || unix_now() - behind;
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "test clock")]
    let start = server_now().floor() as u64 - before;
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "test clock")]
    let elapsed = move || ((server_now() - start as f64).floor() as u64).min(7);
    Arc::new(move |path: &str| {
        let n = elapsed();
        match path {
            "/time" => Ok(iso(server_now()).into_bytes()),
            "/live.mpd" => {
                let kind = if n >= 7 {
                    format!("static\" mediaPresentationDuration=\"PT{}S", start + 7)
                } else {
                    "dynamic\" minimumUpdatePeriod=\"PT1S".to_owned()
                };
                let value = if scheme == "direct" { iso(server_now()) } else { "/time".to_owned() };
                let text = format!(
                    r#"<MPD type="{kind}" availabilityStartTime="1970-01-01T00:00:00Z" timeShiftBufferDepth="PT5S">
  <UTCTiming schemeIdUri="urn:mpeg:dash:utc:{scheme}:2014" value="{value}"/>
  <Period id="p" start="PT{start}S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="1000" startNumber="1" initialization="v-init.mp4" media="v-$Number$.m4s"/>
      <Representation id="v" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#
                );
                Ok(text.into_bytes())
            }
            "/v-init.mp4" => Ok(init(1)),
            _ => {
                let k: u64 = path
                    .strip_prefix("/v-")
                    .and_then(|p| p.strip_suffix(".m4s"))
                    .and_then(|k| k.parse().ok())
                    .ok_or(404u16)?;
                if (1..=n).contains(&k) { Ok(fragment(1, k)) } else { Err(404) }
            }
        }
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn utc_timing_corrects_for_the_server_clock() {
    // An hour behind: without the correction every segment asked for would be in its future.
    for scheme in ["http-iso", "http-xsdate", "direct"] {
        let server = serve(skewed(4, 3600.0, scheme)).await;
        let dir = tempfile::tempdir().unwrap();
        let job = job(format!("{}/live.mpd", server.base), StreamFormat::Dash, dir.path(), None);
        let outcome = run(job).await.0.unwrap_or_else(|e| panic!("{scheme}: {e}"));
        let video = fragments(&std::fs::read(&outcome.path).unwrap(), 1);
        assert!([2, 3].contains(&video[0]), "{scheme}: {video:?}");
        assert_eq!(video, (video[0]..=7).collect::<Vec<_>>(), "{scheme}");
        if scheme != "direct" {
            assert!(server.hits("/time") >= 1, "{scheme}: the server's clock was read");
        }
    }
}

#[test]
fn iso_times() {
    assert_eq!(iso(0.0), "1970-01-01T00:00:00.000Z");
    assert_eq!(iso(951_782_400.25), "2000-02-29T00:00:00.250Z");
}

/// A VOD HLS stream of 500-byte MPEG-TS segments, one and a half seconds each; those from
/// `late` on wait while `hold` is set.
fn vod_hls(count: u64, late: u64, hold: Arc<AtomicBool>) -> Handler {
    let segment =
        |seq: u64| -> Vec<u8> { (0..500).map(|j| u8::try_from((seq * 7 + j) % 251).unwrap()).collect() };
    Arc::new(move |path: &str| {
        if path == "/film.m3u8" {
            let mut text = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-PLAYLIST-TYPE:VOD\n");
            for seq in 0..count {
                writeln!(text, "#EXTINF:1.5,\ns{seq}.ts").unwrap();
            }
            text.push_str("#EXT-X-ENDLIST\n");
            return Ok(text.into_bytes());
        }
        let seq: u64 = path
            .strip_prefix("/s")
            .and_then(|p| p.strip_suffix(".ts"))
            .and_then(|s| s.parse().ok())
            .filter(|&s| s < count)
            .ok_or(404u16)?;
        // On a blocking thread (see `common`), so waiting here stalls nothing else.
        while seq >= late && hold.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(segment(seq))
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stopped_download_plays_what_it_saved_without_downloading() {
    let hold = Arc::new(AtomicBool::new(true));
    let server = serve(vod_hls(6, 4, Arc::clone(&hold))).await;
    let dir = tempfile::tempdir().unwrap();
    let job = job(format!("{}/film.m3u8", server.base), StreamFormat::Hls, dir.path(), Some("film"));
    let (tx, rx) = tokio::sync::watch::channel(haul_media::Progress::default());
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let download = tokio::spawn(haul_media::download(job.clone(), tx, async {
        let _ = stop_rx.await;
    }));
    assert!(eventually(Duration::from_mins(1), || rx.borrow().segments_done >= 4).await);
    stop_tx.send(()).unwrap();
    let stopped = tokio::time::timeout(Duration::from_mins(1), download).await.expect("stops");
    assert!(matches!(stopped.unwrap(), Err(haul_media::Error::Stopped)));
    let out = rx.borrow().path.clone().unwrap();
    assert_eq!(out, dir.path().join("film.ts"));

    // Paused: what's saved plays as one segment of its length, and nothing is fetched.
    let before: usize = (0..6).map(|s| server.hits(&format!("/s{s}.ts"))).sum();
    let saved = Growing::saved(&out).expect("something to play");
    assert!(saved.playable());
    let stream = StreamServer::start().unwrap();
    let url = stream.add("film.m3u8", Arc::new(GrowingStream::new(saved)));
    let master = String::from_utf8(get(&url).await.unwrap()).unwrap();
    assert!(master.contains("_t0.m3u8"), "{master}");
    let list = String::from_utf8(get(&sibling(&url, "_t0.m3u8")).await.unwrap()).unwrap();
    assert!(list.contains("#EXTINF:6.000,\n_t0_0.ts") && list.ends_with("#EXT-X-ENDLIST\n"), "{list}");
    let played = get(&sibling(&url, "_t0_0.ts")).await.unwrap();
    assert_eq!(played.len(), 4 * 500);
    let whole: Vec<u8> =
        (0..4u64).flat_map(|seq| (0..500).map(move |j| u8::try_from((seq * 7 + j) % 251).unwrap())).collect();
    assert_eq!(played, whole);
    let after: usize = (0..6).map(|s| server.hits(&format!("/s{s}.ts"))).sum();
    assert_eq!(before, after, "playing it downloaded nothing");

    // Resumed while it's being played: the download carries on, and the player's view of what
    // was saved still reads after the part file is renamed into place.
    hold.store(false, Ordering::SeqCst);
    let mut job = job;
    job.resume = Some(out.clone());
    let outcome = tokio::time::timeout(Duration::from_mins(2), run(job)).await.expect("finishes").0.unwrap();
    assert_eq!(outcome.path, out);
    assert_eq!(std::fs::read(&out).unwrap().len(), 6 * 500);
    assert_eq!(get(&sibling(&url, "_t0_0.ts")).await.unwrap(), whole);
    assert!(Growing::saved(&out).is_none(), "nothing unfinished once it's done");
}

#[tokio::test(flavor = "multi_thread")]
async fn manifests_say_whether_they_are_live() {
    let http = || haul_http::HttpConfig { http3: haul_http::Http3::Off, ..haul_http::HttpConfig::default() };
    let live = serve(live_hls(Instant::now(), 1000)).await;
    let probe = haul_media::probe(&format!("{}/master.m3u8", live.base), http()).await.unwrap();
    assert_eq!((probe.format, probe.live, probe.duration), (StreamFormat::Hls, true, None));
    assert_eq!(probe.variants, [haul_media::ProbeVariant { bandwidth: 100_000, resolution: None }]);

    let vod = serve(vod_hls(6, 6, Arc::new(AtomicBool::new(false)))).await;
    let probe = haul_media::probe(&format!("{}/film.m3u8", vod.base), http()).await.unwrap();
    assert_eq!((probe.live, probe.duration, probe.variants.len()), (false, Some(9.0), 0));

    let dash = serve(two_periods(4, true, false)).await;
    let probe = haul_media::probe(&format!("{}/live.mpd", dash.base), http()).await.unwrap();
    assert_eq!((probe.format, probe.live), (StreamFormat::Dash, true));
}
