//! Streaming: the bytes under a reader's position come first (sequential-first).

use super::{ConnId, Scheduler, Segment};

/// A streaming reader this close ahead of a connection just waits for it.
const REACH: u64 = 512 << 10;

impl Scheduler {
    /// Fetches the first bytes at or after `at` next: by the connection already there if it's
    /// close, else by a free one, else by the one working furthest away, moved there.
    pub fn focus(&mut self, at: Option<u64>) {
        self.focus = at;
        let Some(at) = at else { return };
        let Some(i) = self.next_at(at, |_| true) else { return };
        let s = &self.segments[i];
        if s.helper.is_some() {
            return;
        }
        let from = if s.end > at { at.max(s.cursor) } else { s.cursor };
        let reach = s
            .owner
            .and_then(|o| self.conns.get(&o))
            .map_or(0, |c| c.meter.rate().0.saturating_mul(2).max(REACH));
        if s.owner.is_some() && from - s.cursor <= reach {
            return;
        }
        let seg = if from > s.cursor {
            let end = s.end;
            let s = &mut self.segments[i];
            s.end = from;
            s.requested = s.requested.min(from);
            self.segments.push(Segment {
                start: from,
                cursor: from,
                end,
                owner: None,
                requested: from,
                helper: None,
            });
            self.segments.len() - 1
        } else {
            i
        };
        if self.conns.values().any(|c| c.segment.is_none() && !c.retired) {
            return;
        }
        let victim = self
            .conns
            .iter()
            .filter(|(_, c)| !c.retired && !c.redirected)
            .filter_map(|(&id, c)| Some((id, c.segment?)))
            .filter(|&(id, s)| s != seg && self.segments[s].owner == Some(id))
            .max_by_key(|&(_, s)| self.segments[s].cursor.abs_diff(from));
        let Some((victim, old)) = victim else { return };
        self.disown(old, victim);
        self.segments[seg].owner = Some(victim);
        if let Some(c) = self.conns.get_mut(&victim) {
            c.segment = Some(seg);
            c.redirected = true;
        }
    }

    /// The segment holding the first remaining byte at or after `at`, else the first of all.
    fn next_at(&self, at: u64, keep: impl Fn(&Segment) -> bool) -> Option<usize> {
        let open = || self.segments.iter().enumerate().filter(|(_, s)| s.remaining() > 0 && keep(s));
        open()
            .filter(|(_, s)| s.end > at)
            .min_by_key(|(_, s)| s.cursor.max(at))
            .or_else(|| open().min_by_key(|(_, s)| s.cursor))
            .map(|(i, _)| i)
    }

    /// While streaming, free work nearest the reader goes first.
    pub(super) fn take_focused(&mut self, id: ConnId) -> Option<usize> {
        let i = self.next_at(self.focus?, |s| s.owner.is_none())?;
        self.segments[i].owner = Some(id);
        Some(i)
    }
}
