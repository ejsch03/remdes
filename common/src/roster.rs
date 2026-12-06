//! Who's watching: the sharer tells each viewer of all of them, which is admin, which
//! controls the sharer now, and which device each is (by [`crate::device::DeviceId::number`]),
//! so viewers can name each other's devices, and the names stay right when an address
//! changes. Where they are only the admin is told (and each viewer where it is itself). Each
//! has a number, which the admin's orders go by (see [`crate::proto::Order`]).

use crate::proto::{HEADER_LEN, KIND_ROSTER, MAX_PACKET, PacketHeader};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};

/// A viewer, as others see it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Member {
    /// Its number, for as long as it's there.
    pub number: u32,
    /// Where it is, if the viewer that's told may know.
    pub addr: Option<SocketAddr>,
    /// Its device's number.
    pub device: u64,
    /// It controls the sharer now.
    pub control: bool,
    /// It's the admin.
    pub admin: bool,
    /// It's the viewer that's told.
    pub you: bool,
}

/// Bytes of each on the wire: its address (IPv6, or IPv4 mapped; nothing but zeros if it's
/// not told), port, device, number and flags.
const MEMBER_LEN: usize = 16 + 2 + 8 + 4 + 1;

/// Members told of at most.
pub const MAX_MEMBERS: usize = 32;

const _: () = assert!(HEADER_LEN + MAX_MEMBERS * MEMBER_LEN <= MAX_PACKET);

const CONTROL: u8 = 1;
const YOU: u8 = 2;
const ADMIN: u8 = 4;

/// A packet that tells of `members` (the first [`MAX_MEMBERS`]), sent at `sent_us`.
pub fn roster_packet<'a>(
    buf: &'a mut [u8; MAX_PACKET],
    sent_us: u64,
    members: &[Member],
) -> &'a [u8] {
    let members = &members[..members.len().min(MAX_MEMBERS)];
    let header = PacketHeader {
        sent_us,
        kind: KIND_ROSTER,
        frame_id: members.len() as u32,
        ..Default::default()
    };
    buf[..HEADER_LEN].copy_from_slice(bytemuck::bytes_of(&header));
    let (outs, _) = buf[HEADER_LEN..].as_chunks_mut::<MEMBER_LEN>();
    for (member, out) in members.iter().zip(outs) {
        let (ip, port) = match member.addr {
            Some(addr) => match addr.ip() {
                IpAddr::V4(ip) => (ip.to_ipv6_mapped(), addr.port()),
                IpAddr::V6(ip) => (ip, addr.port()),
            },
            None => (Ipv6Addr::UNSPECIFIED, 0),
        };
        out[..16].copy_from_slice(&ip.octets());
        out[16..18].copy_from_slice(&port.to_le_bytes());
        out[18..26].copy_from_slice(&member.device.to_le_bytes());
        out[26..30].copy_from_slice(&member.number.to_le_bytes());
        out[30] = (u8::from(member.control) * CONTROL)
            | (u8::from(member.you) * YOU)
            | (u8::from(member.admin) * ADMIN);
    }
    &buf[..HEADER_LEN + members.len() * MEMBER_LEN]
}

/// Reads a [`roster_packet`], and when it was sent.
pub fn parse_roster(packet: &[u8]) -> Option<(u64, Vec<Member>)> {
    let header = PacketHeader::read(packet)?;
    let count = header.frame_id as usize;
    if header.kind != KIND_ROSTER
        || count > MAX_MEMBERS
        || packet.len() != HEADER_LEN + count * MEMBER_LEN
    {
        return None;
    }
    let member = |bytes: &[u8; MEMBER_LEN]| {
        let ip = Ipv6Addr::from(<[u8; 16]>::try_from(&bytes[..16]).unwrap());
        let ip = ip.to_ipv4_mapped().map_or(IpAddr::V6(ip), IpAddr::V4);
        let port = u16::from_le_bytes([bytes[16], bytes[17]]);
        Member {
            number: u32::from_le_bytes(bytes[26..30].try_into().unwrap()),
            addr: (port != 0 || !ip.is_unspecified()).then(|| SocketAddr::new(ip, port)),
            device: u64::from_le_bytes(bytes[18..26].try_into().unwrap()),
            control: bytes[30] & CONTROL != 0,
            admin: bytes[30] & ADMIN != 0,
            you: bytes[30] & YOU != 0,
        }
    };
    let members = packet[HEADER_LEN..]
        .as_chunks::<MEMBER_LEN>()
        .0
        .iter()
        .map(member);
    Some((header.sent_us, members.collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rosters_round_trip() {
        let members = [
            Member {
                number: 1,
                addr: Some("198.51.100.7:4000".parse().unwrap()),
                device: 0x0123_4567_89ab_cdef,
                control: true,
                admin: true,
                you: true,
            },
            Member {
                number: 7,
                addr: Some("[2001:db8::1]:54287".parse().unwrap()),
                device: 0,
                control: false,
                admin: false,
                you: false,
            },
            Member {
                number: u32::MAX,
                addr: None,
                device: 9,
                control: true,
                admin: false,
                you: false,
            },
        ];
        let mut buf = [0; MAX_PACKET];
        let packet = roster_packet(&mut buf, 77, &members).to_vec();
        assert_eq!(parse_roster(&packet), Some((77, members.to_vec())));
        assert_eq!(
            parse_roster(roster_packet(&mut buf, 1, &[])),
            Some((1, vec![]))
        );
        // Cut short, or too long, it's nothing.
        assert_eq!(parse_roster(&packet[..packet.len() - 1]), None);
        let mut longer = packet.clone();
        longer.push(0);
        assert_eq!(parse_roster(&longer), None);
    }

    #[test]
    fn only_so_many_are_told_of() {
        let member = Member {
            number: 3,
            addr: Some("192.0.2.1:1".parse().unwrap()),
            device: 1,
            control: false,
            admin: false,
            you: false,
        };
        let mut buf = [0; MAX_PACKET];
        let packet = roster_packet(&mut buf, 0, &[member; MAX_MEMBERS + 5]).to_vec();
        assert_eq!(parse_roster(&packet).unwrap().1.len(), MAX_MEMBERS);
    }
}
