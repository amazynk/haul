//! Updates host profiles and runs rules, safety checks and hooks after a download.
//! Scheduled starts can wake the computer.

use std::{io, sync::Arc};

use haul_engine::Outcome;
use haul_ipc::{HookOutcome, HookRun, INFECTED, Kind, SafetyReport, ScanResult, ZynkRun, ZynkState};
use haul_rules::Placeholders;
use haul_store::TaskStatus;
use haul_types::TaskId;

use super::Host;
use crate::{
    after::{self, Checked},
    fetch,
    runner::Event,
    schedule,
    until::unix_now,
};

impl Host {
    /// Task `i` just finished well.
    pub(super) fn finished(&mut self, i: usize, outcome: Option<&Outcome>) {
        if let (Some(outcome), Some(host)) = (outcome, fetch::host(&self.tasks[i].record.url)) {
            self.hosts.learn(&self.store, &host, outcome);
        }
        self.move_by_rules(i);
        self.archive_entry(i);
        self.note_tool(i);
        let task = &mut self.tasks[i];
        let file = task.record.path.clone().filter(|p| p.is_file() && task.kind != Kind::Torrent);
        if let Some(path) = &file {
            // A checksum it was verified against may be the hash already.
            let given = task.record.checksum.as_ref().filter(|c| c.algo == haul_types::HashAlgo::Sha256);
            match given.filter(|_| task.record.verified == Some(true)) {
                Some(c) => task.meta.sha256 = Some(c.hex.clone()),
                None => after::hash(task.record.id, path.clone(), self.events.clone()),
            }
        }
        if let Some(path) = file {
            // Shown as soon as a scan is underway; otherwise once checked.
            task.meta.safety = after::initial(&self.settings.safety);
            let checked = Checked {
                id: task.record.id,
                path,
                url: task.record.url.clone(),
                referrer: task.meta.referrer.clone(),
            };
            after::check(checked, self.settings.safety.clone(), self.events.clone());
        } else {
            // Hooks run once the file is checked; with nothing to check, now.
            self.run_hooks(i, false);
            self.run_zynk(i);
            if self.tasks[i].kind == Kind::Torrent {
                self.consider_unpack(i);
            }
        }
        self.save_meta();
    }

    /// A page's video fetched with yt-dlp: which one, for the library.
    fn note_tool(&mut self, i: usize) {
        let page =
            self.tasks[i].record.media.as_ref().is_some_and(|m| m.format == haul_types::StreamFormat::Page);
        if !page {
            return;
        }
        let version = self.ytdlp.status().active.as_ref().and_then(|c| c.version.clone());
        self.tasks[i].meta.tool =
            Some(version.map_or_else(|| "yt-dlp".to_owned(), |v| format!("yt-dlp {v}")));
    }

    pub(super) fn hashed(&mut self, id: TaskId, sha256: Option<String>) {
        let Some(i) = self.record_index(id) else { return };
        if sha256.is_none() {
            tracing::warn!(%id, "could not hash the finished file");
        }
        self.tasks[i].meta.sha256 = sha256;
        self.save_meta();
    }

    /// Task `i` failed for good.
    pub(super) fn failed_for_good(&mut self, i: usize) {
        self.run_hooks(i, true);
        self.save_meta();
    }

    /// Rules that matched once the name and size were known chose another folder.
    fn move_by_rules(&mut self, i: usize) {
        let task = &mut self.tasks[i];
        let (Some(dir), Some(path)) = (task.meta.move_to.take(), task.record.path.clone()) else { return };
        match crate::categorise::move_into(&path, &dir) {
            Ok(moved) => {
                task.record.name = moved.file_name().map(|n| n.to_string_lossy().into_owned());
                task.record.path = Some(moved);
                let record = task.record.clone();
                self.save(&record);
            }
            Err(e) => {
                tracing::warn!(error = %e, file = %path.display(), "could not move into the rule's folder");
            }
        }
    }

    pub(super) fn safety_checked(&mut self, id: TaskId, report: SafetyReport) {
        let Some(i) = self.record_index(id) else { return };
        let infected = matches!(report.scan, Some(ScanResult::Infected(_)));
        let task = &mut self.tasks[i];
        task.meta.safety = Some(report);
        if infected {
            tracing::warn!(%id, "the virus scanner flagged the download");
            task.record.status = TaskStatus::Failed(haul_ipc::Msg::new(INFECTED));
            let record = task.record.clone();
            self.save(&record);
        }
        if self.tasks[i].archived {
            self.tasks[i].meta.deferred = Some(crate::meta::Deferred::Checked { infected });
            self.save_meta();
        } else {
            self.after_check(i, infected);
        }
    }

    pub(super) fn after_check(&mut self, i: usize, infected: bool) {
        self.run_hooks(i, infected);
        if !infected {
            self.run_zynk(i);
            self.consider_unpack(i);
        }
        self.save_meta();
    }

