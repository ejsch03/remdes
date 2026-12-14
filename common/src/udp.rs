//! The UDP socket everything goes through. Bound to no address in particular, it takes
//! IPv4 and IPv6 alike, where the system has both.

use socket2::{Domain, Protocol, SockRef, Socket, Type};
use std::{
    io::{self, ErrorKind},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    sync::OnceLock,
    time::Duration,
};

// Windows' errors (winsock2.h) for a datagram longer than the buffer, and for one sent
// earlier that went too far.
const WSAEMSGSIZE: i32 = 10040;
const WSAENETRESET: i32 = 10052;

pub struct Udp {
    socket: UdpSocket,
    /// It's an IPv6 socket: to it, IPv4 addresses are IPv6 ones with a prefix.
    v6: bool,
    /// What it's connected to.
    peer: OnceLock<SocketAddr>,
}

/// What came of waiting for a datagram.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Received {
    /// A datagram of this many bytes came, from this address.
    Datagram(usize, SocketAddr),
    /// None came in time.
    Nothing,
    /// Something on the way, or at the other end, says that nothing takes datagrams sent
    /// there. Anyone can make that up: it's a hint at most.
    Refused,
}

/// The address itself, if it's an IPv4 address in IPv6's clothing.
pub fn canonical(addr: SocketAddr) -> SocketAddr {
    match addr.ip().to_canonical() {
        IpAddr::V4(v4) => (v4, addr.port()).into(),
        IpAddr::V6(_) => addr,
    }
}

impl Udp {
    /// Binds to `addr`. `[::]` takes IPv4 as well.
    pub fn bind(addr: SocketAddr) -> io::Result<Self> {
        let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
        if addr.is_ipv6() && addr.ip().is_unspecified() {
            socket.set_only_v6(false)?;
        }
        socket.bind(&addr.into())?;
        Ok(Self {
            socket: socket.into(),
            v6: addr.is_ipv6(),
            peer: OnceLock::new(),
        })
    }

    /// Binds to every address: IPv6 and IPv4, or only IPv4 where there's no IPv6.
    pub fn bind_any(port: u16) -> io::Result<Self> {
        Self::bind((Ipv6Addr::UNSPECIFIED, port).into())
            .or_else(|_| Self::bind((Ipv4Addr::UNSPECIFIED, port).into()))
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr().map(canonical)
    }

    /// Whether datagrams can be sent to `addr`, as far as its kind goes.
    pub fn reaches(&self, addr: SocketAddr) -> bool {
        match (self.v6, canonical(addr)) {
            (false, addr) => addr.is_ipv4(),
            (true, SocketAddr::V6(_)) => true,
            (true, SocketAddr::V4(_)) => {
                (self.local_addr()).is_ok_and(|local| local.ip().is_unspecified())
            }
        }
    }

    /// Makes room for bursts that arrive faster than they're read. The system may cap it.
    pub fn set_receive_buffer(&self, bytes: usize) -> io::Result<()> {
        SockRef::from(&self.socket).set_recv_buffer_size(bytes)
    }

    /// How long [`Udp::receive`] waits; forever if `None`.
    pub fn set_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        // A timeout of zero is an error, not a short one.
        let timeout = timeout.map(|timeout| timeout.max(Duration::from_millis(1)));
        self.socket.set_read_timeout(timeout)
    }

    /// From here on, takes datagrams from `addr` only, and [`Udp::send`] sends there. That's
    /// for good: there's no connecting to another.
    pub fn connect(&self, addr: SocketAddr) -> io::Result<()> {
        let addr = canonical(addr);
        match self.peer.get() {
            Some(peer) if *peer == addr => Ok(()),
            Some(_) => Err(ErrorKind::AlreadyExists.into()),
            None => {
                self.socket.connect(self.native(addr))?;
                let _ = self.peer.set(addr);
                Ok(())
            }
        }
    }

    pub fn send_to(&self, datagram: &[u8], addr: SocketAddr) -> io::Result<()> {
        // Some systems don't let connected sockets name an address, not even the one.
        if self.peer.get() == Some(&addr) {
            return self.send(datagram);
        }
        self.socket
            .send_to(datagram, self.native(addr))
            .map(drop)
            .or_else(not_about_this)
    }

    /// Sends to the address it's connected to.
    pub fn send(&self, datagram: &[u8]) -> io::Result<()> {
        self.socket.send(datagram).map(drop).or_else(not_about_this)
    }

    /// Waits for a datagram. Fails only for a reason to stop.
    pub fn receive(&self, buf: &mut [u8]) -> io::Result<Received> {
        match self.socket.recv_from(buf) {
            Ok((len, from)) => Ok(Received::Datagram(len, canonical(from))),
            Err(e) => match e.kind() {
                ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted => {
                    Ok(Received::Nothing)
                }
                _ if is_refusal(&e) => Ok(Received::Refused),
                // Not one of ours, and longer than any.
                _ if cfg!(windows) && e.raw_os_error() == Some(WSAEMSGSIZE) => {
                    Ok(Received::Nothing)
                }
                _ => Err(e),
            },
        }
    }

    /// `addr` the way this socket takes it.
    fn native(&self, addr: SocketAddr) -> SocketAddr {
        match canonical(addr) {
            SocketAddr::V4(v4) if self.v6 => (v4.ip().to_ipv6_mapped(), v4.port()).into(),
            addr => addr,
        }
    }
}

