//! Video pages through `yt-dlp`, when it's installed: `yt-dlp -J` lists the formats, and the
//! chosen one downloads through Haul (plain HTTP, HLS, DASH) or, for anything else (merged
//! formats, site-specific protocols), through yt-dlp itself. The browser's cookies go along in
//! a private cookie file that is deleted afterwards.

use std::{
    fmt::Write as _,
    io::Write as _,
    path::{Path, PathBuf},
    process::Stdio,
};

use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
};
use url::Url;

use crate::Error;

/// `yt-dlp` on PATH, if any.
pub fn find() -> Option<PathBuf> {
    find_in(&std::env::var_os("PATH")?)
}

/// `yt-dlp` in one of the directories of `search` (a PATH-style list), if any.
pub fn find_in(search: &std::ffi::OsStr) -> Option<PathBuf> {
    let name = format!("yt-dlp{}", std::env::consts::EXE_SUFFIX);
    std::env::split_paths(search).map(|dir| dir.join(&name)).find(|p| p.is_file())
}

/// What a page offers.
#[derive(Debug, Clone, PartialEq)]
pub struct Info {
    pub title: Option<String>,
    /// Seconds.
    pub duration: Option<f64>,
    pub formats: Vec<Format>,
    /// The format yt-dlp would pick, e.g. `137+140` (video and audio merged).
    pub best: Option<String>,
    /// A live stream, being broadcast now.
    pub live: bool,
    /// The link is a playlist or channel (`formats` is then empty).
    pub playlist: Option<Playlist>,
}

/// A playlist or channel, as `yt-dlp -J --flat-playlist` lists it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Playlist {
    pub id: Option<String>,
    pub title: Option<String>,
    /// e.g. `ArchiveOrg`.
    pub extractor: String,
    pub entries: Vec<Entry>,
}

/// One video of a playlist.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Entry {
    pub id: String,
    /// Its own page.
    pub url: String,
    pub title: Option<String>,
    /// Seconds.
    pub duration: Option<f64>,
    pub size: Option<u64>,
    /// `YYYYMMDD`.
    pub date: Option<String>,
    /// The video's extractor (`ie_key`), for yt-dlp's download archive.
    pub extractor: Option<String>,
}

/// How politely to list a playlist.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Listing {
    /// Seconds yt-dlp waits between the requests it makes while listing.
    pub sleep: f64,
    /// List at most this many entries.
    pub max: Option<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Format {
    pub id: String,
    pub ext: String,
    /// `https`, `m3u8_native`, `http_dash_segments`, ...
    pub protocol: String,
    pub url: Option<String>,
    /// Headers the URL needs (yt-dlp's `http_headers`).
    pub headers: Vec<(String, String)>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Kbit/s.
    pub bitrate: Option<f64>,
    pub size: Option<u64>,
    pub video: bool,
    pub audio: bool,
    /// yt-dlp's description, e.g. `1080p`.
    pub note: Option<String>,
}

