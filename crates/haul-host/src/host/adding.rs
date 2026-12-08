//! Applies routing rules and checks for duplicates when adding downloads.

use std::path::{Path, PathBuf};

use haul_ipc::{AddRequest, DUPLICATE, Duplicate, DuplicateAction, DuplicateReason};
use haul_rules::{Decision, Facts};
use haul_store::TaskStatus;
use haul_types::TaskId;

use super::Host;
use crate::meta::TaskMeta;

/// What rules and duplicate checks decided for a new task.
#[derive(Debug, Default)]
pub(super) struct Vetted {
    pub(super) dir: Option<PathBuf>,
    pub(super) paused: bool,
    /// Fails at once with this reason.
    pub(super) failed: Option<haul_ipc::Msg>,
    pub(super) meta: TaskMeta,
}

/// The page a link was found on: the request says, or its `Referer` header does (the browser
/// extension and imported lists send only that). Web pages only.
fn page_of(request: &AddRequest) -> Option<String> {
    let header = || request.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("referer")).map(|(_, v)| v);
    request
        .referrer
        .as_ref()
        .or_else(header)
        .filter(|p| p.starts_with("https://") || p.starts_with("http://"))
        .cloned()
}

impl Host {
    /// Adds every link of a pattern or list, each like `request`.
    pub(super) fn add_many(&mut self, links: Vec<String>, request: &AddRequest) {
        for url in links {
            self.add_request(AddRequest { url, ..request.clone() }, false);
        }
    }

    /// Applies rules and duplicate checks to a request that isn't already in the list.
    pub(super) fn vet(&self, request: &AddRequest, same_link: Option<TaskId>) -> Vetted {
        let facts = Facts {
            url: request.url.clone(),
            name: request.name.clone(),
            referrer: page_of(request),
            ..Facts::default()
        };
        let decision = haul_rules::evaluate(&self.settings.rules, &facts);
        let chosen_dir = request.dir.is_some();
        let dir = match &request.dir {
            Some(dir) => Some(self.rooted(dir)),
            None => self.rule_dir(&decision),
        };
        let a = &decision.actions;
        let mut meta = TaskMeta {
            queue: request.queue.clone().or_else(|| a.queue.clone()).filter(|q| !q.is_empty()),
            priority: request.priority.or(a.priority),
            speed_limit: a.speed_limit,
            connections: a.connections,
            hooks: a.hooks.clone(),
            rules: decision.matched.clone(),
            chosen_dir,
            unpack_rule: a.unpack,
            referrer: page_of(request),
            via: request.via,
            zynk: request.zynk.clone().or_else(|| a.zynk.clone()),
            ..TaskMeta::default()
        };
        let reason = same_link
            .map(|of| (DuplicateReason::SameLink, Some(of)))
            .or_else(|| self.same_checksum(request))
            .or_else(|| self.same_file(request, dir.as_deref()));
        meta.duplicate = reason.map(|(reason, of)| Duplicate { reason, of });
        let skip = meta.duplicate.is_some() && self.settings.duplicates == DuplicateAction::Skip;
        Vetted {
            dir,
            paused: request.paused || a.start_paused == Some(true),
            failed: skip.then(|| haul_ipc::Msg::new(DUPLICATE)),
            meta,
        }
    }

    /// The folder rules chose, with the category as a subfolder.
    fn rule_dir(&self, d: &Decision) -> Option<PathBuf> {
        let a = &d.actions;
        if a.folder.is_none() && a.category.is_none() {
            return None;
        }
        let base = a.folder.as_ref().map_or_else(|| self.download_dir(), |folder| self.rooted(folder));
        Some(a.category.as_ref().map_or_else(|| base.clone(), |c| base.join(safe_dir(c))))
    }

    /// A finished task verified against the same expected checksum.
    fn same_checksum(&self, request: &AddRequest) -> Option<(DuplicateReason, Option<TaskId>)> {
        let checksum = request.checksum.as_ref()?;
        self.tasks
            .iter()
            .find(|t| {
                t.listed()
                    && t.record.verified == Some(true)
                    && t.record.checksum.as_ref() == Some(checksum)
                    && !super::missing_output(&t.record)
            })
            .map(|t| (DuplicateReason::SameChecksum, Some(t.record.id)))
    }

    /// The file it would be saved as exists already.
    fn same_file(
        &self,
        request: &AddRequest,
        dir: Option<&Path>,
    ) -> Option<(DuplicateReason, Option<TaskId>)> {
        let name = request.name.as_deref().and_then(super::safe_name)?;
        let path = dir.map_or_else(|| self.download_dir(), Path::to_owned).join(&name);
        if !path.is_file() {
            return None;
        }
        let of = self.tasks.iter().find(|t| t.listed() && t.record.path.as_deref() == Some(&*path));
        Some((DuplicateReason::SameFile, of.map(|t| t.record.id)))
    }

