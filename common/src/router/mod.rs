//! Gets the router to forward a port to this computer, so that others on the internet can
//! reach it there. Routers do that when asked by PCP, by NAT-PMP before it, or by UPnP; or
//! not at all, when that's turned off.

mod pcp;
mod upnp;

use anyhow::{Error, Result, bail};
use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, SocketAddrV4, UdpSocket},
    sync::Mutex,
    thread,
    time::Duration,
};

/// The router is asked to forward for this long at a time...
const LIFETIME: Duration = Duration::from_secs(60 * 60);

/// ...and asked again this often at least: routers forget when they restart.
const RENEW: Duration = Duration::from_secs(20 * 60);

/// How soon it's asked again when it didn't forward.
const RETRY: Duration = Duration::from_secs(60);

/// How soon it's asked again at the soonest.
const LEAST_WAIT: Duration = Duration::from_secs(15);

/// How the router forwards the port.
#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    /// From this public address, as asked by this protocol.
    Forwarded(SocketAddrV4, &'static str),
    /// Not at all: why.
    Failed(String),
}

/// Keeps the router forwarding a port to this computer.
pub struct Forward {
    port: u16,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    mapping: Option<Mapping>,
    /// How the router forwards, once it was asked.
    status: Option<Status>,
    /// The program ends.
    closed: bool,
}

impl Forward {
    /// For this UDP port.
    pub fn new(port: u16) -> Self {
        Self {
            port,
            state: Mutex::default(),
        }
    }

    /// Asks the router to forward the port, again and again, and tells `changed` whenever how
    /// it does that changes.
    pub fn run(&self, mut changed: impl FnMut(&Status)) -> ! {
        let mut told = None;
        loop {
            let Some((status, wait)) = self.ask() else {
                thread::sleep(RENEW);
                continue;
            };
            if told.as_ref() != Some(&status) {
                self.state.lock().unwrap().status = Some(status.clone());
                changed(&status);
                told = Some(status);
            }
            thread::sleep(wait);
        }
    }

    /// Asks the router once, unless the program ends; returns how it went, and when to ask
    /// again.
    fn ask(&self) -> Option<(Status, Duration)> {
        // Not under the lock: the router may take seconds to answer.
        let mapping = {
            let mut state = self.state.lock().unwrap();
            if state.closed {
                return None;
            }
            state.mapping.take()
        };
        let asked = match mapping {
            Some(mut mapping) => mapping.renew().map(|lifetime| (mapping, lifetime)),
            None => Mapping::new(self.port),
        };
        let (mut mapping, lifetime) = match asked {
            std::result::Result::Ok(asked) => asked,
            Err(e) => return Some((Status::Failed(format!("{e:#}")), RETRY)),
        };
        let status = Status::Forwarded(mapping.public(), mapping.protocol());
        let mut state = self.state.lock().unwrap();
        match state.closed {
            true => mapping.delete(),
            false => state.mapping = Some(mapping),
        }
        Some((status, (lifetime / 2).clamp(LEAST_WAIT, RENEW)))
    }

    /// How the router forwards, once it was asked.
    pub fn status(&self) -> Option<Status> {
        self.state.lock().unwrap().status.clone()
    }

    /// Asks the router to stop forwarding, as the program ends.
    pub fn close(&self) {
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        if let Some(mut mapping) = state.mapping.take() {
            mapping.delete();
        }
    }
}

/// Whether others on the internet can't reach `ip`: it's private, or the carrier's own
/// (shared by its customers, behind another router).
pub fn is_private(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    let shared = a == 100 && b & 0xc0 == 64;
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || shared
}

/// The router didn't answer: it doesn't speak the protocol, or has it turned off.
#[derive(Debug)]
struct NoAnswer;

impl fmt::Display for NoAnswer {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("no answer")
    }
}

impl std::error::Error for NoAnswer {}

/// A port the router forwards.
enum Mapping {
    Pcp(pcp::Mapping),
    Upnp(upnp::Mapping),
}

impl Mapping {
    /// Asks the router to forward `port`; returns for how long it will.
    fn new(port: u16) -> Result<(Self, Duration)> {
        let gateway = gateway();
        let mut problems: Vec<Error> = Vec::new();
        if let Some(gateway) = gateway {
            let router = SocketAddrV4::new(gateway, pcp::PORT);
            match pcp::Mapping::new(router, port, LIFETIME) {
                std::result::Result::Ok((mapping, lifetime)) => {
                    return Ok((Self::Pcp(mapping), lifetime));
                }
                Err(e) => problems.push(e),
            }
        }
        match upnp::Mapping::new(gateway, port, LIFETIME) {
            std::result::Result::Ok((mapping, lifetime)) => {
                return Ok((Self::Upnp(mapping), lifetime));
            }
            Err(e) => problems.push(e),
        }
        let refusals: Vec<String> = (problems.iter())
            .filter(|problem| !problem.is::<NoAnswer>())
            .map(|problem| format!("{problem:#}"))
            .collect();
        match (refusals.is_empty(), gateway) {
            (false, _) => bail!("{}", refusals.join("; ")),
            (true, Some(_)) => {
                bail!("it doesn't answer PCP, NAT-PMP or UPnP, which may be turned off")
            }
            (true, None) => bail!("no router answers UPnP, and the system names none"),
        }
    }

