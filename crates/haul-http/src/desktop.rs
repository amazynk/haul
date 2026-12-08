//! Linux desktop proxy settings: GNOME (read with `gsettings`) and KDE (`kioslaverc`); inside a
//! Flatpak, where neither can be read, the desktop's `ProxyResolver` portal, asked per URL.
#![cfg_attr(
    not(any(target_os = "linux", test)),
    expect(dead_code, reason = "the parsers only run on Linux; elsewhere only the tests use them")
)]

#[cfg(target_os = "linux")]
use std::{
    sync::{LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};

/// What the desktop says to use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Desktop {
    Manual {
        /// Proxy URLs for `http` and `https` destinations, and a SOCKS proxy for anything else.
        http: Option<String>,
        https: Option<String>,
        socks: Option<String>,
        /// Hosts, domains and networks reached directly.
        no_proxy: Vec<String>,
    },
    /// A proxy auto-config script.
    Pac(String),
}

/// The desktop's proxy settings, re-read at most every few seconds.
#[cfg(target_os = "linux")]
pub(crate) fn settings() -> Option<Desktop> {
    const FRESH: Duration = Duration::from_secs(30);
    type Cache = Mutex<Option<(Instant, Option<Desktop>)>>;
    static CACHE: LazyLock<Cache> = LazyLock::new(Mutex::default);
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((at, settings)) = cache.as_ref()
        && at.elapsed() < FRESH
    {
        return settings.clone();
    }
    let settings = read();
    tracing::debug!(?settings, "desktop proxy settings");
    *cache = Some((Instant::now(), settings.clone()));
    settings
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn settings() -> Option<Desktop> {
    None
}

/// Running in a Flatpak sandbox: the desktop's settings are only known through the portal.
#[cfg(target_os = "linux")]
pub(crate) fn sandboxed() -> bool {
    std::path::Path::new("/.flatpak-info").exists()
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn sandboxed() -> bool {
    false
}

/// The proxies the desktop would use for `url`, from the `ProxyResolver` portal, in order:
/// `direct://`, `http://host:port`, `socks5://host:port`… Blocking; one session bus kept.
#[cfg(target_os = "linux")]
pub(crate) fn portal_lookup(url: &str) -> Result<Vec<String>, String> {
    static SESSION: Mutex<Option<zbus::blocking::Connection>> = Mutex::new(None);
    let mut session = SESSION.lock().unwrap_or_else(PoisonError::into_inner);
    if session.is_none() {
        *session = Some(zbus::blocking::Connection::session().map_err(|e| e.to_string())?);
    }
    let bus = session.as_ref().ok_or("no session bus")?;
    let answer = zbus::blocking::Proxy::new(
        bus,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ProxyResolver",
    )
    .and_then(|p| p.call_method("Lookup", &(url,)))
    .and_then(|reply| reply.body().deserialize::<Vec<String>>());
    if let Err(zbus::Error::InputOutput(_)) = &answer {
        // The bus went away; connect again next time.
        *session = None;
    }
    answer.map_err(|e| e.to_string())
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn portal_lookup(_url: &str) -> Result<Vec<String>, String> {
    Err("no proxy portal here".to_owned())
}

#[cfg(target_os = "linux")]
fn read() -> Option<Desktop> {
    let kde = std::env::var("XDG_CURRENT_DESKTOP")
        .is_ok_and(|d| d.split(':').any(|d| d.eq_ignore_ascii_case("KDE")));
    if kde {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::home_dir().map(|h| h.join(".config")))?;
        return parse_kioslaverc(&std::fs::read_to_string(config.join("kioslaverc")).ok()?);
    }
    let out = std::process::Command::new("gsettings")
        .args(["list-recursively", "org.gnome.system.proxy"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    parse_gsettings(&String::from_utf8_lossy(&out.stdout))
}

/// Output of `gsettings list-recursively org.gnome.system.proxy`.
pub(crate) fn parse_gsettings(text: &str) -> Option<Desktop> {
    let get = |schema: &str, key: &str| {
        text.lines().find_map(|line| {
            let rest = line.strip_prefix(schema)?.strip_prefix(' ')?;
            rest.strip_prefix(key)?.strip_prefix(' ').map(str::trim)
        })
    };
    let string = |schema: &str, key: &str| get(schema, key).map(unquote).filter(|s| !s.is_empty());
    let base = "org.gnome.system.proxy";
    match string(base, "mode")?.as_str() {
        "auto" => string(base, "autoconfig-url").map(Desktop::Pac),
        "manual" => {
            let server = |kind: &str, scheme: &str| {
                let schema = format!("{base}.{kind}");
                let host = string(&schema, "host")?;
                let port: u16 = get(&schema, "port")?.parse().ok().filter(|&p| p > 0)?;
                let login = (get(&schema, "use-authentication") == Some("true"))
                    .then(|| string(&schema, "authentication-user"))
                    .flatten()
                    .map_or_default(|user| {
                        let password = string(&schema, "authentication-password").unwrap_or_default();
                        format!("{}:{}@", encode(&user), encode(&password))
                    });
                Some(format!("{scheme}://{login}{host}:{port}"))
            };
            let no_proxy = get(base, "ignore-hosts").map_or_default(list);
            Some(Desktop::Manual {
                http: server("http", "http"),
                https: server("https", "http"),
                socks: server("socks", "socks5h"),
                no_proxy,
            })
        }
        _ => None,
    }
}

/// KDE's `kioslaverc`, `[Proxy Settings]` section.
pub(crate) fn parse_kioslaverc(text: &str) -> Option<Desktop> {
    let mut section = "";
    let mut values = Vec::new();
    for line in text.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = name;
        } else if section == "Proxy Settings"
            && let Some((key, value)) = line.split_once('=')
        {
            values.push((key.trim(), value.trim()));
        }
    }
    let get =
        |key: &str| values.iter().rev().find(|(k, _)| *k == key).map(|(_, v)| *v).filter(|v| !v.is_empty());
    match get("ProxyType")? {
        "1" => {
            let server = |key: &str, scheme: &str| get(key).and_then(|v| kde_url(v, scheme));
            Some(Desktop::Manual {
                http: server("httpProxy", "http"),
                https: server("httpsProxy", "http"),
                socks: server("socksProxy", "socks5h"),
                no_proxy: get("NoProxyFor")
                    .map_or_default(|v| v.split(',').map(|h| h.trim().to_owned()).collect()),
            })
        }
        "2" => get("Proxy Config Script").map(str::to_owned).map(Desktop::Pac),
        // Automatic discovery: the conventional WPAD location.
        "3" => Some(Desktop::Pac("http://wpad/wpad.dat".to_owned())),
        _ => None,
    }
}

/// `http://host 8080` (KDE's form) or `host:8080`, as a proxy URL with `scheme`.
fn kde_url(value: &str, scheme: &str) -> Option<String> {
    let value = match value.rsplit_once(' ') {
        Some((host, port)) => format!("{}:{}", host.trim(), port.trim()),
        None => value.to_owned(),
    };
    let rest = value.split_once("://").map_or(value.as_str(), |(_, rest)| rest);
    (!rest.is_empty()).then(|| format!("{scheme}://{rest}"))
}

fn unquote(value: &str) -> String {
    value.trim().trim_matches('\'').to_owned()
}

/// A `GVariant` string array: `['localhost', '127.0.0.0/8']`, or `@as []` when empty.
fn list(value: &str) -> Vec<String> {
    let inner = value.trim().trim_start_matches("@as").trim().trim_start_matches('[').trim_end_matches(']');
    inner.split(',').map(unquote).filter(|s| !s.is_empty()).collect()
}

fn encode(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, percent_encoding::NON_ALPHANUMERIC).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GNOME: &str = "\
org.gnome.system.proxy autoconfig-url 'http://wpad.corp/proxy.pac'
org.gnome.system.proxy ignore-hosts ['localhost', '127.0.0.0/8', '::1', '*.corp']
org.gnome.system.proxy mode 'manual'
org.gnome.system.proxy use-same-proxy true
org.gnome.system.proxy.ftp host ''
org.gnome.system.proxy.ftp port 0
org.gnome.system.proxy.http authentication-password 'p@ss'
org.gnome.system.proxy.http authentication-user 'me'
org.gnome.system.proxy.http enabled false
org.gnome.system.proxy.http host 'proxy.corp'
org.gnome.system.proxy.http port 3128
org.gnome.system.proxy.http use-authentication true
org.gnome.system.proxy.https host 'proxy.corp'
org.gnome.system.proxy.https port 3129
org.gnome.system.proxy.socks host ''
org.gnome.system.proxy.socks port 0
";

    #[test]
    fn gnome_manual_auto_and_none() {
        let Some(Desktop::Manual { http, https, socks, no_proxy }) = parse_gsettings(GNOME) else { panic!() };
        assert_eq!(http.as_deref(), Some("http://me:p%40ss@proxy.corp:3128"));
        assert_eq!(https.as_deref(), Some("http://proxy.corp:3129"));
        assert_eq!(socks, None);
        assert_eq!(no_proxy, ["localhost", "127.0.0.0/8", "::1", "*.corp"]);
        let auto = GNOME.replace("mode 'manual'", "mode 'auto'");
        assert_eq!(parse_gsettings(&auto), Some(Desktop::Pac("http://wpad.corp/proxy.pac".into())));
        assert_eq!(parse_gsettings(&GNOME.replace("mode 'manual'", "mode 'none'")), None);
        assert_eq!(list("@as []"), Vec::<String>::new());
    }

    #[test]
    fn kde_manual_and_script() {
        let rc = "[General]\nProxyType=0\n[Proxy Settings]\nProxyType=1\nhttpProxy=http://proxy.corp 8080\n\
                  httpsProxy=proxy.corp:8443\nsocksProxy=socks://socks.corp 1080\nNoProxyFor=localhost, .corp\n";
        let Some(Desktop::Manual { http, https, socks, no_proxy }) = parse_kioslaverc(rc) else { panic!() };
        assert_eq!(http.as_deref(), Some("http://proxy.corp:8080"));
        assert_eq!(https.as_deref(), Some("http://proxy.corp:8443"));
        assert_eq!(socks.as_deref(), Some("socks5h://socks.corp:1080"));
        assert_eq!(no_proxy, ["localhost", ".corp"]);
        let pac = "[Proxy Settings]\nProxyType=2\nProxy Config Script=file:///etc/proxy.pac\n";
        assert_eq!(parse_kioslaverc(pac), Some(Desktop::Pac("file:///etc/proxy.pac".into())));
        assert_eq!(parse_kioslaverc("[Proxy Settings]\nProxyType=0\n"), None);
    }
}
