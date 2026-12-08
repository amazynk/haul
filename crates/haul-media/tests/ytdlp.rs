//! Pages through a fake `yt-dlp` that answers with fixture JSON and records how it was called.

#![allow(clippy::unwrap_used)]

mod common;

use std::{collections::HashMap, fmt::Write as _, path::Path};

use common::*;
use haul_media::{Error, StreamFormat, ytdlp};

/// Writes an executable `yt-dlp` that logs its arguments (and the cookie file it was given)
/// to `log`, prints `json` for `-J`, and otherwise "downloads" by writing a file and saying where.
fn fake_ytdlp(dir: &Path, json: &str) -> std::path::PathBuf {
    let script = dir.join("yt-dlp");
    let log = dir.join("log");
    let body = format!(
        r#"#!/bin/sh
echo "$@" >> '{log}'
prev=""
out=""
for a in "$@"; do
  if [ "$prev" = "--cookies" ]; then cat "$a" >> '{log}'; fi
  if [ "$prev" = "-o" ]; then out="$a"; fi
  prev="$a"
done
case " $* " in
  *" -J "*) cat <<'JSON'
{json}
JSON
  ;;
  *) file=$(printf '%s' "$out" | sed 's/%(ext)s/mkv/')
     printf 'merged' > "$file"
     echo "HAUL 3 6 NA"
     echo "HAUL 6 6 NA"
     echo "HAULFILE $file" ;;
esac
"#,
        log = log.display()
    );
    std::fs::write(&script, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    script
}

/// Scripts must be executable, so they live under the target directory, not /tmp.
fn scratch() -> tempfile::TempDir {
    tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap()
}

fn page_json(base: &str) -> String {
    format!(
        r#"{{"title":"A: Talk/Show","duration":3,"format_id":"137+140","formats":[
  {{"format_id":"140","ext":"m4a","protocol":"https","url":"{base}/audio.m4a","vcodec":"none","acodec":"mp4a.40.2","http_headers":{{"X-Site":"yes"}}}},
  {{"format_id":"hls-1","ext":"mp4","protocol":"m3u8_native","url":"{base}/v.m3u8","vcodec":"avc1","acodec":"mp4a"}},
  {{"format_id":"137","ext":"mp4","protocol":"https","url":"{base}/video.mp4","vcodec":"avc1","acodec":"none","height":1080}}
]}}"#
    )
}

