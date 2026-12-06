//! Letting viewers control this computer with their mouse, keyboard and game controllers.
//! That takes a one-time
//! code from an authenticator app as well as the password (see `common::gate`), so someone
//! who learns the password can watch at most. It can be turned on and off while the server
//! runs (in the tray), and only viewers that gave a code get to control. A login that a code
//! let in stands in for codes on that device for a week (see `common::remember`).

#[cfg(target_os = "linux")]
mod pad;
mod totp;
#[cfg(target_os = "linux")]
mod uinput;

use crate::*;
#[cfg(target_os = "linux")]
use common::proto::{MAX_PACKET, rumble_packet};
use common::{
    gate::Codes,
    handshake::{CODE_DIGITS, REMEMBER_LEN},
    input::Action,
    remember::Remembered,
};
use std::{fs, path::PathBuf, sync::atomic::AtomicBool};
pub use totp::Secret;

/// Whether viewers may control the computer, and what it takes.
pub struct Control {
    allowed: AtomicBool,
    /// Viewers need a password, which codes come after.
    password: bool,
    /// What codes are made from, once it's set up.
    secret: Option<Secret>,
    /// The period of the last code used: each is right only once.
    used: Mutex<u64>,
    /// Logins that codes let in, and where they're kept.
    remembered: Mutex<Remembered>,
    remembered_path: Option<PathBuf>,
    /// Acts on the computer, once control was allowed.
    #[cfg(target_os = "linux")]
    injector: Mutex<Option<uinput::Injector>>,
    /// It failed: said once.
    complained: AtomicBool,
}

impl Control {
    /// Not allowed, with the secret set up before, if there's one. Viewers need a
    /// `password` or not.
    pub fn load(password: bool) -> Self {
        let secret = secret_path().and_then(|path| fs::read_to_string(path).ok());
        let secret = secret.and_then(|text| {
            (Secret::from_base32(&text))
                .inspect_err(|e| {
                    eprintln!("The 2FA secret is broken ({e:#}): set it up again with --reset-2fa")
                })
                .ok()
        });
        let remembered_path = remembered_path();
        let remembered = (remembered_path.as_ref())
            .and_then(|path| fs::read_to_string(path).ok())
            .map(|text| Remembered::from_text(&text))
            .unwrap_or_default();
        Self {
            allowed: AtomicBool::new(false),
            password,
            secret,
            used: Mutex::new(0),
            remembered: Mutex::new(remembered),
            remembered_path,
            #[cfg(target_os = "linux")]
            injector: Mutex::new(None),
            complained: AtomicBool::new(false),
        }
    }

    pub const fn has_secret(&self) -> bool {
        self.secret.is_some()
    }

    /// Whether control can be allowed: 2FA is set up, and viewers need a password.
    #[cfg(target_os = "linux")]
    pub const fn can_allow(&self) -> bool {
        self.password && self.has_secret()
    }

    pub fn is_allowed(&self) -> bool {
        self.allowed.load(Ordering::Relaxed)
    }

    /// Lets viewers that give a code control the computer, or stops that (also for those
    /// that are watching). Fails if it can't.
    pub fn allow(&self, on: bool) -> Result<()> {
        if !on {
            // Before letting go, which takes the injector: input that holds it sees this
            // once it's let go of (see `act`).
            self.allowed.store(false, Ordering::Relaxed);
            self.release_all();
            #[cfg(target_os = "linux")]
            if let Some(injector) = self.injector.lock().unwrap().as_mut() {
                injector.pads.unplug_all();
            }
            return Ok(());
        }
        ensure!(
            self.password,
            "letting viewers control this computer takes a password (see --password)"
        );
        ensure!(
            self.has_secret(),
            "set up 2FA first: run the server with --setup-2fa, and scan the code it shows with \
             an authenticator app"
        );
        #[cfg(target_os = "linux")]
        {
            let mut injector = self.injector.lock().unwrap();
            if injector.is_none() {
                *injector = Some(uinput::Injector::new()?);
            }
        }
        #[cfg(not(target_os = "linux"))]
        bail!("viewers can't control Windows computers yet");
        #[allow(unreachable_code)]
        {
            self.complained.store(false, Ordering::Relaxed);
            self.allowed.store(true, Ordering::Relaxed);
            Ok(())
        }
    }

