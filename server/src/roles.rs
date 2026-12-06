//! Which devices may join, and as what (see `common::gate::Roles`). The devices that may join
//! as admin are listed in `admins.txt`, those the admin turned away in `banned.txt`, both in
//! the server's state folder (Linux: `~/.local/state/remdes`; Windows: `%APPDATA%\remdes`).
//! Each line is a device's ID (the viewer shows its own with `--device-id`, and when it's not
//! let in as admin), then whatever you'd like to call it; `#` starts a comment. The lists are
//! read again each time they're needed, so changes count at once, without a restart.
//!
//! With `--enroll-admin`, the next device that joins as admin (with the password and a
//! one-time code) goes on the list. There's one admin at a time; the same device may take
//! its own place again, after its connection broke, say.

use crate::*;
use common::{device::DeviceId, gate, handshake::Refusal};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::AtomicBool,
    time::{SystemTime, UNIX_EPOCH},
};

pub struct Roles {
    admins: Option<PathBuf>,
    banned: Option<PathBuf>,
    /// The next admin goes on the list.
    enrolling: AtomicBool,
    /// The admin now: its device, and its session.
    admin: Mutex<Option<(DeviceId, u64)>>,
}

impl Roles {
    /// The lists as they are; `enroll` puts the next admin on its list.
    pub fn load(enroll: bool) -> Self {
        Self {
            admins: list_path("admins.txt"),
            banned: list_path("banned.txt"),
            enrolling: AtomicBool::new(enroll),
            admin: Mutex::new(None),
        }
    }

    /// Lists kept in `dir` (for tests).
    #[cfg(test)]
    pub fn in_dir(dir: &std::path::Path) -> Self {
        Self {
            admins: Some(dir.join("admins.txt")),
            banned: Some(dir.join("banned.txt")),
            enrolling: AtomicBool::new(false),
            admin: Mutex::new(None),
        }
    }

    /// Says who may join as admin, for the sharer to read.
    pub fn describe(&self) -> String {
        let path =
            (self.admins.as_ref()).map_or_else(|| "admins.txt".into(), |p| p.display().to_string());
        match (
            listed(&self.admins).len(),
            self.enrolling.load(Ordering::Relaxed),
        ) {
            (_, true) => format!(
                "The next device to join as admin (with the password and a code) goes on the list of admins, in {path}"
            ),
            (0, false) => format!(
                "No device may join as admin: list them in {path}, or run the server once with --enroll-admin"
            ),
            (1, false) => format!("1 device may join as admin (the list is {path})"),
            (n, false) => format!("{n} devices may join as admin (the list is {path})"),
        }
    }

    /// The device and session of the admin, if there's one.
    pub fn admin(&self) -> Option<(DeviceId, u64)> {
        *self.admin.lock().unwrap()
    }

    /// The device is admin now, in `session` (from `addr`): it goes on the list if it isn't
    /// (it can be admin only if the list takes the next). Either way, the list takes no more:
    /// enrolling is for the first admin only. Returns the session it had before, if it was
    /// admin already.
    pub fn lead(&self, device: DeviceId, session: u64, addr: SocketAddr) -> Option<u64> {
        let enrolling = self.enrolling.swap(false, Ordering::Relaxed);
        if enrolling && !listed(&self.admins).iter().any(|(id, _)| *id == device) {
            let name = format!("joined from {addr} on {}", today());
            match add(&self.admins, device, &name, ADMINS_HEADER) {
                std::result::Result::Ok(path) => println!(
                    "Device {device} may join as admin from now on: it's on the list in {}",
                    path.display()
                ),
                Err(e) => eprintln!("Putting device {device} on the list of admins: {e:#}"),
            }
        }
        let before = self.admin.lock().unwrap().replace((device, session));
        before.map(|(_, session)| session)
    }

    /// The admin's session ended, if it's `session`.
    pub fn step_down(&self, session: u64) {
        let mut admin = self.admin.lock().unwrap();
        if admin.is_some_and(|(_, s)| s == session) {
            *admin = None;
        }
    }

