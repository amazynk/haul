//! Turns a [`Snapshot`] into what the mini-mode surfaces show.

use std::rc::Rc;

use chrono::{DateTime, TimeZone};
use haul_ipc::{Kind, Snapshot, State, TaskView, Until};
use haul_types::Rate;
use haul_ui_markup::tray::{MiniItem, MiniSeg, MiniTotals};
use slint::{ModelRc, VecModel};

use super::settings::{LimitPreset, MiniModeSettings, PauseUntil};
pub(super) use crate::speed::half_link;
use crate::{
    i18n::{tr, trn},
    main_window::format::fixed,
};

/// Lane indices understood by the markup's `Lane.colour`.
pub(super) const IDLE: i32 = -1;
pub(super) const TORRENT: i32 = -2;
const FINISHED: i32 = -3;

/// Which "Pause until" chip produced the host's condition, so that chip shows as active.
#[derive(Debug, Clone, Default)]
pub(super) struct Local {
    pub until: Option<(PauseUntil, Until)>,
}

pub(super) struct View {
    pub items: Vec<MiniItem>,
    pub totals: MiniTotals,
    /// Every running task's rate, summed.
    pub total: Rate,
}

pub(super) fn build<Tz: TimeZone>(
    snapshot: &Snapshot,
    settings: &MiniModeSettings,
    local: &Local,
    now: &DateTime<Tz>,
) -> View
where
    Tz::Offset: std::fmt::Display,
{
    let mut relevant: Vec<&TaskView> = snapshot.tasks.iter().filter(|t| rank(&t.state).is_some()).collect();
    relevant.sort_by_key(|t| rank(&t.state));
    let shown = relevant.len().min(settings.listed());
    let items = relevant[..shown].iter().enumerate().map(|(i, t)| item(t, i)).collect();

    let running: Vec<&TaskView> = relevant.iter().copied().filter(|t| is_running(&t.state)).collect();
    let total = Rate(running.iter().map(|t| t.rate.0).sum());
    let paused = running.is_empty() && relevant.iter().any(|t| t.state == State::Paused);
    let totals = &snapshot.totals;
    let label = if let Some(until) = totals.paused_until {
        tr!("paused until {}", until_text(until, now))
    } else if !running.is_empty() {
        trn!("{n} downloading", "{n} downloading", running.len())
    } else if paused {
        tr!("paused")
    } else if relevant.is_empty() {
        tr!("idle")
    } else {
        trn!("{n} queued", "{n} queued", relevant.len())
    };
    let eta = running
        .iter()
        .filter_map(|t| seconds_left(t))
        .max()
        .map_or_else(String::new, |s| tr!("done in {}", duration(s)));

    let (finish_day, finish_hour, finish_minute) = crate::clock::picker_start(now, totals.finish_by);
    let half = half_link(totals.link_capacity);
    let mini = MiniTotals {
        speed: if running.is_empty() { "—".into() } else { rate(total).into() },
        label: label.into(),
        eta: eta.into(),
        hidden: i32::try_from(relevant.len() - shown).unwrap_or(i32::MAX),
        paused: paused || totals.paused_until.is_some(),
        limit: totals.limit.map_or_else(|| tr!("no limit"), rate).into(),
        limit_index: limit_index(totals.limit, half),
        until_index: totals.paused_until.map_or(-1, |u| active_until(u, local)),
        sleep_when_done: totals.sleep_when_done,
        sleep_unavailable: totals.sleep_unavailable,
        half_link: half.is_some(),
        finish: totals.finish_by.map_or_default(|t| crate::clock::describe(now, t)).into(),
        finish_day,
        finish_hour,
        finish_minute,
    };
    View { items, totals: mini, total }
}

/// Running first, then waiting, then stopped; finished tasks aren't listed.
fn rank(state: &State) -> Option<u8> {
    match state {
        State::Running | State::Probing | State::Throttled(_) => Some(0),
        State::Queued => Some(1),
        State::Paused => Some(2),
        State::Failed(_) => Some(3),
        State::Done => None,
    }
}

fn is_running(state: &State) -> bool {
    rank(state) == Some(0)
}

fn item(task: &TaskView, index: usize) -> MiniItem {
    let running = is_running(&task.state);
    let torrent = task.kind == Kind::Torrent;
    let lane = if !running {
        IDLE
    } else if torrent {
        TORRENT
    } else {
        i32::try_from(index).unwrap_or_default()
    };
    let fraction = task.fraction().unwrap_or_default();
    let shown_rate = match &task.state {
        State::Paused => tr!("paused"),
        State::Queued => tr!("queued"),
        State::Failed(_) => tr!("failed"),
        State::Probing => tr!("starting"),
        _ if torrent => format!("↓{}", rate(task.rate)),
        _ => rate(task.rate),
    };
    MiniItem {
        name: task.display_name().into(),
        rate: shown_rate.into(),
        fraction,
        lane,
        torrent,
        paused: !running,
        warn: matches!(task.state, State::Throttled(_)),
        segs: ModelRc::from(Rc::new(VecModel::from(segments(task, running, lane, fraction)))),
    }
}

