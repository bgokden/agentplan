//! Registers `agentplan mcp` with agent clients.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Client {
    Claude,
    Codex,
    Cursor,
}

pub fn run(client: Client, server: &[String], dry_run: bool) -> Result<()> {
    match client {
        Client::Claude => via_cli(
            "claude",
            &["mcp", "remove", "--scope", "user", "agentplan"],
            &["mcp", "add", "--scope", "user", "agentplan", "--"],
            server,
            dry_run,
        ),
        Client::Codex => via_cli(
            "codex",
            &["mcp", "remove", "agentplan"],
            &["mcp", "add", "agentplan", "--"],
            server,
            dry_run,
        ),
        Client::Cursor => {
            let home = std::env::home_dir().context("cannot find your home directory")?;
            cursor(&home.join(".cursor/mcp.json"), server, dry_run)
        }
    }
}

fn command(program: &str) -> Command {
    // npm installs these as .cmd shims, which Windows only runs through cmd.
    if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", program]);
        // Otherwise cmd prefers a program of that name in the current directory.
        c.env("NoDefaultCurrentDirectoryInExePath", "1");
        c
    } else {
        Command::new(program)
    }
}

fn via_cli(
    program: &str,
    remove: &[&str],
    add: &[&str],
    server: &[String],
    dry_run: bool,
) -> Result<()> {
    let line = |args: &[&str]| {
        let words = [program].into_iter().chain(args.iter().copied());
        words.map(shell_quote).collect::<Vec<_>>().join(" ")
    };
    let server_args: Vec<&str> = server.iter().map(String::as_str).collect();
    let (remove_line, add_line) = (line(remove), line(&[add, &server_args].concat()));
    if dry_run {
        println!("Would run, to replace any existing entry:\n  {remove_line}\n  {add_line}");
        return Ok(());
    }
    // `add` refuses to replace an entry. Failure here just means there was none.
    let removed = command(program)
        .args(remove)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let Ok(removed) = removed else {
        bail!("could not run `{program}`; is it installed and on your PATH?");
    };
    let status = command(program).args(add).args(server).status()?;
    if !status.success() {
        let lost = if removed.success() {
            "The previous agentplan entry was already removed, so AgentPlan is not connected now. "
        } else {
            ""
        };
        bail!("`{program} mcp add` failed ({status}). {lost}To try again, run:\n  {add_line}");
    }
    println!("Connected {program}. Start a new session to use AgentPlan.");
    Ok(())
}

/// Follows symlinks even if the file they lead to does not exist yet.
fn link_target(path: &Path) -> PathBuf {
    let mut target = path.to_path_buf();
    // Bounded, since links can form a loop.
    for _ in 0..40 {
        let Ok(next) = fs::read_link(&target) else {
            break;
        };
        target = target.parent().unwrap_or(Path::new("")).join(next);
    }
    fs::canonicalize(&target).unwrap_or(target)
}

pub fn shell_quote(arg: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/\\:._-".contains(c);
    if arg
        .chars()
        .all(|c| plain(c) && (cfg!(windows) || c != '\\'))
    {
        arg.to_string()
    } else if cfg!(windows) {
        format!("\"{arg}\"")
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

fn cursor(path: &Path, server: &[String], dry_run: bool) -> Result<()> {
    let mut config: Value = match fs::read_to_string(path) {
        Ok(s) if s.trim().is_empty() => json!({}),
        Ok(s) => serde_json::from_str(&s)
            .with_context(|| format!("{} is not valid JSON; leaving it alone", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let servers = config
        .as_object_mut()
        .map(|o| o.entry("mcpServers").or_insert_with(|| json!({})))
        .and_then(Value::as_object_mut)
        .with_context(|| {
            format!(
                "{} has an unexpected structure; leaving it alone",
                path.display()
            )
        })?;
    servers.insert(
        "agentplan".into(),
        json!({ "command": server[0], "args": server[1..] }),
    );
    let text = serde_json::to_string_pretty(&config)? + "\n";
    if dry_run {
        println!("Would write {}:\n{text}", path.display());
        return Ok(());
    }
    // Write through symlinks (dotfile managers) and replace atomically.
    let target = link_target(path);
    if let Some(dir) = target.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = target.with_extension("json.agentplan-tmp");
    let _ = fs::remove_file(&tmp);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    // This file often holds API keys, so never loosen its permissions.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(&tmp)?.write_all(text.as_bytes())?;
    if let Ok(existing) = fs::metadata(&target) {
        fs::set_permissions(&tmp, existing.permissions())?;
    }
    fs::rename(&tmp, &target)?;
    println!(
        "Connected Cursor in {}. Restart Cursor to use AgentPlan.",
        path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_config_is_merged_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".cursor/mcp.json");
        let server = ["/bin/agentplan".to_string(), "mcp".to_string()];
        cursor(&path, &server, false).unwrap();
        fs::write(&path, r#"{"mcpServers":{"other":{"url":"x"}},"keep":1}"#).unwrap();
        cursor(&path, &server, false).unwrap();
        let v: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["keep"], 1);
        assert_eq!(v["mcpServers"]["other"]["url"], "x");
        assert_eq!(v["mcpServers"]["agentplan"]["args"], json!(["mcp"]));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for mode in [0o600, 0o644] {
                fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
                cursor(&path, &server, false).unwrap();
                assert_eq!(
                    fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                    mode
                );
            }
        }
        fs::write(&path, "{ // comment").unwrap();
        assert!(cursor(&path, &server, false).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{ // comment");
    }

    #[cfg(unix)]
    #[test]
    fn cursor_config_symlinks_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let server = ["/bin/agentplan".to_string(), "mcp".to_string()];
        let link = dir.path().join("mcp.json");
        std::os::unix::fs::symlink("dotfiles/cursor.json", &link).unwrap();
        cursor(&link, &server, true).unwrap();
        let target = dir.path().join("dotfiles/cursor.json");
        assert!(!target.exists(), "dry run must not write");
        // Once with the target missing, once with it there.
        for _ in 0..2 {
            cursor(&link, &server, false).unwrap();
            assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
            assert!(fs::read_to_string(&target).unwrap().contains("agentplan"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_add_says_how_to_recover() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("client");
        let script = "#!/bin/sh\necho \"$1\" >> \"$0.log\"\n[ \"$1\" = remove ]\n";
        fs::write(&fake, script).unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let program = fake.to_str().unwrap();
        let server = ["/my apps/agentplan".to_string(), "mcp".to_string()];
        let log = dir.path().join("client.log");
        via_cli(program, &["remove"], &["add", "--"], &server, true).unwrap();
        assert!(!log.exists(), "dry run must not run anything");
        let e = via_cli(program, &["remove"], &["add", "--"], &server, false)
            .unwrap_err()
            .to_string();
        assert_eq!(fs::read_to_string(&log).unwrap(), "remove\nadd\n");
        assert!(e.contains("already removed"), "{e}");
        assert!(e.contains("add -- '/my apps/agentplan' mcp"), "{e}");
    }

    #[cfg(windows)]
    #[test]
    fn programs_in_the_current_directory_are_not_run() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("agentplan-planted.cmd"), "@exit /b 0\r\n").unwrap();
        let run = |c: &mut Command| c.current_dir(dir.path()).status().unwrap().success();
        assert!(run(Command::new("cmd").args(["/C", "agentplan-planted"])));
        assert!(!run(&mut command("agentplan-planted")));
    }
}
