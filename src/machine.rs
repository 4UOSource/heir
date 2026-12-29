//! The VRRP state machine. No sockets and no clock: time comes in as
//! milliseconds and work goes out as [`Action`]s, so every rule can be tested.

use crate::packet::Advert;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Fault,
    Backup,
    Master,
}

impl State {
    pub const ALL: [State; 3] = [State::Fault, State::Backup, State::Master];
    pub fn as_str(self) -> &'static str {
        match self {
            State::Fault => "fault",
            State::Backup => "backup",
            State::Master => "master",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Put the addresses on the interface and announce them.
    Claim,
    /// Take the addresses off the interface.
    Release,
    /// Another node had the addresses as well and has told everybody so.
    /// Tell them again that they are here.
    Reannounce,
    Advertise(u8),
    Changed {
        from: State,
        to: State,
        reason: String,
    },
    /// Another node also claims to be master.
    Conflict {
        peer: IpAddr,
        priority: u8,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Health {
    /// Fit to serve, with this priority.
    Ok(u8),
    Fault(String),
}

#[derive(Debug, Clone, Copy)]
pub struct Heard {
    pub peer: IpAddr,
    pub priority: u8,
    pub at: u64,
}

pub struct Machine {
    version: u8,
    interval: u64,
    preempt: bool,
    pub state: State,
    pub priority: u8,
    /// The advertisement interval of the current master.
    master_interval: u64,
    /// When to send the next advertisement (master) or to take over (backup).
    pub deadline: Option<u64>,
    pub heard: Option<Heard>,
}

fn secs(ms: u64) -> String {
    format!("{}.{:02} s", ms / 1000, ms % 1000 / 10)
}

impl Machine {
    pub fn new(version: u8, interval_ms: u32, preempt: bool, priority: u8) -> Machine {
        let interval = u64::from(interval_ms);
        Machine {
            version,
            interval,
            preempt,
            state: State::Fault,
            priority,
            master_interval: interval,
            deadline: None,
            heard: None,
        }
    }

    fn skew(&self) -> u64 {
        let base = if self.version == 3 { self.master_interval } else { 1000 };
        (256 - u64::from(self.priority)) * base / 256
    }

    fn master_down(&self) -> u64 {
        3 * self.master_interval + self.skew()
    }

    fn go(&mut self, to: State, reason: String) -> Action {
        let from = std::mem::replace(&mut self.state, to);
        Action::Changed { from, to, reason }
    }

    /// Takes over new settings. A master announces them at once, so that the
    /// others wait for the new interval and not for the old one.
    pub fn reconfigure(&mut self, now: u64, interval_ms: u32, preempt: bool) {
        self.interval = u64::from(interval_ms);
        self.preempt = preempt;
        if self.state == State::Master {
            self.deadline = Some(now);
        }
    }

    pub fn set_health(&mut self, now: u64, health: Health) -> Vec<Action> {
        match (health, self.state) {
            (Health::Fault(_), State::Fault) => vec![],
            (Health::Fault(reason), old) => {
                self.deadline = None;
                let mut out = vec![self.go(State::Fault, reason)];
                if old == State::Master {
                    // Give the address up first: two owners are worse than none.
                    out.extend([Action::Release, Action::Advertise(0)]);
                }
                out
            }
            (Health::Ok(priority), State::Fault) => {
                self.priority = priority;
                self.master_interval = self.interval;
                self.heard = None;
                self.deadline = Some(now + self.master_down());
                vec![self.go(State::Backup, "healthy, listening for a master".into())]
            }
            (Health::Ok(priority), _) => {
                self.priority = priority;
                vec![]
            }
        }
    }

    pub fn on_advert(&mut self, now: u64, me: IpAddr, peer: IpAddr, ad: &Advert) -> Vec<Action> {
        if self.state == State::Fault {
            return vec![];
        }
        self.heard = Some(Heard {
            peer,
            priority: ad.priority,
            at: now,
        });
        if self.state == State::Backup {
            if ad.priority == 0 {
                self.deadline = Some(now + self.skew());
            } else if !self.preempt || ad.priority >= self.priority {
                self.master_interval = u64::from(ad.interval_ms);
                self.deadline = Some(now + self.master_down());
            }
            return vec![];
        }
        if ad.priority == 0 {
            self.deadline = Some(now + self.interval);
            return vec![Action::Advertise(self.priority), Action::Reannounce];
        }
        let conflict = Action::Conflict {
            peer,
            priority: ad.priority,
        };
        if ad.priority > self.priority || (ad.priority == self.priority && peer > me) {
            let reason = if ad.priority > self.priority {
                format!("{peer} has priority {}, ours is {}", ad.priority, self.priority)
            } else {
                format!("{peer} has the same priority {} and a higher address", ad.priority)
            };
            self.master_interval = u64::from(ad.interval_ms);
            self.deadline = Some(now + self.master_down());
            // The winner may not have heard us yet, and clients still send to us.
            // One last advert makes it announce the addresses again. Unlike a
            // resignation, it cannot wake up a third node.
            let farewell = Action::Advertise(self.priority);
            vec![conflict, self.go(State::Backup, reason), Action::Release, farewell]
        } else {
            // Answer at once, so that the other node steps down without delay.
            self.deadline = Some(now + self.interval);
            vec![conflict, Action::Advertise(self.priority), Action::Reannounce]
        }
    }

    pub fn on_time(&mut self, now: u64) -> Vec<Action> {
        if self.deadline.is_none_or(|d| now < d) {
            return vec![];
        }
        self.deadline = Some(now + self.interval);
        if self.state == State::Master {
            return vec![Action::Advertise(self.priority)];
        }
        let reason = match self.heard {
            None => "no other master was heard".into(),
            Some(h) if h.priority == 0 => format!("{} stepped down", h.peer),
            Some(h) if self.preempt && h.priority < self.priority && now - h.at < 2 * self.master_interval => {
                format!("our priority {} is above {} of {}", self.priority, h.priority, h.peer)
            }
            Some(h) => format!(
                "{} (priority {}) has been silent for {}",
                h.peer,
                h.priority,
                secs(now - h.at)
            ),
        };
        vec![
            self.go(State::Master, reason),
            Action::Claim,
            Action::Advertise(self.priority),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 1));
    const B: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 2));

    fn ad(priority: u8) -> Advert {
        Advert {
            version: 3,
            vrid: 1,
            priority,
            interval_ms: 1000,
            addresses: vec![],
            password: None,
        }
    }

    fn backup(priority: u8, preempt: bool) -> Machine {
        let mut m = Machine::new(3, 1000, preempt, priority);
        m.set_health(0, Health::Ok(priority));
        assert_eq!(m.state, State::Backup);
        m
    }

    fn master(priority: u8) -> Machine {
        let mut m = backup(priority, true);
        let out = m.on_time(m.deadline.unwrap());
        assert_eq!(out[1..], [Action::Claim, Action::Advertise(priority)]);
        m
    }

    #[test]
    fn waits_three_intervals_plus_skew() {
        let mut m = backup(100, true);
        assert_eq!(m.deadline, Some(3000 + 156 * 1000 / 256));
        assert!(m.on_time(3608).is_empty());
        assert!(!m.on_time(3609).is_empty());
    }

    #[test]
    fn a_live_master_keeps_us_in_backup() {
        let mut m = backup(100, true);
        for t in (1000..60_000).step_by(1000) {
            m.on_advert(t, A, B, &ad(150));
            assert!(m.on_time(t).is_empty());
        }
    }

    #[test]
    fn resignation_shortens_the_wait() {
        let mut m = backup(100, true);
        m.on_advert(1000, A, B, &ad(0));
        assert_eq!(m.deadline, Some(1609));
    }

    #[test]
    fn preempts_only_when_allowed() {
        for (preempt, expected) in [(true, State::Master), (false, State::Backup)] {
            let mut m = backup(200, preempt);
            for t in (500..10_000).step_by(500) {
                m.on_advert(t, A, B, &ad(100));
                m.on_time(t);
                if m.state == State::Master {
                    break;
                }
            }
            assert_eq!(m.state, expected);
        }
    }

    #[test]
    fn exactly_one_of_two_masters_yields() {
        for (pa, pb) in [(100, 100), (100, 150), (150, 100)] {
            let (mut a, mut b) = (master(pa), master(pb));
            a.on_advert(5000, A, B, &ad(pb));
            b.on_advert(5000, B, A, &ad(pa));
            assert_ne!(a.state, b.state, "{pa} {pb}");
        }
    }

    #[test]
    fn fault_releases_before_telling_others() {
        let mut m = master(100);
        let out = m.set_health(5000, Health::Fault("nginx".into()));
        assert_eq!(out[1..], [Action::Release, Action::Advertise(0)]);
        assert_eq!(m.deadline, None);
        assert!(m.on_advert(6000, A, B, &ad(1)).is_empty());
    }

    #[test]
    fn a_lower_priority_is_advertised_without_a_gap() {
        let mut m = master(100);
        assert!(m.set_health(5000, Health::Ok(70)).is_empty());
        assert_eq!(m.on_time(9999), [Action::Advertise(70)]);
    }

    #[test]
    fn version_2_skew_does_not_scale_with_the_interval() {
        let mut m = Machine::new(2, 5000, true, 100);
        m.set_health(0, Health::Ok(100));
        assert_eq!(m.deadline, Some(15_609));
    }

    #[test]
    fn a_slower_master_is_announced_before_anyone_gives_up_on_it() {
        let mut m = master(100);
        m.reconfigure(5000, 10_000, true);
        assert_eq!(m.on_time(5000), [Action::Advertise(100)]);
        assert_eq!(m.deadline, Some(15_000));
        assert_eq!(m.state, State::Master);
    }

    #[test]
    fn a_master_that_stays_master_announces_its_addresses_again() {
        for other in [0, 50] {
            let mut m = master(100);
            let out = m.on_advert(5000, A, B, &ad(other));
            assert_eq!(out.last(), Some(&Action::Reannounce));
            assert_eq!(m.state, State::Master);
        }
    }

    #[test]
    fn the_loser_releases_first_and_then_tells_the_winner() {
        let mut m = master(100);
        let out = m.on_advert(5000, A, B, &ad(200));
        assert_eq!(out[2..], [Action::Release, Action::Advertise(100)]);
        // the winner takes it for what it is, and a third node does not care
        let out = master(200).on_advert(5000, B, A, &ad(100));
        assert!(out.contains(&Action::Reannounce));
        let mut third = backup(50, true);
        third.on_advert(5000, A, B, &ad(200));
        assert!(third.on_advert(5000, B, A, &ad(100)).is_empty());
        assert_eq!(third.state, State::Backup);
    }
}
