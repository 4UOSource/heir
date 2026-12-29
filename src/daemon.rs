use crate::check::{self, Tracker};
use crate::config::{self, Check, Cidr, Config, Instance};
use crate::machine::{Action, Health, Machine, State};
use crate::packet::{self, Advert, IpPacket, Reject};
use crate::report::{self, Report};
use crate::sys::{self, VrrpSocket};
use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::net::{IpAddr, TcpListener};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How often to compare the interface with what it should look like.
const LOOK_EVERY_MS: u64 = 500;
/// How long to stay away after the kernel refused to add an address.
const CLAIM_RETRY_MS: u64 = 5000;
const EVENTS_KEPT: usize = 100;

enum Msg {
    Check(u64, Result<(), String>),
    Query(Sender<Report>),
    Config(Sender<Arc<Config>>),
    Reload(Box<Reload>),
}

/// A configuration that has been read and tried out, ready to be applied.
struct Reload {
    config: Config,
    /// First results of the checks that are new or changed.
    results: BTreeMap<String, Result<(), String>>,
    changes: Vec<String>,
    reply: Sender<Result<(), String>>,
}

/// Sends messages to the main loop and wakes it from poll().
#[derive(Clone)]
struct Mailbox {
    tx: Sender<Msg>,
    bell: Arc<UnixStream>,
}

impl Mailbox {
    fn send(&self, m: Msg) -> bool {
        // A full pipe is fine: the loop is about to wake up anyway.
        self.tx.send(m).is_ok() && matches!((&*self.bell).write(b"!"), Ok(_) | Err(_))
    }

    fn ask<T>(&self, question: impl FnOnce(Sender<T>) -> Msg) -> Option<T> {
        let (tx, rx) = mpsc::channel();
        self.send(question(tx));
        rx.recv_timeout(Duration::from_secs(2)).ok()
    }
}

/// Writes to stderr from its own thread: a stuck log must not stop adverts.
#[derive(Clone)]
struct Log(SyncSender<String>);

impl Log {
    fn say(&self, text: String) {
        let _ = self.0.try_send(text);
    }
}

/// Keeps the notes about addresses that we added. They are written by a thread
/// of their own, because a busy disk can block a write for seconds.
#[derive(Clone)]
struct Notes(Sender<Note>);

struct Note {
    path: PathBuf,
    /// `None` removes the file.
    text: Option<String>,
    done: Sender<std::io::Result<()>>,
}

impl Notes {
    fn start(log: Log) -> Notes {
        let (tx, rx) = mpsc::channel::<Note>();
        std::thread::spawn(move || {
            for n in rx {
                let result = match &n.text {
                    Some(text) => std::fs::write(&n.path, text),
                    None => std::fs::remove_file(&n.path),
                };
                // Nobody waits any more if it took too long.
                if let Err(mpsc::SendError(Err(e))) = n.done.send(result)
                    && n.text.is_some()
                {
                    log.say(format!("cannot write {}: {e}", n.path.display()));
                }
            }
        });
        Notes(tx)
    }

    /// Waits for the result for a moment only. In memory, where the files
    /// belong, that is plenty.
    fn put(&self, path: &Path, text: Option<String>, wait_ms: u64) -> std::io::Result<()> {
        let (done, result) = mpsc::channel();
        let _ = self.0.send(Note {
            path: path.into(),
            text,
            done,
        });
        result.recv_timeout(Duration::from_millis(wait_ms)).unwrap_or(Ok(()))
    }
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

struct Net {
    socket: VrrpSocket,
    index: u32,
    source: IpAddr,
    mac: [u8; 6],
}

struct Runner {
    cfg: Instance,
    machine: Machine,
    net: Option<Net>,
    link_fault: Option<String>,
    /// We put the addresses on the interface and have not taken them off yet.
    owned: bool,
    /// Don't try to become master before this time.
    hold: Option<(u64, String)>,
    arp_at: Vec<u64>,
    reannounced: Option<u64>,
    marker: PathBuf,
    notes: Notes,
    log: Log,
    /// The other node's settings differ from ours; warn once, not every second.
    mismatch: Option<String>,
    since: u64,
    reason: String,
    sent: u64,
    send_errors: u64,
    received: u64,
    conflicts: u64,
    repairs: u64,
    rejected: BTreeMap<Reject, u64>,
    transitions: BTreeMap<String, u64>,
    events: VecDeque<report::Event>,
}

impl Runner {
    fn new(cfg: Instance, runtime_dir: &Path, notes: Notes, log: Log) -> Runner {
        Runner {
            machine: Machine::new(cfg.version, cfg.advert_ms, cfg.preempt, cfg.priority),
            // Not named after the instance, which a reload may rename.
            marker: runtime_dir.join(format!(
                "{}-{}{}.addresses",
                cfg.interface,
                cfg.vrid,
                if cfg.is_ipv6() { "-v6" } else { "" }
            )),
            cfg,
            net: None,
            link_fault: None,
            owned: false,
            hold: None,
            arp_at: vec![],
            reannounced: None,
            notes,
            log,
            mismatch: None,
            since: unix_now(),
            reason: "starting".into(),
            sent: 0,
            send_errors: 0,
            received: 0,
            conflicts: 0,
            repairs: 0,
            rejected: BTreeMap::new(),
            transitions: BTreeMap::new(),
            events: VecDeque::new(),
        }
    }

