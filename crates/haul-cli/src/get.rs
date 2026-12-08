use std::{io::IsTerminal as _, path::PathBuf, sync::Arc};

use anyhow::{Context, Result, bail};
use haul_engine::{
    Download, DynSource, Error, Mirrors, Options, Outcome, Progress, SendSource, Target, boot_id,
};
use haul_ftp::{FtpConfig, FtpSource, SftpConfig, SftpSource};
use haul_http::{Http3, HttpConfig, HttpSource, Proxy, parse_certificates};
use haul_store::Store;
use haul_types::{Checksum, Credentials};
use http::{HeaderName, HeaderValue};
use tokio::sync::watch;

use crate::ui;

#[derive(Debug, clap::Args)]
pub struct Args {
    url: String,
    /// Output file (default: name from the server, in the current directory).
    #[arg(short, long, conflicts_with = "dir")]
    output: Option<PathBuf>,
    /// Output directory.
    #[arg(short, long)]
    dir: Option<PathBuf>,
    /// Upper bound for the adaptive connection count.
    #[arg(long, default_value_t = 16)]
    max_connections: usize,
    /// Use exactly this many connections instead of adapting.
    #[arg(short = 'c', long)]
    connections: Option<usize>,
    /// Extra request header, e.g. `-H 'Cookie: a=b'`.
    #[arg(short = 'H', long = "header")]
    headers: Vec<String>,
    /// Download and discard the data (benchmarking).
    #[arg(long)]
    discard: bool,
    #[arg(long)]
    no_http2: bool,
    /// HTTP/3: when the server advertises it, never, or always.
    #[arg(long, value_enum, default_value_t = H3::Auto)]
    http3: H3,
    /// Also trust the certificates in this PEM or DER file.
    #[arg(long)]
    ca_cert: Option<PathBuf>,
    /// `system` (environment, then OS settings), `none`, or a proxy URL such as
    /// `http://host:3128` or `socks5h://user:pass@host:1080`.
    #[arg(long, default_value = "system")]
    proxy: String,
    #[command(flatten)]
    source: SourceArgs,
}

/// Options shared by `get` and `add`.
#[derive(Debug, Clone, Default, clap::Args)]
pub(crate) struct SourceArgs {
    /// Another URL of the same file; repeat for more. Connections are spread across all of them.
    #[arg(long = "mirror", value_name = "URL")]
    pub(crate) mirrors: Vec<String>,
    /// Expected digest, `sha256:<hex>` (also sha1, md5, sha512); the download fails if it differs.
    #[arg(long, value_name = "ALGO:HEX")]
    checksum: Option<String>,
    /// Login name for the site (or put `user:password@` in the URL).
    #[arg(long)]
    user: Option<String>,
    /// Password for `--user`; taken from `HAUL_PASSWORD` when not given.
    #[arg(long, requires = "user")]
    password: Option<String>,
}

impl SourceArgs {
    pub(crate) fn checksum(&self) -> Result<Option<Checksum>> {
        self.checksum.as_deref().map(|c| c.parse().context("--checksum")).transpose()
    }