    /// Does what a viewer that may control the computer did, if control is allowed. Its
    /// game controllers are its own, by `session`.
    pub fn act(&self, session: u64, viewer: &Arc<Viewer>, action: Action) {
        // Allowed as of holding the injector: once `allow(false)` let go of everything,
        // nothing gets pressed again.
        #[cfg(target_os = "linux")]
        if let Some(injector) = self.injector.lock().unwrap().as_mut()
            && self.is_allowed()
        {
            let done = match action {
                Action::Pad(slot, pad) => {
                    let tell = || -> pad::Tell {
                        let viewer = viewer.clone();
                        Box::new(move |motors| {
                            let mut packet = [0; MAX_PACKET];
                            viewer.tell(rumble_packet(&mut packet, motors));
                        })
                    };
                    injector.pads.set(session, slot, pad, tell).map(|changed| {
                        if changed {
                            let (number, name) = (slot + 1, viewer.name());
                            match pad {
                                Some(_) => println!("Viewer {name} plugged in controller {number}"),
                                None => println!("Viewer {name} unplugged controller {number}"),
                            }
                        }
                    })
                }
                action => injector.act(action),
            };
            if let Err(e) = done
                && !self.complained.swap(true, Ordering::Relaxed)
            {
                eprintln!("Viewer input: {e:#}");
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (session, viewer, action);
    }

    /// The viewer with this `session` is there (its input came): its game controllers hold
    /// what it holds (they let go while it's quiet).
    pub fn heard(&self, session: u64) {
        #[cfg(target_os = "linux")]
        if let Some(injector) = self.injector.lock().unwrap().as_ref() {
            injector.pads.heard(session);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = session;
    }

    /// Lets go of every key and button a viewer holds (when it leaves, say).
    pub fn release_all(&self) {
        #[cfg(target_os = "linux")]
        if let Some(injector) = self.injector.lock().unwrap().as_mut() {
            injector.release_all();
        }
    }

    /// The game controllers of the viewer with this `session` go (it left).
    pub fn unplug(&self, session: u64) {
        #[cfg(target_os = "linux")]
        if let Some(injector) = self.injector.lock().unwrap().as_mut() {
            injector.pads.unplug(session);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = session;
    }
}

impl Codes for Control {
    fn wanted(&self) -> bool {
        self.is_allowed() && self.has_secret()
    }

    fn check(&self, digits: &[u8; CODE_DIGITS]) -> bool {
        let Some(secret) = &self.secret else {
            return false;
        };
        let mut used = self.used.lock().unwrap();
        match secret.check(digits, totp::unix_time(), *used) {
            Some(step) => {
                *used = step;
                true
            }
            None => false,
        }
    }

    fn remember(&self, secret: &[u8; REMEMBER_LEN]) {
        let mut remembered = self.remembered.lock().unwrap();
        remembered.remember(secret, totp::unix_time());
        if let Some(path) = &self.remembered_path
            && let Err(e) = save_private(path, remembered.to_text().as_bytes())
        {
            eprintln!("Keeping the login in {}: {e}", path.display());
        }
    }

    fn remembered(&self, secret: &[u8; REMEMBER_LEN]) -> bool {
        (self.remembered.lock().unwrap()).remembered(secret, totp::unix_time())
    }
}

/// Where logins that codes let in are kept (hashed).
fn remembered_path() -> Option<PathBuf> {
    Some(secret_path()?.with_file_name("2fa-remembered"))
}

/// Where the secret is kept.
fn secret_path() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    return state_path("2fa-secret");
    #[cfg(windows)]
    return std::env::var_os("APPDATA")
        .map(|dir| PathBuf::from(dir).join("remdes").join("2fa-secret"));
}

/// Shows how to add the secret to an authenticator app, making one first if there's none
/// (or a new one if `reset`; codes from the old one stop working).
pub fn setup(reset: bool) -> Result<()> {
    let path = secret_path().context("there's no folder to keep the secret in")?;
    let existing = (!reset)
        .then(|| fs::read_to_string(&path).ok())
        .flatten()
        .and_then(|text| Secret::from_base32(&text).ok());
    let is_new = existing.is_none();
    let secret = existing.unwrap_or_else(Secret::random);
    if is_new {
        save_secret(&path, &secret).with_context(|| format!("saving {}", path.display()))?;
        // Logins that codes from an old secret let in are forgotten too.
        if let Some(remembered) = remembered_path() {
            match fs::remove_file(&remembered) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    bail!("forgetting the logins in {}: {e}", remembered.display())
                }
                _ => {}
            }
        }
    }
    let uri = secret.uri(&host_name());
    println!(
        "Scan this with Google Authenticator (or another authenticator app): + > Scan a QR code\n"
    );
    if !show_qr(&uri) {
        println!("(Install qrencode to see a QR code here.)\n");
    }
    let key = secret.to_base32();
    let groups: Vec<_> = key
        .as_bytes()
        .chunks(4)
        .map(|c| String::from_utf8_lossy(c))
        .collect();
    println!("Or add it by hand: + > Enter a setup key");
    println!("  Account: remdes");
    println!("  Key:     {}", groups.join(" "));
    println!("  Type:    Time based\n");
    if is_new {
        println!(
            "The secret is new, kept in {} (keep it private).",
            path.display()
        );
    }
    println!(
        "Viewers that give a code from the app (after the password) may control this computer \
         while the server runs with --control, or with control turned on in its tray menu."
    );
    Ok(())
}

fn save_secret(path: &std::path::Path, secret: &Secret) -> std::io::Result<()> {
    save_private(path, secret.to_base32().as_bytes())
}

/// Writes a file only the user may read (on Linux; on Windows, it's in the user's folder).
fn save_private(path: &std::path::Path, contents: &[u8]) -> std::io::Result<()> {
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

/// Prints `text` as a QR code, if qrencode is there to make one.
fn show_qr(text: &str) -> bool {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let child = Command::new("qrencode")
        .args(["-t", "ansiutf8", "-m", "2"])
        .stdin(Stdio::piped())
        .spawn();
    let std::result::Result::Ok(mut child) = child else {
        return false;
    };
    // (On its standard input, so that other users can't see it among the processes.)
    let written = child
        .stdin
        .take()
        .is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
    child.wait().is_ok_and(|status| status.success()) && written
}

/// What the app calls the account: this computer's name.
fn host_name() -> String {
    #[cfg(target_os = "linux")]
    let name = fs::read_to_string("/proc/sys/kernel/hostname").ok();
    #[cfg(windows)]
    let name = std::env::var("COMPUTERNAME").ok();
    name.map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "server".into())
}
