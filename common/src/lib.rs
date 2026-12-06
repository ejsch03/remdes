pub mod auth;
pub mod congestion;
pub mod crypt;
pub mod cursor;
pub mod device;
pub mod dial;
pub mod gate;
pub mod handshake;
pub mod input;
pub mod proto;
pub mod remember;
pub mod roster;
pub mod router;
pub mod token;
pub mod udp;
pub mod util;

pub use anyhow::*;

use std::time::Duration;

/// The sharer's UDP port, which everything goes through.
pub const UDP_PORT: u16 = 54287;

pub const SECOND: Duration = Duration::from_secs(1);
