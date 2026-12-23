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
        let mut child = Command::new(env!("CARGO_BIN_EXE_agentplan"))
            .args(["--data-dir", dir.to_str().unwrap(), "mcp"])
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

#[test]
fn start_refuses_a_port_that_serves_other_data() {
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
        .to_string();
    let start = |i: usize| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_agentplan"));
        c.arg("--data-dir").arg(dirs[i].path());
        c.args(["start", "--no-open", "--port", &port])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        c
    };
    let mut server = start(0).spawn().unwrap();
    let mut line = String::new();
    BufReader::new(server.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let same = start(0).output().unwrap();
    let other = start(1).output().unwrap();
    server.kill().unwrap();
    server.wait().unwrap();
    assert!(line.contains("is running"), "{line}");
    assert!(same.status.success());
    assert!(!other.status.success());
    assert!(String::from_utf8_lossy(&other.stderr).contains("different AgentPlan database"));
}
