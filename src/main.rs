use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

use agentplan::{
    dashboard::{self, Dashboard, Running},
    mcp::Mcp,
    model::{ProjectState, Status},
    server, setup,
    store::Store,
};
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use tokio::sync::Notify;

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
        /// Port to listen on [default: 7842, or the next free one]
        #[arg(long)]
        port: Option<u16>,
        /// Address to listen on [default: 127.0.0.1]. There is no login: anyone who can reach it can edit plans
        #[arg(long)]
        host: Option<IpAddr>,
        /// Also accept requests addressed to this host name (repeatable)
        #[arg(long, value_name = "NAME")]
        allow_host: Vec<String>,
        /// Permanently delete projects, finished or not, that nobody has changed for this many days [default: never]
        #[arg(long, env = "AGENTPLAN_DELETE_AFTER", value_name = "DAYS", value_parser = clap::value_parser!(u32).range(1..=36500))]
        delete_after: Option<u32>,
        /// Don't open a browser
        #[arg(long)]
        no_open: bool,
        /// Return once the server runs, and leave it running
        #[arg(long)]
        background: bool,
        /// Marks the process that --background leaves behind
        #[arg(long, hide = true)]
        detached: bool,
    },
    /// Stop the server
    Stop,
    /// Show where the server is running. Exits with code 1 if it isn't
    Status,
    /// Serve MCP on stdin/stdout, for an agent to launch
    Mcp {
        /// Don't start the server when an agent first uses AgentPlan
        #[arg(long, env = "AGENTPLAN_NO_DASHBOARD", value_parser = clap::builder::FalseyValueParser::new())]
        no_dashboard: bool,
    },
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
        /// Don't start the server when this agent first uses AgentPlan
        #[arg(long)]
        no_dashboard: bool,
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
            background,
            detached,
        } => {
            open(&dir, &db)?;
            let listen = Listen {
                port,
                host,
                allow_host,
                delete_after,
            };
            if let Some(r) = dashboard::find(&db) {
                if listen.satisfied_by(&r) {
                    already_running(&r, !no_open);
                    return Ok(());
                }
                if !r.background {
                    bail!(
                        "AgentPlan is already running at {} with other options; run `agentplan stop` first",
                        r.url
                    );
                }
                r.stop()?;
            }
            if background {
                let r = dashboard::launch(&db, &listen.to_args())?;
                println!(
                    "AgentPlan is running at {} in the background. To stop it, run `agentplan stop`",
                    r.url
                );
                if !no_open {
                    open_browser(&r.url);
                }
            } else {
                serve(&db, listen, detached, !no_open)?;
            }
        }
        Cmd::Stop => match dashboard::find(&db) {
            Some(r) => {
                r.stop()?;
                println!("Stopped the server at {}", r.url);
            }
            None => println!("AgentPlan is not running"),
        },
        Cmd::Status => match dashboard::find(&db) {
            Some(r) => println!("AgentPlan is running at {}", r.url),
            None => {
                println!("AgentPlan is not running");
                std::process::exit(1);
            }
        },
        Cmd::Mcp { no_dashboard } => {
            let mut wait = vec![stable_exe()?.display().to_string()];
            if custom_dir {
                wait.extend(["--data-dir".into(), dir.display().to_string()]);
            }
            wait.push("wait".into());
            let wait: Vec<String> = wait.iter().map(|a| setup::shell_quote(a)).collect();
            let store = open(&dir, &db)?;
            let mcp = Mcp::new(store, wait.join(" "), Dashboard::new(db, !no_dashboard));
            mcp.serve(std::io::stdin().lock(), std::io::stdout().lock())?;
        }
        Cmd::Wait {
            project_id,
            timeout,
        } => {
            wait(open(&dir, &db)?, &project_id, Duration::from_secs(timeout))?;
        }
        Cmd::Setup {
            client,
            no_dashboard,
            dry_run,
        } => {
            let exe = stable_exe()?;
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
            if no_dashboard {
                server.push("--no-dashboard".into());
            }
            setup::run(client, &server, dry_run)?;
            if !dry_run && !no_dashboard {
                println!("The dashboard starts by itself when an agent first uses AgentPlan. To open it now, run `agentplan start`.");
            }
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

/// How to reach the server. Unset options leave a running server as it is.
struct Listen {
    port: Option<u16>,
    host: Option<IpAddr>,
    allow_host: Vec<String>,
    delete_after: Option<u32>,
}

impl Listen {
    fn satisfied_by(&self, r: &Running) -> bool {
        self.port.is_none_or(|p| p == r.addr.port())
            && self.host.is_none_or(|h| h == r.addr.ip())
            && self.allow_host.is_empty()
            && (self.delete_after.is_none() || self.delete_after.map(u64::from) == r.delete_after)
    }

    fn to_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        let mut add = |flag: &str, value: String| args.extend([flag.to_string(), value]);
        if let Some(p) = self.port {
            add("--port", p.to_string());
        }
        if let Some(h) = self.host {
            add("--host", h.to_string());
        }
        for name in &self.allow_host {
            add("--allow-host", name.clone());
        }
        if let Some(days) = self.delete_after {
            add("--delete-after", days.to_string());
        }
        args
    }
}

