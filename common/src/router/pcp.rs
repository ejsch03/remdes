//! PCP (RFC 6887), and NAT-PMP (RFC 6886) before it: a datagram asks the router to forward a
//! port, and its answer says from which public address.

use super::NoAnswer;
use crate::util::random;
use anyhow::{Result, anyhow, bail};
use std::{
    io::ErrorKind,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV4, UdpSocket},
    time::{Duration, Instant},
};

/// Where routers hear both.
pub const PORT: u16 = 5351;

/// UDP, by its protocol number.
const UDP: u8 = 17;

/// How long each try waits for an answer, before the next.
const WAITS: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_millis(1000),
];

/// As the program ends, it doesn't wait long.
const LAST_WAITS: [Duration; 1] = [Duration::from_millis(250)];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Version {
    Pcp,
    NatPmp,
}

/// What a router answered to PCP.
#[derive(Debug, PartialEq)]
enum Answer {
    /// It forwards from this public address, for so many seconds.
    Granted(SocketAddrV4, u32),
    /// It won't: why, as a PCP result code.
    Refused(u8),
    /// It speaks NAT-PMP only.
    Older,
}

/// A port a router forwards.
pub struct Mapping {
    router: SocketAddrV4,
    version: Version,
    /// What PCP knows the mapping by.
    nonce: [u8; 12],
    port: u16,
    pub external: SocketAddrV4,
}

impl Mapping {
    /// Asks `router` to forward `port` for `lifetime`; returns for how long it will.
    pub fn new(router: SocketAddrV4, port: u16, lifetime: Duration) -> Result<(Self, Duration)> {
        let mut mapping = Self {
            router,
            version: Version::Pcp,
            nonce: random(),
            port,
            // The same port, if it can be.
            external: SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port),
        };
        let lifetime = mapping.ask(lifetime, &WAITS)?;
        Ok((mapping, lifetime))
    }

    pub const fn protocol(&self) -> &'static str {
        match self.version {
            Version::Pcp => "PCP",
            Version::NatPmp => "NAT-PMP",
        }
    }

    pub fn renew(&mut self, lifetime: Duration) -> Result<Duration> {
        self.ask(lifetime, &WAITS)
    }

    pub fn delete(&mut self) {
        let _ = self.ask(Duration::ZERO, &LAST_WAITS);
    }

    /// Asks the router to forward the port for `lifetime` (none deletes it); returns for how
    /// long it will.
    fn ask(&mut self, lifetime: Duration, waits: &[Duration]) -> Result<Duration> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        socket.connect(self.router)?;
        let IpAddr::V4(local) = socket.local_addr()?.ip() else {
            bail!("no IPv4 address");
        };
        let seconds = u32::try_from(lifetime.as_secs()).unwrap_or(u32::MAX);
        if self.version == Version::Pcp {
            let (port, nonce) = (self.port, self.nonce);
            let request = pcp_request(local, port, self.external, seconds, &nonce);
            match exchange(&socket, &request, waits, |a| pcp_answer(a, port, &nonce))? {
                Answer::Granted(external, granted) => {
                    self.external = external;
                    return Ok(Duration::from_secs(granted.into()));
                }
                Answer::Refused(code) => {
                    bail!("asked by PCP, {}", pcp_problem(code))
                }
                Answer::Older => self.version = Version::NatPmp,
            }
        }
        let refused = |code| anyhow!("asked by NAT-PMP, {}", nat_pmp_problem(code));
        // (A mapping is deleted by asking for none.)
        let (ip, external) = match seconds {
            0 => (*self.external.ip(), 0),
            _ => {
                let ip = exchange(&socket, &[0, 0], waits, nat_pmp_address)?;
                (ip.map_err(refused)?, self.external.port())
            }
        };
        let request = nat_pmp_request(self.port, external, seconds);
        let port = self.port;
        let granted = exchange(&socket, &request, waits, |a| nat_pmp_answer(a, port))?;
        let (external, granted) = granted.map_err(refused)?;
        self.external = SocketAddrV4::new(ip, external);
        Ok(Duration::from_secs(granted.into()))
    }
}

