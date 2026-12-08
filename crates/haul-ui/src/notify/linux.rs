//! `org.freedesktop.Notifications` on the session bus, with buttons where the server has them.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError, mpsc},
    thread,
};

use zbus::{
    blocking::{Connection, Proxy},
    zvariant::Value,
};

use super::{Note, Reply};

pub(super) const REPLIES: bool = true;

/// The desktop file, so the server shows Haul's name and icon.
const APP_ID: &str = "com.amazynk.Haul";
/// Notifications whose buttons are remembered; older ones are forgotten.
const REMEMBERED: usize = 32;

type Waiting = Arc<Mutex<Vec<(u32, Note)>>>;

pub(super) fn run(notes: &mpsc::Receiver<Note>, reply: fn(Reply)) {
    let proxy = match connect() {
        Ok(proxy) => proxy,
        Err(e) => {
            tracing::warn!(error = %e, "no desktop notifications");
            return;
        }
    };
    let caps: Vec<String> = proxy.call("GetCapabilities", &()).unwrap_or_default();
    let buttons = caps.iter().any(|c| c == "actions");
    let waiting = Waiting::default();
    if buttons {
        listen(&proxy, Arc::clone(&waiting), reply);
    }
    for note in notes {
        let mut actions = Vec::new();
        if buttons {
            if note.default.is_some() {
                actions.extend(["default".to_owned(), String::new()]);
            }
            for (i, (label, _)) in note.actions.iter().enumerate() {
                actions.extend([i.to_string(), label.clone()]);
            }
        }
        let hints = HashMap::from([("desktop-entry", Value::from(APP_ID))]);
        let sent: zbus::Result<u32> =
            proxy.call("Notify", &("Haul", 0_u32, APP_ID, &note.title, &note.body, &actions, &hints, -1_i32));
        match sent {
            Ok(id) if !actions.is_empty() => {
                let mut waiting = waiting.lock().unwrap_or_else(PoisonError::into_inner);
                if waiting.len() >= REMEMBERED {
                    waiting.remove(0);
                }
                waiting.push((id, note));
            }
            Ok(_) => {}
            Err(e) => tracing::debug!(error = %e, "notification not shown"),
        }
    }
}

fn connect() -> zbus::Result<Proxy<'static>> {
    let bus = Connection::session()?;
    Proxy::new(
        &bus,
        "org.freedesktop.Notifications",
        "/org/freedesktop/Notifications",
        "org.freedesktop.Notifications",
    )
}

/// Hands clicked buttons to `reply`, on a thread of its own.
fn listen(proxy: &Proxy<'static>, waiting: Waiting, reply: fn(Reply)) {
    let invoked = match proxy.receive_signal("ActionInvoked") {
        Ok(signals) => signals,
        Err(e) => {
            tracing::debug!(error = %e, "notification buttons unavailable");
            return;
        }
    };
    let spawned = thread::Builder::new().name("haul-notify-actions".into()).spawn(move || {
        for message in invoked {
            let Ok((id, key)) = message.body().deserialize::<(u32, String)>() else { continue };
            let note = {
                let mut waiting = waiting.lock().unwrap_or_else(PoisonError::into_inner);
                let Some(at) = waiting.iter().position(|w| w.0 == id) else { continue };
                waiting.remove(at).1
            };
            let chosen = match key.as_str() {
                "default" => note.default,
                index => {
                    index.parse::<usize>().ok().and_then(|i| note.actions.into_iter().nth(i)).map(|a| a.1)
                }
            };
            if let Some(chosen) = chosen {
                reply(chosen);
            }
        }
    });
    if let Err(e) = spawned {
        tracing::debug!(error = %e, "notification buttons unavailable");
    }
}
