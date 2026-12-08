//! Unpacking finished archives with baler: offered or started once the file is checked, split
//! sets once every volume is there, one unpack at a time; passwords asked for when baler says
//! so (and never logged), archives sent to the Trash afterwards when asked. A torrent's archives
//! wait for the Trash until it stops seeding, and go only if they're still as they were.

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use haul_ipc::{BalerStatus, Kind, Msg, UnpackMode, UnpackState, UnpackView};
use haul_store::TaskStatus;
use haul_types::{Credentials, TaskId};
use haul_unpack::{
    Install, Outcome, Ran, Readiness, Secret,
    baler::{self, CommandError},
};
use serde::{Deserialize, Serialize};
use tokio::task::AbortHandle;

use super::Host;
use crate::runner::Event;

/// Copies installed or removed outside Haul are noticed this often.
const RESCAN_EVERY: Duration = Duration::from_secs(10);
/// Recheck command capabilities in case an installed binary was replaced in place.
const PROBE_INTERVAL: Duration = Duration::from_mins(10);

/// One baler run, reported back to the host.
#[derive(Debug)]
pub(crate) struct UnpackRun {
    pub(crate) ran: std::io::Result<Ran>,
    pub(crate) archive: PathBuf,
    /// The password tried, to remember for the site if asked and it worked.
    pub(crate) password: Option<Tried>,
}

#[derive(Debug)]
pub(crate) struct Tried {
    secret: Secret,
    remember: bool,
    /// Came from the vault rather than the user.
    remembered: bool,
}

#[derive(Debug, Default)]
pub(crate) struct Unpacker {
    status: BalerStatus,
    install: Option<Install>,
    suite: Option<PathBuf>,
    scanned: Option<Instant>,
    running: Option<(TaskId, AbortHandle)>,
    /// Waiting to unpack, with the password to try.
    queue: VecDeque<(TaskId, Option<(Secret, bool)>)>,
    /// A torrent's archives unpacked so far in this go, and whether any only partly.
    finished: std::collections::HashMap<TaskId, (Vec<PathBuf>, bool)>,
    installing: Option<AbortHandle>,
    /// Files kept for the Trash that were as they were when their torrent went back to
    /// seeding. The torrent's own check of its files touches them (a new time), so once it's
    /// done they're taken as they are then.
    resumed: std::collections::HashMap<TaskId, Vec<PathBuf>>,
    probe: Option<BalerProbe>,
}

#[derive(Debug)]
struct BalerProbe {
    candidate: Arc<Install>,
    started: Instant,
    available: Option<Install>,
}

impl Unpacker {
    pub(crate) fn status(&self) -> &BalerStatus {
        &self.status
    }
}

/// A file kept for the Trash until its torrent stops seeding, as it was when unpacked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Kept {
    pub(crate) path: PathBuf,
    size: u64,
    /// Modification time, as seconds and nanoseconds since the Unix epoch.
    modified: Option<(u64, u32)>,
    /// [`sample`] of its content when kept; `None` for files kept by older versions.
    #[serde(default)]
    sample: Option<String>,
}

impl Kept {
    fn of(path: PathBuf) -> Option<Self> {
        let (size, modified) = fingerprint(&path)?;
        let sample = sample(&path, size);
        Some(Self { path, size, modified, sample })
    }

    /// Still there, a file, and the same size and time.
    fn unchanged(&self) -> bool {
        fingerprint(&self.path) == Some((self.size, self.modified))
    }

    /// Haul (or its torrent's check) touched the file, which gives it a new time: it's taken as
    /// it is now if its size and sampled content are still what was kept. True if it was.
    fn retaken(&mut self) -> bool {
        let Some(now) = Self::of(self.path.clone()) else { return false };
        let same = now.size == self.size && (self.sample.is_none() || now.sample == self.sample);
        if same {
            *self = now;
        }
        same
    }

    /// Haul moved the file from under `from` to under `to`. A move to another file system can
    /// give it a new time, so one that was unchanged before is taken as it is now, if its
    /// content still matches; one already changed keeps what it was, and stays out of the Trash.
    fn moved(&mut self, from: &Path, to: &Path, was_unchanged: bool) {
        let Ok(rest) = self.path.strip_prefix(from) else { return };
        self.path = if rest.as_os_str().is_empty() { to.to_path_buf() } else { to.join(rest) };
        if was_unchanged {
            self.retaken();
        }
    }
}

fn fingerprint(path: &Path) -> Option<(u64, Option<(u64, u32)>)> {
    let meta = std::fs::symlink_metadata(path).ok().filter(std::fs::Metadata::is_file)?;
    let modified = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    Some((meta.len(), modified.map(|d| (d.as_secs(), d.subsec_nanos()))))
}

/// Bytes read from each place [`sample`] looks.
const SAMPLE_BLOCK: u64 = 64 << 10;
/// Places [`sample`] looks: the start, the end and evenly between.
const SAMPLE_BLOCKS: u64 = 8;

