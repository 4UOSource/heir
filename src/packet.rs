//! VRRP v2 (RFC 3768) and v3 (RFC 5798) advertisements over IPv4.

use std::net::Ipv4Addr;

pub const PROTOCOL: u8 = 112;
pub const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 18);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Advert {
    pub version: u8,
    pub vrid: u8,
    pub priority: u8,
    pub interval_ms: u32,
    pub addresses: Vec<Ipv4Addr>,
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
    pub src: Ipv4Addr,
    pub dst: Ipv4Addr,
    pub ttl: u8,
    pub payload: &'a [u8],
}

/// Splits what a raw socket returns into the header fields we need and the payload.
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
        src: Ipv4Addr::new(buf[12], buf[13], buf[14], buf[15]),
        dst: Ipv4Addr::new(buf[16], buf[17], buf[18], buf[19]),
        ttl: buf[8],
        payload: &buf[header..total],
    })
}

fn sum(data: &[u8]) -> u32 {
    data.chunks(2)
        .map(|c| u32::from(u16::from_be_bytes([c[0], c.get(1).copied().unwrap_or(0)])))
        .sum()
}

fn checksum(version: u8, src: Ipv4Addr, dst: Ipv4Addr, data: &[u8]) -> u16 {
    let mut total = sum(data);
    // Version 3 also covers a pseudo-header; version 2 does not.
    if version == 3 {
        total += sum(&src.octets()) + sum(&dst.octets());
        total += u32::from(PROTOCOL) + data.len() as u32;
    }
    while total > 0xffff {
        total = (total & 0xffff) + (total >> 16);
    }
    !(total as u16)
}

impl Advert {
    pub fn encode(&self, src: Ipv4Addr, dst: Ipv4Addr) -> Vec<u8> {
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
            out.extend(a.octets());
        }
        if self.version == 2 {
            out.extend(self.password.unwrap_or_default());
        }
        let c = checksum(self.version, src, dst, &out);
        out[6..8].copy_from_slice(&c.to_be_bytes());
        out
    }

    pub fn decode(data: &[u8], src: Ipv4Addr, dst: Ipv4Addr) -> Result<Advert, Reject> {
        if data.len() < 8 || data[0] & 0x0f != 1 {
            return Err(Reject::Malformed);
        }
        let version = data[0] >> 4;
        let trailer = match version {
            2 => 8,
            3 => 0,
            _ => return Err(Reject::Version),
        };
        let count = usize::from(data[3]);
        let end = 8 + count * 4;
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
            addresses: data[8..end]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| Ipv4Addr::from(*c))
                .collect(),
            password,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);

    fn advert(version: u8) -> Advert {
        Advert {
            version,
            vrid: 51,
            priority: 150,
            interval_ms: 1000,
            addresses: vec![Ipv4Addr::new(10, 0, 0, 100), Ipv4Addr::new(10, 0, 0, 101)],
            password: (version == 2).then_some(*b"secret\0\0"),
        }
    }

    #[test]
    fn round_trip() {
        for v in [2, 3] {
            let a = advert(v);
            assert_eq!(Advert::decode(&a.encode(SRC, GROUP), SRC, GROUP), Ok(a));
        }
    }

    #[test]
    fn every_flipped_bit_is_noticed() {
        for v in [2, 3] {
            let good = advert(v).encode(SRC, GROUP);
            for bit in 0..good.len() * 8 {
                let mut bad = good.clone();
                bad[bit / 8] ^= 1 << (bit % 8);
                assert_ne!(Advert::decode(&bad, SRC, GROUP), Ok(advert(v)), "v{v} bit {bit}");
            }
        }
    }

    #[test]
    fn version_3_covers_the_source_address() {
        let data = advert(3).encode(SRC, GROUP);
        let other = Ipv4Addr::new(10, 0, 0, 9);
        assert_eq!(Advert::decode(&data, other, GROUP), Err(Reject::Checksum));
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
                    for v in [2u8, 3] {
                        data[0] = v << 4 | 1;
                        data[6..8].fill(0);
                        let c = checksum(v, SRC, GROUP, &data);
                        data[6..8].copy_from_slice(&c.to_be_bytes());
                        let _ = Advert::decode(&data, SRC, GROUP);
                    }
                }
            }
        }
    }
}
