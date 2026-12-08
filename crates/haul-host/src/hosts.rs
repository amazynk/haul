//! Per-host profiles: what Haul learned about each server, and the user's overrides.

use std::collections::BTreeMap;

use haul_engine::Outcome;
use haul_ipc::{HostInfo, HostProfile};
use haul_store::Store;
use haul_types::Rate;
use serde::{Deserialize, Serialize};

const KEY: &str = "host_learned";

/// Learned from finished downloads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Learned {
    pub(crate) best_connections: Option<u32>,
    pub(crate) server_cap: Option<u32>,
    pub(crate) best_rate: Option<Rate>,
    pub(crate) downloads: u32,
}

#[derive(Debug, Default)]
pub(crate) struct Hosts {
    learned: BTreeMap<String, Learned>,
}

impl Hosts {
    pub(crate) fn load(store: &Store) -> Self {
        Self { learned: store.setting(KEY).ok().flatten().unwrap_or_default() }
    }

    pub(crate) fn get(&self, host: &str) -> Option<&Learned> {
        self.learned.get(host)
    }

    /// Remembers how a finished download went.
    pub(crate) fn learn(&mut self, store: &Store, host: &str, outcome: &Outcome) {
        let entry = self.learned.entry(host.to_owned()).or_default();
        let cap = outcome.throttle.and_then(|t| t.cap).map(to_u32);
        let peak = to_u32(outcome.peak_connections).max(1);
        entry.server_cap = cap.or(entry.server_cap.filter(|_| outcome.throttle.is_some()));
        entry.best_connections = Some(cap.map_or(peak, |c| c.min(peak)));
        if outcome.bytes >= 1 << 20 {
            let rate = Rate::measured(outcome.bytes, outcome.elapsed);
            entry.best_rate = Some(entry.best_rate.map_or(rate, |r| r.max(rate)));
        }
        entry.downloads = entry.downloads.saturating_add(1);
        if let Err(e) = store.set_setting(KEY, &self.learned) {
            tracing::warn!(error = %e, "could not save host profiles");
        }
    }

    /// Every host with something learned or a profile, for clients.
    pub(crate) fn infos(&self, profiles: &[HostProfile]) -> Vec<HostInfo> {
        let mut out: BTreeMap<&str, HostInfo> = BTreeMap::new();
        for (host, l) in &self.learned {
            out.insert(
                host,
                HostInfo {
                    host: host.clone(),
                    best_connections: l.best_connections,
                    server_cap: l.server_cap,
                    best_rate: l.best_rate,
                    downloads: l.downloads,
                    profile: None,
                },
            );
        }
        for p in profiles {
            let info = out
                .entry(&p.host)
                .or_insert_with(|| HostInfo { host: p.host.clone(), ..HostInfo::default() });
            info.profile = Some(p.clone());
        }
        out.into_values().collect()
    }
}

/// The profile for `host`: its own, else its closest parent domain's.
pub(crate) fn profile_for<'a>(profiles: &'a [HostProfile], host: &str) -> Option<&'a HostProfile> {
    profiles
        .iter()
        .filter(|p| {
            let p = p.host.trim().trim_end_matches('.');
            !p.is_empty()
                && (host.eq_ignore_ascii_case(p)
                    || host.len() > p.len()
                        && host.to_ascii_lowercase().ends_with(&format!(".{}", p.to_ascii_lowercase())))
        })
        .max_by_key(|p| p.host.len())
}

fn to_u32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closest_profile_wins() {
        let p = |h: &str| HostProfile { host: h.into(), ..HostProfile::default() };
        let profiles = [p("example.com"), p("dl.example.com"), p("")];
        assert_eq!(profile_for(&profiles, "a.dl.example.com").unwrap().host, "dl.example.com");
        assert_eq!(profile_for(&profiles, "Example.com").unwrap().host, "example.com");
        assert!(profile_for(&profiles, "badexample.com").is_none());
    }
}
