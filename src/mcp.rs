//! MCP over stdio: newline-delimited JSON-RPC, tools only. It works on the
//! database directly, so agents can plan whether or not the server is running.

use std::io::{BufRead, Write};

use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};

use crate::{dashboard::Dashboard, model::*, store::Store};

const PROTOCOLS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Upstream results in one claim reply share this many bytes.
const MAX_UPSTREAM: usize = 40_000;

const INSTRUCTIONS: &str = "\
AgentPlan keeps a persistent task graph outside your context window. Use it for work with several steps, parallel workers, or that may outlive this session.

Starting or resuming: call get_ready_tasks with no arguments to list projects. Continue a matching one; otherwise create_project, then create_tasks with dependencies.
Working: claim_task before starting (it returns the task's instructions and the results of the tasks it depends on), do the work, then complete_task with the claim_token. Put what downstream tasks need in result, since that is all they see; list files or URLs in artifacts. Then take the tasks reported as newly_ready.
Only depend on a task if you need its output, so independent tasks can run in parallel. Give each parallel worker its own worker name.
If a task fails, complete it with outcome \"failed\" and an explanation, then use update_plan to retry it or change the remaining plan.
If a task will outlast its lease, call claim_task again with the claim_token to extend it.
If create_project returns a dashboard link, pass it on to the user, who can follow and change the plan there.
If a reply contains next_step, do what it says before ending your turn.";

pub struct Mcp {
    store: Store,
    worker: String,
    workspace: Option<String>,
    /// Shell command that waits for a project, minus the project ID.
    wait_command: String,
    dashboard: Dashboard,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateProject {
    goal: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateTasks {
    project_id: String,
    tasks: Vec<NewTask>,
    #[serde(default)]
    dependencies: Vec<Dependency>,
}

#[derive(Deserialize, Default, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Detail {
    #[default]
    Ready,
    Plan,
    Full,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetReady {
    project_id: Option<String>,
    task_id: Option<String>,
    #[serde(default)]
    detail: Detail,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimTask {
    task_id: String,
    worker: Option<String>,
    lease_seconds: Option<i64>,
    claim_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdatePlan {
    project_id: String,
    changes: Vec<Change>,
}

fn args<T: DeserializeOwned>(v: Value) -> Result<T> {
    serde_json::from_value(v).map_err(|e| Error::Invalid(format!("invalid arguments: {e}")))
}

impl Mcp {
    pub fn new(store: Store, wait_command: String, dashboard: Dashboard) -> Self {
        Self {
            store,
            wait_command,
            dashboard,
            worker: format!("agent-{}", std::process::id()),
            workspace: std::env::current_dir()
                .ok()
                .map(|p| p.display().to_string()),
        }
    }

    pub fn serve(mut self, mut input: impl BufRead, mut output: impl Write) -> std::io::Result<()> {
        let mut raw = Vec::new();
        loop {
            raw.clear();
            if input.read_until(b'\n', &mut raw)? == 0 {
                return Ok(());
            }
            // One bad byte should not end the agent's session.
            let line = String::from_utf8_lossy(&raw);
            if line.trim().is_empty() {
                continue;
            }
            if let Some(reply) = self.handle(&line) {
                writeln!(output, "{reply}")?;
                output.flush()?;
            }
        }
    }

    /// `None` for notifications, which get no reply.
    pub fn handle(&mut self, line: &str) -> Option<Value> {
        let error = |id: Value, code: i64, message: String| {
            Some(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}}))
        };
        let parsed =
            serde_json::from_str(line).or_else(|_| serde_json::from_str(&fix_surrogates(line)));
        let msg: Value = match parsed {
            Ok(v) => v,
            Err(e) => return error(Value::Null, -32700, format!("parse error: {e}")),
        };
        let Some(method) = msg["method"].as_str() else {
            // A response to a request we never send, or not JSON-RPC at all.
            return if msg.get("result").is_some() || msg.get("error").is_some() {
                None
            } else {
                error(Value::Null, -32600, "invalid request".into())
            };
        };
        let id = msg.get("id")?.clone();
        let params = &msg["params"];
        let result = match method {
            "initialize" => {
                if let Some(name) = params["clientInfo"]["name"].as_str() {
                    self.worker = format!("{name}-{}", std::process::id());
                }
                let asked = params["protocolVersion"].as_str().unwrap_or("");
                let version = PROTOCOLS
                    .iter()
                    .find(|v| **v == asked)
                    .unwrap_or(&PROTOCOLS[0]);
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "agentplan", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": INSTRUCTIONS,
                })
            }
            "ping" => json!({}),
            "tools/list" => json!({ "tools": tools() }),
            "tools/call" => {
                let name = params["name"].as_str().unwrap_or("");
                let arguments = match &params["arguments"] {
                    Value::Null => json!({}),
                    v => v.clone(),
                };
                match self.call(name, arguments) {
                    Some(Ok(v)) => json!({"content":[{"type":"text","text":v.to_string()}]}),
                    Some(Err(e)) => {
                        json!({"content":[{"type":"text","text":e.to_string()}],"isError":true})
                    }
                    None => return error(id, -32602, format!("unknown tool {name:?}")),
                }
            }
            _ => return error(id, -32601, format!("method not found: {method}")),
        };
        Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
    }

    fn call(&mut self, name: &str, a: Value) -> Option<Result<Value>> {
        self.dashboard.ensure();
        Some(match name {
            "create_project" => self.create_project(a),
            "create_tasks" => self.create_tasks(a),
            "get_ready_tasks" => self.get_ready_tasks(a),
            "claim_task" => self.claim_task(a),
            "complete_task" => self.complete_task(a),
            "update_plan" => self.update_plan(a),
            _ => return None,
        })
    }

    fn create_project(&mut self, a: Value) -> Result<Value> {
        let a: CreateProject = args(a)?;
        let p = self
            .store
            .create_project(&a.goal, self.workspace.as_deref(), &self.worker)?;
        let mut out = json!({ "project_id": p.id });
        if let Some(url) = self.dashboard.url(&p.id) {
            out["dashboard"] = json!(url);
        }
        Ok(out)
    }

    fn create_tasks(&mut self, a: Value) -> Result<Value> {
        let a: CreateTasks = args(a)?;
        let created =
            self.store
                .create_tasks(&a.project_id, &a.tasks, &a.dependencies, &self.worker)?;
        Ok(json!({
            "created": created.iter().map(|t| json!({"id": t.id, "status": t.status})).collect::<Vec<_>>()
        }))
    }

    fn get_ready_tasks(&mut self, a: Value) -> Result<Value> {
        let a: GetReady = args(a)?;
        if let Some(id) = a.task_id {
            return Ok(json!(self.store.task(&id)?));
        }
        let Some(project_id) = a.project_id else {
            let projects: Vec<Value> = self
                .store
                .projects(Some(50))?
                .iter()
                .map(|p| {
                    json!({"project_id": p.id, "goal": clip(&p.goal, 200), "workspace": p.workspace,
                           "state": p.state, "counts": p.counts})
                })
                .collect();
            return Ok(json!({ "current_workspace": self.workspace, "projects": projects }));
        };
        let plan = self.store.plan(&project_id)?;
        let mut out = self.summary(&plan);
        match a.detail {
            Detail::Ready => {}
            Detail::Plan => out["tasks"] = outline(plan.tasks.iter()),
            Detail::Full => out["tasks"] = json!(plan.tasks),
        }
        Ok(out)
    }

    fn claim_task(&mut self, a: Value) -> Result<Value> {
        let a: ClaimTask = args(a)?;
        let worker = a.worker.as_deref().unwrap_or(&self.worker);
        let renewing = a.claim_token.is_some();
        let c = self.store.claim(
            &a.task_id,
            worker,
            a.lease_seconds,
            a.claim_token.as_deref(),
        )?;
        if renewing {
            // The worker already has the context; don't spend tokens on it again.
            return Ok(
                json!({"task_id": c.task_id, "renewed": true, "lease_seconds": c.lease_seconds}),
            );
        }
        let mut v = json!(c);
        if let Some(o) = v.as_object_mut() {
            o.remove("lease_expires_at");
        }
        if v.get_mut("upstream").is_some_and(fit_upstream) {
            v["upstream_note"] = json!("Results marked truncated were too long to include. If you need the rest, call get_ready_tasks with that task_id.");
        }
        Ok(v)
    }

    fn complete_task(&mut self, mut a: Value) -> Result<Value> {
        let task_id = match a.as_object_mut().and_then(|o| o.remove("task_id")) {
            Some(Value::String(s)) => s,
            _ => return Err(Error::Invalid("task_id is required".into())),
        };
        let done = self.store.complete(&task_id, &args(a)?)?;
        let mut out = json!(done);
        // Not while tasks are merely running: those may be this agent's own.
        if done.project_state == ProjectState::AwaitingApproval {
            if let Some((project_id, _)) = task_id.split_once('.') {
                self.add_wait(&mut out, project_id, "a human approves the next task");
            }
        }
        Ok(out)
    }

    /// Spelled out in the reply because models overlook it in the server instructions.
    fn add_wait(&self, out: &mut Value, project_id: &str, until: &str) {
        out["wait_command"] = json!(format!("{} {project_id}", self.wait_command));
        let place = match self.dashboard.url(project_id) {
            Some(url) => format!("Give the user this link to the dashboard: {url}"),
            None => {
                "The dashboard is not running; the user can open it with `agentplan start`".into()
            }
        };
        out["next_step"] = json!(format!(
            "The plan is not finished; nothing can start until {until}. Unless you are working on a task yourself, \
             run wait_command now with your shell tool as a background command. It exits when there is work, which \
             resumes you, so the user does not have to. Then tell the user what you are waiting for and end your \
             turn. {place}. If you cannot run background commands, ask the user to tell you when to continue."
        ));
    }

    fn summary(&self, plan: &Plan) -> Value {
        let mut out = summary(plan);
        let waiting = matches!(
            plan.project.state,
            ProjectState::Active | ProjectState::AwaitingApproval
        );
        if waiting && plan.project.counts.ready == 0 {
            let until = match plan.project.state {
                ProjectState::AwaitingApproval => "a human approves the next task",
                _ => "a running task finishes",
            };
            self.add_wait(&mut out, &plan.project.id, until);
        }
        out
    }

    fn update_plan(&mut self, a: Value) -> Result<Value> {
        let a: UpdatePlan = args(a)?;
        let (plan, touched) = self
            .store
            .update_plan(&a.project_id, &a.changes, &self.worker)?;
        let mut out = self.summary(&plan);
        out["changed"] = outline(plan.tasks.iter().filter(|t| touched.contains(&t.id)));
        Ok(out)
    }
}

