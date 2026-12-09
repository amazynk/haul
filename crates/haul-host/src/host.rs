mod adding;
mod finish;
mod history;
mod lan;
mod metalink;
mod network;
mod playlist;
mod queue;
mod secrets;
mod streaming;
mod subscribe;
mod tools;
mod unpack;
mod watch;

use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};

use haul_engine::{Journal, Limiter, Progress, Target, part_path};
use haul_ipc::{
    AddRequest, Added, CHECKSUM_MISMATCH, Command, DUPLICATE, DuplicateAction, HostSettings, Kind, Msg,
    NO_TORRENTS, Snapshot, State, Totals, Until,
};
use haul_store::{NETWORK, Store, TaskRecord, TaskStatus};
use haul_torrent::Torrents;
use haul_types::{Rate, TaskId};
use tokio::{sync::mpsc, task::AbortHandle};

pub(crate) use self::{
    queue::Limits,
    unpack::{Kept, UnpackRun},
};
use crate::{
    HostConfig, categorise, fetch,
    hosts::Hosts,
    media, meta, pace, polite,
    power::Power,
    runner::{Ended, Event, Job, Spec},
    saved::{self, Saved},
    task::Task,
    torrent::{self, Seeder},
    until::{self, unix_now, unix_now_f64},
};

/// The task list and the rules for moving tasks between states.
#[derive(Debug)]
pub(crate) struct Host {
    store: Arc<Store>,
    config: HostConfig,
    settings: HostSettings,
    /// In queue order.
    tasks: Vec<Task>,
    history: history::QueueHistory,
    saved: Saved,
    /// Shared by every download: the tighter of the user's limit and "finish by" pacing.
    limiter: Limiter,
    pace: Option<Rate>,
    sleep_when_done: bool,
    link_capacity: Option<Rate>,
    /// Checks the "pause until" condition.
    watcher: Option<AbortHandle>,
    power: Power,
    events: mpsc::UnboundedSender<Event>,
    /// Shutting down: nothing new starts.
    closing: bool,
    /// The `BitTorrent` session, if enabled; it starts with the first torrent.
    torrents: Option<Torrents>,
    /// Shared by each named queue's downloads, under the global limiter.
    queue_limiters: HashMap<String, Limiter>,
    /// Shared by each host profile's downloads.
    profile_limiters: HashMap<String, Limiter>,
    hosts: Hosts,
    polite: polite::Controller,
    /// Measures round trips while polite mode is on.
    prober: Option<AbortHandle>,
    /// Asks for the user's idle time while polite mode watches for activity.
    idler: Option<AbortHandle>,
    polite_target: polite::Target,
    /// The wake-up the OS confirmed.
    next_wake: Option<u64>,
    browser_contact: Option<u64>,
    lan: lan::Lan,
    /// The LAN view clients last saw, to tell when it changed.
    lan_seen: haul_ipc::LanView,
    streaming: streaming::Streaming,
    ytdlp: tools::Ytdlp,
    /// Downloads at once while `settings.auto_active` is on.
    slots: crate::slots::Slots,
    /// baler, and the archives waiting for it.
    unpacker: unpack::Unpacker,
    /// Taken while a playlist is listed, so listings run one at a time.
    listing: Arc<tokio::sync::Mutex<()>>,
    /// Playlists videos were added from, and which are watched for new videos.
    follows: subscribe::Follows,
}

impl Host {
    pub(crate) fn restore(
        store: Arc<Store>,
        mut config: HostConfig,
        events: mpsc::UnboundedSender<Event>,
    ) -> Self {
        config.download_dir = crate::dirs::usable(&config.download_dir, std::env::home_dir().as_deref());
        let records = store.tasks().unwrap_or_else(|e| {
            tracing::warn!(error = %e, "could not load tasks");
            Vec::new()
        });
        let history = history::QueueHistory::load(&store);
        let mut metas = meta::load(&store);
        let tasks = records
            .into_iter()
            .map(|record| {
                let done = saved_bytes(&store, &record, config.options.boot_id.as_deref());
                let id = record.id;
                let mut task = Task::new(record, done);
                task.archived = history.hidden.contains(&id);
                task.meta = metas.remove(&id).unwrap_or_default();
                task
            })
            .collect();
        let mut settings = saved::load_settings(&store).unwrap_or_else(|| HostSettings {
            max_active: u32::try_from(config.max_active).unwrap_or(u32::MAX),
            max_connections: u32::try_from(config.options.max_connections).unwrap_or(u32::MAX),
            auto_active: config.auto,
            auto_connections: config.auto,
            ..HostSettings::default()
        });
        settings.download_dir = settings_dir(&settings.download_dir, &config.download_dir);
        let saved = saved::load(&store);
        let power = Power::new(Arc::clone(&config.system), events.clone(), config.sleep_grace);
        let torrents = config.torrents.clone().map(Torrents::new);
        let hosts = Hosts::load(&store);
        let mut host = Self {
            link_capacity: store.link_capacity(NETWORK).ok().flatten(),
            store,
            config,
            settings,
            tasks,
            history,
            saved,
            limiter: Limiter::default(),
            pace: None,
            sleep_when_done: false,
            watcher: None,
            power,
            events,
            closing: false,
            torrents,
            queue_limiters: HashMap::new(),
            profile_limiters: HashMap::new(),
            hosts,
            polite: polite::Controller::default(),
            prober: None,
            idler: None,
            polite_target: Arc::new(Mutex::new(None)),
            next_wake: None,
            browser_contact: None,
            lan: lan::Lan::default(),
            lan_seen: haul_ipc::LanView::default(),
            streaming: streaming::Streaming::default(),
            ytdlp: tools::Ytdlp::default(),
            slots: crate::slots::Slots::default(),
            unpacker: unpack::Unpacker::default(),
            listing: Arc::default(),
            follows: subscribe::Follows::default(),
        };
        match host.saved.paused_until {
            Some(Until::Restart) => host.until_met(Until::Restart),
            Some(until) => host.watch(until),
            None => {}
        }
        host.migrate_stored_secrets();
        host.repace();
        host.resume_seeding();
        host.run_schedule();
        host.arm_wake();
        host.upkeep_lan();
        host.rescan_ytdlp();
        host.rescan_baler();
        host.reset_unpacks();
        host.trash_unseeded();
        host.load_follows();
        host
    }

