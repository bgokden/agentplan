use std::{
    io::{Read, Write},
    net::{IpAddr, SocketAddr, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use agentplan::{
    mcp::Mcp,
    model::{ProjectState, Status},
    server, setup,
    store::Store,
};
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};

/// A persistent, visual planning workspace for any AI agent.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Where the database lives [default: ~/.agentplan]
    #[arg(long, global = true, env = "AGENTPLAN_HOME", value_name = "DIR")]
    data_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create the database (start and mcp also do this when needed)
    Init,
    /// Run the server and open the dashboard
    Start {
        #[arg(long, default_value_t = 7842)]
        port: u16,
        /// Address to listen on. There is no login: anyone who can reach it can edit plans
        #[arg(long, default_value = "127.0.0.1")]
        host: IpAddr,
        /// Also accept requests addressed to this host name (repeatable)
        #[arg(long, value_name = "NAME")]
        allow_host: Vec<String>,
        /// Permanently delete projects, finished or not, that nobody has changed for this many days [default: never]
        #[arg(long, env = "AGENTPLAN_DELETE_AFTER", value_name = "DAYS", value_parser = clap::value_parser!(u32).range(1..=36500))]
        delete_after: Option<u32>,
        /// Don't open a browser
        #[arg(long)]
        no_open: bool,
    },
    /// Serve MCP on stdin/stdout, for an agent to launch
    Mcp,
    /// Block until a project needs an agent: a task is ready, or nothing is left to wait for
    Wait {
        project_id: String,
        /// Give up after this many seconds, with exit code 2
        #[arg(long, default_value_t = 24 * 60 * 60, value_name = "SECONDS")]
        timeout: u64,
    },
    /// Connect an agent client to AgentPlan
    Setup {
        client: setup::Client,
        /// Show what would change without changing it
        #[arg(long)]
        dry_run: bool,
    },
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let custom_dir = cli.data_dir.is_some();
    let dir = match cli.data_dir {
        Some(d) => std::path::absolute(d)?,
        None => std::env::home_dir()
            .context("cannot find your home directory; pass --data-dir")?
            .join(".agentplan"),
    };
    let db = dir.join("agentplan.db");
    match cli.command {
        Cmd::Init => {
            open(&dir, &db)?;
            // Every command has to be told about a custom directory.
            let flag = if custom_dir {
                let dir = dir.display().to_string();
                format!(" --data-dir {}", setup::shell_quote(&dir))
            } else {
                String::new()
            };
            println!("Ready: {}\n\nNext:\n  agentplan{flag} setup claude   (or codex, cursor)\n  agentplan{flag} start", db.display());
        }
        Cmd::Start {
            port,
            host,
            allow_host,
            delete_after,
            no_open,
        } => {
            open(&dir, &db)?;
            start(
                &db,
                SocketAddr::new(host, port),
                allow_host,
                delete_after,
                !no_open,
            )?;
        }
        Cmd::Mcp => {
            let mut wait = vec![std::env::current_exe()?.display().to_string()];
            if custom_dir {
                wait.extend(["--data-dir".into(), dir.display().to_string()]);
            }
            wait.push("wait".into());
            let wait: Vec<String> = wait.iter().map(|a| setup::shell_quote(a)).collect();
            let mcp = Mcp::new(open(&dir, &db)?, wait.join(" "));
            mcp.serve(std::io::stdin().lock(), std::io::stdout().lock())?;
        }
        Cmd::Wait {
            project_id,
            timeout,
        } => {
            wait(open(&dir, &db)?, &project_id, Duration::from_secs(timeout))?;
        }
        Cmd::Setup { client, dry_run } => {
            let exe = std::env::current_exe()?;
            let mut server = vec![exe
                .to_str()
                .context("executable path is not UTF-8")?
                .to_string()];
            if custom_dir {
                server.push("--data-dir".into());
                server.push(
                    dir.to_str()
                        .context("data directory is not UTF-8")?
                        .to_string(),
                );
            }
            server.push("mcp".into());
            setup::run(client, &server, dry_run)?;
        }
    }
    Ok(())
}

