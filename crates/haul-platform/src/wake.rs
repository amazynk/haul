//! Waking the computer for scheduled downloads, through the OS scheduler so no FFI is needed.
//! The wake job starts `haul --background`, which hands over to a running Haul or starts one.
//! Builders here are pure so tests can check them; only `crate::Native` runs them.

use std::{io, path::Path};

/// systemd unit (Linux) and Task Scheduler task (Windows) names.
pub const LINUX_UNIT: &str = "haul-wake";
pub const WINDOWS_TASK: &str = "Haul\\Wake";

/// `systemd-run` arguments for a user timer with `WakeSystem=` at `at` (Unix seconds).
pub fn systemd_run_args(at: u64, exe: &Path) -> Vec<String> {
    vec![
        "--user".into(),
        format!("--unit={LINUX_UNIT}"),
        "--description=Haul scheduled downloads".into(),
        format!("--on-calendar={} UTC", utc(at, ' ')),
        "--timer-property=AccuracySec=1s".into(),
        "--timer-property=WakeSystem=true".into(),
        "--".into(),
        exe.to_string_lossy().into_owned(),
        "--background".into(),
    ]
}

/// A Task Scheduler definition that wakes the computer at `at` to run `exe --background`.
pub fn task_xml(at: u64, exe: &Path) -> String {
    let exe = xml_escape(&exe.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Haul scheduled downloads</Description></RegistrationInfo>
  <Triggers><TimeTrigger><StartBoundary>{}Z</StartBoundary><Enabled>true</Enabled></TimeTrigger></Triggers>
  <Principals><Principal id="Author"><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings>
    <WakeToRun>true</WakeToRun>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <StartWhenAvailable>true</StartWhenAvailable>
    <ExecutionTimeLimit>PT1H</ExecutionTimeLimit>
  </Settings>
  <Actions Context="Author"><Exec><Command>{exe}</Command><Arguments>--background</Arguments></Exec></Actions>
</Task>
"#,
        utc(at, 'T')
    )
}

/// `pmset schedule wake` wants local time as `MM/dd/yyyy HH:mm:ss`; `date -r` formats it.
pub fn pmset_date_args(at: u64) -> Vec<String> {
    vec!["-r".into(), at.to_string(), "+%m/%d/%Y %H:%M:%S".into()]
}

/// The `AppleScript` that runs `pmset` as an administrator (macOS asks for the password once).
/// `date` comes from `date -r` and is checked to hold only digits, `/`, `:` and a space.
pub fn pmset_script(cancel: bool, date: &str) -> Option<String> {
    let verb = if cancel { "cancel wake" } else { "wake" };
    let safe = date.chars().all(|c| c.is_ascii_digit() || matches!(c, '/' | ':' | ' ')) && !date.is_empty();
    safe.then(|| {
        format!("do shell script \"/usr/bin/pmset schedule {verb} '{date}'\" with administrator privileges")
    })
}

