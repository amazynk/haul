//! Runs the LAN [`Node`] while sharing is enabled, updates its catalog and handles pairing.

use std::{collections::HashMap, net::SocketAddr, ops::Range, sync::Arc};

use haul_engine::{Journal, part_path};
use haul_ipc::{Kind, LanFound, LanPeer, LanView};
use haul_lan::{Config, Fingerprint, Node, ShareId, Shared};
use haul_store::TaskStatus;
use haul_types::TaskId;

use super::Host;
use crate::{fetch, runner::Event, until::unix_now};

/// How long a pairing code stays valid (as `haul_lan` keeps it).
const PAIRING_SECS: u64 = 120;

#[derive(Debug, Default)]
pub(crate) struct Lan {
    node: Option<Arc<Node>>,
    /// The name the running (or starting) node was given.
    started_as: Option<String>,
    shares: HashMap<TaskId, ShareId>,
    pairing: Option<(String, u64)>,
    error: Option<String>,
}

impl Lan {
    pub(crate) fn node(&self) -> Option<Arc<Node>> {
        self.node.clone()
    }
}

impl Host {
    /// Starts or stops the node to match the settings.
    pub(super) fn upkeep_lan(&mut self) {
        let wanted = self.settings.lan_sharing.then(|| self.lan_name());
        if wanted == self.lan.started_as {
            return;
        }
        self.lan = super::lan::Lan::default();
        let Some(name) = wanted else { return };
        let Some(template) = self.config.lan.clone() else {
            self.lan.error = Some("LAN sharing isn't available in this build".into());
            return;
        };
        self.lan.started_as = Some(name.clone());
        let events = self.events.clone();
        tokio::spawn(async move {
            let started =
                Node::start(Config { name: name.clone(), ..template }, haul_lan::Catalog::default())
                    .await
                    .map(Arc::new)
                    .map_err(|e| e.to_string());
            let _ = events.send(Event::LanStarted(name, started));
        });
    }

    fn lan_name(&self) -> String {
        let name = self.settings.lan_name.trim();
        if !name.is_empty() {
            return name.to_owned();
        }
        self.config.lan.as_ref().map_or_else(|| "Haul".to_owned(), |c| c.name.clone())
    }

    pub(super) fn lan_started(&mut self, name: &str, started: Result<Arc<Node>, String>) {
        if self.lan.started_as.as_deref() != Some(name) {
            return;
        }
        match started {
            Ok(node) => {
                tracing::info!(addr = %node.addr(), "LAN sharing on");
                self.lan.node = Some(node);
                self.lan.error = None;
                self.sync_catalog();
            }
            Err(e) => {
                tracing::warn!(error = e, "couldn't start LAN sharing");
                self.lan.error = Some(e);
            }
        }
    }

    pub(super) fn lan_start_pairing(&mut self) {
        let Some(node) = &self.lan.node else { return };
        match node.start_pairing() {
            Ok(code) => self.lan.pairing = Some((code, unix_now() + PAIRING_SECS)),
            Err(e) => self.lan.error = Some(e.to_string()),
        }
    }

    pub(super) fn lan_stop_pairing(&mut self) {
        if let Some(node) = &self.lan.node {
            node.stop_pairing();
        }
        self.lan.pairing = None;
    }

    pub(super) fn lan_pair(&mut self, addr: &str, code: String) {
        let Some(node) = self.lan.node.clone() else { return };
        let Ok(addr) = addr.trim().parse::<SocketAddr>() else {
            self.lan.error = Some(format!("`{addr}` isn't an address like 192.168.1.20:41234"));
            return;
        };
        let events = self.events.clone();
        tokio::spawn(async move {
            let paired = node.pair(addr, &code).await.map(|p| p.name).map_err(|e| e.to_string());
            let _ = events.send(Event::LanPaired(paired));
        });
    }

    pub(super) fn lan_paired(&mut self, paired: Result<String, String>) {
        match paired {
            Ok(name) => {
                tracing::info!(peer = name, "paired");
                self.lan.error = None;
            }
            Err(e) => self.lan.error = Some(format!("pairing failed: {e}")),
        }
    }

    pub(super) fn lan_unpair(&mut self, fingerprint: &str) {
        let Some(node) = &self.lan.node else { return };
        let Ok(fp) = fingerprint.parse::<Fingerprint>() else {
            self.lan.error = Some("not a fingerprint".into());
            return;
        };
        if let Err(e) = node.unpair(fp) {
            self.lan.error = Some(e.to_string());
        }
    }