    fn event(&mut self, text: String) {
        let at = unix_now();
        if let Some(last) = self.events.back_mut().filter(|e| e.text == text) {
            last.at = at;
            last.count += 1;
            return;
        }
        self.log.say(format!("{}: {text}", self.cfg.name));
        self.events.push_back(report::Event { at, text, count: 1 });
        if self.events.len() > EVENTS_KEPT {
            self.events.pop_front();
        }
    }

    fn is_vip(&self, ip: IpAddr) -> bool {
        self.cfg.addresses.iter().any(|a| a.ip == ip)
    }

    fn can_send_from(&self, ip: IpAddr) -> bool {
        let fits = match ip {
            IpAddr::V4(_) => !self.cfg.is_ipv6(),
            // RFC 5798 asks for the link-local address, but peers further away
            // cannot be reached from it.
            IpAddr::V6(ip) => {
                let far = |p: &IpAddr| matches!(p, IpAddr::V6(p) if !p.is_unicast_link_local());
                self.cfg.is_ipv6() && ip.is_unicast_link_local() != self.cfg.peers.iter().any(far)
            }
        };
        fits && !self.is_vip(ip)
    }

    /// An interface often has several IPv6 addresses. The peers expect the one
    /// that is most like their own.
    fn best_source(&self, sources: &[IpAddr]) -> Option<IpAddr> {
        let (true, Some(IpAddr::V6(peer))) = (self.cfg.is_ipv6(), self.cfg.peers.first()) else {
            return sources.first().copied();
        };
        let common = |ip: &IpAddr| match ip {
            IpAddr::V6(ip) => (ip.to_bits() ^ peer.to_bits()).leading_zeros(),
            IpAddr::V4(_) => 0,
        };
        sources.iter().copied().max_by_key(common)
    }

    /// Looks at the interface: picks the source address, reopens sockets after
    /// a change and notices faults and missing addresses.
    fn look(&mut self, now: u64) {
        let name = &self.cfg.interface;
        let found = match sys::interface(name) {
            Ok(Some(i)) => i,
            Ok(None) => {
                self.net = None;
                self.hold = None; // whatever failed, it was on the old interface
                self.link_fault = Some(format!("there is no interface {name}"));
                return;
            }
            Err(e) => {
                self.link_fault = Some(format!("cannot read interface {name}: {e}"));
                return;
            }
        };
        let own = found.addresses.iter().map(|a| a.ip);
        let sources: Vec<IpAddr> = own.filter(|ip| self.can_send_from(*ip)).collect();
        let source = match &self.net {
            Some(n) if sources.contains(&n.source) => Some(n.source),
            _ => self.best_source(&sources),
        };
        let present: Vec<Cidr> = self
            .cfg
            .addresses
            .iter()
            .filter(|a| found.addresses.iter().any(|b| b.ip == a.ip))
            .copied()
            .collect();
        self.link_fault = if !found.running {
            Some(format!("interface {name} is down"))
        } else if source.is_none() {
            let kind = match (self.cfg.is_ipv6(), self.cfg.peers.is_empty()) {
                (true, true) => "link-local IPv6 address",
                (true, false) => "IPv6 address",
                _ => "address",
            };
            Some(format!("interface {name} has no {kind} of its own"))
        } else if let (false, Some(a)) = (self.owned, present.first()) {
            Some(format!("{} is already on {name}, but heir did not put it there", a.ip))
        } else {
            None
        };
        if let Some(source) = source.filter(|_| found.running) {
            let same = self
                .net
                .as_ref()
                .is_some_and(|n| n.index == found.index && n.source == source);
            if !same {
                // A new interface or address: don't wait because of the old one.
                self.hold = None;
                match VrrpSocket::open(name, found.index, source, self.cfg.peers.is_empty()) {
                    Ok(socket) => {
                        self.net = Some(Net {
                            socket,
                            index: found.index,
                            source,
                            mac: found.mac,
                        });
                    }
                    Err(e) => {
                        self.net = None;
                        // A new IPv6 address can be used only after a second or two.
                        let new = source.is_ipv6() && e.kind() == std::io::ErrorKind::AddrNotAvailable;
                        self.link_fault = Some(if new {
                            format!("the kernel still checks whether {source} on {name} is unique")
                        } else {
                            format!("cannot open a VRRP socket on {name}: {e}")
                        });
                    }
                }
            } else if let Some(n) = &mut self.net {
                n.mac = found.mac;
            }
        }
        if self.link_fault.is_some() {
            return;
        }
        if self.machine.state != State::Master {
            if self.owned {
                self.release(); // the last attempt failed
            }
            return;
        }
        let missing: Vec<Cidr> = self
            .cfg
            .addresses
            .iter()
            .filter(|a| !present.contains(a))
            .copied()
            .collect();
        for a in missing {
            match sys::set_address(found.index, a, true) {
                Ok(()) => {
                    self.repairs += 1;
                    self.event(format!(
                        "{} had disappeared from {}, put it back",
                        a.ip, self.cfg.interface
                    ));
                    self.arp_at = vec![now];
                }
                Err(e) => self.hold = Some((now + CLAIM_RETRY_MS, format!("cannot add {a}: {e}"))),
            }
        }
    }

