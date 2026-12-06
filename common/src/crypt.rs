//! Encryption of everything after the handshake: AES-256-GCM, with keys of their own for
//! each session and direction. Nothing can be read, changed, made up or repeated by
//! someone on the way; what isn't authentic is ignored.
//!
//! Datagrams are numbered, and the number makes the nonce. Only its low 32 bits travel:
//! the receiver takes the number with those bits that's nearest to the ones it has seen
//! (as QUIC does with packet numbers). A wrong guess only fails authentication.

use crate::proto::{MAX_DATAGRAM, MAX_PACKET};
use aes_gcm::{Aes256Gcm, KeyInit, Tag, aead::AeadInOut};
use std::sync::atomic::{AtomicU64, Ordering};

pub const KEY_LEN: usize = 32;

pub type Key = [u8; KEY_LEN];

const TAG_LEN: usize = 16;

/// The bytes of its number a datagram carries: the low ones.
const COUNTER_LEN: usize = 4;

/// What sealing adds to a datagram: its number before, its authentication tag after.
pub const SEAL_LEN: usize = COUNTER_LEN + TAG_LEN;

/// The nonce of message number `counter`: never the same twice under one key.
fn nonce(counter: u64) -> [u8; 12] {
    let mut nonce = [0; 12];
    nonce[..8].copy_from_slice(&counter.to_le_bytes());
    nonce
}

struct Cipher(Aes256Gcm);

impl Cipher {
    fn new(key: &Key) -> Self {
        Self(Aes256Gcm::new(key.into()))
    }

    fn seal(&self, counter: u64, data: &mut [u8]) -> [u8; TAG_LEN] {
        self.0
            .encrypt_inout_detached(&nonce(counter).into(), &[], data.into())
            .expect("packets are far below the cipher's size limit")
            .into()
    }

    /// Decrypts `data` in place, if it's authentic.
    fn open(&self, counter: u64, data: &mut [u8], tag: &[u8; TAG_LEN]) -> bool {
        let tag: &Tag = tag.into();
        self.0
            .decrypt_inout_detached(&nonce(counter).into(), &[], data.into(), tag)
            .is_ok()
    }
}

/// Seals datagrams, from several threads at once if need be.
pub struct Sealer {
    cipher: Cipher,
    next: AtomicU64,
}

impl Sealer {
    pub fn new(key: &Key) -> Self {
        Self::numbering_from(key, 0)
    }

    /// One whose first datagram has number `next`.
    fn numbering_from(key: &Key, next: u64) -> Self {
        Self {
            cipher: Cipher::new(key),
            next: AtomicU64::new(next),
        }
    }

    /// Seals `packet`, of at most [`MAX_PACKET`] bytes, into `buf`.
    pub fn seal<'a>(&self, packet: &[u8], buf: &'a mut [u8; MAX_DATAGRAM]) -> &'a [u8] {
        debug_assert!(packet.len() <= MAX_PACKET);
        let counter = self.next.fetch_add(1, Ordering::Relaxed);
        let (data, end) = (
            COUNTER_LEN..COUNTER_LEN + packet.len(),
            packet.len() + SEAL_LEN,
        );
        buf[..COUNTER_LEN].copy_from_slice(&(counter as u32).to_le_bytes());
        buf[data.clone()].copy_from_slice(packet);
        let tag = self.cipher.seal(counter, &mut buf[data.clone()]);
        buf[data.end..end].copy_from_slice(&tag);
        &buf[..end]
    }
}

/// How far datagrams may be reordered: later ones than this count as repeated.
const WINDOW: u64 = 1024;

/// Which datagrams arrived, to ignore repeated ones.
struct Window {
    /// One past the newest number seen.
    next: u64,
    /// Whether each of the last [`WINDOW`] numbers was seen, by number modulo `WINDOW`.
    seen: [u64; (WINDOW / 64) as usize],
}

impl Window {
    const fn new() -> Self {
        Self {
            next: 0,
            seen: [0; (WINDOW / 64) as usize],
        }
    }

    const fn bit(number: u64) -> (usize, u64) {
        let i = number % WINDOW;
        ((i / 64) as usize, 1 << (i % 64))
    }

