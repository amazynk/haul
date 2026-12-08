use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};

use haul_types::{Credentials, Tunnel, TunnelKind};
use http::{HeaderValue, Uri};
use hyper_util::client::proxy::matcher::{Intercept, Matcher};
use url::Url;

use crate::{
    desktop::{self, Desktop},
    pac::{self, Choice},
};

/// How to reach the network.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Proxy {
    #[default]
    None,
    /// `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY` and `NO_PROXY`; without them, the OS settings:
    /// Windows and macOS, and on Linux GNOME or KDE (including their PAC scripts).
    System,
    /// `http://`, `https://`, `socks5://` (local DNS) or `socks5h://` (proxy DNS), optionally
    /// with `user:password@`.
    Url(String),
    /// A proxy auto-config script: an `http(s)://` or `file://` URL, or a path. The entries of
    /// its answer that Haul supports are tried in order: when a proxy can't be reached (refused,
    /// timed out, or its `CONNECT` fails) the next one is used, and the dead proxy goes to the
    /// back of the list for 30 minutes. If the script can't be fetched or run, connections go
    /// direct.
    Pac(String),
}

/// Where a connection goes first.
#[derive(Debug, Clone)]
pub(crate) enum Route {
    /// HTTP proxy: `CONNECT` tunnels for `https`, absolute-form requests for `http`.
    Http {
        uri: Uri,
        auth: Option<HeaderValue>,
    },
    Socks5 {
        uri: Uri,
        auth: Option<(String, String)>,
        remote_dns: bool,
    },
}

/// How long a proxy that couldn't be reached is tried only after the others, as browsers do.
pub(crate) const DOWN_FOR: Duration = Duration::from_mins(30);

/// Proxies that recently couldn't be reached, by [`Route::key`], and since when.
static DOWN: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Mutex::default);

impl Route {
    /// The proxy itself, without its login.
    pub(crate) fn key(&self) -> String {
        let uri = match self {
            Self::Http { uri, .. } | Self::Socks5 { uri, .. } => uri,
        };
        format!("{}://{}", uri.scheme_str().unwrap_or(""), uri.authority().map_or("", |a| a.as_str()))
    }

    /// Notes that this proxy couldn't be reached.
    pub(crate) fn mark_down(&self) {
        mark_down_at(&self.key(), Instant::now());
    }

    /// Notes that this proxy worked again.
    pub(crate) fn mark_up(&self) {
        DOWN.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.key());
    }
}

fn mark_down_at(key: &str, now: Instant) {
    let mut down = DOWN.lock().unwrap_or_else(PoisonError::into_inner);
    down.retain(|_, since| now.saturating_duration_since(*since) < DOWN_FOR);
    down.insert(key.to_owned(), now);
}

/// `hops` with the proxies that are down moved to the back, otherwise in order. They're kept
/// as a last resort, so a proxy that comes back is found even when every other choice fails.
fn by_health(hops: Vec<Option<Route>>, now: Instant) -> Vec<Option<Route>> {
    let down = DOWN.lock().unwrap_or_else(PoisonError::into_inner);
    let is_down = |hop: &Option<Route>| {
        hop.as_ref().is_some_and(|r| {
            down.get(&r.key()).is_some_and(|since| now.saturating_duration_since(*since) < DOWN_FOR)
        })
    };
    let (dead, alive): (Vec<_>, Vec<_>) = hops.into_iter().partition(is_down);
    alive.into_iter().chain(dead).collect()
}

/// One proxy choice.
#[derive(Debug)]
enum Rule {
    Direct,
    Fixed(Box<Matcher>),
    Pac(String),
    /// The desktop's `ProxyResolver` portal (inside a Flatpak), asked per URL.
    Portal,
}

/// The proxy choice for each destination.
#[derive(Debug)]
pub(crate) struct Proxies {
    default: Rule,
    /// Host suffix and its own choice.
    hosts: Vec<(String, Rule)>,
    /// PAC answers by URL: the routes to try, in the script's order.
    answers: Mutex<HashMap<String, Vec<Option<Route>>>>,
    /// Asks the proxy portal; a fake in tests.
    portal: fn(&str) -> Result<Vec<String>, String>,
    /// Until when the portal is taken as not answering (connections go direct meanwhile).
    /// A failure isn't kept with the answers, so once the portal answers again its proxies
    /// are used.
    portal_down_until: Mutex<Option<Instant>>,
}