    pub(crate) fn apply(&mut self, command: Command) {
        let before = self.before_edit(&command);
        match command {
            Command::Add(request) => {
                self.add(request);
            }
            Command::AddReviewed(requests) => {
                for request in requests {
                    self.add_request(request, true);
                }
            }
            Command::Pause(id) => {
                // The user's own pause outlasts "pause until".
                self.saved.held.retain(|&h| h != id);
                self.pause(id);
            }
            Command::Resume(id) => self.resume(id),
            Command::Remove { id, delete_file } => {
                self.remove(id, delete_file);
            }
            Command::Archive(ids) => self.archive(&ids),
            Command::UndoQueue { expected } => self.travel_history(false, expected.as_ref()),
            Command::RedoQueue => self.travel_history(true, None),
            Command::PauseAll => {
                for id in self.ids() {
                    self.pause(id);
                }
            }
            Command::ResumeAll => self.resume_all(),
            Command::SetLimit(limit) => {
                self.saved.limit = limit.filter(|r| r.0 > 0);
                self.save_state();
                self.repace();
            }
            Command::Move { id, index } => self.move_to(id, index),
            Command::PauseUntil(until) => self.pause_until(until),
            Command::FinishBy(deadline) => {
                self.saved.finish_by = deadline;
                self.save_state();
                // A new deadline is paced from scratch.
                self.pace = None;
                self.repace();
            }
            Command::SleepWhenDone(on) => self.sleep_when_done = on && self.power.can_sleep(),
            Command::BrowserContact => self.browser_contact = Some(unix_now()),
            Command::Configure(settings) => self.configure(settings),
            Command::RefreshLink { id, url, headers } => self.refresh_link(id, url, headers),
            Command::Login { id, credentials, remember } => self.login(id, credentials, remember),
            Command::ForgetLogin(host) => self.forget_login(&host),
            Command::Passphrase { id, passphrase, remember } => self.passphrase(id, passphrase, remember),
            Command::Reorder { ids, to } => self.reorder(&ids, to),
            Command::SetPriority { ids, priority } => self.set_priority(&ids, priority),
            Command::SetQueue { ids, queue } => self.set_queue(&ids, queue),
            Command::SetTaskLimit { id, limit } => self.set_task_limit(id, limit),
            Command::AddPattern { pattern, request } => match haul_rules::expand(&pattern) {
                Ok(links) => self.add_many(links, &request),
                Err(e) => tracing::warn!(error = %e, pattern, "bad batch pattern"),
            },
            Command::AddList { text, request } => self.add_many(haul_rules::parse_links(&text), &request),
            Command::AllowDuplicate(id) => self.allow_duplicate(id),
            Command::LanStartPairing => self.lan_start_pairing(),
            Command::LanStopPairing => self.lan_stop_pairing(),
            Command::LanPair { addr, code } => self.lan_pair(&addr, code),
            Command::LanUnpair(fingerprint) => self.lan_unpair(&fingerprint),
            Command::Stream(id) => {
                self.stream(id);
            }
            Command::Play { id, player } => self.play(id, player.as_deref()),
            Command::StopStream(id) => self.streaming.stop(id),
            Command::ResolveMedia { url, headers } => self.resolve_media(url, headers, false),
            Command::PickPlaylist { url, headers } => self.resolve_media(url, headers, true),
            Command::AddPlaylist(add) => self.add_playlist(*add),
            Command::WatchPlaylist { group, watch } => self.set_watch(group, watch),
            Command::CheckPlaylist(group) => self.check_playlist(group, false),
            Command::CatchUpPlaylist(group) => self.check_playlist(group, true),
            Command::Unpack { id, password, remember } => self.unpack(id, password, remember),
            Command::OpenInBaler(id) => self.open_in_baler(id),
            Command::GetBaler => self.get_baler(),
            Command::InstallYtdlp => self.install_ytdlp(),
            Command::RemoveYtdlp => self.remove_ytdlp(),
        }
        self.after_edit(before);
        self.schedule();
    }

    /// Handles a background report; true when it changed something clients see at once.
    pub(crate) fn on_event(&mut self, event: Event) -> bool {
        match event {
            Event::Progress(id, progress) => {
                let changed = self.progressed(id, progress);
                if changed {
                    self.repace();
                }
                return changed;
            }
            Event::Ended(id, ended) => self.ended(id, ended),
            Event::Metalink(id, names) => self.metalink_files(id, names),
            Event::Torrent(id, status) => {
                let named = self.torrent_progressed(id, status);
                if named {
                    self.repace();
                }
                return named;
            }
            Event::SeedEnded(id, for_good) => self.seed_ended(id, for_good),
            Event::SeedRetry(id, retry) => {
                if let Some(task) = self.find(id) {
                    task.seed_retry = retry;
                }
            }
            Event::UntilMet(until) => self.until_met(until),
            Event::SleepDue => self.sleep_due(),
            Event::Inhibitor(result) => {
                let wanted = self.wants_awake();
                self.power.acquired(result, wanted);
                return false;
            }
            Event::Latency(rtt) => {
                self.latency(rtt);
                return false;
            }
            Event::Idle(idle) => {
                self.user_idle(idle);
                return false;
            }
            Event::Safety(id, report) => self.safety_checked(id, report),
            Event::Hook(id, index, outcome) => self.hook_done(id, index, outcome),
            Event::ZynkDone(id, state) => self.zynk_done(id, state),
            Event::Hashed(id, sha256) => self.hashed(id, sha256),
            Event::WakeArmed(at, result) => self.wake_armed(at, result),
            Event::LanStarted(name, started) => self.lan_started(&name, started),
            Event::LanPaired(paired) => self.lan_paired(paired),
            Event::Recorded(id, secs) => {
                self.recorded(id, secs);
                return false;
            }
            Event::Resolved(url, result) => {
                self.streaming.resolved(&url, result);
                return true;
            }
            Event::YtdlpStep(job) => return self.ytdlp_step(job),
            Event::YtdlpDone(result) => {
                self.ytdlp_done(result);
                return true;
            }
            Event::YtdlpVersion(path, modified, version) => {
                self.ytdlp_version(path, modified, version);
                return true;
            }
            Event::Unpacked(id, run) => {
                self.unpacked(id, *run);
                return true;
            }
            Event::Trashed(id, result) => {
                self.trashed(id, result);
                return true;
            }
            Event::BalerInstalled(result) => {
                self.baler_installed(result);
                return true;
            }
            Event::BalerChecked(candidate, available) => {
                self.baler_checked(&candidate, available);
                return true;
            }
            Event::Checked(group, result) => self.playlist_checked(group, result),
        }
        self.schedule();
        true
    }

