//! Live HLS recording, resuming, remuxing and native DASH, against local servers.

#![allow(clippy::unwrap_used, clippy::print_stderr)]

mod common;

use std::{
    collections::HashMap,
    fmt::Write as _,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use common::*;
use haul_media::{Error, StreamFormat};

fn segment(seq: u64, len: usize) -> Vec<u8> {
    (0..len).map(|j| u8::try_from((seq * 7 + j as u64) % 251).unwrap()).collect()
}

/// A live playlist whose window of 4 one-second segments moves on every second; it ends after
/// `last` if given.
fn live_handler(started: Instant, last: Option<u64>) -> Handler {
    Arc::new(move |path: &str| {
        let now = started.elapsed().as_secs() + 10;
        let now = last.map_or(now, |l| now.min(l));
        if path == "/live.m3u8" {
            let first = now.saturating_sub(3);
            let mut text = format!("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{first}\n");
            for seq in first..=now {
                writeln!(text, "#EXTINF:1.0,\ns{seq}.ts").unwrap();
            }
            if last.is_some_and(|l| now >= l) {
                text.push_str("#EXT-X-ENDLIST\n");
            }
            return Ok(text.into_bytes());
        }
        let seq: u64 = path
            .strip_prefix("/s")
            .and_then(|p| p.strip_suffix(".ts"))
            .and_then(|n| n.parse().ok())
            .ok_or(404u16)?;
        if seq > now { Err(404) } else { Ok(segment(seq, 1000)) }
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn records_live_for_a_duration_as_the_window_moves() {
    let server = serve(live_handler(Instant::now(), None)).await;
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(format!("{}/live.m3u8", server.base), StreamFormat::Hls, dir.path(), Some("news"));
    job.record_for = Some(Duration::from_secs(5));
    let started = Instant::now();
    let (result, progress) = run(job).await;
    let outcome = result.unwrap();
    assert_eq!(outcome.path, dir.path().join("news.ts"));
    let data = std::fs::read(&outcome.path).unwrap();
    assert_eq!(data.len(), 5000, "five one-second segments");
    // Consecutive segments, starting three back from the live edge.
    let first = (0..100).find(|&s| data[..1000] == segment(s, 1000)).unwrap();
    for (k, chunk) in data.chunks(1000).enumerate() {
        assert_eq!(chunk, segment(first + k as u64, 1000), "segment {k}");
    }
    assert!(started.elapsed() >= Duration::from_secs(1), "it waited for the window to move");
    assert_eq!(progress.recorded, Some(Duration::from_secs(5)));
    assert!(server.hits("/live.m3u8") >= 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn live_recording_ends_with_the_stream_or_when_stopped() {
    // The stream ends: everything up to its last segment is kept.
    let server = serve(live_handler(Instant::now(), Some(12))).await;
    let dir = tempfile::tempdir().unwrap();
    let (result, _) =
        run(job(format!("{}/live.m3u8", server.base), StreamFormat::Hls, dir.path(), None)).await;
    let outcome = result.unwrap();
    let data = std::fs::read(&outcome.path).unwrap();
    assert_eq!(&data[data.len() - 1000..], segment(12, 1000));

    // Stopped by the user: the recording so far is saved, not thrown away.
    let server = serve(live_handler(Instant::now(), None)).await;
    let dir = tempfile::tempdir().unwrap();
    let job = job(format!("{}/live.m3u8", server.base), StreamFormat::Hls, dir.path(), Some("show"));
    let (tx, _rx) = tokio::sync::watch::channel(haul_media::Progress::default());
    let outcome =
        haul_media::download(job, tx, tokio::time::sleep(Duration::from_millis(2500))).await.unwrap();
    assert_eq!(outcome.path, dir.path().join("show.ts"));
    assert!(std::fs::read(&outcome.path).unwrap().len() >= 3000);
    let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names, ["show.ts"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_download_resumes_where_it_stopped() {
    let segs: Vec<_> = (0..20).map(|i| segment(i, 5000)).collect();
    let mut playlist = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n");
    for i in 0..20 {
        writeln!(playlist, "#EXTINF:2.0,\nseg{i}.ts").unwrap();
    }
    playlist.push_str("#EXT-X-ENDLIST\n");
    let broken = Arc::new(AtomicBool::new(true));
    let (b, segs2) = (Arc::clone(&broken), segs.clone());
    let server = serve(Arc::new(move |path: &str| {
        if path == "/v/index.m3u8" {
            return Ok(playlist.clone().into_bytes());
        }
        let i: usize = path
            .strip_prefix("/v/seg")
            .and_then(|p| p.strip_suffix(".ts"))
            .and_then(|n| n.parse().ok())
            .ok_or(404u16)?;
        // The server falls over halfway (a temporary failure).
        if i >= 12 && b.load(Ordering::SeqCst) { Err(503) } else { segs2.get(i).cloned().ok_or(404) }
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let url = format!("{}/v/index.m3u8", server.base);
    let (first, progress) = run(job(url.clone(), StreamFormat::Hls, dir.path(), Some("talk"))).await;
    let error = first.unwrap_err();
    assert!(error.is_transient(), "{error:?}");
    let path = progress.path.unwrap();
    assert_eq!(path, dir.path().join("talk.ts"));
    assert!(dir.path().join("talk.ts.haulmedia").exists(), "progress is kept");

    broken.store(false, Ordering::SeqCst);
    let mut again = job(url, StreamFormat::Hls, dir.path(), Some("talk"));
    again.resume = Some(path.clone());
    let (second, progress) = run(again).await;
    let outcome = second.unwrap();
    assert_eq!(outcome.path, path);
    assert_eq!(std::fs::read(&path).unwrap(), segs.concat());
    for i in 0..12 {
        assert_eq!(server.hits(&format!("/v/seg{i}.ts")), 1, "segment {i} was fetched once");
    }
    assert_eq!((progress.segments_done, progress.segments), (20, 20));
    let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names, ["talk.ts"], "nothing left over");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_saves_progress_for_the_next_run() {
    let segs: Vec<_> = (0..40).map(|i| segment(i, 2000)).collect();
    let mut playlist = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-PLAYLIST-TYPE:VOD\n");
    for i in 0..40 {
        writeln!(playlist, "#EXTINF:2.0,\nseg{i}.ts").unwrap();
    }
    let hold = Arc::new(AtomicBool::new(true));
    let (h, segs2) = (Arc::clone(&hold), segs.clone());
    let server = serve(Arc::new(move |path: &str| {
        if path == "/index.m3u8" {
            return Ok(playlist.clone().into_bytes());
        }
        let i: usize = path
            .strip_prefix("/seg")
            .and_then(|p| p.strip_suffix(".ts"))
            .and_then(|n| n.parse().ok())
            .ok_or(404u16)?;
        while i >= 25 && h.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(20));
        }
        segs2.get(i).cloned().ok_or(404)
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let url = format!("{}/index.m3u8", server.base);
    let mut job1 = job(url.clone(), StreamFormat::Hls, dir.path(), None);
    job1.parallel = 1;
    let (tx, rx) = tokio::sync::watch::channel(haul_media::Progress::default());
    let stopped = haul_media::download(job1, tx, tokio::time::sleep(Duration::from_millis(1500))).await;
    assert!(matches!(stopped, Err(Error::Stopped)), "{stopped:?}");
    let path = rx.borrow().path.clone().unwrap();
    hold.store(false, Ordering::SeqCst);

    let mut job2 = job(url, StreamFormat::Hls, dir.path(), None);
    job2.resume = Some(path.clone());
    let outcome = run(job2).await.0.unwrap();
    assert_eq!(std::fs::read(&outcome.path).unwrap(), segs.concat());
    assert_eq!(server.hits("/seg3.ts"), 1);
}

/// MPEG-TS HLS from ffmpeg, served locally; `None` without ffmpeg.
fn ts_stream() -> Option<HashMap<String, Vec<u8>>> {
    let src = tempfile::tempdir().unwrap();
    let args = [
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=64x48:rate=10",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440",
        "-t",
        "3",
        "-c:v",
        "mpeg2video",
        "-c:a",
        "mp2",
        "-f",
        "hls",
        "-hls_time",
        "1",
        "-hls_playlist_type",
        "vod",
        "clip.m3u8",
    ];
    ffmpeg(&args, src.path()).then(|| read_dir(src.path()))
}

#[tokio::test(flavor = "multi_thread")]
async fn ts_is_remuxed_to_mp4_when_asked_or_kept_with_a_note() {
    let Some(files) = ts_stream() else { return };
    let server = files_server(files).await;
    let dir = tempfile::tempdir().unwrap();
    let url = format!("{}/clip.m3u8", server.base);

    let mut with = job(url.clone(), StreamFormat::Hls, dir.path(), Some("clip.mp4"));
    with.ffmpeg = None;
    let outcome = run(with).await.0.unwrap();
    assert_eq!(outcome.path, dir.path().join("clip.mp4"));
    assert_eq!(outcome.note, None);
    assert_eq!(streams(&outcome.path), ["video", "audio"]);

    let without = job(url, StreamFormat::Hls, dir.path(), Some("clip.mp4"));
    let outcome = run(without).await.0.unwrap();
    assert_eq!(outcome.path, dir.path().join("clip.ts"));
    assert!(outcome.note.unwrap().contains("ffmpeg"));
    let mut names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    names.sort();
    assert_eq!(names, ["clip.mp4", "clip.ts"]);
}

async fn files_server(files: HashMap<String, Vec<u8>>) -> Server {
    common::files(files).await
}

/// DASH from ffmpeg in one style (`-use_template`, `-single_file`, ...); `None` without ffmpeg.
fn dash_stream(style: &[&str]) -> Option<HashMap<String, Vec<u8>>> {
    let src = tempfile::tempdir().unwrap();
    let mut args = vec![
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=160x120:rate=10",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440",
        "-t",
        "4",
        "-c:v",
        "mpeg4",
        "-c:a",
        "aac",
        "-seg_duration",
        "1",
    ];
    args.extend_from_slice(style);
    args.extend_from_slice(&["-f", "dash", "m.mpd"]);
    ffmpeg(&args, src.path()).then(|| read_dir(src.path()))
}

#[tokio::test(flavor = "multi_thread")]
async fn native_dash_in_every_addressing_style() {
    let styles: [&[&str]; 3] = [
        &["-use_template", "1", "-use_timeline", "1"],
        &["-single_file", "1"],
        &["-use_template", "0", "-use_timeline", "0"],
    ];
    for style in styles {
        let Some(files) = dash_stream(style) else { return };
        let server = files_server(files).await;
        let dir = tempfile::tempdir().unwrap();
        let url = format!("{}/m.mpd", server.base);

        let mut muxed = job(url.clone(), StreamFormat::Dash, dir.path(), Some("film"));
        muxed.ffmpeg = None;
        let outcome = run(muxed).await.0.unwrap();
        assert_eq!(outcome.path, dir.path().join("film.mp4"), "{style:?}");
        assert_eq!(streams(&outcome.path), ["video", "audio"], "{style:?}");

        let apart = run(job(url, StreamFormat::Dash, dir.path(), Some("film"))).await.0.unwrap();
        assert_eq!(apart.path, dir.path().join("film.video.mp4"));
        assert_eq!(apart.extra, [dir.path().join("film.audio.mp4")]);
        assert!(apart.note.unwrap().contains("ffmpeg"));
        assert_eq!(streams(&apart.path), ["video"]);
        assert_eq!(streams(&apart.extra[0]), ["audio"]);
    }
}

/// Top-level MP4 boxes: (type, offset, size).
fn boxes(data: &[u8]) -> Vec<(String, usize, usize)> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos + 8 <= data.len() {
        let size = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
        out.push((String::from_utf8_lossy(&data[pos + 4..pos + 8]).into_owned(), pos, size));
        if size < 8 {
            break;
        }
        pos += size;
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn dash_segment_base_is_split_by_its_sidx() {
    let src = tempfile::tempdir().unwrap();
    let args = [
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=160x120:rate=10",
        "-t",
        "4",
        "-c:v",
        "mpeg4",
        "-g",
        "10",
        "-movflags",
        "frag_keyframe+empty_moov+default_base_moof+global_sidx",
        "v.mp4",
    ];
    if !ffmpeg(&args, src.path()) {
        return;
    }
    let video = std::fs::read(src.path().join("v.mp4")).unwrap();
    let top = boxes(&video);
    let moov = top.iter().find(|b| b.0 == "moov").unwrap();
    let sidx = top.iter().find(|b| b.0 == "sidx").unwrap();
    let mpd = format!(
        r#"<?xml version="1.0"?><MPD type="static" mediaPresentationDuration="PT4S"><Period>
<AdaptationSet contentType="video" mimeType="video/mp4"><Representation id="v" bandwidth="1">
<BaseURL>v.mp4</BaseURL><SegmentBase indexRange="{}-{}"><Initialization range="0-{}"/></SegmentBase>
</Representation></AdaptationSet></Period></MPD>"#,
        sidx.1,
        sidx.1 + sidx.2 - 1,
        moov.1 + moov.2 - 1
    );
    let mut files = HashMap::new();
    files.insert("/v.mp4".to_owned(), video.clone());
    files.insert("/m.mpd".to_owned(), mpd.into_bytes());
    let server = files_server(files).await;
    let dir = tempfile::tempdir().unwrap();
    let outcome =
        run(job(format!("{}/m.mpd", server.base), StreamFormat::Dash, dir.path(), None)).await.0.unwrap();
    let got = std::fs::read(&outcome.path).unwrap();
    // The init section, the index and every fragment the index lists, in order (a trailing
    // random-access box isn't media).
    let end = top.iter().find(|b| b.0 == "mfra").map_or(video.len(), |b| b.1);
    assert!(got == video[..end], "{} of {} bytes", got.len(), end);
    assert!(server.hits("/v.mp4") > 3, "fetched by ranges, fragment by fragment");
    assert_eq!(streams(&outcome.path), ["video"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn dash_drm_is_refused() {
    let mut files = HashMap::new();
    files.insert(
        "/m.mpd".to_owned(),
        br#"<MPD type="static"><Period><AdaptationSet contentType="video"><ContentProtection schemeIdUri="urn:mpeg:dash:mp4protection:2011" value="cenc"/><Representation id="1" bandwidth="1"/></AdaptationSet></Period></MPD>"#.to_vec(),
    );
    let server = files_server(files).await;
    let dir = tempfile::tempdir().unwrap();
    let (result, _) = run(job(format!("{}/m.mpd", server.base), StreamFormat::Dash, dir.path(), None)).await;
    assert!(matches!(result, Err(Error::Drm(_))), "{result:?}");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn segments_share_connections() {
    let mut files = HashMap::new();
    let mut playlist = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:1\n");
    for i in 0..300 {
        writeln!(playlist, "#EXTINF:1.0,\ns{i}.ts").unwrap();
        files.insert(format!("/s{i}.ts"), segment(i, 2000));
    }
    playlist.push_str("#EXT-X-ENDLIST\n");
    files.insert("/p.m3u8".to_owned(), playlist.into_bytes());
    let server = files_server(files).await;
    let dir = tempfile::tempdir().unwrap();
    let started = Instant::now();
    let outcome =
        run(job(format!("{}/p.m3u8", server.base), StreamFormat::Hls, dir.path(), None)).await.0.unwrap();
    let rate = 300.0 / started.elapsed().as_secs_f64();
    eprintln!("300 segments at {rate:.0} segments/s over {} connections", *server.conns.lock().unwrap());
    assert_eq!(std::fs::metadata(&outcome.path).unwrap().len(), 600_000);
    assert!(*server.conns.lock().unwrap() <= 8, "connections are reused across segments");
}
