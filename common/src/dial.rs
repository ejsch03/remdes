//! How a viewer gets to a sharer: it knocks at the sharer's address until there's an
//! answer, and joins (see [`crate::handshake`]).

use crate::{
    SECOND, UDP_PORT,
    gate::ATTEMPT_TIMEOUT,
    handshake::{self, Entry, Join, REMEMBER_LEN, Step},
    proto::MAX_DATAGRAM,
    udp::{Received, Udp},
};
use anyhow::{Context, Result, ensure};
use std::{
    io,
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

/// How often to say the same again until there's a reply.
const KNOCK_INTERVAL: Duration = Duration::from_millis(100);

/// How long to knock with no answer...
const KNOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// ...but long enough for a sharer to have room again, if it's there and has none.
const ROOM_TIMEOUT: Duration = ATTEMPT_TIMEOUT.saturating_add(Duration::from_secs(2));

/// When nothing but refusals comes for this long, there's nobody. (It may be an answer to
/// something older.)
const REFUSAL_TIMEOUT: Duration = SECOND;

/// How long the sharer gets to decide whether to let the viewer in.
const VERDICT_TIMEOUT: Duration = Duration::from_secs(5);

/// Where to knock at once, at most.
const MAX_PLACES: usize = 16;

/// Where a sharer is: at one of these addresses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target(pub Vec<SocketAddr>);

impl Target {
    /// Looks up an address, as people write it: a host name or an IP, with a port or
    /// without.
    pub fn resolve(address: &str) -> Result<Self> {
        Ok(Self(resolve(address, UDP_PORT)?))
    }
}

/// The addresses of a host: a name or an IP, with a port or without (then it's `port`).
pub fn resolve(host: &str, port: u16) -> Result<Vec<SocketAddr>> {
    let host = host.trim();
    ensure!(!host.is_empty(), "no address to connect to");
    let found = if let Ok(addr) = host.parse::<SocketAddr>() {
        Ok(vec![addr])
    } else if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        Ok(vec![(ip, port).into()])
    } else if host.contains(':') {
        host.to_socket_addrs().map(Vec::from_iter)
    } else {
        (host, port).to_socket_addrs().map(Vec::from_iter)
    };
    let mut found = found.with_context(|| format!("can't find {host}"))?;
    let mut seen = Vec::new();
    found.retain(|addr| !seen.contains(addr) && (seen.push(*addr), true).1);
    ensure!(!found.is_empty(), "can't find {host}");
    Ok(found)
}

/// Addresses for people to read.
pub(crate) fn list(addrs: &[SocketAddr]) -> String {
    let addrs: Vec<_> = addrs.iter().map(SocketAddr::to_string).collect();
    addrs.join(" or ")
}

/// A sharer that made an offer: it's there, and waits for the viewer's answer.
pub struct Door<'a> {
    udp: &'a Udp,
    join: Join,
    sharer: SocketAddr,
}

/// Knocks until the sharer makes an offer, to `join` as it says. Returns nothing if `stop`
/// got set meanwhile.
pub fn reach<'a>(
    udp: &'a Udp,
    target: &Target,
    join: Join,
    stop: &AtomicBool,
) -> Result<Option<Door<'a>>> {
    let mut search = Search::new(udp, target, join)?;
    let start = Instant::now();
    let mut buf = [0; MAX_DATAGRAM];
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        search.give_up(now - start)?;
        let next = search.say(now)?;
        udp.set_timeout(Some(next.saturating_duration_since(Instant::now())))?;
        match udp.receive(&mut buf)? {
            Received::Nothing => {}
            Received::Refused => search.refused = true,
            Received::Datagram(len, from) => {
                if let Some(sharer) = search.hear(&buf[..len], from)? {
                    return Ok(Some(search.door(sharer)));
                }
            }
        }
    }
    Ok(None)
}

/// A search for a sharer.
struct Search<'a> {
    udp: &'a Udp,
    join: Join,
    /// Where to knock.
    places: Vec<SocketAddr>,
    knock_at: Instant,
    /// Something says that nobody's there.
    refused: bool,
}