/// Whether it's the answer to a datagram sent earlier, which is reported with a later call
/// (Linux: refused or unreachable, Windows: reset).
fn is_refusal(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::ConnectionRefused
            | ErrorKind::ConnectionReset
            | ErrorKind::HostUnreachable
            | ErrorKind::NetworkUnreachable
            | ErrorKind::NetworkDown
    ) || cfg!(windows) && e.raw_os_error() == Some(WSAENETRESET)
}

/// A send that failed because of an earlier one is like one that got lost on the way.
fn not_about_this(e: io::Error) -> io::Result<()> {
    match e.kind() {
        ErrorKind::ConnectionRefused | ErrorKind::ConnectionReset => Ok(()),
        _ => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANY_PORT: u16 = 0;

    fn receive(udp: &Udp) -> (Vec<u8>, SocketAddr) {
        let mut buf = [0; 64];
        udp.set_timeout(Some(Duration::from_secs(2))).unwrap();
        match udp.receive(&mut buf).unwrap() {
            Received::Datagram(len, from) => (buf[..len].to_vec(), from),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn takes_ipv4_and_ipv6_alike() {
        let both = Udp::bind_any(ANY_PORT).unwrap();
        let port = both.local_addr().unwrap().port();
        let mut ones = vec![Udp::bind("127.0.0.1:0".parse().unwrap()).unwrap()];
        // With IPv6 turned off (some VPNs do that), IPv6 sockets still open, but there's
        // no ::1 to bind.
        if both.reaches("[::1]:1".parse().unwrap())
            && let Ok(one) = Udp::bind("[::1]:0".parse().unwrap())
        {
            ones.push(one);
        }
        for one in ones {
            let addr = one.local_addr().unwrap();
            one.send_to(b"hello", (addr.ip(), port).into()).unwrap();
            assert_eq!(receive(&both), (b"hello".to_vec(), addr));
            both.send_to(b"hi", addr).unwrap();
            let (datagram, from) = receive(&one);
            assert_eq!(datagram, b"hi");
            assert_eq!(from, (addr.ip(), port).into(), "seen as it is");
        }
    }

    #[test]
    fn connects_to_either() {
        let both = Udp::bind_any(ANY_PORT).unwrap();
        let (one, other) = (
            Udp::bind("127.0.0.1:0".parse().unwrap()).unwrap(),
            Udp::bind("127.0.0.1:0".parse().unwrap()).unwrap(),
        );
        both.connect(one.local_addr().unwrap()).unwrap();
        both.send(b"hello").unwrap();
        let (datagram, from) = receive(&one);
        assert_eq!(datagram, b"hello");
        // Nobody else's datagrams are taken.
        other.send_to(b"mine", from).unwrap();
        one.send_to(b"yours", from).unwrap();
        assert_eq!(receive(&both).0, b"yours");
        both.send_to(b"again", one.local_addr().unwrap()).unwrap();
        assert_eq!(receive(&one).0, b"again");
        // It's connected for good.
        assert!(both.connect(one.local_addr().unwrap()).is_ok());
        assert!(both.connect(other.local_addr().unwrap()).is_err());
    }

    #[test]
    fn tells_what_it_reaches() {
        let (v4, v6) = (
            "192.0.2.1:1".parse().unwrap(),
            "[2001:db8::1]:1".parse().unwrap(),
        );
        let mapped = "[::ffff:192.0.2.1]:1".parse().unwrap();
        let only4 = Udp::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        assert!(only4.reaches(v4) && only4.reaches(mapped) && !only4.reaches(v6));
        if let Ok(only6) = Udp::bind("[::1]:0".parse().unwrap()) {
            assert!(!only6.reaches(v4) && !only6.reaches(mapped) && only6.reaches(v6));
            let both = Udp::bind_any(ANY_PORT).unwrap();
            assert!(both.reaches(v4) && both.reaches(mapped) && both.reaches(v6));
        }
    }

    #[test]
    fn silence_and_refusals_are_no_errors() {
        let udp = Udp::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        udp.set_timeout(Some(Duration::ZERO)).unwrap();
        assert_eq!(udp.receive(&mut [0; 8]).unwrap(), Received::Nothing);
        // A port nobody listens on.
        let gone = Udp::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = gone.local_addr().unwrap();
        drop(gone);
        udp.connect(addr).unwrap();
        udp.set_timeout(Some(Duration::from_secs(1))).unwrap();
        udp.send(b"anyone?").unwrap();
        if cfg!(any(target_os = "linux", windows)) {
            assert_eq!(udp.receive(&mut [0; 8]).unwrap(), Received::Refused);
        }
        udp.send(b"anyone?").unwrap();
        std::thread::sleep(Duration::from_millis(50));
        udp.send(b"still not?").unwrap();
    }

    #[test]
    fn ipv4_is_ipv4_however_it_is_written() {
        let plain: SocketAddr = "192.0.2.1:99".parse().unwrap();
        assert_eq!(canonical("[::ffff:192.0.2.1]:99".parse().unwrap()), plain);
        assert_eq!(canonical(plain), plain);
        let v6: SocketAddr = "[2001:db8::1]:99".parse().unwrap();
        assert_eq!(canonical(v6), v6);
    }
}
