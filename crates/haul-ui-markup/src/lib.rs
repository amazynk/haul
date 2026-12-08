//! Generated bindings for Haul's `.slint` files, and the translation catalogs they bundle.

pub mod ui {
    #![allow(clippy::all, clippy::pedantic)]
    include!(concat!(env!("OUT_DIR"), "/haul_ui.rs"));
}

/// The main window's types, Settings' among them.
pub use ui as main;
/// The tray's types.
pub use ui as tray;

/// The bundled `.po` catalogs as (language, text), for strings the UI builds in Rust.
pub const CATALOGS: [(&str, &str); 2] = [
    ("de", include_str!("../translations/de/LC_MESSAGES/haul-ui-markup.po")),
    ("es", include_str!("../translations/es/LC_MESSAGES/haul-ui-markup.po")),
];

/// The template every catalog translates.
pub const TEMPLATE: &str = include_str!("../translations/haul-ui-markup.pot");