    fn health(&mut self, now: u64, names: &BTreeMap<String, (Option<bool>, Option<u8>)>) -> Health {
        if let Some(f) = &self.link_fault {
            return Health::Fault(f.clone());
        }
        if self.hold.as_ref().is_some_and(|(until, _)| now >= *until) {
            self.hold = None;
        }
        if let Some((_, why)) = &self.hold {
            return Health::Fault(why.clone());
        }
        let mut priority = self.cfg.priority;
        for c in &self.cfg.checks {
            match names.get(c) {
                Some((Some(true), _)) => {}
                Some((Some(false), Some(p))) => priority = priority.saturating_sub(*p).max(1),
                Some((Some(false), None)) => return Health::Fault(format!("check {c} failed")),
                _ => return Health::Fault(format!("check {c} has no result yet")),
            }
        }
        Health::Ok(priority)
    }

    fn apply(&mut self, now: u64, actions: Vec<Action>) {
        for a in actions {
            match a {
                Action::Changed { from, to, reason } => {
                    self.since = unix_now();
                    *self.transitions.entry(to.as_str().into()).or_default() += 1;
                    self.event(format!("{} -> {}: {reason}", from.as_str(), to.as_str()));
                    self.reason = reason;
                }
                Action::Conflict { peer, priority } => {
                    self.conflicts += 1;
                    self.event(format!(
                        "two masters: {peer} with priority {priority} is master as well"
                    ));
                }
                Action::Advertise(priority) => self.advertise(priority),
                Action::Claim => {
                    self.claim(now);
                    if self.hold.is_some() {
                        return; // don't announce an address we could not add
                    }
                }
                Action::Release => self.release(),
                Action::Reannounce => {
                    // The other node may repeat its own announcement until it has
                    // heard us. At most once per second, or a flood of adverts
                    // would become a flood of announcements.
                    if self.reannounced.is_none_or(|t| now >= t + 1000) {
                        self.reannounced = Some(now);
                        self.arp_at = vec![now, now + 100, now + 1000];
                    }
                }
            }
        }
    }

    fn claim(&mut self, now: u64) {
        let Some(net) = &self.net else {
            self.hold = Some((now, "the network is gone".into()));
            return;
        };
        // Written first, so that a crash at any point leaves a trace to clean up.
        let lines: String = self
            .cfg
            .addresses
            .iter()
            .map(|a| format!("{} {a}\n", self.cfg.interface))
            .collect();
        if let Err(e) = self.notes.put(&self.marker, Some(lines), 50) {
            self.hold = Some((
                now + CLAIM_RETRY_MS,
                format!("cannot write {}: {e}", self.marker.display()),
            ));
            return;
        }
        self.owned = true;
        for a in &self.cfg.addresses {
            if let Err(e) = sys::set_address(net.index, *a, true) {
                self.hold = Some((now + CLAIM_RETRY_MS, format!("cannot add {a}: {e}")));
                return;
            }
        }
        // Repeat the announcement: one lost frame must not strand a client.
        self.arp_at = vec![now, now + 100, now + 1000, now + 5000];
    }

