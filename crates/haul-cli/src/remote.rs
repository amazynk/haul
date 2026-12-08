use std::{path::Path, time::Duration};

use anyhow::{Context, Result, bail};
use haul_ipc::{
    AddRequest, Command, ConnectError, Endpoint, RemoteClient, Snapshot, State, TaskView, Via, ZynkAction,
};
use haul_types::TaskId;
use indicatif::HumanBytes;

/// Generous: the app opens its database and window machinery on a cold start.
pub(crate) const START_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, clap::Args)]
#[expect(clippy::struct_excessive_bools, reason = "independent CLI flags")]
pub struct AddArgs {
    #[arg(required_unless_present = "input")]
    urls: Vec<String>,
    /// Treat each URL as a batch pattern: `file[001-120].jpg`, `[a-z]`, `{iso,sig}`.
    #[arg(long)]
    pattern: bool,
    /// Also add the links listed in a file, one or more per line (`-` reads standard input).
    #[arg(short = 'i', long = "input-file", value_name = "FILE")]
    input: Option<std::path::PathBuf>,
    /// Put them in this named queue.
    #[arg(long)]
    queue: Option<String>,
    #[arg(long, value_enum)]
    priority: Option<crate::queue::Level>,
    /// Save into this directory instead of the app's default.
    #[arg(short, long)]
    dir: Option<std::path::PathBuf>,
    /// Add without starting.
    #[arg(long)]
    paused: bool,
    /// Extra request header, e.g. `-H 'Cookie: a=b'`.
    #[arg(short = 'H', long = "header")]
    headers: Vec<String>,
    /// After downloading, hand the file to Zynk's Send picker (or send directly to TARGET via `zynk send`).
    #[arg(long, value_name = "TARGET", num_args = 0..=1, default_missing_value = "", conflicts_with_all = ["zynk_share", "zynk_link"])]
    zynk_send: Option<String>,
    /// After downloading, open Zynk's web-share form for the file.
    #[arg(long, conflicts_with_all = ["zynk_send", "zynk_link"])]
    zynk_share: bool,
    /// After downloading, create a Zynk web-share link unattended via `zynk web-share create`.
    #[arg(long, conflicts_with_all = ["zynk_send", "zynk_share"])]
    zynk_link: bool,
    #[command(flatten)]
    extra: crate::get::SourceArgs,
}

impl AddArgs {
    /// Adds `links` with the app's defaults, as when opened from a file manager or browser.
    pub fn links(urls: Vec<String>) -> Self {
        Self {
            urls,
            pattern: false,
            input: None,
            queue: None,
            priority: None,
            dir: None,
            paused: false,
            headers: Vec::new(),
            zynk_send: None,
            zynk_share: false,
            zynk_link: false,
            extra: crate::get::SourceArgs::default(),
        }
    }
}

#[derive(Debug, clap::Args)]
pub struct Target {
    /// A task id from `haul list`, or `all`.
    target: String,
}

/// The running app, if there is one; never starts it.
pub(crate) async fn running() -> Option<RemoteClient> {
    let endpoint = Endpoint::from_env().ok()?;
    RemoteClient::connect(&endpoint).await.ok()
}

