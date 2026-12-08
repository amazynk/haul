//! OS integration: what powers the machine, whether the network is metered, putting the machine
//! to sleep and keeping it awake, login items and desktop integration. Everything here blocks;
//! call it off the async runtime.

#![forbid(unsafe_code)]

pub mod autostart;
pub mod desktop;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
pub mod paths;
#[cfg(any(target_os = "macos", test))]
mod pmset;
pub mod safety;
pub mod sandbox;
pub mod shell;
pub mod trash;
pub mod wake;
#[cfg(windows)]
mod windows;

use std::{fmt, io, process::Command, time::Duration};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerSource {
    /// Mains power, or a machine without a battery.
    Ac,
    Battery,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metered {
    Yes,
    No,
    Unknown,
}

/// Keeps the machine awake until dropped.
pub struct Inhibitor {
    _held: Box<dyn Send + Sync>,
}

impl Inhibitor {
    /// Wraps whatever holds the OS's inhibition; dropping it releases it.
    pub fn new(held: impl Send + Sync + 'static) -> Self {
        Self { _held: Box::new(held) }
    }
}

impl fmt::Debug for Inhibitor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Inhibitor")
    }
}

/// The OS operations Haul needs, behind a trait so tests can use a fake. Every call blocks.
pub trait System: fmt::Debug + Send + Sync {
    fn power_source(&self) -> PowerSource;
    fn metered(&self) -> Metered;
    /// Suspends the machine.
    fn sleep(&self) -> io::Result<()>;
    /// Whether [`System::sleep`] can work at all here; asked once.
    fn can_sleep(&self) -> bool {
        true
    }
    /// Prevents idle sleep while the returned guard lives.
    fn keep_awake(&self, reason: &str) -> io::Result<Inhibitor>;
    /// Wakes the computer from sleep at `at` (Unix seconds) and starts Haul there, replacing
    /// any earlier wake. May ask the user for permission.
    fn schedule_wake(&self, at: u64) -> io::Result<()> {
        let _ = at;
        Err(io::ErrorKind::Unsupported.into())
    }
    /// Undoes [`System::schedule_wake`] for `at`.
    fn cancel_wake(&self, at: u64) -> io::Result<()> {
        let _ = at;
        Err(io::ErrorKind::Unsupported.into())
    }
    /// How long since the user last touched the keyboard or mouse; `None` when the desktop
    /// won't say.
    fn idle_time(&self) -> Option<Duration> {
        None
    }
}

/// The real operating system.
#[derive(Debug, Clone, Copy, Default)]
pub struct Native;

cfg_select! {
    target_os = "linux" => {
        use linux as os;
    }
    target_os = "macos" => {
        use macos as os;
    }
    windows => {
        use windows as os;
    }
    _ => {
        use unsupported as os;
    }
}

impl System for Native {
    fn power_source(&self) -> PowerSource {
        os::power_source()
    }

    fn metered(&self) -> Metered {
        os::metered()
    }

    fn sleep(&self) -> io::Result<()> {
        tracing::info!("putting the computer to sleep");
        os::sleep()
    }

    fn can_sleep(&self) -> bool {
        can_sleep()
    }

    fn keep_awake(&self, reason: &str) -> io::Result<Inhibitor> {
        os::keep_awake(reason)
    }

    fn schedule_wake(&self, at: u64) -> io::Result<()> {
        tracing::info!(at, "arming a wake-up");
        wake::arm(at)
    }

    fn cancel_wake(&self, at: u64) -> io::Result<()> {
        wake::disarm(at)
    }

    fn idle_time(&self) -> Option<Duration> {
        os::idle_time()
    }
}

/// Whether [`Native`]'s [`System::sleep`] can work here. Not in a Flatpak that wasn't given
/// logind on the system bus: no portal suspends the computer, so "Sleep when done" needs the
/// user's `flatpak override --user --system-talk-name=org.freedesktop.login1 com.amazynk.Haul`.
#[cfg(target_os = "linux")]
pub fn can_sleep() -> bool {
    linux::logind_allowed(sandbox::Sandbox::flatpak().as_ref())
}

/// Whether [`Native`]'s [`System::sleep`] can work here.
#[cfg(not(target_os = "linux"))]
pub fn can_sleep() -> bool {
    true
}

/// Runs a command, failing unless it exits successfully.
#[cfg_attr(not(any(unix, windows)), expect(dead_code))]
fn run(program: &str, args: &[&str]) -> io::Result<()> {
    let status = Command::new(program).args(args).status()?;
    if status.success() { Ok(()) } else { Err(io::Error::other(format!("{program} failed: {status}"))) }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod unsupported {
    use std::io;

    use crate::{Inhibitor, Metered, PowerSource};

    pub(crate) fn power_source() -> PowerSource {
        PowerSource::Unknown
    }

    pub(crate) fn metered() -> Metered {
        Metered::Unknown
    }

    pub(crate) fn sleep() -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(crate) fn keep_awake(_reason: &str) -> io::Result<Inhibitor> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(crate) fn idle_time() -> Option<std::time::Duration> {
        None
    }
}
