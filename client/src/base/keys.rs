//! Secrets the viewer keeps for a sharer, in the system's keyring (Secret Service on Linux:
//! KWallet or GNOME Keyring; Credential Manager on Windows), never in a file of its own:
//! saved passwords, and logins that a one-time code let in (which stand in for codes for a
//! week, see `common::remember`). Without a keyring, nothing is kept.

use common::{
    handshake::REMEMBER_LEN,
    remember::{hex, unhex},
};
use keyring::Entry;

/// What the keyring calls them.
const SERVICE: &str = "remdes";

/// Set to anything to keep nothing in the keyring (for tests).
const NO_KEYRING: &str = "REMDES_NO_KEYRING";

/// The same sharer, however its address was written.
fn key(address: &str) -> String {
    address.trim().to_ascii_lowercase()
}

/// The keyring's entry for `what` of the sharer at `address`.
fn entry(what: &str, address: &str) -> Option<Entry> {
    if std::env::var_os(NO_KEYRING).is_some() {
        return None;
    }
    (Entry::new(SERVICE, &format!("{what} {}", key(address))))
        .inspect_err(|e| log::warn!("no keyring: {e}"))
        .ok()
}

fn get(what: &str, address: &str) -> Option<String> {
    match entry(what, address)?.get_password() {
        Ok(text) => Some(text),
        Err(keyring::Error::NoEntry) => None,
        Err(e) => {
            log::warn!("the keyring has no {what} for {address}: {e}");
            None
        }
    }
}

fn set(what: &str, address: &str, text: &str) -> Result<(), String> {
    let entry = entry(what, address).ok_or("there's no keyring to keep it in")?;
    entry.set_password(text).map_err(|e| e.to_string())
}

fn forget(what: &str, address: &str) {
    if let Some(entry) = entry(what, address) {
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => {}
            Err(e) => log::warn!("can't take the {what} for {address} from the keyring: {e}"),
        }
    }
}

/// The password saved for the sharer at `address`, if any.
pub fn saved_password(address: &str) -> Option<String> {
    get("password", address)
}

pub fn save_password(address: &str, password: &str) -> Result<(), String> {
    set("password", address, password)
}

pub fn forget_password(address: &str) {
    forget("password", address);
}

/// The login a code let in at the sharer at `address`, if it's kept.
pub fn saved_login(address: &str) -> Option<[u8; REMEMBER_LEN]> {
    unhex(&get("login", address)?)
}

pub fn save_login(address: &str, secret: &[u8; REMEMBER_LEN]) {
    if let Err(e) = set("login", address, &hex(secret)) {
        eprintln!("The login isn't remembered, so the next needs a code too: {e}");
    }
}

pub fn forget_login(address: &str) {
    forget("login", address);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_the_same_however_written() {
        assert_eq!(key(" Example.ORG:54287 "), "example.org:54287");
    }
}