impl<'a> Search<'a> {
    fn new(udp: &'a Udp, target: &Target, join: Join) -> Result<Self> {
        let mut places = target.0.clone();
        places.retain(|addr| udp.reaches(*addr));
        places.truncate(MAX_PLACES);
        ensure!(
            !places.is_empty(),
            "there's no way to {} from {}",
            list(&target.0),
            udp.local_addr()?
        );
        // This way refusals are heard of.
        if let [only] = &places[..] {
            udp.connect(*only)
                .with_context(|| format!("there's no way to {only}"))?;
        }
        Ok(Self {
            udp,
            join,
            places,
            knock_at: Instant::now(),
            refused: false,
        })
    }

    /// Fails if it has been tried for long enough.
    fn give_up(&self, after: Duration) -> Result<()> {
        if self.join.is_crowded() {
            ensure!(
                after < ROOM_TIMEOUT,
                "too many are connecting to the sharer at once: try again in a moment"
            );
            return Ok(());
        }
        let there = list(&self.places);
        ensure!(
            !self.refused || after < REFUSAL_TIMEOUT,
            "nothing answers at {there}: is the sharer running?"
        );
        ensure!(
            after < KNOCK_TIMEOUT,
            "no answer from {there}: is it the right address, and does the sharer's firewall let UDP in?"
        );
        Ok(())
    }

    /// Says what it's time to say; returns when to say more.
    fn say(&mut self, now: Instant) -> Result<Instant> {
        if now >= self.knock_at {
            self.knock_at = now + KNOCK_INTERVAL;
            let knocked: Vec<_> = self.places.iter().map(|to| self.knock(*to)).collect();
            any(knocked)?;
        }
        Ok(self.knock_at)
    }

    fn knock(&self, to: SocketAddr) -> io::Result<()> {
        self.udp.send_to(&self.join.knock(to), to)
    }

    /// Takes a datagram that came from `from`. Returns where the sharer is, once it's there.
    fn hear(&mut self, datagram: &[u8], from: SocketAddr) -> Result<Option<SocketAddr>> {
        match self.join.receive(datagram, from)? {
            Step::Nothing | Step::Joined(_) | Step::CodeWanted { .. } => {}
            Step::KnockAgain(at) => drop(self.knock(at)),
            Step::Offered(sharer) => return Ok(Some(sharer)),
        }
        Ok(None)
    }

    /// The sharer made an offer, from this address.
    fn door(self, sharer: SocketAddr) -> Door<'a> {
        Door {
            udp: self.udp,
            join: self.join,
            sharer,
        }
    }
}

/// Whether any of these worked out; if not, why.
fn any(results: Vec<io::Result<()>>) -> io::Result<()> {
    let worked = results.iter().any(Result::is_ok);
    match results.into_iter().find_map(Result::err) {
        Some(e) if !worked => Err(e),
        _ => Ok(()),
    }
}