    fn run_hooks(&mut self, i: usize, failed: bool) {
        let task = &mut self.tasks[i];
        let hooks: Vec<_> = self
            .settings
            .hooks
            .iter()
            .chain(&task.meta.hooks)
            .filter(|h| h.runs_on(failed))
            .cloned()
            .collect();
        if hooks.is_empty() {
            return;
        }
        let path = task.record.path.clone().unwrap_or_default();
        let values = Placeholders {
            path: path.to_string_lossy().into_owned(),
            dir: path
                .parent()
                .map_or_else(|| task.record.dir.to_string_lossy(), |d| d.to_string_lossy())
                .into_owned(),
            name: task.record.name.clone().unwrap_or_default(),
            url: task.record.url.clone(),
            id: task.record.id.0.to_string(),
            status: if failed { "failed" } else { "done" }.to_owned(),
        };
        task.meta.hook_runs = hooks
            .iter()
            .map(|h| HookRun { program: h.program.clone(), outcome: HookOutcome::Running })
            .collect();
        after::run_hooks(task.record.id, hooks, values, self.events.clone());
    }

    pub(super) fn hook_done(&mut self, id: TaskId, index: usize, outcome: HookOutcome) {
        let Some(i) = self.record_index(id) else { return };
        if let Some(run) = self.tasks[i].meta.hook_runs.get_mut(index) {
            if outcome != HookOutcome::Exited(Some(0)) {
                tracing::warn!(%id, program = run.program, ?outcome, "post-download command didn't succeed");
            }
            run.outcome = outcome;
        }
        self.save_meta();
    }

    fn run_zynk(&mut self, i: usize) {
        let task = &mut self.tasks[i];
        let Some(action) = task.meta.zynk.clone() else { return };
        let Some(path) = task.record.path.clone() else { return };
        task.meta.zynk_run = Some(ZynkRun { action: action.clone(), state: ZynkState::Running });
        after::run_zynk(task.record.id, action, path, self.events.clone());
    }

    pub(super) fn zynk_done(&mut self, id: TaskId, state: ZynkState) {
        let Some(i) = self.record_index(id) else { return };
        if let Some(run) = &mut self.tasks[i].meta.zynk_run {
            if let ZynkState::Failed(err) = &state {
                tracing::warn!(%id, error = %err, "post-download Zynk action failed");
            }
            run.state = state;
        }
        self.save_meta();
    }

    /// Fires scheduled starts that came due; true if any did.
    pub(super) fn run_schedule(&mut self) -> bool {
        let now = unix_now();
        let since = self.saved.schedule_checked;
        self.saved.schedule_checked = now;
        if since == 0 || self.settings.schedule.is_empty() {
            if since == 0 {
                self.save_state();
            }
            return false;
        }
        let due: Vec<_> = self
            .settings
            .schedule
            .iter()
            .filter(|s| schedule::due(s, since, now))
            .map(|s| s.queue.clone())
            .collect();
        if due.is_empty() {
            return false;
        }
        for queue in due {
            tracing::info!(?queue, "scheduled start");
            let ids: Vec<_> = self
                .tasks
                .iter()
                .filter(|t| t.record.status == TaskStatus::Paused)
                .filter(|t| queue.is_none() || t.meta.queue == queue)
                .map(|t| t.record.id)
                .collect();
            for id in ids {
                self.resume(id);
            }
        }
        self.save_state();
        self.arm_wake();
        true
    }

    /// Keeps the OS wake job on the next scheduled start that asks for one.
    pub(super) fn arm_wake(&mut self) {
        let next = schedule::next_wake(&self.settings.schedule, unix_now());
        if next == self.saved.armed_wake && next == self.next_wake {
            return;
        }
        let (old, system, events) =
            (self.saved.armed_wake, Arc::clone(&self.config.system), self.events.clone());
        self.saved.armed_wake = next;
        self.save_state();
        tokio::spawn(async move {
            let armed = tokio::task::spawn_blocking(move || -> io::Result<()> {
                if let Some(old) = old.filter(|&o| Some(o) != next) {
                    let _ = system.cancel_wake(old);
                }
                match next {
                    Some(at) => system.schedule_wake(at),
                    None => Ok(()),
                }
            })
            .await
            .unwrap_or_else(|e| Err(io::Error::other(e)));
            let _ = events.send(Event::WakeArmed(next, armed));
        });
    }

    pub(super) fn wake_armed(&mut self, at: Option<u64>, result: io::Result<()>) {
        if self.saved.armed_wake != at {
            return;
        }
        match result {
            Ok(()) => self.next_wake = at,
            Err(e) => {
                tracing::warn!(error = %e, ?at, "could not arm a wake-up for the schedule");
                self.next_wake = None;
            }
        }
    }

    fn record_index(&self, id: TaskId) -> Option<usize> {
        self.tasks.iter().position(|t| t.record.id == id && t.removed.is_none())
    }

    pub(super) fn index(&self, id: TaskId) -> Option<usize> {
        self.tasks.iter().position(|t| t.record.id == id && t.listed())
    }
}
