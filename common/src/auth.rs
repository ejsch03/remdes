//! Limits how often each address may guess the password.

use std::{
    collections::HashMap,
    net::IpAddr,
    time::{Duration, Instant},
};

/// Guesses an address gets, at most.
pub const MAX_GUESSES: u32 = 8;
/// How long an address waits for each guess back.
pub const GUESS_REFILL: Duration = Duration::from_secs(6 * 60 * 60);
/// Addresses tracked at most, by default.
const MAX_TRACKED: usize = 65_536;

/// Wrong guesses allowed per address: up to [`MAX_GUESSES`], each coming back after
/// [`GUESS_REFILL`]. An IPv6 address counts as its /64 network, which one machine can
/// easily fill with addresses.
pub struct GuessLimit {
    buckets: HashMap<Option<IpAddr>, Bucket>,
    /// Addresses tracked at most; beyond that, new addresses share one allowance.
    tracked: usize,
    /// Guesses an address gets, and how long it waits for each back.
    max: u32,
    refill: Duration,
}

impl Default for GuessLimit {
    fn default() -> Self {
        Self::tracking(MAX_TRACKED)
    }
}

/// One address's guesses.
#[derive(Clone, Copy, Debug)]
struct Bucket {
    left: u32,
    /// When the next guess comes back (counting from here) while below the maximum.
    since: Instant,
}

impl Bucket {
    /// Adds the guesses that came back by `now`, of `max`, one each `refill`.
    fn refill(&mut self, now: Instant, max: u32, refill: Duration) {
        if self.left >= max {
            self.since = now;
            return;
        }
        let back = now.saturating_duration_since(self.since).as_secs() / refill.as_secs().max(1);
        let back = u32::try_from(back).unwrap_or(u32::MAX);
        self.left = self.left.saturating_add(back).min(max);
        self.since += refill * back.min(max);
        if self.left >= max {
            self.since = now;
        }
    }
}

/// The address an IP counts as: its canonical form, or its network.
pub fn group(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => {
            let net = u128::from(v6) & !((1u128 << 64) - 1);
            IpAddr::V6(net.into())
        }
        v4 => v4,
    }
}

impl GuessLimit {
    /// For this many addresses at once; more share what another one gets. So however many
    /// there are, there's a limit to all their guesses.
    pub fn tracking(addresses: usize) -> Self {
        Self {
            buckets: HashMap::new(),
            tracked: addresses,
            max: MAX_GUESSES,
            refill: GUESS_REFILL,
        }
    }

    /// With `max` guesses per address, each coming back after `refill`.
    pub fn with(max: u32, refill: Duration) -> Self {
        Self {
            max,
            refill,
            ..Self::default()
        }
    }

    /// The bucket `ip`'s guesses are in, if it has one of its own (`None` is the shared
    /// one).
    fn key(&self, ip: IpAddr) -> Option<IpAddr> {
        Some(group(ip)).filter(|ip| self.buckets.contains_key(&Some(*ip)))
    }

    /// Takes a guess for `ip` before checking it, so guesses made at once can't
    /// overdraw; [`Self::refund`] gives it back when it was right. Fails with how long
    /// until the next guess when none are left.
    pub fn take(&mut self, ip: IpAddr, now: Instant) -> Result<u32, Duration> {
        // Addresses whose guesses all came back are like new ones.
        if self.buckets.len() >= self.tracked {
            let (max, refill) = (self.max, self.refill);
            self.buckets.retain(|_, bucket| {
                bucket.refill(now, max, refill);
                bucket.left < max
            });
        }
        let key = match self.key(ip) {
            None if self.buckets.len() < self.tracked => Some(group(ip)),
            key => key,
        };
        let bucket = self.buckets.entry(key).or_insert(Bucket {
            left: self.max,
            since: now,
        });
        bucket.refill(now, self.max, self.refill);
        if bucket.left == 0 {
            return Err((bucket.since + self.refill).saturating_duration_since(now));
        }
        bucket.left -= 1;
        Ok(bucket.left)
    }

