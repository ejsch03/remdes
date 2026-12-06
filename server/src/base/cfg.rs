use crate::encoder::EncoderConfig;
use crate::*;
use clap::Parser;
use common::{
    udp::Udp,
    util::{get_socket_addr, tick_dur},
};
#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};
use std::{fs::File, net::SocketAddr, time::Duration};

/// The time between frames, at this many a second.
fn parse_tps(s: &str) -> Result<Duration> {
    let tps = s.parse::<f32>()?;

    if tps.is_nan() || tps <= 0.0 {
        bail!("the frame rate must be more than zero")
    } else if tps > 1024.0 {
        bail!("the frame rate can be 1024 at most")
    }
    Ok(tick_dur(tps))
}

/// How much forward error correction to send.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FecSetting {
    /// Follow the packet loss the viewer reports.
    Auto,
    /// A fixed fraction of each frame's packets (0.2 = 20%).
    Fixed(f32),
}

/// Parses `auto` or an error-correction overhead given in percent.
fn parse_fec(s: &str) -> Result<FecSetting> {
    if s.eq_ignore_ascii_case("auto") {
        return Ok(FecSetting::Auto);
    }
    let percent = s.parse::<f32>()?;

    if !(0.0..=100.0).contains(&percent) {
        bail!("FEC must be auto, or between 0 and 100 percent.")
    }
    Ok(FecSetting::Fixed(percent / 100.0))
}

/// Parses a simulated link's capacities, given in Mbps.
fn parse_capacity(s: &str) -> Result<f32> {
    let mbps = s.parse::<f32>()?;

    if mbps.is_nan() || mbps <= 0.0 {
        bail!("Link capacities must be above 0 Mbps.")
    }
    Ok(mbps)
}

/// Parses a bitrate given in Mbps.
fn parse_bitrate(s: &str) -> Result<f32> {
    let mbps = s.parse::<f32>()?;

    // HEVC's highest level ends at 800 Mbps.
    if !(0.1..=800.0).contains(&mbps) {
        bail!("Bitrate must be between 0.1 and 800 Mbps.")
    }
    Ok(mbps)
}

/// Opens the file given with `--dump`, once: streams that start later continue it.
fn create_dump(path: &str) -> Result<Arc<File>> {
    Ok(Arc::new(File::create(path)?))
}

#[derive(Parser, Debug)]
pub struct Config {
    /// Target window whose title contains the given substring.
    #[cfg(windows)]
    #[arg(short, long)]
    window: String,

    /// Capture this PipeWire video node instead of asking the desktop which screen or
    /// window to share.
    #[cfg(target_os = "linux")]
    #[arg(long)]
    node: Option<u32>,

    /// Treat `--node` as a window's, to test sharing only its app's sound.
    #[cfg(target_os = "linux")]
    #[arg(long, hide = true, requires = "node")]
    node_is_window: bool,

    /// `--node` gives its cursor as metadata (KWin's zkde_screencast with pointer mode
    /// metadata, say), for tests.
    #[cfg(target_os = "linux")]
    #[arg(long, hide = true, requires = "node")]
    node_cursor_meta: bool,

    /// Local UDP address, where viewers connect [default: 127.0.0.1:54287; with
    /// --open-port, port 54287 of any].
    #[arg(long)]
    lu: Option<SocketAddr>,

    /// Ask the router to forward the port to this computer (by PCP, NAT-PMP or UPnP), so that
    /// viewers on the internet can connect straight to it, at the address this prints. Needs a
    /// password.
    #[arg(long)]
    open_port: bool,

    /// The password viewers need. Each address gets 8 wrong guesses, and one more every
    /// 6 hours. Better given in the environment, which other users can't see.
    #[arg(long, env = "REMDES_PASSWORD", hide_env_values = true)]
    password: Option<String>,

    /// A second password, for guests: it lets viewers watch, but never join as admin.
    /// Viewers tick "Guest password" to give it. It takes --password, and must be another.
    #[arg(long, env = "REMDES_WATCH_PASSWORD", hide_env_values = true)]
    watch_password: Option<String>,

