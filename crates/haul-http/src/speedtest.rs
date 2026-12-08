use std::time::Duration;

use haul_engine::{SourceError, speedtest};
use tokio::task::JoinSet;

use crate::{HttpConfig, HttpSource};

/// Public endpoints that serve large bodies for throughput testing.
pub const ENDPOINTS: &[&str] = &[
    // Cloudflare refuses bodies above ~25 MB; streams simply refetch.
    "https://speed.cloudflare.com/__down?bytes=25000000",
    "https://nbg1-speed.hetzner.com/10GB.bin",
    "https://ash-speed.hetzner.com/10GB.bin",
    "https://proof.ovh.net/files/10Gb.dat",
];

/// Reachable endpoints, lowest latency first.
pub async fn rank_endpoints(
    endpoints: &[&str],
    cfg: &HttpConfig,
) -> Result<Vec<(String, Duration)>, SourceError> {
    let mut probes = JoinSet::new();
    for &url in endpoints {
        let (url, cfg) = (url.to_owned(), cfg.clone());
        probes.spawn(async move {
            let source = HttpSource::new(&url, cfg)?;
            let rtt = tokio::time::timeout(Duration::from_secs(3), speedtest::latency(&source, 1))
                .await
                .map_err(|_| SourceError::Stalled)??;
            Ok::<_, SourceError>((url, rtt))
        });
    }
    let mut ranked = Vec::new();
    let mut last_error = None;
    while let Some(joined) = probes.join_next().await {
        match joined.map_err(|e| SourceError::Protocol(e.to_string())).flatten() {
            Ok(found) => ranked.push(found),
            Err(e) => last_error = Some(e),
        }
    }
    ranked.sort_by_key(|(_, rtt)| *rtt);
    match (ranked.is_empty(), last_error) {
        (true, Some(e)) => Err(e),
        (true, None) => Err(SourceError::Protocol("no speed test endpoints".into())),
        (false, _) => Ok(ranked),
    }
}
