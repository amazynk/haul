//! The clipboard's sequence number tells when it changed; password managers mark secrets with
//! `ExcludeClipboardContentFromMonitorProcessing` (or the older `Clipboard Viewer Ignore`).

use std::num::NonZeroU32;

use clipboard_win::raw;

use super::Read;

pub(super) struct Reader {
    seen: Option<NonZeroU32>,
    secret: Vec<NonZeroU32>,
}

impl Reader {
    pub(super) fn new() -> Self {
        let secret = ["ExcludeClipboardContentFromMonitorProcessing", "Clipboard Viewer Ignore"]
            .into_iter()
            .filter_map(raw::register_format)
            .collect();
        Self { seen: None, secret }
    }

    pub(super) fn read(&mut self) -> Read {
        let now = raw::seq_num();
        if now.is_some() && now == self.seen {
            return Read::Unchanged;
        }
        self.seen = now;
        if self.secret.iter().any(|f| raw::is_format_avail(f.get())) {
            return Read::Concealed;
        }
        clipboard_win::get_clipboard_string().map_or(Read::Unchanged, Read::Text)
    }
}
