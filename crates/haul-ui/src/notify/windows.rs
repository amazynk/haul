//! Toast notifications. Open and Show in folder are protocol activations of `file:` URLs, which
//! Windows hands to the file's own app or Explorer, so no COM activator is needed.

use std::{fmt::Write as _, path::Path, sync::mpsc};

use windows::{
    Data::Xml::Dom::XmlDocument,
    UI::Notifications::{ToastNotification, ToastNotificationManager},
    core::HSTRING,
};

use super::{Note, Reply};

pub(super) const REPLIES: bool = false;

/// The `AppUserModelID` on Haul's Start-menu shortcut.
const APP_ID: &str = "com.amazynk.Haul";

pub(super) fn run(notes: &mpsc::Receiver<Note>, _reply: fn(Reply)) {
    for note in notes {
        if let Err(e) = toast(&note) {
            tracing::debug!(error = %e, "notification not shown");
        }
    }
}

fn toast(note: &Note) -> windows::core::Result<()> {
    let mut actions = String::new();
    for (label, reply) in &note.actions {
        if let Some(url) = target(reply) {
            let _ = write!(
                actions,
                r#"<action content="{}" activationType="protocol" arguments="{}"/>"#,
                escape(label),
                escape(&url)
            );
        }
    }
    let xml = format!(
        r#"<toast><visual><binding template="ToastGeneric"><text>{}</text><text>{}</text></binding></visual><actions>{actions}</actions></toast>"#,
        escape(&note.title),
        escape(&note.body),
    );
    let doc = XmlDocument::new()?;
    doc.LoadXml(&HSTRING::from(xml))?;
    let toast = ToastNotification::CreateToastNotification(&doc)?;
    ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID))?.Show(&toast)
}

fn target(reply: &Reply) -> Option<String> {
    let path = match reply {
        Reply::Open(path) => path.as_path(),
        Reply::Reveal(path) if path.is_dir() => path.as_path(),
        Reply::Reveal(path) => path.parent().unwrap_or(path),
        Reply::Show(_) | Reply::Add(_) | Reply::Playlist(_) | Reply::Recent => return None,
    };
    file_url(path)
}

fn file_url(path: &Path) -> Option<String> {
    url::Url::from_file_path(path).ok().map(String::from)
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}