/// JavaScript clients that cut a string inside an emoji send half of a
/// surrogate pair, which is not valid JSON text. Replace such halves with U+FFFD.
fn fix_surrogates(line: &str) -> String {
    let unit = |s: &str| {
        let hex = s.strip_prefix("\\u")?.get(..4)?;
        u16::from_str_radix(hex, 16).ok()
    };
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(i) = rest.find('\\') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let len = match unit(rest) {
            Some(0xD800..=0xDBFF)
                if matches!(rest.get(6..).and_then(unit), Some(0xDC00..=0xDFFF)) =>
            {
                12
            }
            Some(0xD800..=0xDFFF) => {
                out.push_str("\\ufffd");
                rest = &rest[6..];
                continue;
            }
            Some(_) => 6,
            // Any other escape: a backslash and one character.
            None => 1 + rest[1..].chars().next().map_or(0, char::len_utf8),
        };
        out.push_str(&rest[..len]);
        rest = &rest[len..];
    }
    out + rest
}

fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

/// Shortens the longest results until all of them fit. Returns whether it had to.
fn fit_upstream(upstream: &mut Value) -> bool {
    let Some(list) = upstream.as_array_mut() else {
        return false;
    };
    list.sort_by_key(|u| u["result"].as_str().map_or(0, str::len));
    let (mut left, mut count, mut cut) = (MAX_UPSTREAM, list.len(), false);
    for u in list.iter_mut() {
        let share = left / count;
        count -= 1;
        let Some(result) = u["result"].as_str() else {
            continue;
        };
        let end = result.floor_char_boundary(share);
        left -= end;
        if end < result.len() {
            u["result"] = json!(result[..end]);
            u["truncated"] = json!(true);
            cut = true;
        }
    }
    list.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    cut
}

