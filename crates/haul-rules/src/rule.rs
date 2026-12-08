use std::path::PathBuf;

use haul_types::{Category, Rate};
use regex::RegexBuilder;
use serde::{Deserialize, Serialize};

use crate::{Hook, glob_match};

/// How soon a task gets connections and bandwidth, ahead of its place in the queue.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Priority {
    Low,
    #[default]
    Normal,
    High,
}

/// A user rule: when every condition in `when` holds, `then` applies.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rule {
    pub name: String,
    pub enabled: bool,
    pub when: Match,
    pub then: Actions,
}

/// Conditions; empty ones always hold. A condition on something not known yet (the size before
/// the server answers) doesn't hold yet; rules are checked again once it is known.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Match {
    /// Host globs, e.g. `*.example.com`; any of them.
    pub hosts: Vec<String>,
    /// Regular expression on the whole link (case-insensitive).
    pub url: Option<String>,
    /// Glob on the file name.
    pub name: Option<String>,
    /// File extensions without the dot; any of them.
    pub extensions: Vec<String>,
    /// File types by category label (`Video`, `Audio`, `Archives`, `Documents`, `Programs`,
    /// `Other`) or MIME glob (`video/*`); any of them.
    pub types: Vec<String>,
    /// Bytes, inclusive.
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
    /// Host glob of the page the link came from.
    pub referrer: Option<String>,
}

/// Post-download Zynk integration chosen by a rule or download request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ZynkAction {
    /// Open the Zynk desktop app's Send picker with the finished file or folder.
    SendPrompt,
    /// Open the Zynk desktop app's Web Share form with the finished file or folder.
    SharePrompt,
    /// Send unattended to a contact or device via `zynk send <target> <path>`.
    SendTo(String),
    /// Create a web share link unattended via `zynk web-share create <path>`.
    CreateWebLink,
}

/// What a matching rule chooses. Unset fields leave the choice to later rules or the defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Actions {
    /// Subfolder of the folder the file goes to, e.g. `Video`.
    pub category: Option<String>,
    pub folder: Option<PathBuf>,
    pub queue: Option<String>,
    pub priority: Option<Priority>,
    pub speed_limit: Option<Rate>,
    pub connections: Option<u32>,
    pub start_paused: Option<bool>,
    /// Unpack archives with Baler once downloaded (`true`), or never on its own (`false`),
    /// whatever the Unpacking setting says.
    pub unpack: Option<bool>,
    /// Send or share the finished download with Zynk.
    pub zynk: Option<ZynkAction>,
    /// Commands run after the download.
    pub hooks: Vec<Hook>,
}

/// What's known about a download when rules are checked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Facts {
    pub url: String,
    pub name: Option<String>,
    pub size: Option<u64>,
    pub mime: Option<String>,
    pub referrer: Option<String>,
}

/// The combined choice of every matching rule: for each field, the first rule that sets it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Decision {
    pub actions: Actions,
    /// Names of the rules that matched, in order.
    pub matched: Vec<String>,
}

/// Checks `rules` in order against `facts`.
pub fn evaluate(rules: &[Rule], facts: &Facts) -> Decision {
    let mut d = Decision::default();
    for rule in rules.iter().filter(|r| r.enabled && r.when.holds(facts)) {
        d.matched.push(rule.name.clone());
        let (a, t) = (&mut d.actions, &rule.then);
        a.category = a.category.take().or_else(|| t.category.clone());
        a.folder = a.folder.take().or_else(|| t.folder.clone());
        a.queue = a.queue.take().or_else(|| t.queue.clone());
        a.priority = a.priority.or(t.priority);
        a.speed_limit = a.speed_limit.or(t.speed_limit);
        a.connections = a.connections.or(t.connections);
        a.start_paused = a.start_paused.or(t.start_paused);
        a.unpack = a.unpack.or(t.unpack);
        a.zynk = a.zynk.take().or_else(|| t.zynk.clone());
        if a.hooks.is_empty() {
            a.hooks.clone_from(&t.hooks);
        }
    }
    d
}