/// SHA-256 of a file's length and of 64 KiB at its start, its end and six places evenly
/// between (all of it when that's 512 KiB or less), as hex. Cheap enough to take for every
/// volume of a set; a change of length or in any of those places shows.
fn sample(path: &Path, size: u64) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};

    use sha2::Digest;

    let mut file = std::fs::File::open(path).ok()?;
    let mut hash = sha2::Sha256::new();
    hash.update(size.to_le_bytes());
    let mut buf = vec![0; usize::try_from(SAMPLE_BLOCK).ok()?];
    let starts: Vec<u64> = if size <= SAMPLE_BLOCK * SAMPLE_BLOCKS {
        (0..size.div_ceil(SAMPLE_BLOCK)).map(|i| i * SAMPLE_BLOCK).collect()
    } else {
        let last = size - SAMPLE_BLOCK;
        (0..SAMPLE_BLOCKS - 1).map(|i| last / (SAMPLE_BLOCKS - 1) * i).chain([last]).collect()
    };
    for start in starts {
        file.seek(SeekFrom::Start(start)).ok()?;
        let want = usize::try_from(SAMPLE_BLOCK.min(size - start)).ok()?;
        let block = buf.get_mut(..want)?;
        file.read_exact(block).ok()?;
        hash.update(start.to_le_bytes());
        hash.update(&*block);
    }
    Some(hash.finalize().iter().fold(String::with_capacity(64), |mut hex, b| {
        use std::fmt::Write;
        let _ = write!(hex, "{b:02x}");
        hex
    }))
}

/// Vault name for the password remembered for archives from `host`.
fn vault_name(host: &str) -> String {
    format!("{}{host}", haul_store::ARCHIVE_PREFIX)
}

impl Host {
    /// Rescans for Baler and its installer. Returns whether the status changed.
    pub(super) fn rescan_baler(&mut self) -> bool {
        let u = &mut self.unpacker;
        u.scanned = Some(Instant::now());
        let found = baler::find(&self.config.baler_places, self.config.baler.as_deref());
        u.suite = self.config.baler_places.suite();
        let before = u.status.clone();
        if let Some(candidate) = found.as_ref().filter(|i| i.needs_check()) {
            let cached = u.probe.as_ref().filter(|p| *p.candidate == *candidate);
            if cached.is_none_or(|p| p.started.elapsed() >= PROBE_INTERVAL) {
                // A local CLI is usable immediately. A host CLI must answer through the sandbox.
                let local = (candidate.source != haul_unpack::Source::Host).then(|| candidate.clone());
                let available = cached.map_or_else(|| local.clone(), |p| p.available.clone());
                let candidate = Arc::new(candidate.clone());
                u.probe = Some(BalerProbe {
                    candidate: Arc::clone(&candidate),
                    started: Instant::now(),
                    available,
                });
                let (runner, events) = (Arc::clone(&self.config.runner), self.events.clone());
                tokio::spawn(async move {
                    let result =
                        tokio::time::timeout(Duration::from_secs(10), candidate.checked(runner.as_ref()))
                            .await
                            .unwrap_or(local);
                    let _ = events.send(Event::BalerChecked(candidate, result));
                });
            }
            u.install = u.probe.as_ref().and_then(|p| p.available.clone());
        } else {
            u.install = found;
            u.probe = None;
        }
        u.status.cli = u.install.as_ref().is_some_and(|i| i.cli.is_some());
        u.status.gui = u.install.as_ref().is_some_and(|i| i.gui.is_some());
        u.status.flatpak = u.install.as_ref().is_some_and(|i| i.source == haul_unpack::Source::Flatpak);
        u.status.suite = u.suite.is_some();
        u.status.installing = u.installing.is_some();
        u.status != before
    }

    /// Discards late checks for a replaced installation. Waiting archives can start when the host CLI answers.
    pub(super) fn baler_checked(&mut self, candidate: &Arc<Install>, available: Option<Install>) {
        let Some(probe) = self.unpacker.probe.as_mut().filter(|p| Arc::ptr_eq(candidate, &p.candidate))
        else {
            return;
        };
        probe.available = available;
        if self.rescan_baler() && self.unpacker.status.cli {
            self.start_waiting_unpacks();
        }
    }

    /// Periodic look for baler; true if clients should hear.
    pub(super) fn upkeep_baler(&mut self) -> bool {
        if self.unpacker.scanned.is_some_and(|t| t.elapsed() < RESCAN_EVERY) {
            return false;
        }
        let changed = self.rescan_baler();
        if changed && self.unpacker.status.cli {
            // baler arrived: archives set to unpack on their own go now.
            self.start_waiting_unpacks();
        }
        changed
    }

