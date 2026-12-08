//! Post-download safety: marking files as from the internet, spotting programs, virus scans.

use std::{
    fs::File,
    io::{self, Read},
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

/// Extensions that run code when opened.
const EXECUTABLE: &[&str] = &[
    "exe", "msi", "msix", "appx", "bat", "cmd", "com", "scr", "pif", "ps1", "vbs", "vbe", "js", "jse", "wsf",
    "hta", "cpl", "jar", "lnk", "reg", "app", "dmg", "pkg", "command", "sh", "run", "appimage", "deb", "rpm",
    "apk", "py", "pl",
];

/// Marks a downloaded file as coming from `url` (credentials removed): `Zone.Identifier` with
/// `ZoneId=3` on Windows, `com.apple.quarantine` on macOS, `user.xdg.origin.url` elsewhere.
/// `Ok(false)` when the file system can't hold the mark.
pub fn mark_origin(path: &Path, url: &str, referrer: Option<&str>) -> io::Result<bool> {
    let url = without_credentials(url);
    let referrer = referrer.map(without_credentials);
    mark(path, &url, referrer.as_deref())
}

/// The `Zone.Identifier` stream's contents.
pub fn zone_identifier(url: &str, referrer: Option<&str>) -> String {
    let referrer = referrer.map_or_else(String::new, |r| format!("ReferrerUrl={r}\r\n"));
    format!("[ZoneTransfer]\r\nZoneId=3\r\n{referrer}HostUrl={url}\r\n")
}

#[cfg(windows)]
fn mark(path: &Path, url: &str, referrer: Option<&str>) -> io::Result<bool> {
    use std::os::windows::fs::OpenOptionsExt as _;
    // Writing a stream creates its file when that is gone, which would bring back a download
    // deleted a moment ago. Holding the file, or folder, without sharing deletion rules that out.
    const SHARE_READ_WRITE: u32 = 0x1 | 0x2;
    const BACKUP_SEMANTICS: u32 = 0x0200_0000;
    let _held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(SHARE_READ_WRITE)
        .custom_flags(BACKUP_SEMANTICS)
        .open(path)?;
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    match std::fs::write(&stream, zone_identifier(url, referrer)) {
        Ok(()) => Ok(true),
        // FAT and network drives have no alternate streams.
        Err(e) if e.kind() == io::ErrorKind::InvalidInput || e.raw_os_error() == Some(123) => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(target_os = "macos")]
fn mark(path: &Path, _url: &str, _referrer: Option<&str>) -> io::Result<bool> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    // flags;time;agent;event id. 0x0081: downloaded, not yet approved by the user.
    let value = format!("0081;{now:08x};Haul;");
    set_xattr(path, "com.apple.quarantine", value.as_bytes())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn mark(path: &Path, url: &str, referrer: Option<&str>) -> io::Result<bool> {
    let mut marked = set_xattr(path, "user.xdg.origin.url", url.as_bytes())?;
    if let Some(r) = referrer {
        marked &= set_xattr(path, "user.xdg.referrer.url", r.as_bytes())?;
    }
    Ok(marked)
}

#[cfg(not(any(unix, windows)))]
fn mark(_path: &Path, _url: &str, _referrer: Option<&str>) -> io::Result<bool> {
    Ok(false)
}

#[cfg(unix)]
fn set_xattr(path: &Path, name: &str, value: &[u8]) -> io::Result<bool> {
    match xattr::set(path, name, value) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::Unsupported || e.raw_os_error() == Some(95) => Ok(false),
        Err(e) => Err(e),
    }
}

/// The origin mark as read back, for tests and diagnostics (Linux and macOS).
#[cfg(unix)]
pub fn read_mark(path: &Path) -> io::Result<Option<String>> {
    let name = if cfg!(target_os = "macos") { "com.apple.quarantine" } else { "user.xdg.origin.url" };
    Ok(xattr::get(path, name)?.map(|v| String::from_utf8_lossy(&v).into_owned()))
}

fn without_credentials(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else { return url.to_owned() };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    match rest[..authority_end].rfind('@') {
        Some(at) => format!("{scheme}://{}", &rest[at + 1..]),
        None => url.to_owned(),
    }
}

/// Whether opening the file runs code: by extension, or by its first bytes (Windows PE, ELF,
/// Mach-O, a `#!` script).
pub fn is_executable(path: &Path) -> bool {
    let by_name = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXECUTABLE.iter().any(|x| x.eq_ignore_ascii_case(e)));
    by_name || magic(path).is_some_and(executable_magic)
}

