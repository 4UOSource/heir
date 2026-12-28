use crate::check::{self, Tracker};
use crate::config::{Cidr, Config, Instance};
use crate::machine::{Action, Health, Machine, State};
use crate::packet::{self, Advert, GROUP, Reject};
use crate::report::{self, Report};
use crate::sys::{self, VrrpSocket};
use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Sender, SyncSender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How often to compare the interface with what it should look like.
const LOOK_EVERY_MS: u64 = 500;
/// How long to stay away after the kernel refused to add an address.
const CLAIM_RETRY_MS: u64 = 5000;
const EVENTS_KEPT: usize = 100;

enum Msg {
    Check(usize, Result<(), String>),
    Query(Sender<Report>),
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

    fn query(&self) -> Option<Report> {
        let (tx, rx) = mpsc::channel();
        self.send(Msg::Query(tx));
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

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

struct Net {
    socket: VrrpSocket,
    index: u32,
    source: Ipv4Addr,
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
    marker: PathBuf,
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
    fn new(cfg: Instance, runtime_dir: &Path, log: Log) -> Runner {
        Runner {
            machine: Machine::new(cfg.version, cfg.advert_ms, cfg.preempt, cfg.priority),
            marker: runtime_dir.join(format!("{}.addresses", cfg.name)),
            cfg,
            net: None,
            link_fault: None,
            owned: false,
            hold: None,
            arp_at: vec![],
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

    fn is_vip(&self, ip: Ipv4Addr) -> bool {
        self.cfg.addresses.iter().any(|a| a.ip == ip)
    }

    /// Looks at the interface: picks the source address, reopens sockets after
    /// a change and notices faults and missing addresses.
    fn look(&mut self, now: u64) {
        let name = &self.cfg.interface;
        let found = match sys::interface(name) {
            Ok(Some(i)) => i,
            Ok(None) => {
                self.net = None;
                self.link_fault = Some(format!("there is no interface {name}"));
                return;
            }
            Err(e) => {
                self.link_fault = Some(format!("cannot read interface {name}: {e}"));
                return;
            }
        };
        let mut sources = found.addresses.iter().map(|a| a.ip).filter(|ip| !self.is_vip(*ip));
        let first = sources.next();
        let source = match &self.net {
            Some(n) if first.is_some_and(|f| f == n.source) || sources.any(|s| s == n.source) => Some(n.source),
            _ => first,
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
            Some(format!("interface {name} has no address of its own"))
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
                        self.link_fault = Some(format!("cannot open a VRRP socket on {name}: {e}"));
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
        if let Err(e) = std::fs::write(&self.marker, lines) {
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

    fn release(&mut self) {
        self.arp_at.clear();
        if !self.owned {
            return;
        }
        let index = match sys::interface(&self.cfg.interface) {
            Ok(Some(i)) => i.index,
            Ok(None) => 0,
            Err(_) => self.net.as_ref().map_or(0, |n| n.index),
        };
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
            let _ = std::fs::remove_file(&self.marker);
        }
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
        let group = [GROUP];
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
            .find_map(|a| sys::gratuitous_arp(net.index, net.mac, a.ip).err());
        if let Some(e) = failed {
            self.event(format!("cannot announce the address: {e}"));
        }
    }

    fn receive(&mut self, now: u64) {
        let mut buf = [0u8; 2048];
        // Bounded, so that a flood cannot keep us from sending.
        for _ in 0..64 {
            let Some(net) = &self.net else { return };
            let n = match net.socket.recv(&mut buf) {
                Ok(Some(n)) => n,
                Ok(None) => return,
                Err(_) => {
                    self.net = None; // look() opens a new one
                    return;
                }
            };
            let me = net.source;
            match self.accept(me, &buf[..n]) {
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
                        self.event(format!("ignoring packets from {peer}: {}", why.as_str()));
                    }
                }
            }
        }
    }

    /// `Ok(None)` is a packet that is none of our business.
    fn accept(&self, me: Ipv4Addr, buf: &[u8]) -> Result<Option<(Ipv4Addr, Advert)>, (Ipv4Addr, Reject)> {
        let Ok(ip) = packet::parse_ip(buf) else { return Ok(None) };
        let multicast = self.cfg.peers.is_empty();
        let expected = if multicast { GROUP } else { me };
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
            Ok(ad)
        };
        check().map(|ad| Some((ip.src, ad))).map_err(|why| (ip.src, why))
    }

    fn compare(&mut self, peer: Ipv4Addr, ad: &Advert) {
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

fn serve_control(listener: UnixListener, mail: Mailbox) {
    for stream in listener.incoming() {
        let Ok(mut s) = stream else {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
        if let Some(r) = mail.query() {
            let _ = s.write_all(&serde_json::to_vec(&r).unwrap_or_default());
        }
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
            match mail.query() {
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

pub fn run(config: Config) -> Result<(), String> {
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
    sys::catch_stop_signals(bell.as_raw_fd());
    let (tx, rx) = mpsc::channel();
    let mail = Mailbox { tx, bell };

    let mut trackers: Vec<Tracker> = config.checks.iter().map(Tracker::new).collect();
    for (n, c) in config.checks.iter().cloned().enumerate() {
        let mail = mail.clone();
        std::thread::spawn(move || {
            loop {
                let start = Instant::now();
                if !mail.send(Msg::Check(n, check::run(&c))) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(c.interval_ms.into()).saturating_sub(start.elapsed()));
            }
        });
    }
    let m = mail.clone();
    std::thread::spawn(move || serve_control(control, m));
    if let Some(l) = metrics {
        std::thread::spawn(move || serve_metrics(l, mail));
    }

    let started = unix_now();
    let epoch = Instant::now();
    let clock = || epoch.elapsed().as_millis() as u64;
    let mut runners: Vec<Runner> = config
        .instances
        .iter()
        .map(|i| Runner::new(i.clone(), &dir, log.clone()))
        .collect();
    let mut next_look = 0;
    log.say(format!("heir {} started", env!("CARGO_PKG_VERSION")));

    while !sys::stop_requested() {
        let now = clock();
        let next = runners
            .iter()
            .flat_map(|r| r.machine.deadline.into_iter().chain(r.arp_at.first().copied()))
            .fold(next_look, u64::min);
        let mut fds = vec![ear.as_raw_fd()];
        fds.extend(runners.iter().filter_map(|r| r.net.as_ref()).map(|n| n.socket.fd()));
        if let Err(e) = sys::wait(&fds, next.saturating_sub(now)) {
            log.say(format!("poll: {e}"));
            std::thread::sleep(Duration::from_millis(10));
        }

        // Packets first: after a pause, a waiting advert must beat the timer.
        let now = clock();
        for r in &mut runners {
            r.receive(now);
        }
        while matches!(ear.read(&mut [0; 256]), Ok(1..)) {}
        for m in rx.try_iter() {
            match m {
                Msg::Check(n, result) => {
                    if trackers[n].record(result) {
                        let c = &config.checks[n];
                        let word = if trackers[n].up == Some(true) {
                            "passes"
                        } else {
                            "failed"
                        };
                        let text = format!("check {} {word}: {}", c.name, trackers[n].detail);
                        for r in runners.iter_mut().filter(|r| r.cfg.checks.contains(&c.name)) {
                            r.event(text.clone());
                        }
                    }
                }
                Msg::Query(reply) => {
                    let checks = config.checks.iter().zip(&trackers).map(|(c, t)| report::Check {
                        name: c.name.clone(),
                        up: t.up,
                        detail: t.detail.clone(),
                        penalty: c.penalty,
                        instances: config
                            .instances
                            .iter()
                            .filter(|i| i.checks.contains(&c.name))
                            .map(|i| i.name.clone())
                            .collect(),
                    });
                    let _ = reply.send(Report {
                        version: env!("CARGO_PKG_VERSION").into(),
                        now: unix_now(),
                        started,
                        checks: checks.collect(),
                        instances: runners.iter().map(|r| r.report(now)).collect(),
                    });
                }
            }
        }
        let looking = now >= next_look;
        if looking {
            next_look = now + LOOK_EVERY_MS;
        }
        let verdicts = config
            .checks
            .iter()
            .zip(&trackers)
            .map(|(c, t)| (c.name.clone(), (t.up, c.penalty)))
            .collect();
        for r in &mut runners {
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
    for r in &mut runners {
        let actions = r.machine.set_health(now, Health::Fault("heir is stopping".into()));
        r.apply(now, actions);
        r.release();
    }
    let _ = std::fs::remove_file(&socket_path);
    log.say("heir stopped".into());
    drop((runners, log));
    let _ = logger.join();
    Ok(())
}
