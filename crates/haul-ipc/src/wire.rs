use serde::{Deserialize, Serialize};

use crate::{AddRequest, Added, Command, Snapshot};

/// Bumped whenever the wire format changes; both ends must match exactly.
pub(crate) const PROTOCOL: u32 = 8;

/// Sent first by each side: postcard isn't self-describing, so peers must be the same build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: u32,
    /// Crate version of the sender.
    pub version: String,
}

impl Hello {
    pub(crate) fn ours() -> Self {
        Self { protocol: PROTOCOL, version: env!("CARGO_PKG_VERSION").to_owned() }
    }

    pub(crate) fn compatible(&self, other: &Self) -> bool {
        self == other
    }
}

/// Client to app. Every request but `Hello` is answered with `Ack` (`Added` for `Add`) or
/// `Error`, in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Request {
    Hello(Hello),
    Command(Box<Command>),
    /// [`Command::Add`], answered once the host has taken it with what came of it; a
    /// subscriber gets the snapshot showing it first.
    Add(Box<AddRequest>),
    /// Sends the current snapshot, then every change, then the `Ack`.
    Subscribe,
    /// Raises the main window.
    Show,
    Ping,
    Review(Vec<crate::ReviewLink>),
}

/// App to client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) enum Response {
    Hello(Hello),
    Snapshot(Box<Snapshot>),
    Ack,
    Added(Added),
    Error(String),
}
