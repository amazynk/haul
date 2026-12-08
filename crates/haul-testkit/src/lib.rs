//! Deterministic HTTP/1.1, HTTP/2 and HTTP/3 server with configurable misbehaviour, for engine tests and benches.

#![forbid(unsafe_code)]

mod auth;
mod h3;
pub mod load;
pub mod pattern;
mod proxy;
mod range;
mod server;

pub use auth::{Login, Scheme};
pub use load::Load;
pub use proxy::{Proxy, ProxyStats};
pub use server::{Document, QuirkServer, Quirks, Stats};
