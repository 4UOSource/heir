use serde::Deserialize;
use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_runtime_dir")]
    pub runtime_dir: PathBuf,
    /// Where to serve Prometheus metrics; an empty string turns them off.
    #[serde(default = "default_metrics")]
    pub metrics: String,
    #[serde(default, rename = "instance")]
    pub instances: Vec<Instance>,
    #[serde(default, rename = "check")]
    pub checks: Vec<Check>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Instance {
    pub name: String,
    pub interface: String,
    pub vrid: u8,
    #[serde(default = "default_priority")]
    pub priority: u8,
    #[serde(default = "default_version")]
    pub version: u8,
    #[serde(default = "default_interval")]
    pub advert_ms: u32,
    #[serde(default = "yes")]
    pub preempt: bool,
    pub addresses: Vec<Cidr>,
    /// Send to these nodes directly instead of using multicast.
    #[serde(default)]
    pub peers: Vec<Ipv4Addr>,
    /// Plain-text password, version 2 only (`auth_type PASS` in keepalived).
    pub password: Option<String>,
    #[serde(default)]
    pub checks: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Check {
    pub name: String,
    pub command: Option<Vec<String>>,
    pub tcp: Option<String>,
    pub http: Option<String>,
    #[serde(default = "default_interval")]
    pub interval_ms: u32,
    #[serde(default = "default_interval")]
    pub timeout_ms: u32,
    /// Failures in a row before the check counts as failed.
    #[serde(default = "default_fall")]
    pub fall: u32,
    /// Successes in a row before it counts as passing again.
    #[serde(default = "default_rise")]
    pub rise: u32,
    /// Lower the priority by this much on failure instead of giving up the address.
    pub penalty: Option<u8>,
}

fn default_runtime_dir() -> PathBuf {
    "/run/heir".into()
}
fn default_metrics() -> String {
    "127.0.0.1:9650".into()
}
fn default_priority() -> u8 {
    100
}
fn default_version() -> u8 {
    3
}
fn default_interval() -> u32 {
    1000
}
fn default_fall() -> u32 {
    3
}
fn default_rise() -> u32 {
    2
}
fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(try_from = "String")]
pub struct Cidr {
    pub ip: Ipv4Addr,
    pub prefix: u8,
}

impl TryFrom<String> for Cidr {
    type Error = String;
    fn try_from(s: String) -> Result<Cidr, String> {
        s.split_once('/')
            .and_then(|(ip, p)| {
                Some(Cidr {
                    ip: ip.parse().ok()?,
                    prefix: p.parse().ok()?,
                })
            })
            .filter(|c| (1..=32).contains(&c.prefix))
            .ok_or_else(|| format!("\"{s}\" is not an IPv4 address with a prefix, such as 10.0.0.100/24"))
    }
}

impl std::fmt::Display for Cidr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.ip, self.prefix)
    }
}

impl Instance {
    pub fn password_bytes(&self) -> Option<[u8; 8]> {
        let p = self.password.as_ref()?.as_bytes();
        let mut out = [0; 8];
        out[..p.len()].copy_from_slice(p);
        Some(out)
    }
}

