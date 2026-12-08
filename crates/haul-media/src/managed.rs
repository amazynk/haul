//! Haul's own copy of yt-dlp: the official standalone build for this platform, downloaded from
//! yt-dlp's releases into Haul's data folder, checked against the release's `SHA2-256SUMS`, and
//! kept current with `yt-dlp -U` (the standalone builds update and verify themselves).
//!
//! Which copy is used: the configured one, then Haul's own, then one on PATH ([`choose`]).

use std::{
    ffi::OsStr,
    io::Read as _,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use haul_engine::{Download, Options, Progress, Target, part_path};
use haul_http::{HttpConfig, HttpSource};
use haul_types::{Checksum, HashAlgo};
use sha2::{Digest as _, Sha256};
use tokio::{process::Command, sync::watch};

use crate::{Error, ytdlp};

/// Where the release assets are, unless tests point elsewhere.
pub const RELEASES: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/";
/// The release's checksum list, beside the assets.
pub const SUMS: &str = "SHA2-256SUMS";
const SUMS_LIMIT: usize = 64 << 10;
/// `yt-dlp --version`; a standalone build unpacks itself first, so this is generous.
pub const VERSION_TIMEOUT: Duration = Duration::from_secs(30);
/// `yt-dlp -U`: a release check plus, now and then, a download of tens of MB.
pub const UPDATE_TIMEOUT: Duration = Duration::from_secs(300);

/// The standalone release asset for this platform (never the plain `yt-dlp` zipapp, which
/// needs Python), if yt-dlp publishes one.
pub fn asset() -> Option<&'static str> {
    let musl = cfg!(target_env = "musl");
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") if musl => Some("yt-dlp_musllinux"),
        ("linux", "aarch64") if musl => Some("yt-dlp_musllinux_aarch64"),
        ("linux", "x86_64") => Some("yt-dlp_linux"),
        ("linux", "aarch64") => Some("yt-dlp_linux_aarch64"),
        ("windows", "x86_64") => Some("yt-dlp.exe"),
        ("windows", "aarch64") => Some("yt-dlp_arm64.exe"),
        ("macos", _) => Some("yt-dlp_macos"),
        _ => None,
    }
}

/// Haul's own copy, in its `tools` folder.
pub fn path(tools: &Path) -> PathBuf {
    tools.join(format!("yt-dlp{}", std::env::consts::EXE_SUFFIX))
}

/// Where the copy in use comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// Named in the configuration.
    Configured,
    /// Haul's own copy.
    Managed,
    /// Found on PATH.
    System,
}

/// The copy to use: `configured` if given (a path that isn't a file means none at all), then
/// Haul's own copy in `tools`, then `yt-dlp` on PATH.
pub fn choose(configured: Option<&Path>, tools: Option<&Path>) -> Option<(PathBuf, Origin)> {
    choose_in(configured, tools, std::env::var_os("PATH").as_deref())
}

/// [`choose`] with a given PATH.
pub fn choose_in(
    configured: Option<&Path>,
    tools: Option<&Path>,
    search: Option<&OsStr>,
) -> Option<(PathBuf, Origin)> {
    if let Some(path) = configured {
        return path.is_file().then(|| (path.to_owned(), Origin::Configured));
    }
    if let Some(own) = tools.map(path).filter(|p| p.is_file()) {
        return Some((own, Origin::Managed));
    }
    ytdlp::find_in(search?).map(|p| (p, Origin::System))
}

/// A step of [`install`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Downloading { done: u64, total: Option<u64> },
    Verifying,
}

