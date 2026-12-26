//! Only the receiving peer answers authenticated ICMP echo requests. This
//! does not change Windows Firewall or pretend that the sender reached a peer.
use super::Pair;
use bytes::Bytes;
use etherparse::{Icmpv4Header, Icmpv4Type, Ipv4Header, PacketBuilder};
use std::time::{Duration, Instant};

pub(super) enum Disposition {
    Windows,
    Reply(Bytes),
}
pub(super) struct Echo {
    since: Instant,
    answered: u8,
}
impl Default for Echo {
    fn default() -> Self {
        Self {
            since: Instant::now(),
            answered: 0,
        }
    }
}
impl Echo {
    pub(super) fn inbound(&mut self, inbound: Pair, packet: &[u8]) -> Option<Disposition> {
        self.inbound_with_policy(inbound, packet, None, true, true)
    }

    // Check the caller's full policy once, before either Windows or ICMP sees the packet.
    #[inline]
    pub(super) fn inbound_with_policy(
        &mut self,
        inbound: Pair,
        packet: &[u8],
        reserved: Option<(u16, bool)>,
        authenticated: bool,
        agreed: bool,
    ) -> Option<Disposition> {
        if !inbound.valid_packet(packet, reserved, authenticated, agreed) {
            return None;
        }
        if packet[9] != 1 {
            return Some(Disposition::Windows);
        }
        self.handle_icmp(packet)
    }

    fn handle_icmp(&mut self, packet: &[u8]) -> Option<Disposition> {
        let (ip, body) = Ipv4Header::from_slice(packet).ok()?;
        if ip.is_fragmenting_payload()
            || ip.time_to_live == 0
            || ip.header_checksum != ip.calc_header_checksum()
        {
            return None;
        }
        let (icmp, payload) = Icmpv4Header::from_slice(body).ok()?;
        if icmp.checksum != icmp.icmp_type.calc_checksum(payload) {
            return None;
        }
        match icmp.icmp_type {
            Icmpv4Type::EchoReply(_) => Some(Disposition::Windows),
            Icmpv4Type::EchoRequest(header) => {
                if self.since.elapsed() >= Duration::from_secs(1) {
                    self.since = Instant::now();
                    self.answered = 0;
                }
                if self.answered >= 32 {
                    return None;
                }
                self.answered += 1;
                let mut reply = Vec::with_capacity(packet.len());
                PacketBuilder::ipv4(ip.destination, ip.source, 128)
                    .icmpv4_echo_reply(header.id, header.seq)
                    .write(&mut reply, payload)
                    .ok()?;
                Some(Disposition::Reply(reply.into()))
            }
            // Never let an untrusted virtual adapter install a route via ICMP redirect.
            _ => None,
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{lan::MTU, net};
    fn ips() -> Pair {
        Pair {
            local: connect_link::private_ip(net::owner(), 2).unwrap(),
            other: connect_link::private_ip(net::owner(), 4).unwrap(),
        }
    }
    fn request(pair: Pair, n: usize) -> Vec<u8> {
        let mut bytes = vec![];
        PacketBuilder::ipv4(pair.local.octets(), pair.other.octets(), 64)
            .icmpv4_echo_request(401, 65533)
            .write(&mut bytes, &vec![13; n])
            .unwrap();
        bytes
    }
    #[test]
    fn valid_icmp_round_trip() {
        let mut echo = Echo::default();
        let pair = ips();
        for n in [0, 1, 32, 33, 1019, MTU - 28] {
            let packet = request(pair, n);
            let Some(Disposition::Reply(reply)) = echo.inbound(pair, &packet) else {
                panic!("missing reply")
            };
            assert_eq!(reply.len(), packet.len());
            assert_eq!(reply[20..22], [0, 0]);
            assert_eq!(&reply[24..], &packet[24..]);
            assert_eq!(&reply[12..20], &pair.reverse().encode());
            assert!(matches!(
                echo.inbound(pair.reverse(), &reply),
                Some(Disposition::Windows)
            ));
        }
    }
    #[test]
    fn reject_corrupt_spoofed_fragmented_or_excessive_echo() {
        let mut echo = Echo::default();
        let pair = ips();
        let valid = request(pair, 33);
        for i in 0..valid.len() {
            let mut altered = valid.clone();
            altered[i] ^= 1;
            assert!(
                echo.inbound(pair, &altered).is_none(),
                "accepted bit change at {i}"
            );
            assert!(echo.inbound(pair, &valid[..i]).is_none());
        }
        let (mut header, body) = Ipv4Header::from_slice(&valid).unwrap();
        for (more_fragments, ttl) in [(true, 64), (false, 0)] {
            header.more_fragments = more_fragments;
            header.time_to_live = ttl;
            let mut packet = vec![];
            header.write(&mut packet).unwrap();
            packet.extend_from_slice(body);
            assert!(echo.inbound(pair, &packet).is_none());
        }
        assert!(echo.inbound(pair.reverse(), &valid).is_none());
        assert!(echo.inbound(pair, &request(pair, MTU - 27)).is_none());
        for _ in 0..32 {
            assert!(echo.inbound(pair, &valid).is_some())
        }
        assert!(echo.inbound(pair, &valid).is_none());
        echo.since -= Duration::from_secs(1);
        assert!(echo.inbound(pair, &valid).is_some());
    }
}
