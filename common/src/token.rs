//! Tokens. Anyone can send a datagram in someone else's name, but only whoever really is
//! at an address gets to see what's sent there. So a token is made for an address and
//! sent to it, and whoever comes back with it is there. Only who made a token can check
//! it, and needs to keep nothing to do so.

use crate::util::random;
use hkdf::Hkdf;
use sha2::Sha256;
use std::{
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;

pub type Token = [u8; 16];

/// A token is good until the end of the next of these periods.
const PERIOD: Duration = Duration::from_secs(60);

/// Makes tokens, and tells its own from others.
pub struct Tokens {
    secret: [u8; 32],
    start: Instant,
}

impl Default for Tokens {
    fn default() -> Self {
        Self {
            secret: random(),
            start: Instant::now(),
        }
    }
}

impl Tokens {
    /// A token for whoever is at `addr`, good for `purpose` only.
    pub fn make(&self, addr: SocketAddr, purpose: &[u8], now: Instant) -> Token {
        self.of(addr, purpose, self.period(now))
    }

    /// Whether `token` was made for `addr` and `purpose`, lately.
    pub fn check(&self, token: &Token, addr: SocketAddr, purpose: &[u8], now: Instant) -> bool {
        let period = self.period(now);
        [Some(period), period.checked_sub(1)]
            .into_iter()
            .flatten()
            .any(|period| self.of(addr, purpose, period).ct_eq(token).into())
    }

    fn period(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.start).as_secs() / PERIOD.as_secs()
    }

    fn of(&self, addr: SocketAddr, purpose: &[u8], period: u64) -> Token {
        let ip = match addr.ip().to_canonical() {
            IpAddr::V4(v4) => v4.to_ipv6_mapped(),
            IpAddr::V6(v6) => v6,
        };
        let mut about = [0; 16 + 2 + 8];
        about[..16].copy_from_slice(&ip.octets());
        about[16..18].copy_from_slice(&addr.port().to_le_bytes());
        about[18..].copy_from_slice(&period.to_le_bytes());
        let mut token = Token::default();
        Hkdf::<Sha256>::new(Some(&self.secret), &about)
            .expand_multi_info(&[b"remdes token ", purpose], &mut token)
            .expect("a valid length");
        token
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_good_for_one_address_purpose_and_time() {
        let tokens = Tokens::default();
        let now = Instant::now();
        let addr: SocketAddr = "203.0.113.5:1234".parse().unwrap();
        let token = tokens.make(addr, b"this", now);
        let good = |addr: &str, purpose: &[u8], after| {
            let now = now + Duration::from_secs(after);
            tokens.check(&token, addr.parse().unwrap(), purpose, now)
        };
        assert!(good("203.0.113.5:1234", b"this", 0));
        assert!(good("[::ffff:203.0.113.5]:1234", b"this", 0));
        assert!(!good("203.0.113.6:1234", b"this", 0));
        assert!(!good("203.0.113.5:1235", b"this", 0));
        assert!(!good("203.0.113.5:1234", b"that", 0));
        assert!(good("203.0.113.5:1234", b"this", 59));
        assert!(!good("203.0.113.5:1234", b"this", 121));
        for byte in 0..token.len() {
            let mut changed = token;
            changed[byte] ^= 1;
            assert!(!tokens.check(&changed, addr, b"this", now));
        }
        // Someone else's.
        assert!(!Tokens::default().check(&token, addr, b"this", now));
    }
}
