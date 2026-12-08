//! XDND file export. Adapted from the Amazynk Specular implementation.
/*
MIT License

Copyright (c) 2026 The Specular authors

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
*/
use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use x11rb::{
    CURRENT_TIME, NONE,
    connection::Connection,
    protocol::{
        Event,
        xproto::{
            Atom, AtomEnum, ClientMessageEvent, ConnectionExt, CreateWindowAux, EventMask, KeyButMask,
            PropMode, SelectionNotifyEvent, SelectionRequestEvent, Window, WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

const XDND_VERSION: u32 = 5;

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        XdndAware,
        XdndProxy,
        XdndSelection,
        XdndEnter,
        XdndPosition,
        XdndStatus,
        XdndLeave,
        XdndDrop,
        XdndFinished,
        XdndActionCopy,
        TARGETS,
        UTF8_STRING,
        URI_LIST: b"text/uri-list",
        TEXT_PLAIN: b"text/plain",
        TEXT_PLAIN_UTF8: b"text/plain;charset=utf-8",
    }
}

/// Only one pointer grab can supply the XDND selection at a time.
static BUSY: AtomicBool = AtomicBool::new(false);

struct DragGuard;
impl Drop for DragGuard {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::Release);
    }
}

pub(super) fn start(own: Window, paths: &[PathBuf]) -> bool {
    let uris = paths
        .iter()
        .filter_map(|path| url::Url::from_file_path(path).ok())
        .map(|url| url.to_string())
        .collect::<Vec<_>>()
        .join("\r\n");
    if uris.is_empty() || BUSY.swap(true, Ordering::AcqRel) {
        return false;
    }
    let guard = DragGuard;
    let lines = paths.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>().join("\n");
    std::thread::Builder::new()
        .name("haul-x11-drag".into())
        .spawn(move || {
            let _guard = guard;
            let result = RustConnection::connect(None).map_err(|e| e.to_string()).and_then(|(c, screen)| {
                run(&c, screen, own, uris.as_bytes(), lines.as_bytes()).map_err(|e| e.to_string())
            });
            if let Err(error) = result {
                tracing::debug!(%error,"could not drag files");
            }
        })
        .is_ok()
}

type Res<T> = Result<T, Box<dyn std::error::Error>>;

/// The window under the pointer that speaks XDND: `(window, message destination, version)`.
fn find_target(c: &RustConnection, a: &Atoms, root: Window) -> Res<Option<(Window, Window, u32)>> {
    let mut w = c.query_pointer(root)?.reply()?.child;
    for _ in 0..16 {
        if w == NONE {
            return Ok(None);
        }
        let aware = c.get_property(false, w, a.XdndAware, AtomEnum::ATOM, 0, 1)?.reply()?;
        if let Some(v) = aware.value32().and_then(|mut i| i.next()) {
            let proxy = c.get_property(false, w, a.XdndProxy, AtomEnum::WINDOW, 0, 1)?.reply()?;
            let dest = proxy.value32().and_then(|mut i| i.next()).unwrap_or(w);
            return Ok(Some((w, dest, v.min(XDND_VERSION))));
        }
        w = c.query_pointer(w)?.reply()?.child;
    }
    Ok(None)
}

fn message(c: &RustConnection, dest: Window, target: Window, kind: Atom, data: [u32; 5]) -> Res<()> {
    let ev = ClientMessageEvent::new(32, target, kind, data);
    c.send_event(false, dest, EventMask::NO_EVENT, ev)?;
    Ok(())
}

/// Whether `w` is `own` or inside it (winit marks its own window XDND-aware to accept drops).
fn is_own(c: &RustConnection, mut w: Window, own: Window) -> bool {
    for _ in 0..16 {
        if w == own {
            return true;
        }
        match c.query_tree(w).ok().and_then(|q| q.reply().ok()) {
            Some(t) if t.parent != NONE && t.parent != t.root => w = t.parent,
            _ => return false,
        }
    }
    false
}

