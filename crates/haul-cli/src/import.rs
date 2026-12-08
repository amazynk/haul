use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use haul_ipc::{Command, Endpoint};

use crate::remote::START_TIMEOUT;

#[derive(Debug, clap::Args)]
pub struct Args {
    /// An IDM `.ef2`, `.reg` export or `DwnlData` folder, FDM CSV or `db.sqlite`, aria2
    /// input/session, `JDownloader` `.crawljob` or plain URL list.
    file: PathBuf,
    /// Start the downloads instead of adding them paused.
    #[arg(long)]
    start: bool,
    /// Save into this directory when the list doesn't name one.
    #[arg(short, long)]
    dir: Option<PathBuf>,
    /// Only show what would be imported, numbered.
    #[arg(long)]
    dry_run: bool,
    /// Leave out these entries (numbers from `--dry-run`, e.g. `2,5`).
    #[arg(long, value_delimiter = ',')]
    exclude: Vec<usize>,
}

pub(crate) async fn run(args: Args, app: &Path) -> Result<()> {
    let mut preview =
        haul_import::preview(&args.file).with_context(|| format!("importing {}", args.file.display()))?;
    println!(
        "Found {} downloads in {} ({} skipped)",
        preview.entries.len(),
        preview.format.label(),
        preview.skipped
    );
    for n in args.exclude {
        preview.set_included(n.saturating_sub(1), false);
    }
    if args.dry_run {
        for (n, entry) in preview.entries.iter().enumerate() {
            let mark = if entry.include { ' ' } else { '-' };
            let mirrors = entry.request.mirrors.len();
            let mirrors = if mirrors > 0 { format!(" (+{mirrors} mirrors)") } else { String::new() };
            println!("{mark}{:>4}  {}{mirrors}", n + 1, entry.request.url);
        }
        return Ok(());
    }
    // The app runs elsewhere, so a relative directory must be resolved here.
    let apply = haul_import::Apply { start: args.start, dir: args.dir.map(std::path::absolute).transpose()? };
    let client = haul_ipc::connect_or_start(&Endpoint::from_env()?, app, START_TIMEOUT).await?;
    for request in preview.requests(&apply) {
        let url = request.url.clone();
        client.call(Command::Add(request)).await?;
        eprintln!("Added {url}");
    }
    Ok(())
}
