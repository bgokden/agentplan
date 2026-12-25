//! Drives the real binary the way an agent client does.

use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

use serde_json::{json, Value};

struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl Client {
    fn start(dir: &Path) -> Self {
        Self::start_with(dir, &["--no-dashboard"])
    }

    fn start_with(dir: &Path, options: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_agentplan"))
            .args(["--data-dir", dir.to_str().unwrap(), "mcp"])
            .args(options)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (stdin, stdout) = (
            child.stdin.take(),
            BufReader::new(child.stdout.take().unwrap()),
        );
        let mut c = Self {
            child,
            stdin,
            stdout,
        };
        let init = c.request("initialize", json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}));
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
        c.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        c
    }

    fn send(&mut self, v: Value) {
        writeln!(self.stdin.as_mut().unwrap(), "{v}").unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}));
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn call(&mut self, name: &str, arguments: Value) -> Result<Value, String> {
        let r = self.request("tools/call", json!({"name":name,"arguments":arguments}));
        let text = r["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string();
        if r["result"]["isError"] == true {
            Err(text)
        } else {
            Ok(serde_json::from_str(&text).unwrap())
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        drop(self.stdin.take());
        assert!(self.child.wait().unwrap().success());
    }
}

#[test]
fn a_second_session_resumes_the_first_ones_plan() {
    let dir = tempfile::tempdir().unwrap();
    let mut one = Client::start(dir.path());
    let tools = one.request("tools/list", json!({}));
    let mut names: Vec<_> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "claim_task",
            "complete_task",
            "create_project",
            "create_tasks",
            "get_ready_tasks",
            "update_plan"
        ]
    );

    let p = one
        .call("create_project", json!({"goal":"ship it"}))
        .unwrap()["project_id"]
        .as_str()
        .unwrap()
        .to_string();
    one.call(
        "create_tasks",
        json!({"project_id":p,"tasks":[
            {"key":"build","title":"Build"},
            {"key":"test","title":"Test","depends_on":["build"]}
        ]}),
    )
    .unwrap();
    let c = one
        .call("claim_task", json!({"task_id":format!("{p}.build")}))
        .unwrap();

    let mut two = Client::start(dir.path());
    let listed = two.call("get_ready_tasks", json!({})).unwrap();
    assert_eq!(listed["projects"][0]["project_id"], json!(p));
    let err = two
        .call("claim_task", json!({"task_id":format!("{p}.build")}))
        .unwrap_err();
    assert!(err.contains("already claimed by test-"), "{err}");

    one.call(
        "complete_task",
        json!({"task_id":format!("{p}.build"),"claim_token":c["claim_token"],"result":"built v1"}),
    )
    .unwrap();
    drop(one);
    let c = two
        .call("claim_task", json!({"task_id":format!("{p}.test")}))
        .unwrap();
    assert_eq!(c["upstream"][0]["result"], "built v1");
}

#[test]
fn protocol_errors_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = Client::start(dir.path());
    assert_eq!(
        c.request("server/discover", json!({}))["error"]["code"],
        -32601
    );
    assert_eq!(
        c.request("tools/call", json!({"name":"nope"}))["error"]["code"],
        -32602
    );
    // Neither a bad byte nor half an emoji may end or stall the session.
    c.stdin.as_mut().unwrap().write_all(b"\xff\n").unwrap();
    let mut line = String::new();
    c.stdout.read_line(&mut line).unwrap();
    assert!(line.contains("-32700"), "{line}");
    writeln!(
        c.stdin.as_mut().unwrap(),
        r#"{{"jsonrpc":"2.0","id":7,"method":"ping","params":{{"x":"\ud83d"}}}}"#
    )
    .unwrap();
    line.clear();
    c.stdout.read_line(&mut line).unwrap();
    assert!(line.contains("\"id\":7"), "{line}");
    assert!(c
        .call("create_project", json!({"gaol":"typo"}))
        .unwrap_err()
        .contains("gaol"));
}

#[test]
fn wait_returns_once_a_human_approves() {
    let dir = tempfile::tempdir().unwrap();
    // A space in the path checks that wait_command is quoted for the shell.
    let data = dir.path().join("my data");
    let mut c = Client::start(&data);
    let p = c.call("create_project", json!({"goal":"g"})).unwrap()["project_id"]
        .as_str()
        .unwrap()
        .to_string();
    c.call(
        "create_tasks",
        json!({"project_id":p,"tasks":[
            {"key":"a","title":"A"},
            {"key":"b","title":"B","depends_on":["a"],"requires_approval":true}
        ]}),
    )
    .unwrap();
    assert!(c
        .call("get_ready_tasks", json!({"project_id":p}))
        .unwrap()
        .get("wait_command")
        .is_none());
    let a = format!("{p}.a");
    let claim = c.call("claim_task", json!({"task_id":a})).unwrap();
    let done = c
        .call(
            "complete_task",
            json!({"task_id":a,"claim_token":claim["claim_token"],"result":""}),
        )
        .unwrap();
    let listed = c.call("get_ready_tasks", json!({"project_id":p})).unwrap();
    assert_eq!(done["wait_command"], listed["wait_command"]);
    let command = done["wait_command"].as_str().unwrap();

    let shell = |command: &str| {
        let mut sh = if cfg!(windows) {
            Command::new("powershell")
        } else {
            Command::new("sh")
        };
        let command = if cfg!(windows) {
            format!("& {command}; exit $LASTEXITCODE")
        } else {
            command.to_string()
        };
        sh.arg("-c")
            .arg(command)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let timed_out = shell(&format!("{command} --timeout 0"))
        .wait_with_output()
        .unwrap();
    assert_eq!(timed_out.status.code(), Some(2));

    let mut waiting = shell(command);
    std::thread::sleep(std::time::Duration::from_millis(700));
    assert!(
        waiting.try_wait().unwrap().is_none(),
        "must keep waiting for approval"
    );
    let mut store = agentplan::store::Store::open(&data.join("agentplan.db")).unwrap();
    store.approve(&format!("{p}.b"), None, "human").unwrap();
    let out = waiting.wait_with_output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8(out.stdout)
        .unwrap()
        .contains(&format!("{p}.b: B")));
}