impl Format {
    /// How Haul can download it itself, if it can.
    pub(crate) fn native(&self) -> Option<Native> {
        let url = self.url.as_deref().filter(|u| u.starts_with("http"))?;
        let kind = match self.protocol.as_str() {
            "https" | "http" => NativeKind::File,
            "m3u8" | "m3u8_native" => NativeKind::Hls,
            _ => return None,
        };
        Some(Native { url: url.to_owned(), kind, headers: self.headers.clone() })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NativeKind {
    File,
    Hls,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Native {
    pub(crate) url: String,
    pub(crate) kind: NativeKind,
    pub(crate) headers: Vec<(String, String)>,
}

impl Info {
    pub fn format(&self, id: &str) -> Option<&Format> {
        self.formats.iter().find(|f| f.id == id)
    }
}

/// Parses `yt-dlp -J` output.
pub fn parse(json: &[u8]) -> Result<Info, Error> {
    let v: Value =
        serde_json::from_slice(json).map_err(|e| Error::Ytdlp(format!("unexpected output: {e}")))?;
    let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    let num = |v: &Value, k: &str| v.get(k).and_then(Value::as_f64);
    let int = |v: &Value, k: &str| v.get(k).and_then(Value::as_u64);
    let codec = |v: &Value, k: &str| text(v, k).is_some_and(|c| c != "none");
    let formats = v.get("formats").and_then(Value::as_array).map_or_default(|list| {
        list.iter()
            .filter_map(|f| {
                Some(Format {
                    id: text(f, "format_id")?,
                    ext: text(f, "ext").unwrap_or_default(),
                    protocol: text(f, "protocol").unwrap_or_default(),
                    url: text(f, "url"),
                    headers: f.get("http_headers").and_then(Value::as_object).map_or_default(|h| {
                        h.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect()
                    }),
                    width: int(f, "width").and_then(|w| u32::try_from(w).ok()),
                    height: int(f, "height").and_then(|h| u32::try_from(h).ok()),
                    bitrate: num(f, "tbr"),
                    size: int(f, "filesize").or_else(|| int(f, "filesize_approx")),
                    video: codec(f, "vcodec"),
                    audio: codec(f, "acodec"),
                    note: text(f, "format_note").or_else(|| text(f, "format")),
                })
            })
            .collect()
    });
    if v.get("_type").and_then(Value::as_str) == Some("playlist") {
        return Ok(Info {
            title: text(&v, "title"),
            duration: None,
            formats: Vec::new(),
            best: None,
            live: false,
            playlist: Some(playlist(&v)),
        });
    }
    let live = v.get("is_live").and_then(Value::as_bool).unwrap_or(false)
        || text(&v, "live_status").is_some_and(|s| s == "is_live");
    Ok(Info {
        title: text(&v, "title"),
        duration: num(&v, "duration"),
        formats,
        best: text(&v, "format_id"),
        live,
        playlist: None,
    })
}

fn playlist(v: &Value) -> Playlist {
    let text =
        |v: &Value, k: &str| v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    let entries = v.get("entries").and_then(Value::as_array).map_or_default(|list| {
        list.iter()
            .filter_map(|e| {
                let id = text(e, "id")?;
                let url =
                    text(e, "webpage_url").or_else(|| text(e, "url")).filter(|u| u.starts_with("http"))?;
                let int = |k: &str| e.get(k).and_then(Value::as_u64);
                let date = text(e, "upload_date")
                    .filter(|d| d.len() == 8 && d.bytes().all(|b| b.is_ascii_digit()))
                    .or_else(|| int("timestamp").or_else(|| int("release_timestamp")).map(ymd));
                Some(Entry {
                    id,
                    url,
                    title: text(e, "title"),
                    duration: e.get("duration").and_then(Value::as_f64),
                    size: int("filesize").or_else(|| int("filesize_approx")),
                    date,
                    extractor: text(e, "ie_key").or_else(|| text(e, "extractor_key")),
                })
            })
            .collect()
    });
    Playlist {
        id: text(v, "id"),
        title: text(v, "title"),
        extractor: text(v, "extractor_key").unwrap_or_else(|| "Generic".to_owned()),
        entries,
    }
}

/// `YYYYMMDD` of a Unix time (UTC).
fn ymd(secs: u64) -> String {
    // Howard Hinnant's days-to-civil.
    let days = i64::try_from(secs / 86_400).unwrap_or(0) + 719_468;
    let era = days.div_euclid(146_097);
    let doe = days.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}{month:02}{day:02}")
}

/// Arguments that pass the browser's cookies, user agent and referer along. The cookie file
/// is deleted when the guard drops.
fn browser_args(url: &str, headers: &[(String, String)]) -> Result<(Vec<String>, Option<CookieFile>), Error> {
    let mut args = Vec::new();
    let mut cookies = None;
    for (name, value) in headers {
        match name.to_ascii_lowercase().as_str() {
            "user-agent" => args.extend(["--user-agent".to_owned(), value.clone()]),
            "referer" => args.extend(["--referer".to_owned(), value.clone()]),
            "cookie" => {
                let file = CookieFile::write(url, value)?;
                args.extend(["--cookies".to_owned(), file.0.to_string_lossy().into_owned()]);
                cookies = Some(file);
            }
            _ => args.extend(["--add-header".to_owned(), format!("{name}:{value}")]),
        }
    }
    Ok((args, cookies))
}

/// The browser's `Cookie` header as a Netscape cookie file for the page's site, readable only
/// by us.
#[derive(Debug)]
struct CookieFile(PathBuf);

impl CookieFile {
    fn write(url: &str, header: &str) -> Result<Self, Error> {
        let host = Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_owned)).unwrap_or_default();
        let secure = if url.starts_with("https") { "TRUE" } else { "FALSE" };
        let mut text = String::from("# Netscape HTTP Cookie File\n");
        for pair in header.split(';') {
            let Some((name, value)) = pair.trim().split_once('=') else { continue };
            let _ = writeln!(text, ".{host}\tTRUE\t/\t{secure}\t0\t{}\t{}", name.trim(), value.trim());
        }
        let n =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let path = std::env::temp_dir().join(format!("haul-cookies-{}-{n}.txt", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&path)?;
        let cookie_file = Self(path);
        let written = file.write_all(text.as_bytes());
        drop(file);
        written?;
        Ok(cookie_file)
    }
}

impl Drop for CookieFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Asks yt-dlp what `url` offers.
pub async fn resolve(ytdlp: &Path, url: &str, headers: &[(String, String)]) -> Result<Info, Error> {
    let (args, _cookies) = browser_args(url, headers)?;
    let output = Command::new(ytdlp)
        // A playlist or channel is only named here (its first entry, unresolved): whether to list
        // it is the site policy's call, and listing is a separate, polite step.
        .args(["-J", "--no-playlist", "--no-warnings", "--flat-playlist", "--playlist-items", "1"])
        .args(args)
        .arg("--")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| Error::Ytdlp(e.to_string()))?;
    if !output.status.success() {
        return Err(Error::Ytdlp(last_error(&output.stderr)));
    }
    parse(&output.stdout)
}