fn magic(path: &Path) -> Option<[u8; 4]> {
    let mut buf = [0; 4];
    File::open(path).ok()?.read_exact(&mut buf).ok()?;
    Some(buf)
}

fn executable_magic(m: [u8; 4]) -> bool {
    m.starts_with(b"MZ")
        || &m == b"\x7fELF"
        || m.starts_with(b"#!")
        || matches!(
            m,
            [0xfe, 0xed, 0xfa, 0xce | 0xcf] | [0xce | 0xcf, 0xfa, 0xed, 0xfe] | [0xca, 0xfe, 0xba, 0xbe]
        )
}

/// A virus scanner's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Clean,
    Infected(String),
    Failed(String),
}

/// How to run a scanner and read its exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanCommand {
    /// Program and arguments; `{path}` is replaced by the file (appended if absent).
    pub argv: Vec<String>,
    /// Exit codes that mean "infected"; 0 is clean, anything else a failure.
    pub infected: Vec<i32>,
}

impl ScanCommand {
    /// A user's command: 0 clean, 1 infected (the `ClamAV` convention).
    pub fn custom(argv: Vec<String>) -> Self {
        Self { argv, infected: vec![1] }
    }

    /// Microsoft Defender on Windows; `clamdscan` (fast, uses the daemon) or `clamscan` elsewhere.
    pub fn installed() -> Option<Self> {
        if cfg!(windows) {
            let base: std::path::PathBuf =
                std::env::var_os("ProgramFiles").map_or_else(|| "C:\\Program Files".into(), Into::into);
            let defender = Path::new(&base).join("Windows Defender").join("MpCmdRun.exe");
            return defender.is_file().then(|| Self {
                argv: vec![
                    defender.to_string_lossy().into_owned(),
                    "-Scan".into(),
                    "-ScanType".into(),
                    "3".into(),
                    "-File".into(),
                    "{path}".into(),
                    "-DisableRemediation".into(),
                ],
                infected: vec![2],
            });
        }
        ["clamdscan", "clamscan"]
            .into_iter()
            .find(|p| on_path(p))
            .map(|p| Self { argv: vec![p.into(), "--no-summary".into(), "{path}".into()], infected: vec![1] })
    }

    /// Runs the scanner on `path`, killing it after `timeout`. Blocks.
    pub fn scan(&self, path: &Path, timeout: Duration) -> Verdict {
        let Some((program, args)) = self.argv.split_first() else {
            return Verdict::Failed("no scanner".into());
        };
        let file = path.to_string_lossy();
        let mut args: Vec<String> = args.iter().map(|a| a.replace("{path}", &file)).collect();
        if !self.argv.iter().any(|a| a.contains("{path}")) {
            args.push(file.into_owned());
        }
        match run_with_timeout(Command::new(program).args(&args), timeout) {
            Ok(Some((0, _))) => Verdict::Clean,
            Ok(Some((code, out))) if self.infected.contains(&code) => Verdict::Infected(summary(&out)),
            Ok(Some((code, out))) => {
                Verdict::Failed(format!("{program} exited with {code}: {}", summary(&out)))
            }
            Ok(None) => Verdict::Failed(format!("{program} took longer than {}s", timeout.as_secs())),
            Err(e) => Verdict::Failed(format!("{program}: {e}")),
        }
    }
}

fn summary(out: &str) -> String {
    let line =
        out.lines().find(|l| l.contains("FOUND") || l.contains("Threat")).or_else(|| out.lines().next());
    line.unwrap_or("").trim().chars().take(200).collect()
}

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(program).is_file()))
}