/// How long a portal that didn't answer isn't asked again.
const PORTAL_RETRY: Duration = Duration::from_secs(30);

impl Proxies {
    pub(crate) fn new(default: &Proxy, hosts: &[(String, Proxy)]) -> Self {
        Self {
            default: rule(default),
            hosts: hosts
                .iter()
                .map(|(host, p)| (host.trim().trim_start_matches('.').to_ascii_lowercase(), rule(p)))
                .collect(),
            answers: Mutex::default(),
            portal: desktop::portal_lookup,
            portal_down_until: Mutex::default(),
        }
    }

    /// The preferred way to `url`; `None` is direct.
    pub(crate) async fn route(&self, url: &Url) -> Option<Route> {
        self.routes(url).await.into_iter().next().flatten()
    }

    /// The ways to `url` in the order to try them, never empty; `None` is direct. Proxies that
    /// recently couldn't be reached come last.
    pub(crate) async fn routes(&self, url: &Url) -> Vec<Option<Route>> {
        let Some(host) = url.host_str().map(str::to_ascii_lowercase) else { return vec![None] };
        let chosen = self
            .hosts
            .iter()
            .find(|(suffix, _)| host == *suffix || host.ends_with(&format!(".{suffix}")))
            .map_or(&self.default, |(_, rule)| rule);
        match chosen {
            Rule::Direct => vec![None],
            Rule::Fixed(matcher) => {
                let target = url.as_str().parse().ok();
                vec![target.and_then(|t| matcher.intercept(&t)).and_then(|i| route(&i))]
            }
            Rule::Pac(location) => by_health(self.ask_pac(location, url).await, Instant::now()),
            Rule::Portal => by_health(self.ask_portal(url).await, Instant::now()),
        }
    }

    /// What the proxy portal says for `url`, kept like a PAC answer.
    async fn ask_portal(&self, url: &Url) -> Vec<Option<Route>> {
        if let Some(known) = self.answers.lock().unwrap_or_else(PoisonError::into_inner).get(url.as_str()) {
            return known.clone();
        }
        let down = *self.portal_down_until.lock().unwrap_or_else(PoisonError::into_inner);
        if down.is_some_and(|until| Instant::now() < until) {
            return vec![None];
        }
        let (target, lookup) = (url.as_str().to_owned(), self.portal);
        let answer =
            tokio::task::spawn_blocking(move || lookup(&target)).await.unwrap_or_else(|e| Err(e.to_string()));
        let routes = match answer {
            Ok(proxies) => {
                tracing::debug!(%url, ?proxies, "proxy portal");
                portal_routes(&proxies)
            }
            Err(e) => {
                tracing::warn!(error = %e, "the proxy portal didn't answer; connecting directly for now");
                *self.portal_down_until.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(Instant::now() + PORTAL_RETRY);
                return vec![None];
            }
        };
        self.answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(url.as_str().to_owned(), routes.clone());
        routes
    }

    async fn ask_pac(&self, location: &str, url: &Url) -> Vec<Option<Route>> {
        if let Some(known) = self.answers.lock().unwrap_or_else(PoisonError::into_inner).get(url.as_str()) {
            return known.clone();
        }
        let answer = match pac::script(location).await {
            Ok(script) => {
                let target = url.clone();
                tokio::task::spawn_blocking(move || pac::find(&script, &target))
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()))
            }
            Err(e) => Err(e),
        };
        let mut routes = match answer {
            Ok(answer) => {
                tracing::debug!(%url, answer, "PAC");
                pac::parse_result(&answer).iter().filter_map(pac_route).collect()
            }
            Err(e) => {
                tracing::warn!(location, error = %e, "PAC script failed; connecting directly");
                Vec::new()
            }
        };
        // Nothing after a `DIRECT` is ever tried: a direct connection that fails isn't the
        // proxies' fault.
        if let Some(direct) = routes.iter().position(Option::is_none) {
            routes.truncate(direct + 1);
        }
        if routes.is_empty() {
            routes.push(None);
        }
        self.answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(url.as_str().to_owned(), routes.clone());
        routes
    }
}

