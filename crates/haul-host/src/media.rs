//! Streaming video tasks (HLS, DASH, live recordings, yt-dlp pages), run by haul-media.

use std::{path::PathBuf, sync::Arc, time::Duration};

use haul_engine::Progress;
use haul_http::HttpConfig;
use haul_ipc::Msg;
use haul_types::{MediaSpec, TaskId};
use tokio::sync::{mpsc, watch};

use crate::runner::{Ended, Event, Job, http_config};

/// Segments fetched at once.
const PARALLEL: usize = 6;

#[derive(Debug)]
pub(crate) struct Spec {
    pub(crate) id: TaskId,
    pub(crate) url: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) media: MediaSpec,
    pub(crate) dir: PathBuf,
    pub(crate) name: Option<String>,
    /// The file an earlier, unfinished run was writing; it carries on from there.
    pub(crate) previous: Option<PathBuf>,
    pub(crate) journal: Arc<dyn haul_engine::Journal>,
    pub(crate) http: HttpConfig,
    pub(crate) ffmpeg: Option<PathBuf>,
    pub(crate) ytdlp: Option<PathBuf>,
    /// Where segments are published as they land, for playing before the file is saved.
    pub(crate) growing: haul_media::Growing,
}

pub(crate) fn download(spec: Spec, events: mpsc::UnboundedSender<Event>) -> Job {
    let id = spec.id;
    Job::spawn(id, events.clone(), move |stopped| async move {
        let http = match http_config(spec.http, &spec.headers) {
            Ok(http) => http,
            Err(e) => return Ended::Failed(Msg::failure(&e)),
        };
        let job = haul_media::Job {
            variant: spec.media.variant,
            http,
            headers: spec.headers,
            name: spec.name,
            parallel: PARALLEL,
            ffmpeg: spec.ffmpeg,
            ytdlp: spec.ytdlp,
            format_id: spec.media.format_id.clone(),
            record_for: spec.media.record_secs.map(Duration::from_secs),
            resume: spec.previous,
            file_journal: Some((spec.journal, crate::fetch::checkpoint_key(id))),
            growing: spec.growing,
            ..haul_media::Job::new(spec.url, spec.media.format, spec.dir)
        };
        let (tx, mut rx) = watch::channel(haul_media::Progress::default());
        let run = haul_media::download(job, tx, async {
            let _ = stopped.await;
        });
        tokio::pin!(run);
        let mut recorded = None;
        loop {
            tokio::select! {
                result = &mut run => return match result {
                    Ok(outcome) => {
                        if let Some(note) = &outcome.note {
                            tracing::info!(%id, note, "video saved");
                        }
                        Ended::Saved { path: outcome.path, bytes: outcome.bytes }
                    }
                    Err(haul_media::Error::Stopped) => Ended::Stopped,
                    Err(e) if e.is_transient() => Ended::Retry { reason: failure(&e), after: None },
                    Err(e) => Ended::Failed(failure(&e)),
                },
                Ok(()) = rx.changed() => {
                    let p = rx.borrow_and_update().clone();
                    let secs = p.recorded.map(|d| d.as_secs());
                    if let Some(s) = secs.filter(|_| secs != recorded) {
                        let _ = events.send(Event::Recorded(id, s));
                    }
                    recorded = secs;
                    let progress = Progress {
                        size: p.estimate,
                        done: p.done,
                        rate: p.rate,
                        connections: if p.segments_done < p.segments { PARALLEL } else { 0 },
                        path: p.path,
                        ..Progress::default()
                    };
                    let _ = events.send(Event::Progress(id, progress));
                }
            }
        }
    })
}

/// Why a video download failed, in the user's language where it's a common reason.
fn failure(e: &haul_media::Error) -> Msg {
    use haul_media::Error as E;
    match e {
        E::Drm(_) => Msg::new("ytdlp-drm"),
        E::NoYtdlp => Msg::new("ytdlp-missing"),
        E::Ytdlp(error) => Msg::from_ytdlp(error),
        E::NeedsFfmpeg(what) => Msg::new("download-needs-ffmpeg").with("what", what),
        E::Ffmpeg(error) => Msg::new("download-ffmpeg-failed").with("error", error),
        E::Http(_, source) => crate::fetch::source_failure(source)
            .map_or_else(|| Msg::failure(e), |f| crate::fetch::with_words(f, e)),
        E::Unsupported(_) | E::Io(_) | E::Stopped => Msg::failure(e),
    }
}
