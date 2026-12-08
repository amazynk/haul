//! Proxy auto-config: `FindProxyForURL` from a PAC script, run in Boa (a JavaScript engine
//! written in Rust) with the standard helper functions.

use std::{
    collections::HashMap,
    net::{IpAddr, ToSocketAddrs, UdpSocket},
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};

use boa_engine::{Context, JsResult, JsString, JsValue, NativeFunction, Source, js_string};
use url::{Position, Url};

/// A fetched script is reused this long.
const SCRIPT_TTL: Duration = Duration::from_secs(600);
/// Scripts larger than this are refused.
const SCRIPT_LIMIT: usize = 1 << 20;
/// Guards against scripts that never finish.
const LOOP_LIMIT: u64 = 1_000_000;

/// Helpers every PAC script may call, besides `dnsResolve` and `myIpAddress` (native).
/// `weekdayRange`, `dateRange` and `timeRange` always match.
const PRELUDE: &str = r"
function dnsDomainIs(host, domain) {
  host = String(host).toLowerCase(); domain = String(domain).toLowerCase();
  return host.length >= domain.length && host.substring(host.length - domain.length) == domain;
}
function isPlainHostName(host) { return String(host).indexOf('.') < 0; }
function localHostOrDomainIs(host, hostdom) {
  host = String(host).toLowerCase(); hostdom = String(hostdom).toLowerCase();
  return host == hostdom || hostdom.lastIndexOf(host + '.', 0) == 0;
}
function isResolvable(host) { return dnsResolve(host) != null; }
function dnsDomainLevels(host) { return String(host).split('.').length - 1; }
function shExpMatch(str, pattern) {
  var re = String(pattern).replace(/[.+^${}()|[\]\\]/g, '\\$&').replace(/\*/g, '.*').replace(/\?/g, '.');
  return new RegExp('^' + re + '$').test(String(str));
}
function __ipv4(ip) {
  var p = String(ip).split('.');
  if (p.length != 4) return null;
  var n = 0;
  for (var i = 0; i < 4; i++) {
    if (!/^\d+$/.test(p[i]) || +p[i] > 255) return null;
    n = n * 256 + +p[i];
  }
  return n;
}
function isInNet(host, pattern, mask) {
  var addr = __ipv4(host) === null ? dnsResolve(host) : host;
  var a = __ipv4(addr), p = __ipv4(pattern), m = __ipv4(mask);
  if (a === null || p === null || m === null) return false;
  for (var bit = 2147483648; bit >= 1; bit /= 2) {
    var on = m % (bit * 2) >= bit;
    if (on && (a % (bit * 2) >= bit) != (p % (bit * 2) >= bit)) return false;
  }
  return true;
}
function weekdayRange() { return true; }
function dateRange() { return true; }
function timeRange() { return true; }
function alert() {}
";

/// One entry of a PAC result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Choice {
    Direct,
    /// `PROXY host:port` (or `HTTP`): an HTTP proxy.
    Http(String),
    /// `HTTPS host:port`: an HTTP proxy reached over TLS.
    Https(String),
    /// `SOCKS`, `SOCKS5` or `SOCKS4 host:port`, resolved by the proxy.
    Socks(String),
}

/// `"PROXY a:1; SOCKS5 b:2; DIRECT"`, keeping the entries Haul understands, in order.
pub(crate) fn parse_result(result: &str) -> Vec<Choice> {
    result
        .split(';')
        .filter_map(|entry| {
            let mut words = entry.split_whitespace();
            let kind = words.next()?.to_ascii_uppercase();
            let target = words.next().map(str::to_owned);
            match (kind.as_str(), target) {
                ("DIRECT", _) => Some(Choice::Direct),
                ("PROXY" | "HTTP", Some(t)) => Some(Choice::Http(t)),
                ("HTTPS", Some(t)) => Some(Choice::Https(t)),
                ("SOCKS" | "SOCKS5" | "SOCKS4", Some(t)) => Some(Choice::Socks(t)),
                _ => None,
            }
        })
        .collect()
}

/// Fetched scripts by location, with when they were fetched.
type Scripts = Mutex<HashMap<String, (Arc<str>, Instant)>>;

static SCRIPTS: LazyLock<Scripts> = LazyLock::new(Mutex::default);

/// The script at `location` (a URL, `file://` URL or path), fetched directly and cached.
pub(crate) async fn script(location: &str) -> Result<Arc<str>, String> {
    if let Some((script, at)) = SCRIPTS.lock().unwrap_or_else(PoisonError::into_inner).get(location)
        && at.elapsed() < SCRIPT_TTL
    {
        return Ok(Arc::clone(script));
    }
    let text = fetch(location).await?;
    if text.len() > SCRIPT_LIMIT {
        return Err(format!("PAC script larger than {SCRIPT_LIMIT} bytes"));
    }
    let script: Arc<str> = Arc::from(text);
    SCRIPTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(location.to_owned(), (Arc::clone(&script), Instant::now()));
    Ok(script)
}