    /// Asks the kernel, because the socket may just be closed. 0 if it is gone.
    fn index(&self) -> u32 {
        match sys::interface(&self.cfg.interface) {
            Ok(Some(i)) => i.index,
            Ok(None) => 0,
            Err(_) => self.net.as_ref().map_or(0, |n| n.index),
        }
    }

    fn release(&mut self) {
        self.arp_at.clear();
        if !self.owned {
            return;
        }
        let index = self.index();
        let mut failed = None;
        for a in self.cfg.addresses.iter().filter(|_| index != 0) {
            if let Err(e) = sys::set_address(index, *a, false) {
                failed = Some(format!("cannot remove {a}: {e}"));
            }
        }
        if let Some(f) = failed {
            self.event(f);
        } else {
            self.owned = false;
            let _ = self.notes.put(&self.marker, None, 0);
        }
    }

    /// First half of a reload: lets go of addresses that are no longer ours.
    /// All instances do this before any of them adds one, because an address
    /// may move from one instance to another.
    fn drop_addresses(&mut self, keep: &[Cidr]) {
        if !self.owned {
            return;
        }
        let index = self.index();
        let gone: Vec<Cidr> = self
            .cfg
            .addresses
            .iter()
            .filter(|a| !keep.contains(a))
            .copied()
            .collect();
        for a in gone {
            if let Err(e) = sys::set_address(index, a, false) {
                self.event(format!("cannot remove {a}: {e}"));
            }
        }
    }

    /// Second half of a reload: takes over the new settings in place.
    fn adopt(&mut self, now: u64, new: Instance) {
        let changes = config::changes(&self.cfg, &new);
        if changes.is_empty() {
            return;
        }
        let old = std::mem::replace(&mut self.cfg, new);
        self.event(format!("configuration changed: {}", changes.join(", ")));
        if self.owned && old.addresses != self.cfg.addresses {
            // Adds all of them: the kernel may have removed more than we asked
            // for, since secondary addresses go together with their primary one.
            self.claim(now);
        }
        if old.peers.is_empty() != self.cfg.peers.is_empty() {
            self.net = None; // look() opens a socket with or without multicast
        }
        self.mismatch = None;
        self.machine.reconfigure(now, self.cfg.advert_ms, self.cfg.preempt);
    }

    fn stop(&mut self, now: u64, why: &str) {
        let actions = self.machine.set_health(now, Health::Fault(why.into()));
        self.apply(now, actions);
        self.release();
    }

    fn advertise(&mut self, priority: u8) {
        let Some(net) = &self.net else { return };
        let ad = Advert {
            version: self.cfg.version,
            vrid: self.cfg.vrid,
            priority,
            interval_ms: self.cfg.advert_ms,
            addresses: self.cfg.addresses.iter().map(|a| a.ip).collect(),
            password: self.cfg.password_bytes(),
        };
        let group = [packet::group(net.source)];
        let targets = if self.cfg.peers.is_empty() {
            &group[..]
        } else {
            &self.cfg.peers
        };
        let mut error = None;
        for to in targets.iter().filter(|t| **t != net.source) {
            match net.socket.send(*to, &ad.encode(net.source, *to)) {
                Ok(()) => self.sent += 1,
                Err(e) => {
                    self.send_errors += 1;
                    error = Some(format!("cannot send to {to}: {e}"));
                }
            }
        }
        if let Some(e) = error {
            self.event(e);
        }
    }

    fn announce(&mut self, now: u64) {
        if self.arp_at.first().is_none_or(|t| now < *t) {
            return;
        }
        self.arp_at.retain(|t| now < *t);
        let Some(net) = &self.net else { return };
        let failed = self
            .cfg
            .addresses
            .iter()
            .find_map(|a| sys::announce(&self.cfg.interface, net.index, net.mac, a.ip).err());
        if let Some(e) = failed {
            self.event(format!("cannot announce the address: {e}"));
        }
    }

    fn receive(&mut self, now: u64) {
        let mut buf = [0u8; 2048];
        // Bounded, so that a flood cannot keep us from sending.
        for _ in 0..64 {
            let Some(net) = &self.net else { return };
            let ip = match net.socket.recv(&mut buf) {
                Ok(Some(Some(ip))) => ip,
                Ok(Some(None)) => continue,
                Ok(None) => return,
                Err(_) => {
                    self.net = None; // look() opens a new one
                    return;
                }
            };
            let me = net.source;
            match self.accept(me, &ip) {
                Ok(None) => {}
                Ok(Some((peer, ad))) => {
                    self.received += 1;
                    self.compare(peer, &ad);
                    let actions = self.machine.on_advert(now, me, peer, &ad);
                    self.apply(now, actions);
                }
                Err((peer, why)) => {
                    let n = self.rejected.entry(why).or_default();
                    *n += 1;
                    if *n == 1 {
                        let hint = match why {
                            Reject::OtherAddresses => ", does another group use the same vrid?",
                            _ => "",
                        };
                        self.event(format!("ignoring packets from {peer}: {}{hint}", why.as_str()));
                    }
                }
            }
        }
    }

