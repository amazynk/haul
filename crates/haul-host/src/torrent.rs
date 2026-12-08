//! Torrent tasks: a [`Job`] while downloading, then a [`Seeder`] until the ratio is reached.

use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use haul_ipc::{TorrentFile, TorrentStats};
use haul_torrent::{Phase, Status, Torrents};
use haul_types::TaskId;
use tokio::sync::{mpsc, oneshot};

use crate::{
    retry::{RetryPolicy, Retrying},
    runner::{Ended, Event, Job},
};

/// How often a running torrent reports.
const POLL: Duration = Duration::from_millis(500);

/// Everything one torrent needs.
#[derive(Debug, Clone)]
pub(crate) struct Spec {
    pub(crate) id: TaskId,
    pub(crate) link: String,
    pub(crate) dir: PathBuf,
    pub(crate) torrents: Torrents,
}

/// Downloads until every piece is here; the torrent stays in the session, seeding.
pub(crate) fn download(spec: Spec, events: mpsc::UnboundedSender<Event>) -> Job {
    let report = events.clone();
    Job::spawn(spec.id, events, move |stopped| run(spec, stopped, report))
}

async fn run(spec: Spec, mut stopped: oneshot::Receiver<()>, events: mpsc::UnboundedSender<Event>) -> Ended {
    let torrent = tokio::select! {
        started = spec.torrents.start(&spec.link, &spec.dir) => match started {
            Ok(torrent) => torrent,
            Err(e) => return Ended::Failed(failure(&e)),
        },
        _ = &mut stopped => return Ended::Stopped,
    };
    let mut every = tokio::time::interval(POLL);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = &mut stopped => {
                if let Err(e) = spec.torrents.pause(&torrent).await {
                    tracing::debug!(id = %spec.id, error = %format!("{e:#}"), "could not pause torrent");
                }
                return Ended::Stopped;
            }
            _ = every.tick() => {
                let status = torrent.status();
                match &status.phase {
                    Phase::Seeding => return Ended::Torrent(Box::new(status)),
                    Phase::Failed(msg) => return Ended::Failed(failed(msg)),
                    _ => {
                        let _ = events.send(Event::Torrent(spec.id, Box::new(status)));
                    }
                }
            }
        }
    }
}

/// Uploads a finished torrent until `ratio` is reached or it's stopped. Dropping it stops it
/// for now (it seeds again on the next run).
#[derive(Debug)]
pub(crate) struct Seeder {
    stop: Option<oneshot::Sender<bool>>,
}

impl Seeder {
    pub(crate) fn start(
        spec: Spec,
        ratio: Option<f32>,
        retry: RetryPolicy,
        events: mpsc::UnboundedSender<Event>,
    ) -> Self {
        let (stop, stopped) = oneshot::channel();
        tokio::spawn(seed(spec, ratio, retry, stopped, events));
        Self { stop: Some(stop) }
    }

    /// `for_good` ends seeding (the torrent leaves the session); otherwise only until the next run.
    pub(crate) fn stop(&mut self, for_good: bool) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(for_good);
        }
    }
}

async fn seed(
    spec: Spec,
    ratio: Option<f32>,
    retry: RetryPolicy,
    stopped: oneshot::Receiver<bool>,
    events: mpsc::UnboundedSender<Event>,
) {
    let reached = async {
        if ratio.is_some_and(|r| r <= 0.0) {
            return Ok::<_, haul_torrent::Error>(());
        }
        let torrent = start(&spec, &retry, &events).await?;
        let mut every = tokio::time::interval(POLL);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            every.tick().await;
            let status = torrent.status();
            let done = ratio.is_some_and(|r| status.ratio() >= f64::from(r));
            let _ = events.send(Event::Torrent(spec.id, Box::new(status)));
            if done {
                return Ok(());
            }
        }
    };
    let for_good = tokio::select! {
        result = reached => {
            if let Err(e) = result {
                tracing::warn!(id = %spec.id, error = %format!("{e:#}"), "could not seed");
            }
            true
        }
        for_good = stopped => for_good.unwrap_or(false),
    };
    if for_good && let Err(e) = spec.torrents.forget(&spec.link).await {
        tracing::warn!(id = %spec.id, error = %format!("{e:#}"), "could not stop seeding");
    }
    let _ = events.send(Event::SeedEnded(spec.id, for_good));
}