    /// Periodic upkeep: "finish by" pacing and the link capacity. True when clients should hear.
    pub(crate) fn tick(&mut self) -> bool {
        let before = (self.link_capacity, self.saved.finish_by);
        self.link_capacity = self.store.link_capacity(NETWORK).ok().flatten().or(self.link_capacity);
        self.repace_or_settle(true);
        let retried = self.retries_due();
        let scheduled = self.run_schedule();
        if scheduled {
            self.schedule();
        }
        // Peers come and go on their own.
        let lan = self.lan_view();
        let lan_changed = lan != self.lan_seen;
        self.lan_seen = lan;
        let ytdlp = self.upkeep_ytdlp();
        let baler = self.upkeep_baler();
        let watched = self.check_due_playlists();
        (self.link_capacity, self.saved.finish_by) != before
            || retried
            || scheduled
            || lan_changed
            || ytdlp
            || baler
            || watched
    }

    /// Runs the top tasks of each queue (by priority, then order) up to its `max_active`.
    /// Running tasks below them give way and stay queued, keeping their progress.
    pub(crate) fn schedule(&mut self) {
        if !self.closing {
            let wanted = self.wanted();
            for (task, &want) in self.tasks.iter_mut().zip(&wanted) {
                if task.running() && !want {
                    tracing::debug!(id = %task.record.id, "yielding to a task above it");
                    if let Some(job) = &mut task.job {
                        job.stop();
                    }
                }
            }
            for i in self.run_order() {
                if wanted[i] && self.tasks[i].startable() {
                    self.start(i);
                }
            }
            // Resuming a task with a known size can start a transfer before the next upkeep tick.
            self.repace();
            self.reshare();
        }
        self.upkeep_power();
    }

    /// Stops every download; their tasks stay queued for the next run.
    pub(crate) fn close(&mut self) {
        self.closing = true;
        self.tasks.iter_mut().filter_map(|t| t.job.as_mut()).for_each(Job::stop);
        // Unfinished seeding carries on next run.
        self.tasks.iter_mut().filter_map(|t| t.seeder.as_mut()).for_each(|s| s.stop(false));
        if let Some(w) = self.watcher.take() {
            w.abort();
        }
        if let Some(p) = self.prober.take() {
            p.abort();
        }
        if let Some(i) = self.idler.take() {
            i.abort();
        }
        self.power.close();
    }

    /// Polite mode is measuring.
    pub(crate) fn probing(&self) -> bool {
        self.prober.is_some()
    }

    pub(crate) fn has_jobs(&self) -> bool {
        self.tasks.iter().any(|t| t.job.is_some())
    }

    /// Downloading or seeding.
    pub(crate) fn busy(&self) -> bool {
        self.tasks.iter().any(|t| t.job.is_some() || t.seeder.is_some())
    }

    /// Closes the torrent session, once nothing uses it.
    pub(crate) async fn shut_down_torrents(&self) {
        if let Some(torrents) = &self.torrents {
            torrents.shutdown().await;
        }
    }

    pub(crate) fn snapshot(&self) -> Snapshot {
        let now = Instant::now();
        let tasks: Vec<_> = self.tasks.iter().filter(|t| t.listed()).map(|t| t.view(now)).collect();
        let mut totals = Totals {
            undo_added_batch: self.history.last_added_batch().to_vec(),
            limit: self.saved.limit,
            paused_until: self.saved.paused_until,
            finish_by: self.saved.finish_by,
            sleep_when_done: self.sleep_when_done,
            sleep_unavailable: !self.power.can_sleep(),
            link_capacity: self.link_capacity,
            settings: self.shown_settings(),
            logins: self.logins(),
            hosts: self.hosts.infos(&self.settings.host_profiles),
            polite: self.polite.state(),
            next_wake: self.next_wake,
            browser_contact: self.browser_contact,
            lan: self.lan_view(),
            ytdlp: self.ytdlp.status().clone(),
            baler: self.unpacker.status().clone(),
            playlists: self.follows.views(),
            active_limit: u32::try_from(self.queue_max("")).unwrap_or(u32::MAX),
            ..Totals::default()
        };
        for view in &tasks {
            totals.up = Rate(totals.up.0 + view.torrent.as_ref().map_or(0, |t| t.up.0));
            match view.state {
                State::Probing | State::Running | State::Throttled(_) => {
                    totals.active += 1;
                    totals.down = Rate(totals.down.0 + view.rate.0);
                }
                State::Queued => totals.queued += 1,
                State::Paused | State::Done | State::Failed(_) => {}
            }
        }
        let (tasks, totals) = self.streaming.annotate(tasks, totals);
        Snapshot { tasks, totals }
    }

    /// A link that's already in the list isn't added again; a failed one is retried.
    pub(crate) fn add(&mut self, request: AddRequest) -> Added {
        let added = self.add_request(request, false);
        if let Added::New(id) = added {
            self.record_added(vec![id]);
        }
        added
    }

