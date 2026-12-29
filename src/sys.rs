//! Everything that talks to the kernel directly. All `unsafe` code lives here.

use crate::config::Cidr;
use crate::packet::{self, GROUP, GROUP6, IpPacket, PROTOCOL};
use libc::{c_int, c_void};
use std::ffi::{CStr, CString};
use std::io::{self, Error};
use std::mem::{size_of, zeroed};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

fn cvt(r: isize) -> io::Result<usize> {
    usize::try_from(r).map_err(|_| Error::last_os_error())
}

/// Repeats a call that a signal has interrupted.
fn retry(mut call: impl FnMut() -> isize) -> io::Result<usize> {
    loop {
        match cvt(call()) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            r => return r,
        }
    }
}

fn socket(domain: c_int, kind: c_int, protocol: c_int) -> io::Result<OwnedFd> {
    // SAFETY: no pointers; a non-negative result is a new descriptor we own.
    unsafe {
        let fd = libc::socket(domain, kind | libc::SOCK_CLOEXEC, protocol);
        cvt(fd as isize)?;
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

fn setopt<T>(fd: &OwnedFd, level: c_int, name: c_int, value: &T) -> io::Result<()> {
    // SAFETY: the pointer and length describe `value`, a plain C struct or integer.
    let r = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            level,
            name,
            (value as *const T).cast::<c_void>(),
            size_of::<T>() as u32,
        )
    };
    cvt(r as isize).map(drop)
}

fn in_addr(ip: Ipv4Addr) -> libc::in_addr {
    libc::in_addr {
        s_addr: u32::from(ip).to_be(),
    }
}

fn in6_addr(ip: Ipv6Addr) -> libc::in6_addr {
    libc::in6_addr { s6_addr: ip.octets() }
}

/// A socket address of either family, with its length.
fn sockaddr(ip: IpAddr, index: u32) -> (libc::sockaddr_storage, u32) {
    // SAFETY: all-zero is valid for each of these structs, and sockaddr_storage
    // is made to be large and aligned enough for the others.
    unsafe {
        let mut out: libc::sockaddr_storage = zeroed();
        let size = match ip {
            IpAddr::V4(ip) => {
                let sa = &mut *(&raw mut out).cast::<libc::sockaddr_in>();
                sa.sin_family = libc::AF_INET as u16;
                sa.sin_addr = in_addr(ip);
                size_of_val(sa)
            }
            IpAddr::V6(ip) => {
                let sa = &mut *(&raw mut out).cast::<libc::sockaddr_in6>();
                sa.sin6_family = libc::AF_INET6 as u16;
                sa.sin6_addr = in6_addr(ip);
                // Link-local addresses exist on every interface: say which one.
                if ip.is_unicast_link_local() || ip.is_multicast() {
                    sa.sin6_scope_id = index;
                }
                size_of_val(sa)
            }
        };
        (out, size as u32)
    }
}

fn send_to(fd: &OwnedFd, to: IpAddr, index: u32, data: &[u8]) -> io::Result<()> {
    let (sa, len) = sockaddr(to, index);
    // SAFETY: both pointer/length pairs describe live values.
    cvt(unsafe {
        libc::sendto(
            fd.as_raw_fd(),
            data.as_ptr().cast(),
            data.len(),
            0,
            (&raw const sa).cast(),
            len,
        )
    })
    .map(drop)
}

fn to_device(fd: &OwnedFd, interface: &str) -> io::Result<()> {
    let mut name = [0u8; libc::IFNAMSIZ];
    name[..interface.len()].copy_from_slice(interface.as_bytes());
    setopt(fd, libc::SOL_SOCKET, libc::SO_BINDTODEVICE, &name)
}

/// The sockets of one instance, tied to one interface.
pub struct VrrpSocket {
    rx: OwnedFd,
    tx: OwnedFd,
    index: u32,
    ipv6: bool,
}