    /// A finished, checked file: offers or starts unpacking it if it's an archive (or completes
    /// a split set), and looks again at the other volumes of its set.
    pub(super) fn consider_unpack(&mut self, i: usize) {
        let task = &self.tasks[i];
        if task.record.status != TaskStatus::Done {
            return;
        }
        if task.kind == Kind::Torrent {
            return self.consider_torrent_unpack(i);
        }
        let Some(path) = task.record.path.clone() else { return };
        let (Some(dir), Some(name)) =
            (path.parent(), path.file_name().map(|n| n.to_string_lossy().into_owned()))
        else {
            return;
        };
        let rule = task.meta.unpack_rule;
        let mode = self.settings.unpack.mode;
        if mode == UnpackMode::Off && rule != Some(true) {
            return;
        }
        let neighbours = self.neighbours(dir);
        let state = match haul_unpack::readiness(&name, &neighbours) {
            Readiness::NotArchive => return,
            Readiness::Waiting(n) => {
                self.tasks[i].meta.unpack = Some(UnpackView::new(
                    UnpackState::WaitingForParts(u32::try_from(n).unwrap_or(u32::MAX)),
                    path,
                ));
                return;
            }
            Readiness::Ready(opener) => {
                let archive = dir.join(&opener);
                // The rest of the set stops waiting: this item speaks for all of it.
                let members = haul_unpack::set_members(&name, neighbours.iter().map(|(n, _)| n.as_str()));
                let this = self.tasks[i].record.id;
                for t in &mut self.tasks {
                    let in_set = t.record.path.as_deref().is_some_and(|p| {
                        p.parent() == Some(dir)
                            && members.iter().any(|m| p.file_name().is_some_and(|f| f == m.as_str()))
                    });
                    if in_set && t.record.id != this {
                        t.meta.unpack = None;
                    }
                }
                let auto = rule.unwrap_or(mode == UnpackMode::Auto);
                Some((archive, auto))
            }
        };
        let Some((archive, auto)) = state else { return };
        let id = self.tasks[i].record.id;
        self.tasks[i].meta.unpack = Some(UnpackView::new(UnpackState::Offered, archive));
        if auto && self.unpacker.status.cli {
            self.queue_unpack(id, None);
        }
    }

    /// A finished torrent: offers or starts unpacking the archives in it, one after another.
    fn consider_torrent_unpack(&mut self, i: usize) {
        let mode = self.settings.unpack.mode;
        let rule = self.tasks[i].meta.unpack_rule;
        if mode == UnpackMode::Off && rule != Some(true) {
            return;
        }
        let Some(view) = self.torrent_unpack_view(i) else { return };
        let id = self.tasks[i].record.id;
        self.tasks[i].meta.unpack = Some(view);
        if rule.unwrap_or(mode == UnpackMode::Auto) && self.unpacker.status.cli {
            self.queue_unpack(id, None);
        }
    }

    /// The archives in a finished torrent, offered.
    fn torrent_unpack_view(&self, i: usize) -> Option<UnpackView> {
        let root = self.tasks[i].record.path.as_deref()?;
        let mut archives = haul_unpack::archives_in(root).into_iter();
        let first = archives.next()?;
        Some(UnpackView { more: archives.collect(), ..UnpackView::new(UnpackState::Offered, first) })
    }

    /// The torrent task `i` is (or will go on) seeding: its files stay where they are.
    fn seeding(&self, i: usize) -> bool {
        let t = &self.tasks[i];
        t.kind == Kind::Torrent
            && (t.seeder.is_some() || self.torrents.as_ref().is_some_and(|s| s.knows(&t.record.url)))
    }

    /// The files kept for the Trash that are still as they were, asked before Haul moves them.
    pub(super) fn kept_unchanged(&self, i: usize) -> Vec<PathBuf> {
        self.tasks[i]
            .meta
            .trash_later
            .iter()
            .flatten()
            .filter(|k| k.unchanged())
            .map(|k| k.path.clone())
            .collect()
    }

    /// Torrent task `i` goes back to seeding: notes which files kept for the Trash are still as
    /// they were, for [`Host::seeding_checked`].
    pub(super) fn seeding_resumes(&mut self, i: usize) {
        let unchanged = self.kept_unchanged(i);
        let id = self.tasks[i].record.id;
        if unchanged.is_empty() {
            self.unpacker.resumed.remove(&id);
        } else {
            self.unpacker.resumed.insert(id, unchanged);
        }
    }

    /// Torrent task `i` has checked its files and seeds: the kept files that were unchanged
    /// when it resumed are taken as they are now, since the check gave them a new time, if their
    /// size and sampled content are still as they were kept. One edited between the resume and
    /// now keeps its old time, so it stays out of the Trash.
    pub(super) fn seeding_checked(&mut self, i: usize) {
        let Some(unchanged) = self.unpacker.resumed.remove(&self.tasks[i].record.id) else { return };
        for kept in
            self.tasks[i].meta.trash_later.iter_mut().flatten().filter(|k| unchanged.contains(&k.path))
        {
            if !kept.retaken() {
                tracing::info!(file = %kept.path.display(), "a kept archive changed while seeding resumed");
            }
        }
        self.save_meta();
    }