    /// The number whose low 32 bits are `low` that's nearest to the newest seen.
    const fn expand(&self, low: u32) -> u64 {
        const SPAN: u64 = 1 << 32;
        let candidate = (self.next & !(SPAN - 1)) | low as u64;
        if candidate.saturating_add(SPAN / 2) <= self.next {
            candidate.saturating_add(SPAN)
        } else if candidate > self.next.saturating_add(SPAN / 2) && candidate >= SPAN {
            candidate - SPAN
        } else {
            candidate
        }
    }

    /// Whether `number` wasn't seen yet, as far as can be told.
    const fn is_new(&self, number: u64) -> bool {
        if number >= self.next {
            return true;
        }
        let (word, bit) = Self::bit(number);
        self.next - number <= WINDOW && self.seen[word] & bit == 0
    }

    fn mark(&mut self, number: u64) {
        if number >= self.next {
            if number - self.next >= WINDOW {
                self.seen.fill(0);
            } else {
                for skipped in self.next..number {
                    let (word, bit) = Self::bit(skipped);
                    self.seen[word] &= !bit;
                }
            }
            self.next = number + 1;
        }
        let (word, bit) = Self::bit(number);
        self.seen[word] |= bit;
    }
}

/// Opens sealed datagrams.
pub struct Opener {
    cipher: Cipher,
    window: Window,
}

impl Opener {
    pub fn new(key: &Key) -> Self {
        Self {
            cipher: Cipher::new(key),
            window: Window::new(),
        }
    }