impl VrrpSocket {
    pub fn open(interface: &str, index: u32, source: IpAddr, multicast: bool) -> io::Result<VrrpSocket> {
        let family = if source.is_ipv4() {
            libc::AF_INET
        } else {
            libc::AF_INET6
        };
        let open = || -> io::Result<OwnedFd> {
            let fd = socket(family, libc::SOCK_RAW | libc::SOCK_NONBLOCK, PROTOCOL.into())?;
            to_device(&fd, interface)?;
            Ok(fd)
        };
        let (rx, tx) = (open()?, open()?);
        // This socket only sends; keep its receive queue from filling up.
        setopt(&tx, libc::SOL_SOCKET, libc::SO_RCVBUF, &0i32)?;
        match source {
            IpAddr::V4(source) => {
                let ip = libc::IPPROTO_IP;
                let group = libc::ip_mreqn {
                    imr_multiaddr: in_addr(GROUP),
                    imr_address: in_addr(source),
                    imr_ifindex: index as c_int,
                };
                if multicast {
                    setopt(&rx, ip, libc::IP_ADD_MEMBERSHIP, &group)?;
                }
                setopt(&tx, ip, libc::IP_MULTICAST_IF, &group)?;
                setopt(&tx, ip, libc::IP_MULTICAST_LOOP, &0i32)?;
                setopt(&tx, ip, libc::IP_MULTICAST_TTL, &255i32)?;
                setopt(&tx, ip, libc::IP_TTL, &255i32)?;
                setopt(&tx, ip, libc::IP_TOS, &0xc0i32)?;
            }
            IpAddr::V6(_) => {
                let ip = libc::IPPROTO_IPV6;
                let group = libc::ipv6_mreq {
                    ipv6mr_multiaddr: in6_addr(GROUP6),
                    ipv6mr_interface: index,
                };
                if multicast {
                    setopt(&rx, ip, libc::IPV6_ADD_MEMBERSHIP, &group)?;
                }
                // Raw IPv6 sockets don't deliver the header, so ask for its fields.
                setopt(&rx, ip, libc::IPV6_RECVPKTINFO, &1i32)?;
                setopt(&rx, ip, libc::IPV6_RECVHOPLIMIT, &1i32)?;
                setopt(&tx, ip, libc::IPV6_MULTICAST_IF, &index)?;
                setopt(&tx, ip, libc::IPV6_MULTICAST_LOOP, &0i32)?;
                setopt(&tx, ip, libc::IPV6_MULTICAST_HOPS, &255i32)?;
                setopt(&tx, ip, libc::IPV6_UNICAST_HOPS, &255i32)?;
                setopt(&tx, ip, libc::IPV6_TCLASS, &0xc0i32)?;
            }
        }
        let (sa, len) = sockaddr(source, index);
        // SAFETY: `sa` outlives the call and the length matches it.
        cvt(unsafe { libc::bind(tx.as_raw_fd(), (&raw const sa).cast(), len) } as isize)?;
        Ok(VrrpSocket {
            rx,
            tx,
            index,
            ipv6: source.is_ipv6(),
        })
    }

    pub fn fd(&self) -> RawFd {
        self.rx.as_raw_fd()
    }

    /// Returns `None` when nothing is waiting, and `Some(None)` for something
    /// that is not a VRRP packet.
    pub fn recv<'a>(&self, buf: &'a mut [u8]) -> io::Result<Option<Option<IpPacket<'a>>>> {
        // Aligned for the control messages, and larger than the two we ask for.
        let mut control = [0u64; 32];
        // SAFETY: all-zero is valid for these structs. The pointers in `msg`
        // describe `from`, `buf` and `control`, which outlive the call; the
        // CMSG macros stay within what the kernel says it has written.
        unsafe {
            let mut from: libc::sockaddr_in6 = zeroed();
            let mut iov = libc::iovec {
                iov_base: buf.as_mut_ptr().cast(),
                iov_len: buf.len(),
            };
            let mut msg: libc::msghdr = zeroed();
            msg.msg_name = (&raw mut from).cast();
            msg.msg_namelen = size_of_val(&from) as u32;
            msg.msg_iov = &raw mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.as_mut_ptr().cast();
            msg.msg_controllen = size_of_val(&control) as _;
            let n = match cvt(libc::recvmsg(self.rx.as_raw_fd(), &raw mut msg, 0)) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(e) => return Err(e),
            };
            if !self.ipv6 {
                return Ok(Some(packet::parse_ip(&buf[..n]).ok()));
            }
            let (mut dst, mut ttl) = (None, 0);
            let mut c = libc::CMSG_FIRSTHDR(&raw const msg);
            while let Some(head) = c.as_ref() {
                let data = libc::CMSG_DATA(c);
                match (head.cmsg_level, head.cmsg_type) {
                    (libc::IPPROTO_IPV6, libc::IPV6_PKTINFO) => {
                        let info = data.cast::<libc::in6_pktinfo>().read_unaligned();
                        dst = Some(Ipv6Addr::from(info.ipi6_addr.s6_addr));
                    }
                    (libc::IPPROTO_IPV6, libc::IPV6_HOPLIMIT) => {
                        ttl = data.cast::<c_int>().read_unaligned() as u8;
                    }
                    _ => {}
                }
                c = libc::CMSG_NXTHDR(&raw const msg, c);
            }
            Ok(Some(dst.map(|dst| IpPacket {
                src: Ipv6Addr::from(from.sin6_addr.s6_addr).into(),
                dst: dst.into(),
                ttl,
                payload: &buf[..n],
            })))
        }
    }

    pub fn send(&self, to: IpAddr, data: &[u8]) -> io::Result<()> {
        send_to(&self.tx, to, self.index, data)
    }
}

