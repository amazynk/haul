//! Runs safety checks and user commands on a finished download.

use std::{path::PathBuf, process::Stdio, time::Duration};

use haul_ipc::{Hook, HookOutcome, Safety, SafetyReport, ScanResult, Scanner, ZynkAction, ZynkState};
use haul_platform::safety::{self, ScanCommand, Verdict};
use haul_rules::Placeholders;
use haul_types::TaskId;
use tokio::sync::mpsc;

use crate::runner::Event;

/// Scans may take a while on big archives.
const SCAN_TIMEOUT: Duration = Duration::from_mins(10);

/// A finished file to check.
#[derive(Debug, Clone)]
pub(crate) struct Checked {
    pub(crate) id: TaskId,
    pub(crate) path: PathBuf,
    pub(crate) url: String,
    pub(crate) referrer: Option<String>,
}

/// A report saying a scan is running, if one will.
pub(crate) fn initial(safety: &Safety) -> Option<SafetyReport> {
    (safety.scanner != Scanner::None)
        .then(|| SafetyReport { scan: Some(ScanResult::Running), ..SafetyReport::default() })
}

/// Marks, classifies and scans the file off the runtime, then reports.
pub(crate) fn check(file: Checked, safety: Safety, events: mpsc::UnboundedSender<Event>) {
    tokio::spawn(async move {
        let id = file.id;
        let report = tokio::task::spawn_blocking(move || inspect(&file, &safety)).await;
        let report = report.unwrap_or_else(|e| SafetyReport {
            scan: Some(ScanResult::Failed(e.to_string())),
            ..SafetyReport::default()
        });
        let _ = events.send(Event::Safety(id, report));
    });
}

fn inspect(file: &Checked, safety: &Safety) -> SafetyReport {
    let marked = safety.mark_origin
        && safety::mark_origin(&file.path, &file.url, file.referrer.as_deref()).unwrap_or_else(|e| {
            tracing::warn!(error = %e, file = %file.path.display(), "could not mark the file's origin");
            false
        });
    let executable = safety.warn_executables && safety::is_executable(&file.path);
    let scanner = match &safety.scanner {
        Scanner::None => None,
        Scanner::Auto => Some(ScanCommand::installed()),
        Scanner::Command(argv) => Some(Some(ScanCommand::custom(argv.clone()))),
    };
    let scan = scanner.map(|cmd| match cmd {
        None => ScanResult::Failed("no virus scanner found".into()),
        Some(cmd) => match cmd.scan(&file.path, SCAN_TIMEOUT) {
            Verdict::Clean => ScanResult::Clean,
            Verdict::Infected(what) => ScanResult::Infected(what),
            Verdict::Failed(why) => ScanResult::Failed(why),
        },
    });
    SafetyReport { executable, marked, scan }
}

/// Hashes the finished file off the runtime, for the library, then reports.
pub(crate) fn hash(id: TaskId, path: PathBuf, events: mpsc::UnboundedSender<Event>) {
    tokio::spawn(async move {
        let host = events.clone();
        // Given up once the host is gone, so a big file doesn't hold up quitting.
        let sha256 = tokio::task::spawn_blocking(move || sha256(&path, || host.is_closed())).await;
        let _ = events.send(Event::Hashed(id, sha256.ok().flatten()));
    });
}

/// A file's SHA-256 as lower-case hex; `None` if it can't be read or `stop` says so.
fn sha256(path: &std::path::Path, stop: impl Fn() -> bool) -> Option<String> {
    use std::io::Read as _;

    use sha2::Digest;

    let mut file = std::fs::File::open(path).ok()?;
    let mut hash = sha2::Sha256::new();
    let mut buf = vec![0; 1 << 20];
    loop {
        if stop() {
            return None;
        }
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hash.update(buf.get(..n)?),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    Some(hash.finalize().iter().fold(String::with_capacity(64), |mut hex, b| {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
        hex
    }))
}

/// Runs `hooks` one after another, reporting each outcome by its index.
pub(crate) fn run_hooks(
    id: TaskId,
    hooks: Vec<Hook>,
    values: Placeholders,
    events: mpsc::UnboundedSender<Event>,
) {
    tokio::spawn(async move {
        for (i, hook) in hooks.iter().enumerate() {
            let outcome = run(hook, &values).await;
            if events.send(Event::Hook(id, i, outcome)).is_err() {
                break;
            }
        }
    });
}

/// Starts the program directly (no shell) and waits up to its timeout.
async fn run(hook: &Hook, values: &Placeholders) -> HookOutcome {
    let mut child = match tokio::process::Command::new(&hook.program)
        .args(hook.argv(values))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(e) => return HookOutcome::Failed(format!("{}: {e}", hook.program)),
    };
    let limit = Duration::from_secs(u64::from(hook.timeout_secs.max(1)));
    match tokio::time::timeout(limit, child.wait()).await {
        Ok(Ok(status)) => HookOutcome::Exited(status.code()),
        Ok(Err(e)) => HookOutcome::Failed(e.to_string()),
        Err(_) => {
            let _ = child.kill().await;
            HookOutcome::TimedOut
        }
    }
}

/// Runs a post-download Zynk action off the async runtime and reports its outcome.
pub(crate) fn run_zynk(id: TaskId, action: ZynkAction, path: PathBuf, events: mpsc::UnboundedSender<Event>) {
    tokio::spawn(async move {
        let outcome = tokio::task::spawn_blocking(move || match action {
            ZynkAction::SendPrompt => match haul_zynk::hand_over(haul_zynk::Mode::Send, &[path], None) {
                Ok(()) => ZynkState::Done(None),
                Err(e) => ZynkState::Failed(e.to_string()),
            },
            ZynkAction::SharePrompt => match haul_zynk::hand_over(haul_zynk::Mode::Share, &[path], None) {
                Ok(()) => ZynkState::Done(None),
                Err(e) => ZynkState::Failed(e.to_string()),
            },
            ZynkAction::SendTo(target) => match haul_zynk::cli_send(&target, &path) {
                Ok(_) => ZynkState::Done(None),
                Err(e) => ZynkState::Failed(e.to_string()),
            },
            ZynkAction::CreateWebLink => match haul_zynk::cli_web_share(&path) {
                Ok(link) => ZynkState::Done(link),
                Err(e) => ZynkState::Failed(e.to_string()),
            },
        })
        .await
        .unwrap_or_else(|e| ZynkState::Failed(e.to_string()));
        let _ = events.send(Event::ZynkDone(id, outcome));
    });
}