async fn fetch(location: &str) -> Result<String, String> {
    let file = match Url::parse(location) {
        Ok(url) if url.scheme() == "file" => {
            url.to_file_path().map_err(|()| format!("bad PAC path {location}"))?
        }
        Ok(url) if matches!(url.scheme(), "http" | "https") => {
            let cfg = crate::HttpConfig { http3: crate::Http3::Off, ..crate::HttpConfig::default() };
            let source = crate::HttpSource::new(url.as_str(), cfg).map_err(|e| e.to_string())?;
            // Boxed: fetching goes through proxy selection, which may ask for a script.
            let (_, body) = Box::pin(source.fetch_document(SCRIPT_LIMIT)).await.map_err(|e| e.to_string())?;
            return Ok(String::from_utf8_lossy(&body).into_owned());
        }
        _ => location.into(),
    };
    tokio::fs::read_to_string(&file).await.map_err(|e| format!("{}: {e}", file.display()))
}

/// Runs `FindProxyForURL` for `url`. Blocks: the script may resolve names.
pub(crate) fn find(script: &str, url: &Url) -> Result<String, String> {
    let js = |e: boa_engine::JsError| e.to_string();
    let mut ctx = Context::default();
    ctx.runtime_limits_mut().set_loop_iteration_limit(LOOP_LIMIT);
    ctx.runtime_limits_mut().set_recursion_limit(256);
    ctx.register_global_callable(js_string!("dnsResolve"), 1, NativeFunction::from_fn_ptr(dns_resolve))
        .map_err(js)?;
    ctx.register_global_callable(js_string!("myIpAddress"), 0, NativeFunction::from_fn_ptr(my_ip_address))
        .map_err(js)?;
    ctx.eval(Source::from_bytes(PRELUDE)).map_err(js)?;
    ctx.eval(Source::from_bytes(script)).map_err(js)?;
    let find = ctx.global_object().get(js_string!("FindProxyForURL"), &mut ctx).map_err(js)?;
    let find = find.as_callable().ok_or("the PAC script has no FindProxyForURL")?;
    // Like browsers, only the origin of `https` URLs is shown to the script.
    let shown = if url.scheme() == "https" { &url[..Position::BeforePath] } else { url.as_str() };
    let host = url.host_str().unwrap_or_default().trim_start_matches('[').trim_end_matches(']');
    let args = [JsValue::from(JsString::from(shown)), JsValue::from(JsString::from(host))];
    let result = find.call(&JsValue::undefined(), &args, &mut ctx).map_err(js)?;
    Ok(result.to_string(&mut ctx).map_err(js)?.to_std_string_escaped())
}

fn dns_resolve(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let host = args.first().cloned().unwrap_or_default().to_string(ctx)?.to_std_string_escaped();
    let found =
        (host.as_str(), 0).to_socket_addrs().ok().and_then(|mut a| a.find(std::net::SocketAddr::is_ipv4));
    Ok(found.map_or_else(JsValue::null, |a| JsValue::from(JsString::from(a.ip().to_string().as_str()))))
}

/// The address this machine would use to reach the internet; no packet is sent.
#[expect(clippy::unnecessary_wraps, reason = "the signature of native functions")]
fn my_ip_address(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    let ip = UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| s.connect("192.0.2.1:9").and_then(|()| s.local_addr()))
        .map_or(IpAddr::from([127, 0, 0, 1]), |a| a.ip());
    Ok(JsValue::from(JsString::from(ip.to_string().as_str())))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCRIPT: &str = r#"
        function FindProxyForURL(url, host) {
            if (isPlainHostName(host) || dnsDomainIs(host, ".intranet.example")) return "DIRECT";
            if (isInNet(host, "10.0.0.0", "255.0.0.0")) return "DIRECT";
            if (shExpMatch(url, "http://*.video.example/*")) return "SOCKS5 socks.example:1080";
            if (localHostOrDomainIs(host, "www.example.org")) return "HTTPS secure.example:443";
            if (url.indexOf("/secret") >= 0) return "PROXY never.example:1";
            return "PROXY proxy.example:3128; DIRECT";
        }"#;

    fn run(url: &str) -> Vec<Choice> {
        parse_result(&find(SCRIPT, &Url::parse(url).unwrap()).unwrap())
    }

    #[test]
    fn evaluates_common_scripts() {
        assert_eq!(run("http://printer/x"), [Choice::Direct]);
        assert_eq!(run("https://a.intranet.example/x"), [Choice::Direct]);
        assert_eq!(run("http://10.1.2.3/x"), [Choice::Direct]);
        assert_eq!(run("http://cdn.video.example/a.mp4"), [Choice::Socks("socks.example:1080".into())]);
        assert_eq!(run("http://www/"), [Choice::Direct], "plain host first");
        assert_eq!(run("https://www.example.org/a"), [Choice::Https("secure.example:443".into())]);
        assert_eq!(
            run("https://files.example.com/secret/a.iso"),
            [Choice::Http("proxy.example:3128".into()), Choice::Direct],
            "https paths are hidden from the script"
        );
    }

    #[test]
    fn bad_scripts_fail_cleanly() {
        let url = Url::parse("http://a.example/").unwrap();
        assert!(find("function FindProxyForURL( {", &url).is_err());
        assert!(find("var x = 1;", &url).is_err());
        assert!(find("function FindProxyForURL(u, h) { while (true) {} }", &url).is_err());
        assert_eq!(parse_result("BOGUS x; PROXY p:1"), [Choice::Http("p:1".into())]);
    }
}
