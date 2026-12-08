//! `haul ytdlp`: Haul's own copy of yt-dlp, managed by the app.

use std::{
    io::{IsTerminal as _, Write as _},
    path::Path,
    time::Duration,
};

use anyhow::{Result, bail};
use haul_ipc::{Command, Endpoint, RemoteClient, Snapshot, YtdlpCopy, YtdlpJob, YtdlpSource, YtdlpStatus};
use indicatif::HumanBytes;

use crate::remote::START_TIMEOUT;

/// How long an install or update may take to show up in the app's status before it counts
/// as already over.
const START_GRACE: Duration = Duration::from_secs(10);
/// How long versions may take to come in before `status` prints without them.
const VERSION_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::Subcommand)]
pub enum Action {
    /// Download the official standalone yt-dlp into Haul's data folder (or update it).
    Install,
    /// Update Haul's own yt-dlp.
    Update,
    /// Delete Haul's own yt-dlp.
    Remove,
    /// Show which yt-dlp Haul uses.
    Status,
}

pub(crate) async fn run(action: Action, app: &Path) -> Result<()> {
    let mut client = haul_ipc::connect_or_start(&Endpoint::from_env()?, app, START_TIMEOUT).await?;
    client.subscribe().await?;
    let before = client.latest().totals.ytdlp;
    match action {
        Action::Status => {
            let status = settled(&mut client).await?;
            print!("{}", describe(&status));
        }
        Action::Update if before.managed.is_none() => {
            bail!("Haul's own yt-dlp isn't installed; `haul ytdlp install` gets it")
        }
        Action::Install | Action::Update => {
            client.call(Command::InstallYtdlp).await?;
            let status = finish(&mut client, &before).await?;
            if let Some(error) = status.error {
                bail!("{error}");
            }
            let status = settled(&mut client).await?;
            match &status.managed {
                Some(own) => println!("Haul's own yt-dlp: {}", copy(own)),
                None => bail!("yt-dlp wasn't installed"),
            }
        }
        Action::Remove => {
            if before.managed.is_none() {
                eprintln!("Haul's own yt-dlp isn't installed.");
                return Ok(());
            }
            client.call(Command::RemoveYtdlp).await?;
            let status = until(&mut client, START_GRACE, |s| s.managed.is_none()).await?;
            if let Some(error) = status.error {
                bail!("{error}");
            }
            eprintln!("Removed Haul's own yt-dlp.");
        }
    }
    Ok(())
}

/// Waits for the install or update to end, showing its progress.
async fn finish(client: &mut RemoteClient, before: &YtdlpStatus) -> Result<YtdlpStatus> {
    let started = tokio::time::Instant::now();
    // The line that redraws in place is for a terminal: a pipe or a log file gets the result only.
    let live = std::io::stderr().is_terminal();
    let mut seen = false;
    loop {
        let status = client.latest().totals.ytdlp;
        match status.job {
            Some(job) => {
                seen = true;
                if live {
                    eprint!("\r{:<60}", step(job));
                    let _ = std::io::stderr().flush();
                }
            }
            None if seen
                || status.error.is_some() && status.error != before.error
                || started.elapsed() > START_GRACE =>
            {
                if seen && live {
                    eprintln!();
                }
                return Ok(status);
            }
            None => {}
        }
        // Polled too, in case the whole job came and went between two snapshots.
        let _ = tokio::time::timeout(Duration::from_millis(500), client.changed()).await;
    }
}

/// The status once every copy's version is known (or after a few seconds).
async fn settled(client: &mut RemoteClient) -> Result<YtdlpStatus> {
    until(client, VERSION_GRACE, |s| s.active.iter().chain(&s.managed).all(|c| c.version.is_some())).await
}

/// The status once `ok` holds for it, or after `limit`.
async fn until(
    client: &mut RemoteClient,
    limit: Duration,
    ok: impl Fn(&YtdlpStatus) -> bool,
) -> Result<YtdlpStatus> {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        let snapshot: Snapshot = client.latest();
        if ok(&snapshot.totals.ytdlp) || tokio::time::Instant::now() >= deadline {
            return Ok(snapshot.totals.ytdlp);
        }
        let _ = tokio::time::timeout_at(deadline, client.changed()).await;
    }
}

fn step(job: YtdlpJob) -> String {
    match job {
        YtdlpJob::Downloading { done, total: Some(total) } => {
            format!("Downloading yt-dlp: {} of {}", HumanBytes(done), HumanBytes(total))
        }
        YtdlpJob::Downloading { done, total: None } => format!("Downloading yt-dlp: {}", HumanBytes(done)),
        YtdlpJob::Verifying => "Verifying yt-dlp".to_owned(),
        YtdlpJob::Updating => "Updating yt-dlp".to_owned(),
    }
}

fn copy(c: &YtdlpCopy) -> String {
    let version = c.version.as_deref().unwrap_or("version unknown");
    format!("{} ({version})", c.path.display())
}

fn describe(status: &YtdlpStatus) -> String {
    let mut lines = Vec::new();
    match &status.active {
        Some(active) => {
            let from = match active.source {
                YtdlpSource::Configured => "configured",
                YtdlpSource::Managed => "Haul's own copy",
                YtdlpSource::System => "on PATH",
            };
            lines.push(format!("In use: {}, {from}", copy(active)));
        }
        None => lines.push("No yt-dlp found; `haul ytdlp install` gets one.".to_owned()),
    }
    lines.push(match &status.managed {
        Some(own) => format!("Haul's own copy: {}", copy(own)),
        None => "Haul's own copy: not installed".to_owned(),
    });
    lines.extend(status.job.map(step));
    lines.extend(status.error.as_ref().map(|e| format!("Last install or update failed: {e}")));
    lines.push(String::new());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn subcommands_parse() {
        use clap::Parser as _;
        #[derive(Debug, clap::Parser)]
        struct Cli {
            #[command(subcommand)]
            command: crate::Command,
        }
        for (arg, action) in [
            ("install", Action::Install),
            ("update", Action::Update),
            ("remove", Action::Remove),
            ("status", Action::Status),
        ] {
            let cli = Cli::try_parse_from(["haul", "ytdlp", arg]).unwrap();
            assert!(matches!(cli.command, crate::Command::Ytdlp { action: a } if a == action));
        }
        assert!(Cli::try_parse_from(["haul", "ytdlp"]).is_err());
    }

    #[test]
    fn status_text() {
        let own = YtdlpCopy {
            path: PathBuf::from("/data/tools/yt-dlp"),
            version: Some("2026.10.26".into()),
            source: YtdlpSource::Managed,
        };
        let status = YtdlpStatus { active: Some(own.clone()), managed: Some(own), ..YtdlpStatus::default() };
        assert_eq!(
            describe(&status),
            "In use: /data/tools/yt-dlp (2026.10.26), Haul's own copy\nHaul's own copy: /data/tools/yt-dlp (2026.10.26)\n"
        );
        let none =
            describe(&YtdlpStatus { error: Some(haul_ipc::Msg::text("offline")), ..YtdlpStatus::default() });
        assert!(none.starts_with("No yt-dlp found"));
        assert!(none.ends_with("failed: offline\n"));
        let job = YtdlpJob::Downloading { done: 1024, total: Some(2048) };
        assert_eq!(step(job), "Downloading yt-dlp: 1.00 KiB of 2.00 KiB");
    }
}
