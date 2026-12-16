//! Domain types shared by every Haul crate. No IO lives here.

#![forbid(unsafe_code)]

mod category;
mod checksum;
mod id;
mod link;
mod login;
mod media;
mod range;
mod range_set;
mod rate;
mod tunnel;

pub use category::Category;
pub use checksum::{BadChecksum, Checksum, HashAlgo};
pub use id::TaskId;
pub use link::{link_key, same_http_origin};
pub use login::Credentials;
pub use media::{MediaSpec, StreamFormat};
pub use range::ByteRange;
pub use range_set::RangeSet;
pub use rate::Rate;
pub use tunnel::{Tunnel, TunnelKind};

/// The publisher's website, linked from the app beside the community.
pub const WEBSITE_URL: &str = "https://amazynk.com/";

/// Invite to the community Discord server, shown in `--help`, the sidebar, About, the Help menu
/// and beside a failure.
pub const DISCORD_URL: Option<&str> = Some("https://amazynk.com/discord/?source=haul");

/// Whether sharing downloads between nearby computers is offered. It is hidden until it has been
/// tried between real machines: Settings leaves the page out and the app doesn't start the
/// service, even where an earlier build had it switched on.
pub const NEARBY_COMPUTERS: bool = false;
