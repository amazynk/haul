use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use haul_ipc::Until;
use haul_platform::{Metered, PowerSource, System};
use tokio::{sync::mpsc, task::AbortHandle};

use crate::runner::Event;

/// Whether a condition holds now; `None` when the OS can't tell.
fn holds(until: Until, system: &dyn System) -> Option<bool> {
    match until {
        Until::Time(at) => Some(unix_now() >= at),
        Until::AcPower => match system.power_source() {
            PowerSource::Ac => Some(true),
            PowerSource::Battery => Some(false),
            PowerSource::Unknown => None,
        },
        Until::Unmetered => match system.metered() {
            Metered::No => Some(true),
            Metered::Yes => Some(false),
            Metered::Unknown => None,
        },
        Until::Restart => Some(false),
    }
}

/// Checks `until` every `every` and reports once it holds. A condition the OS can't determine
/// never counts as met: the pause lasts until it can be, or until the user resumes.
pub(crate) fn watch(
    until: Until,
    system: Arc<dyn System>,
    every: Duration,
    events: mpsc::UnboundedSender<Event>,
) -> Option<AbortHandle> {
    if until == Until::Restart {
        return None;
    }
    let task = tokio::spawn(async move {
        let mut warned = false;
        loop {
            let sys = Arc::clone(&system);
            match tokio::task::spawn_blocking(move || holds(until, &*sys)).await {
                Ok(Some(true)) => break,
                Ok(None) if !warned => {
                    warned = true;
                    tracing::warn!(
                        ?until,
                        "can't tell whether this holds; staying paused until it can be told or the user resumes"
                    );
                }
                _ => {}
            }
            tokio::time::sleep(every).await;
        }
        let _ = events.send(Event::UntilMet(until));
    });
    Some(task.abort_handle())
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub(crate) fn unix_now_f64() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}
