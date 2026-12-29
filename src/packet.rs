//! VRRP v2 (RFC 3768) and v3 (RFC 5798) advertisements over IPv4 and IPv6.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

pub const PROTOCOL: u8 = 112;
pub const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 18);
pub const GROUP6: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0x12);

/// The multicast group of the family that `ip` belongs to.
pub fn group(ip: IpAddr) -> IpAddr {
    if ip.is_ipv4() { GROUP.into() } else { GROUP6.into() }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Advert {
    pub version: u8,
    pub vrid: u8,
    pub priority: u8,
    pub interval_ms: u32,
    pub addresses: Vec<IpAddr>,
    /// Plain-text password, version 2 only.
    pub password: Option<[u8; 8]>,
}

/// Why a packet was not accepted. The text is also the metric label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reject {
    Malformed,
    Checksum,
    Version,
    Ttl,
    Password,
    Interval,
    UnknownPeer,
    /// For another group of nodes: it has none of our addresses.
    OtherAddresses,
}

impl Reject {
    pub fn as_str(self) -> &'static str {
        match self {
            Reject::Malformed => "malformed",
            Reject::Checksum => "checksum",
            Reject::Version => "version",
            Reject::Ttl => "ttl",
            Reject::Password => "password",
            Reject::Interval => "interval",
            Reject::UnknownPeer => "unknown_peer",
            Reject::OtherAddresses => "other_addresses",
        }
    }
}

pub struct IpPacket<'a> {
    pub src: IpAddr,
    pub dst: IpAddr,
    /// Called hop limit in IPv6.
    pub ttl: u8,
    pub payload: &'a [u8],
}

/// Splits what a raw IPv4 socket returns into the header fields we need and the payload.
pub fn parse_ip(buf: &[u8]) -> Result<IpPacket<'_>, Reject> {
    if buf.len() < 20 || buf[0] >> 4 != 4 {
        return Err(Reject::Malformed);
    }
    let header = usize::from(buf[0] & 0x0f) * 4;
    let total = usize::from(u16::from_be_bytes([buf[2], buf[3]]));
    if header < 20 || total < header || total > buf.len() || buf[9] != PROTOCOL {
        return Err(Reject::Malformed);
    }
    Ok(IpPacket {
        src: Ipv4Addr::new(buf[12], buf[13], buf[14], buf[15]).into(),
        dst: Ipv4Addr::new(buf[16], buf[17], buf[18], buf[19]).into(),
        ttl: buf[8],
        payload: &buf[header..total],
    })
}

fn sum(data: &[u8]) -> u32 {
    data.chunks(2)
        .map(|c| u32::from(u16::from_be_bytes([c[0], c.get(1).copied().unwrap_or(0)])))
        .sum()
}

fn octets(ip: IpAddr) -> Vec<u8> {
    match ip {
        IpAddr::V4(ip) => ip.octets().to_vec(),
        IpAddr::V6(ip) => ip.octets().to_vec(),
    }
}

fn checksum(version: u8, src: IpAddr, dst: IpAddr, data: &[u8]) -> u16 {
    let mut total = sum(data);
    // Version 3 also covers a pseudo-header; version 2 does not.
    if version == 3 {
        total += sum(&octets(src)) + sum(&octets(dst));
        total += u32::from(PROTOCOL) + data.len() as u32;
    }
    while total > 0xffff {
        total = (total & 0xffff) + (total >> 16);
    }
    !(total as u16)
}

impl Advert {
    pub fn encode(&self, src: IpAddr, dst: IpAddr) -> Vec<u8> {
        let mut out = vec![
            self.version << 4 | 1,
            self.vrid,
            self.priority,
            self.addresses.len() as u8,
        ];
        if self.version == 3 {
            out.extend(((self.interval_ms / 10) as u16 & 0x0fff).to_be_bytes());
        } else {
            out.push(u8::from(self.password.is_some()));
            out.push((self.interval_ms / 1000) as u8);
        }
        out.extend([0, 0]);
        for a in &self.addresses {
            out.extend(octets(*a));
        }
        if self.version == 2 {
            out.extend(self.password.unwrap_or_default());
        }
        let c = checksum(self.version, src, dst, &out);
        out[6..8].copy_from_slice(&c.to_be_bytes());
        out
    }

