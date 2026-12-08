use std::{io, sync::mpsc, thread};

use starship_battery::{Manager, State};

use crate::{Inhibitor, Metered, PowerSource, run};

/// No battery means mains power; any discharging battery means we're on battery.
pub(crate) fn power_source() -> PowerSource {
    let Ok(batteries) = Manager::new().and_then(|m| m.batteries()) else { return PowerSource::Unknown };
    let states: Vec<State> = batteries.filter_map(Result::ok).map(|b| b.state()).collect();
    if states.is_empty() {
        PowerSource::Ac
    } else if states.iter().any(|s| matches!(s, State::Discharging | State::Empty)) {
        PowerSource::Battery
    } else if states.iter().any(|s| matches!(s, State::Charging | State::Full | State::Paused)) {
        PowerSource::Ac
    } else {
        PowerSource::Unknown
    }
}

/// Needs the Windows Runtime connection cost API; no safe crate exposes it yet.
pub(crate) fn metered() -> Metered {
    Metered::Unknown
}

/// Hibernates instead when hibernation is enabled: `SetSuspendState`'s first argument is ignored then.
pub(crate) fn sleep() -> io::Result<()> {
    run("rundll32.exe", &["powrprof.dll,SetSuspendState", "0,1,0"])
}

/// The execution state belongs to a thread, so one thread holds it until the guard drops.
pub(crate) fn keep_awake(reason: &str) -> io::Result<Inhibitor> {
    let (release, released) = mpsc::channel::<()>();
    let (ready, started) = mpsc::channel();
    let reason = reason.to_owned();
    thread::Builder::new().name("haul-keep-awake".into()).spawn(move || {
        match keepawake::Builder::default().idle(true).reason(reason).app_name("Haul").create() {
            Ok(guard) => {
                let _ = ready.send(Ok(()));
                // Returns once the inhibitor's sender is dropped.
                let _ = released.recv();
                drop(guard);
            }
            Err(e) => {
                let _ = ready.send(Err(io::Error::other(e.to_string())));
            }
        }
    })?;
    started.recv().map_err(io::Error::other)??;
    Ok(Inhibitor::new(release))
}

/// Time since the last keyboard or mouse input, from the OS (`system-idle-time` wraps the
/// unsafe calls).
pub(crate) fn idle_time() -> Option<std::time::Duration> {
    system_idle_time::get_idle_time()
        .inspect_err(|e| tracing::debug!(error = %e, "could not read the idle time"))
        .ok()
}