/// Starts seeding; an error that may pass (the session can't open, say) is tried again with
/// `policy`'s back-off. Returns the last error once it's permanent or the tries run out.
async fn start(
    spec: &Spec,
    policy: &RetryPolicy,
    events: &mpsc::UnboundedSender<Event>,
) -> haul_torrent::Result<haul_torrent::Torrent> {
    let mut previous: Option<Retrying> = None;
    loop {
        match spec.torrents.start(&spec.link, &spec.dir).await {
            Ok(torrent) => {
                if previous.is_some() {
                    let _ = events.send(Event::SeedRetry(spec.id, None));
                }
                return Ok(torrent);
            }
            Err(e) if haul_torrent::is_permanent(&e) => return Err(e),
            Err(e) => {
                let Some(next) = Retrying::next(previous.as_ref(), policy, seed_failure(&e), None, 0) else {
                    return Err(e);
                };
                tracing::info!(
                    id = %spec.id,
                    attempt = next.attempt,
                    error = %format!("{e:#}"),
                    "seeding couldn't start; trying again"
                );
                let _ = events.send(Event::SeedRetry(spec.id, Some(next.view())));
                tokio::time::sleep_until(next.at.into()).await;
                previous = Some(next);
            }
        }
    }
}

/// Why a torrent couldn't be added or downloaded, in librqbit's words.
pub(crate) fn failure(e: &haul_torrent::Error) -> haul_ipc::Msg {
    failed(&format!("{e:#}"))
}

/// A torrent's failure as an older version saved it: librqbit's words, which the store reads as
/// plain text or, when they look like one, a common reason. Torrent failures have their own id
/// now; the host's own reasons (`BitTorrent isn't available`, `already downloaded`…) stay
/// (`None`).
pub(crate) fn upgraded(why: &haul_ipc::Msg) -> Option<haul_ipc::Msg> {
    let words = if why.id == haul_ipc::msg::TEXT {
        why.arg("text")
    } else if haul_ipc::Failure::of_msg(why).is_some() {
        why.words()
    } else {
        None
    };
    words.map(failed)
}

/// Why seeding couldn't start, in librqbit's words.
fn seed_failure(e: &haul_torrent::Error) -> haul_ipc::Msg {
    haul_ipc::Msg::new("seed-failed").with("error", format!("{e:#}"))
}

fn failed(words: &str) -> haul_ipc::Msg {
    haul_ipc::Msg::new("download-torrent-failed").with("error", words)
}

/// Takes the torrent out of the session; with `delete`, also deletes what it downloaded.
pub(crate) fn discard(torrents: Torrents, link: String, path: Option<PathBuf>, delete: bool) {
    tokio::spawn(async move {
        let result = if delete { torrents.remove(&link).await } else { torrents.forget(&link).await };
        if let Err(e) = result {
            tracing::warn!(link, error = %format!("{e:#}"), "could not drop torrent");
        }
        // A torrent that finished seeding is no longer in the session.
        if delete && let Some(path) = path {
            remove_path(&path);
        }
    });
}

fn remove_path(path: &Path) {
    let removed = if path.is_dir() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) };
    match removed {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            tracing::warn!(error = %e, file = %path.display(), "could not delete");
        }
        _ => {}
    }
}

/// The name that decides a finished torrent's category: its largest file's.
pub(crate) fn category_name(status: &Status) -> Option<String> {
    let largest = status.files.iter().max_by_key(|f| f.size)?;
    largest.path.file_name().map(|n| n.to_string_lossy().into_owned())
}

/// `live`: downloading or seeding right now, so the rates are current.
pub(crate) fn stats(status: &Status, seeding: bool, live: bool) -> TorrentStats {
    let live = live || seeding;
    TorrentStats {
        up: if live { status.up } else { haul_types::Rate(0) },
        uploaded: status.uploaded,
        seeds: if live { status.seeds } else { 0 },
        peers: if live { status.peers } else { 0 },
        pieces: status.pieces.clone(),
        piece_count: status.piece_count,
        seeding,
        files: status
            .files
            .iter()
            .map(|f| TorrentFile { path: f.path.clone(), size: f.size, done: f.done })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use haul_ipc::Msg;

    use super::*;

    /// librqbit's words saved by older versions read as a torrent failure; Haul's own reasons stay.
    #[test]
    fn torrent_failures_saved_as_text() {
        for words in [
            "not a valid .torrent file: bencode error",
            "a file of this torrent already exists in /dl/Show",
            "starting the BitTorrent session: Address already in use (os error 98)",
            "connection reset by peer",
        ] {
            let saved = Msg::failure_text(words);
            let now = upgraded(&saved).unwrap_or(saved);
            assert_eq!(
                (now.id.as_str(), now.arg("error")),
                ("download-torrent-failed", Some(words)),
                "{words}"
            );
        }
        for kept in ["BitTorrent isn't available", "already downloaded", "flagged by the virus scanner"] {
            assert_eq!(upgraded(&Msg::failure_text(kept)), None, "{kept}");
        }
        assert_eq!(upgraded(&failed("x")), None, "already a torrent failure");
    }
}
