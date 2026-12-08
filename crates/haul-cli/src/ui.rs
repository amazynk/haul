use std::time::{Duration, Instant};

use haul_engine::{Outcome, Progress, Throttle, scheduler::SegmentView, speedtest::SpeedProgress};
use haul_types::Rate;
use indicatif::{HumanBytes, HumanDuration, ProgressBar, ProgressStyle};
use tokio::sync::watch;

const MAP_WIDTH: usize = 32;

pub(crate) async fn show_progress(mut rx: watch::Receiver<Progress>) {
    let bar = ProgressBar::new(0).with_style(style("{msg}"));
    while rx.changed().await.is_ok() {
        let p = rx.borrow_and_update().clone();
        let eta = p.size.zip(Some(p.rate.0).filter(|&r| r > 0)).map(|(size, rate)| {
            HumanDuration(Duration::from_secs(size.saturating_sub(p.done) / rate)).to_string()
        });
        let total = p.size.map_or_else(|| "?".to_owned(), |s| HumanBytes(s).to_string());
        bar.set_message(format!(
            "{} {} / {total}  {}  {} conn{}  {}{}",
            segment_map(&p.segments, p.size),
            HumanBytes(p.done),
            p.rate,
            p.connections,
            if p.connections == 1 { "" } else { "s" },
            eta.map_or_else(String::new, |e| format!("ETA {e}")),
            p.throttle.map_or_else(String::new, |t| format!("  ⚠ {}", throttle(&t))),
        ));
    }
    bar.finish_and_clear();
}

pub(crate) async fn show_speed(mut rx: watch::Receiver<SpeedProgress>) {
    let bar = ProgressBar::new_spinner().with_style(style("{spinner} {msg}"));
    bar.enable_steady_tick(Duration::from_millis(100));
    while rx.changed().await.is_ok() {
        let p = *rx.borrow_and_update();
        bar.set_message(format!("{:?}: {} on {} connection(s)", p.phase, bits(p.rate), p.connections));
    }
    bar.finish_and_clear();
}

pub(crate) fn summary(o: &Outcome) {
    let avg = Rate::measured(o.bytes, o.elapsed);
    let place = o.path.as_ref().map_or_else(|| "discarded".to_owned(), |p| p.display().to_string());
    let resumed = if o.resumed > 0 { format!(", resumed {}", HumanBytes(o.resumed)) } else { String::new() };
    let connections = if o.peak_connections == 1 { "connection" } else { "connections" };
    println!(
        "{place}  {} in {:.1}s ({avg}, peak {} {connections}{resumed})",
        HumanBytes(o.bytes),
        o.elapsed.as_secs_f64(),
        o.peak_connections
    );
    if let Some(sum) = &o.verified {
        println!("verified {}", sum.algo.name());
    }
    if let Some(t) = &o.throttle {
        println!("note: {}", throttle(t));
    }
}

/// What the server's pushback means for this download, in a few words.
fn throttle(t: &Throttle) -> String {
    let what = match t.cap {
        Some(cap) => format!("server allows {cap} connection{}", if cap == 1 { "" } else { "s" }),
        None => "server is rate limiting".to_owned(),
    };
    let waiting = t.resume_at.map_or_else(String::new, |at| {
        format!(", retrying in {}s", at.saturating_duration_since(Instant::now()).as_secs_f64().ceil())
    });
    format!("{what} (HTTP {}, {}×){waiting}", t.status, t.hits)
}

/// Link speeds are quoted in bits.
pub(crate) fn bits(rate: Rate) -> String {
    let mbit = rate.0 * 8 / 1_000_000;
    if mbit >= 1000 {
        format!("{}.{} Gbit/s", mbit / 1000, mbit % 1000 / 100)
    } else {
        format!("{mbit} Mbit/s")
    }
}

/// One character per slice of the file: done, in flight, or waiting.
fn segment_map(segments: &[SegmentView], size: Option<u64>) -> String {
    let Some(size) = size.filter(|&s| s > 0 && !segments.is_empty()) else { return String::new() };
    let mut map = String::with_capacity(MAP_WIDTH * 3);
    for cell in 0..MAP_WIDTH as u64 {
        let at = size * cell / MAP_WIDTH as u64 + size / (2 * MAP_WIDTH as u64);
        let glyph = match segments.iter().find(|s| s.start <= at && at < s.end) {
            Some(s) if at < s.cursor => '█',
            Some(s) if s.owner.is_some() => '▒',
            Some(_) => '░',
            None => '█',
        };
        map.push(glyph);
    }
    map
}

fn style(template: &str) -> ProgressStyle {
    ProgressStyle::with_template(template).unwrap_or_else(|_| ProgressStyle::default_spinner())
}