    pub(crate) fn credentials(&self) -> Result<Option<Credentials>> {
        let Some(user) = &self.user else { return Ok(None) };
        let password = match &self.password {
            Some(p) => p.clone(),
            None => std::env::var("HAUL_PASSWORD").context("--user needs --password or HAUL_PASSWORD")?,
        };
        Ok(Some(Credentials::new(user.clone(), password)))
    }
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum H3 {
    Off,
    Auto,
    Only,
}

impl From<H3> for Http3 {
    fn from(h3: H3) -> Self {
        match h3 {
            H3::Off => Self::Off,
            H3::Auto => Self::Auto,
            H3::Only => Self::Only,
        }
    }
}

pub(crate) async fn run(args: Args, store: Arc<Store>) -> Result<()> {
    let proxy = match args.proxy.as_str() {
        "system" => Proxy::System,
        "none" | "" => Proxy::None,
        url => Proxy::Url(url.to_owned()),
    };
    let credentials = args.source.credentials()?;
    let mut checksum = args.source.checksum()?;
    let mut cfg = HttpConfig {
        http2: !args.no_http2,
        http3: args.http3.into(),
        proxy,
        credentials: credentials.clone(),
        ..HttpConfig::default()
    };
    if let Some(path) = &args.ca_cert {
        let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        cfg.extra_roots = parse_certificates(&data);
    }
    for header in &args.headers {
        let (name, value) = header.split_once(':').context("header must be `Name: value`")?;
        cfg.headers.append(HeaderName::try_from(name.trim())?, HeaderValue::try_from(value.trim())?);
    }
    let resolved_url = haul_zynk::resolve_share_url(&args.url).unwrap_or_else(|| args.url.clone());
    let mut urls: Vec<String> =
        std::iter::once(resolved_url.clone()).chain(args.source.mirrors.clone()).collect();
    let mut name = None;
    if haul_metalink::is_metalink(None, resolved_url.split(['?', '#']).next().unwrap_or_default()) {
        let (_, doc) = HttpSource::new(&resolved_url, cfg.clone())?.fetch_document(4 << 20).await?;
        let file = haul_metalink::parse(&doc)?.files.into_iter().find(|f| !f.urls.is_empty());
        let file = file.context("the Metalink lists no usable URLs")?;
        checksum = checksum.or(file.checksum);
        name = Some(file.name).filter(|n| !n.is_empty());
        urls = file.urls;
    }

    let (target, key) = if args.discard {
        (Target::Discard, None)
    } else {
        let exact = args.output.is_some();
        let path = args.output.or(args.dir).unwrap_or_else(|| PathBuf::from("."));
        let absolute: PathBuf = std::path::absolute(&path)?.components().collect();
        let (target, folder, kind) = if exact {
            (Target::File(path), absolute.parent().context("output must name a file")?, "file")
        } else {
            (Target::Directory(path), absolute.as_path(), "dir")
        };
        crate::check_shared(folder)?;
        // Preserve every byte of the destination, including non-UTF-8 file names.
        let path: String =
            url::form_urlencoded::byte_serialize(absolute.as_os_str().as_encoded_bytes()).collect();
        (target, Some(format!("get/{kind}/{path}/{}", args.url)))
    };
    let options = Options {
        seed_connections: args.connections.unwrap_or(4),
        max_connections: args.connections.unwrap_or(args.max_connections),
        adaptive: args.connections.is_none(),
        link_capacity: store.link_capacity(haul_store::NETWORK)?,
        boot_id: boot_id(),
        ..Options::default()
    };

    let job = Job { target, options, checksum, store, key };
    let plain_http = urls.len() == 1 && name.is_none() && urls[0].starts_with("http");
    let result = if plain_http {
        job.run(Arc::new(HttpSource::new(&urls[0], cfg)?)).await
    } else {
        let mut sources = Vec::new();
        for url in &urls {
            sources.push((url.clone(), source(url, &cfg, &args.url)?));
        }
        job.run(Arc::new(Mirrors::new(sources).name(name))).await
    };

    match result {
        Ok(outcome) => {
            ui::summary(&outcome);
            Ok(())
        }
        Err(Error::Stopped) => {
            eprintln!("Stopped. Progress saved; run the same command to resume.");
            Ok(())
        }
        Err(e) => bail!(e),
    }
}

/// `haul get` while the app runs (it holds the database): the download is handed to the app
/// like `haul add`, into the same place `get` would save it, and followed here until it ends.
/// Options only `get` itself has are refused with the reason, rather than silently dropped.
pub(crate) async fn through_app(args: Args, mut client: haul_ipc::RemoteClient) -> Result<()> {
    use haul_ipc::AddRequest;

    let own: Vec<&str> = [
        (args.discard, "--discard"),
        (args.connections.is_some() || args.max_connections != 16, "--connections/--max-connections"),
        (args.no_http2, "--no-http2"),
        (!matches!(args.http3, H3::Auto), "--http3"),
        (args.ca_cert.is_some(), "--ca-cert"),
        (args.proxy != "system", "--proxy"),
    ]
    .into_iter()
    .filter_map(|(set, name)| set.then_some(name))
    .collect();
    if !own.is_empty() {
        bail!(
            "Haul is running and has its database open, so it does this download; {} only work \
             with the app closed. `haul add` hands downloads to the app.",
            own.join(", ")
        );
    }
    let headers = args
        .headers
        .iter()
        .map(|h| {
            let (name, value) = h.split_once(':').context("header must be `Name: value`")?;
            Ok((name.trim().to_owned(), value.trim().to_owned()))
        })
        .collect::<Result<Vec<_>>>()?;
    // Where `get` saves: the file asked for, else the folder, else the current one.
    let (dir, name) = match (&args.output, &args.dir) {
        (Some(file), _) => {
            let file = std::path::absolute(file)?;
            let name = file.file_name().map(|n| n.to_string_lossy().into_owned());
            (file.parent().map(std::path::Path::to_path_buf), name)
        }
        (None, dir) => (Some(std::path::absolute(dir.clone().unwrap_or_else(|| PathBuf::from(".")))?), None),
    };
    if let Some(dir) = &dir {
        crate::check_shared(dir)?;
    }
    client.subscribe().await?;
    let request = AddRequest {
        url: args.url.clone(),
        dir: dir.clone(),
        name: name.clone(),
        headers,
        mirrors: args.source.mirrors.clone(),
        checksum: args.source.checksum()?,
        credentials: args.source.credentials()?,
        via: Some(haul_ipc::Via::Cli),
        ..AddRequest::default()
    };
    let id = match client.add(request).await? {
        haul_ipc::Added::New(id) => id,
        // The link was already in the list, so nothing new was added: following that task is
        // only right if it saves where this was asked to.
        haul_ipc::Added::Existing { id, dir: there, name: called } => {
            let same_dir = dir.as_ref().is_none_or(|d| *d == there);
            let same_name = name.is_none() || name == called;
            if !(same_dir && same_name) {
                let path = called.map_or_else(|| there.clone(), |n| there.join(n));
                bail!(haul_ipc::Msg::new("get-already-listed").with("path", path.display()).render_en());
            }
            id
        }
    };
    eprintln!("Haul is running: it downloads this, and progress shows here.");
    follow(&mut client, id).await
}

/// Shows the progress of the app's task `id` until it ends.
async fn follow(client: &mut haul_ipc::RemoteClient, id: haul_types::TaskId) -> Result<()> {
    use haul_ipc::State;

    // The line that redraws in place is for a terminal: a pipe or a log file gets the result only.
    let redraw = std::io::stderr().is_terminal();
    let mut seen = false;
    let mut shown = String::new();
    let started = tokio::time::Instant::now();
    loop {
        let snapshot = client.latest();
        let task = snapshot.tasks.iter().find(|t| t.id == id);
        match task {
            Some(task) => {
                seen = true;
                match &task.state {
                    State::Done => {
                        if redraw {
                            eprintln!();
                        }
                        let path = task
                            .path
                            .as_deref()
                            .map_or_else(|| task.display_name().to_owned(), |p| p.display().to_string());
                        println!("{path}  {}", indicatif::HumanBytes(task.size.unwrap_or(task.done)));
                        return Ok(());
                    }
                    State::Failed(why) => {
                        if redraw {
                            eprintln!();
                        }
                        bail!("{why}");
                    }
                    State::Paused => {
                        if redraw {
                            eprintln!();
                        }
                        bail!("paused in the app");
                    }
                    state => {
                        let line = match task.fraction() {
                            Some(f) => format!("{:>5.1}%  {}", f * 100.0, task.rate),
                            None => format!("{}  {}", indicatif::HumanBytes(task.done), task.rate),
                        };
                        let line = if matches!(state, State::Queued) {
                            "waiting in the app's queue".to_owned()
                        } else {
                            line
                        };
                        if redraw && line != shown {
                            eprint!("\r{line:<40}");
                            shown = line;
                        }
                    }
                }
            }
            None if seen => bail!("removed in the app"),
            None if started.elapsed() > crate::remote::START_TIMEOUT => {
                bail!("the app didn't add the download")
            }
            None => {}
        }
        if tokio::time::timeout(std::time::Duration::from_millis(500), client.changed())
            .await
            .is_ok_and(|r| r.is_err())
        {
            bail!("the app quit");
        }
    }
}

struct Job {
    target: Target,
    options: Options,
    checksum: Option<Checksum>,
    store: Arc<Store>,
    key: Option<String>,
}

impl Job {
    async fn run<S: SendSource>(self, source: Arc<S>) -> Result<Outcome, Error> {
        let (tx, rx) = watch::channel(Progress::default());
        let display = tokio::spawn(ui::show_progress(rx));
        let mut download = Download::new(source, self.target);
        if let Some(key) = self.key {
            download = download.journal(self.store, key);
        }
        let result = download
            .options(self.options)
            .checksum(self.checksum)
            .progress(tx)
            .stop_when(async {
                let _ = tokio::signal::ctrl_c().await;
            })
            .run()
            .await;
        let _ = display.await;
        result
    }
}

/// A source for `url`; the login and headers given for `primary` go only to its host.
fn source(url: &str, http: &HttpConfig, primary: &str) -> Result<DynSource> {
    let host = |u: &str| url::Url::parse(u).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase));
    let mut http = http.clone();
    if host(url) != host(primary) {
        http.credentials = None;
        http.headers.clear();
    }
    let credentials = http.credentials.clone();
    let scheme = url.split_once("://").map_or_default(|(s, _)| s.to_ascii_lowercase());
    Ok(match scheme.as_str() {
        "ftp" | "ftps" => DynSource::new(FtpSource::new(
            url,
            FtpConfig { credentials, extra_roots: http.extra_roots.clone(), ..FtpConfig::default() },
        )?),
        "sftp" => DynSource::new(SftpSource::new(url, SftpConfig { credentials, ..SftpConfig::default() })?),
        _ => DynSource::new(HttpSource::new(url, http)?),
    })
}