    pub fn decode(data: &[u8], src: IpAddr, dst: IpAddr) -> Result<Advert, Reject> {
        if data.len() < 8 || data[0] & 0x0f != 1 {
            return Err(Reject::Malformed);
        }
        let version = data[0] >> 4;
        let trailer = match version {
            2 if src.is_ipv4() => 8,
            3 => 0,
            _ => return Err(Reject::Version),
        };
        let count = usize::from(data[3]);
        let end = 8 + count * if src.is_ipv4() { 4 } else { 16 };
        if count == 0 || data.len() < end + trailer {
            return Err(Reject::Malformed);
        }
        if checksum(version, src, dst, data) != 0 {
            return Err(Reject::Checksum);
        }
        let (interval_ms, password) = if version == 3 {
            let cs = u16::from_be_bytes([data[4], data[5]]) & 0x0fff;
            (u32::from(cs) * 10, None)
        } else {
            let password = match data[4] {
                0 => None,
                1 => data[end..end + 8].try_into().ok(),
                _ => return Err(Reject::Password),
            };
            (u32::from(data[5]) * 1000, password)
        };
        if interval_ms == 0 {
            return Err(Reject::Interval);
        }
        Ok(Advert {
            version,
            vrid: data[1],
            priority: data[2],
            interval_ms,
            addresses: if src.is_ipv4() {
                let (all, _) = data[8..end].as_chunks::<4>();
                all.iter().map(|c| Ipv4Addr::from(*c).into()).collect()
            } else {
                let (all, _) = data[8..end].as_chunks::<16>();
                all.iter().map(|c| Ipv6Addr::from(*c).into()).collect()
            },
            password,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    /// Version 2, version 3 and version 3 over IPv6, each with its source.
    fn samples() -> Vec<(Advert, IpAddr)> {
        let v3 = Advert {
            version: 3,
            vrid: 51,
            priority: 150,
            interval_ms: 1000,
            addresses: vec![ip("10.0.0.100"), ip("10.0.0.101")],
            password: None,
        };
        let v2 = Advert {
            version: 2,
            password: Some(*b"secret\0\0"),
            ..v3.clone()
        };
        let v6 = Advert {
            addresses: vec![ip("fd00::100"), ip("fe80::100")],
            ..v3.clone()
        };
        vec![(v2, ip("10.0.0.1")), (v3, ip("10.0.0.1")), (v6, ip("fe80::1"))]
    }

    #[test]
    fn round_trip() {
        for (a, src) in samples() {
            let dst = group(src);
            assert_eq!(Advert::decode(&a.encode(src, dst), src, dst), Ok(a));
        }
    }

    #[test]
    fn every_flipped_bit_is_noticed() {
        for (a, src) in samples() {
            let dst = group(src);
            let good = a.encode(src, dst);
            for bit in 0..good.len() * 8 {
                let mut bad = good.clone();
                bad[bit / 8] ^= 1 << (bit % 8);
                assert_ne!(Advert::decode(&bad, src, dst), Ok(a.clone()), "{a:?} bit {bit}");
            }
        }
    }

    #[test]
    fn version_3_covers_the_source_address() {
        for (a, src) in samples().into_iter().skip(1) {
            let dst = group(src);
            let other = if src.is_ipv4() { ip("10.0.0.9") } else { ip("fe80::9") };
            let got = Advert::decode(&a.encode(src, dst), other, dst);
            assert_eq!(got, Err(Reject::Checksum));
        }
    }

    #[test]
    fn there_is_no_version_2_over_ipv6() {
        let (a, _) = samples().remove(0);
        let (src, dst) = (ip("fe80::1"), GROUP6.into());
        assert_eq!(Advert::decode(&a.encode(src, dst), src, dst), Err(Reject::Version));
    }

    #[test]
    fn hostile_input_never_panics() {
        let mut seed = 1u32;
        for len in 0..80 {
            for _ in 0..500 {
                let mut data: Vec<u8> = (0..len)
                    .map(|_| {
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        (seed >> 24) as u8
                    })
                    .collect();
                let _ = parse_ip(&data);
                if len >= 10 {
                    data[0] = 0x45;
                    data[9] = PROTOCOL;
                    let _ = parse_ip(&data);
                    // make the checksum valid so that decoding goes deeper
                    for (v, src) in [(2u8, ip("10.0.0.1")), (3, ip("10.0.0.1")), (3, ip("fe80::1"))] {
                        data[0] = v << 4 | 1;
                        data[6..8].fill(0);
                        let c = checksum(v, src, group(src), &data);
                        data[6..8].copy_from_slice(&c.to_be_bytes());
                        let _ = Advert::decode(&data, src, group(src));
                    }
                }
            }
        }
    }
}
