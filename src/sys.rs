//! Everything that talks to the kernel directly. All `unsafe` code lives here.

use crate::config::Cidr;
use crate::packet::{GROUP, PROTOCOL};
use libc::{c_int, c_void};
use std::ffi::{CStr, CString};
use std::io::{self, Error};
use std::mem::{size_of, zeroed};
use std::net::Ipv4Addr;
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

fn sockaddr(ip: Ipv4Addr) -> libc::sockaddr_in {
    // SAFETY: all-zero is a valid sockaddr_in.
    let mut sa: libc::sockaddr_in = unsafe { zeroed() };
    sa.sin_family = libc::AF_INET as u16;
    sa.sin_addr = in_addr(ip);
    sa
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
}

impl VrrpSocket {
    pub fn open(interface: &str, index: u32, source: Ipv4Addr, multicast: bool) -> io::Result<VrrpSocket> {
        let proto = c_int::from(PROTOCOL);
        let rx = socket(libc::AF_INET, libc::SOCK_RAW | libc::SOCK_NONBLOCK, proto)?;
        to_device(&rx, interface)?;
        let group = libc::ip_mreqn {
            imr_multiaddr: in_addr(GROUP),
            imr_address: in_addr(source),
            imr_ifindex: index as c_int,
        };
        if multicast {
            setopt(&rx, libc::IPPROTO_IP, libc::IP_ADD_MEMBERSHIP, &group)?;
        }
        let tx = socket(libc::AF_INET, libc::SOCK_RAW | libc::SOCK_NONBLOCK, proto)?;
        to_device(&tx, interface)?;
        // This socket only sends; keep its receive queue from filling up.
        setopt(&tx, libc::SOL_SOCKET, libc::SO_RCVBUF, &0i32)?;
        setopt(&tx, libc::IPPROTO_IP, libc::IP_MULTICAST_IF, &group)?;
        setopt(&tx, libc::IPPROTO_IP, libc::IP_MULTICAST_LOOP, &0i32)?;
        setopt(&tx, libc::IPPROTO_IP, libc::IP_MULTICAST_TTL, &255i32)?;
        setopt(&tx, libc::IPPROTO_IP, libc::IP_TTL, &255i32)?;
        setopt(&tx, libc::IPPROTO_IP, libc::IP_TOS, &0xc0i32)?;
        let sa = sockaddr(source);
        // SAFETY: `sa` outlives the call and the length matches it.
        cvt(unsafe { libc::bind(tx.as_raw_fd(), (&raw const sa).cast(), size_of_val(&sa) as u32) } as isize)?;
        Ok(VrrpSocket { rx, tx })
    }

    pub fn fd(&self) -> RawFd {
        self.rx.as_raw_fd()
    }

    /// Returns `None` when nothing is waiting.
    pub fn recv(&self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        // SAFETY: the pointer and length describe `buf`.
        match cvt(unsafe { libc::recv(self.rx.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) }) {
            Ok(n) => Ok(Some(n)),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn send(&self, to: Ipv4Addr, data: &[u8]) -> io::Result<()> {
        let sa = sockaddr(to);
        // SAFETY: both pointer/length pairs describe live values.
        cvt(unsafe {
            libc::sendto(
                self.tx.as_raw_fd(),
                data.as_ptr().cast(),
                data.len(),
                0,
                (&raw const sa).cast(),
                size_of_val(&sa) as u32,
            )
        })
        .map(drop)
    }
}

/// Tells the network that `ip` now lives at `mac`.
pub fn gratuitous_arp(index: u32, mac: [u8; 6], ip: Ipv4Addr) -> io::Result<()> {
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
                        ip: Ipv4Addr::from(u32::from_be(ip)),
                        prefix: mask.count_ones() as u8,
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
    let mut msg = Vec::with_capacity(40);
    msg.extend(40u32.to_ne_bytes());
    msg.extend(kind.to_ne_bytes());
    msg.extend(flags.to_ne_bytes());
    msg.extend(1u32.to_ne_bytes()); // sequence
    msg.extend(0u32.to_ne_bytes()); // port
    msg.extend([libc::AF_INET as u8, addr.prefix, 0, 0]); // flags, global scope
    msg.extend(index.to_ne_bytes());
    for attribute in [libc::IFA_LOCAL, libc::IFA_ADDRESS] {
        msg.extend(8u16.to_ne_bytes());
        msg.extend(attribute.to_ne_bytes());
        msg.extend(addr.ip.octets());
    }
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