fn run(c: &RustConnection, screen: usize, own: Window, uris: &[u8], text: &[u8]) -> Res<()> {
    let root = c.setup().roots[screen].root;
    let a = Atoms::new(c)?.reply()?;
    let src = c.generate_id()?;
    c.create_window(
        0,
        src,
        root,
        -10,
        -10,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )?;
    c.set_selection_owner(src, a.XdndSelection, CURRENT_TIME)?;
    c.flush()?;

    let types = [a.URI_LIST, a.TEXT_PLAIN_UTF8, a.TEXT_PLAIN];
    // (target, destination, version) currently entered.
    let mut cur: Option<(Window, Window, u32)> = None;
    let mut waiting_status = false;
    let mut accepted = false;
    let mut last_pos = (i16::MIN, i16::MIN);
    let started = Instant::now();
    let mut dropped_at: Option<Instant> = None;

    loop {
        while let Some(ev) = c.poll_for_event()? {
            match ev {
                Event::ClientMessage(m) if m.type_ == a.XdndStatus => {
                    let d = m.data.as_data32();
                    if cur.is_some_and(|t| t.0 == d[0]) {
                        waiting_status = false;
                        accepted = d[1] & 1 == 1;
                    }
                }
                Event::ClientMessage(m) if m.type_ == a.XdndFinished => {
                    if dropped_at.is_some() {
                        c.destroy_window(src)?;
                        c.flush()?;
                        return Ok(());
                    }
                }
                Event::SelectionRequest(r) => serve(c, &a, &r, &types, uris, text)?,
                _ => {}
            }
        }
        if let Some(t) = dropped_at {
            // Keep serving the selection for a while; then give up quietly.
            if t.elapsed() > Duration::from_secs(10) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }

        let p = c.query_pointer(root)?.reply()?;
        let held = p.mask.contains(KeyButMask::BUTTON1);
        let target = find_target(c, &a, root)?.filter(|t| !is_own(c, t.0, own));

        if !held || started.elapsed() > Duration::from_secs(120) {
            match cur {
                Some((t, dest, _)) if accepted && !held => {
                    message(c, dest, t, a.XdndDrop, [src, 0, CURRENT_TIME, 0, 0])?;
                    dropped_at = Some(Instant::now());
                }
                Some((t, dest, _)) => {
                    message(c, dest, t, a.XdndLeave, [src, 0, 0, 0, 0])?;
                    break;
                }
                None => break,
            }
            c.flush()?;
            continue;
        }

        if target.map(|t| t.0) != cur.map(|t| t.0) {
            if let Some((t, dest, _)) = cur.take() {
                message(c, dest, t, a.XdndLeave, [src, 0, 0, 0, 0])?;
            }
            if let Some((t, dest, v)) = target {
                message(c, dest, t, a.XdndEnter, [src, v << 24, types[0], types[1], types[2]])?;
                cur = target;
                waiting_status = false;
                accepted = false;
                last_pos = (i16::MIN, i16::MIN);
            }
        }
        if let Some((t, dest, _)) = cur
            && !waiting_status
            && (p.root_x, p.root_y) != last_pos
        {
            let xy = (u32::from(p.root_x.cast_unsigned()) << 16) | u32::from(p.root_y.cast_unsigned());
            message(c, dest, t, a.XdndPosition, [src, 0, xy, CURRENT_TIME, a.XdndActionCopy])?;
            waiting_status = true;
            last_pos = (p.root_x, p.root_y);
        }
        c.flush()?;
        std::thread::sleep(Duration::from_millis(15));
    }
    c.destroy_window(src)?;
    c.flush()?;
    Ok(())
}

/// Answers a conversion of `XdndSelection`.
fn serve(
    c: &RustConnection,
    a: &Atoms,
    r: &SelectionRequestEvent,
    types: &[Atom],
    uris: &[u8],
    text: &[u8],
) -> Res<()> {
    let prop = if r.property == NONE { r.target } else { r.property };
    let ok = if r.selection != a.XdndSelection {
        false
    } else if r.target == a.TARGETS {
        let mut list = types.to_vec();
        list.extend([a.TARGETS, a.UTF8_STRING]);
        c.change_property32(PropMode::REPLACE, r.requestor, prop, AtomEnum::ATOM, &list)?;
        true
    } else if r.target == a.URI_LIST {
        c.change_property8(PropMode::REPLACE, r.requestor, prop, r.target, uris)?;
        true
    } else if [a.TEXT_PLAIN, a.TEXT_PLAIN_UTF8, a.UTF8_STRING].contains(&r.target) {
        c.change_property8(PropMode::REPLACE, r.requestor, prop, r.target, text)?;
        true
    } else {
        false
    };
    let ev = SelectionNotifyEvent {
        response_type: x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT,
        sequence: 0,
        time: r.time,
        requestor: r.requestor,
        selection: r.selection,
        target: r.target,
        property: if ok { prop } else { NONE },
    };
    c.send_event(false, r.requestor, EventMask::NO_EVENT, ev)?;
    c.flush()?;
    Ok(())
}
