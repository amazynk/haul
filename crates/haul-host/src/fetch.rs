//! One HTTP, FTP or SFTP download: a source per URL (mirrors included), Metalink expansion,
//! logins and checksums.

use std::{path::PathBuf, sync::Arc};

use haul_engine::{Download, DynSource, Error, Mirrors, Outcome, Pieces, Progress, SourceError, Target};
use haul_ftp::{FtpConfig, FtpSource, SftpConfig, SftpSource};
use haul_http::{HttpConfig, HttpSource};
use haul_ipc::{CHECKSUM_MISMATCH, Failure, KEY_PASSPHRASE_NEEDED, LOGIN_FAILED, LOGIN_NEEDED, Msg};
use haul_types::{Checksum, Credentials, TaskId};
use tokio::sync::{mpsc, oneshot, watch};
use url::Url;

use crate::runner::{Ended, Event, Spec};

/// Metalink documents larger than this are refused.
const METALINK_LIMIT: usize = 4 << 20;

/// Files in the same Metalink share a URL. Each queued task owns its checkpoint across restarts and link refreshes.
pub(crate) fn checkpoint_key(id: TaskId) -> String {
    format!("task/{}", id.0)
}

pub(crate) async fn run(
    spec: Spec,
    stopped: oneshot::Receiver<()>,
    events: &mpsc::UnboundedSender<Event>,
) -> Ended {
    let has_login =
        spec.credentials.is_some() || has_userinfo(&spec.url) || login(&spec, &spec.url).is_some();
    let (stop_tx, stop) = watch::channel(false);
    tokio::spawn(async move {
        let _ = stopped.await;
        let _ = stop_tx.send(true);
    });
    match Box::pin(download(spec, stop, events)).await {
        Ok(outcome) => Ended::Done(Box::new(outcome)),
        Err(Error::Stopped) => Ended::Stopped,
        Err(Error::Source(SourceError::Status(401))) => {
            Ended::Failed(Msg::new(if has_login { LOGIN_FAILED } else { LOGIN_NEEDED }))
        }
        Err(Error::ChecksumMismatch) => Ended::Failed(Msg::new(CHECKSUM_MISMATCH)),
        Err(Error::Source(SourceError::Passphrase)) => Ended::Failed(Msg::new(KEY_PASSPHRASE_NEEDED)),
        Err(e) if e.is_transient() => Ended::Retry { reason: failure(&e), after: e.retry_after() },
        Err(e) => Ended::Failed(failure(&e)),
    }
}

/// Why a download failed, from the engine's error: its own kinds first, then what its causes
/// say ([`Msg::failure`]).
pub(crate) fn failure(e: &Error) -> Msg {
    match e {
        Error::Source(source) => source_failure(source).map_or_else(|| Msg::failure(e), |f| with_words(f, e)),
        Error::ChecksumMismatch => Msg::new(CHECKSUM_MISMATCH),
        _ => Msg::failure(e),
    }
}

/// The common failure a source's error is, when its kind says so.
pub(crate) fn source_failure(e: &SourceError) -> Option<Failure> {
    Some(match e {
        SourceError::Status(code) => Failure::of_status(*code),
        SourceError::Throttled { status, .. } => Failure::Throttled(*status),
        SourceError::Changed => Failure::Changed,
        SourceError::Redirects => Failure::Redirects,
        SourceError::Closed | SourceError::Truncated => Failure::ConnectionLost,
        SourceError::Stalled => Failure::Timeout,
        SourceError::RangeIgnored
        | SourceError::Passphrase
        | SourceError::Io(_)
        | SourceError::Protocol(_) => {
            return None;
        }
    })
}

