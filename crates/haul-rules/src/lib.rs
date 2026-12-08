//! User rules that choose a download's folder, queue, priority, limits and post-download
//! commands; batch patterns (`file[001-120].jpg`, `{a,b}`), link lists and duplicate keys.

#![forbid(unsafe_code)]

mod dedupe;
mod glob;
mod hook;
mod links;
mod pattern;
mod rule;

pub use dedupe::dedupe_key;
pub use glob::glob_match;
pub use hook::{Hook, HookEvent, Placeholders};
pub use links::parse_links;
pub use pattern::{MAX_EXPANSION, PatternError, expand};
pub use rule::{Actions, Decision, Facts, Match, Priority, Rule, ZynkAction, check_regex, evaluate};