    fn add_request(&mut self, mut request: AddRequest, reviewed: bool) -> Added {
        let mut failed = None;
        if let Some(bytes) = request.torrent.take() {
            match self.torrents.as_ref().map(|t| t.save_file(&bytes)) {
                Some(Ok(magnet)) => request.url = magnet,
                Some(Err(e)) => failed = Some(torrent::failure(&e)),
                None => failed = Some(Msg::new(NO_TORRENTS)),
            }
        } else if self.torrents.is_none() && haul_torrent::is_torrent_link(&request.url) {
            failed = Some(Msg::new(NO_TORRENTS));
        } else if let Some(direct) = haul_zynk::resolve_share_url(&request.url) {
            request.url = direct;
        }
        let key = identity(&request.url);
        let same = self
            .tasks
            .iter_mut()
            .find(|t| t.listed() && identity(&t.record.url) == key && !missing_output(&t.record));
        let mut same_link = None;
        if let Some(task) = same {
            // The same link still downloading is the same download, whatever the setting.
            if reviewed
                || task.record.status != TaskStatus::Done
                || self.settings.duplicates == DuplicateAction::Skip
            {
                let record = &task.record;
                let name = record.path.as_deref().and_then(Path::file_name);
                let name = name.map(|n| n.to_string_lossy().into_owned()).or_else(|| record.name.clone());
                let existing = Added::Existing { id: record.id, dir: record.dir.clone(), name };
                if matches!(record.status, TaskStatus::Failed(_)) {
                    let id = record.id;
                    if request.via == Some(haul_ipc::Via::Browser) {
                        task.record.headers = request.headers;
                    }
                    self.resume(id);
                }
                return existing;
            }
            same_link = Some(task.record.id);
        }
        let mut vetted = self.vet(&request, same_link);
        vetted.meta.keep_batch_folder = reviewed && request.dir.is_some();
        failed = failed.or(vetted.failed);
        let id = match self.store.next_task_id() {
            Ok(id) => id,
            Err(e) => {
                tracing::warn!(error = %e, "could not allocate a persistent task id");
                TaskId(self.tasks.iter().map(|t| t.record.id.0).max().unwrap_or(0) + 1)
            }
        };
        // While "pause until" holds, new tasks wait with the rest.
        let held = !vetted.paused && self.saved.paused_until.is_some();
        if held {
            self.saved.held.push(id);
            self.save_state();
        }
        let name =
            request.name.as_deref().and_then(safe_name).or_else(|| haul_torrent::magnet_name(&request.url));
        let record = TaskRecord {
            id,
            url: request.url,
            dir: vetted.dir.unwrap_or_else(|| self.download_dir()),
            headers: request.headers,
            name,
            status: match failed {
                Some(msg) => TaskStatus::Failed(msg),
                None if vetted.paused || held => TaskStatus::Paused,
                None => TaskStatus::Queued,
            },
            size: None,
            added_at: unix_now(),
            path: None,
            finished_at: None,
            media: request.media,
            mirrors: request.mirrors,
            checksum: request.checksum,
            credentials: request.credentials,
            login_saved: false,
            metalink_file: None,
            verified: None,
        };
        let mut record = record;
        self.keep_login(&mut record);
        self.save(&record);
        let mut task = Task::new(record, 0);
        task.meta = vetted.meta;
        self.tasks.push(task);
        self.save_meta();
        Added::New(id)
    }

    /// True if it paused the task. Pausing a seeding torrent ends its seeding.
    fn pause(&mut self, id: TaskId) -> bool {
        let Some(task) = self.find(id) else { return false };
        if let Some(seeder) = &mut task.seeder {
            seeder.stop(true);
            return false;
        }
        if task.record.status != TaskStatus::Queued {
            return false;
        }
        task.record.status = TaskStatus::Paused;
        if let Some(job) = &mut task.job {
            job.stop();
        }
        let record = task.record.clone();
        self.save(&record);
        true
    }

    fn resume(&mut self, id: TaskId) {
        let Some(task) = self.find(id) else { return };
        if !matches!(task.record.status, TaskStatus::Paused | TaskStatus::Failed(_)) {
            return;
        }
        task.record.status = TaskStatus::Queued;
        task.retry = None;
        let cleared_zynk = task.meta.zynk_run.take().is_some();
        let record = task.record.clone();
        self.save(&record);
        if cleared_zynk {
            self.save_meta();
        }
    }

    /// A fresh link for a task; a running download switches once it has stopped.
    fn refresh_link(&mut self, id: TaskId, url: String, headers: Vec<(String, String)>) {
        let Some(i) = self.tasks.iter().position(|t| t.record.id == id && t.listed()) else {
            return;
        };
        let task = &mut self.tasks[i];
        if task.record.status == TaskStatus::Done || task.kind == Kind::Torrent {
            return;
        }
        match &mut task.job {
            Some(job) => {
                job.stop();
                task.relink = Some((url, headers));
            }
            None => relink(&self.store, task, url, headers),
        }
    }

    fn resume_all(&mut self) {
        self.end_pause_until();
        self.ids().into_iter().for_each(|id| self.resume(id));
    }

    fn remove(&mut self, id: TaskId, delete_file: bool) -> bool {
        let Some(i) = self.tasks.iter().position(|t| t.record.id == id && t.listed()) else {
            return false;
        };
        if let Err(e) = self.store.remove_task(id) {
            tracing::warn!(error = %e, %id, "could not forget task");
            return false;
        }
        self.forget_secrets(id);
        self.streaming.forget(id);
        self.forget_unpack(id);
        // Its seeding ends here too: archives kept for the Trash go, unless the files do.
        if !delete_file {
            self.seeding_over(i);
        }
        let task = &mut self.tasks[i];
        if let Some(seeder) = &mut task.seeder {
            seeder.stop(false);
        }
        // A running download's files are deleted once it has let go of them.
        if let Some(job) = &mut task.job {
            job.stop();
            task.removed = Some(delete_file);
        } else {
            let task = self.tasks.remove(i);
            self.discard(task, delete_file, None);
        }
        self.save_meta();
        self.sync_catalog();
        true
    }

    /// Puts a task at `index` among the visible tasks; running tasks keep running.
    fn move_to(&mut self, id: TaskId, index: usize) {
        let Some(from) = self.tasks.iter().position(|t| t.record.id == id && t.listed()) else {
            return;
        };
        let task = self.tasks.remove(from);
        let to = self
            .tasks
            .iter()
            .enumerate()
            .filter(|(_, t)| t.listed())
            .nth(index)
            .map_or(self.tasks.len(), |(i, _)| i);
        self.tasks.insert(to, task);
        self.save_order();
    }

    /// Pauses everything that would run, remembering what to resume when `until` holds.
    fn pause_until(&mut self, until: Until) {
        let paused: Vec<_> = self.ids().into_iter().filter(|&id| self.pause(id)).collect();
        self.saved.held.extend(paused);
        self.saved.paused_until = Some(until);
        self.save_state();
        self.watch(until);
    }

    fn watch(&mut self, until: Until) {
        if let Some(w) = self.watcher.take() {
            w.abort();
        }
        self.watcher =
            until::watch(until, Arc::clone(&self.config.system), self.config.poll_every, self.events.clone());
    }