    /// Decrypts a datagram in place; `None` if it isn't authentic, or not new.
    pub fn open<'a>(&mut self, datagram: &'a mut [u8]) -> Option<&'a [u8]> {
        self.open_if(datagram, Window::is_new)
    }

    /// Like [`Self::open`], but only takes datagrams newer than all before.
    pub fn open_newest<'a>(&mut self, datagram: &'a mut [u8]) -> Option<&'a [u8]> {
        self.open_if(datagram, |window, number| number >= window.next)
    }

    fn open_if<'a>(
        &mut self,
        datagram: &'a mut [u8],
        acceptable: impl Fn(&Window, u64) -> bool,
    ) -> Option<&'a [u8]> {
        let (counter, rest) = datagram.split_first_chunk_mut::<COUNTER_LEN>()?;
        let (data, tag) = rest.split_last_chunk_mut::<TAG_LEN>()?;
        let counter = self.window.expand(u32::from_le_bytes(*counter));
        // `u64::MAX` is never sent, and has no number after it.
        if counter == u64::MAX || !acceptable(&self.window, counter) {
            return None;
        }
        if !self.cipher.open(counter, data, tag) {
            return None;
        }
        self.window.mark(counter);
        Some(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: Key = [7; KEY_LEN];

    fn sealed(sealer: &Sealer, packet: &[u8]) -> Vec<u8> {
        sealer.seal(packet, &mut [0; MAX_DATAGRAM]).to_vec()
    }

    #[test]
    fn matches_the_gcm_specification() {
        // Test case 14 of "The Galois/Counter Mode of Operation" (AES-256): a zero key,
        // nonce and block.
        let cipher = Cipher::new(&[0; KEY_LEN]);
        let mut data = [0; 16];
        let tag = cipher.seal(0, &mut data);
        let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        assert_eq!(hex(&data), "cea7403d4d606b6e074ec5d3baf39d18");
        assert_eq!(hex(&tag), "d0d1c8a799996bf0265b98b5d48ab919");
    }

    #[test]
    fn datagrams_round_trip() {
        let (sealer, mut opener) = (Sealer::new(&KEY), Opener::new(&KEY));
        for len in [0, 1, 100, MAX_PACKET] {
            let packet: Vec<u8> = (0..len).map(|i| i as u8).collect();
            let mut datagram = sealed(&sealer, &packet);
            assert_eq!(datagram.len(), len + SEAL_LEN);
            assert!(len < 16 || !datagram.windows(16).any(|w| w == &packet[..16]));
            assert_eq!(opener.open(&mut datagram), Some(&packet[..]));
        }
        // The same packet looks different each time.
        let same = || sealed(&sealer, b"same")[COUNTER_LEN..].to_vec();
        assert_ne!(same(), same());
    }

    #[test]
    fn changed_datagrams_are_ignored() {
        let sealer = Sealer::new(&KEY);
        let datagram = sealed(&sealer, b"picture");
        for i in 0..datagram.len() {
            let mut changed = datagram.clone();
            changed[i] ^= 1;
            assert_eq!(Opener::new(&KEY).open(&mut changed), None, "byte {i}");
        }
        for len in 0..datagram.len() {
            let mut cut = datagram[..len].to_vec();
            assert_eq!(Opener::new(&KEY).open(&mut cut), None, "{len} bytes");
        }
        assert_eq!(Opener::new(&[8; 32]).open(&mut datagram.clone()), None);
        assert_eq!(Opener::new(&KEY).open(&mut [0xff; 64]), None);
        // A forgery doesn't get in the way of the real one.
        let mut opener = Opener::new(&KEY);
        let mut forged = datagram.clone();
        forged[..COUNTER_LEN].copy_from_slice(&(u32::MAX - 1).to_le_bytes());
        assert_eq!(opener.open(&mut forged), None);
        assert_eq!(opener.open(&mut datagram.clone()), Some(&b"picture"[..]));
    }

    #[test]
    fn repeated_datagrams_are_ignored() {
        let (sealer, mut opener) = (Sealer::new(&KEY), Opener::new(&KEY));
        let all: Vec<_> = (0..3000).map(|_| sealed(&sealer, b"x")).collect();
        let mut open = |i: usize| opener.open(&mut all[i].clone()).is_some();
        assert!(open(0));
        assert!(!open(0));
        // Reordered within the window is fine, once.
        assert!(open(5) && open(3) && open(4));
        assert!(!open(5) && !open(3) && !open(4));
        assert!(open(1500));
        assert!(!open(1500 - 1024), "just outside the window");
        assert!(open(1500 - 1023), "just inside");
        assert!(!open(1500 - 1023));
        // Numbers skipped over, however far, weren't seen.
        assert!(open(2999));
        assert!(open(2998) && open(2500) && !open(2500));
        assert!(!open(1));
    }

    #[test]
    fn numbers_carry_on_past_what_travels_of_them() {
        // Around 2^32, and 2^33, where the low bits wrap around.
        for start in [(1 << 32) - 1500, (1 << 33) - 700] {
            let sealer = Sealer::numbering_from(&KEY, start);
            let mut opener = Opener::new(&KEY);
            opener.window.next = start;
            let all: Vec<_> = (0..3000).map(|_| sealed(&sealer, b"x")).collect();
            let mut open = |i: usize| opener.open(&mut all[i].clone()).is_some();
            // In order, and reordered within the window, once each.
            assert!((0..1490).all(&mut open));
            assert!(open(1510) && open(1495) && open(1490) && !open(1495));
            assert!((1491..1495).chain(1496..1510).all(&mut open));
            assert!((1511..3000).all(&mut open));
            assert!(!open(2000) && !open(0));
        }
        // Every low value is taken for the nearest number.
        let mut window = Window::new();
        window.next = (5 << 32) + 10;
        assert_eq!(window.expand(9), (5 << 32) + 9);
        assert_eq!(window.expand(u32::MAX), (5 << 32) - 1);
        assert_eq!(window.expand(1 << 31), (5 << 32) + (1 << 31));
        assert_eq!(window.expand((1 << 31) + 11), (4 << 32) + (1 << 31) + 11);
        window.next = 3;
        assert_eq!(window.expand(u32::MAX), u64::from(u32::MAX));
    }

    #[test]
    fn window_forgets_nothing_in_order() {
        let mut window = Window::new();
        for number in 0..5000 {
            assert!(window.is_new(number));
            window.mark(number);
            assert!(!window.is_new(number));
            assert!(number == 0 || !window.is_new(number - 1));
        }
    }

    #[test]
    fn open_newest_takes_only_newer() {
        let (sealer, mut opener) = (Sealer::new(&KEY), Opener::new(&KEY));
        let all: Vec<_> = (0..3).map(|_| sealed(&sealer, &[])).collect();
        assert!(opener.open_newest(&mut all[1].clone()).is_some());
        assert!(opener.open_newest(&mut all[0].clone()).is_none());
        assert!(opener.open_newest(&mut all[1].clone()).is_none());
        assert!(opener.open_newest(&mut all[2].clone()).is_some());
    }
}
