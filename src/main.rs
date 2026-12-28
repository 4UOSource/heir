//! heir keeps a virtual IP on a healthy node, and can explain why it is there.

#[cfg(not(target_os = "linux"))]
compile_error!("heir runs on Linux only");

mod check;
mod config;
mod daemon;
mod machine;
mod packet;
mod report;
mod sys;

use std::io::Read;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

const HELP: &str = "\
heir - keeps a virtual IP on a healthy node

  heir run [CONFIG]              run the daemon (default /etc/heir/heir.toml)
  heir check-config [CONFIG]     look for mistakes without starting
  heir status [--json]           show the current state
  heir explain [INSTANCE]        show why it is so, with the history

  --socket PATH                  for status and explain (default /run/heir/heir.sock)
";

fn ask(socket: &str) -> Result<report::Report, String> {
    let hint = |e| format!("cannot reach the daemon at {socket}: {e}");
    let mut s = UnixStream::connect(socket).map_err(hint)?;
    s.set_read_timeout(Some(Duration::from_secs(5))).map_err(hint)?;
    let mut text = String::new();
    s.read_to_string(&mut text).map_err(hint)?;
    serde_json::from_str(&text).map_err(|e| format!("unexpected answer from the daemon: {e}"))
}

fn main() -> ExitCode {
    match command(std::env::args().skip(1).collect()) {
        Ok(text) => {
            // Not print!, which panics when the reader has gone (heir explain | head).
            let _ = std::io::Write::write_all(&mut std::io::stdout(), text.as_bytes());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("heir: {e}");
            ExitCode::FAILURE
        }
    }
}

fn command(mut args: Vec<String>) -> Result<String, String> {
    let mut socket = "/run/heir/heir.sock".to_string();
    if let Some(i) = args.iter().position(|a| a == "--socket") {
        if i + 1 >= args.len() {
            return Err("--socket needs a path".into());
        }
        socket = args.drain(i..i + 2).nth(1).unwrap_or_default();
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let path = |rest: &[&str]| rest.first().copied().unwrap_or("/etc/heir/heir.toml").to_string();
    match args.as_slice() {
        [] | ["help" | "-h" | "--help"] => Ok(HELP.into()),
        ["-V" | "--version"] => Ok(format!("heir {}\n", env!("CARGO_PKG_VERSION"))),
        ["run", rest @ ..] if rest.len() < 2 => {
            daemon::run(config::load(Path::new(&path(rest)))?).map(|()| String::new())
        }
        ["check-config", rest @ ..] if rest.len() < 2 => {
            let path = path(rest);
            let c = config::load(Path::new(&path))?;
            Ok(format!(
                "{path}: ok, {} instances, {} checks\n",
                c.instances.len(),
                c.checks.len()
            ))
        }
        ["status"] => ask(&socket).map(|r| r.status()),
        ["status", "--json"] => {
            let json = serde_json::to_string_pretty(&ask(&socket)?).map_err(|e| e.to_string())?;
            Ok(json + "\n")
        }
        ["explain"] => ask(&socket).map(|r| r.explain(None).unwrap_or_default()),
        ["explain", name] => ask(&socket)?
            .explain(Some(name))
            .ok_or(format!("there is no instance \"{name}\"")),
        _ => Err(format!("unknown arguments: {}\n\n{HELP}", args.join(" "))),
    }
}