#[expect(clippy::cast_precision_loss, clippy::cast_possible_truncation, reason = "display only")]
fn segments(task: &TaskView, running: bool, lane: i32, fraction: f32) -> Vec<MiniSeg> {
    let whole = || vec![MiniSeg { start: 0.0, width: fraction, lane }];
    let Some(size) = task.size.filter(|&s| s > 0) else { return whole() };
    if task.kind == Kind::Torrent || task.lanes.is_empty() {
        return whole();
    }
    let at = |b: u64| (b as f64 / size as f64) as f32;
    task.lanes
        .iter()
        .filter(|l| l.cursor > l.start)
        .map(|l| MiniSeg {
            start: at(l.start),
            width: at(l.cursor - l.start),
            lane: match l.conn {
                Some(c) if running => i32::try_from(c % 8).unwrap_or_default(),
                _ if l.cursor >= l.end => FINISHED,
                _ => IDLE,
            },
        })
        .collect()
}

fn seconds_left(task: &TaskView) -> Option<u64> {
    let left = task.size?.saturating_sub(task.done);
    (task.rate.0 > 0).then(|| left.div_ceil(task.rate.0))
}

/// The chip behind the host's condition: the one that sent it, else the one that matches.
fn active_until(until: Until, local: &Local) -> i32 {
    let chip = match (local.until, until) {
        (Some((chip, sent)), _) if sent == until => Some(chip),
        (_, Until::AcPower) => Some(PauseUntil::AcPower),
        (_, Until::Unmetered) => Some(PauseUntil::TrustedWifi),
        (_, Until::Restart) => Some(PauseUntil::NextRestart),
        (_, Until::Time(_)) => None,
    };
    chip.map_or(-1, until_index)
}

fn until_text<Tz: TimeZone>(until: Until, now: &DateTime<Tz>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    match until {
        Until::Time(t) => crate::clock::describe(now, t),
        Until::AcPower => tr!("plugged in"),
        Until::Unmetered => tr!("trusted Wi-Fi"),
        Until::Restart => tr!("next restart"),
    }
}

fn limit_index(limit: Option<Rate>, half_link: Option<Rate>) -> i32 {
    let found = LimitPreset::ALL.iter().position(|p| match p {
        LimitPreset::Off => limit.is_none(),
        LimitPreset::HalfLink => limit.is_some() && limit == half_link,
        LimitPreset::Fixed(r) => limit == Some(*r),
    });
    found.and_then(|i| i32::try_from(i).ok()).unwrap_or(-1)
}

fn until_index(until: PauseUntil) -> i32 {
    PauseUntil::ALL.iter().position(|&u| u == until).and_then(|i| i32::try_from(i).ok()).unwrap_or(-1)
}

/// "61 MB/s", "6.1 MB/s", "420 kB/s": shorter than `Rate`'s `Display`.
#[expect(clippy::cast_precision_loss, reason = "display only")]
pub(super) fn rate(r: Rate) -> String {
    let mb = r.0 as f64 / 1e6;
    if r.0 == 0 {
        "0 B/s".into()
    } else if mb >= 10.0 {
        format!("{} MB/s", fixed(mb, 0))
    } else if mb >= 1.0 {
        format!("{} MB/s", fixed(mb, 1))
    } else {
        format!("{} kB/s", fixed((r.0 as f64 / 1e3).max(1.0), 0))
    }
}

fn duration(secs: u64) -> String {
    match secs {
        0..60 => tr!("{} s", secs),
        60..3600 => tr!("{} min", secs.div_ceil(60)),
        _ => tr!("{} h", fixed(f64::from(u32::try_from(secs).unwrap_or(u32::MAX)) / 3600.0, 1)),
    }
}

/// Splits the offered "Pause until" choices into rows that fit the popover.
pub(super) fn until_rows(until: &[PauseUntil]) -> ModelRc<ModelRc<i32>> {
    const ROW: usize = 302;
    // Approximate chip width at 12 px: the markup has no wrapping layout.
    let width = |u: &PauseUntil| u.label().chars().count() * 7 + 22;
    let mut rows: Vec<Vec<i32>> = Vec::new();
    let mut used = ROW;
    for u in until {
        let w = width(u);
        if used + 6 + w > ROW {
            rows.push(Vec::new());
            used = w;
        } else {
            used += 6 + w;
        }
        if let Some(row) = rows.last_mut() {
            row.push(until_index(*u));
        }
    }
    let rows: Vec<ModelRc<i32>> =
        rows.into_iter().map(|r| ModelRc::from(Rc::new(VecModel::from(r)))).collect();
    ModelRc::from(Rc::new(VecModel::from(rows)))
}