    /// `Ok(None)` is a packet that is none of our business.
    fn accept(&self, me: IpAddr, ip: &IpPacket) -> Result<Option<(IpAddr, Advert)>, (IpAddr, Reject)> {
        let multicast = self.cfg.peers.is_empty();
        let expected = if multicast { packet::group(me) } else { me };
        if ip.src == me || ip.dst != expected || ip.payload.get(1) != Some(&self.cfg.vrid) {
            return Ok(None);
        }
        let check = || {
            if multicast && ip.ttl != 255 {
                return Err(Reject::Ttl); // came through a router
            }
            if !multicast && !self.cfg.peers.contains(&ip.src) {
                return Err(Reject::UnknownPeer);
            }
            let ad = Advert::decode(ip.payload, ip.src, ip.dst)?;
            if ad.version != self.cfg.version {
                return Err(Reject::Version);
            }
            if ad.password != self.cfg.password_bytes() {
                return Err(Reject::Password);
            }
            // Without this, one stray packet with a high priority and a long
            // interval would keep our addresses away for minutes.
            if !ad.addresses.iter().any(|a| self.is_vip(*a)) {
                return Err(Reject::OtherAddresses);
            }
            Ok(ad)
        };
        check().map(|ad| Some((ip.src, ad))).map_err(|why| (ip.src, why))
    }

    fn compare(&mut self, peer: IpAddr, ad: &Advert) {
        let mut ours: Vec<_> = self.cfg.addresses.iter().map(|a| a.ip).collect();
        let mut theirs = ad.addresses.clone();
        ours.sort();
        theirs.sort();
        let difference = if ours != theirs {
            Some(format!("{peer} is configured with other addresses: {theirs:?}"))
        } else if ad.interval_ms != self.cfg.advert_ms {
            Some(format!(
                "{peer} uses advert_ms = {}, ours is {}",
                ad.interval_ms, self.cfg.advert_ms
            ))
        } else {
            None
        };
        if difference != self.mismatch {
            if let Some(d) = &difference {
                self.event(d.clone());
            }
            self.mismatch = difference;
        }
    }

    fn report(&self, now: u64) -> report::Instance {
        report::Instance {
            name: self.cfg.name.clone(),
            interface: self.cfg.interface.clone(),
            vrid: self.cfg.vrid,
            state: self.machine.state,
            since: self.since,
            reason: self.reason.clone(),
            priority: self.machine.priority,
            configured_priority: self.cfg.priority,
            addresses: self.cfg.addresses.iter().map(|a| a.to_string()).collect(),
            last_heard: self.machine.heard.map(|h| report::Heard {
                peer: h.peer,
                priority: h.priority,
                age_ms: now - h.at,
            }),
            adverts_sent: self.sent,
            send_errors: self.send_errors,
            adverts_received: self.received,
            conflicts: self.conflicts,
            repairs: self.repairs,
            rejected: self.rejected.iter().map(|(k, v)| (k.as_str().into(), *v)).collect(),
            transitions: self.transitions.clone(),
            events: self.events.iter().cloned().collect(),
        }
    }
}

/// Removes addresses that a killed daemon left behind.
fn clean_up(dir: &Path, log: &Log) -> Result<(), String> {
    for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())?.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "addresses") {
            continue;
        }
        for line in std::fs::read_to_string(&path).unwrap_or_default().lines() {
            let Some((name, addr)) = line.split_once(' ') else {
                continue;
            };
            let Ok(addr) = Cidr::try_from(addr.to_string()) else {
                continue;
            };
            if let Ok(Some(i)) = sys::interface(name)
                && i.addresses.contains(&addr)
            {
                sys::set_address(i.index, addr, false).map_err(|e| format!("cannot remove {addr}: {e}"))?;
                log.say(format!("removed {addr} from {name}, left by an earlier run"));
            }
        }
        let _ = std::fs::remove_file(path);
    }
    Ok(())
}