    fn until_met(&mut self, until: Until) {
        if self.saved.paused_until != Some(until) {
            return;
        }
        tracing::debug!(?until, "pause ended");
        let held = std::mem::take(&mut self.saved.held);
        self.end_pause_until();
        for id in held {
            self.resume(id);
        }
    }

    fn end_pause_until(&mut self) {
        if let Some(w) = self.watcher.take() {
            w.abort();
        }
        self.saved.paused_until = None;
        self.saved.held.clear();
        self.save_state();
    }

    fn configure(&mut self, mut settings: HostSettings) {
        settings.seed_ratio = settings.seed_ratio.filter(|r| !r.is_nan()).map(|r| r.max(0.0));
        settings.download_dir = settings_dir(&settings.download_dir, &self.config.download_dir);
        // Clients send back the folder they were shown. The default stays "the default", so a
        // portable copy that moves takes its folder along.
        if settings.download_dir == self.config.download_dir {
            settings.download_dir = PathBuf::new();
        }
        saved::save_settings(&self.store, &settings);
        self.settings = settings;
        self.sync_limiters();
        self.arm_wake();
        self.upkeep_lan();
    }

    /// Recomputes the shared limit from the user's limit and "finish by"; with `settle`, "finish
    /// by" ends if nothing is left to download.
    fn repace_or_settle(&mut self, settle: bool) {
        let was = self.pace.take();
        if let Some(deadline) = self.saved.finish_by {
            // Tasks held by "pause until" still count: they'll need the time later.
            let held = &self.saved.held;
            let pending: Vec<_> = self
                .tasks
                .iter()
                .filter(|t| t.wants_bytes() || (t.listed() && held.contains(&t.record.id)))
                .collect();
            if pending.is_empty() {
                // A user can set the deadline before resuming a paused queue. An idle tick
                // between those commands must preserve it until the queue runs or time is up.
                let paused = self.tasks.iter().any(|t| t.listed() && t.record.status == TaskStatus::Paused);
                if settle && (!paused || deadline <= unix_now()) {
                    self.saved.finish_by = None;
                    self.save_state();
                }
            } else {
                let remaining = pending.iter().map(|t| t.remaining()).sum::<Option<u64>>();
                let needed = pace::pace(remaining, unix_now_f64(), deadline, self.link_capacity);
                // Raised when the downloads fall behind, never lowered when they're ahead: that
                // would use up the headroom and land on the deadline itself.
                self.pace = needed.map(|needed| was.map_or(needed, |was| was.max(needed)));
            }
        }
        self.share_limit();
    }

    /// Splits the shared limit between HTTP downloads and the torrent session (which has its own
    /// limiter) by how many of each are running.
    fn share_limit(&mut self) {
        let rate = self.effective_limit();
        let running = |kind: Kind| self.tasks.iter().filter(|t| t.running() && t.kind == kind).count() as u64;
        let (http, torrents) = (running(Kind::Http), running(Kind::Torrent));
        let (http_rate, torrent_rate) = match rate {
            Some(r) if http > 0 && torrents > 0 => {
                let share = Rate(r.0 * torrents / (http + torrents));
                (Some(Rate(r.0 - share.0)), Some(share))
            }
            r => (r, r),
        };
        if let Some(t) = &self.torrents {
            t.set_limits(torrent_rate, None);
        }
        // Small changes aren't worth disturbing the limiter for.
        let close =
            matches!((self.limiter.rate(), http_rate), (Some(a), Some(b)) if a.0.abs_diff(b.0) * 20 < a.0);
        if !close {
            self.limiter.set_rate(http_rate);
        }
    }

    fn repace(&mut self) {
        self.repace_or_settle(false);
    }

    /// Keep-awake and sleep-when-done follow what's running.
    fn upkeep_power(&mut self) {
        let wanted = self.wants_awake();
        self.power.keep_awake(wanted);
        let drained = self.drained();
        self.power.sleep_when(drained);
    }

    fn wants_awake(&self) -> bool {
        !self.closing && self.settings.keep_awake && self.has_jobs()
    }

    /// "Sleep when done" is on and nothing is running, waiting or due to resume.
    fn drained(&self) -> bool {
        self.sleep_when_done
            && !self.closing
            && self.saved.paused_until.is_none()
            && !self.tasks.iter().any(|t| t.job.is_some() || t.startable())
    }

    fn sleep_due(&mut self) {
        if self.drained() {
            self.sleep_when_done = false;
            self.power.sleep_now();
        } else {
            self.power.sleep_when(false);
        }
    }

    fn start(&mut self, i: usize) {
        if self.tasks[i].kind == Kind::Torrent {
            let job = match self.torrent_spec(i) {
                Some(spec) => torrent::download(spec, self.events.clone()),
                None => Job::spawn(self.tasks[i].record.id, self.events.clone(), |_| async {
                    Ended::Failed(Msg::new(NO_TORRENTS))
                }),
            };
            let task = &mut self.tasks[i];
            task.progress =
                Progress { size: task.progress.size, done: task.progress.done, ..Progress::default() };
            task.job = Some(job);
            return;
        }
        if self.tasks[i].kind == Kind::Video {
            // With none found, the job looks the same way and fails with `NoYtdlp`.
            let ytdlp = self.ytdlp_for_use().or_else(|| self.config.ytdlp.clone());
            let growing = self.streaming.growing(self.tasks[i].record.id);
            self.streaming.not_recording(self.tasks[i].record.id);
            let task = &mut self.tasks[i];
            let record = &task.record;
            let Some(media) = record.media.clone() else { return };
            let spec = media::Spec {
                id: record.id,
                url: record.url.clone(),
                headers: record.headers.clone(),
                media,
                dir: record.dir.clone(),
                name: record.name.clone(),
                previous: record.path.clone(),
                journal: self.store.clone(),
                http: self.config.http.clone(),
                ffmpeg: self.config.ffmpeg.clone(),
                ytdlp,
                growing,
            };
            task.progress = Progress::default();
            task.job = Some(media::download(spec, self.events.clone()));
            return;
        }
        self.link_capacity = self.store.link_capacity(NETWORK).ok().flatten();
        let (max_connections, seed_connections) = self.connections_for(i);
        let limits = self.limits_for(i);
        let options = haul_engine::Options {
            link_capacity: self.link_capacity,
            max_connections,
            seed_connections,
            limiter: limits.own.clone(),
            playhead: Some(self.streaming.playhead(self.tasks[i].record.id)),
            ..self.config.options.clone()
        };
        let (http, vault) = (self.http_config(), self.vault());
        let headers = self.headers_for(i);
        let sftp = self.sftp_for(&self.tasks[i].record);
        let credentials = secrets::own_login(&*vault, &self.tasks[i].record);
        let task = &mut self.tasks[i];
        task.limits = Some(limits);
        task.max_connections = max_connections;
        task.started = Some(Instant::now());
        task.history.clear();
        task.diagnosis = None;
        let record = &task.record;
        let target =
            record.path.clone().map_or_else(|| Target::Directory(record.dir.clone()), Target::Preferred);
        let spec = Spec {
            id: record.id,
            url: record.url.clone(),
            headers,
            target,
            http,
            options,
            store: Arc::clone(&self.store),
            mirrors: record.mirrors.clone(),
            checksum: record.checksum.clone(),
            credentials,
            vault,
            sftp,
            metalink_file: record.metalink_file,
            lan: self.lan.node(),
            name: if record.path.is_none() { record.name.clone() } else { None },
        };
        task.progress =
            Progress { size: task.progress.size, done: task.progress.done, ..Progress::default() };
        task.job = Some(Job::start(spec, self.events.clone()));
    }

