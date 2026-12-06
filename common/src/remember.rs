//! Logins that a one-time code let in, which stand in for codes on the same device for
//! [`REMEMBERED_FOR`] after (see [`crate::handshake::Entry::Remembered`]). The sharer keeps
//! only a hash of each, with when it expires: that's fixed when the code is given, so a code
//! is needed again a week after the last one, however often the viewer joined since.

use crate::{gate::REMEMBERED_FOR, handshake::REMEMBER_LEN};
use sha2::{Digest, Sha256};

/// Logins kept at most: the oldest are forgotten first.
pub const MAX_REMEMBERED: usize = 32;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Remembered {
    /// Hashes of the secrets, and when each expires (in seconds since 1970).
    logins: Vec<([u8; 32], u64)>,
}

fn hash(secret: &[u8; REMEMBER_LEN]) -> [u8; 32] {
    Sha256::new()
        .chain_update(b"remdes remembered login ")
        .chain_update(secret)
        .finalize()
        .into()
}

impl Remembered {
    /// Keeps a login that a code let in at `now` (seconds since 1970).
    pub fn remember(&mut self, secret: &[u8; REMEMBER_LEN], now: u64) {
        self.forget_expired(now);
        if self.logins.len() >= MAX_REMEMBERED {
            self.logins.remove(0);
        }
        self.logins
            .push((hash(secret), now + REMEMBERED_FOR.as_secs()));
    }

    /// Whether a login is remembered at `now`.
    pub fn remembered(&self, secret: &[u8; REMEMBER_LEN], now: u64) -> bool {
        let hash = hash(secret);
        (self.logins.iter()).any(|(kept, expires)| *kept == hash && now < *expires)
    }

    /// Forgets those that expired by `now`: whether there were any.
    pub fn forget_expired(&mut self, now: u64) -> bool {
        let before = self.logins.len();
        self.logins.retain(|(_, expires)| now < *expires);
        self.logins.len() != before
    }

    pub const fn is_empty(&self) -> bool {
        self.logins.is_empty()
    }

    /// One line for each: the hash in hex, and when it expires.
    pub fn to_text(&self) -> String {
        let line = |(hash, expires): &([u8; 32], u64)| format!("{} {expires}\n", hex(hash));
        self.logins.iter().map(line).collect()
    }

    /// What [`Self::to_text`] wrote; lines that make no sense are left out.
    pub fn from_text(text: &str) -> Self {
        let line = |line: &str| {
            let (hash, expires) = line.trim().split_once(' ')?;
            Some((unhex(hash)?, expires.parse().ok()?))
        };
        let mut logins: Vec<_> = text.lines().filter_map(line).collect();
        let extra = logins.len().saturating_sub(MAX_REMEMBERED);
        logins.drain(..extra);
        Self { logins }
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != 2 * N || !text.is_ascii() {
        return None;
    }
    let mut bytes = [0; N];
    for (byte, pair) in bytes.iter_mut().zip(text.as_bytes().chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 24 * 60 * 60;

    #[test]
    fn a_login_is_remembered_for_a_week_from_the_code() {
        let mut kept = Remembered::default();
        let (secret, other) = ([1; REMEMBER_LEN], [2; REMEMBER_LEN]);
        kept.remember(&secret, 1000);
        assert!(kept.remembered(&secret, 1000));
        assert!(kept.remembered(&secret, 1000 + 7 * DAY - 1));
        assert!(!kept.remembered(&secret, 1000 + 7 * DAY));
        assert!(!kept.remembered(&other, 1000));
        assert!(kept.forget_expired(1000 + 7 * DAY));
        assert!(kept.is_empty());
    }

    #[test]
    fn it_keeps_only_hashes_and_survives_a_restart() {
        let mut kept = Remembered::default();
        let secret = [0xab; REMEMBER_LEN];
        kept.remember(&secret, 5);
        let text = kept.to_text();
        assert!(!text.contains(&hex(&secret)), "{text}");
        let back = Remembered::from_text(&format!("{text}nonsense\nzz 12\n"));
        assert_eq!(back, kept);
        assert!(back.remembered(&secret, 6));
    }

    #[test]
    fn the_oldest_are_forgotten_first() {
        let mut kept = Remembered::default();
        for i in 0..=MAX_REMEMBERED as u8 {
            kept.remember(&[i; REMEMBER_LEN], u64::from(i));
        }
        assert!(!kept.remembered(&[0; REMEMBER_LEN], 100));
        assert!(kept.remembered(&[1; REMEMBER_LEN], 100));
        assert!(kept.remembered(&[MAX_REMEMBERED as u8; REMEMBER_LEN], 100));
    }

    #[test]
    fn hex_round_trips() {
        let bytes = [0, 1, 0x7f, 0xff];
        assert_eq!(hex(&bytes), "00017fff");
        assert_eq!(unhex::<4>("00017fff"), Some(bytes));
        assert_eq!(unhex::<4>("00017ff"), None);
        assert_eq!(unhex::<2>("zz00"), None);
    }
}