    /// Turns the device away, for good; `name` says which it was.
    pub fn ban(&self, device: DeviceId, name: &str) -> Result<PathBuf> {
        if let Some((_, path)) = (listed(&self.banned)
            .into_iter()
            .find(|(id, _)| *id == device))
        .zip(self.banned.clone())
        {
            return Ok(path);
        }
        let name = format!("{name}, turned away on {}", today());
        add(&self.banned, device, &name, BANNED_HEADER)
    }
}

impl gate::Roles for Roles {
    fn is_banned(&self, device: &DeviceId) -> bool {
        listed(&self.banned).iter().any(|(id, _)| id == device)
    }

    fn may_lead(&self, device: &DeviceId) -> Result<(), Refusal> {
        let on_list = listed(&self.admins).iter().any(|(id, _)| id == device);
        if !on_list && !self.enrolling.load(Ordering::Relaxed) {
            return Err(Refusal::NotAdmin);
        }
        match self.admin() {
            Some((admin, _)) if admin != *device => Err(Refusal::AdminTaken),
            _ => std::result::Result::Ok(()),
        }
    }
}

const ADMINS_HEADER: &str = "# Devices that may join as admin (and control this computer), one per line: \
its ID, then a name.\n# The viewer shows its ID with --device-id, and when it's not let in as \
admin. One admin at a time.\n";

const BANNED_HEADER: &str = "# Devices the admin turned away, one per line: its ID, then a \
name. Take a line out to let that device back in.\n";

/// The devices on a list, with what they're called.
fn listed(path: &Option<PathBuf>) -> Vec<(DeviceId, String)> {
    let text = path.as_ref().and_then(|path| fs::read_to_string(path).ok());
    parse(&text.unwrap_or_default())
}

fn parse(text: &str) -> Vec<(DeviceId, String)> {
    let lines = text
        .lines()
        .map(|line| line.split('#').next().unwrap_or_default().trim());
    let entries = lines.filter(|line| !line.is_empty()).filter_map(|line| {
        let (id, name) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        match id.parse() {
            std::result::Result::Ok(id) => Some((id, name.trim().to_owned())),
            Err(e) => {
                eprintln!("Not a device in a list of them: {line:?} ({e})");
                None
            }
        }
    });
    entries.collect()
}

/// Adds a device to a list, which starts with `header` if it's new; returns where it is.
fn add(path: &Option<PathBuf>, device: DeviceId, name: &str, header: &str) -> Result<PathBuf> {
    let path = path.clone().context("there's no folder to keep it in")?;
    let mut text = fs::read_to_string(&path).unwrap_or_else(|_| header.to_owned());
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    // A name of one line, which can't be taken for a comment.
    let name: String = name
        .chars()
        .map(|c| if c.is_control() || c == '#' { ' ' } else { c })
        .collect();
    text += &format!("{device} {}\n", name.trim());
    save_list(&path, text.as_bytes()).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// Where a list is kept.
fn list_path(name: &str) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    return state_path(name);
    #[cfg(windows)]
    return std::env::var_os("APPDATA").map(|dir| PathBuf::from(dir).join("remdes").join(name));
}

/// Writes a list that only the user may change (on Linux; on Windows, it's in the user's
/// folder).
fn save_list(path: &std::path::Path, contents: &[u8]) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    return save(path, contents);
    #[cfg(windows)]
    {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(path, contents)
    }
}