/// Lists a playlist or channel's videos without resolving each one (`--flat-playlist`),
/// sleeping between yt-dlp's requests.
pub async fn list(
    ytdlp: &Path,
    url: &str,
    headers: &[(String, String)],
    listing: Listing,
) -> Result<Playlist, Error> {
    let (args, _cookies) = browser_args(url, headers)?;
    let mut command = Command::new(ytdlp);
    command
        .args(["-J", "--flat-playlist", "--yes-playlist", "--no-warnings"])
        .arg("--sleep-requests")
        .arg(format!("{:.1}", listing.sleep.max(0.0)));
    if let Some(max) = listing.max {
        command.arg("--playlist-items").arg(format!("1:{}", max.max(1)));
    }
    let output = command
        .args(args)
        .arg("--")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| Error::Ytdlp(e.to_string()))?;
    if !output.status.success() {
        return Err(Error::Ytdlp(last_error(&output.stderr)));
    }
    parse(&output.stdout)?.playlist.ok_or_else(|| Error::Ytdlp("not a playlist".into()))
}

/// yt-dlp's download archive line for an entry (`archiveorg abc123`).
pub fn archive_line(entry_extractor: &str, id: &str) -> String {
    format!("{} {id}", entry_extractor.to_ascii_lowercase())
}

pub(crate) fn last_error(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let line = text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("failed");
    line.trim_start_matches("ERROR:").trim().to_owned()
}