/// One running check. Dropping it ends its thread.
struct Checker {
    id: u64,
    cfg: Check,
    tracker: Tracker,
    stop: Arc<AtomicBool>,
}

impl Checker {
    fn start(id: u64, cfg: Check, mail: Mailbox) -> Checker {
        let stop = Arc::new(AtomicBool::new(false));
        let (c, stopped) = (cfg.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                let start = Instant::now();
                if !mail.send(Msg::Check(id, check::run(&c))) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(c.interval_ms.into()).saturating_sub(start.elapsed()));
            }
        });
        Checker {
            id,
            tracker: Tracker::new(&cfg),
            cfg,
            stop,
        }
    }
}

impl Drop for Checker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The answer to `heir reload`: what changed or would change.
fn reload(path: &Path, mail: &Mailbox, dry_run: bool, force: bool) -> Result<String, String> {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _guard = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let busy = "the daemon does not answer";
    let new = config::load(path)?;
    let old = mail.ask(Msg::Config).ok_or(busy)?;
    if new.runtime_dir != old.runtime_dir || new.metrics != old.metrics {
        return Err("runtime_dir and metrics can only be changed by a restart".into());
    }
    let changes = config::diff(&old, &new);
    if changes.is_empty() {
        return Ok("nothing has changed\n".into());
    }
    // Try every check that is new, changed, or new to a running instance. A
    // mistake in one would otherwise take the address away from all nodes.
    let gained = |name: &String| {
        new.instances.iter().filter(|n| n.checks.contains(name)).any(|n| {
            old.instances
                .iter()
                .any(|o| o.key() == n.key() && !o.checks.contains(name))
        })
    };
    let results: BTreeMap<_, _> = std::thread::scope(|scope| {
        let running: Vec<_> = new
            .checks
            .iter()
            .filter(|c| !old.checks.contains(c) || gained(&c.name))
            .map(|c| (c.name.clone(), scope.spawn(|| check::run(c))))
            .collect();
        running
            .into_iter()
            .map(|(name, t)| (name, t.join().unwrap_or_else(|_| Err("the check crashed".into()))))
            .collect()
    });
    let mut text = changes.join("\n") + "\n";
    let failing: Vec<String> = results
        .iter()
        .filter_map(|(n, r)| Some(format!("check {n} fails right now: {}", r.as_ref().err()?)))
        .collect();
    if dry_run {
        for f in failing {
            text += &format!("warning: {f}\n");
        }
        return Ok(text);
    }
    if !failing.is_empty() && !force {
        return Err(format!(
            "{}\nnothing was changed; use --force to reload anyway",
            failing.join("\n")
        ));
    }
    mail.ask(|reply| {
        Msg::Reload(Box::new(Reload {
            config: new,
            results,
            changes,
            reply,
        }))
    })
    .ok_or(busy)??;
    Ok(text)
}

fn serve_control(listener: UnixListener, mail: Mailbox, path: PathBuf) {
    for stream in listener.incoming() {
        let Ok(mut s) = stream else {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        // A thread each: a reload may wait for slow checks.
        let (mail, path) = (mail.clone(), path.clone());
        std::thread::spawn(move || {
            let _ = s.set_read_timeout(Some(Duration::from_secs(1)));
            let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0; 64];
            let n = s.read(&mut buf).unwrap_or(0);
            let reply = match &buf[..n] {
                b"status\n" => mail.ask(Msg::Query).and_then(|r| serde_json::to_vec(&r).ok()),
                b"reload\n" => serde_json::to_vec(&reload(&path, &mail, false, false)).ok(),
                b"reload force\n" => serde_json::to_vec(&reload(&path, &mail, false, true)).ok(),
                b"reload dry-run\n" => serde_json::to_vec(&reload(&path, &mail, true, false)).ok(),
                _ => None,
            };
            let _ = s.write_all(&reply.unwrap_or_default());
        });
    }
}

