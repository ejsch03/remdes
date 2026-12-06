//! One-time codes as authenticator apps (Google Authenticator and the like) make them:
//! TOTP (RFC 6238), six digits that change every 30 seconds, from a secret the app and the
//! sharer share.

use anyhow::{Context, Result, ensure};
use hmac::{Hmac, Mac};
use sha1::Sha1;
use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds each code lasts.
const PERIOD: u64 = 30;

/// Codes from this many periods before or after now are right too, for clocks that are a
/// little off, and for codes typed as they change.
const SKEW: u64 = 1;

/// Bytes of secret: 160 bits, as RFC 4226 recommends.
const SECRET_LEN: usize = 20;

const BASE32: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// What codes are made from.
#[derive(Clone)]
pub struct Secret(Vec<u8>);

impl Secret {
    pub fn random() -> Self {
        Self(common::util::random::<SECRET_LEN>().to_vec())
    }

    /// As apps take it: base32 (RFC 4648), without padding.
    pub fn to_base32(&self) -> String {
        let mut text = String::new();
        let (mut bits, mut count) = (0u32, 0);
        for &byte in &self.0 {
            bits = (bits << 8) | u32::from(byte);
            count += 8;
            while count >= 5 {
                count -= 5;
                text.push(BASE32[(bits >> count) as usize & 31] as char);
            }
        }
        if count > 0 {
            text.push(BASE32[(bits << (5 - count)) as usize & 31] as char);
        }
        text
    }

    /// Reads what [`Secret::to_base32`] wrote (spaces, case and padding aside).
    pub fn from_base32(text: &str) -> Result<Self> {
        let mut bytes = Vec::new();
        let (mut bits, mut count) = (0u32, 0);
        for c in text.chars().filter(|c| !c.is_whitespace() && *c != '=') {
            let c = c.to_ascii_uppercase() as u8;
            let value = BASE32.iter().position(|&b| b == c);
            let value = value.with_context(|| format!("{:?} isn't base32", c as char))?;
            bits = (bits << 5) | value as u32;
            count += 5;
            if count >= 8 {
                count -= 8;
                bytes.push((bits >> count) as u8);
            }
        }
        ensure!(bytes.len() >= 10, "the secret is too short");
        Ok(Self(bytes))
    }

    /// The link an authenticator app takes (as a QR code), naming the account `label`.
    pub fn uri(&self, label: &str) -> String {
        let label: String = label
            .bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' => {
                    (b as char).to_string()
                }
                b => format!("%{b:02X}"),
            })
            .collect();
        format!(
            "otpauth://totp/remdes:{label}?secret={}&issuer=remdes&algorithm=SHA1&digits=6&period={PERIOD}",
            self.to_base32()
        )
    }

    /// The code for period number `step`.
    fn code(&self, step: u64) -> u32 {
        let mut mac = Hmac::<Sha1>::new_from_slice(&self.0).expect("HMAC takes any key");
        mac.update(&step.to_be_bytes());
        let hash = mac.finalize().into_bytes();
        let offset = usize::from(hash[hash.len() - 1] & 0xf);
        let bits = u32::from_be_bytes(hash[offset..offset + 4].try_into().unwrap());
        (bits & 0x7fff_ffff) % 1_000_000
    }

    /// The period `digits` is the code of, if it's one of those right now (`unix_time`), and
    /// later than `used`.
    pub fn check(&self, digits: &[u8; 6], unix_time: u64, used: u64) -> Option<u64> {
        let code = std::str::from_utf8(digits).ok()?.parse::<u32>().ok()?;
        let now = unix_time / PERIOD;
        let mut steps = now.saturating_sub(SKEW)..=now + SKEW;
        steps.find(|&step| step > used && self.code(step) == code)
    }
}

/// Seconds since 1970, as the codes count time.
pub fn unix_time() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| since.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    const RFC: &[u8] = b"12345678901234567890";

    #[test]
    fn codes_are_rfc_6238s() {
        let secret = Secret(RFC.to_vec());
        // RFC 6238's test vectors for SHA-1, the last 6 of their 8 digits.
        for (time, code) in [
            (59, 287_082),
            (1_111_111_109, 81_804),
            (2_000_000_000, 279_037),
        ] {
            assert_eq!(secret.code(time / PERIOD), code, "{time}");
        }
    }

    #[test]
    fn codes_are_right_once_and_for_a_while() {
        let secret = Secret(RFC.to_vec());
        let digits = |code: u32| *<&[u8; 6]>::try_from(format!("{code:06}").as_bytes()).unwrap();
        let code = digits(secret.code(1000));
        let at = 1000 * PERIOD;
        assert_eq!(secret.check(&code, at, 0), Some(1000));
        assert_eq!(secret.check(&code, at + PERIOD, 0), Some(1000));
        assert_eq!(secret.check(&code, at + 2 * PERIOD, 0), None);
        assert_eq!(secret.check(&code, at, 1000), None);
        assert_eq!(secret.check(b"12345x", at, 0), None);
    }

    #[test]
    fn base32_both_ways() {
        let secret = Secret(RFC.to_vec());
        assert_eq!(secret.to_base32(), "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ");
        let back = Secret::from_base32("gezd gnbv gy3t qojq gezd gnbv gy3t qojq").unwrap();
        assert_eq!(back.0, RFC);
        assert!(Secret::from_base32("GEZ1").is_err());
        let uri = secret.uri("my desk");
        assert!(uri.starts_with("otpauth://totp/remdes:my%20desk?secret=GEZDGNBV"));
    }
}