fn outline<'a>(tasks: impl Iterator<Item = &'a Task>) -> Value {
    tasks
        .map(|t| {
            let mut v = json!({"id": t.id, "title": t.title, "status": t.status});
            if !t.depends_on.is_empty() {
                v["depends_on"] = json!(t.depends_on);
            }
            v
        })
        .collect()
}

fn summary(plan: &Plan) -> Value {
    let pick = |status: Status| plan.tasks.iter().filter(move |t| t.status == status);
    let now = crate::store::now_ms();
    let mut out = json!({
        "state": plan.project.state,
        "counts": plan.project.counts,
        "ready": pick(Status::Ready).map(|t| json!({"id": t.id, "title": t.title})).collect::<Vec<_>>(),
    });
    let running: Vec<Value> = pick(Status::Running)
        .map(|t| {
            json!({"id": t.id, "title": t.title, "worker": t.assignee,
                   "lease_expires_in_seconds": (t.lease_expires_at.unwrap_or(now) - now).max(0) / 1000})
        })
        .collect();
    let failed: Vec<Value> = pick(Status::Failed)
        .map(|t| json!({"id": t.id, "title": t.title, "error": t.result.as_deref().map(|r| clip(r, 1000))}))
        .collect();
    let approval: Vec<Value> = pick(Status::Pending)
        .filter(|t| t.requires_approval && t.approved_at.is_none())
        .map(|t| json!({"id": t.id, "title": t.title}))
        .collect();
    for (key, list) in [
        ("running", running),
        ("failed", failed),
        ("needs_human_approval", approval),
    ] {
        if !list.is_empty() {
            out[key] = json!(list);
        }
    }
    out
}