    /// Let an admin control this computer's mouse and keyboard (and lend that to other
    /// viewers). Viewers join to watch; one that asks to join as admin needs a device on the
    /// list of admins (admins.txt in the state folder, see --enroll-admin), and a one-time
    /// code from an authenticator app after the password (see --setup-2fa). A device that
    /// gave one needs none for a week after. Each address gets 3 wrong codes, and one more
    /// every 6 hours. The tray menu turns control on and off.
    #[arg(long)]
    control: bool,

    /// Put the next device that joins as admin (with the password and a one-time code) on
    /// the list of admins: for a device's first time.
    #[arg(long)]
    enroll_admin: bool,

    /// Show how to add this server to an authenticator app (Google Authenticator, say),
    /// setting up its secret if there's none, and quit.
    #[arg(long)]
    setup_2fa: bool,

    /// The same with a new secret: codes from the old one stop working.
    #[arg(long, conflicts_with = "setup_2fa")]
    reset_2fa: bool,

    /// Let the computer sleep while the server runs (viewers can't connect while it sleeps).
    #[cfg(target_os = "linux")]
    #[arg(long)]
    allow_sleep: bool,

    /// The most frames per second to share (fewer if the screen shows fewer).
    #[arg(short, long, default_value = "240", value_parser = parse_tps)]
    tps: Duration,

    /// Target bitrate in Mbps. It drops while the network can't carry it, and recovers after.
    #[arg(short, long, default_value = "20", value_parser = parse_bitrate)]
    bitrate: f32,

    /// Keep the bitrate fixed even when the network can't carry it, instead of lowering
    /// it until queues on the way clear.
    #[arg(long)]
    no_congestion_control: bool,

    /// The GPU to encode on: its render node, such as /dev/dri/renderD128 [default: an
    /// NVIDIA GPU if there's one (NVENC), else the first that encodes HEVC with VA-API, as
    /// Intel's and AMD's do].
    #[cfg(target_os = "linux")]
    #[arg(long)]
    gpu: Option<PathBuf>,

    /// Encoder preset, from 1 (fastest) to 7 (best quality).
    #[arg(short, long, default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=7))]
    preset: u8,

    /// Encode full-resolution color (HEVC 4:4:4) for sharper colored text.
    #[arg(long)]
    yuv444: bool,

    /// Send each frame once it's all encoded, instead of each of its slices as soon as
    /// NVENC has it (on GPUs that can).
    #[arg(long)]
    whole_frames: bool,

    /// Forward error correction: recovery packets added to each frame, so losing up to
    /// that many of its packets costs nothing. "auto" sizes them to the packet loss the
    /// viewer reports, down to none once the network has stayed clean long enough to go
    /// without; a number is a fixed percentage of each frame's packets (0 disables).
    #[arg(long, default_value = "auto", value_parser = parse_fec)]
    fec: FecSetting,

    /// Don't show the tray icon, whose menu switches to another screen or window.
    #[cfg(target_os = "linux")]
    #[arg(long)]
    no_tray: bool,

    /// Start without sound (on Linux, the tray icon can turn it on).
    #[arg(long)]
    no_audio: bool,

    /// Share the sound of this PipeWire node (an application's stream, or a device)
    /// instead of the sound of what's shared.
    #[cfg(target_os = "linux")]
    #[arg(long)]
    audio_node: Option<u32>,

    /// Also write the encoded stream to this file (raw HEVC, playable with ffplay or mpv).
    #[arg(long, value_parser = create_dump)]
    dump: Option<Arc<File>>,

    /// Drop this percentage of packets on purpose, to test loss recovery.
    #[arg(long, hide = true, default_value_t = 0.0)]
    simulate_loss: f32,

    /// Send through a simulated bottleneck, to test congestion control: its capacity in
    /// Mbps, or a comma-separated list of capacities that last 10 seconds each.
    #[arg(long, hide = true, value_delimiter = ',', value_parser = parse_capacity)]
    simulate_link: Vec<f32>,

