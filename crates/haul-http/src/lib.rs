//! HTTP/1.1, HTTP/2 and HTTP/3 source for the Haul engine, on hyper and rustls.

#![forbid(unsafe_code)]

mod auth;
mod desktop;
mod disposition;
mod headers;
mod pac;
mod pool;
mod proxy;
mod quic;
mod source;
pub mod speedtest;

pub use pool::{HttpPool, Streamed};
pub use proxy::{Proxy, tunnel};
pub use source::{Http3, HttpBody, HttpConfig, HttpConn, HttpSource, Version, parse_certificates};
