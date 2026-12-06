//! Keeps the computer from sleeping while the server runs: viewers can't connect to one that
//! sleeps, nor wake it. The screen may still lock and turn off; viewers see it again (and
//! can unlock it) once they move the mouse or press a key, if they may control the computer.

use dbus::{arg::OwnedFd, blocking::Connection};
use std::time::Duration;

/// Asks logind to hold off sleep for as long as what this returns lives. Nothing if it
/// can't.
pub fn keep_awake() -> Option<OwnedFd> {
    let inhibit = || -> Result<OwnedFd, dbus::Error> {
        let system = Connection::new_system()?;
        let login = system.with_proxy(
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            Duration::from_secs(5),
        );
        let (lock,): (OwnedFd,) = login.method_call(
            "org.freedesktop.login1.Manager",
            "Inhibit",
            (
                "sleep",
                "remdes",
                "Sharing the screen: viewers can't connect while the computer sleeps",
                "block",
            ),
        )?;
        Ok(lock)
    };
    inhibit()
        .inspect_err(|e| eprintln!("The computer may sleep, and viewers can't connect then: {e}"))
        .ok()
}
