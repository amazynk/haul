use serde::{Deserialize, Serialize};

/// When a post-download command runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum HookEvent {
    #[default]
    Done,
    Failed,
    /// Either way.
    Finished,
}

/// A command run after a download. It is started directly, never through a shell: each
/// argument is one argv entry, with `{path}`, `{dir}`, `{name}`, `{url}`, `{id}` and
/// `{status}` replaced, so nothing in a URL or file name can inject anything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Hook {
    pub on: HookEvent,
    pub program: String,
    pub args: Vec<String>,
    /// The command is killed after this long.
    pub timeout_secs: u32,
}

impl Default for Hook {
    fn default() -> Self {
        Self { on: HookEvent::Done, program: String::new(), args: Vec::new(), timeout_secs: 60 }
    }
}

/// Values for a hook's placeholders.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Placeholders {
    pub path: String,
    pub dir: String,
    pub name: String,
    pub url: String,
    pub id: String,
    /// `done` or `failed`.
    pub status: String,
}

impl Hook {
    pub fn runs_on(&self, failed: bool) -> bool {
        match self.on {
            HookEvent::Done => !failed,
            HookEvent::Failed => failed,
            HookEvent::Finished => true,
        }
    }

    /// The arguments with placeholders filled in; substituted text is never scanned again.
    pub fn argv(&self, values: &Placeholders) -> Vec<String> {
        self.args.iter().map(|a| fill(a, values)).collect()
    }
}

fn fill(arg: &str, v: &Placeholders) -> String {
    let mut out = String::with_capacity(arg.len());
    let mut rest = arg;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open..];
        let value = after.find('}').and_then(|close| {
            let value = match &after[1..close] {
                "path" => &v.path,
                "dir" => &v.dir,
                "name" => &v.name,
                "url" => &v.url,
                "id" => &v.id,
                "status" => &v.status,
                _ => return None,
            };
            Some((value, close))
        });
        if let Some((value, close)) = value {
            out.push_str(value);
            rest = &after[close + 1..];
        } else {
            out.push('{');
            rest = &after[1..];
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_placeholders_without_rescanning() {
        let hook = Hook {
            program: "notify".into(),
            args: vec!["--file={path}".into(), "{name}".into(), "{nope} {url".into()],
            ..Hook::default()
        };
        let values = Placeholders {
            path: "/d/a; rm -rf ~".into(),
            name: "{path}".into(),
            url: "u".into(),
            ..Placeholders::default()
        };
        assert_eq!(hook.argv(&values), ["--file=/d/a; rm -rf ~", "{path}", "{nope} {url"]);
    }

    #[test]
    fn events() {
        let hook = |on| Hook { on, ..Hook::default() };
        assert!(hook(HookEvent::Done).runs_on(false) && !hook(HookEvent::Done).runs_on(true));
        assert!(hook(HookEvent::Failed).runs_on(true) && !hook(HookEvent::Failed).runs_on(false));
        assert!(hook(HookEvent::Finished).runs_on(true) && hook(HookEvent::Finished).runs_on(false));
    }
}