fn page_job(dir: &Path, ytdlp: &Path, format: Option<&str>) -> haul_media::Job {
    let mut job = job("https://videos.example/watch?v=1".into(), StreamFormat::Page, dir, None);
    job.ytdlp = Some(ytdlp.to_owned());
    job.format_id = format.map(Into::into);
    job.headers =
        vec![("Cookie".into(), "sid=abc; pref=1".into()), ("User-Agent".into(), "Browser/1".into())];
    job
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(windows, ignore = "the stand-in yt-dlp is a shell script")]
async fn resolves_formats_and_downloads_natively_or_through_ytdlp() {
    let audio: Vec<u8> = (0..300_000u32).map(|i| (i % 249) as u8).collect();
    let mut files = HashMap::new();
    files.insert("/audio.m4a".to_owned(), audio.clone());
    let mut playlist = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:1\n");
    for i in 0..3 {
        writeln!(playlist, "#EXTINF:1,\ns{i}.ts").unwrap();
        files.insert(format!("/s{i}.ts"), vec![i; 500]);
    }
    playlist.push_str("#EXT-X-ENDLIST\n");
    files.insert("/v.m3u8".to_owned(), playlist.into_bytes());
    let server = common::files(files).await;
    let tools = scratch();
    let script = fake_ytdlp(tools.path(), &page_json(&server.base));

    let info =
        ytdlp::resolve(&script, "https://videos.example/watch?v=1", &[("Cookie".into(), "sid=abc".into())])
            .await
            .unwrap();
    assert_eq!(info.title.as_deref(), Some("A: Talk/Show"));
    assert_eq!(info.best.as_deref(), Some("137+140"));
    assert_eq!(info.formats.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(), ["140", "hls-1", "137"]);
    let log = std::fs::read_to_string(tools.path().join("log")).unwrap();
    assert!(log.contains("-J"), "{log}");
    assert!(
        log.contains(".videos.example\tTRUE\t/\tTRUE\t0\tsid\tabc"),
        "the browser's cookies went along: {log}"
    );

    // A plain file: through the engine.
    let dir = tempfile::tempdir().unwrap();
    let outcome = run(page_job(dir.path(), &script, Some("140"))).await.0.unwrap();
    assert_eq!(outcome.path, dir.path().join("A_ Talk_Show.m4a"));
    assert_eq!(std::fs::read(&outcome.path).unwrap(), audio);
    assert!(!haul_engine::part_path(&outcome.path).exists());
    assert!(server.hits("/audio.m4a") >= 1);

    // HLS: through Haul's segment code.
    let outcome = run(page_job(dir.path(), &script, Some("hls-1"))).await.0.unwrap();
    assert_eq!(std::fs::read(&outcome.path).unwrap(), [vec![0; 500], vec![1; 500], vec![2; 500]].concat());

    // Video and audio merged: handed to yt-dlp, with the cookies.
    let outcome = run(page_job(dir.path(), &script, None)).await.0.unwrap();
    assert_eq!(outcome.path, dir.path().join("A_ Talk_Show.mkv"));
    assert_eq!(std::fs::read(&outcome.path).unwrap(), b"merged");
    let log = std::fs::read_to_string(tools.path().join("log")).unwrap();
    let last = log.lines().rev().find(|l| l.contains("--no-simulate")).unwrap();
    assert!(last.contains("-f 137+140") && last.contains("--user-agent Browser/1"), "{last}");
    assert!(log.matches("sid\tabc").count() >= 2);
    // Cookie files don't outlive the run.
    let leftovers = std::fs::read_dir(std::env::temp_dir())
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(&format!("haul-cookies-{}-", std::process::id()))
        })
        .count();
    assert_eq!(leftovers, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn says_when_ytdlp_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("nowhere").join("yt-dlp");
    let (result, _) = run(page_job(dir.path(), &missing, None)).await;
    assert!(matches!(result, Err(Error::NoYtdlp)), "{result:?}");
    assert_eq!(result.unwrap_err().to_string(), haul_media::NO_YTDLP);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(windows, ignore = "the stand-in yt-dlp is a shell script")]
async fn ytdlp_errors_are_reported() {
    let tools = scratch();
    let script = tools.path().join("yt-dlp");
    std::fs::write(&script, "#!/bin/sh\necho 'ERROR: [generic] Unsupported URL: x' >&2\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let error = ytdlp::resolve(&script, "https://x.example/", &[]).await.unwrap_err();
    assert_eq!(error.to_string(), "yt-dlp: [generic] Unsupported URL: x");
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(windows, ignore = "the stand-in yt-dlp is a shell script")]
async fn a_playlist_link_is_never_fetched_as_one_video() {
    let tools = scratch();
    let json = r#"{"_type":"playlist","id":"c","title":"Channel","extractor_key":"YoutubeTab","entries":[]}"#;
    let script = fake_ytdlp(tools.path(), json);
    let dir = tempfile::tempdir().unwrap();
    let err = run(page_job(dir.path(), &script, None)).await.0.unwrap_err();
    assert!(matches!(err, Error::Unsupported(ref why) if why.contains("playlist")), "{err}");
    let log = std::fs::read_to_string(tools.path().join("log")).unwrap();
    assert!(!log.contains("--no-simulate"), "nothing was downloaded: {log}");
    assert!(log.contains("--flat-playlist --playlist-items 1"), "{log}");
}
