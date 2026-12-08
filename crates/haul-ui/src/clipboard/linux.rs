//! Wayland through the data-control protocol (KDE, wlroots compositors), else X11 (also through
//! `XWayland`, which mirrors the Wayland clipboard). `KeePassXC` and others mark secrets with
//! `x-kde-passwordManagerHint`; those are never read.

use std::{
    io::Read as _,
    time::{Duration, Instant},
};

use wl_clipboard_rs::paste::{self, ClipboardType, MimeType, Seat};
use x11rb::{
    connection::Connection as _,
    protocol::{
        Event,
        xproto::{Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, Window, WindowClass},
    },
    rust_connection::RustConnection,
};

use super::{LIMIT, Read};

const SECRET: &str = "x-kde-passwordManagerHint";
/// How long an X11 clipboard owner gets to answer.
const ANSWER: Duration = Duration::from_millis(500);

pub(super) struct Reader {
    wayland: bool,
    x11: Option<X11>,
}

impl Reader {
    pub(super) fn new() -> Self {
        Self { wayland: std::env::var_os("WAYLAND_DISPLAY").is_some(), x11: None }
    }

    pub(super) fn read(&mut self) -> Read {
        if self.wayland {
            match wayland() {
                Ok(read) => return read,
                Err(paste::Error::MissingProtocol { .. } | paste::Error::WaylandConnection(_)) => {
                    tracing::debug!("no Wayland clipboard access; watching the X11 clipboard");
                    self.wayland = false;
                }
                Err(_) => return Read::Unchanged,
            }
        }
        if self.x11.is_none() {
            match X11::connect() {
                Ok(x11) => self.x11 = Some(x11),
                Err(e) => {
                    tracing::debug!(error = %e, "no X11 clipboard");
                    return Read::Unchanged;
                }
            }
        }
        match self.x11.as_ref().map(X11::read) {
            Some(Ok(read)) => read,
            Some(Err(e)) => {
                tracing::debug!(error = %e, "X11 clipboard");
                self.x11 = None;
                Read::Unchanged
            }
            None => Read::Unchanged,
        }
    }
}

fn wayland() -> Result<Read, paste::Error> {
    let types = match paste::get_mime_types(ClipboardType::Regular, Seat::Unspecified) {
        Ok(types) => types,
        Err(paste::Error::ClipboardEmpty | paste::Error::NoSeats) => return Ok(Read::Unchanged),
        Err(e) => return Err(e),
    };
    if types.contains(SECRET) {
        return Ok(Read::Concealed);
    }
    if !types.iter().any(|t| is_text(t)) {
        return Ok(Read::Unchanged);
    }
    let (pipe, _) = match paste::get_contents(ClipboardType::Regular, Seat::Unspecified, MimeType::Text) {
        Ok(contents) => contents,
        Err(paste::Error::ClipboardEmpty | paste::Error::NoMimeType) => return Ok(Read::Unchanged),
        Err(e) => return Err(e),
    };
    let mut bytes = Vec::new();
    if pipe.take(LIMIT as u64 + 1).read_to_end(&mut bytes).is_err() || bytes.len() > LIMIT {
        return Ok(Read::Unchanged);
    }
    Ok(String::from_utf8(bytes).map_or(Read::Unchanged, Read::Text))
}

fn is_text(mime: &str) -> bool {
    mime.starts_with("text/plain") || matches!(mime, "UTF8_STRING" | "STRING" | "TEXT")
}

type Failed = Box<dyn std::error::Error>;

struct X11 {
    conn: RustConnection,
    window: Window,
    clipboard: Atom,
    targets: Atom,
    utf8: Atom,
    secret: Atom,
    incr: Atom,
    property: Atom,
}

impl X11 {
    fn connect() -> Result<Self, Failed> {
        let (conn, screen) = x11rb::connect(None)?;
        let root = conn.setup().roots.get(screen).ok_or("no X11 screen")?.root;
        let window = conn.generate_id()?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            window,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new(),
        )?;
        let atom = |name: &str| -> Result<Atom, Failed> {
            Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
        };
        Ok(Self {
            clipboard: atom("CLIPBOARD")?,
            targets: atom("TARGETS")?,
            utf8: atom("UTF8_STRING")?,
            secret: atom(SECRET)?,
            incr: atom("INCR")?,
            property: atom("HAUL_CLIPBOARD")?,
            window,
            conn,
        })
    }

    fn read(&self) -> Result<Read, Failed> {
        let owner = self.conn.get_selection_owner(self.clipboard)?.reply()?.owner;
        if owner == x11rb::NONE {
            return Ok(Read::Unchanged);
        }
        let Some(targets) = self.convert(self.targets)? else { return Ok(Read::Unchanged) };
        let targets: Vec<Atom> = targets.value32().map_or_else(Vec::new, Iterator::collect);
        if targets.contains(&self.secret) {
            return Ok(Read::Concealed);
        }
        if !targets.contains(&self.utf8) {
            return Ok(Read::Unchanged);
        }
        let Some(text) = self.convert(self.utf8)? else { return Ok(Read::Unchanged) };
        Ok(String::from_utf8(text.value).map_or(Read::Unchanged, Read::Text))
    }

    /// Asks the clipboard's owner for `target`; `None` if it doesn't answer in time or refuses.
    fn convert(&self, target: Atom) -> Result<Option<x11rb::protocol::xproto::GetPropertyReply>, Failed> {
        self.conn.convert_selection(
            self.window,
            self.clipboard,
            target,
            self.property,
            x11rb::CURRENT_TIME,
        )?;
        self.conn.flush()?;
        let deadline = Instant::now() + ANSWER;
        loop {
            match self.conn.poll_for_event()? {
                Some(Event::SelectionNotify(e)) if e.requestor == self.window => {
                    if e.property == x11rb::NONE {
                        return Ok(None);
                    }
                    break;
                }
                Some(_) => {}
                None if Instant::now() >= deadline => return Ok(None),
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        let words = u32::try_from(LIMIT / 4)?;
        let reply =
            self.conn.get_property(true, self.window, self.property, AtomEnum::ANY, 0, words)?.reply()?;
        // Large transfers come in pieces (INCR); nothing that big is a link anyway.
        Ok((reply.type_ != self.incr && reply.bytes_after == 0).then_some(reply))
    }
}