/// Tells the network that `ip` now lives at `mac` on this interface.
pub fn announce(interface: &str, index: u32, mac: [u8; 6], ip: IpAddr) -> io::Result<()> {
    match ip {
        IpAddr::V4(ip) => gratuitous_arp(index, mac, ip),
        IpAddr::V6(ip) => neighbor_advertisement(interface, index, mac, ip),
    }
}

/// The IPv6 counterpart of a gratuitous ARP, RFC 4861 section 7.2.6.
fn neighbor_advertisement(interface: &str, index: u32, mac: [u8; 6], ip: Ipv6Addr) -> io::Result<()> {
    static NDP: OnceLock<OwnedFd> = OnceLock::new();
    let fd = match NDP.get() {
        Some(fd) => fd,
        None => {
            let new = socket(
                libc::AF_INET6,
                libc::SOCK_RAW | libc::SOCK_NONBLOCK,
                libc::IPPROTO_ICMPV6,
            )?;
            setopt(&new, libc::SOL_SOCKET, libc::SO_RCVBUF, &0i32)?;
            // Neighbors ignore it if it could have come through a router.
            setopt(&new, libc::IPPROTO_IPV6, libc::IPV6_MULTICAST_HOPS, &255i32)?;
            NDP.get_or_init(|| new)
        }
    };
    // A router must say that it is one, or the neighbors drop it as a gateway.
    let forwarding = std::fs::read(format!("/proc/sys/net/ipv6/conf/{interface}/forwarding"));
    let router = forwarding.is_ok_and(|f| f.first().is_some_and(|b| *b != b'0'));
    const OVERRIDE: u8 = 0x20;
    // The kernel fills in the checksum of ICMPv6.
    let mut msg = vec![136, 0, 0, 0, OVERRIDE | if router { 0x80 } else { 0 }, 0, 0, 0];
    msg.extend(ip.octets());
    msg.extend([2, 1]); // option: the link-layer address of the target
    msg.extend(mac);
    let everyone = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1);
    send_to(fd, everyone.into(), index, &msg)
}

fn gratuitous_arp(index: u32, mac: [u8; 6], ip: Ipv4Addr) -> io::Result<()> {
    // Opened once and never closed: closing a packet socket makes the kernel
    // wait for all CPUs, on a busy machine for hundreds of milliseconds.
    static ARP: OnceLock<OwnedFd> = OnceLock::new();
    let fd = match ARP.get() {
        Some(fd) => fd,
        None => {
            let new = socket(libc::AF_PACKET, libc::SOCK_DGRAM, 0)?;
            ARP.get_or_init(|| new)
        }
    };
    // SAFETY: all-zero is a valid sockaddr_ll.
    let mut sa: libc::sockaddr_ll = unsafe { zeroed() };
    sa.sll_family = libc::AF_PACKET as u16;
    sa.sll_protocol = (libc::ETH_P_ARP as u16).to_be();
    sa.sll_ifindex = index as c_int;
    sa.sll_halen = 6;
    sa.sll_addr[..6].fill(0xff);
    let mut arp = vec![0, 1, 8, 0, 6, 4, 0, 1];
    arp.extend(mac);
    arp.extend(ip.octets());
    arp.extend([0xff; 6]);
    arp.extend(ip.octets());
    // SAFETY: both pointer/length pairs describe live values.
    cvt(unsafe {
        libc::sendto(
            fd.as_raw_fd(),
            arp.as_ptr().cast(),
            arp.len(),
            0,
            (&raw const sa).cast(),
            size_of_val(&sa) as u32,
        )
    })
    .map(drop)
}