    /// Records progress; a newly known file name or size needs an immediate update.
    fn progressed(&mut self, id: TaskId, progress: Progress) -> bool {
        let Some(task) = self.find(id) else { return false };
        let named = progress.path.is_some() && progress.path != task.record.path;
        let learned_size = task.remaining().is_none() && progress.size.is_some();
        if named {
            task.record.path.clone_from(&progress.path);
            task.record.name = file_name(progress.path.as_deref());
            task.record.size = progress.size;
        }
        task.protocol = progress.protocol.or(task.protocol);
        task.progress = progress;
        if named {
            let record = task.record.clone();
            self.save(&record);
            if let Some(i) = self.tasks.iter().position(|t| t.record.id == id && t.listed()) {
                self.named(i);
            }
        }
        named || learned_size
    }

    fn ended(&mut self, id: TaskId, ended: Ended) {
        let Some(i) = self.tasks.iter().position(|t| t.record.id == id && t.job.is_some()) else { return };
        // A duplicate that finished anyway: its own copy, under the unique name the engine gave
        // it, never the twin's file.
        let own_copy = match &ended {
            Ended::Done(outcome) if self.tasks[i].duplicate_stop => outcome.path.clone().filter(|p| {
                !self.tasks.iter().any(|t| t.record.id != id && t.record.path.as_deref() == Some(p))
            }),
            _ => None,
        };
        let task = &mut self.tasks[i];
        task.job = None;
        task.limits = None;
        task.diagnosis = None;
        if let Some(delete_file) = task.removed {
            let task = self.tasks.remove(i);
            self.discard(task, delete_file, Some(ended));
            return;
        }
        let learned = match &ended {
            Ended::Done(outcome) => Some((**outcome).clone()),
            _ => None,
        };
        let stopped = matches!(ended, Ended::Stopped);
        // Set when a finished twin was found once the file was named; the stop may come too late.
        let duplicate = std::mem::take(&mut task.duplicate_stop);
        match ended {
            // Finished before the stop landed (a small file, a busy host): skipped all the same,
            // so the outcome doesn't depend on timing.
            Ended::Done(_) if duplicate => skipped(&self.store, task, own_copy),
            Ended::Done(outcome) => {
                let size = outcome.resumed + outcome.bytes;
                task.record.status = TaskStatus::Done;
                task.record.size = Some(size);
                task.record.finished_at = Some(unix_now());
                let path = match outcome.path {
                    Some(path) if self.settings.categorise && !task.meta.keep_batch_folder => {
                        Some(categorised(path))
                    }
                    path => path,
                };
                if path.is_some() {
                    task.record.name = file_name(path.as_deref());
                    task.record.path = path;
                }
                task.record.verified = outcome.verified.is_some().then_some(true);
                task.retry = None;
                task.progress = Progress { size: Some(size), done: size, ..Progress::default() };
            }
            Ended::Torrent(status) => {
                task.record.status = TaskStatus::Done;
                task.record.size = Some(status.size);
                task.record.finished_at = Some(unix_now());
                if status.path.is_some() {
                    task.record.path.clone_from(&status.path);
                }
                task.record.name = status.name.clone().or_else(|| file_name(status.path.as_deref()));
                task.progress =
                    Progress { size: Some(status.size), done: status.size, ..Progress::default() };
                task.torrent = Some(status);
            }
            Ended::Saved { path, bytes } => {
                task.record.status = TaskStatus::Done;
                task.record.size = Some(bytes);
                task.record.finished_at = Some(unix_now());
                let path = if self.settings.categorise && !task.meta.keep_batch_folder {
                    categorised(path)
                } else {
                    path
                };
                task.record.name = file_name(Some(&path));
                task.record.path = Some(path);
                task.progress = Progress { size: Some(bytes), done: bytes, ..Progress::default() };
            }
            Ended::Stopped if duplicate => {
                remove_task_partial(&self.store, &task.record);
                skipped(&self.store, task, None);
            }
            Ended::Stopped => {}
            Ended::Failed(msg) => {
                tracing::debug!(%id, error = %msg, "download failed");
                task.record.verified = (msg.id == CHECKSUM_MISMATCH).then_some(false);
                task.retry = None;
                task.record.status = TaskStatus::Failed(msg);
            }
            Ended::Retry { reason, after } => network::retry_later(task, &self.config.retry, reason, after),
        }
        if let Some((url, headers)) = task.relink.take() {
            relink(&self.store, task, url, headers);
        }
        let record = task.record.clone();
        let failed_for_good =
            matches!(&record.status, TaskStatus::Failed(m) if m.id != DUPLICATE) && task.retry.is_none();
        self.save(&record);
        self.after_end(i, learned.as_ref(), failed_for_good && !stopped);
        self.sync_catalog();
        self.repace_or_settle(true);
    }

