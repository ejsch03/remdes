//! What's remembered between runs: the last address, the sharers saved, names given to
//! other viewers' devices, and the options. Never a password (see [`crate::keys`]). The
//! device's key, which sharers know it by, is kept next to them (see [`device_key`]).

use common::{device::DeviceKey, proto::Quality, remember::hex, remember::unhex};
use std::{fs, path::PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub address: String,
    pub audio: bool,
    pub quality: Quality,
    pub full_screen: bool,
    /// Sharers to connect to with a click.
    pub servers: Vec<Server>,
    /// While the viewer controls the sharer, its own pointer shows, shaped as the sharer's,
    /// rather than the sharer's in the pictures.
    pub local_cursor: bool,
    /// For games: every frame, in plain color, whatever `quality` says of those, and the
    /// mouse's motion for games that take it (see [`Settings::wishes`]).
    pub game_mode: bool,
    /// The frame rate and latency show in a corner while watching...
    pub show_stats: bool,
    /// ...with a background this many percent see-through, while the mouse and keyboard are
    /// the sharer's.
    pub corner_transparency: u8,
    /// Names given to other viewers' devices (by `DeviceId::number`).
    pub names: Vec<(u64, String)>,
}

/// A saved sharer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Server {
    /// What the list calls it (its address if empty).
    pub alias: String,
    pub address: String,
    /// The password is the sharer's one for guests.
    pub watch: bool,
    /// Join it as admin.
    pub admin: bool,
    /// Its password is in the keyring.
    pub saved_password: bool,
}

impl Server {
    /// What the list calls it.
    pub fn label(&self) -> &str {
        match self.alias.trim() {
            "" => self.address.trim(),
            alias => alias,
        }
    }

    /// Whether it's at `address`, however that's written.
    pub fn is_at(&self, address: &str) -> bool {
        self.address.trim().eq_ignore_ascii_case(address.trim())
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            address: String::new(),
            audio: true,
            quality: Quality::default(),
            full_screen: false,
            servers: Vec::new(),
            local_cursor: true,
            game_mode: false,
            show_stats: true,
            corner_transparency: 30,
            names: Vec::new(),
        }
    }
}

/// `remdes/client.txt` in the user's settings folder.
fn path() -> Option<PathBuf> {
    Some(folder()?.join("client.txt"))
}

/// The device's key, which proves to sharers which device this is (see `common::device`):
/// made once, and kept in `remdes/device-key` in the user's settings folder, which only the
/// user may read. Without it, the device is another each time.
pub fn device_key() -> DeviceKey {
    match folder() {
        Some(folder) => device_key_at(&folder.join("device-key")),
        None => DeviceKey::new(),
    }
}

/// The device's key kept at `path`, made if there's none.
fn device_key_at(path: &std::path::Path) -> DeviceKey {
    let kept = fs::read_to_string(path).ok();
    if let Some(seed) = kept.as_deref().and_then(|text| unhex(text.trim())) {
        return DeviceKey::from_seed(seed);
    }
    let key = DeviceKey::new();
    if let Err(e) = save_private(path, &hex(&key.seed())) {
        eprintln!(
            "Can't keep the device's key in {} ({e}), so sharers take it for another device each time",
            path.display()
        );
    }
    key
}

/// Writes a file only the user may read (on Windows, the settings folder is the user's
/// own).
fn save_private(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    std::io::Write::write_all(&mut options.open(path)?, text.as_bytes())
}

/// `remdes` in the user's settings folder.
fn folder() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(target_os = "macos")]
    let base = std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("Library/Application Support"));
    #[cfg(all(unix, not(target_os = "macos")))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")));
    Some(base?.join("remdes"))
}

impl Settings {
    pub fn load() -> Self {
        let text = path().and_then(|path| fs::read_to_string(path).ok());
        text.map_or_else(Self::default, |text| Self::read(&text))
    }

    /// The name given to a viewer's device, if any.
    pub fn name_of(&self, device: u64) -> Option<&str> {
        let name = self.names.iter().find(|(d, _)| *d == device && device != 0);
        name.map(|(_, name)| name.as_str())
    }

    /// Names a viewer's device; an empty name forgets it.
    pub fn name(&mut self, device: u64, name: &str) {
        self.names.retain(|(d, _)| *d != device);
        let name = name.trim();
        if device != 0 && !name.is_empty() {
            self.names.push((device, one_line(name)));
        }
    }

