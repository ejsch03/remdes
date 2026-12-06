//! Which device a viewer is. Each makes a key pair once and keeps its private half (in the
//! viewer's settings folder); the public half is the device's ID. Sharers go by IDs: the
//! devices that may join as admin, and those turned away, are lists of them. A viewer proves
//! that it has the private half by signing what's unique to its handshake (see
//! [`crate::handshake`]), so a proof is good for that session only, and nobody who saw one
//! can pass for the device. An ID is no secret, but only the sharer learns it: it goes
//! sealed.

use crate::util::random;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};
use std::{fmt, str::FromStr};

/// Size of a device's ID.
pub const ID_LEN: usize = 32;

/// Size of a signature.
pub const SIGNATURE_LEN: usize = 64;

/// A device, by the public half of its key.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct DeviceId([u8; ID_LEN]);

impl DeviceId {
    pub const fn from_bytes(bytes: [u8; ID_LEN]) -> Self {
        Self(bytes)
    }

    pub const fn to_bytes(self) -> [u8; ID_LEN] {
        self.0
    }

    /// Whether `signature` is this device's, of `what`.
    pub fn signed(&self, what: &[u8], signature: &[u8; SIGNATURE_LEN]) -> bool {
        let Ok(key) = VerifyingKey::from_bytes(&self.0) else {
            return false;
        };
        (key.verify_strict(what, &Signature::from_bytes(signature))).is_ok()
    }

    /// A number for the device, which viewers tell each other's devices apart by (see
    /// [`crate::roster`]), to name them.
    pub fn number(&self) -> u64 {
        let hash = Sha256::new()
            .chain_update(b"remdes device number")
            .chain_update(self.0)
            .finalize();
        u64::from_le_bytes(hash[..8].try_into().unwrap())
    }
}

/// The letters an ID is written with (RFC 4648's base 32, in lowercase).
const LETTERS: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

/// Letters in a written ID.
const WRITTEN_LEN: usize = (ID_LEN * 8).div_ceil(5);

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (mut bits, mut count) = (0u32, 0);
        let mut text = String::with_capacity(WRITTEN_LEN);
        for byte in self.0 {
            bits = (bits << 8) | u32::from(byte);
            count += 8;
            while count >= 5 {
                count -= 5;
                text.push(char::from(LETTERS[(bits >> count) as usize & 31]));
            }
        }
        if count > 0 {
            text.push(char::from(LETTERS[(bits << (5 - count)) as usize & 31]));
        }
        f.write_str(&text)
    }
}

impl fmt::Debug for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DeviceId({self})")
    }
}

impl FromStr for DeviceId {
    type Err = anyhow::Error;

    /// An ID as it's written, in either case.
    fn from_str(text: &str) -> anyhow::Result<Self> {
        let text = text.trim();
        anyhow::ensure!(
            text.len() == WRITTEN_LEN,
            "a device's ID is {WRITTEN_LEN} letters and digits"
        );
        let (mut bits, mut count, mut bytes) = (0u32, 0, Vec::with_capacity(ID_LEN));
        for c in text.bytes() {
            let c = c.to_ascii_lowercase();
            let value = (LETTERS.iter().position(|&l| l == c))
                .ok_or_else(|| anyhow::anyhow!("a device's ID has no {:?}", char::from(c)))?;
            bits = (bits << 5) | value as u32;
            count += 5;
            if count >= 8 {
                count -= 8;
                bytes.push((bits >> count) as u8);
            }
        }
        Ok(Self(bytes.try_into().expect("the length is right")))
    }
}

/// A device's key: what proves which device it is.
pub struct DeviceKey(SigningKey);

impl DeviceKey {
    /// A new one, at random.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self::from_seed(random())
    }

    /// The key that `seed` makes, as [`DeviceKey::seed`] gave it.
    pub fn from_seed(seed: [u8; 32]) -> Self {
        Self(SigningKey::from_bytes(&seed))
    }

    /// What it's made from, which is all there is to keep (and keep private).
    pub fn seed(&self) -> [u8; 32] {
        self.0.to_bytes()
    }

    pub fn id(&self) -> DeviceId {
        DeviceId(self.0.verifying_key().to_bytes())
    }

    pub fn sign(&self, what: &[u8]) -> [u8; SIGNATURE_LEN] {
        self.0.sign(what).to_bytes()
    }
}

impl fmt::Debug for DeviceKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DeviceKey({})", self.id())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures_are_the_devices() {
        let (key, other) = (DeviceKey::new(), DeviceKey::new());
        let signature = key.sign(b"this session");
        assert!(key.id().signed(b"this session", &signature));
        assert!(!key.id().signed(b"another session", &signature));
        assert!(!other.id().signed(b"this session", &signature));
        // The seed makes the same key again.
        assert_eq!(DeviceKey::from_seed(key.seed()).id(), key.id());
        assert_ne!(key.id(), other.id());
    }

    #[test]
    fn ids_are_written_and_read() {
        for _ in 0..20 {
            let id = DeviceKey::new().id();
            let text = id.to_string();
            assert_eq!(text.len(), 52);
            assert!(text.bytes().all(|c| LETTERS.contains(&c)));
            assert_eq!(text.parse::<DeviceId>().unwrap(), id);
            assert_eq!(text.to_uppercase().parse::<DeviceId>().unwrap(), id);
        }
        // RFC 4648's test vectors, as far as they go.
        let mut bytes = [0; ID_LEN];
        bytes[..6].copy_from_slice(b"foobar");
        assert!(DeviceId(bytes).to_string().starts_with("mzxw6ytboi"));
        assert!("short".parse::<DeviceId>().is_err());
        assert!(format!("{}1", "a".repeat(51)).parse::<DeviceId>().is_err());
    }

    #[test]
    fn numbers_tell_devices_apart() {
        let (a, b) = (DeviceKey::new().id(), DeviceKey::new().id());
        assert_eq!(a.number(), a.number());
        assert_ne!(a.number(), b.number());
    }
}