    fn after_end(&mut self, i: usize, outcome: Option<&haul_engine::Outcome>, failed: bool) {
        let task = &mut self.tasks[i];
        let done = task.record.status == TaskStatus::Done;
        if task.archived {
            task.meta.deferred = if done {
                Some(meta::Deferred::Finish)
            } else if failed {
                Some(meta::Deferred::Failed)
            } else {
                None
            };
            self.save_meta();
        } else if done {
            let torrent = task.kind == Kind::Torrent;
            self.finished(i, outcome);
            if torrent {
                self.seed(i);
            }
        } else if failed {
            self.failed_for_good(i);
        }
    }

    /// Uploads a finished torrent until the seed ratio is reached.
    fn seed(&mut self, i: usize) {
        let Some(spec) = self.torrent_spec(i) else { return };
        self.seeding_resumes(i);
        let seeder = Seeder::start(
            spec,
            self.settings.seed_ratio,
            self.config.seed_retry.clone(),
            self.events.clone(),
        );
        self.tasks[i].seeder = Some(seeder);
    }

    /// Finished torrents that were still seeding at the last quit carry on.
    fn resume_seeding(&mut self) {
        for i in 0..self.tasks.len() {
            self.resume_seed_if_due(i);
        }
    }

    fn resume_seed_if_due(&mut self, i: usize) {
        let t = &self.tasks[i];
        if t.listed()
            && t.seeder.is_none()
            && t.kind == Kind::Torrent
            && t.record.status == TaskStatus::Done
            && self.torrents.as_ref().is_some_and(|pool| pool.knows(&t.record.url))
        {
            self.seed(i);
        }
    }

    fn torrent_spec(&self, i: usize) -> Option<torrent::Spec> {
        let task = &self.tasks[i];
        Some(torrent::Spec {
            id: task.record.id,
            link: task.record.url.clone(),
            dir: task.record.dir.clone(),
            torrents: self.torrents.clone()?,
        })
    }

    /// Records a torrent's report; true when it learned its name.
    fn torrent_progressed(&mut self, id: TaskId, status: Box<haul_torrent::Status>) -> bool {
        let Some(task) = self.find(id) else { return false };
        if task.job.is_some() {
            task.progress.size = (status.size > 0).then_some(status.size).or(task.progress.size);
            task.progress.done = status.done;
            task.progress.rate = status.down;
            task.progress.connections = usize::try_from(status.peers).unwrap_or(usize::MAX);
            task.protocol = Some("BitTorrent");
        }
        let named = status.name.is_some() && task.record.name.is_none();
        if named {
            task.record.name.clone_from(&status.name);
            task.record.size = (status.size > 0).then_some(status.size);
        }
        let checked = task.seeder.is_some() && status.phase == haul_torrent::Phase::Seeding;
        task.torrent = Some(status);
        if named {
            let record = task.record.clone();
            self.save(&record);
        }
        if checked && let Some(i) = self.index(id) {
            self.seeding_checked(i);
        }
        named
    }

    /// Seeding is over; for good, the files are sorted into their category folder.
    fn seed_ended(&mut self, id: TaskId, for_good: bool) {
        let categorise = self.settings.categorise;
        let Some(task) = self.tasks.iter_mut().find(|t| t.record.id == id) else { return };
        task.seeder = None;
        task.seed_retry = None;
        if !for_good || !task.listed() {
            if task.restart_seeder && task.listed() && !self.closing {
                task.restart_seeder = false;
                if let Some(i) = self.index(id) {
                    self.resume_seed_if_due(i);
                }
            }
            return;
        }
        if categorise {
            self.sort_seeded(id);
        }
        if let Some(i) = self.tasks.iter().position(|t| t.record.id == id && t.listed()) {
            self.seeding_over(i);
            self.save_meta();
        }
    }

    /// A torrent that's done seeding goes into its category folder.
    fn sort_seeded(&mut self, id: TaskId) {
        let Some(i) = self.index(id) else { return };
        let task = &self.tasks[i];
        let Some(path) = task.record.path.clone() else { return };
        let like = task.torrent.as_deref().and_then(torrent::category_name);
        // Asked before the move, which may give the files a new time.
        let unchanged = self.kept_unchanged(i);
        let sorted = categorise::sort_as(&path, like.as_deref()).unwrap_or_else(|e| {
            tracing::warn!(error = %e, file = %path.display(), "could not sort into a category folder");
            path.clone()
        });
        let task = &mut self.tasks[i];
        task.record.path = Some(sorted.clone());
        let record = task.record.clone();
        self.save(&record);
        self.torrent_moved(i, &path, &sorted, &unchanged);
        self.save_meta();
    }

    /// Forgets a removed task's progress; with `delete_file`, deletes what it downloaded.
    fn discard(&self, mut task: Task, delete_file: bool, ended: Option<Ended>) {
        // The file can finish under a different name before a running task receives its stop.
        let finished = match ended {
            Some(Ended::Done(outcome)) => outcome.path,
            Some(Ended::Saved { path, .. }) => Some(path),
            _ => None,
        };
        if let Some(path) = finished {
            task.record.path = Some(path);
            task.record.status = TaskStatus::Done;
        }
        match (&task.kind, &self.torrents) {
            (Kind::Torrent, Some(torrents)) => {
                let record = &task.record;
                torrent::discard(torrents.clone(), record.url.clone(), record.path.clone(), delete_file);
            }
            _ if delete_file => self.delete_files(&task.record),
            _ => {}
        }
        if let Err(e) = self.store.remove(&fetch::checkpoint_key(task.record.id)) {
            tracing::warn!(error = %e, id = %task.record.id, "could not clear checkpoint");
        }
    }

    /// A running transfer owns its partial. Its intended final name can already belong to someone else.
    fn delete_files(&self, record: &TaskRecord) {
        if let Some(path) = &record.path {
            if record.media.is_some() {
                haul_media::remove_partial(path);
            }
            if record.status == TaskStatus::Done || record.finished_at.is_some() {
                remove_file(path);
            } else {
                remove_task_partial(&self.store, record);
            }
        }
    }

    /// A folder a request or a rule names, which may have been typed: `~/Videos` is in the home
    /// folder and `Video` is inside the download folder, never in the folder Haul started in.
    fn rooted(&self, dir: &Path) -> PathBuf {
        crate::dirs::rooted(dir, &self.download_dir(), std::env::home_dir().as_deref())
    }

