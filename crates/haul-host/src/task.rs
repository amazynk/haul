use std::time::Instant;

use haul_engine::{Progress, scheduler::SegmentView};
use haul_ipc::{Diagnosis, Kind, Lane, State, TaskView};
use haul_store::{TaskRecord, TaskStatus};
use haul_types::Rate;

use crate::{
    diag::History,
    host::Limits,
    meta::TaskMeta,
    retry::Retrying,
    runner::Job,
    torrent::{self, Seeder},
};

/// One download: its durable record plus what's happening right now.
#[derive(Debug)]
pub(crate) struct Task {
    pub(crate) record: TaskRecord,
    pub(crate) job: Option<Job>,
    pub(crate) progress: Progress,
    /// Removed while still stopping; `Some(true)` also deletes its files once it has.
    pub(crate) removed: Option<bool>,
    /// Held by Undo with its original record, checkpoint and place in the queue.
    pub(crate) archived: bool,
    pub(crate) restart_seeder: bool,
    /// Wire protocol of its latest connection.
    pub(crate) protocol: Option<&'static str>,
    pub(crate) kind: Kind,
    /// A torrent's latest report.
    pub(crate) torrent: Option<Box<haul_torrent::Status>>,
    /// A finished torrent still uploading.
    pub(crate) seeder: Option<Seeder>,
    /// Its seeding couldn't start and waits to try again.
    pub(crate) seed_retry: Option<haul_ipc::Retry>,
    /// A fresh link (and headers) to switch to once the running download has stopped.
    pub(crate) relink: Option<(String, Vec<(String, String)>)>,
    /// Waiting to try again after a temporary failure.
    pub(crate) retry: Option<Retrying>,
    pub(crate) meta: TaskMeta,
    /// The running download's limiters.
    pub(crate) limits: Option<Limits>,
    /// Connections the running download may use.
    pub(crate) max_connections: usize,
    pub(crate) started: Option<Instant>,
    pub(crate) history: History,
    pub(crate) diagnosis: Option<Diagnosis>,
    /// Stopping because it turned out to be a file already downloaded.
    pub(crate) duplicate_stop: bool,
}

impl Task {
    pub(crate) fn new(mut record: TaskRecord, done: u64) -> Self {
        let progress = Progress { size: record.size, done, ..Progress::default() };
        let kind = if record.media.is_some() {
            Kind::Video
        } else if haul_torrent::is_torrent_link(&record.url) {
            Kind::Torrent
        } else {
            Kind::Http
        };
        if kind == Kind::Torrent
            && let TaskStatus::Failed(why) = &mut record.status
            && let Some(now) = crate::torrent::upgraded(why)
        {
            *why = now;
        }
        Self {
            record,
            job: None,
            progress,
            removed: None,
            archived: false,
            restart_seeder: false,
            protocol: None,
            kind,
            torrent: None,
            seeder: None,
            seed_retry: None,
            relink: None,
            retry: None,
            meta: TaskMeta::default(),
            limits: None,
            max_connections: 0,
            started: None,
            history: History::default(),
            diagnosis: None,
            duplicate_stop: false,
        }
    }

    pub(crate) fn listed(&self) -> bool {
        self.removed.is_none() && !self.archived
    }

    /// Waiting for a free slot.
    pub(crate) fn startable(&self) -> bool {
        self.record.status == TaskStatus::Queued
            && self.job.is_none()
            && self.listed()
            && self.retry.as_ref().is_none_or(Retrying::due)
    }

    /// Queued or running: still expects to download.
    pub(crate) fn wants_bytes(&self) -> bool {
        self.record.status == TaskStatus::Queued && self.listed()
    }

    /// Has a download that isn't stopping.
    pub(crate) fn running(&self) -> bool {
        self.job.as_ref().is_some_and(|j| !j.stopping())
    }

    /// Bytes still to fetch, if the size is known.
    pub(crate) fn remaining(&self) -> Option<u64> {
        self.progress.size.or(self.record.size).map(|size| size.saturating_sub(self.progress.done))
    }

