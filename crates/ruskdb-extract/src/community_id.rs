//! Community IDs: a hash that names the two ends of a connection, by the
//! public specification of the Zeek project.

use std::net::IpAddr;

use base64::Engine;
use sha1::{Digest, Sha1};

/// One connection. Ports are only there for protocols that have them, and
/// type and code are those of ICMP.
#[derive(Debug, Clone, Copy)]
pub struct Flow {
    pub source: IpAddr,
    pub target: IpAddr,
    pub protocol: u8,
    pub ends: Option<Ends>,
}

#[derive(Debug, Clone, Copy)]
pub enum Ends {
    Ports(u16, u16),
    Icmp { kind: u16, code: u16 },
}

/// Numbers of protocols by name.
const PROTOCOLS: [(&str, u8); 12] = [
    ("icmp", 1),
    ("igmp", 2),
    ("tcp", 6),
    ("udp", 17),
    ("gre", 47),
    ("icmp6", 58),
    ("icmpv6", 58),
    ("ipv6-icmp", 58),
    ("eigrp", 88),
    ("ospf", 89),
    ("pim", 103),
    ("sctp", 132),
];

/// The number IANA gave a protocol.
pub fn protocol(name: &str) -> Option<u8> {
    PROTOCOLS.iter().find(|(known, _)| known.eq_ignore_ascii_case(name)).map(|(_, number)| *number)
}

/// The other half of a question and answer in ICMP. Both get the same ID.
fn answer(v6: bool, kind: u16) -> Option<u16> {
    let pairs: &[(u16, u16)] = if v6 {
        &[(128, 129), (133, 134), (135, 136), (130, 131), (139, 140), (144, 145)]
    } else {
        &[(8, 0), (13, 14), (15, 16), (10, 9), (17, 18)]
    };
    pairs.iter().find_map(|(ask, reply)| match kind {
        k if k == *ask => Some(*reply),
        k if k == *reply => Some(*ask),
        _ => None,
    })
}

impl Flow {
    pub fn id(&self, seed: u16) -> String {
        let mut one_way = false;
        let ports = self.ends.map(|ends| match ends {
            Ends::Ports(source, target) => (source, target),
            Ends::Icmp { kind, code } => {
                let reply = answer(self.protocol == 58, kind);
                one_way = reply.is_none();
                (kind, reply.unwrap_or(code))
            }
        });
        // One of the fourth version counts as that however it is written.
        let octets = |ip: IpAddr| match ip.to_canonical() {
            IpAddr::V4(ip) => (u128::from(ip.to_bits()), ip.octets().to_vec()),
            IpAddr::V6(ip) => (ip.to_bits(), ip.octets().to_vec()),
        };
        // The lower one is the first.
        let mut ends = [
            (octets(self.source), ports.map(|ports| ports.0)),
            (octets(self.target), ports.map(|ports| ports.1)),
        ];
        if !one_way && (ends[1].0.0, ends[1].1) < (ends[0].0.0, ends[0].1) {
            ends.swap(0, 1);
        }
        let mut hash = Sha1::new();
        hash.update(seed.to_be_bytes());
        hash.update(&ends[0].0.1);
        hash.update(&ends[1].0.1);
        hash.update([self.protocol, 0]);
        for port in ends.iter().filter_map(|(_, port)| *port) {
            hash.update(port.to_be_bytes());
        }
        format!("1:{}", base64::engine::general_purpose::STANDARD.encode(hash.finalize()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_ids() {
        // Example values of the specification.
        let id = |source: &str, target: &str, name: &str, ends: Ends| {
            let (source, target) = (source.parse().unwrap(), target.parse().unwrap());
            Flow { source, target, protocol: protocol(name).unwrap(), ends: Some(ends) }.id(0)
        };
        let tcp = "1:LQU9qZlK+B5F3KDmev6m5PMibrg=";
        assert_eq!(id("128.232.110.120", "66.35.250.204", "TCP", Ends::Ports(34855, 80)), tcp);
        assert_eq!(id("66.35.250.204", "128.232.110.120", "tcp", Ends::Ports(80, 34855)), tcp);
        assert_eq!(id("::ffff:128.232.110.120", "66.35.250.204", "tcp", Ends::Ports(34855, 80)), tcp);
        let ping = Ends::Icmp { kind: 8, code: 0 };
        assert_eq!(id("192.168.0.89", "192.168.0.1", "icmp", ping), "1:X0snYXpgwiv9TZtqg64sgzUn6Dk=");
    }
}