    /// Offers every HTTP download with a known size to peers: finished files whole, running
    /// ones by the ranges written so far. Forgets removed tasks.
    pub(super) fn sync_catalog(&mut self) {
        self.remember_validators();
        let Some(node) = self.lan.node.clone() else { return };
        let catalog = node.catalog();
        let live: Vec<TaskId> = self.tasks.iter().filter(|t| t.listed()).map(|t| t.record.id).collect();
        self.lan.shares.retain(|id, share| {
            let keep = live.contains(id);
            if !keep {
                catalog.remove(*share);
            }
            keep
        });
        for task in self.tasks.iter().filter(|t| t.listed() && t.kind == Kind::Http) {
            let r = &task.record;
            // Peers match on the validator: offer nothing until it's known.
            let Some(validator) = task.meta.validator.clone() else { continue };
            let (Some(path), Some(size)) = (r.path.clone(), r.size.or(task.progress.size)) else { continue };
            let done = r.status == TaskStatus::Done;
            let have = if done {
                std::iter::once(0..size).collect()
            } else {
                have(size, &task.progress.segments, task.job.is_some())
            };
            let file = if done { path } else { part_path(&path) };
            match self.lan.shares.get(&r.id) {
                Some(&share) if done => catalog.complete(share, file),
                Some(&share) => catalog.update(share, Some(file), have),
                None if have.is_empty() => {}
                None => {
                    let share = catalog.share(Shared {
                        url: r.url.clone(),
                        size,
                        validator: Some(validator),
                        checksum: r.checksum.clone(),
                        name: r.name.clone(),
                        path: file,
                        have,
                    });
                    self.lan.shares.insert(r.id, share);
                }
            }
        }
    }

    /// Copies running downloads' validators from their checkpoints, which go once they finish.
    fn remember_validators(&mut self) {
        let mut learned = false;
        for task in self.tasks.iter_mut().filter(|t| t.job.is_some() && t.meta.validator.is_none()) {
            if let Ok(Some(checkpoint)) = self.store.load(&fetch::checkpoint_key(task.record.id)) {
                task.meta.validator = Some(checkpoint.validator);
                learned = true;
            }
        }
        if learned {
            self.save_meta();
        }
    }

    pub(super) fn lan_view(&self) -> LanView {
        let mut view = LanView {
            enabled: self.settings.lan_sharing,
            pairing_code: self
                .lan
                .pairing
                .as_ref()
                .filter(|(_, until)| *until > unix_now())
                .map(|(c, _)| c.clone()),
            pairing_expires: self.lan.pairing.as_ref().map(|(_, until)| *until).filter(|&u| u > unix_now()),
            error: self.lan.error.clone(),
            ..LanView::default()
        };
        let Some(node) = &self.lan.node else { return view };
        let peers = node.peers();
        let found = node.discovered();
        view.fingerprint = Some(node.fingerprint().short());
        view.addr = Some(node.addr().to_string());
        view.served_bytes = node.served();
        view.peers = peers
            .iter()
            .map(|p| LanPeer {
                name: p.name.clone(),
                fingerprint: p.fingerprint.hex(),
                short: p.fingerprint.short(),
                addr: p.addr.map(|a| a.to_string()),
                online: found.iter().any(|f| f.fingerprint == p.fingerprint),
            })
            .collect();
        view.discovered = found
            .iter()
            .map(|f| LanFound {
                name: f.name.clone(),
                fingerprint: f.fingerprint.hex(),
                short: f.fingerprint.short(),
                addrs: f.addrs.iter().map(ToString::to_string).collect(),
                paired: peers.iter().any(|p| p.fingerprint == f.fingerprint),
            })
            .collect();
        view
    }
}

/// What a running download has written: everything outside its open segments. Before any
/// segment is known (or stopped), nothing is offered.
fn have(size: u64, segments: &[haul_engine::scheduler::SegmentView], running: bool) -> Vec<Range<u64>> {
    if !running || segments.is_empty() {
        return Vec::new();
    }
    let mut gaps: Vec<Range<u64>> =
        segments.iter().map(|s| s.cursor..s.end).filter(|g| g.start < g.end).collect();
    gaps.sort_by_key(|g| g.start);
    let mut out = Vec::new();
    let mut at = 0;
    for gap in gaps {
        if gap.start > at {
            out.push(at..gap.start.min(size));
        }
        at = at.max(gap.end);
    }
    if at < size {
        out.push(at..size);
    }
    out
}

#[cfg(test)]
mod tests {
    use haul_engine::scheduler::SegmentView;

    use super::*;

    #[test]
    fn written_is_outside_the_open_segments() {
        let seg = |start, cursor, end| SegmentView {
            start,
            cursor,
            end,
            owner: None,
            rate: haul_types::Rate::default(),
            helper: None,
        };
        assert_eq!(have(100, &[seg(0, 10, 50), seg(50, 60, 100)], true), [0..10, 50..60]);
        assert_eq!(have(100, &[seg(40, 40, 60)], true), [0..40, 60..100]);
        assert_eq!(have(100, &[], true), Vec::new());
        assert_eq!(have(100, &[seg(0, 10, 50)], false), Vec::new());
    }
}
