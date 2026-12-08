//! LAN sharing as clients see it.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LanView {
    pub enabled: bool,
    /// This instance's short fingerprint (`AB12-CD34-...`), to compare when pairing.
    pub fingerprint: Option<String>,
    /// Where this instance listens (`ip:port`; the port others pair with).
    pub addr: Option<String>,
    /// The code another instance enters to pair, while pairing is open.
    pub pairing_code: Option<String>,
    /// Unix seconds when pairing closes.
    pub pairing_expires: Option<u64>,
    pub peers: Vec<LanPeer>,
    /// Instances seen on the network.
    pub discovered: Vec<LanFound>,
    /// Bytes sent to peers since LAN sharing started.
    pub served_bytes: u64,
    /// Why LAN sharing or the last pairing failed.
    pub error: Option<String>,
}

/// A paired instance.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LanPeer {
    pub name: String,
    /// Full fingerprint (hex), for [`crate::Command::LanUnpair`].
    pub fingerprint: String,
    pub short: String,
    pub addr: Option<String>,
    /// Seen on the network now.
    pub online: bool,
}

/// An instance seen on the network.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LanFound {
    pub name: String,
    pub fingerprint: String,
    pub short: String,
    /// `ip:port`, for [`crate::Command::LanPair`].
    pub addrs: Vec<String>,
    pub paired: bool,
}