    fn max_active(&self) -> usize {
        usize::try_from(self.settings.max_active).unwrap_or(usize::MAX).max(1)
    }

    /// New tasks go here unless the request names a directory.
    fn download_dir(&self) -> PathBuf {
        if self.settings.download_dir.as_os_str().is_empty() {
            self.config.download_dir.clone()
        } else {
            self.settings.download_dir.clone()
        }
    }

    /// The settings as clients see them: the download folder is always the one in use, so a
    /// fresh install shows where files go before anyone has chosen a folder.
    fn shown_settings(&self) -> HostSettings {
        HostSettings { download_dir: self.download_dir(), ..self.settings.clone() }
    }

    fn save(&self, record: &TaskRecord) {
        if let Err(e) = self.store.save_task(record) {
            tracing::warn!(error = %e, id = %record.id, "could not save task");
        }
    }

    fn save_state(&self) {
        saved::save(&self.store, &self.saved);
    }

    fn save_meta(&self) {
        meta::save(
            &self.store,
            self.tasks.iter().filter(|t| t.removed.is_none()).map(|t| (t.record.id, &t.meta)),
        );
    }

    fn find(&mut self, id: TaskId) -> Option<&mut Task> {
        self.tasks.iter_mut().find(|t| t.record.id == id && t.listed())
    }

    fn ids(&self) -> Vec<TaskId> {
        self.tasks.iter().filter(|t| t.listed()).map(|t| t.record.id).collect()
    }
}

/// What makes two links the same download: a magnet's info hash, else the URL.
fn identity(link: &str) -> String {
    haul_torrent::magnet_info_hash(link)
        .map_or_else(|| haul_rules::dedupe_key(link), |hash| format!("btih:{hash}"))
}

/// A history entry whose output disappeared cannot supply a second copy.
fn missing_output(record: &TaskRecord) -> bool {
    record.status == TaskStatus::Done
        && record.path.as_deref().is_none_or(|path| {
            matches!(
                haul_platform::paths::saved_output_exists(path, haul_torrent::is_torrent_link(&record.url)),
                Ok(false)
            )
        })
}

/// Sorts a finished file into its category folder, leaving it where it is if that fails.
/// The download folder from Settings, where it can be typed: empty stays empty (the default
/// applies), `~/x` is in the home folder, and any other relative folder is taken from the home
/// folder too, or from the default folder when there is no home.
fn settings_dir(dir: &Path, default: &Path) -> PathBuf {
    if dir.as_os_str().is_empty() {
        return PathBuf::new();
    }
    let home = std::env::home_dir();
    crate::dirs::rooted(dir, home.as_deref().unwrap_or(default), home.as_deref())
}

fn categorised(path: PathBuf) -> PathBuf {
    categorise::sort(&path).unwrap_or_else(|e| {
        tracing::warn!(error = %e, file = %path.display(), "could not sort into a category folder");
        path
    })
}

/// Bytes an unfinished task already has on disk, from its checkpoint.
fn saved_bytes(store: &Store, record: &TaskRecord, boot_id: Option<&str>) -> u64 {
    if record.status == TaskStatus::Done {
        return record.size.unwrap_or(0);
    }
    let (Some(path), Ok(Some(cp))) = (&record.path, store.load(&fetch::checkpoint_key(record.id))) else {
        return 0;
    };
    let length = cp.file.as_ref().and_then(|file| file.length_at(path).ok().flatten());
    if length == Some(cp.size) { cp.trusted(boot_id).covered() } else { 0 }
}

fn remove_file(path: &Path) {
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(error = %e, file = %path.display(), "could not delete");
    }
}

fn remove_task_partial(store: &Store, record: &TaskRecord) {
    let Some(path) = &record.path else { return };
    match store.load(&fetch::checkpoint_key(record.id)) {
        Ok(cp) => {
            let file = cp.and_then(|cp| cp.file);
            if file.is_none_or(|file| file.length_at(path).ok().flatten().is_some()) {
                remove_file(&part_path(path));
            }
        }
        Err(e) => tracing::warn!(error = %e, "could not check partial before deletion"),
    }
}

/// A task stopped as a duplicate of a finished download, or one that finished before the stop
/// landed: what it wrote (`file`) goes, so it can be allowed and fetched afresh.
fn skipped(store: &Store, task: &mut Task, file: Option<std::path::PathBuf>) {
    if let Some(path) = file {
        remove_file(&path);
    }
    tracing::debug!(id = %task.record.id, "skipped as a duplicate");
    task.record.status = TaskStatus::Failed(Msg::new(DUPLICATE));
    task.progress = Progress { size: task.record.size, ..Progress::default() };
    if let Err(e) = store.remove(&fetch::checkpoint_key(task.record.id)) {
        tracing::warn!(error = %e, "could not clear checkpoint");
    }
}

/// The task keeps its checkpoint when its link changes. The engine validates the new source on resume.
fn relink(store: &Store, task: &mut Task, url: String, headers: Vec<(String, String)>) {
    task.record.url = url;
    task.record.headers = headers;
    if matches!(task.record.status, TaskStatus::Failed(_)) {
        task.record.status = TaskStatus::Queued;
    }
    if let Err(e) = store.save_task(&task.record) {
        tracing::warn!(error = %e, id = %task.record.id, "could not save task");
    }
}

/// A file name from a client, made safe: no directories, no characters Windows rejects.
pub(super) fn safe_name(name: &str) -> Option<String> {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let clean: String = base
        .chars()
        .map(|c| if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') { '_' } else { c })
        .collect();
    let clean = clean.trim().trim_end_matches('.').trim();
    let mut out = String::new();
    for c in clean.chars() {
        if out.len() + c.len_utf8() > 200 {
            break;
        }
        out.push(c);
    }
    let stem = out.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.ends_with(|c: char| c.is_ascii_digit()));
    match out.as_str() {
        "" | "." | ".." => None,
        _ if reserved => Some(format!("_{out}")),
        _ => Some(out),
    }
}

fn file_name(path: Option<&Path>) -> Option<String> {
    path?.file_name().map(|n| n.to_string_lossy().into_owned())
}