    /// Once the server has named the file: rules that needed the name or size, and whether a
    /// finished download already has this name and size.
    pub(super) fn named(&mut self, i: usize) {
        let facts = {
            let r = &self.tasks[i].record;
            Facts {
                url: r.url.clone(),
                name: r.name.clone(),
                size: r.size,
                referrer: self.tasks[i].meta.referrer.clone(),
                ..Facts::default()
            }
        };
        let decision = haul_rules::evaluate(&self.settings.rules, &facts);
        let later_dir = (!self.tasks[i].meta.chosen_dir).then(|| self.rule_dir(&decision)).flatten();
        let twin = self.same_name_and_size(i);
        let action = self.settings.duplicates;
        let task = &mut self.tasks[i];
        let (m, a) = (&mut task.meta, decision.actions);
        m.queue = m.queue.take().or(a.queue);
        m.priority = m.priority.or(a.priority);
        m.speed_limit = m.speed_limit.or(a.speed_limit);
        m.connections = m.connections.or(a.connections);
        m.unpack_rule = m.unpack_rule.or(a.unpack);
        m.zynk = m.zynk.take().or(a.zynk);
        if m.hooks.is_empty() {
            m.hooks = a.hooks;
        }
        for name in decision.matched {
            if !m.rules.contains(&name) {
                m.rules.push(name);
            }
        }
        if let Some(dir) =
            later_dir.filter(|d| Some(d.as_path()) != task.record.path.as_deref().and_then(Path::parent))
        {
            m.move_to = Some(dir);
        }
        if let Some(of) = twin.filter(|_| m.duplicate.is_none() && !m.allow_duplicate) {
            m.duplicate = Some(Duplicate { reason: DuplicateReason::SameNameAndSize, of: Some(of) });
            if action == DuplicateAction::Skip
                && let Some(job) = &mut task.job
            {
                tracing::debug!(id = %task.record.id, %of, "already downloaded; stopping");
                task.duplicate_stop = true;
                job.stop();
            }
        }
        if let Some(limits) = &task.limits {
            limits.own.set_rate(crate::pace::tighter(task.meta.speed_limit, limits.share));
        }
        self.save_meta();
    }

    fn same_name_and_size(&self, i: usize) -> Option<TaskId> {
        let task = &self.tasks[i];
        let (name, size) = (task.record.name.as_deref()?, task.record.size?);
        let base = base_name(name);
        self.tasks
            .iter()
            .find(|t| {
                t.record.id != task.record.id
                    && t.listed()
                    && t.record.status == TaskStatus::Done
                    && t.record.size == Some(size)
                    && t.record.name.as_deref().is_some_and(|n| base_name(n) == base)
                    && !super::missing_output(&t.record)
            })
            .map(|t| t.record.id)
    }

    /// The user wants a task stopped as a duplicate after all.
    pub(super) fn allow_duplicate(&mut self, id: TaskId) {
        let Some(task) = self.find(id) else { return };
        task.meta.allow_duplicate = true;
        if matches!(&task.record.status, TaskStatus::Failed(why) if why.id == DUPLICATE) {
            self.resume(id);
        }
        self.save_meta();
    }
}

/// `a.iso` for `a (1).iso`: the name before the engine made it unique.
fn base_name(name: &str) -> String {
    let (stem, ext) = name.rsplit_once('.').map_or((name, None), |(s, e)| (s, Some(e)));
    let stem = match stem.rsplit_once(" (") {
        Some((base, n))
            if n.strip_suffix(')')
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) =>
        {
            base
        }
        _ => stem,
    };
    ext.map_or_else(|| stem.to_owned(), |e| format!("{stem}.{e}"))
}

/// A category name usable as one folder.
fn safe_dir(name: &str) -> String {
    super::safe_name(name).unwrap_or_else(|| "Other".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_is_the_request_s_or_its_referer() {
        let with = |referrer: Option<&str>, header: Option<&str>| AddRequest {
            referrer: referrer.map(Into::into),
            headers: header.map_or_default(|h| vec![("referer".to_owned(), h.to_owned())]),
            ..AddRequest::default()
        };
        let page = |r: &AddRequest| page_of(r);
        assert_eq!(
            page(&with(Some("https://a.example/"), Some("https://b.example/"))).as_deref(),
            Some("https://a.example/")
        );
        assert_eq!(page(&with(None, Some("https://b.example/x"))).as_deref(), Some("https://b.example/x"));
        assert_eq!(page(&with(None, Some("about:blank"))), None);
        assert_eq!(page(&with(None, None)), None);
    }

    #[test]
    fn unique_suffixes_come_off() {
        assert_eq!(base_name("a (1).iso"), "a.iso");
        assert_eq!(base_name("a (12)"), "a");
        assert_eq!(base_name("a (x).iso"), "a (x).iso");
        assert_eq!(base_name("plain.tar.gz"), "plain.tar.gz");
    }
}
