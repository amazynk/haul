//! Timing checks that hold on a busy machine. A limit written for a quiet machine is stretched by
//! how oversubscribed the machine is (the load average over the CPUs, where the OS says) and by
//! the time this process wasn't run at all (a thread that wakes every 5 ms adds up how late it
//! wakes). On a quiet machine a check stays as strict as it's written; under load it allows only
//! the delay the load explains.

use std::{
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

const TICK: Duration = Duration::from_millis(5);
/// Lateness below this is timer slack, not load.
const SLACK: Duration = Duration::from_millis(1);

/// Watches how busy the machine is while a test runs. Stops watching when dropped.
#[derive(Debug)]
pub struct Load {
    stalled_us: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    /// The highest stretch seen, from the start.
    peak: Mutex<f64>,
}

impl Load {
    /// Starts watching.
    pub fn watch() -> Self {
        let (stalled_us, stop) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicBool::new(false)));
        let (stalled, stopped) = (Arc::clone(&stalled_us), Arc::clone(&stop));
        let spawned = std::thread::Builder::new().name("load-watch".into()).spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                let asleep = Instant::now();
                std::thread::sleep(TICK);
                let late = asleep.elapsed().saturating_sub(TICK + SLACK);
                let micros = u64::try_from(late.as_micros()).unwrap_or(u64::MAX);
                stalled.fetch_add(micros, Ordering::Relaxed);
            }
        });
        if spawned.is_err() {
            // No thread, no stalls counted: the checks stay as written.
            stop.store(true, Ordering::Relaxed);
        }
        Self { stalled_us, stop, peak: Mutex::new(busy()) }
    }

    /// How many times over the machine is busy, at least 1: the most seen since watching began.
    pub fn stretch(&self) -> f64 {
        let mut peak = self.peak.lock().unwrap_or_else(PoisonError::into_inner);
        *peak = peak.max(busy());
        *peak
    }

    /// Time this process wasn't run at all since watching began.
    pub fn stalled(&self) -> Duration {
        Duration::from_micros(self.stalled_us.load(Ordering::Relaxed))
    }

    /// `limit`, written for a quiet machine, as the load allows it now.
    pub fn allow(&self, limit: Duration) -> Duration {
        limit.mul_f64(self.stretch()) + self.stalled()
    }

    /// A rate floor written for a quiet machine, as the load allows it now.
    pub fn floor(&self, rate: f64) -> f64 {
        rate / self.stretch()
    }
}

impl Drop for Load {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Runnable threads per CPU over the last minute, at least 1; 1 where the OS doesn't say.
fn busy() -> f64 {
    let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    #[expect(clippy::cast_precision_loss, reason = "a CPU count")]
    let cpus = cpus as f64;
    load_average().map_or(1.0, |load| (load / cpus).max(1.0))
}

#[cfg(target_os = "linux")]
fn load_average() -> Option<f64> {
    let text = std::fs::read_to_string("/proc/loadavg").ok()?;
    text.split_whitespace().next()?.parse().ok()
}

#[cfg(not(target_os = "linux"))]
fn load_average() -> Option<f64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_tighter_than_written() {
        let load = Load::watch();
        std::thread::sleep(Duration::from_millis(30));
        assert!(load.stretch() >= 1.0);
        assert!(load.allow(Duration::from_secs(1)) >= Duration::from_secs(1));
        assert!(load.floor(100.0) <= 100.0);
    }
}