pub(crate) async fn add(args: AddArgs, app: &Path) -> Result<()> {
    let headers = args
        .headers
        .iter()
        .map(|h| {
            let (name, value) = h.split_once(':').context("header must be `Name: value`")?;
            Ok((name.trim().to_owned(), value.trim().to_owned()))
        })
        .collect::<Result<Vec<_>>>()?;
    // The app runs elsewhere, so a relative directory must be resolved here.
    let dir = args.dir.map(std::path::absolute).transpose()?;
    if let Some(dir) = &dir {
        crate::check_shared(dir)?;
    }
    if !args.extra.mirrors.is_empty() && (args.urls.len() > 1 || args.pattern || args.input.is_some()) {
        bail!("--mirror applies to a single URL");
    }
    let (checksum, credentials) = (args.extra.checksum()?, args.extra.credentials()?);
    let zynk = match (args.zynk_send.as_deref().map(str::trim), args.zynk_share, args.zynk_link) {
        (Some(""), _, _) => Some(ZynkAction::SendPrompt),
        (Some(target), _, _) => Some(ZynkAction::SendTo(target.to_owned())),
        (None, true, _) => Some(ZynkAction::SharePrompt),
        (None, false, true) => Some(ZynkAction::CreateWebLink),
        (None, false, false) => None,
    };
    let template = AddRequest {
        dir,
        headers,
        paused: args.paused,
        checksum,
        credentials,
        queue: args.queue.clone(),
        priority: args.priority.map(Into::into),
        zynk,
        via: Some(Via::Cli),
        ..AddRequest::default()
    };
    // Checked here, so mistakes are reported before anything is added.
    let patterns = if args.pattern {
        args.urls
            .iter()
            .map(|p| haul_rules::expand(p).map(|l| l.len()).with_context(|| format!("`{p}`")))
            .collect::<Result<Vec<_>>>()?
    } else {
        Vec::new()
    };
    let list = args.input.as_deref().map(read_list).transpose()?;
    let torrents = if args.pattern {
        Vec::new()
    } else {
        args.urls.iter().map(|url| torrent_file(url)).collect::<Result<Vec<_>>>()?
    };
    let client = haul_ipc::connect_or_start(&Endpoint::from_env()?, app, START_TIMEOUT).await?;
    if args.pattern {
        for (pattern, count) in args.urls.into_iter().zip(patterns) {
            client.call(Command::AddPattern { pattern: pattern.clone(), request: template.clone() }).await?;
            eprintln!("Added {count} links from {pattern}");
        }
    } else {
        for (url, torrent) in args.urls.into_iter().zip(torrents) {
            let request = AddRequest {
                url: url.clone(),
                torrent,
                mirrors: args.extra.mirrors.clone(),
                ..template.clone()
            };
            client.call(Command::Add(request)).await?;
            eprintln!("Added {url}");
        }
    }
    if let Some((text, count)) = list {
        client.call(Command::AddList { text, request: template }).await?;
        eprintln!("Added {count} links from the list");
    }
    Ok(())
}

/// A link list's text and how many links it holds.
fn read_list(path: &Path) -> Result<(String, usize)> {
    let text = if path == Path::new("-") {
        std::io::read_to_string(std::io::stdin()).context("reading standard input")?
    } else {
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?
    };
    let count = haul_rules::parse_links(&text).len();
    if count == 0 {
        bail!("no links in {}", path.display());
    }
    Ok((text, count))
}

/// Hands `links` (URLs, magnet links, `.torrent` files) to the app and raises its window, as
/// when the desktop opens Haul for them.
pub async fn open(links: Vec<String>, app: &Path) -> Result<()> {
    for link in &links {
        let is_link =
            link.contains("://") || link.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("magnet:"));
        if !is_link && !Path::new(link).is_file() {
            bail!("`{link}` isn't a command, a link or a file; see `haul --help`");
        }
    }
    add(AddArgs::links(links), app).await?;
    let client = haul_ipc::connect_or_start(&Endpoint::from_env()?, app, START_TIMEOUT).await?;
    client.show().await?;
    Ok(())
}

/// A local `.torrent` file's contents (the app may not see this file system); `None` for a link.
fn torrent_file(arg: &str) -> Result<Option<Vec<u8>>> {
    let path = arg.strip_prefix("file://").map_or_else(|| Path::new(arg).to_owned(), file_url_path);
    let is_file = path.is_file();
    let named = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("torrent"));
    if !is_file {
        if named && !arg.contains("://") {
            bail!("no such file: {arg}");
        }
        return Ok(None);
    }
    let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    // Bencoded dictionaries start with `d`.
    if !named && bytes.first() != Some(&b'd') {
        bail!("{arg} is a file, not a link or a .torrent file");
    }
    Ok(Some(bytes))
}

fn file_url_path(rest: &str) -> std::path::PathBuf {
    let mut out = Vec::with_capacity(rest.len());
    let mut bytes = rest.bytes();
    while let Some(b) = bytes.next() {
        let hex = |b: Option<u8>| b.and_then(|b| char::from(b).to_digit(16));
        if b == b'%' {
            let mut ahead = bytes.clone();
            if let (Some(hi), Some(lo)) = (hex(ahead.next()), hex(ahead.next())) {
                out.push(u8::try_from(hi * 16 + lo).unwrap_or(b'?'));
                bytes = ahead;
                continue;
            }
        }
        out.push(b);
    }
    std::path::PathBuf::from(String::from_utf8_lossy(&out).into_owned())
}

