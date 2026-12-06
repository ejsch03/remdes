use crate::*;
use clap::Parser;
use common::udp::Udp;
use std::net::SocketAddr;

#[derive(Parser, Clone, Debug)]
pub struct Config {
    /// The sharer's address: a host name or IP, and its port if not 54287. Connects right
    /// away; without it, the window asks.
    #[arg(long, alias = "rt", value_name = "ADDRESS")]
    ru: Option<String>,

    /// Local UDP address [default: any interface, any free port].
    #[arg(long)]
    lu: Option<SocketAddr>,

    /// Hardware decoder: auto, none (decode on the CPU), or an FFmpeg device type
    /// such as d3d11va, vaapi, cuda, vulkan or videotoolbox.
    #[arg(long, default_value = "auto")]
    hwdec: String,

    /// Don't play the sharer's audio.
    #[arg(long)]
    no_audio: bool,

    /// The sharer's password, if it has one. Better given in the environment, which
    /// other users can't see.
    #[arg(long, env = "REMDES_PASSWORD", hide_env_values = true)]
    password: Option<String>,

    /// The password is the sharer's one for guests (its --watch-password), which lets this
    /// viewer watch, never join as admin.
    #[arg(long)]
    watch: bool,

    /// Join as admin, to control the sharer (and lend that to others): it takes a device the
    /// sharer lets in as admin, and a one-time code from the authenticator app after the
    /// password.
    #[arg(long, conflicts_with = "watch")]
    admin: bool,

    /// A one-time code from the authenticator app, to join as admin (the window asks for one
    /// otherwise).
    #[arg(long, hide = true)]
    code: Option<String>,

    /// Print this device's ID, which sharers know it by (to put it on a sharer's list of
    /// admins), and quit.
    #[arg(long)]
    device_id: bool,
}

impl Config {
    /// The sharer's address as given (`--ru`, or typed into the window).
    pub fn sharer(&self) -> Option<&str> {
        self.ru.as_deref()
    }

    /// The same settings, for connecting to `address` with `password` (the one for guests,
    /// if `watch`), as admin if `admin`.
    pub fn connecting_to(&self, address: &str, password: &str, watch: bool, admin: bool) -> Self {
        Self {
            ru: Some(address.trim().to_owned()),
            password: Some(password.to_owned()),
            watch,
            admin,
            ..self.clone()
        }
    }

    /// Whether the password is the sharer's one for guests.
    pub const fn watch(&self) -> bool {
        self.watch
    }

    /// Whether to join as admin.
    pub const fn admin(&self) -> bool {
        self.admin
    }

    /// Whether to print the device's ID, and quit.
    pub const fn device_id(&self) -> bool {
        self.device_id
    }

    /// The socket to receive the stream with: on any interface, with any free port, by
    /// default.
    pub fn bind(&self) -> Result<Udp> {
        let udp = match self.lu {
            Some(addr) => Udp::bind(addr).with_context(|| format!("binding to {addr}"))?,
            None => Udp::bind_any(0).context("opening a UDP socket")?,
        };
        Ok(udp)
    }

    pub fn hwdec(&self) -> &str {
        &self.hwdec
    }

    pub const fn audio(&self) -> bool {
        !self.no_audio
    }

    /// A one-time code to give a sharer that asks for one first.
    pub fn code(&self) -> Option<&str> {
        self.code.as_deref()
    }

    pub fn password(&self) -> Option<&str> {
        self.password.as_deref().filter(|p| !p.is_empty())
    }
}
