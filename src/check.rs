use crate::config::{self, Check};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Turns single results into a steady verdict, using `rise` and `fall`.
pub struct Tracker {
    fall: u32,
    rise: u32,
    /// `None` until the first result.
    pub up: Option<bool>,
    streak: u32,
    pub detail: String,
}

impl Tracker {
    pub fn new(c: &Check) -> Tracker {
        Tracker {
            fall: c.fall,
            rise: c.rise,
            up: None,
            streak: 0,
            detail: "no result yet".into(),
        }
    }

    /// Returns true if the verdict changed.
    pub fn record(&mut self, result: Result<(), String>) -> bool {
        let ok = result.is_ok();
        self.detail = result.err().unwrap_or_else(|| "ok".into());
        let Some(up) = self.up else {
            self.up = Some(ok);
            return true;
        };
        if ok == up {
            self.streak = 0;
            return false;
        }
        self.streak += 1;
        if self.streak < if up { self.fall } else { self.rise } {
            return false;
        }
        self.up = Some(ok);
        self.streak = 0;
        true
    }
}

pub fn run(check: &Check) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_millis(check.timeout_ms.into());
    if let Some(argv) = &check.command {
        command(argv, deadline)
    } else if let Some(addr) = &check.tcp {
        connect(addr, deadline).map(drop)
    } else {
        http(check.http.as_deref().unwrap_or_default(), deadline)
    }
}

fn left(deadline: Instant) -> Result<Duration, String> {
    let d = deadline.saturating_duration_since(Instant::now());
    if d.is_zero() { Err("timed out".into()) } else { Ok(d) }
}

fn explain(e: std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => "timed out".into(),
        _ => e.to_string(),
    }
}

fn command(argv: &[String], deadline: Instant) -> Result<(), String> {
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", argv[0]))?;
    loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(s) if s.success() => return Ok(()),
            Some(s) => {
                return Err(match (s.code(), s.signal()) {
                    (Some(c), _) => format!("exit code {c}"),
                    (_, Some(n)) => format!("killed by signal {n}"),
                    _ => "failed".into(),
                });
            }
            None if left(deadline).is_err() => {
                crate::sys::kill_group(child.id());
                // A process stuck in the kernel cannot be reaped yet; don't wait here for it.
                std::thread::spawn(move || child.wait());
                return Err("timed out".into());
            }
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

fn connect(addr: &str, deadline: Instant) -> Result<TcpStream, String> {
    let mut last = format!("{addr} has no address");
    for a in addr.to_socket_addrs().map_err(|e| format!("{addr}: {e}"))? {
        match TcpStream::connect_timeout(&a, left(deadline)?) {
            Ok(s) => return Ok(s),
            Err(e) => last = explain(e),
        }
    }
    Err(last)
}

fn http(url: &str, deadline: Instant) -> Result<(), String> {
    let (addr, host, path) = config::split_url(url).ok_or("bad URL")?;
    let mut s = connect(&addr, deadline)?;
    s.set_write_timeout(Some(left(deadline)?)).map_err(explain)?;
    // In one piece: a server may answer and hang up after the first segment.
    let request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: heir\r\nConnection: close\r\n\r\n");
    s.write_all(request.as_bytes()).map_err(explain)?;
    let mut head = Vec::new();
    let mut buf = [0; 64];
    while !head.contains(&b'\n') && head.len() < 512 {
        s.set_read_timeout(Some(left(deadline)?)).map_err(explain)?;
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => head.extend(&buf[..n]),
            // A signal, such as SIGHUP for a reload, says nothing about the service.
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(explain(e)),
        }
    }
    let line = String::from_utf8_lossy(&head);
    let code = line
        .strip_prefix("HTTP/1.")
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or("the reply is not HTTP")?;
    if (200..400).contains(&code) {
        Ok(())
    } else {
        Err(format!("HTTP status {code}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(toml: &str) -> Check {
        toml::from_str(&format!("name='c'\ntimeout_ms=300\n{toml}")).unwrap()
    }

    #[test]
    fn rise_and_fall() {
        let mut t = Tracker::new(&check("tcp='x'\nfall=3\nrise=2"));
        let mut feed = |ok: bool| {
            t.record(if ok { Ok(()) } else { Err("no".into()) });
            t.up.unwrap()
        };
        let got: Vec<bool> = [1, 0, 0, 1, 0, 0, 0, 1, 0, 1, 1]
            .iter()
            .map(|r| feed(*r == 1))
            .collect();
        let want = [1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 1].map(|r| r == 1);
        assert_eq!(got, want);
    }

    #[test]
    fn commands() {
        assert_eq!(run(&check("command=['true']")), Ok(()));
        assert_eq!(run(&check("command=['sh','-c','exit 7']")), Err("exit code 7".into()));
        assert!(run(&check("command=['/no/such']")).unwrap_err().contains("cannot run"));
        let start = Instant::now();
        assert_eq!(
            run(&check("command=['sh','-c','sleep 9; true']")),
            Err("timed out".into())
        );
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    fn serve(reply: &'static str, pause_ms: u64) -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let _ = s.read(&mut [0; 512]);
            for b in reply.bytes() {
                std::thread::sleep(Duration::from_millis(pause_ms));
                if s.write_all(&[b]).is_err() {
                    break;
                }
            }
        });
        format!("http='http://{addr}/'")
    }

    #[test]
    fn http_status() {
        assert_eq!(run(&check(&serve("HTTP/1.1 200 OK\r\n\r\n", 0))), Ok(()));
        assert_eq!(
            run(&check(&serve("HTTP/1.1 503 No\r\n\r\n", 0))),
            Err("HTTP status 503".into())
        );
        assert_eq!(run(&check(&serve("hello\n", 0))), Err("the reply is not HTTP".into()));
    }

    #[test]
    fn a_dripping_server_cannot_outlast_the_timeout() {
        let start = Instant::now();
        assert_eq!(
            run(&check(&serve("HTTP/1.1 200 OK\r\n\r\n", 100))),
            Err("timed out".into())
        );
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn signals_do_not_fail_a_check() {
        use std::os::unix::thread::JoinHandleExt;
        extern "C" fn nothing(_: libc::c_int) {}
        let handler = nothing as extern "C" fn(libc::c_int);
        // SAFETY: the handler does nothing.
        unsafe { libc::signal(libc::SIGUSR1, handler as libc::sighandler_t) };
        let c = check(&serve("HTTP/1.1 200 OK\r\n\r\n", 8));
        let t = std::thread::spawn(move || run(&c));
        while !t.is_finished() {
            // SAFETY: the thread has not been joined yet, so its handle is valid.
            unsafe { libc::pthread_kill(t.as_pthread_t(), libc::SIGUSR1) };
            std::thread::sleep(Duration::from_millis(3));
        }
        assert_eq!(t.join().unwrap(), Ok(()));
    }
}