    pub(crate) fn view(&self, now: Instant) -> TaskView {
        let (record, p) = (&self.record, &self.progress);
        let state = self.state(now);
        let active = matches!(state, State::Probing | State::Running | State::Throttled(_));
        TaskView {
            id: record.id,
            url: record.url.clone(),
            name: record.name.clone(),
            kind: self.kind.clone(),
            size: p.size.or(record.size),
            done: p.done,
            rate: if active { p.rate } else { Rate(0) },
            connections: if active { u32::try_from(p.connections).unwrap_or(u32::MAX) } else { 0 },
            lanes: if active { p.segments.iter().map(lane).collect() } else { Vec::new() },
            added_at: record.added_at,
            path: if state == State::Done { record.path.clone() } else { None },
            torrent: self.torrent.as_deref().map(|t| torrent::stats(t, self.seeder.is_some(), active)),
            protocol: self.protocol.map(str::to_owned),
            finished_at: record.finished_at,
            verified: record.verified,
            retry: self
                .retry
                .as_ref()
                .filter(|_| self.job.is_none() && record.status == TaskStatus::Queued)
                .map(Retrying::view),
            wait_until: self.wait_until(&state, now),
            culls: p.culls.iter().map(|c| cull(c, now)).collect(),
            helpers: if active { tail_races(&p.segments) } else { Vec::new() },
            queue: self.meta.queue.clone(),
            priority: self.meta.priority.unwrap_or_default(),
            speed_limit: self.meta.speed_limit,
            diagnosis: self.diagnosis.clone().filter(|_| active),
            duplicate: self.meta.duplicate.clone(),
            safety: self.meta.safety.clone(),
            hooks: self.meta.hook_runs.clone(),
            rules: self.meta.rules.clone(),
            // Filled in by the streaming server's annotations.
            stream_url: None,
            recording: None,
            unpack: self.meta.unpack.clone(),
            group: self.meta.group.clone(),
            seed_retry: self.seed_retry.clone().filter(|_| self.seeder.is_some()),
            zynk: self.meta.zynk_run.clone(),
            origin: haul_ipc::Origin {
                page: self.meta.referrer.clone(),
                via: self.meta.via,
                tool: self.meta.tool.clone(),
                sha256: self.meta.sha256.clone(),
            },
            state,
        }
    }

    /// When a `Retry-After` wait ends, in Unix seconds, rounded up.
    fn wait_until(&self, state: &State, now: Instant) -> Option<u64> {
        let at = self.progress.throttle?.resume_at?;
        let left = at.checked_duration_since(now).filter(|_| matches!(state, State::Throttled(_)))?;
        Some(crate::until::unix_now() + left.as_secs() + u64::from(left.subsec_nanos() > 0))
    }

    fn state(&self, now: Instant) -> State {
        match &self.record.status {
            TaskStatus::Paused => State::Paused,
            TaskStatus::Done => State::Done,
            TaskStatus::Failed(msg) => State::Failed(msg.clone()),
            TaskStatus::Queued if self.job.is_none() => State::Queued,
            TaskStatus::Queued if self.kind == Kind::Torrent => {
                match self.torrent.as_deref().map(|t| &t.phase) {
                    Some(haul_torrent::Phase::Downloading | haul_torrent::Phase::Seeding) => State::Running,
                    _ => State::Probing,
                }
            }
            TaskStatus::Queued => match self.progress.throttle {
                Some(t) if t.resume_at.is_some_and(|at| at > now) => State::Throttled(t.status),
                _ if self.progress.path.is_none() => State::Probing,
                _ => State::Running,
            },
        }
    }
}

fn cull(c: &haul_engine::scheduler::Cull, now: Instant) -> haul_ipc::Cull {
    let ago = now.saturating_duration_since(c.at).as_secs();
    haul_ipc::Cull {
        conn: c.conn,
        rate: c.rate,
        median: c.median,
        at: crate::until::unix_now().saturating_sub(ago),
    }
}

fn tail_races(segments: &[SegmentView]) -> Vec<haul_ipc::TailRace> {
    let lanes = segments.iter().enumerate();
    lanes
        .filter_map(|(i, s)| Some(haul_ipc::TailRace { lane: u32::try_from(i).ok()?, conn: s.helper? }))
        .collect()
}

fn lane(s: &SegmentView) -> Lane {
    Lane { start: s.start, cursor: s.cursor, end: s.end, conn: s.owner, rate: s.rate }
}