    /// The saved sharer at `address`, if any.
    pub fn server(&self, address: &str) -> Option<&Server> {
        self.servers.iter().find(|server| server.is_at(address))
    }

    /// Saves a sharer, in place of the one at its address (or at `replacing`'s).
    pub fn keep_server(&mut self, server: Server, replacing: Option<&str>) {
        let server = Server {
            alias: one_line(server.alias.trim()),
            address: server.address.trim().to_owned(),
            ..server
        };
        let at = |s: &Server| s.is_at(&server.address) || replacing.is_some_and(|a| s.is_at(a));
        let Some(i) = self.servers.iter().position(at) else {
            self.servers.push(server);
            return;
        };
        // Any other at the same address goes.
        let mut j = 0;
        self.servers.retain(|s| {
            j += 1;
            j - 1 == i || !s.is_at(&server.address)
        });
        self.servers[i] = server;
    }

    /// Saves, if it can; forgetting is no reason to stop.
    pub fn save(&self) {
        let Some(path) = path() else { return };
        let saved = path
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::write(&path, self.text()));
        if let Err(e) = saved {
            log::warn!("can't save {}: {e}", path.display());
        }
    }

    /// Makes sense of what [`Settings::text`] made, or someone else.
    fn read(text: &str) -> Self {
        let mut settings = Self::default();
        for (key, value) in text.lines().filter_map(|line| line.split_once('=')) {
            let value = value.trim();
            match key.trim() {
                "address" => settings.address = value.to_owned(),
                "audio" => settings.audio = value != "false",
                "lines" => settings.quality.lines = value.parse().unwrap_or_default(),
                "fps" => settings.quality.fps = value.parse().unwrap_or_default(),
                "kbps" => settings.quality.kbps = value.parse().unwrap_or_default(),
                "full_color" => settings.quality.full_color = value == "true",
                "full_screen" => settings.full_screen = value == "true",
                "local_cursor" => settings.local_cursor = value != "false",
                "game_mode" => settings.game_mode = value == "true",
                "show_stats" => settings.show_stats = value != "false",
                "corner_transparency" => {
                    if let std::result::Result::Ok(percent) = value.parse::<u8>() {
                        settings.corner_transparency = percent.min(100);
                    }
                }
                "server" => settings.servers.extend(read_server(value)),
                "name" => {
                    if let Some((device, name)) = value.split_once(' ')
                        && let std::result::Result::Ok(device) = u64::from_str_radix(device, 16)
                    {
                        settings.name(device, name);
                    }
                }
                _ => {}
            }
        }
        settings
    }

    /// What to ask sharers for. Game mode takes every frame, which games need to feel quick,
    /// and plain color (4:2:0), which they hardly look different in, but which is quicker to
    /// encode and decode (by 1.5 to 2 ms each at 1440p) and takes fewer bits.
    pub const fn wishes(&self) -> Quality {
        match self.game_mode {
            true => Quality {
                fps: 0,
                full_color: false,
                ..self.quality
            },
            false => self.quality,
        }
    }

    fn text(&self) -> String {
        let Quality {
            lines,
            fps,
            kbps,
            full_color,
        } = self.quality;
        let mut text = format!(
            "address={}\naudio={}\nlines={lines}\nfps={fps}\nkbps={kbps}\n\
             full_color={full_color}\nfull_screen={}\nlocal_cursor={}\ngame_mode={}\n\
             show_stats={}\ncorner_transparency={}\n",
            self.address.trim(),
            self.audio,
            self.full_screen,
            self.local_cursor,
            self.game_mode,
            self.show_stats,
            self.corner_transparency,
        );
        for server in &self.servers {
            let flags: String = [
                (server.watch, 'w'),
                (server.saved_password, 'p'),
                (server.admin, 'a'),
            ]
            .into_iter()
            .filter_map(|(is, flag)| is.then_some(flag))
            .collect();
            let flags = if flags.is_empty() { "-".into() } else { flags };
            let (address, alias) = (server.address.trim(), one_line(server.alias.trim()));
            text += &format!("server={flags} {address} {alias}\n");
        }
        for (device, name) in &self.names {
            text += &format!("name={device:016x} {}\n", one_line(name));
        }
        text
    }
}