impl Match {
    pub fn holds(&self, f: &Facts) -> bool {
        let host = host_of(&f.url);
        let name = f.name.clone().or_else(|| name_of(&f.url));
        let ext = name.as_deref().and_then(|n| n.rsplit_once('.')).map(|(_, e)| e.to_ascii_lowercase());
        (self.hosts.is_empty() || host.as_deref().is_some_and(|h| self.hosts.iter().any(|g| host_glob(g, h))))
            && self.url.as_deref().is_none_or(|re| url_matches(re, &f.url))
            && self.name.as_deref().is_none_or(|g| name.as_deref().is_some_and(|n| glob_match(g, n)))
            && (self.extensions.is_empty()
                || ext.is_some_and(|e| {
                    self.extensions.iter().any(|x| x.trim_start_matches('.').eq_ignore_ascii_case(&e))
                }))
            && (self.types.is_empty()
                || self.types.iter().any(|t| type_matches(t, name.as_deref(), f.mime.as_deref())))
            && self.min_size.is_none_or(|min| f.size.is_some_and(|s| s >= min))
            && self.max_size.is_none_or(|max| f.size.is_some_and(|s| s <= max))
            && self
                .referrer
                .as_deref()
                .is_none_or(|g| f.referrer.as_deref().and_then(host_of).is_some_and(|h| host_glob(g, &h)))
    }
}

/// A regular expression the rule can use; `Err` explains why not.
pub fn check_regex(re: &str) -> Result<(), String> {
    RegexBuilder::new(re)
        .case_insensitive(true)
        .size_limit(1 << 20)
        .build()
        .map(drop)
        .map_err(|e| e.to_string())
}

fn url_matches(re: &str, url: &str) -> bool {
    RegexBuilder::new(re).case_insensitive(true).size_limit(1 << 20).build().is_ok_and(|r| r.is_match(url))
}

/// `example.com` also covers its subdomains; anything with a wildcard is a plain glob.
fn host_glob(glob: &str, host: &str) -> bool {
    let glob = glob.trim().trim_end_matches('.');
    if glob.contains(['*', '?']) {
        return glob_match(glob, host);
    }
    host.eq_ignore_ascii_case(glob)
        || host.len() > glob.len()
            && host.to_ascii_lowercase().ends_with(&format!(".{}", glob.to_ascii_lowercase()))
}

fn type_matches(t: &str, name: Option<&str>, mime: Option<&str>) -> bool {
    if t.contains('/') {
        return mime.is_some_and(|m| glob_match(t, m.split(';').next().unwrap_or(m).trim()));
    }
    let Some(name) = name else { return false };
    Category::of(name).label().eq_ignore_ascii_case(t)
}

fn host_of(url: &str) -> Option<String> {
    url::Url::parse(url).ok()?.host_str().map(str::to_ascii_lowercase)
}

fn name_of(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    let last = url.path_segments()?.next_back().filter(|s| !s.is_empty())?;
    Some(percent_decode(last))
}