#[cfg(test)]
mod tests {
    use chrono::Local as Clock;
    use haul_ipc::{Lane, Totals};
    use haul_types::TaskId;
    use slint::Model;

    use super::*;

    fn task(id: u64, state: State, rate: u64) -> TaskView {
        TaskView {
            id: TaskId(id),
            url: format!("https://example.com/{id}.iso"),
            name: None,
            kind: Kind::Http,
            state,
            size: Some(1000),
            done: 500,
            rate: Rate(rate),
            connections: 2,
            lanes: vec![
                Lane { start: 0, cursor: 300, end: 500, conn: Some(0), rate: haul_types::Rate(0) },
                Lane { start: 500, cursor: 700, end: 1000, conn: Some(9), rate: haul_types::Rate(0) },
            ],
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

    #[test]
    fn running_first_done_hidden() {
        let snap = Snapshot {
            tasks: vec![
                task(1, State::Paused, 0),
                task(2, State::Done, 0),
                task(3, State::Running, 100),
                task(4, State::Queued, 0),
                task(5, State::Running, 50),
            ],
            totals: Totals::default(),
        };
        let v = build(&snap, &MiniModeSettings::default(), &Local::default(), &Clock::now());
        let names: Vec<_> = v.items.iter().map(|i| i.name.to_string()).collect();
        assert_eq!(names, ["3.iso", "5.iso", "4.iso"]);
        assert_eq!(v.totals.hidden, 1);
        assert_eq!(v.total, Rate(150));
        assert_eq!(v.totals.label, "2 downloading");
        assert_eq!(v.totals.eta, "done in 10 s");
        assert!(!v.totals.paused);
        assert_eq!(v.totals.limit_index, 0);
    }

    #[test]
    fn paused_until_comes_from_the_host() {
        // A fixed afternoon: from 23:00 on, the next 23:00 reads "23:00 tomorrow".
        let zone = chrono::FixedOffset::east_opt(3600).unwrap();
        let now = zone.with_ymd_and_hms(2026, 3, 4, 15, 0, 0).unwrap();
        let at = crate::clock::next(&now, 23, 0).unwrap();
        let mut snap = Snapshot { tasks: vec![task(1, State::Paused, 0)], totals: Totals::default() };
        snap.totals.paused_until = Some(Until::Time(at));
        let local = Local { until: Some((PauseUntil::Tonight, Until::Time(at))) };
        let v = build(&snap, &MiniModeSettings::default(), &local, &now);
        assert!(v.totals.paused);
        assert_eq!(v.totals.until_index, 1);
        assert_eq!(v.totals.label, "paused until 23:00");
        assert_eq!(v.items[0].lane, IDLE);

        snap.totals.paused_until = Some(Until::AcPower);
        let v = build(&snap, &MiniModeSettings::default(), &Local::default(), &now);
        assert_eq!(v.totals.until_index, 4);
        snap.totals.paused_until = None;
        let v = build(&snap, &MiniModeSettings::default(), &local, &now);
        assert_eq!(v.totals.until_index, -1);
    }

    #[test]
    fn half_link_needs_a_capacity() {
        let mut snap = Snapshot::default();
        let v = build(&snap, &MiniModeSettings::default(), &Local::default(), &Clock::now());
        assert!(!v.totals.half_link);
        snap.totals.link_capacity = Some(Rate(100));
        snap.totals.limit = Some(Rate(50));
        let v = build(&snap, &MiniModeSettings::default(), &Local::default(), &Clock::now());
        assert!(v.totals.half_link);
        assert_eq!(v.totals.limit_index, 1);
    }

    #[test]
    fn segments_follow_connections() {
        let segs = segments(&task(1, State::Running, 1), true, 0, 0.5);
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[1].lane, 1);
        assert!((segs[1].start - 0.5).abs() < 1e-6 && (segs[1].width - 0.2).abs() < 1e-6);
    }

    #[test]
    fn formats() {
        assert_eq!(rate(Rate(61_400_000)), "61 MB/s");
        assert_eq!(rate(Rate(6_140_000)), "6.1 MB/s");
        assert_eq!(rate(Rate(420_000)), "420 kB/s");
        assert_eq!(duration(59), "59 s");
        assert_eq!(duration(61), "2 min");
        assert_eq!(duration(5400), "1.5 h");
    }

    #[test]
    fn until_rows_wrap() {
        let rows = until_rows(&PauseUntil::ALL);
        let rows: Vec<Vec<i32>> = rows.iter().map(|r| r.iter().collect()).collect();
        assert_eq!(rows.concat(), [0, 1, 2, 3, 4, 5]);
        assert!(rows.len() >= 2);
    }

    #[test]
    fn limit_presets_match() {
        assert_eq!(limit_index(Some(Rate(2_000_000)), None), 3);
        assert_eq!(limit_index(Some(Rate(5)), Some(Rate(5))), 1);
        assert_eq!(limit_index(Some(Rate(7)), None), -1);
    }
}