fn serve_metrics(listener: TcpListener, mail: Mailbox) {
    for stream in listener.incoming() {
        let Ok(mut s) = stream else {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        let _ = s.set_read_timeout(Some(Duration::from_secs(1)));
        let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
        let mut buf = [0; 4096];
        let n = s.read(&mut buf).unwrap_or(0);
        let (code, body) = if !buf[..n].starts_with(b"GET /metrics") {
            ("404 Not Found", "see /metrics\n".to_string())
        } else {
            match mail.ask(Msg::Query) {
                Some(r) => ("200 OK", r.metrics()),
                None => ("503 Service Unavailable", String::new()),
            }
        };
        let reply = format!(
            "HTTP/1.1 {code}\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = s.write_all(reply.as_bytes());
    }
}

struct Daemon {
    config: Arc<Config>,
    runners: Vec<Runner>,
    checkers: Vec<Checker>,
    next_id: u64,
    mail: Mailbox,
    notes: Notes,
    log: Log,
    started: u64,
}

impl Daemon {
    fn start_check(&mut self, cfg: Check) -> Checker {
        self.next_id += 1;
        Checker::start(self.next_id, cfg, self.mail.clone())
    }

    fn check_result(&mut self, id: u64, result: Result<(), String>) {
        // Results of checks that a reload has ended are ignored.
        let Some(c) = self.checkers.iter_mut().find(|c| c.id == id) else {
            return;
        };
        if c.tracker.record(result) {
            let word = if c.tracker.up == Some(true) { "passes" } else { "failed" };
            let text = format!("check {} {word}: {}", c.cfg.name, c.tracker.detail);
            for r in self.runners.iter_mut().filter(|r| r.cfg.checks.contains(&c.cfg.name)) {
                r.event(text.clone());
            }
        }
    }

    fn report(&self, now: u64) -> Report {
        let checks = self.checkers.iter().map(|c| report::Check {
            name: c.cfg.name.clone(),
            up: c.tracker.up,
            detail: c.tracker.detail.clone(),
            penalty: c.cfg.penalty,
            instances: self
                .runners
                .iter()
                .filter(|r| r.cfg.checks.contains(&c.cfg.name))
                .map(|r| r.cfg.name.clone())
                .collect(),
        });
        Report {
            version: env!("CARGO_PKG_VERSION").into(),
            now: unix_now(),
            started: self.started,
            checks: checks.collect(),
            instances: self.runners.iter().map(|r| r.report(now)).collect(),
        }
    }

    /// Refuses addresses that are on an interface without being ours: we
    /// would remove them later.
    fn check_foreign(&self, new: &Config) -> Result<(), String> {
        for i in &new.instances {
            let Ok(Some(found)) = sys::interface(&i.interface) else {
                continue;
            };
            for a in &i.addresses {
                let ours = self
                    .runners
                    .iter()
                    .any(|r| r.owned && r.cfg.interface == i.interface && r.is_vip(a.ip));
                if !ours && found.addresses.iter().any(|f| f.ip == a.ip) {
                    return Err(format!(
                        "{} is already on {}, but heir did not put it there\nnothing was changed",
                        a.ip, i.interface
                    ));
                }
            }
        }
        Ok(())
    }

    fn reload(&mut self, now: u64, new: Config, results: BTreeMap<String, Result<(), String>>) -> Result<(), String> {
        self.check_foreign(&new)?;

        let mut old = std::mem::take(&mut self.checkers);
        for c in &new.checks {
            let checker = match old.iter().position(|o| o.cfg == *c) {
                Some(at) => old.swap_remove(at),
                None => {
                    let mut checker = self.start_check(c.clone());
                    if let Some(r) = results.get(&c.name) {
                        checker.tracker.record(r.clone());
                    }
                    checker
                }
            };
            self.checkers.push(checker);
        }

        let mut old = std::mem::take(&mut self.runners);
        for r in &mut old {
            match new.instances.iter().find(|n| n.key() == r.cfg.key()) {
                Some(n) => r.drop_addresses(&n.addresses),
                None => r.stop(now, "removed from the configuration"),
            }
        }
        for n in &new.instances {
            let runner = match old.iter().position(|r| r.cfg.key() == n.key()) {
                Some(at) => {
                    let mut r = old.swap_remove(at);
                    r.adopt(now, n.clone());
                    r
                }
                None => Runner::new(n.clone(), &new.runtime_dir, self.notes.clone(), self.log.clone()),
            };
            self.runners.push(runner);
        }
        self.config = Arc::new(new);
        Ok(())
    }
}

pub fn run(path: &Path) -> Result<(), String> {
    let config = config::load(path)?;
    let dir = config.runtime_dir.clone();
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let socket_path = dir.join("heir.sock");
    if UnixStream::connect(&socket_path).is_ok() {
        return Err(format!("heir is already running ({})", socket_path.display()));
    }
    let _ = std::fs::remove_file(&socket_path);
    let control = UnixListener::bind(&socket_path).map_err(|e| format!("{}: {e}", socket_path.display()))?;
    let metrics = match config.metrics.as_str() {
        "" => None,
        a => Some(TcpListener::bind(a).map_err(|e| format!("metrics on {a}: {e}"))?),
    };

    let (log_tx, log_rx) = mpsc::sync_channel::<String>(1000);
    let logger = std::thread::spawn(move || {
        for line in log_rx {
            let _ = writeln!(std::io::stderr(), "{line}");
        }
    });
    let log = Log(log_tx);
    clean_up(&dir, &log)?;

    let (bell, mut ear) = UnixStream::pair().map_err(|e| e.to_string())?;
    bell.set_nonblocking(true)
        .and(ear.set_nonblocking(true))
        .map_err(|e| e.to_string())?;
    let bell = Arc::new(bell);
    sys::catch_signals(bell.as_raw_fd());
    let (tx, rx) = mpsc::channel();
    let mail = Mailbox { tx, bell };

    let (m, p) = (mail.clone(), path.to_path_buf());
    std::thread::spawn(move || serve_control(control, m, p));
    if let Some(l) = metrics {
        let m = mail.clone();
        std::thread::spawn(move || serve_metrics(l, m));
    }

    let epoch = Instant::now();
    let clock = || epoch.elapsed().as_millis() as u64;
    let notes = Notes::start(log.clone());
    let mut d = Daemon {
        runners: config
            .instances
            .iter()
            .map(|i| Runner::new(i.clone(), &dir, notes.clone(), log.clone()))
            .collect(),
        checkers: vec![],
        next_id: 0,
        config: Arc::new(config),
        mail,
        notes,
        log,
        started: unix_now(),
    };
    for c in d.config.clone().checks.iter() {
        let checker = d.start_check(c.clone());
        d.checkers.push(checker);
    }
    let mut next_look = 0;
    d.log.say(format!("heir {} started", env!("CARGO_PKG_VERSION")));

    while !sys::stop_requested() {
        let now = clock();
        let next = d
            .runners
            .iter()
            .flat_map(|r| r.machine.deadline.into_iter().chain(r.arp_at.first().copied()))
            .fold(next_look, u64::min);
        let mut fds = vec![ear.as_raw_fd()];
        fds.extend(d.runners.iter().filter_map(|r| r.net.as_ref()).map(|n| n.socket.fd()));
        if let Err(e) = sys::wait(&fds, next.saturating_sub(now)) {
            d.log.say(format!("poll: {e}"));
            std::thread::sleep(Duration::from_millis(10));
        }

        // Packets first: after a pause, a waiting advert must beat the timer.
        let now = clock();
        for r in &mut d.runners {
            r.receive(now);
        }
        while matches!(ear.read(&mut [0; 256]), Ok(1..)) {}
        if sys::reload_requested() {
            let (mail, log, path) = (d.mail.clone(), d.log.clone(), path.to_path_buf());
            std::thread::spawn(move || {
                if let Err(e) = reload(&path, &mail, false, false) {
                    log.say(format!("reload refused: {e}"));
                }
            });
        }
        for m in rx.try_iter() {
            match m {
                Msg::Check(id, result) => d.check_result(id, result),
                Msg::Query(reply) => drop(reply.send(d.report(now))),
                Msg::Config(reply) => drop(reply.send(d.config.clone())),
                Msg::Reload(r) => {
                    let done = d.reload(now, r.config, r.results);
                    if done.is_ok() {
                        next_look = now;
                        d.log.say(format!("configuration reloaded: {}", r.changes.join("; ")));
                    }
                    let _ = r.reply.send(done);
                }
            }
        }
        let looking = now >= next_look;
        if looking {
            next_look = now + LOOK_EVERY_MS;
        }
        let verdicts = d
            .checkers
            .iter()
            .map(|c| (c.cfg.name.clone(), (c.tracker.up, c.cfg.penalty)))
            .collect();
        for r in &mut d.runners {
            if looking {
                r.look(now);
            }
            let health = r.health(now, &verdicts);
            if let (Health::Fault(why), State::Fault) = (&health, r.machine.state)
                && r.reason != *why
            {
                r.reason = why.clone(); // still in fault, but for another reason
                r.event(format!("fault: {why}"));
            }
            let actions = r.machine.set_health(now, health);
            r.apply(now, actions);
            let actions = r.machine.on_time(now);
            r.apply(now, actions);
            r.announce(now);
        }
    }

    let now = clock();
    for r in &mut d.runners {
        r.stop(now, "heir is stopping");
    }
    // Through the notes thread, so that the removals before it are done too.
    let _ = d.notes.put(&socket_path, None, 1000);
    d.log.say("heir stopped".into());
    // The logger ends when nobody can write to it any more; don't wait for
    // threads that still hold a copy.
    drop(d);
    for _ in 0..50 {
        if logger.is_finished() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}
