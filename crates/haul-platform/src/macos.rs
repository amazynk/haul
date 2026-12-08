use std::{
    io,
    process::{Child, Command, Stdio},
};

use crate::{Inhibitor, Metered, PowerSource, pmset, run};

pub(crate) fn power_source() -> PowerSource {
    match Command::new("pmset").args(["-g", "batt"]).output() {
        Ok(out) if out.status.success() => pmset::power_source(&String::from_utf8_lossy(&out.stdout)),
        _ => PowerSource::Unknown,
    }
}

/// macOS has no command-line view of "Low Data Mode".
pub(crate) fn metered() -> Metered {
    Metered::Unknown
}

pub(crate) fn sleep() -> io::Result<()> {
    run("pmset", &["sleepnow"])
}

/// `caffeinate -i` holds an idle-sleep assertion; `-w` ends it if we die.
pub(crate) fn keep_awake(_reason: &str) -> io::Result<Inhibitor> {
    let child = Command::new("caffeinate")
        .args(["-i", "-w", &std::process::id().to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(Inhibitor::new(Caffeinate(child)))
}

struct Caffeinate(Child);

impl Drop for Caffeinate {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Time since the last keyboard or mouse input, from the OS (`system-idle-time` wraps the
/// unsafe calls).
pub(crate) fn idle_time() -> Option<std::time::Duration> {
    system_idle_time::get_idle_time()
        .inspect_err(|e| tracing::debug!(error = %e, "could not read the idle time"))
        .ok()
}