/// Agents run this in the background so that an approval, or another worker
/// finishing, can bring them back. It polls because writers are other processes.
fn wait(mut store: Store, project_id: &str, timeout: Duration) -> Result<()> {
    let started = Instant::now();
    loop {
        let plan = store.plan(project_id)?;
        let ready: Vec<_> = plan
            .tasks
            .iter()
            .filter(|t| t.status == Status::Ready)
            .collect();
        if !ready.is_empty() {
            println!("Tasks are ready in AgentPlan project {project_id}. Claim and continue:");
            for t in ready {
                println!("- {}: {}", t.id, t.title);
            }
            return Ok(());
        }
        match plan.project.state {
            ProjectState::Active | ProjectState::AwaitingApproval => {}
            ProjectState::Completed => {
                println!("AgentPlan project {project_id} is completed.");
                return Ok(());
            }
            ProjectState::Blocked => {
                println!("AgentPlan project {project_id} is blocked by a failed task. Use update_plan to retry it or change the plan.");
                return Ok(());
            }
            ProjectState::Empty => {
                println!("AgentPlan project {project_id} has no tasks.");
                return Ok(());
            }
        }
        if started.elapsed() >= timeout {
            println!(
                "Nothing became ready in AgentPlan project {project_id} within {}s.",
                timeout.as_secs()
            );
            std::process::exit(2);
        }
        std::thread::sleep(
            Duration::from_millis(500).min(timeout.saturating_sub(started.elapsed())),
        );
    }
}

fn open(dir: &Path, db: &Path) -> Result<Store> {
    if !dir.exists() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        // Plans and results can hold private material.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    Store::open(db).with_context(|| format!("opening {}", db.display()))
}

#[tokio::main]
async fn start(
    db: &Path,
    addr: SocketAddr,
    names: Vec<String>,
    delete_after: Option<u32>,
    browser: bool,
) -> Result<()> {
    let shown = if addr.ip().is_loopback() || addr.ip().is_unspecified() {
        format!("http://localhost:{}", addr.port())
    } else {
        format!("http://{addr}")
    };
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            let Some(health) = running_agentplan(addr) else {
                bail!(
                    "port {} is used by another program; try --port",
                    addr.port()
                );
            };
            // Older builds do not say which database they use.
            if let Some(other) = health["database"].as_str() {
                if other != server::database_id(db) {
                    bail!(
                        "port {} already serves a different AgentPlan database, {other}; try --port",
                        addr.port()
                    );
                }
            }
            println!("AgentPlan is already running at {shown}");
            if browser {
                open_browser(&shown);
            }
            return Ok(());
        }
        Err(e) => return Err(e).with_context(|| format!("listening on {addr}")),
    };
    let app = server::router(
        db,
        server::Hosts {
            loopback_only: addr.ip().is_loopback(),
            names,
        },
        delete_after,
    )?;
    println!("AgentPlan is running at {shown} (Ctrl+C to stop)");
    if !addr.ip().is_loopback() {
        eprintln!("warning: listening on {addr} with no login; anyone who can reach it can read and edit plans");
    }
    if browser {
        open_browser(&shown);
    }
    tokio::select! {
        r = axum::serve(listener, app) => r?,
        _ = tokio::signal::ctrl_c() => {}
    }
    Ok(())
}

/// The health report of the AgentPlan server at `addr`, if there is one.
fn running_agentplan(addr: SocketAddr) -> Option<serde_json::Value> {
    let probe = || -> std::io::Result<String> {
        let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(1))?;
        s.set_read_timeout(Some(Duration::from_secs(1)))?;
        s.write_all(b"GET /api/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
        let mut out = String::new();
        s.take(16384).read_to_string(&mut out)?;
        Ok(out)
    };
    let reply = probe().ok()?;
    let health: serde_json::Value = serde_json::from_str(reply.split_once("\r\n\r\n")?.1).ok()?;
    (health["service"] == "agentplan").then_some(health)
}

fn open_browser(url: &str) {
    let (program, args): (&str, &[&str]) = if cfg!(target_os = "macos") {
        ("open", &[])
    } else if cfg!(windows) {
        ("rundll32", &["url.dll,FileProtocolHandler"])
    } else {
        ("xdg-open", &[])
    };
    // Best effort: the URL has already been printed.
    let _ = Command::new(program)
        .args(args)
        .arg(url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}