    /// Gives back a guess taken for `ip`: it was right, or never made.
    pub fn refund(&mut self, ip: IpAddr, now: Instant) {
        let key = self.key(ip);
        if let Some(bucket) = self.buckets.get_mut(&key) {
            bucket.refill(now, self.max, self.refill);
            bucket.left = (bucket.left + 1).min(self.max);
            if bucket.left >= self.max {
                self.buckets.remove(&key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(60 * 60);

    #[test]
    fn eight_guesses_then_one_every_six_hours() {
        let (mut limit, start) = (GuessLimit::default(), Instant::now());
        let ip: IpAddr = "203.0.113.7".parse().unwrap();
        for left in (0..8).rev() {
            assert_eq!(limit.take(ip, start), Ok(left));
        }
        assert_eq!(limit.take(ip, start + HOUR), Err(5 * HOUR));
        // One comes back after six hours, from the first wrong guess.
        assert_eq!(limit.take(ip, start + 6 * HOUR), Ok(0));
        assert_eq!(limit.take(ip, start + 7 * HOUR), Err(5 * HOUR));
        // A long wait brings back at most eight.
        let later = start + 1000 * HOUR;
        for left in (0..8).rev() {
            assert_eq!(limit.take(ip, later), Ok(left));
        }
        assert!(limit.take(ip, later).is_err());
        // Other addresses have their own guesses.
        assert_eq!(limit.take("203.0.113.8".parse().unwrap(), later), Ok(7));
    }

    #[test]
    fn right_guesses_cost_nothing() {
        let (mut limit, now) = (GuessLimit::default(), Instant::now());
        let ip: IpAddr = "198.51.100.1".parse().unwrap();
        for _ in 0..100 {
            assert_eq!(limit.take(ip, now), Ok(7));
            limit.refund(ip, now);
        }
        assert!(limit.buckets.is_empty());
        // Guesses checked at once each take one.
        for left in (0..8).rev() {
            assert_eq!(limit.take(ip, now), Ok(left));
        }
        assert!(limit.take(ip, now).is_err());
    }

    #[test]
    fn a_full_table_shares_one_allowance() {
        let (mut limit, now) = (GuessLimit::default(), Instant::now());
        let ip = |i: usize| IpAddr::from(std::net::Ipv4Addr::from(0x0a00_0000 + i as u32));
        for i in 0..MAX_TRACKED {
            assert_eq!(limit.take(ip(i), now), Ok(7));
        }
        // Newcomers share; those known keep their own.
        assert_eq!(limit.take(ip(MAX_TRACKED), now), Ok(7));
        assert_eq!(limit.take(ip(MAX_TRACKED + 1), now), Ok(6));
        assert_eq!(limit.take(ip(5), now), Ok(6));
        // A guess comes back to where it was taken from, even once there's room.
        limit.refund(ip(0), now);
        limit.refund(ip(1), now);
        limit.refund(ip(MAX_TRACKED + 1), now);
        assert_eq!(
            limit.take(ip(MAX_TRACKED + 2), now),
            Ok(7),
            "there's room again"
        );
        assert_eq!(limit.buckets[&None].left, 7);
        // Once their guesses came back, everyone's forgotten.
        let later = now + 48 * HOUR;
        assert_eq!(limit.take(ip(MAX_TRACKED + 3), later), Ok(7));
        assert_eq!(limit.buckets.len(), 1);
    }

    #[test]
    fn all_guesses_can_be_limited() {
        let (mut limit, now) = (GuessLimit::tracking(4), Instant::now());
        let ip = |i: u8| IpAddr::from([203, 0, 113, i]);
        let mut guesses = |now| {
            let all = (0..=255).flat_map(|i| [ip(i); MAX_GUESSES as usize]);
            all.filter(|ip| limit.take(*ip, now).is_ok()).count()
        };
        // Four addresses' worth, and one for all others.
        let most = 5 * MAX_GUESSES as usize;
        assert_eq!(guesses(now), most);
        assert_eq!(guesses(now), 0);
        assert_eq!(guesses(now + GUESS_REFILL), 5);
        assert_eq!(guesses(now + 100 * GUESS_REFILL), most);
    }

    #[test]
    fn ipv6_counts_per_network() {
        let (mut limit, now) = (GuessLimit::default(), Instant::now());
        for i in 0..8 {
            let ip: IpAddr = format!("2001:db8:1:2::{i:x}").parse().unwrap();
            assert_eq!(limit.take(ip, now), Ok(7 - i));
        }
        assert!(
            limit
                .take("2001:db8:1:2:ffff::1".parse().unwrap(), now)
                .is_err()
        );
        assert_eq!(limit.take("2001:db8:1:3::1".parse().unwrap(), now), Ok(7));
        // IPv4 seen through IPv6 is still IPv4.
        let mapped: IpAddr = "::ffff:192.0.2.1".parse().unwrap();
        limit.take(mapped, now).unwrap();
        assert_eq!(limit.take("192.0.2.1".parse().unwrap(), now), Ok(6));
    }
}