fn tools() -> Value {
    let text = |d: &str| json!({"type":"string","description":d});
    let refs = |d: &str| json!({"type":"array","items":{"type":"string"},"description":d});
    let object = |required: &[&str], properties: Value| json!({"type":"object","properties":properties,"required":required,"additionalProperties":false});
    let gate = json!({"type":"boolean","description":"Hold the task until a human approves it in the dashboard. Use for irreversible or sensitive steps."});
    let key = text("Short readable identifier unique in the project, e.g. \"api-schema\". Letters, digits, - and _. Generated if omitted.");
    let dependency = object(
        &["task", "depends_on"],
        json!({"task": text("Task that waits"), "depends_on": text("Task that must complete first")}),
    );
    json!([
        {
            "name": "create_project",
            "description": "Start a persistent plan for an objective. Returns project_id and, if the dashboard is running, a link to it. Check get_ready_tasks first in case one already exists.",
            "inputSchema": object(&["goal"], json!({"goal": text("The objective, with any constraints every worker should know. Shown to whoever claims a task.")})),
        },
        {
            "name": "create_tasks",
            "description": "Add tasks and dependencies to a project, all or nothing. Tasks may reference each other by key in any order. Cycles are rejected. Returns full task IDs (<project_id>.<key>).",
            "inputSchema": object(&["project_id", "tasks"], json!({
                "project_id": text("Project ID"),
                "tasks": {"type":"array","items": object(&["title"], json!({
                    "key": key,
                    "title": text("Short summary"),
                    "description": text("Self-contained instructions and acceptance criteria for a worker who has not seen this conversation"),
                    "depends_on": refs("Keys or IDs of tasks whose output this one needs"),
                    "requires_approval": gate,
                }))},
                "dependencies": {"type":"array","items": dependency,"description":"Extra edges, as an alternative to depends_on"},
            })),
            "annotations": {"destructiveHint": false},
        },
        {
            "name": "get_ready_tasks",
            "description": "List tasks that can start now, plus running, failed and approval-gated ones. Without project_id, lists projects so you can resume earlier work.",
            "inputSchema": object(&[], json!({
                "project_id": text("Project ID. Omit to list projects."),
                "task_id": text("Return just this task, with its full description and result"),
                "detail": {"type":"string","enum":["ready","plan","full"],"description":"ready (default): actionable tasks only. plan: also an outline of every task. full: also every description and result; can be large."},
            })),
            "annotations": {"readOnlyHint": true},
        },
        {
            "name": "claim_task",
            "description": "Atomically take a ready task. Returns its instructions, upstream results and a claim_token needed to complete it. Fails if another worker has it. To extend a lease, call again with claim_token.",
            "inputSchema": object(&["task_id"], json!({
                "task_id": text("Full task ID"),
                "worker": text("Name shown in the dashboard. Set a distinct one per parallel worker."),
                "lease_seconds": {"type":"integer","minimum":10,"maximum":86400,"description":"How long from now until the task returns to the queue if not completed or renewed. Default 1800. Extending never shortens the lease."},
                "claim_token": text("Only when extending a claim you already hold"),
            })),
            "annotations": {"destructiveHint": false},
        },
        {
            "name": "complete_task",
            "description": "Record the outcome of a task you claimed. Returns newly_ready tasks.",
            "inputSchema": object(&["task_id", "claim_token", "result"], json!({
                "task_id": text("Full task ID"),
                "claim_token": text("Token from claim_task"),
                "outcome": {"type":"string","enum":["completed","failed"],"description":"Default completed"},
                "result": text("Concise output for downstream tasks, or what went wrong and what was tried if failed"),
                "artifacts": refs("File paths or URLs produced"),
            })),
            "annotations": {"destructiveHint": false, "idempotentHint": true},
        },
        {
            "name": "update_plan",
            "description": "Revise a plan, all or nothing. Running and completed tasks cannot be edited or removed. Returns the changed tasks and what can start now. Ops:\n\
                add_task: title, key?, description?, depends_on?, requires_approval?\n\
                update_task: task_id, then any of title, description, depends_on (replaces the list), requires_approval\n\
                add_dependency / remove_dependency: task, depends_on\n\
                remove_task: task_id (rewire tasks that depend on it in the same call)\n\
                retry_task: task_id (failed tasks only; a gated task needs approval again)\n\
                release_task: task_id, claim_token (give up a claim without failing it)",
            "inputSchema": object(&["project_id", "changes"], json!({
                "project_id": text("Project ID"),
                "changes": {"type":"array","minItems":1,"items": {
                    "type":"object",
                    "required":["op"],
                    "additionalProperties": false,
                    "properties": {
                        "op": {"type":"string","enum":["add_task","update_task","add_dependency","remove_dependency","remove_task","retry_task","release_task"]},
                        "task_id": text("Task to change"),
                        "key": text("add_task: identifier"),
                        "title": text("add_task, update_task"),
                        "description": text("add_task, update_task"),
                        "depends_on": {"description":"add_task, update_task: array of keys or IDs. add_dependency, remove_dependency: a single key or ID.","anyOf":[{"type":"array","items":{"type":"string"}},{"type":"string"}]},
                        "requires_approval": {"type":"boolean","description":"add_task, update_task"},
                        "task": text("add_dependency, remove_dependency: the task that waits"),
                        "claim_token": text("release_task"),
                    }
                }},
            })),
        },
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unpaired_surrogates_are_replaced() {
        for (from, to) in [
            (r#""cut \ud83d""#, "cut \u{fffd}"),
            (r#""\ude00 \ud83d\ude00 \u00e9 é\n""#, "\u{fffd} 😀 é é\n"),
            (r#""\\ud83d \ud83d\ud83d\ude00""#, "\\ud83d \u{fffd}😀"),
        ] {
            assert_eq!(
                serde_json::from_str::<String>(&fix_surrogates(from)).unwrap(),
                to
            );
        }
        fix_surrogates("\\");
        fix_surrogates("\\u12é");
    }

    #[test]
    fn replies_stay_small_but_nothing_is_lost() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = Mcp::new(
            Store::open(&dir.path().join("t.db")).unwrap(),
            String::new(),
            Dashboard::new(dir.path().join("t.db"), false),
        );
        let mut call = |name: &str, a: Value| m.call(name, a).unwrap().unwrap();
        let p = call("create_project", json!({"goal":"g"}))["project_id"].clone();
        let id = |k: &str| format!("{}.{k}", p.as_str().unwrap());
        call(
            "create_tasks",
            json!({"project_id":p,"tasks":[
                {"key":"a","title":"A"},{"key":"b","title":"B"},{"key":"c","title":"C"},
                {"key":"d","title":"D","depends_on":["a","b","c"]}]}),
        );
        let long = "é".repeat(60_000);
        for (key, result) in [("a", long.as_str()), ("b", "short"), ("c", long.as_str())] {
            let c = call("claim_task", json!({"task_id":id(key)}));
            assert!(c.get("upstream").is_none() && c.get("upstream_note").is_none());
            call(
                "complete_task",
                json!({"task_id":id(key),"claim_token":c["claim_token"],"result":result}),
            );
        }
        let edited = call(
            "update_plan",
            json!({"project_id":p,"changes":[
                {"op":"update_task","task_id":"d","title":"D2"},{"op":"add_task","title":"E"}]}),
        );
        let changed: Vec<_> = edited["changed"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["title"].as_str().unwrap())
            .collect();
        assert_eq!(changed, ["D2", "E"]);
        assert!(edited.get("tasks").is_none());

        let c = call("claim_task", json!({"task_id":id("d")}));
        let up = c["upstream"].as_array().unwrap();
        let len = |i: usize| up[i]["result"].as_str().unwrap().len();
        assert!(len(0) + len(1) + len(2) <= MAX_UPSTREAM && len(0) > MAX_UPSTREAM / 3);
        assert_eq!(up[1]["result"], "short");
        assert_eq!(
            (up[0].get("truncated"), up[1].get("truncated")),
            (Some(&json!(true)), None)
        );
        assert!(c["upstream_note"].is_string());
        let full = call("get_ready_tasks", json!({"task_id":id("a")}));
        assert_eq!(full["result"], json!(long));
    }

    /// The names serde lists after "expected" when it rejects a field or variant.
    fn expected(error: &str) -> Vec<String> {
        let list = error.split_once("expected").unwrap().1;
        let mut names: Vec<String> = list.split('`').skip(1).step_by(2).map(Into::into).collect();
        names.sort();
        names
    }

    fn keys(properties: &Value) -> Vec<String> {
        let mut keys: Vec<String> = properties.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    }

    #[test]
    fn schemas_match_the_accepted_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = Mcp::new(
            Store::open(&dir.path().join("t.db")).unwrap(),
            String::new(),
            Dashboard::new(dir.path().join("t.db"), false),
        );
        let tools = tools();
        let tool = |name: &str| {
            let all = tools.as_array().unwrap();
            &all.iter().find(|t| t["name"] == name).unwrap()["inputSchema"]["properties"]
        };
        for t in tools.as_array().unwrap() {
            let name = t["name"].as_str().unwrap();
            let mut a = json!({"zzz":1});
            if name == "complete_task" {
                a["task_id"] = json!("p.a");
            }
            let mut accepted = expected(&m.call(name, a).unwrap().unwrap_err().to_string());
            if name == "complete_task" {
                accepted.push("task_id".into());
                accepted.sort();
            }
            assert_eq!(keys(&t["inputSchema"]["properties"]), accepted, "{name}");
        }
        let error = |r: serde_json::Result<Change>| expected(&r.unwrap_err().to_string());
        let change = &tool("update_plan")["changes"]["items"]["properties"];
        let mut ops: Vec<String> = serde_json::from_value(change["op"]["enum"].clone()).unwrap();
        let mut fields = vec!["op".to_string()];
        for op in &ops {
            fields.extend(error(serde_json::from_value(json!({"op":op,"zzz":1}))));
        }
        fields.sort();
        fields.dedup();
        assert_eq!(keys(change), fields);
        ops.sort();
        assert_eq!(error(serde_json::from_value(json!({"op":"zzz"}))), ops);
        let task = serde_json::from_value::<NewTask>(json!({"zzz":1})).unwrap_err();
        assert_eq!(
            keys(&tool("create_tasks")["tasks"]["items"]["properties"]),
            expected(&task.to_string())
        );
    }
}