impl Door<'_> {
    /// Where the sharer is.
    pub const fn sharer(&self) -> SocketAddr {
        self.sharer
    }

    /// Answers the offer, and connects the socket to the sharer if it lets the viewer in:
    /// the stream comes right after. If the sharer wants a one-time code too, gets one from
    /// `ask_code`, which hears how many guesses are left if the last one was wrong (and
    /// gives nothing to give up). Returns nothing if `stop` got set meanwhile.
    /// Joins, giving the sharer `remembered` if it wants a one-time code (the secret of an
    /// earlier login that one let in), else what `ask_code` says.
    pub fn enter(
        mut self,
        stop: &AtomicBool,
        mut remembered: Option<[u8; REMEMBER_LEN]>,
        mut ask_code: impl FnMut(Option<u32>) -> Option<String>,
    ) -> Result<Option<handshake::Viewer>> {
        let mut said = self.join.answer()?.to_vec();
        let (mut start, mut say_at) = (Instant::now(), Instant::now());
        let mut buf = [0; MAX_DATAGRAM];
        while !stop.load(Ordering::Relaxed) {
            let now = Instant::now();
            ensure!(
                now - start < VERDICT_TIMEOUT,
                "the sharer stopped answering"
            );
            if now >= say_at {
                say_at = now + KNOCK_INTERVAL;
                self.udp.send_to(&said, self.sharer)?;
            }
            let wait = say_at.saturating_duration_since(Instant::now());
            self.udp.set_timeout(Some(wait))?;
            let Received::Datagram(len, from) = self.udp.receive(&mut buf)? else {
                continue;
            };
            match self.join.receive(&buf[..len], from)? {
                Step::Joined(viewer) => {
                    self.udp.connect(self.sharer)?;
                    return Ok(Some(*viewer));
                }
                Step::CodeWanted { left } => {
                    said = match remembered.take() {
                        Some(secret) => self.join.enter(Entry::Remembered(secret))?.to_vec(),
                        None => match ask_code(left) {
                            None => return Ok(None),
                            Some(code) => self.join.code(&code)?.to_vec(),
                        },
                    };
                    (start, say_at) = (Instant::now(), Instant::now());
                }
                _ => {}
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::Gate;
    use std::{
        sync::{Arc, mpsc},
        thread,
    };

    fn bind() -> Udp {
        Udp::bind("127.0.0.1:0".parse().unwrap()).unwrap()
    }

    /// A thread that takes datagrams until this is dropped.
    struct Background {
        stop: Arc<AtomicBool>,
        thread: Option<thread::JoinHandle<()>>,
        addr: SocketAddr,
    }

    impl Background {
        fn run(udp: Udp, mut take: impl FnMut(&Udp, &[u8], SocketAddr) + Send + 'static) -> Self {
            let addr = udp.local_addr().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = stop.clone();
            let thread = thread::spawn(move || {
                udp.set_timeout(Some(Duration::from_millis(5))).unwrap();
                let mut buf = [0; MAX_DATAGRAM];
                while !stopped.load(Ordering::Relaxed) {
                    if let Received::Datagram(len, from) = udp.receive(&mut buf).unwrap() {
                        take(&udp, &buf[..len], from);
                    }
                }
            });
            Self {
                stop,
                thread: Some(thread),
                addr,
            }
        }
    }

    impl Drop for Background {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            let _ = self.thread.take().unwrap().join();
        }
    }

    /// A sharer; says when a viewer got in.
    fn sharer(mut gate: Gate) -> (Background, mpsc::Receiver<SocketAddr>) {
        let (admitted, viewers) = mpsc::channel();
        let sharer = Background::run(bind(), move |udp, datagram, from| {
            let Some(reply) = gate.receive(datagram, from, Instant::now()) else {
                return;
            };
            udp.send_to(&reply.datagram, from).unwrap();
            if matches!(reply.outcome, Some(Ok(_))) {
                let _ = admitted.send(from);
            }
        });
        (sharer, viewers)
    }

    fn enter(udp: &Udp, target: &Target, password: &str) -> Result<Option<handshake::Viewer>> {
        let stop = AtomicBool::new(false);
        match reach(udp, target, Join::new(password), &stop)? {
            Some(door) => door.enter(&stop, None, |_| None),
            None => Ok(None),
        }
    }

    #[test]
    fn addresses_take_the_default_port() {
        let at = |s: &str| list(&resolve(s, 1234).unwrap());
        assert_eq!(at("203.0.113.5"), "203.0.113.5:1234");
        assert_eq!(at(" 203.0.113.5:99 "), "203.0.113.5:99");
        assert_eq!(at("2001:db8::1"), "[2001:db8::1]:1234");
        assert_eq!(at("[2001:db8::1]"), "[2001:db8::1]:1234");
        assert_eq!(at("[2001:db8::1]:99"), "[2001:db8::1]:99");
        assert!(at("localhost").contains("127.0.0.1:1234"));
        assert!(at("localhost:99").contains("127.0.0.1:99"));
        assert!(resolve("", 1).is_err());
        assert!(resolve("no such host.invalid", 1).is_err());
    }

    #[test]
    fn targets_are_hosts() {
        let host = Target::resolve("203.0.113.5").unwrap();
        assert_eq!(host, Target(vec![([203, 0, 113, 5], UDP_PORT).into()]));
        assert!(Target::resolve("someone@203.0.113.5").is_err());
    }

    #[test]
    fn viewers_get_in() {
        for password in ["", "hunter22"] {
            let (sharer, viewers) = sharer(Gate::new(password));
            let udp = bind();
            let target = Target(vec![sharer.addr]);
            assert!(enter(&udp, &target, password).unwrap().is_some());
            assert_eq!(viewers.recv().unwrap(), udp.local_addr().unwrap());
        }
    }

    #[test]
    fn any_address_that_answers_will_do() {
        let (sharer, _viewers) = sharer(Gate::new(""));
        let silent = bind();
        let target = Target(vec![silent.local_addr().unwrap(), sharer.addr]);
        let udp = bind();
        assert!(enter(&udp, &target, "").unwrap().is_some());
        // From here on it only listens to the sharer.
        silent.send_to(b"hello", udp.local_addr().unwrap()).unwrap();
        udp.set_timeout(Some(Duration::from_millis(50))).unwrap();
        let mut buf = [0; MAX_DATAGRAM];
        let heard = std::iter::from_fn(|| match udp.receive(&mut buf).unwrap() {
            Received::Datagram(len, _) => Some(buf[..len].to_vec()),
            _ => None,
        });
        assert!(heard.into_iter().all(|datagram| datagram != b"hello"));
    }

    #[test]
    fn refusals_say_why() {
        let (sharer, _viewers) = sharer(Gate::new("hunter22"));
        let target = Target(vec![sharer.addr]);
        let error = |password| {
            let entered = enter(&bind(), &target, password);
            format!("{:#}", entered.err().unwrap())
        };
        assert!(error("hunter23").contains("7 more guesses"));
        assert!(error("").contains("has a password"));
    }

    #[test]
    fn waits_for_room() {
        let (sharer, _viewers) = sharer(Gate::new("hunter22"));
        let target = Target(vec![sharer.addr]);
        let stop = AtomicBool::new(false);
        // Viewers that knock, and then don't answer.
        for _ in 0..8 {
            let udp = bind();
            assert!(
                reach(&udp, &target, Join::new("hunter22"), &stop)
                    .unwrap()
                    .is_some()
            );
        }
        let start = Instant::now();
        assert!(enter(&bind(), &target, "hunter22").unwrap().is_some());
        assert!(start.elapsed() > KNOCK_TIMEOUT);
    }

    #[test]
    fn nobody_there_is_noticed() {
        let gone = bind();
        let target = Target(vec![gone.local_addr().unwrap()]);
        drop(gone);
        let start = Instant::now();
        let error = enter(&bind(), &target, "").err().unwrap().to_string();
        if cfg!(target_os = "linux") {
            assert!(error.contains("is the sharer running"), "{error}");
            assert!(start.elapsed() < 2 * REFUSAL_TIMEOUT);
        }
        // IPv6, from an IPv4 socket.
        let target = Target(vec!["[2001:db8::1]:1".parse().unwrap()]);
        let error = enter(&bind(), &target, "").err().unwrap().to_string();
        assert!(error.contains("there's no way to"), "{error}");
    }

    #[test]
    fn stopping_is_quick() {
        let silent = bind();
        let target = Target(vec![silent.local_addr().unwrap()]);
        let stop = AtomicBool::new(false);
        thread::scope(|s| {
            let start = Instant::now();
            let reaching = s
                .spawn(|| reach(&bind(), &target, Join::new(""), &stop).map(|door| door.is_none()));
            thread::sleep(Duration::from_millis(250));
            stop.store(true, Ordering::Relaxed);
            assert!(reaching.join().unwrap().unwrap());
            assert!(start.elapsed() < Duration::from_millis(600));
        });
    }
}