/// Downloads the standalone build for this platform from `releases` (a URL ending in the
/// release's download folder) into `tools`, checks it against the release's `SHA2-256SUMS` and
/// that it runs, then moves it into place. Returns the copy and its version. Nothing is left
/// behind on failure.
pub async fn install(
    releases: &str,
    tools: &Path,
    http: HttpConfig,
    mut step: impl FnMut(Step) + Send,
) -> Result<(PathBuf, String), Error> {
    let asset = asset().ok_or_else(|| {
        Error::Unsupported("yt-dlp publishes no standalone build for this platform".to_owned())
    })?;
    let base = if releases.ends_with('/') { releases.to_owned() } else { format!("{releases}/") };
    let sums_url = format!("{base}{SUMS}");
    let source = HttpSource::new(&sums_url, http.clone()).map_err(|e| Error::Http(sums_url.clone(), e))?;
    let (_, sums) =
        Box::pin(source.fetch_document(SUMS_LIMIT)).await.map_err(|e| Error::Http(sums_url.clone(), e))?;
    let hex = checksum_for(&String::from_utf8_lossy(&sums), asset)
        .ok_or_else(|| Error::Ytdlp(format!("the release lists no checksum for {asset}")))?;
    let sum = Checksum::new(HashAlgo::Sha256, &hex)
        .map_err(|_| Error::Ytdlp(format!("the release's checksum for {asset} isn't SHA-256")))?;

    tokio::fs::create_dir_all(tools).await?;
    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let temp = Temp(tools.join(format!(".yt-dlp-{}-{nonce}.tmp", std::process::id())));
    let url = format!("{base}{asset}");
    step(Step::Downloading { done: 0, total: None });
    fetch(&url, &temp.0, &sum, http, &mut step).await?;

    step(Step::Verifying);
    let file = temp.0.clone();
    let digest = tokio::task::spawn_blocking(move || sha256(&file))
        .await
        .map_err(|e| Error::Ytdlp(e.to_string()))??;
    if !sum.matches(&digest) {
        return Err(mismatch(asset));
    }
    let file = temp.0.clone();
    tokio::task::spawn_blocking(move || seal(&file)).await.map_err(|e| Error::Ytdlp(e.to_string()))??;
    let version = version(&temp.0)
        .await
        .ok_or_else(|| Error::Ytdlp("the downloaded copy doesn't run on this computer".to_owned()))?;
    let dest = path(tools);
    tokio::fs::rename(&temp.0, &dest).await?;
    sync_dir(tools);
    Ok((dest, version))
}

/// Downloads `url` to `dest` with Haul's engine (and so through the configured proxy).
async fn fetch(
    url: &str,
    dest: &Path,
    sum: &Checksum,
    http: HttpConfig,
    step: &mut (impl FnMut(Step) + Send),
) -> Result<(), Error> {
    let source = Arc::new(HttpSource::new(url, http).map_err(|e| Error::Http(url.to_owned(), e))?);
    let (tx, mut rx) = watch::channel(Progress::default());
    let options = Options { seed_connections: 2, max_connections: 4, ..Options::default() };
    let run = Download::new(source, Target::File(dest.to_owned()))
        .checksum(Some(sum.clone()))
        .options(options)
        .progress(tx)
        .run();
    tokio::pin!(run);
    loop {
        tokio::select! {
            result = &mut run => {
                return match result {
                    Ok(_) => Ok(()),
                    Err(haul_engine::Error::ChecksumMismatch) => Err(mismatch(url.rsplit('/').next().unwrap_or(url))),
                    Err(haul_engine::Error::Source(e)) => Err(Error::Http(url.to_owned(), e)),
                    Err(haul_engine::Error::Disk(e)) => Err(Error::Io(e)),
                    Err(e) => Err(Error::Ytdlp(e.to_string())),
                };
            }
            Ok(()) = rx.changed() => {
                let p = rx.borrow_and_update().clone();
                step(Step::Downloading { done: p.done, total: p.size });
            }
        }
    }
}

fn mismatch(asset: &str) -> Error {
    Error::Ytdlp(format!("{asset} doesn't match the release's {SUMS}; nothing was installed"))
}

/// The hex digest listed for `name` in a `sha256sum`-style list.
pub fn checksum_for(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hex, file) = line.trim().split_once(char::is_whitespace)?;
        (file.trim().trim_start_matches('*') == name).then(|| hex.to_ascii_lowercase())
    })
}

fn sha256(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0; 256 << 10];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(hasher.finalize().to_vec());
        }
        hasher.update(&buf[..n]);
    }
}

/// Forces the file to disk and makes it executable.
fn seal(path: &Path) -> std::io::Result<()> {
    std::fs::OpenOptions::new().write(true).open(path)?.sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// Makes the rename durable, where directories can be synced.
fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// A file being downloaded; it and the engine's part file go away on drop (after the rename
/// there is nothing left to remove).
struct Temp(PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(part_path(&self.0));
    }
}

/// Deletes Haul's own copy, and anything an interrupted install left behind.
pub fn remove(tools: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path(tools)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    if let Ok(entries) = std::fs::read_dir(tools) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with(".yt-dlp-") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    Ok(())
}