    /// Keep the GPU busy this percentage of the time, to see whether that keeps its clocks
    /// (and encoding) up.
    #[cfg(target_os = "linux")]
    #[arg(long, hide = true, value_parser = clap::value_parser!(u8).range(1..=100))]
    warm_gpu: Option<u8>,
}

impl Config {
    #[cfg(windows)]
    pub const fn window(&self) -> &str {
        self.window.as_str()
    }

    #[cfg(target_os = "linux")]
    pub fn gpu(&self) -> Option<&Path> {
        self.gpu.as_deref()
    }

    #[cfg(target_os = "linux")]
    pub const fn warm_gpu(&self) -> Option<u8> {
        self.warm_gpu
    }

    #[cfg(target_os = "linux")]
    pub const fn node(&self) -> Option<u32> {
        self.node
    }

    #[cfg(target_os = "linux")]
    pub const fn node_is_window(&self) -> bool {
        self.node_is_window
    }

    #[cfg(target_os = "linux")]
    pub const fn node_cursor_meta(&self) -> bool {
        self.node_cursor_meta
    }

    #[cfg(target_os = "linux")]
    pub const fn tray(&self) -> bool {
        !self.no_tray
    }

    pub const fn audio(&self) -> bool {
        !self.no_audio
    }

    #[cfg(target_os = "linux")]
    pub const fn audio_node(&self) -> Option<u32> {
        self.audio_node
    }

    /// The fraction of packets to drop on purpose.
    pub fn simulate_loss(&self) -> f32 {
        (self.simulate_loss / 100.0).clamp(0.0, 1.0)
    }

    /// Whether to let viewers control the computer from the start.
    pub const fn control(&self) -> bool {
        self.control
    }

    /// Whether the next admin goes on the list of admins.
    pub const fn enroll_admin(&self) -> bool {
        self.enroll_admin
    }

    /// Whether to set up 2FA and quit: `Some(true)` with a new secret.
    pub const fn setup_2fa(&self) -> Option<bool> {
        match (self.setup_2fa, self.reset_2fa) {
            (_, true) => Some(true),
            (true, false) => Some(false),
            _ => None,
        }
    }

    #[cfg(target_os = "linux")]
    pub const fn allow_sleep(&self) -> bool {
        self.allow_sleep
    }

    /// The password viewers need; empty if there's none.
    pub fn password(&self) -> &str {
        self.password.as_deref().unwrap_or_default()
    }

    /// The password for watching only; empty if there's none.
    pub fn watch_password(&self) -> &str {
        self.watch_password.as_deref().unwrap_or_default()
    }

    /// The socket everything goes through.
    pub fn bind(&self) -> Result<Udp> {
        let udp = match self.lu {
            Some(addr) => Udp::bind(addr),
            None if self.open_port => Udp::bind_any(UDP_PORT),
            None => Udp::bind(get_socket_addr(UDP_PORT)),
        };
        udp.context("opening the UDP socket (is the server running already?)")
    }

    /// Whether to ask the router to forward the port.
    pub const fn open_port(&self) -> bool {
        self.open_port
    }

    pub const fn tps(&self) -> Duration {
        self.tps
    }

    /// Capture rate in whole frames per second.
    pub fn fps(&self) -> u32 {
        ((1.0 / self.tps.as_secs_f64()).round() as u32).max(1)
    }

    /// The configured bitrate in bits per second.
    fn bitrate(&self) -> u32 {
        (self.bitrate * 1e6) as u32
    }

    pub fn encoder(&self) -> EncoderConfig {
        EncoderConfig {
            bitrate: self.bitrate(),
            fps: self.fps(),
            preset: self.preset,
            yuv444: self.yuv444,
            whole_frames: self.whole_frames,
        }
    }

    pub fn send_config(&self) -> SendConfig {
        SendConfig {
            congestion_control: !self.no_congestion_control,
            fec: self.fec,
            dump: self.dump.clone(),
            simulate_loss: self.simulate_loss(),
            simulate_link: self.simulate_link.clone(),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self::parse()
    }
}
