//! What the daemon tells the outside: JSON on the control socket, text for
//! people and Prometheus metrics.

use crate::machine::State;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::Write;
use std::net::Ipv4Addr;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    pub version: String,
    pub now: u64,
    pub started: u64,
    pub instances: Vec<Instance>,
    pub checks: Vec<Check>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Instance {
    pub name: String,
    pub interface: String,
    pub vrid: u8,
    pub state: State,
    /// Unix time of the last state change.
    pub since: u64,
    pub reason: String,
    pub priority: u8,
    pub configured_priority: u8,
    pub addresses: Vec<String>,
    pub last_heard: Option<Heard>,
    pub adverts_sent: u64,
    pub send_errors: u64,
    pub adverts_received: u64,
    pub conflicts: u64,
    pub repairs: u64,
    pub rejected: BTreeMap<String, u64>,
    pub transitions: BTreeMap<String, u64>,
    pub events: Vec<Event>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Heard {
    pub peer: Ipv4Addr,
    pub priority: u8,
    pub age_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    /// Unix time; of the latest one if it repeated.
    pub at: u64,
    pub text: String,
    pub count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Check {
    pub name: String,
    pub up: Option<bool>,
    pub detail: String,
    pub penalty: Option<u8>,
    pub instances: Vec<String>,
}

pub fn ago(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m {}s", secs / 60, secs % 60),
        3600..86400 => format!("{}h {}m", secs / 3600, secs % 3600 / 60),
        _ => format!("{}d {}h", secs / 86400, secs % 86400 / 3600),
    }
}

/// Unix time as "2026-12-28 14:02:11" in UTC.
pub fn utc(t: u64) -> String {
    // Days to a civil date, after Howard Hinnant's algorithm.
    let z = t / 86400 + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (day, month) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let year = yoe + era * 400 + u64::from(month <= 2);
    let s = t % 86400;
    format!(
        "{year}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        s / 3600,
        s % 3600 / 60,
        s % 60
    )
}

fn check_word(c: &Check) -> &'static str {
    match c.up {
        None => "waiting",
        Some(true) => "ok",
        Some(false) => "FAILED",
    }
}

impl Report {
    pub fn status(&self) -> String {
        let mut o = String::new();
        for i in &self.instances {
            let _ = writeln!(
                o,
                "{}  {}  for {}  priority {}  {}  {}\n    {}",
                i.name,
                i.state.as_str().to_uppercase(),
                ago(self.now.saturating_sub(i.since)),
                i.priority,
                i.interface,
                i.addresses.join(", "),
                i.reason
            );
        }
        for c in &self.checks {
            let _ = write!(o, "check {}  {}", c.name, check_word(c));
            let _ = if c.up == Some(true) && c.detail == "ok" {
                writeln!(o)
            } else {
                writeln!(o, "  ({})", c.detail)
            };
        }
        o
    }

    pub fn explain(&self, only: Option<&str>) -> Option<String> {
        let mut o = String::new();
        for i in self.instances.iter().filter(|i| only.is_none_or(|n| n == i.name)) {
            if !o.is_empty() {
                o.push('\n');
            }
            let holds = if i.state == State::Master {
                "holds"
            } else {
                "does not hold"
            };
            let _ = writeln!(
                o,
                "{} is {} since {} UTC: {}.\nThis node {holds} {} on {}.",
                i.name,
                i.state.as_str().to_uppercase(),
                utc(i.since),
                i.reason,
                i.addresses.join(", "),
                i.interface
            );
            if i.priority != i.configured_priority {
                let _ = writeln!(
                    o,
                    "Priority is {} instead of {}, because of failed checks.",
                    i.priority, i.configured_priority
                );
            }
            match &i.last_heard {
                Some(h) => {
                    let _ = writeln!(
                        o,
                        "Last heard: {} with priority {}, {}.{:03} s ago.",
                        h.peer,
                        h.priority,
                        h.age_ms / 1000,
                        h.age_ms % 1000
                    );
                }
                None if i.state != State::Fault => o.push_str("No other node has been heard.\n"),
                None => {}
            }
            for c in self.checks.iter().filter(|c| c.instances.contains(&i.name)) {
                let _ = writeln!(o, "Check {}: {} ({}).", c.name, check_word(c), c.detail);
            }
            for (reason, n) in &i.rejected {
                let _ = writeln!(o, "Ignored {n} packets for this vrid: {reason}.");
            }
            if i.conflicts > 0 {
                let _ = writeln!(o, "Two masters were seen at once: {} packets.", i.conflicts);
            }
            o.push_str("History (UTC):\n");
            for e in &i.events {
                let times = if e.count > 1 {
                    format!(" (x{})", e.count)
                } else {
                    String::new()
                };
                let _ = writeln!(o, "  {}  {}{times}", utc(e.at), e.text);
            }
        }
        (!o.is_empty()).then_some(o)
    }

