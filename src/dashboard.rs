//! Finds, starts and stops the server behind the dashboard. Agents don't need
//! it, but people do: approvals can only be given there.

use std::{
    fs,
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use crate::server::database_id;

pub const DEFAULT_PORT: u16 = 7842;
const START_TIMEOUT: Duration = Duration::from_secs(10);

/// A server that answered.
pub struct Running {
    pub url: String,
    pub addr: SocketAddr,
    pub database: Option<String>,
    pub delete_after: Option<u64>,
    /// Started without a terminal, so nobody minds if it is replaced.
    pub background: bool,
    version: String,
}

pub fn url(addr: SocketAddr) -> String {
    if addr.ip().is_loopback() || addr.ip().is_unspecified() {
        format!("http://localhost:{}", addr.port())
    } else {
        format!("http://{addr}")
    }
}

/// Notes where the server for this database listens. It may be out of date, so
/// readers check that the server answers.
pub fn announce(db: &Path, addr: SocketAddr) {
    let _ = fs::write(record(db), json!({ "addr": addr }).to_string());
}

fn record(db: &Path) -> PathBuf {
    db.with_file_name("server.json")
}

/// The server for this database, if it is running.
pub fn find(db: &Path) -> Option<Running> {
    let recorded = || -> Option<SocketAddr> {
        let v: Value = serde_json::from_slice(&fs::read(record(db)).ok()?).ok()?;
        v["addr"].as_str()?.parse().ok()
    };
    let default = SocketAddr::from((Ipv4Addr::LOCALHOST, DEFAULT_PORT));
    let ours = database_id(db);
    recorded()
        .into_iter()
        .chain([default])
        .filter_map(probe)
        .find(|r| r.database.as_ref() == Some(&ours))
}

/// The AgentPlan server at `addr`, if there is one.
pub fn probe(addr: SocketAddr) -> Option<Running> {
    let health = request(addr, "GET", "/api/health").ok()?;
    let text = |k: &str| health[k].as_str().map(str::to_string);
    (health["service"] == "agentplan").then(|| Running {
        url: url(addr),
        addr,
        database: text("database"),
        delete_after: health["delete_after_days"].as_u64(),
        background: health["background"] == true,
        version: text("version").unwrap_or_default(),
    })
}

fn request(mut addr: SocketAddr, method: &str, path: &str) -> Result<Value> {
    if addr.ip().is_unspecified() {
        addr.set_ip(IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(500))?;
    s.set_read_timeout(Some(Duration::from_secs(1)))?;
    s.write_all(
        format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .as_bytes(),
    )?;
    let mut reply = String::new();
    s.take(16384).read_to_string(&mut reply)?;
    let (_, body) = reply.split_once("\r\n\r\n").context("not HTTP")?;
    Ok(serde_json::from_str(body)?)
}

impl Running {
    pub fn stop(&self) -> Result<()> {
        let reply = request(self.addr, "POST", "/api/shutdown")?;
        if reply["stopping"] != true {
            bail!(
                "the server at {} does not support this; stop it where it was started",
                self.url
            );
        }
        let asked = Instant::now();
        while probe(self.addr).is_some() {
            if asked.elapsed() > START_TIMEOUT {
                bail!("the server at {} did not stop", self.url);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }
}

/// Windows passes every inheritable handle on to child processes, including the
/// pipes this process was given as its input and output. A server left running
/// would hold them open, and whoever reads them would wait for it to stop.
#[cfg(windows)]
fn keep_own_output() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT};
    for handle in [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ] {
        // SAFETY: only changes a flag, and fails cleanly on a missing handle.
        unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
    }
}

/// Elsewhere, children only get what they are given.
#[cfg(not(windows))]
fn keep_own_output() {}

/// Starts a server that outlives this process, and waits until it answers.
pub fn launch(db: &Path, args: &[String]) -> Result<Running> {
    let dir = db.parent().context("the database has no directory")?;
    let log_path = db.with_file_name("server.log");
    let log =
        fs::File::create(&log_path).with_context(|| format!("writing {}", log_path.display()))?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("--data-dir")
        .arg(dir)
        .args(["start", "--no-open", "--detached"])
        .args(args)
        // Don't keep the caller's directory in use.
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    keep_own_output();
    // Out of reach of Ctrl+C and of signals to the caller's group.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    #[cfg(windows)]
    {
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::os::windows::process::CommandExt::creation_flags(
            &mut command,
            CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW,
        );
    }
    let mut child = command.spawn()?;
    let started = Instant::now();
    loop {
        // Checked before looking, as another process may have won the race to start.
        let over = child.try_wait()?.is_some() || started.elapsed() > START_TIMEOUT;
        if let Some(running) = find(db) {
            return Ok(running);
        }
        if over {
            let log = fs::read_to_string(&log_path).unwrap_or_default();
            bail!("the server did not start\n{}", log.trim());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Keeps the dashboard available while agents use AgentPlan.
pub struct Dashboard {
    db: PathBuf,
    start: bool,
}

impl Dashboard {
    pub fn new(db: PathBuf, start: bool) -> Self {
        Self { db, start }
    }

    /// Starts the server unless it is running. Only tried once, so that a
    /// server the user stops stays stopped for the rest of the session.
    pub fn ensure(&mut self) {
        if !std::mem::take(&mut self.start) {
            return;
        }
        match find(&self.db) {
            Some(r) if r.background && older(&r.version, env!("CARGO_PKG_VERSION")) => {
                if r.stop().is_err() {
                    return;
                }
            }
            Some(_) => return,
            None => {}
        }
        // Best effort, since agents can work without it. An intermediate process
        // starts the server, so that clients that kill their MCP server together
        // with its children don't take the dashboard down.
        let (Ok(exe), Some(dir)) = (std::env::current_exe(), self.db.parent()) else {
            return;
        };
        keep_own_output();
        let _ = Command::new(exe)
            .arg("--data-dir")
            .arg(dir)
            .args(["start", "--background", "--no-open"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    /// Where to see a project, if the server is running.
    pub fn url(&self, project_id: &str) -> Option<String> {
        find(&self.db).map(|r| format!("{}/#{project_id}", r.url))
    }
}

fn older(a: &str, b: &str) -> bool {
    let parts = |v: &str| -> Vec<u64> {
        let numbers = v.split(['-', '+']).next().unwrap_or("");
        numbers.split('.').map(|p| p.parse().unwrap_or(0)).collect()
    };
    parts(a) < parts(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_compared_by_number() {
        assert!(older("0.1.9", "0.1.10"));
        assert!(older("0.9.0", "1.0.0"));
        assert!(!older("0.1.0", "0.1.0"));
        assert!(!older("0.2.0", "0.1.9"));
    }
}