    /// A torrent's files moved (sorted into a category folder): so do the archives to unpack,
    /// and those kept for the Trash; `unchanged` are the kept ones that were as they were just
    /// before the move ([`Host::kept_unchanged`]).
    pub(super) fn torrent_moved(&mut self, i: usize, from: &Path, to: &Path, unchanged: &[PathBuf]) {
        let Some(view) = &mut self.tasks[i].meta.unpack else { return };
        for p in std::iter::once(&mut view.archive).chain(&mut view.more) {
            if let Ok(rest) = p.strip_prefix(from) {
                *p = if rest.as_os_str().is_empty() { to.to_path_buf() } else { to.join(rest) };
            }
        }
        if let UnpackState::Done { into: Some(into), .. } = &mut view.state
            && let Ok(rest) = into.strip_prefix(from)
        {
            *into = to.join(rest);
        }
        for kept in self.tasks[i].meta.trash_later.iter_mut().flatten() {
            let was_unchanged = unchanged.contains(&kept.path);
            kept.moved(from, to, was_unchanged);
        }
    }

    /// Every file in `dir` Haul knows of or finds there, with whether it's finished.
    fn neighbours(&self, dir: &Path) -> Vec<(String, bool)> {
        let mut out: Vec<(String, bool)> = Vec::new();
        for t in self.tasks.iter().filter(|t| t.listed()) {
            let (parent, name) = match &t.record.path {
                Some(p) => (p.parent(), p.file_name().map(|n| n.to_string_lossy().into_owned())),
                // Not named by the server yet: the link's file name stands in.
                None => {
                    (Some(t.record.dir.as_path()), t.record.name.clone().or_else(|| link_name(&t.record.url)))
                }
            };
            if let Some(name) = name.filter(|_| parent == Some(dir)) {
                out.push((name, t.record.status == TaskStatus::Done));
            }
        }
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".haulpart") || out.iter().any(|(n, _)| *n == name) || !entry.path().is_file() {
                continue;
            }
            out.push((name, true));
        }
        out
    }

    /// Archives set to unpack on their own that waited for baler.
    fn start_waiting_unpacks(&mut self) {
        let mode = self.settings.unpack.mode;
        let due: Vec<_> = self
            .tasks
            .iter()
            .filter(|t| {
                t.meta.unpack.as_ref().is_some_and(|u| u.state == UnpackState::Offered)
                    && t.meta.unpack_rule.unwrap_or(mode == UnpackMode::Auto)
            })
            .map(|t| t.record.id)
            .collect();
        for id in due {
            self.queue_unpack(id, None);
        }
    }

    /// `Command::Unpack`.
    pub(super) fn unpack(&mut self, id: TaskId, password: Option<String>, remember: bool) {
        let Some(task) = self.tasks.iter_mut().find(|t| t.record.id == id && t.listed()) else {
            return;
        };
        // A torrent unpacked before is looked at afresh: every archive in it again.
        if task.kind == Kind::Torrent
            && task.meta.unpack.as_ref().is_some_and(|u| matches!(u.state, UnpackState::Done { .. }))
        {
            task.meta.unpack = None;
        }
        if task.meta.unpack.is_none() {
            // Asked for by hand (with unpacking off, say): any finished archive will do.
            let Some(path) = task.record.path.clone().filter(|_| task.record.status == TaskStatus::Done)
            else {
                return;
            };
            if task.kind == Kind::Torrent {
                let Some(i) = self.tasks.iter().position(|t| t.record.id == id && t.listed()) else {
                    return;
                };
                let Some(view) = self.torrent_unpack_view(i) else { return };
                self.tasks[i].meta.unpack = Some(view);
            } else {
                if !haul_unpack::is_archive(&path.file_name().unwrap_or_default().to_string_lossy()) {
                    return;
                }
                task.meta.unpack = Some(UnpackView::new(UnpackState::Offered, path));
            }
        }
        self.queue_unpack(id, password.filter(|p| !p.is_empty()).map(|p| (Secret::new(p), remember)));
        self.save_meta();
    }

    fn queue_unpack(&mut self, id: TaskId, password: Option<(Secret, bool)>) {
        let Some(task) = self.tasks.iter_mut().find(|t| t.record.id == id) else { return };
        let Some(view) = &mut task.meta.unpack else { return };
        if matches!(view.state, UnpackState::Running | UnpackState::Queued | UnpackState::WaitingForParts(_))
        {
            return;
        }
        view.state = UnpackState::Queued;
        self.unpacker.queue.push_back((id, password));
        self.next_unpack();
    }

    /// Starts the next unpack when none is running.
    fn next_unpack(&mut self) {
        while self.unpacker.running.is_none() {
            let Some((id, password)) = self.unpacker.queue.pop_front() else { return };
            let Some(i) = self.tasks.iter().position(|t| t.record.id == id && t.listed()) else {
                continue;
            };
            let Some(view) = self.tasks[i].meta.unpack.clone() else { continue };
            let Some(install) = self.unpacker.install.clone() else {
                self.set_unpack(i, UnpackState::Failed(Msg::new("unpack-no-baler")));
                continue;
            };
            // A baler that can't be handed a password safely isn't tried with the site's
            // remembered one: most archives need none, and it would refuse them all.
            let safe = !matches!(install.source, haul_unpack::Source::Flatpak | haul_unpack::Source::Host);
            let tried = password
                .map(|(secret, remember)| Tried { secret, remember, remembered: false })
                .or_else(|| {
                    if !safe {
                        return None;
                    }
                    let host = crate::fetch::host(&self.tasks[i].record.url)?;
                    let saved = self.vault().login(&vault_name(&host)).ok().flatten()?;
                    Some(Tried { secret: Secret::new(saved.password), remember: false, remembered: true })
                });
            let job = haul_unpack::Unpack {
                archive: view.archive.clone(),
                nested: self.settings.unpack.nested,
                password: tried.as_ref().map(|t| t.secret.clone()),
            };
            let call = match install.unpack(&job) {
                Ok(call) => call,
                Err(CommandError::NoCli) => {
                    self.set_unpack(i, UnpackState::Failed(Msg::new("unpack-gui-only")));
                    continue;
                }
                Err(CommandError::PasswordViaFlatpak) => {
                    self.set_unpack(i, UnpackState::Failed(Msg::new("unpack-flatpak-password")));
                    continue;
                }
                Err(CommandError::PasswordViaHost) => {
                    self.set_unpack(i, UnpackState::Failed(Msg::new("unpack-host-password")));
                    continue;
                }
            };
            self.set_unpack(i, UnpackState::Running);
            tracing::info!(%id, archive = %view.archive.display(), "unpacking with baler");
            let (runner, events) = (Arc::clone(&self.config.runner), self.events.clone());
            let archive = view.archive;
            let job = tokio::spawn(async move {
                let ran = runner.run(call).await;
                let _ =
                    events.send(Event::Unpacked(id, Box::new(UnpackRun { ran, archive, password: tried })));
            });
            self.unpacker.running = Some((id, job.abort_handle()));
        }
    }

    fn set_unpack(&mut self, i: usize, state: UnpackState) {
        if let Some(view) = &mut self.tasks[i].meta.unpack {
            view.state = state;
        }
    }

    /// baler ended.
    pub(super) fn unpacked(&mut self, id: TaskId, run: UnpackRun) {
        if self.unpacker.running.as_ref().is_some_and(|(r, _)| *r == id) {
            self.unpacker.running = None;
        }
        let Some(i) = self.tasks.iter().position(|t| t.record.id == id && t.listed()) else {
            self.next_unpack();
            return;
        };
        let outcome = match run.ran {
            Ok(ran) => baler::outcome(ran.success, &ran.stderr, &run.archive),
            Err(e) => {
                let why = Msg::new("unpack-start-failed").with("error", e);
                tracing::warn!(%id, error = %why, "unpacking failed");
                return self.unpack_ended(i, UnpackState::Failed(why));
            }
        };
        let (into, partly) = match outcome {
            Outcome::Done(into) => (into, false),
            Outcome::Partly(into) => (into, true),
            Outcome::PasswordNeeded => return self.unpack_ended(i, UnpackState::PasswordNeeded),
            // A remembered password that no longer fits is just a question again.
            Outcome::WrongPassword if run.password.as_ref().is_some_and(|t| t.remembered) => {
                return self.unpack_ended(i, UnpackState::PasswordNeeded);
            }
            Outcome::WrongPassword => return self.unpack_ended(i, UnpackState::WrongPassword),
            Outcome::Failed(why) => {
                tracing::warn!(%id, error = %why, "unpacking failed");
                return self.unpack_ended(i, UnpackState::Failed(problem_msg(why)));
            }
        };
        if let Some(tried) = run.password.as_ref().filter(|t| t.remember && !t.remembered) {
            self.remember_password(i, &tried.secret);
        }
        let u = &mut self.unpacker;
        let finished = u.finished.entry(id).or_default();
        finished.0.push(run.archive.clone());
        finished.1 |= partly;
        // A torrent's next archive, with the same password.
        if let Some(view) = &mut self.tasks[i].meta.unpack
            && !view.more.is_empty()
        {
            view.archive = view.more.remove(0);
            view.unpacked += 1;
            view.state = UnpackState::Offered;
            tracing::info!(%id, "unpacked one of the torrent's archives");
            self.save_meta();
            let password = run.password.map(|t| (t.secret, false));
            return self.queue_unpack(id, password);
        }
        let (archives, partly) = self.unpacker.finished.remove(&id).unwrap_or_default();
        let several = archives.len() > 1;
        let seeding = self.seeding(i);
        let trash = self.settings.unpack.trash_archive && !partly;
        // Files a torrent still seeds stay where they are, and go once it stops (if unchanged).
        let mut trash_later = false;
        if trash && seeding {
            let kept: Vec<Vec<Kept>> = set_files(&archives)
                .into_iter()
                .map(|set| set.into_iter().filter_map(Kept::of).collect::<Vec<_>>())
                .filter(|set| !set.is_empty())
                .collect();
            trash_later = !kept.is_empty();
            self.tasks[i].meta.trash_later = kept;
        } else if trash {
            self.trash_sets(id, &archives);
        }
        let into = if several { self.tasks[i].record.path.clone() } else { into };
        tracing::info!(%id, partly, trash_later, "unpacked");
        let state = UnpackState::Done { into, trashed: false, partly, seeding, trash_later };
        self.unpack_ended(i, state);
    }

    fn unpack_ended(&mut self, i: usize, state: UnpackState) {
        self.set_unpack(i, state);
        self.save_meta();
        self.next_unpack();
    }

    fn remember_password(&self, i: usize, secret: &Secret) {
        let Some(host) = crate::fetch::host(&self.tasks[i].record.url) else { return };
        let credentials = Credentials::new("", secret.reveal());
        if let Err(e) = self.vault().save_login(&vault_name(&host), &credentials) {
            tracing::warn!(error = %e, "could not remember the archive password");
        }
    }

    /// Every volume of each archive's set goes to the Trash, off the runtime.
    fn trash_sets(&self, id: TaskId, archives: &[PathBuf]) {
        let files: Vec<PathBuf> = set_files(archives).into_iter().flatten().collect();
        let (trash, events) = (Arc::clone(&self.config.trash), self.events.clone());
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                files.iter().filter(|f| f.is_file()).try_for_each(|f| trash.trash(f)).map(|()| true)
            })
            .await
            .unwrap_or_else(|e| Err(std::io::Error::other(e)))
            .map_err(|e| e.to_string());
            let _ = events.send(Event::Trashed(id, result));
        });
    }

    /// The torrent task `i` stopped seeding for good, or is removed without its files: the
    /// archives kept for the Trash go there now, each set only if every volume is still there
    /// and unchanged since it was unpacked.
    pub(super) fn seeding_over(&mut self, i: usize) {
        let task = &mut self.tasks[i];
        if let Some(UnpackView { state: UnpackState::Done { seeding, trash_later, .. }, .. }) =
            &mut task.meta.unpack
        {
            *seeding = false;
            *trash_later = false;
        }
        let kept = std::mem::take(&mut task.meta.trash_later);
        let id = task.record.id;
        self.unpacker.resumed.remove(&id);
        if kept.is_empty() {
            return;
        }
        tracing::info!(%id, sets = kept.len(), "seeding is over: the unpacked archives go to the Trash");
        let (trash, events) = (Arc::clone(&self.config.trash), self.events.clone());
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                let mut all = true;
                for set in &kept {
                    if !set.iter().all(Kept::unchanged) {
                        tracing::info!(%id, archive = %set[0].path.display(), "kept: missing or changed");
                        all = false;
                        continue;
                    }
                    set.iter().try_for_each(|f| trash.trash(&f.path))?;
                }
                Ok(all)
            })
            .await
            .unwrap_or_else(|e| Err(std::io::Error::other(e)))
            .map_err(|e| e.to_string());
            let _ = events.send(Event::Trashed(id, result));
        });
    }

    /// Torrents with archives kept for the Trash that no longer seed (seeding couldn't resume
    /// at this start, say): they go now.
    pub(super) fn trash_unseeded(&mut self) {
        // Every torrent looks unknown when its index couldn't be read: none has surely stopped.
        if self.torrents.as_ref().is_some_and(haul_torrent::Torrents::index_damaged) {
            tracing::warn!("the torrent index is unreadable; archives kept while seeding stay this time");
            return;
        }
        let due: Vec<usize> = (0..self.tasks.len())
            .filter(|&i| !self.tasks[i].meta.trash_later.is_empty() && !self.seeding(i))
            .collect();
        for i in due {
            self.seeding_over(i);
        }
        self.save_meta();
    }

    /// `Ok(true)` when every archive went to the Trash.
    pub(super) fn trashed(&mut self, id: TaskId, result: Result<bool, String>) {
        if let Err(e) = &result {
            tracing::warn!(%id, error = %e, "could not move the archive to the Trash");
        }
        let Some(task) = self.tasks.iter_mut().find(|t| t.record.id == id && t.listed()) else {
            return;
        };
        if let (Ok(true), Some(UnpackView { state: UnpackState::Done { trashed, .. }, .. })) =
            (result, &mut task.meta.unpack)
        {
            *trashed = true;
        }
        self.save_meta();
    }

    /// A removed task's unpack stops.
    pub(super) fn forget_unpack(&mut self, id: TaskId) {
        self.unpacker.queue.retain(|(q, _)| *q != id);
        self.unpacker.finished.remove(&id);
        self.unpacker.resumed.remove(&id);
        if let Some((_, job)) = self.unpacker.running.take_if(|(r, _)| *r == id) {
            job.abort();
            self.next_unpack();
        }
    }

    /// Unpacks that were running or queued when Haul last quit are offered again.
    pub(super) fn reset_unpacks(&mut self) {
        for task in &mut self.tasks {
            if let Some(view) = &mut task.meta.unpack
                && matches!(view.state, UnpackState::Running | UnpackState::Queued)
            {
                view.state = UnpackState::Offered;
            }
        }
    }

    /// `Command::OpenInBaler`.
    pub(super) fn open_in_baler(&mut self, id: TaskId) {
        let Some(task) = self.tasks.iter().find(|t| t.record.id == id && t.listed()) else { return };
        let Some(archive) =
            task.meta.unpack.as_ref().map(|u| u.archive.clone()).or_else(|| task.record.path.clone())
        else {
            return;
        };
        self.unpacker.status.error = None;
        let call = self.unpacker.install.as_ref().and_then(|i| i.open(&archive));
        let Some(call) = call else {
            self.unpacker.status.error = Some(Msg::new("baler-no-window"));
            return;
        };
        if let Err(e) = self.config.runner.spawn(call) {
            self.unpacker.status.error = Some(Msg::new("baler-open-failed").with("error", e));
        }
    }

    /// Opens the local installer's window for Baler.
    pub(super) fn get_baler(&mut self) {
        if self.unpacker.installing.is_some() {
            return;
        }
        let Some(suite) = self.unpacker.suite.clone() else {
            self.unpacker.status.error = Some(Msg::new("baler-no-suite"));
            return;
        };
        self.unpacker.status.error = None;
        let (runner, events) = (Arc::clone(&self.config.runner), self.events.clone());
        let job = tokio::spawn(async move {
            let result = match runner.run(baler::suite_install(&suite)).await {
                Ok(ran) if ran.success => Ok(()),
                Ok(ran) => Err(haul_unpack::baler::last_line(&ran.stderr)),
                Err(e) => Err(e.to_string()),
            };
            let _ = events.send(Event::BalerInstalled(result));
        });
        self.unpacker.installing = Some(job.abort_handle());
        self.unpacker.status.installing = true;
    }

    pub(super) fn baler_installed(&mut self, result: Result<(), String>) {
        self.unpacker.installing = None;
        self.unpacker.status.installing = false;
        if let Err(e) = result {
            tracing::warn!(error = %e, "couldn't install Baler");
            self.unpacker.status.error = Some(Msg::new("baler-install-failed").with("error", e));
        }
        if self.rescan_baler() && self.unpacker.status.cli {
            self.start_waiting_unpacks();
        }
    }
}