/// `yt-dlp --version`, if it runs.
pub async fn version(ytdlp: &Path) -> Option<String> {
    let output = run(ytdlp, &[OsStr::new("--version")], VERSION_TIMEOUT).await.ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout).lines().map(str::trim).find(|l| !l.is_empty()).map(str::to_owned)
}

/// `yt-dlp -U`: the standalone builds fetch and verify a newer release themselves. `proxy`
/// is passed on as `--proxy`.
pub async fn update(ytdlp: &Path, proxy: Option<&str>) -> Result<(), Error> {
    let mut args = vec![OsStr::new("-U")];
    if let Some(proxy) = proxy {
        args.extend([OsStr::new("--proxy"), OsStr::new(proxy)]);
    }
    let output = run(ytdlp, &args, UPDATE_TIMEOUT).await?;
    if output.status.success() {
        return Ok(());
    }
    let mut text = output.stderr;
    if text.iter().all(u8::is_ascii_whitespace) {
        text = output.stdout;
    }
    Err(Error::Ytdlp(ytdlp::last_error(&text)))
}

async fn run(ytdlp: &Path, args: &[&OsStr], limit: Duration) -> Result<std::process::Output, Error> {
    // A file written a moment ago can be briefly "busy" while a child forked meanwhile by
    // another thread still holds it open.
    let mut attempt = 0;
    let child = loop {
        let spawned = Command::new(ytdlp)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        match spawned {
            Ok(child) => break child,
            Err(_) if attempt < 3 => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(e) => return Err(Error::Ytdlp(e.to_string())),
        }
    };
    tokio::time::timeout(limit, child.wait_with_output())
        .await
        .map_err(|_| Error::Ytdlp(format!("no answer within {}s", limit.as_secs())))?
        .map_err(|e| Error::Ytdlp(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_lookup() {
        let sums = "aa11  yt-dlp\nBB22  yt-dlp_linux\ncc33 *yt-dlp.exe\n\n";
        assert_eq!(checksum_for(sums, "yt-dlp_linux").as_deref(), Some("bb22"));
        assert_eq!(checksum_for(sums, "yt-dlp.exe").as_deref(), Some("cc33"));
        assert_eq!(checksum_for(sums, "yt-dlp").as_deref(), Some("aa11"));
        assert_eq!(checksum_for(sums, "yt-dlp_macos"), None);
    }

    #[test]
    fn this_platform_has_a_build() {
        if cfg!(any(target_os = "linux", target_os = "macos", target_os = "windows"))
            && matches!(std::env::consts::ARCH, "x86_64" | "aarch64")
        {
            let asset = asset().unwrap();
            assert!(asset != "yt-dlp", "never the zipapp");
        }
    }

    #[test]
    fn configured_then_managed_then_path() {
        let dir = tempfile::tempdir().unwrap();
        let (configured, tools, bin) =
            (dir.path().join("mine"), dir.path().join("tools"), dir.path().join("bin"));
        std::fs::create_dir_all(&tools).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let on_path = bin.join(format!("yt-dlp{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&on_path, "").unwrap();
        let search = Some(bin.as_os_str());
        let pick = |c: Option<&Path>| choose_in(c, Some(&tools), search);
        assert_eq!(pick(None), Some((on_path.clone(), Origin::System)));
        std::fs::write(path(&tools), "").unwrap();
        assert_eq!(pick(None), Some((path(&tools), Origin::Managed)));
        std::fs::write(&configured, "").unwrap();
        assert_eq!(pick(Some(&configured)), Some((configured.clone(), Origin::Configured)));
        // A configured path that isn't there means none, not a fallback.
        assert_eq!(pick(Some(&dir.path().join("gone"))), None);
        assert_eq!(choose_in(None, None, search), Some((on_path, Origin::System)));
        assert_eq!(choose_in(None, None, None), None);
    }

    #[test]
    fn remove_takes_leftovers_too() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(path(dir.path()), "x").unwrap();
        std::fs::write(dir.path().join(".yt-dlp-1-2.tmp.haulpart"), "x").unwrap();
        std::fs::write(dir.path().join("other"), "x").unwrap();
        remove(dir.path()).unwrap();
        remove(dir.path()).unwrap();
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["other"]);
    }
}