/// Splits `http://host[:port][/path]` into the address to connect to, the
/// Host header and the path.
pub fn split_url(url: &str) -> Option<(String, &str, &str)> {
    let rest = url.strip_prefix("http://")?;
    let (host, path) = rest.find('/').map_or((rest, "/"), |i| rest.split_at(i));
    if host.is_empty() || url.contains(|c: char| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let addr = if host.contains(':') {
        host.to_string()
    } else {
        format!("{host}:80")
    };
    Some((addr, host, path))
}

pub fn load(path: &Path) -> Result<Config, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    parse(&text).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn parse(text: &str) -> Result<Config, String> {
    let config: Config = toml::from_str(text).map_err(|e| e.to_string())?;
    config.validate()?;
    Ok(config)
}

fn good_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl Config {
    fn validate(&self) -> Result<(), String> {
        if self.instances.is_empty() {
            return Err("no [[instance]] is defined".into());
        }
        let mut checks = HashSet::new();
        for c in &self.checks {
            let fail = |why: &str| Err(format!("check \"{}\": {why}", c.name));
            if !good_name(&c.name) {
                return fail("the name may hold only letters, digits, - and _");
            }
            if !checks.insert(c.name.as_str()) {
                return fail("the name is used twice");
            }
            let kinds = [c.command.is_some(), c.tcp.is_some(), c.http.is_some()];
            if kinds.iter().filter(|k| **k).count() != 1 {
                return fail("set exactly one of command, tcp and http");
            }
            if c.command.as_ref().is_some_and(|c| c.is_empty()) {
                return fail("the command is empty");
            }
            if c.http.as_ref().is_some_and(|u| split_url(u).is_none()) {
                return fail("http must look like http://host:port/path (https is not supported)");
            }
            if c.interval_ms < 10 || c.timeout_ms < 10 || c.fall == 0 || c.rise == 0 {
                return fail("interval_ms and timeout_ms must be at least 10, fall and rise at least 1");
            }
        }
        let (mut names, mut ids, mut addresses) = (HashSet::new(), HashSet::new(), HashSet::new());
        for i in &self.instances {
            let fail = |why: String| Err(format!("instance \"{}\": {why}", i.name));
            if !good_name(&i.name) {
                return fail("the name may hold only letters, digits, - and _".into());
            }
            if !names.insert(&i.name) {
                return fail("the name is used twice".into());
            }
            if i.interface.is_empty() || i.interface.len() > 15 {
                return fail("the interface name must have 1 to 15 characters".into());
            }
            if i.vrid == 0 || !ids.insert((&i.interface, i.vrid)) {
                return fail("vrid must be 1 to 255 and unique on its interface".into());
            }
            if !(1..=254).contains(&i.priority) {
                return fail("priority must be 1 to 254".into());
            }
            match i.version {
                3 if (10..=40_950).contains(&i.advert_ms) && i.advert_ms % 10 == 0 => {}
                2 if (1000..=255_000).contains(&i.advert_ms) && i.advert_ms % 1000 == 0 => {}
                3 => return fail("advert_ms must be 10 to 40950 in steps of 10".into()),
                2 => return fail("version 2 needs advert_ms in whole seconds".into()),
                _ => return fail("version must be 2 or 3".into()),
            }
            if let Some(p) = &i.password {
                if i.version != 2 {
                    return fail("password works only with version 2".into());
                }
                if p.is_empty() || p.len() > 8 {
                    return fail("password must have 1 to 8 characters".into());
                }
            }
            if i.addresses.is_empty() || i.addresses.len() > 255 {
                return fail("addresses must have 1 to 255 entries".into());
            }
            for a in &i.addresses {
                if !addresses.insert(a.ip) {
                    return fail(format!("address {} is used twice", a.ip));
                }
                if i.peers.contains(&a.ip) {
                    return fail(format!("{} is both an address and a peer", a.ip));
                }
            }
            if let Some(c) = i.checks.iter().find(|c| !checks.contains(c.as_str())) {
                return fail(format!("there is no check named \"{c}\""));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "[[instance]]\nname='web'\ninterface='eth0'\nvrid=5\naddresses=['10.0.0.9/24']\n";

    #[test]
    fn defaults_are_filled_in() {
        let c = parse(BASE).unwrap();
        let i = &c.instances[0];
        assert_eq!((i.priority, i.version, i.advert_ms, i.preempt), (100, 3, 1000, true));
    }

    #[test]
    fn the_shipped_example_is_valid() {
        parse(include_str!("../heir.example.toml")).unwrap();
    }

    #[test]
    fn mistakes_are_named() {
        for (extra, expected) in [
            ("prioritty=5", "prioritty"),
            ("priority=255", "priority must be"),
            ("version=2\nadvert_ms=500", "whole seconds"),
            ("password='x'", "only with version 2"),
            ("checks=['nope']", "no check named \"nope\""),
            ("peers=['10.0.0.9']", "both an address and a peer"),
            ("[[check]]\nname='a'", "exactly one of"),
            ("[[check]]\nname='a'\nhttp='https://x/'", "https is not supported"),
        ] {
            let e = parse(&format!("{BASE}{extra}\n")).unwrap_err();
            assert!(e.contains(expected), "{extra}: {e}");
        }
        assert!(parse(&format!("{BASE}{BASE}")).is_err());
        assert!(parse(&BASE.replace("/24", "")).unwrap_err().contains("with a prefix"));
    }

    #[test]
    fn urls() {
        assert_eq!(split_url("http://a/b?c"), Some(("a:80".into(), "a", "/b?c")));
        assert_eq!(split_url("http://a:81"), Some(("a:81".into(), "a:81", "/")));
        assert_eq!(split_url("http://a/\r\nX: y"), None);
    }
}