/// The files of each archive's set (every volume of a split one), as they're named now.
fn set_files(archives: &[PathBuf]) -> Vec<Vec<PathBuf>> {
    let mut sets = Vec::new();
    for archive in archives {
        let Some(dir) = archive.parent() else { continue };
        let name = archive.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let names: Vec<String> = std::fs::read_dir(dir)
            .map_or_default(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect());
        let members = haul_unpack::set_members(&name, names.iter().map(String::as_str));
        sets.push(members.into_iter().map(|n| dir.join(n)).collect());
    }
    sets
}

/// What baler's failure is called in messages.
fn problem_msg(problem: haul_unpack::Problem) -> Msg {
    use haul_unpack::Problem;
    let id = match problem {
        Problem::DiskFull => "unpack-disk-full",
        Problem::NotArchive => "unpack-not-archive",
        Problem::Damaged => "unpack-damaged",
        Problem::TooBig => "unpack-too-big",
        Problem::Unsupported => "unpack-unsupported",
        Problem::PartMissing => "unpack-part-missing",
        Problem::NoPermission => "unpack-no-permission",
        Problem::NoReason => "unpack-no-reason",
        Problem::Other(error) => return Msg::new("unpack-failed").with("error", error),
    };
    Msg::new(id)
}

/// The last part of a link's path, e.g. `big.7z.002`.
fn link_name(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    let last = url.path_segments()?.next_back().filter(|s| !s.is_empty())?;
    Some(percent_encoding_decode(last))
}

