use std::{io, sync::Arc, time::Duration};

use haul_platform::{Inhibitor, System};
use tokio::{sync::mpsc, task::AbortHandle};

use crate::runner::Event;

/// Keeps the machine awake while downloading, and puts it to sleep when asked once all is done.
#[derive(Debug)]
pub(crate) struct Power {
    system: Arc<dyn System>,
    events: mpsc::UnboundedSender<Event>,
    grace: Duration,
    inhibitor: Option<Inhibitor>,
    acquiring: bool,
    sleep_timer: Option<AbortHandle>,
    /// The system can sleep here (not a Flatpak without logind).
    can_sleep: bool,
}

impl Power {
    pub(crate) fn new(
        system: Arc<dyn System>,
        events: mpsc::UnboundedSender<Event>,
        grace: Duration,
    ) -> Self {
        let can_sleep = system.can_sleep();
        Self { system, events, grace, inhibitor: None, acquiring: false, sleep_timer: None, can_sleep }
    }

    /// Whether "Sleep when done" can work; it's refused and hidden otherwise.
    pub(crate) fn can_sleep(&self) -> bool {
        self.can_sleep
    }

    /// Holds or releases the keep-awake lock. Taking it blocks, so it's done off the host's task.
    pub(crate) fn keep_awake(&mut self, wanted: bool) {
        if !wanted {
            self.inhibitor = None;
            return;
        }
        if self.inhibitor.is_some() || self.acquiring {
            return;
        }
        self.acquiring = true;
        let (system, events) = (Arc::clone(&self.system), self.events.clone());
        tokio::task::spawn_blocking(move || {
            let _ = events.send(Event::Inhibitor(system.keep_awake("Downloading files")));
        });
    }

    /// A requested lock arrived; it's kept only if still `wanted`.
    pub(crate) fn acquired(&mut self, result: io::Result<Inhibitor>, wanted: bool) {
        self.acquiring = false;
        match result {
            Ok(inhibitor) if wanted => self.inhibitor = Some(inhibitor),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "could not keep the computer awake"),
        }
    }

    /// Starts the countdown to sleep while `due`, cancels it otherwise.
    pub(crate) fn sleep_when(&mut self, due: bool) {
        if !due {
            if let Some(timer) = self.sleep_timer.take() {
                timer.abort();
            }
            return;
        }
        if self.sleep_timer.is_some() {
            return;
        }
        let (grace, events) = (self.grace, self.events.clone());
        let timer = tokio::spawn(async move {
            tokio::time::sleep(grace).await;
            let _ = events.send(Event::SleepDue);
        });
        self.sleep_timer = Some(timer.abort_handle());
    }

    /// The grace period passed with the queue still empty.
    pub(crate) fn sleep_now(&mut self) {
        self.sleep_timer = None;
        let system = Arc::clone(&self.system);
        tokio::task::spawn_blocking(move || {
            if let Err(e) = system.sleep() {
                tracing::warn!(error = %e, "could not put the computer to sleep");
            }
        });
    }

    pub(crate) fn close(&mut self) {
        self.sleep_when(false);
        self.inhibitor = None;
    }
}
