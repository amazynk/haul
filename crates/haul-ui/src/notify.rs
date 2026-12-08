//! Desktop notifications through the platform, for news that arrives while Haul isn't in front.
//! Clicking one or its buttons comes back as a [`Reply`]; files open right away, the rest goes
//! to the handler set with [`on_reply`] on the UI thread.

#[cfg(all(unix, not(target_vendor = "apple")))]
#[path = "notify/linux.rs"]
mod platform;
#[cfg(target_vendor = "apple")]
#[path = "notify/macos.rs"]
mod platform;
#[cfg(windows)]
#[path = "notify/windows.rs"]
mod platform;

use std::{
    cell::RefCell,
    path::PathBuf,
    sync::{OnceLock, mpsc},
    thread,
};

use haul_types::TaskId;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Note {
    pub title: String,
    pub body: String,
    /// What clicking the notification itself does.
    pub default: Option<Reply>,
    /// Buttons, where the platform has them.
    pub actions: Vec<(String, Reply)>,
    /// Where the platform can ([`coalesces`]), a later note in the same slot replaces this one,
    /// and slots sharing the part before a `:` stack together.
    pub slot: String,
    /// Arrives with the system's notification sound, where the platform has one.
    pub sound: bool,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) enum Reply {
    Open(PathBuf),
    /// Opens the folder holding it.
    Reveal(PathBuf),
    /// Shows the main window with this download selected.
    Show(TaskId),
    /// Downloads these links.
    Add(Vec<String>),
    /// Shows the main window on a playlist's videos (by group).
    Playlist(u64),
    /// Shows the main window on what arrived lately.
    Recent,
}

static SENDER: OnceLock<Option<mpsc::Sender<Note>>> = OnceLock::new();

type Handler = Box<dyn Fn(Reply)>;

thread_local! {
    static HANDLER: RefCell<Option<Handler>> = const { RefCell::new(None) };
}

/// Whether notifications can carry buttons that come back to Haul (not only open files).
pub(crate) fn supports_replies() -> bool {
    #[cfg(target_os = "macos")]
    {
        haul_native::notifications::available()
    }
    #[cfg(not(target_os = "macos"))]
    {
        platform::REPLIES
    }
}

/// Whether this build has an identity the desktop takes notifications from. A Mac build run
/// outside its app bundle has none in Notification Center.
fn known_to_desktop() -> bool {
    #[cfg(target_os = "macos")]
    {
        haul_native::notifications::available()
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// Whether news that arrives while the window isn't in front goes to [`show`]; otherwise it
/// stays in the window as a toast. A background run's news goes to `show`, which drops it.
pub(crate) fn available() -> bool {
    crate::in_background() || known_to_desktop()
}

/// Whether a note replaces the delivered one in its slot, so several downloads finishing can be
/// told as one notification that is kept up to date.
pub(crate) fn coalesces() -> bool {
    cfg!(target_os = "macos") && known_to_desktop()
}

/// Takes delivered notifications away, where the platform can: the user is looking at Haul.
pub(crate) fn clear() {
    #[cfg(target_os = "macos")]
    haul_native::notifications::clear();
}

/// Shows `note`; the platform connection starts on first use, off the UI thread. Background runs
/// (screenshots, automation) show nothing: their windows are off-screen and so is their news.
pub(crate) fn show(note: Note) {
    if crate::in_background() || !known_to_desktop() {
        return;
    }
    tracing::debug!(slot = %note.slot, sound = note.sound, "desktop notification");
    let sender = SENDER.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        thread::Builder::new().name("haul-notify".into()).spawn(move || platform::run(&rx, reply)).ok()?;
        Some(tx)
    });
    if let Some(sender) = sender {
        let _ = sender.send(note);
    }
}

/// Where [`Reply::Show`] and [`Reply::Add`] go; call on the UI thread.
pub(crate) fn on_reply(f: impl Fn(Reply) + 'static) {
    HANDLER.with(|h| *h.borrow_mut() = Some(Box::new(f)));
    #[cfg(target_os = "macos")]
    haul_native::notifications::install(|value| {
        if let Ok(action) = serde_json::from_str(&value) {
            reply(action);
        }
    });
}

/// Called by the platform from its own thread.
fn reply(reply: Reply) {
    match reply {
        Reply::Open(path) => crate::main_window::open_external(path),
        Reply::Reveal(path) => crate::main_window::reveal_path(&path),
        other => {
            let _ = slint::invoke_from_event_loop(move || {
                HANDLER.with(|h| {
                    if let Some(f) = &*h.borrow() {
                        f(other);
                    }
                });
            });
        }
    }
}