fn percent_decode(s: &str) -> String {
    url::form_urlencoded::parse(format!("x={}", s.replace('+', "%2B")).as_bytes())
        .next()
        .map_or_else(|| s.to_owned(), |(_, v)| v.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(name: &str, when: Match, then: Actions) -> Rule {
        Rule { name: name.into(), enabled: true, when, then }
    }

    fn facts(url: &str) -> Facts {
        Facts { url: url.into(), ..Facts::default() }
    }

    #[test]
    fn first_match_wins_per_field() {
        let rules = [
            rule(
                "videos",
                Match { types: vec!["Video".into()], ..Match::default() },
                Actions { folder: Some("/v".into()), queue: Some("Overnight".into()), ..Actions::default() },
            ),
            rule("disabled", Match::default(), Actions { folder: Some("/x".into()), ..Actions::default() }),
            rule(
                "everything",
                Match::default(),
                Actions { folder: Some("/all".into()), priority: Some(Priority::Low), ..Actions::default() },
            ),
        ];
        let mut rules = rules.to_vec();
        rules[1].enabled = false;
        let d = evaluate(&rules, &facts("https://cdn.example.com/talk.MP4?sig=1"));
        assert_eq!(d.matched, ["videos", "everything"]);
        assert_eq!(d.actions.folder.as_deref(), Some(std::path::Path::new("/v")));
        assert_eq!(d.actions.queue.as_deref(), Some("Overnight"));
        assert_eq!(d.actions.priority, Some(Priority::Low));
        assert_eq!(d.actions.unpack, None);
        let d = evaluate(&rules, &facts("https://x.org/a.iso"));
        assert_eq!(d.actions.folder.as_deref(), Some(std::path::Path::new("/all")));
    }

    #[test]
    fn rules_say_whether_to_unpack() {
        let rules = [
            rule(
                "keep isos",
                Match {
                    extensions: vec!["zip".into()],
                    hosts: vec!["mirror.example".into()],
                    ..Match::default()
                },
                Actions { unpack: Some(false), ..Actions::default() },
            ),
            rule(
                "archives",
                Match { types: vec!["Archives".into()], ..Match::default() },
                Actions { unpack: Some(true), ..Actions::default() },
            ),
        ];
        assert_eq!(evaluate(&rules, &facts("https://mirror.example/a.zip")).actions.unpack, Some(false));
        assert_eq!(evaluate(&rules, &facts("https://other.example/a.zip")).actions.unpack, Some(true));
        assert_eq!(evaluate(&rules, &facts("https://other.example/a.mp4")).actions.unpack, None);
    }

    #[test]
    fn conditions() {
        let m = |m: Match, f: &Facts| m.holds(f);
        let f = Facts {
            url: "https://files.Example.com/dl/My%20Doc.PDF".into(),
            size: Some(5_000),
            mime: Some("application/pdf; charset=binary".into()),
            referrer: Some("https://www.example.org/page".into()),
            ..Facts::default()
        };
        assert!(m(Match { hosts: vec!["example.com".into()], ..Match::default() }, &f));
        assert!(!m(Match { hosts: vec!["ample.com".into()], ..Match::default() }, &f));
        assert!(m(Match { hosts: vec!["files.*".into()], ..Match::default() }, &f));
        assert!(m(Match { url: Some(r"/dl/.*\.pdf$".into()), ..Match::default() }, &f));
        assert!(!m(Match { url: Some("([".into()), ..Match::default() }, &f), "bad regex never matches");
        assert!(m(Match { name: Some("my doc.*".into()), ..Match::default() }, &f));
        assert!(m(Match { extensions: vec![".pdf".into()], ..Match::default() }, &f));
        assert!(m(Match { types: vec!["documents".into()], ..Match::default() }, &f));
        assert!(m(Match { types: vec!["application/*".into()], ..Match::default() }, &f));
        assert!(m(Match { min_size: Some(5_000), max_size: Some(5_000), ..Match::default() }, &f));
        assert!(!m(Match { min_size: Some(5_001), ..Match::default() }, &f));
        assert!(!m(Match { min_size: Some(1), ..Match::default() }, &facts("https://x/a")), "size unknown");
        assert!(m(Match { referrer: Some("*.example.org".into()), ..Match::default() }, &f));
        assert!(m(Match::default(), &f));
        assert!(check_regex("a(").is_err() && check_regex("a+").is_ok());
    }

    #[test]
    fn rules_round_trip_as_json() {
        let r = rule(
            "big",
            Match { min_size: Some(1 << 30), ..Match::default() },
            Actions {
                speed_limit: Some(Rate(1_000_000)),
                start_paused: Some(true),
                unpack: Some(false),
                ..Actions::default()
            },
        );
        let json = serde_json::to_string(&r).unwrap();
        assert_eq!(serde_json::from_str::<Rule>(&json).unwrap(), r);
        assert_eq!(serde_json::from_str::<Rule>(r#"{"name":"x"}"#).unwrap().name, "x");
    }

    #[test]
    fn zynk_rules_first_match_wins_and_round_trips() {
        let rules = [
            rule(
                "videos-to-phone",
                Match { types: vec!["Video".into()], ..Match::default() },
                Actions { zynk: Some(ZynkAction::SendTo("My Phone".into())), ..Actions::default() },
            ),
            rule(
                "fallback-share",
                Match::default(),
                Actions { zynk: Some(ZynkAction::SharePrompt), ..Actions::default() },
            ),
        ];
        assert_eq!(
            evaluate(&rules, &facts("https://cdn.example/clip.mp4")).actions.zynk,
            Some(ZynkAction::SendTo("My Phone".into()))
        );
        assert_eq!(
            evaluate(&rules, &facts("https://cdn.example/spec.pdf")).actions.zynk,
            Some(ZynkAction::SharePrompt)
        );
        let json = serde_json::to_string(&rules[0]).unwrap();
        assert_eq!(serde_json::from_str::<Rule>(&json).unwrap(), rules[0]);
    }
}