#[derive(Debug, Clone, Default)]
pub struct Interface {
    pub index: u32,
    pub running: bool,
    pub mac: [u8; 6],
    pub addresses: Vec<Cidr>,
}

/// The current state of an interface, or `None` if there is no such one.
pub fn interface(name: &str) -> io::Result<Option<Interface>> {
    let cname = CString::new(name)?;
    // SAFETY: `cname` is a valid C string.
    let index = unsafe { libc::if_nametoindex(cname.as_ptr()) };
    if index == 0 {
        return Ok(None);
    }
    let mut out = Interface {
        index,
        ..Default::default()
    };
    let mut list = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `list` with a linked list that stays valid until
    // freeifaddrs; address pointers are checked for null, and are cast by family.
    unsafe {
        cvt(libc::getifaddrs(&raw mut list) as isize)?;
        let mut p = list;
        while let Some(i) = p.as_ref() {
            p = i.ifa_next;
            // An address with a label is listed as "eth0:label".
            let label = CStr::from_ptr(i.ifa_name).to_bytes();
            if label.split(|b| *b == b':').next() != Some(name.as_bytes()) {
                continue;
            }
            let up = (libc::IFF_UP | libc::IFF_RUNNING) as u32;
            out.running |= i.ifa_flags & up == up;
            let Some(sa) = i.ifa_addr.as_ref() else { continue };
            match c_int::from(sa.sa_family) {
                libc::AF_INET => {
                    let ip = (*i.ifa_addr.cast::<libc::sockaddr_in>()).sin_addr.s_addr;
                    let mask = i
                        .ifa_netmask
                        .cast::<libc::sockaddr_in>()
                        .as_ref()
                        .map_or(u32::MAX, |m| m.sin_addr.s_addr);
                    out.addresses.push(Cidr {
                        ip: Ipv4Addr::from(u32::from_be(ip)).into(),
                        prefix: mask.count_ones() as u8,
                    });
                }
                libc::AF_INET6 => {
                    let ip = (*i.ifa_addr.cast::<libc::sockaddr_in6>()).sin6_addr.s6_addr;
                    let mask = i.ifa_netmask.cast::<libc::sockaddr_in6>().as_ref();
                    let mask = mask.map_or([0xff; 16], |m| m.sin6_addr.s6_addr);
                    out.addresses.push(Cidr {
                        ip: Ipv6Addr::from(ip).into(),
                        prefix: u128::from_be_bytes(mask).count_ones() as u8,
                    });
                }
                libc::AF_PACKET => {
                    let ll = &*i.ifa_addr.cast::<libc::sockaddr_ll>();
                    out.mac.copy_from_slice(&ll.sll_addr[..6]);
                }
                _ => {}
            }
        }
        libc::freeifaddrs(list);
    }
    Ok(Some(out))
}

