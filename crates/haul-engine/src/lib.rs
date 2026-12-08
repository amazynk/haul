//! Haul's download engine: splits files across connections, sizes the connection pool, writes to disk.

#![forbid(unsafe_code)]
#![feature(return_type_notation)]
#![cfg_attr(unix, feature(unix_file_vectored_at))]
#![cfg_attr(windows, feature(windows_by_handle))]

mod connect;
mod download;
mod erased;
mod journal;
mod limit;
mod meter;
mod mirrors;
mod pieces;
pub mod ramp;
pub mod scheduler;
mod sink;
mod source;
pub mod speedtest;
mod stream;
mod verify;

pub use connect::connect_addrs;
pub use download::{Download, Error, Options, Outcome, Progress, Throttle};
pub use erased::{DynBody, DynConn, DynSource};
pub use journal::{Checkpoint, Journal, MemoryJournal, PartialFile, boot_id};
pub use limit::Limiter;
pub use mirrors::{MirrorBody, MirrorConn, MirrorStatus, Mirrors};
pub use pieces::Pieces;
pub use sink::{Target, move_to_free_name, part_path};
pub use source::{Body, Connection, Probe, SendConn, SendSource, Source, SourceError, Span, Validator};
pub use stream::{Available, Playhead};