/// Where an FTP or SFTP connection to `url` should tunnel through, under the same settings
/// as HTTPS: an HTTP proxy is used with `CONNECT`.
pub async fn tunnel(default: &Proxy, hosts: &[(String, Proxy)], url: &str) -> Option<Tunnel> {
    let url = Url::parse(url).ok()?;
    let mut as_https = Url::parse("https://localhost/").ok()?;
    as_https.set_host(url.host_str()).ok()?;
    as_https.set_port(url.port_or_known_default()).ok()?;
    let route = Proxies::new(default, hosts).route(&as_https).await?;
    let (uri, kind, login) = match route {
        Route::Http { uri, auth } => (uri, TunnelKind::HttpConnect, auth.as_ref().and_then(basic_login)),
        Route::Socks5 { uri, auth, remote_dns } => {
            (uri, TunnelKind::Socks5 { remote_dns }, auth.map(|(u, p)| Credentials::new(u, p)))
        }
    };
    let default_port = if uri.scheme_str() == Some("https") { 443 } else { 1080 };
    Some(Tunnel {
        kind,
        host: uri.host()?.trim_start_matches('[').trim_end_matches(']').to_owned(),
        port: uri.port_u16().unwrap_or(default_port),
        login,
    })
}

/// The login in a `Basic` authorization header.
fn basic_login(header: &HeaderValue) -> Option<Credentials> {
    use base64::Engine as _;
    let token = header.to_str().ok()?.strip_prefix("Basic ")?;
    let decoded = base64::engine::general_purpose::STANDARD.decode(token.trim()).ok()?;
    let (user, password) = std::str::from_utf8(&decoded).ok()?.split_once(':')?;
    Some(Credentials::new(user, password))
}

fn rule(proxy: &Proxy) -> Rule {
    match proxy {
        Proxy::None => Rule::Direct,
        Proxy::System => system(),
        Proxy::Url(url) => Rule::Fixed(Box::new(Matcher::builder().all(url.trim().to_owned()).build())),
        Proxy::Pac(location) => Rule::Pac(location.trim().to_owned()),
    }
}

/// Proxy variables in the environment win, as in curl; then the OS settings.
fn system() -> Rule {
    const VARS: [&str; 6] =
        ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"];
    if VARS.iter().any(|v| std::env::var_os(v).is_some_and(|v| !v.is_empty())) {
        return Rule::Fixed(Box::new(Matcher::from_system()));
    }
    if desktop::sandboxed() {
        return Rule::Portal;
    }
    match desktop::settings() {
        Some(Desktop::Pac(location)) => Rule::Pac(location),
        Some(Desktop::Manual { http, https, socks, no_proxy }) => {
            let mut builder = Matcher::builder().no(no_proxy.join(","));
            if let Some(socks) = socks {
                builder = builder.all(socks);
            }
            if let Some(http) = http {
                builder = builder.http(http);
            }
            if let Some(https) = https {
                builder = builder.https(https);
            }
            Rule::Fixed(Box::new(builder.build()))
        }
        None => Rule::Fixed(Box::new(Matcher::from_system())),
    }
}

/// The proxy portal's answer as routes to try in order, never empty: `direct://` and anything
/// after it is direct; `http`, `https` and SOCKS 5 (the proxy resolves names, as `GLib` does) are
/// taken; others (SOCKS 4) are skipped.
fn portal_routes(proxies: &[String]) -> Vec<Option<Route>> {
    let mut routes = Vec::new();
    for proxy in proxies {
        let Some((scheme, rest)) = proxy.split_once("://") else { continue };
        let uri = |scheme: &str| format!("{scheme}://{}", rest.trim_end_matches('/')).parse::<Uri>().ok();
        let route = match scheme.to_ascii_lowercase().as_str() {
            "direct" => {
                routes.push(None);
                break;
            }
            "http" | "https" => uri(scheme).map(|uri| Route::Http { uri, auth: None }),
            "socks" | "socks5" | "socks5h" => {
                uri("socks5h").map(|uri| Route::Socks5 { uri, auth: None, remote_dns: true })
            }
            _ => None,
        };
        if let Some(route) = route {
            routes.push(Some(route));
        }
    }
    if routes.is_empty() {
        routes.push(None);
    }
    routes
}

/// A PAC entry as a route: `Some(None)` is direct, `None` unsupported.
#[expect(clippy::option_option, reason = "direct and unsupported are both meaningful to find_map")]
fn pac_route(choice: &Choice) -> Option<Option<Route>> {
    let uri = |scheme: &str, target: &str| format!("{scheme}://{target}").parse::<Uri>().ok();
    Some(match choice {
        Choice::Direct => None,
        Choice::Http(target) => Some(Route::Http { uri: uri("http", target)?, auth: None }),
        Choice::Https(target) => Some(Route::Http { uri: uri("https", target)?, auth: None }),
        Choice::Socks(target) => {
            Some(Route::Socks5 { uri: uri("socks5h", target)?, auth: None, remote_dns: true })
        }
    })
}