    pub fn metrics(&self) -> String {
        let mut o = String::new();
        let mut family = |name: &str, kind: &str, help: &str, rows: Vec<(String, u64)>| {
            let _ = writeln!(o, "# HELP heir_{name} {help}\n# TYPE heir_{name} {kind}");
            for (labels, value) in rows {
                let _ = writeln!(o, "heir_{name}{{{labels}}} {value}");
            }
        };
        let each = |f: fn(&Instance) -> u64| -> Vec<(String, u64)> {
            self.instances
                .iter()
                .map(|i| (format!("instance=\"{}\"", i.name), f(i)))
                .collect()
        };
        let maps = |label: &str, f: fn(&Instance) -> &BTreeMap<String, u64>| -> Vec<(String, u64)> {
            self.instances
                .iter()
                .flat_map(|i| {
                    f(i).iter()
                        .map(move |(k, v)| (format!("instance=\"{}\",{label}=\"{k}\"", i.name), *v))
                })
                .collect()
        };
        let states = self
            .instances
            .iter()
            .flat_map(|i| {
                State::ALL.map(|s| {
                    (
                        format!("instance=\"{}\",state=\"{}\"", i.name, s.as_str()),
                        u64::from(s == i.state),
                    )
                })
            })
            .collect();
        family("instance_state", "gauge", "1 for the current state.", states);
        family(
            "instance_priority",
            "gauge",
            "Current priority.",
            each(|i| i.priority.into()),
        );
        family(
            "last_transition_timestamp_seconds",
            "gauge",
            "Time of the last state change.",
            each(|i| i.since),
        );
        family(
            "transitions_total",
            "counter",
            "State changes.",
            maps("to", |i| &i.transitions),
        );
        family(
            "adverts_sent_total",
            "counter",
            "Advertisements sent.",
            each(|i| i.adverts_sent),
        );
        family(
            "adverts_received_total",
            "counter",
            "Advertisements accepted.",
            each(|i| i.adverts_received),
        );
        family(
            "send_errors_total",
            "counter",
            "Advertisements that could not be sent.",
            each(|i| i.send_errors),
        );
        family(
            "packets_rejected_total",
            "counter",
            "Packets ignored.",
            maps("reason", |i| &i.rejected),
        );
        family(
            "master_conflicts_total",
            "counter",
            "Packets from another master while being master.",
            each(|i| i.conflicts),
        );
        family(
            "address_repairs_total",
            "counter",
            "Addresses put back after something removed them.",
            each(|i| i.repairs),
        );
        let checks = self
            .checks
            .iter()
            .filter_map(|c| Some((format!("check=\"{}\"", c.name), u64::from(c.up?))))
            .collect();
        family("check_up", "gauge", "1 if the check passes.", checks);
        o
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(utc(0), "1970-01-01 00:00:00");
        assert_eq!(utc(951_782_399), "2000-02-28 23:59:59");
        assert_eq!(utc(951_782_400), "2000-02-29 00:00:00");
        assert_eq!(utc(1_798_416_000), "2026-12-28 00:00:00");
    }
}