/// Today's date, as the lists note it (in UTC).
fn today() -> String {
    let days = (SystemTime::now().duration_since(UNIX_EPOCH)).map_or(0, |d| d.as_secs() / 86_400);
    // Howard Hinnant's days-to-civil.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::{device::DeviceKey, gate::Roles as _};

    fn roles_in(dir: &std::path::Path, enroll: bool) -> Roles {
        let roles = Roles::in_dir(dir);
        roles.enrolling.store(enroll, Ordering::Relaxed);
        roles
    }

    fn scratch() -> PathBuf {
        let name = format!(
            "remdes-roles-{:016x}",
            u64::from_le_bytes(common::util::random())
        );
        let dir = std::env::temp_dir().join(name);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn lists_are_read_with_names_and_comments() {
        let (a, b) = (DeviceKey::new().id(), DeviceKey::new().id());
        let text = format!("# devices\n{a} laptop  # mine\n\n  {b}\nnonsense here\n");
        assert_eq!(parse(&text), [(a, "laptop".into()), (b, String::new())]);
    }

    #[test]
    fn the_next_admin_goes_on_the_list_when_it_takes_one() {
        let dir = scratch();
        let roles = roles_in(&dir, true);
        let (laptop, other) = (DeviceKey::new().id(), DeviceKey::new().id());
        let addr = "198.51.100.7:4000".parse().unwrap();
        // Any device may lead while the list takes the next...
        assert_eq!(roles.may_lead(&other), std::result::Result::Ok(()));
        assert_eq!(roles.lead(laptop, 1, addr), None);
        // ...which is on it now, and the only one.
        let text = fs::read_to_string(dir.join("admins.txt")).unwrap();
        assert!(
            text.starts_with("# Devices that may join as admin"),
            "{text}"
        );
        assert!(text.contains(&format!("{laptop} joined from 198.51.100.7:4000 on ")));
        assert_eq!(listed(&roles.admins).len(), 1);
        assert_eq!(roles.may_lead(&other), Err(Refusal::NotAdmin));
        // One at a time; the same device takes its own place.
        fs::write(dir.join("admins.txt"), format!("{text}{other} desktop\n")).unwrap();
        assert_eq!(roles.may_lead(&other), Err(Refusal::AdminTaken));
        assert_eq!(roles.may_lead(&laptop), std::result::Result::Ok(()));
        assert_eq!(roles.lead(laptop, 2, addr), Some(1));
        // The old session ending changes nothing; the new one's does.
        roles.step_down(1);
        assert_eq!(roles.admin(), Some((laptop, 2)));
        roles.step_down(2);
        assert_eq!(roles.admin(), None);
        assert_eq!(roles.may_lead(&other), std::result::Result::Ok(()));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn enrolling_ends_with_the_first_admin_even_one_on_the_list() {
        let dir = scratch();
        let (laptop, stranger) = (DeviceKey::new().id(), DeviceKey::new().id());
        fs::write(dir.join("admins.txt"), format!("{laptop} laptop\n")).unwrap();
        let roles = roles_in(&dir, true);
        let addr = "198.51.100.7:4000".parse().unwrap();
        assert_eq!(roles.lead(laptop, 1, addr), None);
        roles.step_down(1);
        // The list is as it was, and takes nobody else now.
        assert_eq!(listed(&roles.admins), [(laptop, "laptop".into())]);
        assert_eq!(roles.may_lead(&stranger), Err(Refusal::NotAdmin));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn devices_turned_away_stay_away() {
        let dir = scratch();
        let roles = roles_in(&dir, false);
        let (pest, other) = (DeviceKey::new().id(), DeviceKey::new().id());
        assert!(!roles.is_banned(&pest));
        let path = roles.ban(pest, "198.51.100.9:4000 #1").unwrap();
        roles.ban(pest, "again").unwrap();
        assert!(roles.is_banned(&pest) && !roles.is_banned(&other));
        let text = fs::read_to_string(path).unwrap();
        assert_eq!(text.matches(&pest.to_string()).count(), 1, "{text}");
        assert!(
            text.contains("198.51.100.9:4000  1, turned away on "),
            "{text}"
        );
        // Without a list, nobody may lead.
        assert_eq!(roles.may_lead(&other), Err(Refusal::NotAdmin));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dates_are_civil() {
        assert!(today().starts_with("20") && today().len() == 10);
    }
}
