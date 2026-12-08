//! The `haul` subcommands. `get` and `speedtest` run the engine in this process; the rest
//! drive the running app over its local socket.

#![forbid(unsafe_code)]
#![expect(clippy::print_stdout, reason = "results go to stdout")]

mod get;
mod import;
mod queue;
mod remote;
mod speedtest;
mod status;
mod ui;
mod ytdlp;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result};
use haul_store::Store;

pub use crate::{
    get::Args as GetArgs,
    import::Args as ImportArgs,
    queue::{MoveArgs, PriorityArgs},
    remote::{AddArgs, Target, open},
    speedtest::Args as SpeedtestArgs,
    status::{GUI_HINT, run as summary},
    ytdlp::Action as YtdlpAction,
};

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// Download a URL here and now, without the app.
    Get(GetArgs),
    /// Measure latency and download capacity; downloads use the result.
    Speedtest(SpeedtestArgs),
    /// Add downloads to the app, starting it in the background if needed.
    Add(AddArgs),
    /// Add the downloads from another manager's exported list, paused unless `--start`.
    Import(ImportArgs),
    /// List the app's downloads.
    List,
    /// Pause a download, or all of them.
    Pause(Target),
    /// Resume a download, or all of them.
    Resume(Target),
    /// Move a download in the queue: `--top`, `--bottom`, `--before <id>` or `--after <id>`.
    Move(MoveArgs),
    /// Set downloads' priority: higher ones get connections first.
    Priority(PriorityArgs),
    /// Haul's own copy of yt-dlp, for video pages: `install`, `update`, `remove` or `status`.
    Ytdlp {
        #[command(subcommand)]
        action: YtdlpAction,
    },
}

/// Runs `command`; `app` is the `haul` binary, started when the app isn't running.
pub async fn run(command: Command, app: &Path) -> Result<()> {
    match command {
        Command::Get(args) => match remote::running().await {
            // The app has the database open: it does the download, and this follows it.
            Some(client) => get::through_app(args, client).await,
            None => Box::pin(get::run(args, Arc::new(open_store()?))).await,
        },
        Command::Speedtest(args) => speedtest::run(args, &open_store()?).await,
        Command::Add(args) => remote::add(args, app).await,
        Command::Import(args) => import::run(args, app).await,
        Command::List => remote::list().await,
        Command::Pause(target) => remote::pause(target, true).await,
        Command::Resume(target) => remote::pause(target, false).await,
        Command::Move(args) => queue::move_task(args).await,
        Command::Priority(args) => queue::priority(args).await,
        Command::Ytdlp { action } => ytdlp::run(action, app).await,
    }
}

/// Where state lives: beside the binary when portable, `$HAUL_HOME` if set, else the platform
/// data directory.
pub fn state_dir() -> Result<PathBuf> {
    Ok(haul_platform::paths::Paths::resolve().context("no home directory")?.data)
}

pub fn open_store() -> Result<Store> {
    let dir = state_dir()?;
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Store::open(&dir.join("state.redb")).context("opening state database")
}

/// Fails, saying why, when Haul runs as a Flatpak and `dir` is outside the folders it may
/// write to: the files would land inside the sandbox, where nobody would find them.
pub(crate) fn check_shared(dir: &Path) -> Result<()> {
    let Some(sandbox) = haul_platform::sandbox::Sandbox::flatpak() else { return Ok(()) };
    if sandbox.shares(dir) {
        return Ok(());
    }
    anyhow::bail!(
        "{} is outside the folders Haul's Flatpak may write to ({}), so the file would stay inside \
         the sandbox where you can't see it. Pick a folder in Downloads, or allow this one with \
         `flatpak override --user --filesystem={} {}`.",
        dir.display(),
        sandbox.grants().join(", "),
        dir.display(),
        sandbox.app
    )
}