fn route(intercept: &Intercept) -> Option<Route> {
    let uri = intercept.uri().clone();
    match uri.scheme_str()? {
        "http" | "https" => Some(Route::Http { uri, auth: intercept.basic_auth().cloned() }),
        scheme @ ("socks5" | "socks5h") => {
            let remote_dns = scheme == "socks5h";
            let auth = intercept.raw_auth().map(|(u, p)| (u.to_owned(), p.to_owned()));
            Some(Route::Socks5 { uri, auth, remote_dns })
        }
        other => {
            tracing::warn!(scheme = other, "unsupported proxy; connecting directly");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    static PORTAL_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static PORTAL_UP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// A portal that's down until `PORTAL_UP`, then answers with a proxy.
    fn fake_portal(_url: &str) -> Result<Vec<String>, String> {
        use std::sync::atomic::Ordering;
        PORTAL_CALLS.fetch_add(1, Ordering::SeqCst);
        if PORTAL_UP.load(Ordering::SeqCst) {
            Ok(vec!["http://proxy.lan:3128".into()])
        } else {
            Err("org.freedesktop.DBus.Error.ServiceUnknown".into())
        }
    }

    #[tokio::test]
    async fn a_portal_failure_isnt_kept() {
        use std::sync::atomic::Ordering;
        let proxies =
            Proxies { default: Rule::Portal, portal: fake_portal, ..Proxies::new(&Proxy::None, &[]) };
        let target = url("https://a.example/x");
        assert!(proxies.route(&target).await.is_none(), "direct while the portal is down");
        assert!(proxies.route(&url("https://b.example/")).await.is_none());
        assert_eq!(PORTAL_CALLS.load(Ordering::SeqCst), 1, "not asked again at once");

        PORTAL_UP.store(true, Ordering::SeqCst);
        // The retry time has passed.
        *proxies.portal_down_until.lock().unwrap() = Some(Instant::now());
        let Some(Route::Http { uri, .. }) = proxies.route(&target).await else {
            panic!("the portal's proxy")
        };
        assert_eq!(uri.authority().unwrap().as_str(), "proxy.lan:3128");
        assert_eq!(PORTAL_CALLS.load(Ordering::SeqCst), 2);
        assert!(proxies.route(&target).await.is_some());
        assert_eq!(PORTAL_CALLS.load(Ordering::SeqCst), 2, "an answer is kept");
    }

    #[tokio::test]
    async fn per_host_overrides() {
        let proxies = Proxies::new(
            &Proxy::Url("http://u:p@proxy:3128".into()),
            &[
                ("internal.example".into(), Proxy::None),
                ("tor.example".into(), Proxy::Url("socks5h://127.0.0.1:9050".into())),
            ],
        );
        let Some(Route::Http { uri, auth }) = proxies.route(&url("https://a.example/x")).await else {
            panic!()
        };
        assert_eq!(uri.authority().unwrap().as_str(), "proxy:3128");
        assert_eq!(auth.unwrap(), "Basic dTpw");
        assert!(proxies.route(&url("https://files.internal.example/x")).await.is_none());
        assert!(proxies.route(&url("https://internal.example/x")).await.is_none());
        assert!(matches!(
            proxies.route(&url("http://x.tor.example/")).await,
            Some(Route::Socks5 { remote_dns: true, auth: None, .. })
        ));
        assert!(Proxies::new(&Proxy::None, &[]).route(&url("https://a.example/")).await.is_none());
    }

    #[tokio::test]
    async fn tunnels_for_ftp_and_sftp() {
        let hosts = [("socks.example".to_owned(), Proxy::Url("socks5://u:p@127.0.0.1:1080".into()))];
        let http = Proxy::Url("http://me:se%3Acret@proxy.example:3128".into());
        let t = tunnel(&http, &hosts, "ftp://files.example/a.iso").await.unwrap();
        assert_eq!((t.kind, t.host.as_str(), t.port), (TunnelKind::HttpConnect, "proxy.example", 3128));
        assert_eq!(t.login, Some(Credentials::new("me", "se:cret")));
        let t = tunnel(&http, &hosts, "sftp://a.socks.example/x").await.unwrap();
        assert_eq!(t.kind, TunnelKind::Socks5 { remote_dns: false });
        assert_eq!((t.port, t.login), (1080, Some(Credentials::new("u", "p"))));
        assert_eq!(tunnel(&Proxy::None, &[], "ftp://files.example/a.iso").await, None);
    }

    #[tokio::test]
    async fn pac_files_choose_per_url() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.pac");
        let script = r#"function FindProxyForURL(url, host) {
            return dnsDomainIs(host, ".direct.example") ? "DIRECT" : "PROXY pac-proxy.example:8080; DIRECT";
        }"#;
        std::fs::write(&path, script).unwrap();
        let proxies = Proxies::new(&Proxy::Pac(path.display().to_string()), &[]);
        let Some(Route::Http { uri, auth: None }) = proxies.route(&url("https://a.example/x")).await else {
            panic!()
        };
        assert_eq!(uri.authority().unwrap().as_str(), "pac-proxy.example:8080");
        assert!(proxies.route(&url("https://a.direct.example/x")).await.is_none());
        let missing = Proxies::new(&Proxy::Pac(dir.path().join("absent.pac").display().to_string()), &[]);
        assert!(missing.route(&url("https://a.example/x")).await.is_none(), "unreadable PAC: direct");
    }

    fn hop(target: &str) -> Option<Route> {
        pac_route(&Choice::Http(target.into())).flatten()
    }

    fn keys(hops: &[Option<Route>]) -> Vec<String> {
        hops.iter().map(|h| h.as_ref().map_or("DIRECT".into(), Route::key)).collect()
    }

    #[test]
    fn dead_proxies_go_last_until_they_expire() {
        let list = || vec![hop("down-a.test:8080"), hop("down-b.test:8080"), None];
        let t0 = Instant::now();
        mark_down_at("http://down-a.test:8080", t0);
        assert_eq!(
            keys(&by_health(list(), t0 + Duration::from_secs(60))),
            ["http://down-b.test:8080", "DIRECT", "http://down-a.test:8080"],
            "kept as a last resort"
        );
        assert_eq!(
            keys(&by_health(list(), t0 + DOWN_FOR)),
            ["http://down-a.test:8080", "http://down-b.test:8080", "DIRECT"],
            "tried first again once the down time is over"
        );
        mark_down_at("http://down-b.test:8080", t0);
        hop("down-a.test:8080").unwrap().mark_up();
        assert_eq!(
            keys(&by_health(list(), t0)),
            ["http://down-a.test:8080", "DIRECT", "http://down-b.test:8080"],
            "back up after a success"
        );
    }

    #[tokio::test]
    async fn pac_lists_keep_every_choice_up_to_direct() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.pac");
        let script = r#"function FindProxyForURL(url, host) {
            return "PROXY list-a.test:8080; FTP x; SOCKS list-b.test:1080; DIRECT; PROXY never.test:1";
        }"#;
        std::fs::write(&path, script).unwrap();
        let proxies = Proxies::new(&Proxy::Pac(path.display().to_string()), &[]);
        let hops = proxies.routes(&url("https://a.example/x")).await;
        assert_eq!(keys(&hops), ["http://list-a.test:8080", "socks5h://list-b.test:1080", "DIRECT"]);
        assert_eq!(
            keys(&Proxies::new(&Proxy::None, &[]).routes(&url("https://a.example/")).await),
            ["DIRECT"]
        );
    }

    /// The proxy portal's answers (`GLib`'s resolver behind it): each proxy in order, direct
    /// ending the list, SOCKS 4 skipped, nothing usable meaning direct.
    #[test]
    fn portal_answers() {
        let keys = |answer: &[&str]| -> Vec<Option<String>> {
            let answer: Vec<String> = answer.iter().map(|s| (*s).to_owned()).collect();
            portal_routes(&answer).iter().map(|r| r.as_ref().map(Route::key)).collect()
        };
        assert_eq!(keys(&["direct://"]), [None]);
        assert_eq!(
            keys(&["http://proxy.corp:3128", "socks5://127.0.0.1:1080", "direct://", "http://never:1"]),
            [Some("http://proxy.corp:3128".into()), Some("socks5h://127.0.0.1:1080".into()), None]
        );
        assert_eq!(
            keys(&["socks4://old:1080", "https://secure.corp:443/"]),
            [Some("https://secure.corp:443".into())]
        );
        assert_eq!(keys(&["socks4a://only:1"]), [None]);
        assert_eq!(keys(&[]), [None]);
    }
}
