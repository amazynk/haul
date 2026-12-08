//! Background handoff from Haul's UI to the Zynk desktop app ("Send with Zynk…" and
//! "Share link with Zynk…"), with immediate feedback when Zynk has to start or isn't installed.

use std::{path::PathBuf, sync::mpsc, time::Duration};

use haul_ui_markup::main::Tone;
use haul_zynk::{Mode, Unavailable};

use crate::{
    i18n::tr,
    main_window::toast::{Action, Toast},
};

/// How long the worker waits for a Wayland activation token before handing off without one.
const TOKEN_WAIT: Duration = Duration::from_millis(500);

/// Hands `paths` (files or folders) to the Zynk desktop app on a worker thread, posting toasts
/// back onto the UI thread if Zynk needs to start, isn't installed, or reports an error.
/// On Linux Wayland, `activation_rx` carries the requested `XDG_ACTIVATION_TOKEN`.
pub(crate) fn hand_over(mode: Mode, paths: Vec<PathBuf>, activation_rx: Option<mpsc::Receiver<String>>) {
    if paths.is_empty() {
        return;
    }
    let _ = std::thread::Builder::new().name("haul-zynk".into()).spawn(move || {
        match haul_zynk::available(mode) {
            Err(Unavailable::NotFound) => {
                post_toast(Toast {
                    text: tr!("Zynk isn't installed — get it to send files and share links."),
                    tone: Tone::Normal,
                    actions: vec![(tr!("Get Zynk"), Action::OpenUrl(haul_zynk::DOWNLOAD_URL.into()))],
                });
                return;
            }
            #[cfg(windows)]
            Err(Unavailable::OldWindows) => {
                post_toast(Toast {
                    text: tr!("Sending with Zynk needs Windows 10 version 2004 or newer."),
                    tone: Tone::Bad,
                    actions: Vec::new(),
                });
                return;
            }
            Ok(()) => {}
        }
        let existing: Vec<PathBuf> = paths.into_iter().filter(|p| p.exists()).collect();
        if existing.is_empty() {
            post_toast(Toast {
                text: tr!("That file is no longer on disk."),
                tone: Tone::Bad,
                actions: Vec::new(),
            });
            return;
        }
        if !haul_zynk::running() {
            post_toast(Toast::note(tr!("Opening Zynk…")));
        }
        let token = activation_rx.and_then(|rx| rx.recv_timeout(TOKEN_WAIT).ok());
        if let Err(e) = haul_zynk::hand_over(mode, &existing, token.as_deref()) {
            post_toast(Toast {
                text: tr!("Couldn't hand off to Zynk · {}", e),
                tone: Tone::Bad,
                actions: Vec::new(),
            });
        }
    });
}

fn post_toast(toast: Toast) {
    let _ = slint::invoke_from_event_loop(move || {
        crate::app::push_toast(toast);
    });
}