/// A `server=` line's value: its flags, address, and alias.
fn read_server(value: &str) -> Option<Server> {
    let mut parts = value.splitn(3, ' ');
    let (flags, address) = (parts.next()?, parts.next()?);
    if address.is_empty() {
        return None;
    }
    Some(Server {
        alias: parts.next().unwrap_or_default().trim().to_owned(),
        address: address.to_owned(),
        watch: flags.contains('w'),
        admin: flags.contains('a'),
        saved_password: flags.contains('p'),
    })
}

/// Text that can't break a line in two.
fn one_line(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_mode_takes_every_frame_in_plain_color() {
        let mut settings = Settings {
            quality: Quality {
                lines: 720,
                fps: 30,
                kbps: 5000,
                full_color: true,
            },
            ..Settings::default()
        };
        assert_eq!(settings.wishes(), settings.quality);
        settings.game_mode = true;
        let wishes = Quality {
            lines: 720,
            fps: 0,
            kbps: 5000,
            full_color: false,
        };
        assert_eq!(settings.wishes(), wishes);
        // The choices come back when it's off again.
        assert_eq!(settings.quality.fps, 30);
    }

    #[test]
    fn settings_read_as_written() {
        let settings = Settings {
            address: "someone@example.org=1".into(),
            audio: false,
            quality: Quality {
                lines: 1080,
                fps: 60,
                kbps: 10_000,
                full_color: true,
            },
            full_screen: true,
            servers: vec![
                Server {
                    alias: "My desktop, at home".into(),
                    address: "203.0.113.5".into(),
                    watch: false,
                    admin: true,
                    saved_password: true,
                },
                Server {
                    alias: String::new(),
                    address: "friend.example.org:54300".into(),
                    watch: true,
                    admin: false,
                    saved_password: false,
                },
            ],
            local_cursor: false,
            game_mode: true,
            show_stats: false,
            corner_transparency: 85,
            names: vec![(1, "Sam's laptop".into()), (u64::MAX, "x".into())],
        };
        assert_eq!(Settings::read(&settings.text()), settings);
        let settings = Settings::default();
        assert_eq!(Settings::read(&settings.text()), settings);
    }

    #[test]
    fn sharers_are_kept_once_for_each_address() {
        let mut settings = Settings::default();
        let server = |alias: &str, address: &str| Server {
            alias: alias.into(),
            address: address.into(),
            ..Default::default()
        };
        settings.keep_server(server("a", "192.0.2.1"), None);
        settings.keep_server(server("b", "192.0.2.2"), None);
        settings.keep_server(server("A\nnew", " 192.0.2.1 "), None);
        assert_eq!(
            settings.servers,
            [server("Anew", "192.0.2.1"), server("b", "192.0.2.2")]
        );
        // Edited, it may move to another address, even one that's saved already.
        settings.keep_server(server("c", "192.0.2.2"), Some("192.0.2.1"));
        assert_eq!(settings.servers, [server("c", "192.0.2.2")]);
        assert_eq!(settings.server("192.0.2.2").unwrap().label(), "c");
        assert_eq!(server("", " 192.0.2.9 ").label(), "192.0.2.9");
    }

    #[test]
    fn the_device_stays_the_same_and_its_key_private() {
        let name = format!(
            "remdes-device-{:016x}",
            u64::from_le_bytes(common::util::random())
        );
        let dir = std::env::temp_dir().join(name);
        let path = dir.join("remdes").join("device-key");
        let first = device_key_at(&path);
        assert_eq!(device_key_at(&path).id(), first.id());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // A broken one is no key: there's a new one, but the file stays for someone to look at.
        fs::write(&path, "nonsense").unwrap();
        assert_ne!(device_key_at(&path).id(), first.id());
        assert_eq!(fs::read_to_string(&path).unwrap(), "nonsense");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn devices_can_be_named() {
        let mut settings = Settings::default();
        settings.name(7, " Sam \n");
        assert_eq!(settings.name_of(7), Some("Sam"));
        settings.name(7, "");
        assert_eq!(settings.name_of(7), None);
        // Viewers that don't say which device they are can't be.
        settings.name(0, "nobody");
        assert_eq!(settings.name_of(0), None);
    }

    #[test]
    fn other_settings_do_not_matter() {
        assert_eq!(Settings::read(""), Settings::default());
        // From before there were more, and by someone who tried something.
        let text = "address= 192.0.2.1 \naudio=false\nlines=many\nfps=-1\n\nwhat\ncolor=1";
        let settings = Settings {
            address: "192.0.2.1".into(),
            audio: false,
            ..Default::default()
        };
        assert_eq!(Settings::read(text), settings);
    }
}