/// Adds or removes an address through netlink. Adding one that is already
/// there and removing one that is not both succeed.
pub fn set_address(index: u32, addr: Cidr, present: bool) -> io::Result<()> {
    let (kind, flags) = if present {
        (libc::RTM_NEWADDR, libc::NLM_F_CREATE | libc::NLM_F_EXCL)
    } else {
        (libc::RTM_DELADDR, 0)
    };
    let flags = (flags | libc::NLM_F_REQUEST | libc::NLM_F_ACK) as u16;
    let (family, ip) = match addr.ip {
        IpAddr::V4(ip) => (libc::AF_INET, ip.octets().to_vec()),
        IpAddr::V6(ip) => (libc::AF_INET6, ip.octets().to_vec()),
    };
    let v6 = addr.ip.is_ipv6();
    // Skip the search for duplicates, which would hold up the address for a second.
    let address_flags = if v6 { libc::IFA_F_NODAD as u8 } else { 0 };
    let mut body = vec![family as u8, addr.prefix, address_flags, 0]; // global scope
    body.extend(index.to_ne_bytes());
    let mut attribute = |kind: u16, data: &[u8]| {
        body.extend((data.len() as u16 + 4).to_ne_bytes());
        body.extend(kind.to_ne_bytes());
        body.extend(data);
    };
    attribute(libc::IFA_LOCAL, &ip);
    attribute(libc::IFA_ADDRESS, &ip);
    if v6 && present {
        // Valid forever but not preferred: the node must not open connections
        // of its own from an address that may move away.
        let (preferred, valid, created, updated) = (0u32, u32::MAX, 0u32, 0u32);
        let info = [preferred, valid, created, updated].map(u32::to_ne_bytes).concat();
        attribute(libc::IFA_CACHEINFO, &info);
    }
    let mut msg = Vec::with_capacity(16 + body.len());
    msg.extend((16 + body.len() as u32).to_ne_bytes());
    msg.extend(kind.to_ne_bytes());
    msg.extend(flags.to_ne_bytes());
    msg.extend(1u32.to_ne_bytes()); // sequence
    msg.extend(0u32.to_ne_bytes()); // port
    msg.extend(body);
    let fd = socket(libc::AF_NETLINK, libc::SOCK_RAW, libc::NETLINK_ROUTE)?;
    // Never let a silent kernel stop the advertisements.
    let wait = libc::timeval {
        tv_sec: 0,
        tv_usec: 500_000,
    };
    setopt(&fd, libc::SOL_SOCKET, libc::SO_RCVTIMEO, &wait)?;
    let mut reply = [0u8; 1024];
    // SAFETY: both pointer/length pairs describe live buffers.
    let n = unsafe {
        retry(|| libc::send(fd.as_raw_fd(), msg.as_ptr().cast(), msg.len(), 0))?;
        retry(|| libc::recv(fd.as_raw_fd(), reply.as_mut_ptr().cast(), reply.len(), 0))?
    };
    let kind = u16::from_ne_bytes([reply[4], reply[5]]);
    if n < 20 || c_int::from(kind) != libc::NLMSG_ERROR {
        return Err(Error::other("unexpected netlink reply"));
    }
    match -i32::from_ne_bytes([reply[16], reply[17], reply[18], reply[19]]) {
        0 => Ok(()),
        libc::EEXIST if present => Ok(()),
        libc::EADDRNOTAVAIL | libc::ENODEV if !present => Ok(()),
        e => Err(Error::from_raw_os_error(e)),
    }
}

/// Waits until one of the descriptors is readable or the time is up.
pub fn wait(fds: &[RawFd], timeout_ms: u64) -> io::Result<Vec<bool>> {
    let mut polls: Vec<libc::pollfd> = fds
        .iter()
        .map(|fd| libc::pollfd {
            fd: *fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    // SAFETY: the pointer and length describe `polls`.
    let r = unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as u64, timeout_ms.min(60_000) as c_int) };
    match cvt(r as isize) {
        Err(e) if e.kind() != io::ErrorKind::Interrupted => Err(e),
        Err(_) => Ok(vec![false; fds.len()]),
        Ok(_) => Ok(polls.iter().map(|p| p.revents != 0).collect()),
    }
}

pub fn kill_group(pid: u32) {
    // SAFETY: no pointers; the child was started as the leader of its own group.
    unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
}

static STOP: AtomicBool = AtomicBool::new(false);
static RELOAD: AtomicBool = AtomicBool::new(false);
static WAKE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(signal: c_int) {
    let flag = if signal == libc::SIGHUP { &RELOAD } else { &STOP };
    flag.store(true, Ordering::Relaxed);
    // SAFETY: write is async-signal-safe and the byte is a constant.
    unsafe { libc::write(WAKE.load(Ordering::Relaxed), b"!".as_ptr().cast(), 1) };
}

/// Makes SIGTERM, SIGINT and SIGHUP set their flag and write to `wake`.
pub fn catch_signals(wake: RawFd) {
    WAKE.store(wake, Ordering::Relaxed);
    let handler = on_signal as extern "C" fn(c_int);
    // SAFETY: the handler only uses an atomic and write().
    unsafe {
        libc::signal(libc::SIGTERM, handler as libc::sighandler_t);
        libc::signal(libc::SIGINT, handler as libc::sighandler_t);
        libc::signal(libc::SIGHUP, handler as libc::sighandler_t);
    }
}

pub fn stop_requested() -> bool {
    STOP.load(Ordering::Relaxed)
}

/// True once after each SIGHUP.
pub fn reload_requested() -> bool {
    RELOAD.swap(false, Ordering::Relaxed)
}
