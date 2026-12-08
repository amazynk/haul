//! Seeds a file on localhost through its own tracker, for trying torrents without the internet:
//! `cargo run -p haul-torrent --features testing --example seed -- <file> <out.torrent> [up-bytes/s]`
//!
//! Writes the `.torrent` file (announcing to the local tracker), prints its magnet link and seeds
//! until Ctrl-C.

#![allow(clippy::print_stdout)]

use std::{path::PathBuf, time::Duration};

use anyhow::{Context, Result};
use haul_torrent::{Config, Phase, Torrents, testing::Tracker};
use haul_types::Rate;

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let (Some(file), Some(out)) = (args.next().map(PathBuf::from), args.next().map(PathBuf::from)) else {
        anyhow::bail!("usage: seed <file> <out.torrent> [up-bytes/s]");
    };
    let up = args.next().and_then(|r| r.to_str()?.parse().ok()).map(Rate);
    let file = std::path::absolute(file)?;
    let dir = file.parent().context("file has no directory")?.to_owned();
    let tracker = Tracker::start().await?;
    let bytes = haul_torrent::make_torrent(&file, vec![tracker.url().to_owned()]).await?;
    std::fs::write(&out, &bytes)?;
    let state = tempdir()?;
    let seeder =
        Torrents::new(Config { extra_trackers: vec![tracker.url().to_owned()], ..Config::isolated(&state) });
    seeder.set_limits(None, up);
    let magnet = seeder.save_file(&bytes)?;
    seeder.adopt(&magnet, &dir)?;
    let torrent = seeder.start(&magnet, &dir).await?;
    while torrent.status().phase != Phase::Seeding {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    println!("{magnet}");
    tokio::signal::ctrl_c().await?;
    seeder.shutdown().await;
    let _ = std::fs::remove_dir_all(&state);
    Ok(())
}

fn tempdir() -> Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("haul-seed-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}
