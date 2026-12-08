//! Remuxing with an `ffmpeg` found on PATH (never re-encoding).

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
};

use tokio::process::Command;

use crate::Error;

/// `ffmpeg` on PATH, or where package managers put it: an app started from the Finder or a
/// desktop menu doesn't get the shell's PATH.
pub fn find() -> Option<PathBuf> {
    let name = format!("ffmpeg{}", std::env::consts::EXE_SUFFIX);
    let path = std::env::var_os("PATH").map_or_default(|p| std::env::split_paths(&p).collect::<Vec<_>>());
    let usual = ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"].map(PathBuf::from);
    path.into_iter().chain(usual).map(|dir| dir.join(&name)).find(|p| p.is_file())
}

/// Runs ffmpeg with `args`, writing `out` as `format`; stderr's tail becomes the error.
pub(crate) async fn run(ffmpeg: &Path, args: Vec<OsString>, out: &Path, format: &str) -> Result<(), Error> {
    let output = Command::new(ffmpeg)
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .args(["-c", "copy", "-f", format])
        .arg(out)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| Error::Ffmpeg(e.to_string()))?;
    if output.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&output.stderr);
    let tail: Vec<_> = err.lines().rev().take(3).collect();
    let tail: Vec<_> = tail.into_iter().rev().collect();
    Err(Error::Ffmpeg(format!("{}: {}", output.status, tail.join(" / "))))
}

/// Video and audio files into one file: `mp4`, or `matroska` for `WebM` codecs.
pub(crate) async fn merge(
    ffmpeg: &Path,
    video: &Path,
    audio: &Path,
    out: &Path,
    format: &str,
) -> Result<(), Error> {
    let args = ["-i".into(), video.into(), "-i".into(), audio.into()]
        .into_iter()
        .chain(["-map", "0:v:0", "-map", "1:a:0"].map(OsString::from))
        .collect();
    run(ffmpeg, args, out, format).await
}

/// MPEG-TS into MP4, streams copied as they are.
pub(crate) async fn remux(ffmpeg: &Path, input: &Path, out: &Path) -> Result<(), Error> {
    run(ffmpeg, vec!["-i".into(), input.into()], out, "mp4").await
}