/// Exit code and output, or `None` if it was killed for taking too long.
fn run_with_timeout(cmd: &mut Command, timeout: Duration) -> io::Result<Option<(i32, String)>> {
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let mut stdout = child.stdout.take();
    let reader = thread::spawn(move || {
        let mut out = String::new();
        if let Some(s) = stdout.as_mut() {
            let _ = s.take(64 << 10).read_to_string(&mut out);
        }
        out
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        thread::sleep(Duration::from_millis(50));
    };
    let out = reader.join().unwrap_or_default();
    Ok(status.map(|s| (s.code().unwrap_or(-1), out)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spots_programs() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, bytes: &[u8]| {
            let p = dir.path().join(name);
            std::fs::write(&p, bytes).unwrap();
            p
        };
        assert!(is_executable(&file("setup.EXE", b"")));
        assert!(is_executable(&file("data.bin", b"MZ\x90\x00rest")));
        assert!(is_executable(&file("tool", b"\x7fELF\x02")));
        assert!(is_executable(&file("x.txt", b"#!/bin/sh\n")));
        assert!(is_executable(&file("mac", &[0xcf, 0xfa, 0xed, 0xfe])));
        assert!(!is_executable(&file("a.iso", b"CD001")));
        assert!(!is_executable(&file("short", b"M")));
    }

    #[test]
    fn zone_identifier_format() {
        assert_eq!(
            zone_identifier("https://x.org/a.exe", Some("https://x.org/")),
            "[ZoneTransfer]\r\nZoneId=3\r\nReferrerUrl=https://x.org/\r\nHostUrl=https://x.org/a.exe\r\n"
        );
        assert_eq!(without_credentials("https://me:pw@x.org/a@b"), "https://x.org/a@b");
        assert_eq!(without_credentials("https://x.org/a@b"), "https://x.org/a@b");
    }

    #[cfg(unix)]
    #[test]
    fn marks_origin_where_supported() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.bin");
        std::fs::write(&file, b"x").unwrap();
        if mark_origin(&file, "https://me:pw@x.org/a.bin", None).unwrap() {
            let mark = read_mark(&file).unwrap().unwrap();
            if cfg!(target_os = "macos") {
                assert!(mark.starts_with("0081;"));
            } else {
                assert_eq!(mark, "https://x.org/a.bin");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn marking_never_brings_a_deleted_file_back() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.bin");
        std::fs::write(&file, b"x").unwrap();
        assert!(mark_origin(&file, "https://me:pw@x.org/a.bin", None).unwrap());
        let mut stream = file.clone().into_os_string();
        stream.push(":Zone.Identifier");
        assert_eq!(std::fs::read_to_string(&stream).unwrap(), zone_identifier("https://x.org/a.bin", None));
        assert!(mark_origin(dir.path(), "https://x.org/", None).unwrap());

        std::fs::remove_file(&file).unwrap();
        assert!(mark_origin(&file, "https://x.org/a.bin", None).is_err());
        assert!(!file.exists());
    }

    #[cfg(unix)]
    #[test]
    fn scans_with_exit_codes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.bin");
        std::fs::write(&file, b"x").unwrap();
        let sh =
            |script: &str| ScanCommand::custom(vec!["sh".into(), "-c".into(), script.into(), "scan".into()]);
        let t = Duration::from_secs(5);
        assert_eq!(sh("test -f \"$1\"").scan(&file, t), Verdict::Clean);
        assert_eq!(
            sh("echo \"$1: Eicar FOUND\"; exit 1").scan(&file, t),
            Verdict::Infected(format!("{}: Eicar FOUND", file.display()))
        );
        assert!(matches!(sh("exit 2").scan(&file, t), Verdict::Failed(_)));
        assert!(
            matches!(sh("exec sleep 5").scan(&file, Duration::from_millis(200)), Verdict::Failed(m) if m.contains("longer"))
        );
        assert!(matches!(
            ScanCommand::custom(vec!["/no/such/scanner".into()]).scan(&file, t),
            Verdict::Failed(_)
        ));
    }
}
