//! Rate history kept on the UI side: per-task samples and per-lane rates.

use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};

use haul_ipc::{Snapshot, TaskView};
use haul_types::TaskId;

/// Seconds of per-task history; also the detail graph's span.
pub(super) const SAMPLES: usize = 60;
const TICK: Duration = Duration::from_secs(1);

#[derive(Debug, Default)]
pub(super) struct History {
    tasks: HashMap<TaskId, TaskHistory>,
}

#[derive(Debug)]
struct TaskHistory {
    samples: VecDeque<u64>,
    next_at: Instant,
    last_rate: u64,
    lanes: HashMap<(u32, u64), LaneMeter>,
}

#[derive(Debug, Clone, Copy)]
struct LaneMeter {
    cursor: u64,
    at: Instant,
    rate: f64,
}

impl History {
    /// Folds in a snapshot that arrived at `now`.
    pub(super) fn ingest(&mut self, snap: &Snapshot, now: Instant) {
        self.tasks.retain(|id, _| snap.tasks.iter().any(|t| t.id == *id));
        for task in &snap.tasks {
            self.tasks
                .entry(task.id)
                .or_insert_with(|| TaskHistory {
                    samples: VecDeque::with_capacity(SAMPLES),
                    next_at: now,
                    last_rate: 0,
                    lanes: HashMap::new(),
                })
                .ingest(task, now);
        }
    }

    /// Oldest first, at most [`SAMPLES`].
    pub(super) fn samples(&self, id: TaskId) -> impl Iterator<Item = u64> + '_ {
        self.tasks.get(&id).into_iter().flat_map(|h| h.samples.iter().copied())
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "rates are small and positive"
    )]
    pub(super) fn lane_rate(&self, id: TaskId, conn: u32, start: u64) -> Option<u64> {
        let meter = self.tasks.get(&id)?.lanes.get(&(conn, start))?;
        Some(meter.rate.round() as u64)
    }
}

impl TaskHistory {
    fn ingest(&mut self, task: &TaskView, now: Instant) {
        let rate = task.rate.0;
        if now >= self.next_at {
            let missed = now.duration_since(self.next_at).as_secs();
            // The snapshot didn't change in between, so the gap held the previous rate.
            for _ in 0..missed.min(SAMPLES as u64) {
                self.push(self.last_rate);
            }
            self.push(rate);
            self.next_at += TICK * u32::try_from(missed + 1).unwrap_or(u32::MAX);
        }
        self.last_rate = rate;
        self.meter_lanes(task, now);
    }

    fn push(&mut self, rate: u64) {
        if self.samples.len() == SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(rate);
    }

    #[expect(clippy::cast_precision_loss, reason = "rates are estimates")]
    fn meter_lanes(&mut self, task: &TaskView, now: Instant) {
        let mut next = HashMap::with_capacity(task.lanes.len());
        for lane in &task.lanes {
            let Some(conn) = lane.conn else { continue };
            let key = (conn, lane.start);
            let meter = match self.lanes.get(&key) {
                Some(old) if now > old.at => {
                    let dt = now.duration_since(old.at).as_secs_f64();
                    let instant = lane.cursor.saturating_sub(old.cursor) as f64 / dt;
                    LaneMeter { cursor: lane.cursor, at: now, rate: old.rate * 0.6 + instant * 0.4 }
                }
                Some(old) => *old,
                None => LaneMeter { cursor: lane.cursor, at: now, rate: 0.0 },
            };
            next.insert(key, meter);
        }
        self.lanes = next;
    }
}

#[cfg(test)]
mod tests {
    use haul_ipc::{Kind, Lane, State, Totals};
    use haul_types::Rate;

    use super::*;

    fn task(rate: u64, cursor: u64) -> TaskView {
        TaskView {
            id: TaskId(1),
            url: "https://example.com/a.iso".into(),
            name: None,
            kind: Kind::Http,
            state: State::Running,
            size: Some(1000),
            done: cursor,
            rate: Rate(rate),
            connections: 1,
            lanes: vec![Lane { start: 0, cursor, end: 1000, conn: Some(0), rate: haul_types::Rate(0) }],
            added_at: 0,
            path: None,
            torrent: None,
            protocol: None,
            finished_at: None,
            verified: None,
            retry: None,
            ..Default::default()
        }
    }

    fn snap(rate: u64, cursor: u64) -> Snapshot {
        Snapshot { tasks: vec![task(rate, cursor)], totals: Totals { down: Rate(rate), ..Totals::default() } }
    }

    #[test]
    fn samples_once_per_second_and_fills_gaps() {
        let t0 = Instant::now();
        let mut h = History::default();
        h.ingest(&snap(10, 0), t0);
        h.ingest(&snap(20, 10), t0 + Duration::from_millis(500));
        assert_eq!(h.samples(TaskId(1)).collect::<Vec<_>>(), [10]);
        h.ingest(&snap(30, 40), t0 + Duration::from_millis(3200));
        assert_eq!(h.samples(TaskId(1)).collect::<Vec<_>>(), [10, 20, 20, 30]);
    }

    #[test]
    fn meters_lanes() {
        let t0 = Instant::now();
        let mut h = History::default();
        h.ingest(&snap(100, 0), t0);
        h.ingest(&snap(100, 100), t0 + Duration::from_secs(1));
        assert_eq!(h.lane_rate(TaskId(1), 0, 0), Some(40));
    }

    #[test]
    fn forgets_removed_tasks() {
        let mut h = History::default();
        h.ingest(&snap(1, 0), Instant::now());
        h.ingest(&Snapshot::default(), Instant::now());
        assert_eq!(h.samples(TaskId(1)).count(), 0);
    }
}