/// The failure's message, with the error's own words kept for logs.
pub(crate) fn with_words(f: Failure, e: &(dyn std::error::Error + 'static)) -> Msg {
    f.msg().with("error", haul_ipc::describe(e))
}

/// What to download: the URLs of one file, best first.
#[derive(Debug)]
struct Plan {
    urls: Vec<String>,
    checksum: Option<Checksum>,
    /// From a Metalink.
    name: Option<String>,
    target: Target,
    pieces: Option<Pieces>,
}

async fn download(
    spec: Spec,
    stop: watch::Receiver<bool>,
    events: &mpsc::UnboundedSender<Event>,
) -> Result<Outcome, Error> {
    if let Target::Directory(dir) = &spec.target {
        tokio::fs::create_dir_all(dir).await?;
    }
    let mut plan = Plan {
        urls: std::iter::once(spec.url.clone()).chain(spec.mirrors.iter().cloned()).collect(),
        checksum: spec.checksum.clone(),
        name: spec.name.clone(),
        target: spec.target.clone(),
        pieces: None,
    };
    let path = Url::parse(&spec.url).map_or_default(|u| u.path().to_owned());
    // Known to be a Metalink (by its name, or from an earlier run): fetched as a document, never
    // into the file's own path.
    let known = spec.metalink_file.is_some() || haul_metalink::is_metalink(None, &path);
    if spec.url.starts_with("http") && known {
        let source = HttpSource::new(&spec.url, http_config(&spec, &spec.url)?)?;
        let (_, document) = source.fetch_document(METALINK_LIMIT).await?;
        plan = expand(&spec, &document, plan, events)?;
    }
    let expanded = plan.urls.first() != Some(&spec.url);
    let (outcome, primary) = attempt(&spec, &plan, stop.clone(), events).await?;
    let found_metalink = !expanded
        && primary.and_then(|p| p.content_type()).is_some_and(|t| haul_metalink::is_metalink(Some(&t), ""));
    let small = outcome.bytes + outcome.resumed <= METALINK_LIMIT as u64;
    let Some(file) = outcome.path.clone().filter(|_| found_metalink && small) else {
        return Ok(outcome);
    };
    // The link turned out to be a Metalink: fetch what it describes instead.
    let document = tokio::fs::read(&file).await?;
    let dir = file.parent().map_or_else(|| PathBuf::from("."), ToOwned::to_owned);
    let plan = expand(&spec, &document, Plan { target: Target::Directory(dir), ..plan }, events)?;
    tokio::fs::remove_file(&file).await?;
    Ok(attempt(&spec, &plan, stop, events).await?.0)
}

/// Replaces the plan's URLs with those of the task's file in the Metalink; its checksum counts
/// unless the user gave one. The first time, the host is told what the document lists, so it
/// fetches it as a document from then on and adds a task for each further file.
fn expand(
    spec: &Spec,
    document: &[u8],
    plan: Plan,
    events: &mpsc::UnboundedSender<Event>,
) -> Result<Plan, Error> {
    let metalink = haul_metalink::parse(document).map_err(|e| SourceError::Protocol(e.to_string()))?;
    if spec.metalink_file.is_none() {
        let names = metalink.files.iter().map(|f| f.name.clone()).collect();
        let _ = events.send(Event::Metalink(spec.id, names));
    }
    let index = spec.metalink_file.map_or(0, |i| usize::try_from(i).unwrap_or(usize::MAX));
    let file = metalink.files.into_iter().nth(index).filter(|f| !f.urls.is_empty());
    let file =
        file.ok_or_else(|| SourceError::Protocol("Metalink lists no usable URLs for this file".into()))?;
    tracing::debug!(name = file.name, mirrors = file.urls.len(), "expanded Metalink");
    Ok(Plan {
        urls: file.urls,
        checksum: spec.checksum.clone().or(file.checksum),
        name: plan.name.or(Some(file.name).filter(|n| !n.is_empty())),
        // An earlier run may already have named the file.
        target: plan.target,
        pieces: file.pieces.map(|p| Pieces { length: p.length, hashes: p.hashes }),
    })
}

/// Runs the engine once over every URL in the plan. Returns the first HTTP source too, to see
/// what it learned.
async fn attempt(
    spec: &Spec,
    plan: &Plan,
    mut stop: watch::Receiver<bool>,
    events: &mpsc::UnboundedSender<Event>,
) -> Result<(Outcome, Option<Arc<HttpSource>>), Error> {
    let mut sources = Vec::new();
    let mut primary = None;
    let mut first_error = None;
    for url in &plan.urls {
        match source(spec, url).await {
            Ok((source, http)) => {
                if sources.is_empty() {
                    primary = http;
                }
                sources.push((url.clone(), source));
            }
            Err(e) => {
                tracing::warn!(url, error = %e, "skipping unusable URL");
                first_error.get_or_insert(e);
            }
        }
    }
    if sources.is_empty() {
        return Err(first_error.unwrap_or_else(|| SourceError::Protocol("no URL".into())).into());
    }
    sources.extend(lan_sources(spec, plan, primary.as_deref()).await);
    let mirrors = Mirrors::new(sources).name(plan.name.clone());
    let (tx, mut rx) = watch::channel(Progress::default());
    let run = Download::new(Arc::new(mirrors), plan.target.clone())
        .journal(Arc::clone(&spec.store) as _, checkpoint_key(spec.id))
        .options(spec.options.clone())
        .checksum(plan.checksum.clone())
        .pieces(plan.pieces.clone())
        .progress(tx)
        .stop_when(async move {
            let _ = stop.wait_for(|&s| s).await;
        })
        .run();
    tokio::pin!(run);
    loop {
        tokio::select! {
            result = &mut run => return result.map(|o| (o, primary)),
            Ok(()) = rx.changed() => {
                let _ = events.send(Event::Progress(spec.id, rx.borrow_and_update().clone()));
            }
        }
    }
}

/// Paired LAN peers holding the same file, matched by checksum or by URL, size and validator.
/// A fresh download asks the server first: peers match on size and validator.
async fn lan_sources(spec: &Spec, plan: &Plan, primary: Option<&HttpSource>) -> Vec<(String, DynSource)> {
    let Some(node) = spec.lan.as_ref().filter(|n| !n.peers().is_empty()) else { return Vec::new() };
    let url = plan.urls.first().unwrap_or(&spec.url);
    if !url.starts_with("http") {
        return Vec::new();
    }
    let (size, validator) =
        match haul_engine::Journal::load(&*spec.store, &checkpoint_key(spec.id)).ok().flatten() {
            Some(c) => (Some(c.size), Some(c.validator)),
            None if plan.checksum.is_some() => (None, None),
            None => match primary {
                Some(http) => match haul_engine::Source::probe(http).await {
                    Ok((probe, _)) => (probe.size, probe.validator),
                    Err(_) => return Vec::new(),
                },
                None => return Vec::new(),
            },
        };
    let query = haul_lan::Query { url: url.clone(), size, validator, checksum: plan.checksum.clone() };
    let found = node.sources(&query).await;
    if !found.is_empty() {
        tracing::debug!(peers = found.len(), "LAN peers have this file");
    }
    found
}

async fn source(spec: &Spec, url: &str) -> Result<(DynSource, Option<Arc<HttpSource>>), SourceError> {
    let scheme = url.split_once("://").map_or_default(|(s, _)| s.to_ascii_lowercase());
    let credentials = login(spec, url);
    match scheme.as_str() {
        "http" | "https" => {
            let mut cfg = http_config(spec, url)?;
            cfg.credentials = credentials;
            let source = Arc::new(HttpSource::new(url, cfg)?);
            Ok((DynSource::from_arc(Arc::clone(&source)), Some(source)))
        }
        "ftp" | "ftps" => {
            let proxy = tunnel(spec, url).await;
            let extra_roots = spec.http.extra_roots.clone();
            let cfg = FtpConfig { credentials, extra_roots, proxy, ..FtpConfig::default() };
            Ok((DynSource::new(FtpSource::new(url, cfg)?), None))
        }
        "sftp" => {
            let cfg = SftpConfig { credentials, proxy: tunnel(spec, url).await, ..spec.sftp.clone() };
            Ok((DynSource::new(SftpSource::new(url, cfg)?), None))
        }
        other => Err(SourceError::Protocol(format!("unsupported scheme: {other}"))),
    }
}

/// The proxy an FTP or SFTP connection goes through, from the same settings as HTTPS.
async fn tunnel(spec: &Spec, url: &str) -> Option<haul_types::Tunnel> {
    haul_http::tunnel(&spec.http.proxy, &spec.http.host_proxies, url).await
}

/// The task's login for its own host, else a saved one for `url`'s host.
fn login(spec: &Spec, url: &str) -> Option<Credentials> {
    let host = host(url)?;
    if host == self::host(&spec.url).unwrap_or_default()
        && let Some(creds) = &spec.credentials
    {
        return Some(creds.clone());
    }
    spec.vault.login(&host).unwrap_or_else(|e| {
        tracing::warn!(error = %e, "could not read saved logins");
        None
    })
}

pub(crate) fn host(url: &str) -> Option<String> {
    Url::parse(url).ok()?.host_str().map(str::to_ascii_lowercase)
}

fn has_userinfo(url: &str) -> bool {
    Url::parse(url).is_ok_and(|u| !u.username().is_empty())
}

/// The task's headers (cookies, referer) go only to its own host, never to mirrors elsewhere.
fn http_config(spec: &Spec, url: &str) -> Result<HttpConfig, SourceError> {
    if haul_types::same_http_origin(url, &spec.url) {
        crate::runner::http_config(spec.http.clone(), &spec.headers)
    } else {
        Ok(spec.http.clone())
    }
}