pub(crate) async fn list() -> Result<()> {
    let snapshot = snapshot(&connect().await?).await?;
    if snapshot.tasks.is_empty() {
        eprintln!("No downloads.");
    }
    for task in &snapshot.tasks {
        println!("{}", row(task));
    }
    Ok(())
}

pub(crate) async fn pause(target: Target, pause: bool) -> Result<()> {
    let client = connect().await?;
    let command = if target.target == "all" {
        if pause { Command::PauseAll } else { Command::ResumeAll }
    } else {
        let id = parse_id(&target.target)?;
        if !snapshot(&client).await?.tasks.iter().any(|t| t.id == id) {
            bail!("no download {id}");
        }
        if pause { Command::Pause(id) } else { Command::Resume(id) }
    };
    client.call(command).await?;
    Ok(())
}

pub(crate) async fn connect() -> Result<RemoteClient> {
    match RemoteClient::connect(&Endpoint::from_env()?).await {
        Err(ConnectError::NotRunning(_)) => {
            bail!("Haul isn't running; start it with `haul --gui` or `haul --background`")
        }
        connected => Ok(connected?),
    }
}

pub(crate) async fn snapshot(client: &RemoteClient) -> Result<Snapshot> {
    let mut client = client.clone();
    client.subscribe().await?;
    Ok(client.latest())
}

/// Accepts `12` or `#12`, as `haul list` prints it.
pub(crate) fn parse_id(text: &str) -> Result<TaskId> {
    let digits = text.strip_prefix('#').unwrap_or(text);
    digits.parse().map(TaskId).with_context(|| format!("expected a task id or `all`, got `{text}`"))
}

pub(crate) fn row(task: &TaskView) -> String {
    let state = match &task.state {
        State::Queued => task.retry.as_ref().map_or_else(
            || "queued".to_owned(),
            |r| format!("retrying in {}s (#{})", r.at.saturating_sub(unix_now()), r.attempt),
        ),
        State::Probing => "starting".to_owned(),
        State::Running => format!("{}", task.rate),
        State::Paused => "paused".to_owned(),
        State::Throttled(status) => format!("throttled ({status})"),
        State::Done if task.verified == Some(true) => "done, verified".to_owned(),
        State::Done => "done".to_owned(),
        State::Failed(reason) => format!("failed: {reason}"),
    };
    let progress = task.fraction().map_or_else(|| "   ?".to_owned(), |f| format!("{:>3.0}%", f * 100.0));
    let size = task.size.map_or_else(|| "?".to_owned(), |s| HumanBytes(s).to_string());
    let id = task.id.to_string();
    format!("{id:<6} {progress} {size:>10}  {state:<16} {}", task.display_name())
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn torrent_files_are_read_here() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a b.torrent");
        std::fs::write(&file, b"d4:infode").unwrap();
        let path = file.to_str().unwrap();
        assert_eq!(torrent_file(path).unwrap().as_deref(), Some(&b"d4:infode"[..]));
        let url = format!("file://{}", path.replace(' ', "%20"));
        assert_eq!(torrent_file(&url).unwrap().as_deref(), Some(&b"d4:infode"[..]));
        assert_eq!(torrent_file("magnet:?xt=urn:btih:abc").unwrap(), None);
        assert_eq!(torrent_file("https://x/a.torrent").unwrap(), None);
        assert!(torrent_file(dir.path().join("missing.torrent").to_str().unwrap()).is_err());
        let other = dir.path().join("notes.txt");
        std::fs::write(&other, b"hello").unwrap();
        assert!(torrent_file(other.to_str().unwrap()).is_err());
    }

    #[test]
    fn ids() {
        assert_eq!(parse_id("#12").unwrap(), TaskId(12));
        assert_eq!(parse_id("7").unwrap(), TaskId(7));
        assert!(parse_id("x").is_err());
    }
}