/// A data directory whose server, if any, is stopped at the end.
struct Data(tempfile::TempDir);

impl Data {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    /// Exit code and output. Reads until the output closes, so this hangs if a
    /// background server holds on to it, just as an agent's shell tool would.
    fn run(&self, args: &[&str]) -> (i32, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_agentplan"))
            .arg("--data-dir")
            .arg(self.0.path())
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = [out.stdout, out.stderr].concat();
        let text = String::from_utf8(text).unwrap();
        (out.status.code().unwrap(), text)
    }
}

impl Drop for Data {
    fn drop(&mut self) {
        self.run(&["stop"]);
    }
}

fn free_port() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port().to_string()
}

#[test]
fn the_server_can_run_in_the_background() {
    let data = Data::new();
    assert_eq!(data.run(&["status"]).0, 1);
    let port = free_port();
    let start = ["start", "--background", "--no-open", "--port", &port];
    let url = format!("http://localhost:{port}");
    let (code, out) = data.run(&start);
    assert!(code == 0 && out.contains(&url), "{out}");
    let (code, out) = data.run(&["status"]);
    assert!(code == 0 && out.contains(&url), "{out}");
    // Neither the same options nor none at all are a reason to replace it.
    for again in [&start[..], &["start", "--no-open"]] {
        let (code, out) = data.run(again);
        assert!(code == 0 && out.contains("already running"), "{out}");
    }
    // Other options are.
    let other = free_port();
    let (code, out) = data.run(&["start", "--background", "--no-open", "--port", &other]);
    assert!(code == 0 && out.contains(&other), "{out}");
    assert!(std::net::TcpStream::connect(format!("127.0.0.1:{port}")).is_err());
    let (code, out) = data.run(&["stop"]);
    assert!(code == 0 && out.contains("Stopped"), "{out}");
    assert_eq!(data.run(&["status"]).0, 1);
}

#[test]
fn a_port_that_serves_other_data_is_refused() {
    let (one, two) = (Data::new(), Data::new());
    let port = free_port();
    let start = ["start", "--background", "--no-open", "--port", &port];
    assert_eq!(one.run(&start).0, 0);
    let (code, out) = two.run(&start);
    assert_ne!(code, 0);
    assert!(out.contains("different AgentPlan database"), "{out}");
    assert_eq!(two.run(&["status"]).0, 1);
}

#[test]
fn using_agentplan_brings_up_the_dashboard() {
    let data = Data::new();
    let mut agent = Client::start_with(data.0.path(), &[]);
    // Connecting is not using: clients start every MCP server they know.
    assert_eq!(data.run(&["status"]).0, 1);
    let made = agent.call("create_project", json!({"goal":"g"})).unwrap();
    let id = made["project_id"].as_str().unwrap().to_string();
    let link = made["dashboard"].as_str().unwrap().to_string();
    assert!(link.ends_with(&format!("/#{id}")), "{link}");
    let tasks = json!([{"title":"T","requires_approval":true}]);
    agent
        .call("create_tasks", json!({"project_id":id,"tasks":tasks}))
        .unwrap();
    let listed = agent
        .call("get_ready_tasks", json!({"project_id":id}))
        .unwrap();
    assert!(listed["next_step"].as_str().unwrap().contains(&link));
    drop(agent);
    let (code, out) = data.run(&["status"]);
    assert!(code == 0, "must outlive the agent: {out}");

    // Once stopped, it stays stopped for agents that already use AgentPlan.
    let mut agent = Client::start_with(data.0.path(), &[]);
    agent.call("get_ready_tasks", json!({})).unwrap();
    data.run(&["stop"]);
    let listed = agent
        .call("get_ready_tasks", json!({"project_id":id}))
        .unwrap();
    assert!(listed["next_step"]
        .as_str()
        .unwrap()
        .contains("agentplan start"));
    assert_eq!(data.run(&["status"]).0, 1);
}

#[cfg(unix)]
#[test]
fn setup_registers_the_link_that_survives_upgrades() {
    let dir = tempfile::tempdir().unwrap();
    let link = dir.path().join("agentplan");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_agentplan"), &link).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_agentplan"))
        .args(["setup", "claude", "--dry-run", "--no-dashboard"])
        .env("PATH", dir.path())
        .output()
        .unwrap();
    let out = String::from_utf8(out.stdout).unwrap();
    assert!(
        out.contains(&format!("-- {} mcp --no-dashboard", link.display())),
        "{out}"
    );
}

#[test]
fn the_dashboard_can_be_turned_off_with_a_variable() {
    let dir = tempfile::tempdir().unwrap();
    let run = |value: &str| {
        Command::new(env!("CARGO_BIN_EXE_agentplan"))
            .args(["--data-dir", dir.path().to_str().unwrap(), "mcp"])
            .env("AGENTPLAN_NO_DASHBOARD", value)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    for value in ["1", "true", "0", "false", ""] {
        let out = run(value);
        assert!(out.status.success(), "{value:?}: {out:?}");
    }
}