fn percent_encoding_decode(s: &str) -> String {
    url::form_urlencoded::parse(format!("x={}", s.replace('+', "%2B")).as_bytes())
        .next()
        .map_or_else(|| s.to_owned(), |(_, v)| v.into_owned())
}

#[cfg(test)]
mod tests {
    use std::{fs, time::SystemTime};

    use super::*;

    /// Moved the way a move across file systems does it: copied (a new time), then removed.
    fn copy_across(from: &Path, to: &Path) {
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::copy(from, to).unwrap();
        let later = SystemTime::now() + Duration::from_secs(3600);
        fs::File::options().write(true).open(to).unwrap().set_modified(later).unwrap();
        fs::remove_file(from).unwrap();
    }

    #[test]
    fn a_kept_file_haul_moves_is_taken_as_it_is_after_the_move() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("Show"), dir.path().join("Videos").join("Show"));
        fs::create_dir_all(&from).unwrap();
        fs::write(from.join("a.zip"), b"zip").unwrap();
        fs::write(from.join("b.zip"), b"zip").unwrap();
        let mut a = Kept::of(from.join("a.zip")).unwrap();
        let mut b = Kept::of(from.join("b.zip")).unwrap();
        // b is changed outside Haul before the move.
        fs::write(from.join("b.zip"), b"edited").unwrap();
        let (a_was, b_was) = (a.unchanged(), b.unchanged());
        assert!(a_was && !b_was);

        copy_across(&from.join("a.zip"), &to.join("a.zip"));
        copy_across(&from.join("b.zip"), &to.join("b.zip"));
        a.moved(&from, &to, a_was);
        b.moved(&from, &to, b_was);
        assert_eq!(
            (a.path.as_path(), b.path.as_path()),
            (to.join("a.zip").as_path(), to.join("b.zip").as_path())
        );
        assert!(a.unchanged(), "Haul's own move doesn't count as a change");
        assert!(!b.unchanged(), "a change from before the move still keeps it");

        // A change after the move still counts.
        fs::write(to.join("a.zip"), b"edited later").unwrap();
        assert!(!a.unchanged());
    }

    #[test]
    fn a_single_kept_file_moved_by_itself() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("a.zip"), dir.path().join("Archives").join("a.zip"));
        fs::write(&from, b"zip").unwrap();
        let mut a = Kept::of(from.clone()).unwrap();
        copy_across(&from, &to);
        a.moved(&from, &to, true);
        assert_eq!(a.path, to);
        assert!(a.unchanged());
        // Elsewhere: untouched.
        let before = a.clone();
        a.moved(&dir.path().join("other"), &to, true);
        assert_eq!(a, before);
    }

    /// Sets a file's time the way librqbit's check does (`set_len` to the same length).
    fn touch(path: &Path) {
        let later = SystemTime::now() + Duration::from_secs(7200);
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_len(file.metadata().unwrap().len()).unwrap();
        file.set_modified(later).unwrap();
    }

    /// The window between seeding resuming and the torrent's check finishing: a file only
    /// touched by the check is taken as it is now; one edited meanwhile (a new size, or the same
    /// size with a change where the sample looks) isn't, and keeps its old time so it stays.
    #[test]
    fn a_kept_file_edited_while_seeding_resumes_isnt_retaken() {
        let dir = tempfile::tempdir().unwrap();
        let big: Vec<u8> = (0..3u32 << 20).map(|i| u8::try_from(i % 251).unwrap()).collect();
        let last = big.len() - 65_536;
        let small = b"small archive".to_vec();
        let edits = [
            ("big.rar", &big, vec![0, 60_000, last / 7 * 3 + 100, big.len() - 1]),
            ("small.zip", &small, vec![0, 5, small.len() - 1]),
        ];
        for (name, data, places) in edits {
            let path = dir.path().join(name);
            fs::write(&path, data).unwrap();
            let mut kept = Kept::of(path.clone()).unwrap();
            touch(&path);
            assert!(!kept.unchanged(), "the check gives it a new time");
            assert!(kept.retaken(), "{name}: only touched");
            assert!(kept.unchanged());

            for at in places {
                let mut edited = data.clone();
                edited[at] ^= 0xFF;
                fs::write(&path, &edited).unwrap();
                touch(&path);
                let before = kept.clone();
                assert!(!kept.retaken(), "{name}: edited at {at}");
                assert_eq!(kept, before, "keeps what it was");
                assert!(!kept.unchanged(), "so it stays out of the Trash");
                fs::write(&path, data).unwrap();
                kept = Kept::of(path.clone()).unwrap();
            }
            fs::write(&path, [data.as_slice(), b"more"].concat()).unwrap();
            assert!(!kept.retaken(), "{name}: a new size");
        }
    }

    /// Kept by an older version (no sample): taken as it is after the check, as before.
    #[test]
    fn a_kept_file_from_an_older_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.zip");
        fs::write(&path, b"zip").unwrap();
        let mut kept = Kept { sample: None, ..Kept::of(path.clone()).unwrap() };
        let old: Kept = serde_json::from_value(serde_json::json!({
            "path": path, "size": 3, "modified": kept.modified,
        }))
        .unwrap();
        assert_eq!(old, kept);
        touch(&path);
        assert!(kept.retaken());
        assert!(kept.sample.is_some(), "sampled from now on");
    }
}
