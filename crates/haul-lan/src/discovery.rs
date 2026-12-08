use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex, PoisonError},
};

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};

use crate::identity::Fingerprint;

const SERVICE: &str = "_haul-lan._tcp.local.";

/// Another Haul instance seen on the network; paired or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub fingerprint: Fingerprint,
    pub name: String,
    pub addrs: Vec<SocketAddr>,
}

pub(crate) type Seen = Arc<Mutex<HashMap<Fingerprint, Found>>>;

/// Advertises this instance over mDNS and listens for others. Only a name and certificate
/// fingerprint are announced; nothing can be fetched without pairing.
pub(crate) struct Discovery {
    daemon: ServiceDaemon,
}

impl std::fmt::Debug for Discovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Discovery").finish_non_exhaustive()
    }
}

impl Discovery {
    pub(crate) fn start(
        name: &str,
        fingerprint: Fingerprint,
        port: u16,
        seen: Seen,
    ) -> Result<Self, mdns_sd::Error> {
        let daemon = ServiceDaemon::new()?;
        let id = &fingerprint.hex()[..16];
        let properties = HashMap::from([
            ("fp".to_owned(), fingerprint.hex()),
            ("name".to_owned(), name.chars().take(60).collect::<String>()),
        ]);
        let info = ServiceInfo::new(
            SERVICE,
            &format!("haul-{id}"),
            &format!("haul-{id}.local."),
            "",
            port,
            properties,
        )?
        .enable_addr_auto();
        daemon.register(info)?;
        let events = daemon.browse(SERVICE)?;
        let thread = std::thread::Builder::new().name("haul-lan-mdns".into()).spawn(move || {
            while let Ok(event) = events.recv() {
                record(&seen, fingerprint, event);
            }
        });
        if let Err(e) = thread {
            let _ = daemon.shutdown();
            return Err(mdns_sd::Error::Msg(e.to_string()));
        }
        Ok(Self { daemon })
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        let _ = self.daemon.shutdown();
    }
}

fn record(seen: &Seen, own: Fingerprint, event: ServiceEvent) {
    let mut seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
    match event {
        ServiceEvent::ServiceResolved(service) => {
            let Some(fingerprint) = service.get_property_val_str("fp").and_then(|f| f.parse().ok()) else {
                return;
            };
            if fingerprint == own {
                return;
            }
            let mut addrs: Vec<SocketAddr> =
                service.addresses.iter().map(|ip| SocketAddr::new(ip.to_ip_addr(), service.port)).collect();
            addrs.sort_by_key(|a| (!a.is_ipv4(), *a));
            let name = service.get_property_val_str("name").unwrap_or_default().to_owned();
            seen.insert(fingerprint, Found { fingerprint, name, addrs });
        }
        ServiceEvent::ServiceRemoved(_, fullname) => {
            seen.retain(|fp, _| !fullname.starts_with(&format!("haul-{}.", &fp.hex()[..16])));
        }
        _ => {}
    }
}