/// Lets yt-dlp download `format` of `url` into `dir` as `<stem>.<ext>`; reports bytes as it
/// goes and returns the file. Its `.part` files are its own to resume.
#[expect(clippy::too_many_arguments, reason = "one call site, all distinct")]
pub(crate) async fn fetch(
    ytdlp: &Path,
    url: &str,
    format: Option<&str>,
    headers: &[(String, String)],
    dir: &Path,
    stem: &str,
    ffmpeg: Option<&Path>,
    mut progress: impl FnMut(u64, Option<u64>),
) -> Result<PathBuf, Error> {
    let (args, _cookies) = browser_args(url, headers)?;
    let template = dir.join(format!("{}.%(ext)s", stem.replace('%', "%%")));
    let mut command = Command::new(ytdlp);
    command
        .args(["--no-playlist", "--no-warnings", "--newline", "--no-simulate", "--continue"])
        .args(["--progress-template", "download:HAUL %(progress.downloaded_bytes)s %(progress.total_bytes)s %(progress.total_bytes_estimate)s"])
        .args(["--print", "after_move:HAULFILE %(filepath)s"])
        .args(args)
        .arg("-o")
        .arg(&template);
    if let Some(f) = format {
        command.args(["-f", f]);
    }
    if let Some(ffmpeg) = ffmpeg {
        command.arg("--ffmpeg-location").arg(ffmpeg);
    }
    let mut child = command
        .arg("--")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| Error::Ytdlp(e.to_string()))?;
    let stdout = child.stdout.take().ok_or_else(|| Error::Ytdlp("no output".into()))?;
    let stderr = child.stderr.take().ok_or_else(|| Error::Ytdlp("no output".into()))?;
    let errors = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        let mut last = Vec::new();
        while let Ok(Some(line)) = lines.next_line().await {
            last = line.into_bytes();
        }
        last
    });
    let mut lines = BufReader::new(stdout).lines();
    let mut file = None;
    while let Some(line) = lines.next_line().await? {
        if let Some(rest) = line.strip_prefix("HAUL ") {
            let mut parts = rest.split_whitespace().map(|p| p.parse::<f64>().ok());
            let done = parts.next().flatten();
            let total = parts.next().flatten().or_else(|| parts.next().flatten());
            #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "byte counts")]
            if let Some(done) = done {
                progress(done as u64, total.map(|t| t as u64));
            }
        } else if let Some(path) = line.strip_prefix("HAULFILE ") {
            file = Some(PathBuf::from(path));
        }
    }
    let status = child.wait().await?;
    let stderr = errors.await.unwrap_or_default();
    if !status.success() {
        return Err(Error::Ytdlp(last_error(&stderr)));
    }
    file.ok_or_else(|| Error::Ytdlp("yt-dlp didn't say where it saved the file".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_from_json() {
        let json = br#"{"title":"Clip","duration":12.5,"format_id":"22+140","formats":[
            {"format_id":"140","ext":"m4a","protocol":"https","url":"https://cdn/a","vcodec":"none","acodec":"mp4a.40.2","tbr":129.5,"filesize":1000},
            {"format_id":"hls-720","ext":"mp4","protocol":"m3u8_native","url":"https://cdn/v.m3u8","vcodec":"avc1","acodec":"mp4a","height":720,"width":1280,
             "http_headers":{"User-Agent":"UA","Referer":"https://site/"}},
            {"ext":"mp4"}]}"#;
        let info = parse(json).unwrap();
        assert_eq!(
            (info.title.as_deref(), info.duration, info.best.as_deref()),
            (Some("Clip"), Some(12.5), Some("22+140"))
        );
        assert_eq!(info.formats.len(), 2);
        let audio = info.format("140").unwrap();
        assert!(audio.audio && !audio.video);
        assert_eq!(audio.native().unwrap().kind, NativeKind::File);
        let hls = info.format("hls-720").unwrap();
        assert_eq!((hls.width, hls.height), (Some(1280), Some(720)));
        assert_eq!(hls.native().unwrap().kind, NativeKind::Hls);
        assert!(hls.headers.contains(&("Referer".into(), "https://site/".into())));
        assert!(!info.live);
        assert!(parse(br#"{"title":"News","is_live":true,"formats":[]}"#).unwrap().live);
        assert!(parse(br#"{"live_status":"is_live"}"#).unwrap().live);
        assert!(!parse(br#"{"live_status":"was_live"}"#).unwrap().live);
    }

    #[test]
    fn playlists_from_json() {
        let json = br#"{"_type":"playlist","id":"PL1","title":"Talks","extractor_key":"ArchiveOrg","entries":[
            {"_type":"url","ie_key":"ArchiveOrg","id":"a","url":"https://archive.org/details/a","title":"One","duration":61.0,"upload_date":"20240102"},
            {"_type":"url","id":"b","url":"https://archive.org/details/b","timestamp":1700000000,"filesize_approx":5000},
            {"_type":"url","id":"c","url":"c-only-an-id"},
            {"_type":"url","url":"https://x/no-id"}]}"#;
        let info = parse(json).unwrap();
        assert_eq!(info.formats, []);
        let p = info.playlist.unwrap();
        assert_eq!(
            (p.id.as_deref(), p.title.as_deref(), p.extractor.as_str()),
            (Some("PL1"), Some("Talks"), "ArchiveOrg")
        );
        assert_eq!(p.entries.len(), 2, "entries need an id and a web link");
        assert_eq!(p.entries[0].date.as_deref(), Some("20240102"));
        assert_eq!(p.entries[0].extractor.as_deref(), Some("ArchiveOrg"));
        assert_eq!(p.entries[1].date.as_deref(), Some("20231114"));
        assert_eq!(p.entries[1].size, Some(5000));
        assert_eq!(archive_line("Youtube", "x1"), "youtube x1");
        assert_eq!(ymd(0), "19700101");
        assert_eq!(ymd(951_782_400), "20000229");
    }

    #[test]
    fn cookie_file_is_private_and_removed() {
        let file = CookieFile::write("https://www.site.example/watch?v=1", "a=1; b=two").unwrap();
        let path = file.0.clone();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(".www.site.example\tTRUE\t/\tTRUE\t0\tb\ttwo"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        drop(file);
        assert!(!path.exists());
    }
}