/// Sends `request` until an answer comes that `read` makes something of, waiting `waits`
/// after each time.
fn exchange<T>(
    socket: &UdpSocket,
    request: &[u8],
    waits: &[Duration],
    mut read: impl FnMut(&[u8]) -> Option<T>,
) -> Result<T> {
    // What says that nothing listens there.
    let refused = |e: &std::io::Error| {
        matches!(
            e.kind(),
            ErrorKind::ConnectionRefused | ErrorKind::ConnectionReset
        )
    };
    let mut buf = [0; 1100];
    for wait in waits {
        match socket.send(request) {
            Err(e) if refused(&e) => return Err(NoAnswer.into()),
            result => result?,
        };
        let until = Instant::now() + *wait;
        while let Some(left) =
            (until.checked_duration_since(Instant::now())).filter(|t| !t.is_zero())
        {
            socket.set_read_timeout(Some(left))?;
            match socket.recv(&mut buf) {
                std::result::Result::Ok(len) => {
                    if let Some(answer) = read(&buf[..len]) {
                        return Ok(answer);
                    }
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => break,
                Err(e) if refused(&e) => return Err(NoAnswer.into()),
                Err(e) => return Err(e.into()),
            }
        }
    }
    Err(NoAnswer.into())
}

/// A PCP request to forward `port` from `external`, sent from `local`.
fn pcp_request(
    local: Ipv4Addr,
    port: u16,
    external: SocketAddrV4,
    lifetime: u32,
    nonce: &[u8; 12],
) -> [u8; 60] {
    let mut request = [0; 60];
    request[0] = 2; // the version
    request[1] = 1; // MAP
    request[4..8].copy_from_slice(&lifetime.to_be_bytes());
    request[8..24].copy_from_slice(&local.to_ipv6_mapped().octets());
    request[24..36].copy_from_slice(nonce);
    request[36] = UDP;
    request[40..42].copy_from_slice(&port.to_be_bytes());
    request[42..44].copy_from_slice(&external.port().to_be_bytes());
    request[44..60].copy_from_slice(&external.ip().to_ipv6_mapped().octets());
    request
}

/// What a PCP answer to a request for `port` says, if it's one.
fn pcp_answer(answer: &[u8], port: u16, nonce: &[u8; 12]) -> Option<Answer> {
    if answer.first() == Some(&0) {
        // NAT-PMP's way to say that it's all there is.
        return Some(Answer::Older);
    }
    // Version 2, an answer to MAP.
    if answer.len() < 24 || answer[0] != 2 || answer[1] != 0x81 {
        return None;
    }
    let ours = answer.len() >= 60
        && answer[24..36] == nonce[..]
        && answer[36] == UDP
        && answer[40..42] == port.to_be_bytes();
    match answer[3] {
        0 if ours => {
            let lifetime = u32::from_be_bytes(answer[4..8].try_into().ok()?);
            let external = u16::from_be_bytes(answer[42..44].try_into().ok()?);
            let ip: [u8; 16] = answer[44..60].try_into().ok()?;
            let ip = Ipv6Addr::from(ip).to_ipv4_mapped()?;
            Some(Answer::Granted(SocketAddrV4::new(ip, external), lifetime))
        }
        // (A request it couldn't read comes back short.)
        code if code != 0 && (ours || answer.len() < 60) => Some(Answer::Refused(code)),
        _ => None,
    }
}

fn pcp_problem(code: u8) -> String {
    match code {
        2 => "it doesn't let programs forward ports".into(),
        7 => "it isn't connected to the internet".into(),
        8 | 10 => "it forwards too many ports already".into(),
        11 => "it can't forward that port".into(),
        12 => "it sees this computer at another address (is there a router in between?)".into(),
        code => format!("error {code}"),
    }
}

/// A NAT-PMP request to forward `port` from `external` (0: any).
fn nat_pmp_request(port: u16, external: u16, lifetime: u32) -> [u8; 12] {
    let mut request = [0; 12];
    request[1] = 1; // UDP
    request[4..6].copy_from_slice(&port.to_be_bytes());
    request[6..8].copy_from_slice(&external.to_be_bytes());
    request[8..12].copy_from_slice(&lifetime.to_be_bytes());
    request
}

/// What a NAT-PMP answer to a request for `port` says, if it's one: the external port and
/// for how many seconds, or a result code.
fn nat_pmp_answer(answer: &[u8], port: u16) -> Option<std::result::Result<(u16, u32), u16>> {
    if answer.len() < 4 || answer[0] != 0 || answer[1] != 128 + 1 {
        return None;
    }
    match u16::from_be_bytes([answer[2], answer[3]]) {
        0 if answer.len() >= 16 && answer[8..10] == port.to_be_bytes() => Some(Ok((
            u16::from_be_bytes([answer[10], answer[11]]),
            u32::from_be_bytes(answer[12..16].try_into().ok()?),
        ))),
        0 => None,
        code => Some(Err(code)),
    }
}

/// What a NAT-PMP answer about the public address says, if it's one.
fn nat_pmp_address(answer: &[u8]) -> Option<std::result::Result<Ipv4Addr, u16>> {
    if answer.len() < 4 || answer[0] != 0 || answer[1] != 128 {
        return None;
    }
    match u16::from_be_bytes([answer[2], answer[3]]) {
        0 if answer.len() >= 12 => Some(Ok(Ipv4Addr::new(
            answer[8], answer[9], answer[10], answer[11],
        ))),
        0 => None,
        code => Some(Err(code)),
    }
}

fn nat_pmp_problem(code: u16) -> String {
    match code {
        2 => "it doesn't let programs forward ports".into(),
        3 => "it isn't connected to the internet".into(),
        4 => "it forwards too many ports already".into(),
        code => format!("error {code}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        net::SocketAddr,
        sync::{Arc, Mutex},
        thread,
    };

    const NONCE: [u8; 12] = [7; 12];
    const PUBLIC: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 7);

    /// A router on this computer that answers with `answer`, and keeps what it was asked.
    fn router(
        answer: impl Fn(&[u8]) -> Option<Vec<u8>> + Send + 'static,
    ) -> (SocketAddrV4, Arc<Mutex<Vec<Vec<u8>>>>) {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let SocketAddr::V4(addr) = socket.local_addr().unwrap() else {
            unreachable!()
        };
        let asked = Arc::new(Mutex::new(Vec::new()));
        let kept = asked.clone();
        thread::spawn(move || {
            let mut buf = [0; 1100];
            while let std::result::Result::Ok((len, from)) = socket.recv_from(&mut buf) {
                kept.lock().unwrap().push(buf[..len].to_vec());
                if let Some(answer) = answer(&buf[..len]) {
                    socket.send_to(&answer, from).unwrap();
                }
            }
        });
        (addr, asked)
    }

    /// What a PCP router answers when it grants `request`.
    fn granted(request: &[u8], external: u16, lifetime: u32) -> Vec<u8> {
        let mut answer = request.to_vec();
        answer[1] = 0x81;
        answer[3] = 0;
        answer[4..8].copy_from_slice(&lifetime.to_be_bytes());
        answer[8..24].fill(0);
        answer[42..44].copy_from_slice(&external.to_be_bytes());
        answer[44..60].copy_from_slice(&PUBLIC.to_ipv6_mapped().octets());
        answer
    }

    #[test]
    fn requests_are_laid_out_as_the_rfcs_say() {
        let local = Ipv4Addr::new(192, 168, 1, 5);
        let request = pcp_request(local, 54287, SocketAddrV4::new(PUBLIC, 54288), 3600, &NONCE);
        assert_eq!(request[..8], [2, 1, 0, 0, 0, 0, 0x0e, 0x10]);
        assert_eq!(request[8..24], local.to_ipv6_mapped().octets());
        assert_eq!(
            request[24..40],
            [7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 17, 0, 0, 0]
        );
        assert_eq!(request[40..44], [0xd4, 0x0f, 0xd4, 0x10]);
        assert_eq!(request[44..60], PUBLIC.to_ipv6_mapped().octets());
        let request = nat_pmp_request(54287, 54287, 3600);
        assert_eq!(
            request,
            [0, 1, 0, 0, 0xd4, 0x0f, 0xd4, 0x0f, 0, 0, 0x0e, 0x10]
        );
    }

    #[test]
    fn answers_are_read() {
        let request = pcp_request(
            Ipv4Addr::LOCALHOST,
            54287,
            SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 54287),
            3600,
            &NONCE,
        );
        let answer = granted(&request, 54290, 1800);
        let public = SocketAddrV4::new(PUBLIC, 54290);
        assert_eq!(
            pcp_answer(&answer, 54287, &NONCE),
            Some(Answer::Granted(public, 1800))
        );
        // Not for this request.
        assert_eq!(pcp_answer(&answer, 54287, &[8; 12]), None);
        assert_eq!(pcp_answer(&answer, 54288, &NONCE), None);
        assert_eq!(pcp_answer(&answer[..30], 54287, &NONCE), None);
        let mut refused = answer.clone();
        refused[3] = 2;
        assert_eq!(
            pcp_answer(&refused, 54287, &NONCE),
            Some(Answer::Refused(2))
        );
        assert_eq!(
            pcp_answer(&refused[..24], 54287, &NONCE),
            Some(Answer::Refused(2))
        );
        assert_eq!(
            pcp_answer(&[0, 129, 0, 1, 0, 0, 0, 0], 54287, &NONCE),
            Some(Answer::Older)
        );

        let answer = [
            0, 129, 0, 0, 0, 0, 0, 9, 0xd4, 0x0f, 0xd4, 0x11, 0, 0, 0x0e, 0x10,
        ];
        assert_eq!(nat_pmp_answer(&answer, 54287), Some(Ok((54289, 3600))));
        assert_eq!(nat_pmp_answer(&answer, 54288), None);
        assert_eq!(
            nat_pmp_answer(&[0, 129, 0, 2, 0, 0, 0, 9], 54287),
            Some(Err(2))
        );
        let answer = [0, 128, 0, 0, 0, 0, 0, 9, 203, 0, 113, 7];
        assert_eq!(nat_pmp_address(&answer), Some(Ok(PUBLIC)));
        assert_eq!(nat_pmp_address(&answer[..8]), None);
        assert_eq!(nat_pmp_address(&[0, 128, 0, 3]), Some(Err(3)));
    }

    #[test]
    fn routers_that_speak_pcp_forward() {
        let (addr, asked) = router(|request| Some(granted(request, 54287, 1800)));
        let (mut mapping, lifetime) = Mapping::new(addr, 54287, Duration::from_secs(3600)).unwrap();
        assert_eq!(lifetime, Duration::from_secs(1800));
        assert_eq!(mapping.protocol(), "PCP");
        assert_eq!(mapping.external, SocketAddrV4::new(PUBLIC, 54287));
        mapping.renew(Duration::from_secs(3600)).unwrap();
        mapping.delete();
        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 3);
        // Each time for the same mapping, the last time for none of it.
        assert!(
            asked
                .iter()
                .all(|request| request[24..36] == asked[0][24..36])
        );
        assert_eq!(asked[1][42..44], 54287u16.to_be_bytes());
        assert_eq!(asked[2][4..8], [0; 4]);
    }

    #[test]
    fn routers_that_speak_nat_pmp_forward() {
        let (addr, asked) = router(|request| match request {
            [2, ..] => Some(vec![0, 129, 0, 1, 0, 0, 0, 9]),
            [0, 0] => Some(vec![0, 128, 0, 0, 0, 0, 0, 9, 203, 0, 113, 7]),
            [0, 1, _, _, a, b, c, d, lifetime @ ..] => {
                let external = if [*c, *d] == [0, 0] {
                    [*a, *b]
                } else {
                    [*c, *d]
                };
                Some(
                    [
                        &[0, 129, 0, 0, 0, 0, 0, 9, *a, *b][..],
                        &external[..],
                        lifetime,
                    ]
                    .concat(),
                )
            }
            _ => None,
        });
        let (mut mapping, lifetime) = Mapping::new(addr, 54287, Duration::from_secs(3600)).unwrap();
        assert_eq!(lifetime, Duration::from_secs(3600));
        assert_eq!(mapping.protocol(), "NAT-PMP");
        assert_eq!(mapping.external, SocketAddrV4::new(PUBLIC, 54287));
        mapping.delete();
        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 4);
        assert_eq!(*asked[3], nat_pmp_request(54287, 0, 0));
    }

    #[test]
    fn refusals_are_told() {
        let (addr, _) = router(|request| {
            let mut answer = granted(request, 0, 0);
            answer[3] = 2;
            Some(answer)
        });
        let error = Mapping::new(addr, 54287, Duration::from_secs(3600))
            .err()
            .unwrap();
        let error = format!("{error:#}");
        assert_eq!(error, "asked by PCP, it doesn't let programs forward ports");
    }

    #[test]
    fn where_nothing_answers_it_soon_says_so() {
        let (addr, _) = router(|_| None);
        let started = Instant::now();
        let error = Mapping::new(addr, 54287, Duration::from_secs(3600))
            .err()
            .unwrap();
        assert!(error.is::<NoAnswer>());
        assert!(started.elapsed() < Duration::from_secs(3));
        // Nothing listens there at all.
        let addr = UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let SocketAddr::V4(addr) = addr else {
            unreachable!()
        };
        let started = Instant::now();
        let error = Mapping::new(addr, 54287, Duration::from_secs(3600))
            .err()
            .unwrap();
        assert!(error.is::<NoAnswer>());
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