/// `YYYY-MM-DD<sep>HH:MM:SS` in UTC.
pub fn utc(at: u64, sep: char) -> String {
    let days = at / 86_400;
    let secs = at % 86_400;
    let (y, m, d) = civil(i64::try_from(days).unwrap_or(i64::MAX));
    format!("{y:04}-{m:02}-{d:02}{sep}{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
}

/// Days since 1970-01-01 to (year, month, day); Howard Hinnant's algorithm.
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = u32::try_from(doy - (153 * mp + 2) / 5 + 1).unwrap_or(1);
    let m = u32::try_from(if mp < 10 { mp + 3 } else { mp - 9 }).unwrap_or(1);
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// UTF-16LE with a byte-order mark, as `schtasks /xml` expects.
pub fn utf16_with_bom(text: &str) -> Vec<u8> {
    let mut out = vec![0xFF, 0xFE];
    out.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    out
}

/// Arms the OS wake job for `at`, replacing any earlier one.
#[cfg(target_os = "linux")]
pub(crate) fn arm(at: u64) -> io::Result<()> {
    let exe = std::env::current_exe()?;
    let _ = disarm(at);
    let args = systemd_run_args(at, &exe);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    crate::run("systemd-run", &args).or_else(|e| {
        tracing::debug!(error = %e, "systemd-run refused the wake timer; trying rtcwake");
        // Needs root on most systems; the timer is the normal path.
        crate::run("rtcwake", &["-m", "no", "-t", &at.to_string()]).map_err(|_| e)
    })
}

#[cfg(target_os = "linux")]
pub(crate) fn disarm(_at: u64) -> io::Result<()> {
    crate::run("systemctl", &["--user", "stop", &format!("{LINUX_UNIT}.timer")])
}

#[cfg(windows)]
pub(crate) fn arm(at: u64) -> io::Result<()> {
    let exe = std::env::current_exe()?;
    let file = std::env::temp_dir().join("haul-wake.xml");
    std::fs::write(&file, utf16_with_bom(&task_xml(at, &exe)))?;
    let path = file.to_string_lossy().into_owned();
    let result = crate::run("schtasks", &["/Create", "/TN", WINDOWS_TASK, "/XML", &path, "/F"]);
    let _ = std::fs::remove_file(&file);
    result
}

#[cfg(windows)]
pub(crate) fn disarm(_at: u64) -> io::Result<()> {
    crate::run("schtasks", &["/Delete", "/TN", WINDOWS_TASK, "/F"])
}

#[cfg(target_os = "macos")]
pub(crate) fn arm(at: u64) -> io::Result<()> {
    pmset(false, at)
}

#[cfg(target_os = "macos")]
pub(crate) fn disarm(at: u64) -> io::Result<()> {
    pmset(true, at)
}

#[cfg(target_os = "macos")]
fn pmset(cancel: bool, at: u64) -> io::Result<()> {
    let out = std::process::Command::new("date").args(pmset_date_args(at)).output()?;
    let date = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let script = pmset_script(cancel, &date).ok_or_else(|| io::Error::other(format!("odd date: {date}")))?;
    crate::run("osascript", &["-e", &script])
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) fn arm(_at: u64) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) fn disarm(_at: u64) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: u64 = 1_794_535_200; // 2026-11-13 02:00:00 UTC

    #[test]
    fn formats_utc() {
        assert_eq!(utc(0, ' '), "1970-01-01 00:00:00");
        assert_eq!(utc(AT, 'T'), "2026-11-13T02:00:00");
        assert_eq!(utc(951_782_400, ' '), "2000-02-29 00:00:00");
        assert_eq!(utc(4_107_542_399, ' '), "2100-02-28 23:59:59");
    }

    #[test]
    fn linux_timer_wakes_and_starts_haul() {
        let args = systemd_run_args(AT, Path::new("/opt/Haul/haul"));
        assert!(args.contains(&"--on-calendar=2026-11-13 02:00:00 UTC".to_owned()));
        assert!(args.contains(&"--timer-property=WakeSystem=true".to_owned()));
        assert_eq!(args[args.len() - 2..], ["/opt/Haul/haul".to_owned(), "--background".to_owned()]);
    }

    #[test]
    fn windows_task_wakes_to_run() {
        let xml = task_xml(AT, Path::new(r"C:\Program Files\Haul & Co\haul.exe"));
        assert!(xml.contains("<WakeToRun>true</WakeToRun>"));
        assert!(xml.contains("<StartBoundary>2026-11-13T02:00:00Z</StartBoundary>"));
        assert!(xml.contains(r"C:\Program Files\Haul &amp; Co\haul.exe"));
        assert_eq!(&utf16_with_bom("<a")[..], &[0xFF, 0xFE, b'<', 0, b'a', 0]);
    }

    #[test]
    fn mac_script_refuses_odd_dates() {
        assert_eq!(
            pmset_script(false, "11/13/2026 03:00:00").unwrap(),
            "do shell script \"/usr/bin/pmset schedule wake '11/13/2026 03:00:00'\" with administrator privileges"
        );
        assert_eq!(pmset_script(true, "11/13/2026'; rm -rf /"), None);
        assert_eq!(pmset_script(false, ""), None);
        assert_eq!(pmset_date_args(AT)[1], AT.to_string());
    }
}