    fn public(&self) -> SocketAddrV4 {
        match self {
            Self::Pcp(mapping) => mapping.external,
            Self::Upnp(mapping) => mapping.external,
        }
    }

    fn protocol(&self) -> &'static str {
        match self {
            Self::Pcp(mapping) => mapping.protocol(),
            Self::Upnp(_) => "UPnP",
        }
    }

    /// Asks for it again; returns for how long the router will forward.
    fn renew(&mut self) -> Result<Duration> {
        match self {
            Self::Pcp(mapping) => mapping.renew(LIFETIME),
            Self::Upnp(mapping) => mapping.renew(),
        }
    }

    fn delete(&mut self) {
        match self {
            Self::Pcp(mapping) => mapping.delete(),
            Self::Upnp(mapping) => mapping.delete(),
        }
    }
}

/// This computer's address on the way to `peer`.
fn local_toward(peer: SocketAddrV4) -> Result<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.connect(peer)?;
    match socket.local_addr()?.ip() {
        IpAddr::V4(ip) if !ip.is_unspecified() => Ok(ip),
        _ => bail!("no IPv4 address on the way to {peer}"),
    }
}

/// The IPv4 router this computer reaches the internet by, as the system says.
#[cfg(target_os = "linux")]
fn gateway() -> Option<Ipv4Addr> {
    default_route(&std::fs::read_to_string("/proc/net/route").ok()?)
}

/// The IPv4 router this computer reaches the internet by, as the system says.
#[cfg(windows)]
fn gateway() -> Option<Ipv4Addr> {
    /// `MIB_IPFORWARDROW`.
    #[repr(C)]
    #[derive(Default)]
    struct Route {
        destination: u32,
        mask: u32,
        policy: u32,
        next_hop: u32,
        interface: u32,
        kind: u32,
        protocol: u32,
        age: u32,
        next_hop_as: u32,
        metrics: [u32; 5],
    }
    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetBestRoute(destination: u32, source: u32, route: *mut Route) -> u32;
    }
    // The way to anywhere on the internet. (Addresses in the order of their bytes in memory.)
    let anywhere = Ipv4Addr::new(1, 1, 1, 1);
    let mut route = Route::default();
    // SAFETY: a plain call, with a struct of the layout it fills.
    let status = unsafe { GetBestRoute(u32::from_ne_bytes(anywhere.octets()), 0, &mut route) };
    let gateway = Ipv4Addr::from(route.next_hop.to_ne_bytes());
    (status == 0 && !gateway.is_unspecified() && gateway != anywhere).then_some(gateway)
}

#[cfg(not(any(target_os = "linux", windows)))]
fn gateway() -> Option<Ipv4Addr> {
    None
}

/// The router of the best default route in a table like Linux's `/proc/net/route`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn default_route(table: &str) -> Option<Ipv4Addr> {
    let hex = |field: &str| u32::from_str_radix(field, 16).ok();
    let routes = table.lines().skip(1).filter_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [_, destination, gateway, flags, _, _, metric, mask, ..] = fields[..] else {
            return None;
        };
        // To anywhere, up, by way of a router.
        let default = hex(destination)? == 0 && hex(mask)? == 0 && hex(flags)? & 3 == 3;
        // (Its bytes, in the order they're in memory.)
        let gateway = Ipv4Addr::from(hex(gateway)?.to_ne_bytes());
        default.then_some((metric.parse::<u32>().ok()?, gateway))
    });
    routes
        .min_by_key(|(metric, _)| *metric)
        .map(|(_, gateway)| gateway)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_endian = "little")]
    fn the_router_is_in_the_routing_table() {
        let table = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
wlan0\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0
eth0\t00000000\t0100000A\t0003\t0\t0\t100\t00000000\t0\t0\t0
eth0\t0000000A\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0
";
        assert_eq!(default_route(table), Some(Ipv4Addr::new(10, 0, 0, 1)));
        // Routes that are down, or to somewhere in particular, don't count.
        let table = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
eth0\t00000000\t0100000A\t0002\t0\t0\t100\t00000000\t0\t0\t0
eth0\t0000000A\t0101A8C0\t0003\t0\t0\t100\t00FFFFFF\t0\t0\t0
";
        assert_eq!(default_route(table), None);
        assert_eq!(default_route(""), None);
    }

    #[test]
    fn private_addresses_are_told() {
        for ip in [
            "192.168.1.7",
            "10.1.2.3",
            "172.20.0.1",
            "100.64.0.2",
            "169.254.3.4",
        ] {
            assert!(is_private(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "203.0.113.10",
            "198.51.100.2",
            "8.8.8.8",
            "100.128.0.1",
            "172.32.0.1",
        ] {
            assert!(!is_private(ip.parse().unwrap()), "{ip}");
        }
    }
}
