//! The pasteboard's change count tells when it changed; password managers mark secrets with the
//! nspasteboard.org `ConcealedType` and `TransientType`.

use objc2_app_kit::NSPasteboard;
use objc2_foundation::NSString;

use super::Read;

const SECRET: [&str; 2] = ["org.nspasteboard.ConcealedType", "org.nspasteboard.TransientType"];

pub(super) struct Reader {
    seen: Option<isize>,
}

impl Reader {
    pub(super) fn new() -> Self {
        Self { seen: None }
    }

    pub(super) fn read(&mut self) -> Read {
        let board = NSPasteboard::generalPasteboard();
        let now = board.changeCount();
        if self.seen == Some(now) {
            return Read::Unchanged;
        }
        self.seen = Some(now);
        let types = board.types();
        if types.is_some_and(|types| types.iter().any(|t| SECRET.contains(&t.to_string().as_str()))) {
            return Read::Concealed;
        }
        board
            .stringForType(&NSString::from_str("public.utf8-plain-text"))
            .map_or(Read::Unchanged, |text| Read::Text(text.to_string()))
    }
}