fn already_running(r: &Running, browser: bool) {
    println!("AgentPlan is already running at {}", r.url);
    if browser {
        open_browser(&r.url);
    }
}

enum Bound {
    New(tokio::net::TcpListener),
    /// A server for the same database has the port.
    Taken(Running),
}

/// Binds the port that was asked for, or else the first free one from the default up.
async fn bind(db: &Path, host: IpAddr, port: Option<u16>) -> Result<Bound> {
    let ports = match port {
        Some(p) => p..=p,
        None => dashboard::DEFAULT_PORT..=dashboard::DEFAULT_PORT + 9,
    };
    let mut problem = String::new();
    for p in ports {
        let addr = SocketAddr::new(host, p);
        match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => return Ok(Bound::New(l)),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {}
            Err(e) => return Err(e).with_context(|| format!("listening on {addr}")),
        }
        problem = match dashboard::probe(addr) {
            Some(r) if r.database.as_deref() == Some(&server::database_id(db)) => {
                return Ok(Bound::Taken(r))
            }
            Some(r) => format!(
                "port {p} already serves a different AgentPlan database, {}; try --port",
                r.database.as_deref().unwrap_or("from an older version")
            ),
            None => format!("port {p} is used by another program; try --port"),
        };
    }
    bail!(problem)
}

#[tokio::main]
async fn serve(db: &Path, listen: Listen, detached: bool, browser: bool) -> Result<()> {
    let host = listen.host.unwrap_or(Ipv4Addr::LOCALHOST.into());
    let listener = match bind(db, host, listen.port).await? {
        Bound::New(l) => l,
        Bound::Taken(running) => {
            already_running(&running, browser);
            return Ok(());
        }
    };
    let addr = listener.local_addr()?;
    let stop = Arc::new(Notify::new());
    let app = server::router(
        db,
        server::Options {
            hosts: server::Hosts {
                loopback_only: addr.ip().is_loopback(),
                names: listen.allow_host,
            },
            delete_after_days: listen.delete_after,
            background: detached,
            stop: stop.clone(),
        },
    )?;
    dashboard::announce(db, addr);
    let url = dashboard::url(addr);
    println!("AgentPlan is running at {url} (Ctrl+C to stop)");
    if !addr.ip().is_loopback() {
        eprintln!("warning: listening on {addr} with no login; anyone who can reach it can read and edit plans");
    }
    if browser {
        open_browser(&url);
    }
    tokio::select! {
        r = axum::serve(listener, app) => r?,
        _ = tokio::signal::ctrl_c() => {}
        _ = stop.notified() => {}
    }
    Ok(())
}

/// The path to register with agent clients. Package managers put each version in
/// its own directory and link to it from the PATH; only the link survives an upgrade.
fn stable_exe() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let Ok(real) = exe.canonicalize() else {
        return Ok(exe);
    };
    let path = std::env::var_os("PATH").unwrap_or_default();
    let linked = std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(format!("agentplan{}", std::env::consts::EXE_SUFFIX)))
        .find(|p| p.canonicalize().is_ok_and(|p| p == real));
    Ok(linked.unwrap_or(exe))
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
