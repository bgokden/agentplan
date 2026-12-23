//! The task graph and its rules. Every process (server, each `agentplan mcp`)
//! opens the same SQLite file, and every mutation runs in one IMMEDIATE
//! transaction, so SQLite's write lock is what makes claims atomic.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use petgraph::{algo::kosaraju_scc, graph::DiGraph};
use rusqlite::{
    params, Connection, ErrorCode, OptionalExtension, Row, Transaction, TransactionBehavior,
};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::model::*;

pub const DEFAULT_LEASE_SECS: i64 = 30 * 60;
const LEASE_RANGE: std::ops::RangeInclusive<i64> = 10..=24 * 60 * 60;
const MAX_TITLE: usize = 300;
const MAX_TEXT: usize = 200_000;
const MAX_ARTIFACTS: usize = 20_000;
const MAX_PATH: usize = 4096;
const SCHEMA_VERSION: i64 = 1;

const SCHEMA: &str = "
CREATE TABLE projects (
  id TEXT PRIMARY KEY,
  goal TEXT NOT NULL,
  workspace TEXT,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);
CREATE TABLE tasks (
  id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL REFERENCES projects(id),
  seq INTEGER NOT NULL,
  title TEXT NOT NULL,
  description TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('pending','ready','running','completed','failed')),
  requires_approval INTEGER NOT NULL DEFAULT 0,
  approved_at INTEGER,
  assignee TEXT,
  claim_token TEXT,
  lease_expires_at INTEGER,
  attempts INTEGER NOT NULL DEFAULT 0,
  result TEXT,
  artifacts TEXT NOT NULL DEFAULT '[]',
  created_at INTEGER NOT NULL,
  started_at INTEGER,
  finished_at INTEGER
);
CREATE INDEX tasks_project ON tasks(project_id, seq);
CREATE INDEX tasks_lease ON tasks(lease_expires_at) WHERE status = 'running';
CREATE TABLE deps (
  task_id TEXT NOT NULL,
  depends_on TEXT NOT NULL,
  PRIMARY KEY (task_id, depends_on)
) WITHOUT ROWID;
CREATE INDEX deps_reverse ON deps(depends_on);
CREATE TABLE events (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  project_id TEXT NOT NULL,
  task_id TEXT,
  kind TEXT NOT NULL,
  actor TEXT NOT NULL,
  data TEXT NOT NULL,
  at INTEGER NOT NULL
);
CREATE INDEX events_project ON events(project_id, id);
";

pub struct Store {
    conn: Connection,
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn invalid<T>(msg: impl Into<String>) -> Result<T> {
    Err(Error::Invalid(msg.into()))
}

fn conflict<T>(msg: impl Into<String>) -> Result<T> {
    Err(Error::Conflict(msg.into()))
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        keep_private(path);
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(10))?;
        enable_wal(&conn)?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        // Overwrite deleted content instead of leaving it in free pages.
        conn.pragma_update(None, "secure_delete", "ON")?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version == 0 {
            tx.execute_batch(SCHEMA)?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        } else if version != SCHEMA_VERSION {
            return invalid(format!(
                "database schema is version {version}, but this agentplan supports version {SCHEMA_VERSION}; upgrade agentplan"
            ));
        }
        tx.commit()?;
        Ok(Self { conn })
    }

    fn write<T>(&mut self, f: impl FnOnce(&Transaction) -> Result<T>) -> Result<T> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        expire_leases(&tx)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// A consistent snapshot, after returning any expired claims to the queue.
    fn read<T>(&mut self, f: impl FnOnce(&Transaction) -> Result<T>) -> Result<T> {
        self.sweep()?;
        let tx = self.conn.transaction()?;
        f(&tx)
    }

    /// Requeue tasks whose lease ran out. Only takes the write lock if needed.
    pub fn sweep(&mut self) -> Result<()> {
        let expired: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE status='running' AND lease_expires_at<=?1)",
            [now_ms()],
            |r| r.get(0),
        )?;
        if expired {
            self.write(|_| Ok(()))?;
        }
        Ok(())
    }

    pub fn create_project(
        &mut self,
        goal: &str,
        workspace: Option<&str>,
        actor: &str,
    ) -> Result<Project> {
        let goal = goal.trim();
        check_text("goal", goal, MAX_TEXT)?;
        if goal.is_empty() {
            return invalid("goal must not be empty");
        }
        check_text("workspace", workspace.unwrap_or(""), MAX_PATH)?;
        self.write(|tx| {
            let id = format!("p{}", &Uuid::new_v4().simple().to_string()[..8]);
            let now = now_ms();
            tx.execute(
                "INSERT INTO projects VALUES (?1,?2,?3,?4,?4)",
                params![id, goal, workspace, now],
            )?;
            log(
                tx,
                &id,
                None,
                "project_created",
                actor,
                json!({ "goal": goal }),
            )?;
            project(tx, &id)
        })
    }

    /// Permanently removes a project with its tasks, results and history. Only
    /// an event with its ID remains, so that open dashboards notice.
    pub fn delete_project(&mut self, project_id: &str, actor: &str) -> Result<()> {
        self.write(|tx| {
            project(tx, project_id)?;
            erase_project(tx, project_id, actor)
        })?;
        self.empty_wal();
        Ok(())
    }

    /// Deleted content also lives in the write-ahead log until that is reset.
    /// Best effort: the deletion itself has already been committed.
    fn empty_wal(&self) {
        let _ = self
            .conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
    }

    /// Deletes projects nobody has changed for `age`, unless a task is running.
    /// Viewing a project does not count as a change.
    pub fn delete_untouched(&mut self, age: Duration) -> Result<usize> {
        let before = now_ms() - age.as_millis() as i64;
        let mut deleted = 0;
        // One transaction each, so that agents are not kept waiting for all of them.
        while self.write(|tx| {
            let id: Option<String> = tx
                .query_row(
                    "SELECT id FROM projects p WHERE updated_at<?1 AND NOT EXISTS
                     (SELECT 1 FROM tasks WHERE project_id=p.id AND status='running') LIMIT 1",
                    [before],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(id) = &id {
                erase_project(tx, id, "agentplan")?;
            }
            Ok(id.is_some())
        })? {
            deleted += 1;
        }
        if deleted > 0 {
            self.empty_wal();
        }
        Ok(deleted)
    }

    /// Most recently changed first.
    pub fn projects(&mut self, limit: Option<u32>) -> Result<Vec<Project>> {
        self.read(|tx| {
            let ids: Vec<String> = tx
                .prepare("SELECT id FROM projects ORDER BY updated_at DESC, id LIMIT ?1")?
                // SQLite takes a negative limit as none.
                .query_map([limit.map_or(-1, i64::from)], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            ids.iter().map(|id| project(tx, id)).collect()
        })
    }

    pub fn plan(&mut self, project_id: &str) -> Result<Plan> {
        self.read(|tx| {
            Ok(Plan {
                project: project(tx, project_id)?,
                tasks: tasks(tx, project_id)?,
            })
        })
    }

    pub fn task(&mut self, task_id: &str) -> Result<Task> {
        self.read(|tx| task(tx, task_id))
    }

    /// Returns the new task IDs in the order given.
    pub fn create_tasks(
        &mut self,
        project_id: &str,
        new: &[NewTask],
        dependencies: &[Dependency],
        actor: &str,
    ) -> Result<Vec<Task>> {
        if new.is_empty() && dependencies.is_empty() {
            return invalid("provide at least one task");
        }
        self.write(|tx| {
            project(tx, project_id)?;
            let mut ids = Vec::new();
            for t in new {
                ids.push(add_task(tx, project_id, t, actor)?);
            }
            for d in dependencies {
                add_dependency(tx, project_id, d, actor)?;
            }
            finish_edit(tx, project_id)?;
            ids.iter().map(|id| task(tx, id)).collect()
        })
    }

    /// Applies all changes, or none of them. Also returns the IDs of the tasks
    /// that the changes were about.
    pub fn update_plan(
        &mut self,
        project_id: &str,
        changes: &[Change],
        actor: &str,
    ) -> Result<(Plan, HashSet<String>)> {
        if changes.is_empty() {
            return invalid("provide at least one change");
        }
        self.write(|tx| {
            project(tx, project_id)?;
            let mut touched = HashSet::new();
            for (i, change) in changes.iter().enumerate() {
                let id = apply(tx, project_id, change, actor).map_err(|e| match e {
                    Error::Invalid(m) => Error::Invalid(format!("change {i}: {m}")),
                    Error::NotFound(m) => Error::NotFound(format!("change {i}: {m}")),
                    Error::Conflict(m) => Error::Conflict(format!("change {i}: {m}")),
                    e => e,
                })?;
                touched.insert(id);
            }
            finish_edit(tx, project_id)?;
            let plan = Plan {
                project: project(tx, project_id)?,
                tasks: tasks(tx, project_id)?,
            };
            Ok((plan, touched))
        })
    }

    /// Claims a ready task, or extends the lease if `token` is the current claim.
    /// Extending never makes it expire sooner.
    pub fn claim(
        &mut self,
        task_id: &str,
        worker: &str,
        lease_secs: Option<i64>,
        token: Option<&str>,
    ) -> Result<Claim> {
        let lease_secs = lease_secs.unwrap_or(DEFAULT_LEASE_SECS);
        if !LEASE_RANGE.contains(&lease_secs) {
            return invalid(format!(
                "lease_seconds must be between {} and {}",
                LEASE_RANGE.start(),
                LEASE_RANGE.end()
            ));
        }
        let worker = worker.trim();
        if worker.is_empty() {
            return invalid("worker must not be empty");
        }
        check_text("worker", worker, MAX_TITLE)?;
        self.write(|tx| {
            let t = task(tx, task_id)?;
            let current = claim_token(tx, task_id)?;
            let renewing = match token {
                Some(token) => {
                    if current.as_deref() != Some(token) {
                        return conflict(format!("claim_token is no longer valid for {task_id}; stop working on it"));
                    }
                    true
                }
                None => false,
            };
            match t.status {
                Status::Ready => {}
                Status::Running if renewing => {}
                Status::Running => {
                    return conflict(format!(
                        "{task_id} is already claimed by {} (lease expires in {}s unless renewed); pick another ready task",
                        t.assignee.as_deref().unwrap_or("another worker"),
                        (t.lease_expires_at.unwrap_or(0) - now_ms()).max(0) / 1000
                    ))
                }
                Status::Pending => {
                    let unmet: Vec<String> = unmet_dependencies(tx, task_id)?;
                    return conflict(if unmet.is_empty() {
                        format!("{task_id} is waiting for human approval in the dashboard")
                    } else {
                        format!("{task_id} is not ready; waiting for {}", unmet.join(", "))
                    });
                }
                Status::Completed => return conflict(format!("{task_id} is already completed")),
                Status::Failed => {
                    return conflict(format!("{task_id} failed; use the retry_task change first"))
                }
            }
            let now = now_ms();
            let expires = (now + lease_secs * 1000).max(t.lease_expires_at.unwrap_or(0));
            let token = match (renewing, current) {
                (true, Some(token)) => {
                    tx.execute(
                        "UPDATE tasks SET status='running', lease_expires_at=?2 WHERE id=?1",
                        params![task_id, expires],
                    )?;
                    log(tx, &t.project_id, Some(task_id), "lease_renewed", worker, json!({ "lease_expires_at": expires }))?;
                    token
                }
                _ => {
                    let token = Uuid::new_v4().simple().to_string();
                    tx.execute(
                        "UPDATE tasks SET status='running', assignee=?2, claim_token=?3, lease_expires_at=?4,
                         started_at=?5, attempts=attempts+1 WHERE id=?1",
                        params![task_id, worker, token, expires, now],
                    )?;
                    log(tx, &t.project_id, Some(task_id), "task_claimed", worker, json!({ "attempt": t.attempts + 1 }))?;
                    token
                }
            };
            touch(tx, &t.project_id)?;
            let upstream = t
                .depends_on
                .iter()
                .map(|id| {
                    let u = task(tx, id)?;
                    Ok(Upstream { id: u.id, title: u.title, result: u.result, artifacts: u.artifacts })
                })
                .collect::<Result<_>>()?;
            Ok(Claim {
                task_id: t.id,
                claim_token: token,
                lease_expires_at: expires,
                lease_seconds: (expires - now) / 1000,
                goal: project(tx, &t.project_id)?.goal,
                title: t.title,
                description: t.description,
                attempt: if renewing { t.attempts } else { t.attempts + 1 },
                previous_failure: t.result,
                upstream,
            })
        })
    }

    /// Records the outcome of a claimed task. Safe to repeat. A worker whose
    /// lease expired may still finish, provided nobody has reclaimed the task.
    pub fn complete(&mut self, task_id: &str, c: &Completion) -> Result<Completed> {
        check_text("result", &c.result, MAX_TEXT)?;
        let artifacts = json!(c.artifacts).to_string();
        check_text("artifacts", &artifacts, MAX_ARTIFACTS)?;
        self.write(|tx| {
            let t = task(tx, task_id)?;
            if claim_token(tx, task_id)?.as_deref() != Some(c.claim_token.as_str()) {
                return conflict(format!(
                    "claim_token is not the current claim on {task_id}; the task was released, edited or claimed by another worker"
                ));
            }
            let status = c.outcome.status();
            let mut newly_ready = Vec::new();
            match t.status {
                Status::Running | Status::Ready => {
                    tx.execute(
                        "UPDATE tasks SET status=?2, result=?3, artifacts=?4, finished_at=?5, lease_expires_at=NULL WHERE id=?1",
                        params![task_id, status.as_str(), c.result, artifacts, now_ms()],
                    )?;
                    log(
                        tx,
                        &t.project_id,
                        Some(task_id),
                        &format!("task_{}", status.as_str()),
                        t.assignee.as_deref().unwrap_or("agent"),
                        json!({ "attempt": t.attempts, "result": c.result, "artifacts": c.artifacts }),
                    )?;
                    newly_ready = refresh_ready(tx, &t.project_id)?;
                    touch(tx, &t.project_id)?;
                }
                s if s == status => {
                    if t.result.as_deref() != Some(c.result.as_str()) || t.artifacts != c.artifacts {
                        return conflict(format!(
                            "{task_id} is already {} with a different result, which was kept",
                            s.as_str()
                        ));
                    }
                }
                s => return conflict(format!("{task_id} is already {}", s.as_str())),
            }
            let p = project(tx, &t.project_id)?;
            Ok(Completed {
                task_id: t.id,
                status,
                newly_ready,
                project_state: p.state,
                counts: p.counts,
            })
        })
    }

    /// `seen` is the task as the human saw it. If it has been edited since, the
    /// approval is refused, because it was meant for something else.
    pub fn approve(&mut self, task_id: &str, seen: Option<&Seen>, actor: &str) -> Result<Task> {
        self.write(|tx| {
            let t = task(tx, task_id)?;
            if seen.is_some_and(|s| {
                s.title != t.title || s.description != t.description || s.depends_on != t.depends_on
            }) {
                return conflict(format!(
                    "{task_id} was edited after you opened it; review the new version, then approve it"
                ));
            }
            if !t.requires_approval {
                return conflict(format!("{task_id} does not require approval"));
            }
            if t.approved_at.is_none() {
                tx.execute(
                    "UPDATE tasks SET approved_at=?2 WHERE id=?1",
                    params![task_id, now_ms()],
                )?;
                log(
                    tx,
                    &t.project_id,
                    Some(task_id),
                    "task_approved",
                    actor,
                    json!({}),
                )?;
                refresh_ready(tx, &t.project_id)?;
                touch(tx, &t.project_id)?;
            }
            task(tx, task_id)
        })
    }

    /// Takes a running task away from its worker without needing the claim token.
    pub fn force_release(&mut self, task_id: &str, actor: &str) -> Result<Task> {
        self.write(|tx| {
            release(tx, &task(tx, task_id)?, actor)?;
            task(tx, task_id)
        })
    }

    /// Newest first.
    pub fn events(
        &mut self,
        project_id: &str,
        task_id: Option<&str>,
        before: Option<i64>,
        limit: i64,
    ) -> Result<Vec<Event>> {
        self.read(|tx| {
            project(tx, project_id)?;
            Ok(tx
                .prepare(
                    "SELECT * FROM events WHERE project_id=?1 AND id<?2 AND (?4 IS NULL OR task_id=?4)
                     ORDER BY id DESC LIMIT ?3",
                )?
                .query_map(
                    params![project_id, before.unwrap_or(i64::MAX), limit.clamp(1, 500), task_id],
                    event_row,
                )?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Oldest first, across all projects. Feeds the live stream.
    pub fn events_after(&self, id: i64) -> Result<Vec<Event>> {
        Ok(self
            .conn
            .prepare_cached("SELECT * FROM events WHERE id>?1 ORDER BY id LIMIT 500")?
            .query_map([id], event_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn last_event_id(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("SELECT coalesce(max(id),0) FROM events", [], |r| r.get(0))?)
    }
}

/// Switching to WAL needs an exclusive lock and ignores busy_timeout, so
/// several processes opening a new database together have to retry.
fn enable_wal(conn: &Connection) -> Result<()> {
    let mut tries = 0;
    loop {
        match conn.pragma_update(None, "journal_mode", "WAL") {
            Err(e) if e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) && tries < 200 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(25));
            }
            other => return Ok(other?),
        }
    }
}

/// Plans can hold private material, so only the owner may read the files.
/// SQLite gives the WAL and shared memory files the permissions of the database.
#[cfg(unix)]
fn keep_private(path: &Path) {
    use std::{
        fs,
        os::unix::fs::{OpenOptionsExt, PermissionsExt},
        sync::Mutex,
    };
    // Closing any handle to the file drops the locks that SQLite connections in
    // this process hold on it, so no other thread may connect in between.
    static CREATING: Mutex<()> = Mutex::new(());
    let _guard = CREATING.lock().unwrap_or_else(|e| e.into_inner());
    // Best effort: if the file is unusable, SQLite gives the better error.
    let _ = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path);
    for suffix in ["", "-wal", "-shm"] {
        let mut file = path.as_os_str().to_owned();
        file.push(suffix);
        if let Ok(m) = fs::metadata(&file) {
            let mode = m.permissions().mode();
            if mode & 0o077 != 0 {
                let _ = fs::set_permissions(&file, fs::Permissions::from_mode(mode & 0o700));
            }
        }
    }
}

#[cfg(not(unix))]
fn keep_private(_: &Path) {}

fn check_text(name: &str, s: &str, max: usize) -> Result<()> {
    if s.len() > max {
        return invalid(format!(
            "{name} is {} bytes; the limit is {max}. Store large output in a file and list it in artifacts",
            s.len()
        ));
    }
    Ok(())
}

fn log(
    tx: &Transaction,
    project_id: &str,
    task_id: Option<&str>,
    kind: &str,
    actor: &str,
    data: Value,
) -> Result<()> {
    check_text("actor", actor, MAX_TITLE)?;
    tx.prepare_cached(
        "INSERT INTO events (project_id,task_id,kind,actor,data,at) VALUES (?1,?2,?3,?4,?5,?6)",
    )?
    .execute(params![
        project_id,
        task_id,
        kind,
        actor,
        data.to_string(),
        now_ms()
    ])?;
    Ok(())
}

fn erase_project(tx: &Transaction, project_id: &str, actor: &str) -> Result<()> {
    tx.execute(
        "DELETE FROM deps WHERE task_id IN (SELECT id FROM tasks WHERE project_id=?1)",
        [project_id],
    )?;
    tx.execute("DELETE FROM tasks WHERE project_id=?1", [project_id])?;
    tx.execute("DELETE FROM events WHERE project_id=?1", [project_id])?;
    tx.execute("DELETE FROM projects WHERE id=?1", [project_id])?;
    log(tx, project_id, None, "project_deleted", actor, json!({}))
}

fn touch(tx: &Transaction, project_id: &str) -> Result<()> {
    tx.execute(
        "UPDATE projects SET updated_at=?2 WHERE id=?1",
        params![project_id, now_ms()],
    )?;
    Ok(())
}

fn event_row(r: &Row) -> rusqlite::Result<Event> {
    Ok(Event {
        id: r.get("id")?,
        project_id: r.get("project_id")?,
        task_id: r.get("task_id")?,
        kind: r.get("kind")?,
        actor: r.get("actor")?,
        data: serde_json::from_str(&r.get::<_, String>("data")?).unwrap_or(Value::Null),
        at: r.get("at")?,
    })
}

fn task_row(r: &Row) -> rusqlite::Result<Task> {
    Ok(Task {
        id: r.get("id")?,
        project_id: r.get("project_id")?,
        title: r.get("title")?,
        description: r.get("description")?,
        status: Status::parse(&r.get::<_, String>("status")?).unwrap_or(Status::Pending),
        depends_on: Vec::new(),
        requires_approval: r.get("requires_approval")?,
        approved_at: r.get("approved_at")?,
        assignee: r.get("assignee")?,
        lease_expires_at: r.get("lease_expires_at")?,
        attempts: r.get("attempts")?,
        result: r.get("result")?,
        artifacts: serde_json::from_str(&r.get::<_, String>("artifacts")?).unwrap_or_default(),
        created_at: r.get("created_at")?,
        started_at: r.get("started_at")?,
        finished_at: r.get("finished_at")?,
    })
}

fn task(tx: &Transaction, id: &str) -> Result<Task> {
    let mut t = tx
        .prepare_cached("SELECT * FROM tasks WHERE id=?1")?
        .query_row([id], task_row)
        .optional()?
        .ok_or_else(|| {
            Error::NotFound(format!(
                "no task {id}; task IDs look like <project_id>.<key>"
            ))
        })?;
    t.depends_on = tx
        .prepare_cached("SELECT depends_on FROM deps WHERE task_id=?1 ORDER BY depends_on")?
        .query_map([id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(t)
}

fn edges(tx: &Transaction, project_id: &str) -> Result<Vec<(String, String)>> {
    Ok(tx
        .prepare_cached(
            "SELECT d.task_id, d.depends_on FROM deps d JOIN tasks t ON t.id=d.task_id
             WHERE t.project_id=?1 ORDER BY d.task_id, d.depends_on",
        )?
        .query_map([project_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

fn tasks(tx: &Transaction, project_id: &str) -> Result<Vec<Task>> {
    let mut deps: HashMap<String, Vec<String>> = HashMap::new();
    for (t, d) in edges(tx, project_id)? {
        deps.entry(t).or_default().push(d);
    }
    let mut out: Vec<Task> = tx
        .prepare_cached("SELECT * FROM tasks WHERE project_id=?1 ORDER BY seq")?
        .query_map([project_id], task_row)?
        .collect::<rusqlite::Result<_>>()?;
    for t in &mut out {
        t.depends_on = deps.remove(&t.id).unwrap_or_default();
    }
    Ok(out)
}

fn claim_token(tx: &Transaction, id: &str) -> Result<Option<String>> {
    Ok(
        tx.query_row("SELECT claim_token FROM tasks WHERE id=?1", [id], |r| {
            r.get(0)
        })?,
    )
}

const UNMET: &str = "SELECT d.depends_on FROM deps d JOIN tasks u ON u.id=d.depends_on
                     WHERE d.task_id=tasks.id AND u.status<>'completed'";

fn unmet_dependencies(tx: &Transaction, id: &str) -> Result<Vec<String>> {
    Ok(tx
        .prepare_cached(
            "SELECT d.depends_on FROM deps d JOIN tasks u ON u.id=d.depends_on
             WHERE d.task_id=?1 AND u.status<>'completed' ORDER BY 1",
        )?
        .query_map([id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

fn project(tx: &Transaction, id: &str) -> Result<Project> {
    let mut p = tx
        .prepare_cached("SELECT * FROM projects WHERE id=?1")?
        .query_row([id], |r| {
            Ok(Project {
                id: r.get("id")?,
                goal: r.get("goal")?,
                workspace: r.get("workspace")?,
                state: ProjectState::Empty,
                counts: Counts::default(),
                created_at: r.get("created_at")?,
                updated_at: r.get("updated_at")?,
            })
        })
        .optional()?
        .ok_or_else(|| Error::NotFound(format!("no project {id}")))?;
    let mut stmt = tx.prepare_cached(&format!(
        "SELECT status, count(*), sum(status='pending' AND requires_approval AND approved_at IS NULL
         AND NOT EXISTS({UNMET})) FROM tasks WHERE project_id=?1 GROUP BY status"
    ))?;
    let mut rows = stmt.query([id])?;
    let mut awaiting = 0i64;
    while let Some(r) = rows.next()? {
        let n: i64 = r.get(1)?;
        awaiting += r.get::<_, i64>(2)?;
        match r.get::<_, String>(0)?.as_str() {
            "pending" => p.counts.pending = n,
            "ready" => p.counts.ready = n,
            "running" => p.counts.running = n,
            "completed" => p.counts.completed = n,
            _ => p.counts.failed = n,
        }
    }
    let c = &p.counts;
    p.state = if c.ready + c.running > 0 {
        ProjectState::Active
    } else if awaiting > 0 {
        ProjectState::AwaitingApproval
    } else if c.pending + c.failed > 0 {
        ProjectState::Blocked
    } else if c.completed > 0 {
        ProjectState::Completed
    } else {
        ProjectState::Empty
    };
    Ok(p)
}

/// The claim token stays on the row, so the worker can still finish or renew
/// if nobody else picks the task up first.
fn expire_leases(tx: &Transaction) -> Result<()> {
    let expired: Vec<(String, String, Option<String>)> = tx
        .prepare_cached(
            "UPDATE tasks SET status='ready', lease_expires_at=NULL
             WHERE status='running' AND lease_expires_at<=?1 RETURNING id, project_id, assignee",
        )?
        .query_map([now_ms()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, project_id, worker) in expired {
        log(
            tx,
            &project_id,
            Some(&id),
            "lease_expired",
            "agentplan",
            json!({ "worker": worker }),
        )?;
        touch(tx, &project_id)?;
    }
    Ok(())
}

/// Re-derives pending/ready for tasks that have not started. Returns tasks that became ready.
fn refresh_ready(tx: &Transaction, project_id: &str) -> Result<Vec<String>> {
    let can_run =
        format!("(NOT EXISTS({UNMET}) AND (NOT requires_approval OR approved_at IS NOT NULL))");
    tx.prepare_cached(&format!(
        "UPDATE tasks SET status='pending' WHERE project_id=?1 AND status='ready' AND NOT {can_run}"
    ))?
    .execute([project_id])?;
    let mut ready: Vec<(i64, String)> = tx
        .prepare_cached(&format!(
            "UPDATE tasks SET status='ready' WHERE project_id=?1 AND status='pending' AND {can_run} RETURNING seq, id"
        ))?
        .query_map([project_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    ready.sort();
    for (_, id) in &ready {
        log(
            tx,
            project_id,
            Some(id),
            "task_ready",
            "agentplan",
            json!({}),
        )?;
    }
    Ok(ready.into_iter().map(|(_, id)| id).collect())
}

/// Accepts a bare key or a full task ID. Keys cannot contain '.'.
fn full_id(project_id: &str, reference: &str) -> Result<String> {
    match reference.split_once('.') {
        None => Ok(format!("{project_id}.{reference}")),
        Some((p, _)) if p == project_id => Ok(reference.to_string()),
        Some(_) => invalid(format!("{reference} is not in project {project_id}")),
    }
}

fn check_title(title: &str) -> Result<&str> {
    let title = title.trim();
    if title.is_empty() {
        return invalid("title must not be empty");
    }
    if title.len() > MAX_TITLE {
        return invalid(format!(
            "title is over {MAX_TITLE} bytes; put detail in description"
        ));
    }
    Ok(title)
}

fn add_task(tx: &Transaction, project_id: &str, new: &NewTask, actor: &str) -> Result<String> {
    let title = check_title(&new.title)?;
    check_text("description", &new.description, MAX_TEXT)?;
    let seq: i64 = tx.query_row(
        "SELECT coalesce(max(seq),0)+1 FROM tasks WHERE project_id=?1",
        [project_id],
        |r| r.get(0),
    )?;
    let exists = |id: &str| -> Result<bool> {
        Ok(tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE id=?1)",
            [id],
            |r| r.get(0),
        )?)
    };
    let id = match &new.key {
        Some(key) => {
            let ok = !key.is_empty()
                && key.len() <= 64
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
            if !ok {
                return invalid(format!(
                    "key {key:?} must be 1-64 letters, digits, '-' or '_'"
                ));
            }
            let id = format!("{project_id}.{key}");
            if exists(&id)? {
                return conflict(format!("task {id} already exists"));
            }
            id
        }
        None => {
            let mut n = seq;
            loop {
                let id = format!("{project_id}.t{n}");
                if !exists(&id)? {
                    break id;
                }
                n += 1;
            }
        }
    };
    tx.execute(
        "INSERT INTO tasks (id,project_id,seq,title,description,status,requires_approval,created_at)
         VALUES (?1,?2,?3,?4,?5,'pending',?6,?7)",
        params![id, project_id, seq, title, new.description, new.requires_approval, now_ms()],
    )?;
    let deps = set_dependencies(tx, project_id, &id, &new.depends_on)?;
    log(
        tx,
        project_id,
        Some(&id),
        "task_created",
        actor,
        json!({ "title": title, "depends_on": deps }),
    )?;
    Ok(id)
}

fn set_dependencies(
    tx: &Transaction,
    project_id: &str,
    id: &str,
    refs: &[String],
) -> Result<Vec<String>> {
    tx.execute("DELETE FROM deps WHERE task_id=?1", [id])?;
    let mut out = Vec::new();
    for r in refs {
        let dep = full_id(project_id, r)?;
        tx.execute(
            "INSERT OR IGNORE INTO deps VALUES (?1,?2)",
            params![id, dep],
        )?;
        out.push(dep);
    }
    Ok(out)
}

/// Looks up a task that is about to be edited. Running tasks belong to their
/// worker and completed ones are history, so neither may change.
fn editable(tx: &Transaction, project_id: &str, reference: &str) -> Result<Task> {
    let t = task(tx, &full_id(project_id, reference)?)?;
    match t.status {
        Status::Running => conflict(format!(
            "{} is claimed by {}; wait for it to finish or release it first",
            t.id,
            t.assignee.as_deref().unwrap_or("a worker")
        )),
        Status::Completed => conflict(format!(
            "{} is completed and kept for provenance; add a follow-up task instead",
            t.id
        )),
        _ => Ok(t),
    }
}

/// An edited task is no longer the one an expired worker was doing.
/// Nor is it the one a human approved.
fn revoke(tx: &Transaction, id: &str) -> Result<()> {
    tx.execute(
        "UPDATE tasks SET claim_token=NULL, approved_at=NULL WHERE id=?1",
        [id],
    )?;
    Ok(())
}

fn add_dependency(tx: &Transaction, project_id: &str, d: &Dependency, actor: &str) -> Result<()> {
    let t = editable(tx, project_id, &d.task)?;
    let dep = full_id(project_id, &d.depends_on)?;
    tx.execute(
        "INSERT OR IGNORE INTO deps VALUES (?1,?2)",
        params![t.id, dep],
    )?;
    revoke(tx, &t.id)?;
    log(
        tx,
        project_id,
        Some(&t.id),
        "dependency_added",
        actor,
        json!({ "depends_on": dep }),
    )
}

fn release(tx: &Transaction, t: &Task, actor: &str) -> Result<()> {
    if t.status != Status::Running {
        return conflict(format!("{} is {}, not running", t.id, t.status.as_str()));
    }
    tx.execute(
        "UPDATE tasks SET status='ready', claim_token=NULL, lease_expires_at=NULL WHERE id=?1",
        [&t.id],
    )?;
    log(
        tx,
        &t.project_id,
        Some(&t.id),
        "task_released",
        actor,
        json!({ "worker": t.assignee }),
    )?;
    touch(tx, &t.project_id)
}

/// Returns the ID of the task the change was about.
fn apply(tx: &Transaction, project_id: &str, change: &Change, actor: &str) -> Result<String> {
    Ok(match change {
        Change::AddTask(new) => add_task(tx, project_id, new, actor)?,
        Change::UpdateTask(e) => {
            let t = editable(tx, project_id, &e.task_id)?;
            let mut changed = serde_json::Map::new();
            if let Some(title) = &e.title {
                let title = check_title(title)?;
                tx.execute(
                    "UPDATE tasks SET title=?2 WHERE id=?1",
                    params![t.id, title],
                )?;
                changed.insert("title".into(), json!(title));
            }
            if let Some(d) = &e.description {
                check_text("description", d, MAX_TEXT)?;
                tx.execute(
                    "UPDATE tasks SET description=?2 WHERE id=?1",
                    params![t.id, d],
                )?;
                changed.insert("description".into(), json!(d));
            }
            if let Some(deps) = &e.depends_on {
                let deps = set_dependencies(tx, project_id, &t.id, deps)?;
                changed.insert("depends_on".into(), json!(deps));
            }
            match e.requires_approval {
                Some(true) if !t.requires_approval => {
                    tx.execute("UPDATE tasks SET requires_approval=1 WHERE id=?1", [&t.id])?;
                    changed.insert("requires_approval".into(), json!(true));
                }
                Some(false) if t.requires_approval => {
                    return conflict(format!(
                    "the approval gate on {} can only be cleared by approving it in the dashboard",
                    t.id
                ))
                }
                _ => {}
            }
            if changed.is_empty() && e.requires_approval.is_none() {
                return invalid("update_task needs at least one field to change");
            }
            if changed.is_empty() {
                return Ok(t.id);
            }
            revoke(tx, &t.id)?;
            log(
                tx,
                project_id,
                Some(&t.id),
                "task_updated",
                actor,
                Value::Object(changed),
            )?;
            t.id
        }
        Change::AddDependency(d) => {
            add_dependency(tx, project_id, d, actor)?;
            full_id(project_id, &d.task)?
        }
        Change::RemoveDependency(d) => {
            let t = editable(tx, project_id, &d.task)?;
            let dep = full_id(project_id, &d.depends_on)?;
            let n = tx.execute(
                "DELETE FROM deps WHERE task_id=?1 AND depends_on=?2",
                params![t.id, dep],
            )?;
            if n == 0 {
                return Err(Error::NotFound(format!(
                    "{} does not depend on {dep}",
                    t.id
                )));
            }
            revoke(tx, &t.id)?;
            log(
                tx,
                project_id,
                Some(&t.id),
                "dependency_removed",
                actor,
                json!({ "depends_on": dep }),
            )?;
            t.id
        }
        Change::RemoveTask(r) => {
            let t = editable(tx, project_id, &r.task_id)?;
            tx.execute("DELETE FROM deps WHERE task_id=?1", [&t.id])?;
            tx.execute("DELETE FROM tasks WHERE id=?1", [&t.id])?;
            // Keep a full copy in the history.
            log(
                tx,
                project_id,
                Some(&t.id),
                "task_removed",
                actor,
                json!({ "task": t }),
            )?;
            t.id
        }
        Change::RetryTask(r) => {
            let t = task(tx, &full_id(project_id, &r.task_id)?)?;
            if t.status != Status::Failed {
                return conflict(format!("{} is {}, not failed", t.id, t.status.as_str()));
            }
            // The failure report stays in `result` for the next worker to read.
            // The approval was for one attempt, which may have done half its work.
            tx.execute(
                "UPDATE tasks SET status='pending', claim_token=NULL, finished_at=NULL, approved_at=NULL WHERE id=?1",
                [&t.id],
            )?;
            log(
                tx,
                project_id,
                Some(&t.id),
                "task_retried",
                actor,
                json!({}),
            )?;
            t.id
        }
        Change::ReleaseTask(r) => {
            let t = task(tx, &full_id(project_id, &r.task_id)?)?;
            if claim_token(tx, &t.id)?.as_deref() != Some(r.claim_token.as_str()) {
                return conflict(format!("claim_token is not the current claim on {}", t.id));
            }
            release(tx, &t, actor)?;
            t.id
        }
    })
}

/// Checks the whole graph once all edits are in, so a batch may pass through
/// invalid intermediate states (such as removing a task before rewiring it).
fn finish_edit(tx: &Transaction, project_id: &str) -> Result<()> {
    let ids: HashSet<String> = tx
        .prepare_cached("SELECT id FROM tasks WHERE project_id=?1")?
        .query_map([project_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut graph = DiGraph::<&str, ()>::new();
    let nodes: HashMap<&str, _> = ids
        .iter()
        .map(|id| (id.as_str(), graph.add_node(id.as_str())))
        .collect();
    let edges = edges(tx, project_id)?;
    for (t, d) in &edges {
        if t == d {
            return invalid(format!("{t} cannot depend on itself"));
        }
        let Some(&dep) = nodes.get(d.as_str()) else {
            return invalid(format!("{t} depends on {d}, which does not exist"));
        };
        graph.add_edge(dep, nodes[t.as_str()], ());
    }
    // Not tarjan_scc: it recurses, so a long enough chain overflows the stack.
    if let Some(cycle) = kosaraju_scc(&graph).into_iter().find(|c| c.len() > 1) {
        let mut names: Vec<&str> = cycle.into_iter().map(|n| graph[n]).collect();
        names.sort();
        return invalid(format!(
            "dependencies form a cycle among: {}",
            names.join(", ")
        ));
    }
    refresh_ready(tx, project_id)?;
    touch(tx, project_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("t.db")).unwrap();
        (dir, s)
    }

    fn new(key: &str, deps: &[&str]) -> NewTask {
        NewTask {
            key: Some(key.into()),
            title: key.to_uppercase(),
            depends_on: deps.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    /// a -> (b, c) -> d
    fn diamond(s: &mut Store) -> String {
        let p = s.create_project("goal", None, "t").unwrap().id;
        s.create_tasks(
            &p,
            &[
                new("d", &["b", "c"]),
                new("b", &["a"]),
                new("c", &["a"]),
                new("a", &[]),
            ],
            &[],
            "t",
        )
        .unwrap();
        p
    }

    fn done(token: &str, result: &str) -> Completion {
        Completion {
            claim_token: token.into(),
            outcome: Outcome::Completed,
            result: result.into(),
            artifacts: vec![],
        }
    }

    fn failed(token: &str) -> Completion {
        Completion {
            outcome: Outcome::Failed,
            ..done(token, "boom")
        }
    }

    fn changes(v: Value) -> Vec<Change> {
        serde_json::from_value(v).unwrap()
    }

    fn status(s: &mut Store, p: &str, key: &str) -> Status {
        s.task(&format!("{p}.{key}")).unwrap().status
    }

    fn expire(s: &Store, id: &str) {
        s.conn
            .execute("UPDATE tasks SET lease_expires_at=1 WHERE id=?1", [id])
            .unwrap();
    }

    #[test]
    fn runs_a_diamond_in_dependency_order() {
        let (_d, mut s) = store();
        let p = diamond(&mut s);
        let id = |k: &str| format!("{p}.{k}");
        assert!(
            matches!(s.claim(&id("b"), "w", None, None), Err(Error::Conflict(m)) if m.contains(&id("a")))
        );
        let a = s.claim(&id("a"), "w", None, None).unwrap();
        let r = s
            .complete(&id("a"), &done(&a.claim_token, "A out"))
            .unwrap();
        assert_eq!(r.newly_ready, [id("b"), id("c")]);
        let b = s.claim(&id("b"), "w1", None, None).unwrap();
        assert_eq!(b.upstream[0].result.as_deref(), Some("A out"));
        let c = s.claim(&id("c"), "w2", None, None).unwrap();
        assert!(s
            .complete(&id("b"), &done(&b.claim_token, ""))
            .unwrap()
            .newly_ready
            .is_empty());
        assert_eq!(
            s.complete(&id("c"), &done(&c.claim_token, ""))
                .unwrap()
                .newly_ready,
            [id("d")]
        );
        let d = s.claim(&id("d"), "w", None, None).unwrap();
        assert_eq!(d.upstream.len(), 2);
        let r = s.complete(&id("d"), &done(&d.claim_token, "")).unwrap();
        assert_eq!(r.project_state, ProjectState::Completed);
    }

    #[test]
    fn rejects_bad_graphs_without_partial_writes() {
        let (_d, mut s) = store();
        let p = diamond(&mut s);
        let events = s.last_event_id().unwrap();
        for bad in [
            json!([{"op":"add_task","title":"x"},{"op":"add_dependency","task":"a","depends_on":"d"}]),
            json!([{"op":"add_dependency","task":"a","depends_on":"a"}]),
            json!([{"op":"add_task","title":"x","depends_on":["nope"]}]),
            json!([{"op":"remove_task","task_id":"a"}]),
            json!([{"op":"add_task","key":"has.dot","title":"x"}]),
        ] {
            assert!(matches!(
                s.update_plan(&p, &changes(bad), "t"),
                Err(Error::Invalid(_))
            ));
        }
        assert_eq!(s.plan(&p).unwrap().tasks.len(), 4);
        assert_eq!(s.last_event_id().unwrap(), events);
        assert!(serde_json::from_value::<Change>(
            json!({"op":"add_task","title":"x","dependencies":["a"]})
        )
        .is_err());
    }

    #[test]
    fn replans_around_a_failure() {
        let (_d, mut s) = store();
        let p = diamond(&mut s);
        let a = format!("{p}.a");
        let c = s.claim(&a, "w", None, None).unwrap();
        assert_eq!(
            s.complete(&a, &failed(&c.claim_token))
                .unwrap()
                .project_state,
            ProjectState::Blocked
        );
        s.update_plan(
            &p,
            &changes(json!([
                {"op":"remove_task","task_id":"a"},
                {"op":"add_task","key":"a2","title":"other way"},
                {"op":"update_task","task_id":"b","depends_on":["a2"]},
                {"op":"update_task","task_id":"c","depends_on":[]}
            ])),
            "t",
        )
        .unwrap();
        assert_eq!(status(&mut s, &p, "a2"), Status::Ready);
        assert_eq!(status(&mut s, &p, "b"), Status::Pending);
        assert_eq!(status(&mut s, &p, "c"), Status::Ready);
        s.update_plan(
            &p,
            &changes(json!([{"op":"add_dependency","task":"c","depends_on":"a2"}])),
            "t",
        )
        .unwrap();
        assert_eq!(status(&mut s, &p, "c"), Status::Pending);
        let removed = s
            .events(&p, None, None, 100)
            .unwrap()
            .into_iter()
            .find(|e| e.kind == "task_removed")
            .unwrap();
        assert_eq!(removed.data["task"]["result"], "boom");
    }

    #[test]
    fn retry_passes_on_the_failure_report() {
        let (_d, mut s) = store();
        let p = diamond(&mut s);
        let a = format!("{p}.a");
        let c = s.claim(&a, "w", None, None).unwrap();
        s.complete(&a, &failed(&c.claim_token)).unwrap();
        s.update_plan(
            &p,
            &changes(json!([{"op":"retry_task","task_id":"a"}])),
            "t",
        )
        .unwrap();
        assert!(s.complete(&a, &done(&c.claim_token, "")).is_err());
        let again = s.claim(&a, "w", None, None).unwrap();
        assert_eq!(
            (again.attempt, again.previous_failure.as_deref()),
            (2, Some("boom"))
        );
    }

    #[test]
    fn running_and_completed_tasks_cannot_be_edited() {
        let (_d, mut s) = store();
        let p = diamond(&mut s);
        let a = format!("{p}.a");
        let edits = || {
            [
                json!([{"op":"update_task","task_id":"a","title":"x"}]),
                json!([{"op":"remove_task","task_id":"a"}]),
                json!([{"op":"add_task","key":"z","title":"z"},{"op":"add_dependency","task":"a","depends_on":"z"}]),
            ]
        };
        let c = s.claim(&a, "w", None, None).unwrap();
        for e in edits() {
            assert!(matches!(
                s.update_plan(&p, &changes(e), "t"),
                Err(Error::Conflict(_))
            ));
        }
        s.complete(&a, &done(&c.claim_token, "")).unwrap();
        for e in edits() {
            assert!(matches!(
                s.update_plan(&p, &changes(e), "t"),
                Err(Error::Conflict(_))
            ));
        }
    }

    #[test]
    fn expired_lease_can_be_finished_until_reclaimed() {
        let (_d, mut s) = store();
        let p = diamond(&mut s);
        let a = format!("{p}.a");
        let first = s.claim(&a, "w1", None, None).unwrap();
        expire(&s, &a);
        assert_eq!(status(&mut s, &p, "a"), Status::Ready);
        // Renewing brings it back to life.
        s.claim(&a, "w1", None, Some(&first.claim_token)).unwrap();
        assert_eq!(status(&mut s, &p, "a"), Status::Running);
        expire(&s, &a);
        let second = s.claim(&a, "w2", None, None).unwrap();
        assert!(s.complete(&a, &done(&first.claim_token, "")).is_err());
        assert!(s.claim(&a, "w1", None, Some(&first.claim_token)).is_err());
        expire(&s, &a);
        s.sweep().unwrap();
        s.complete(&a, &done(&second.claim_token, "late")).unwrap();
        // Repeating is fine, contradicting is not.
        s.complete(&a, &done(&second.claim_token, "late")).unwrap();
        assert!(s.complete(&a, &failed(&second.claim_token)).is_err());
    }

    #[test]
    fn editing_an_expired_task_revokes_the_old_claim() {
        let (_d, mut s) = store();
        let p = diamond(&mut s);
        let a = format!("{p}.a");
        let c = s.claim(&a, "w", None, None).unwrap();
        expire(&s, &a);
        s.update_plan(
            &p,
            &changes(json!([{"op":"update_task","task_id":"a","description":"new"}])),
            "t",
        )
        .unwrap();
        assert!(s.complete(&a, &done(&c.claim_token, "")).is_err());
    }

    #[test]
    fn approval_gates_readiness() {
        let (_d, mut s) = store();
        let p = s.create_project("g", None, "t").unwrap().id;
        let gated = NewTask {
            requires_approval: true,
            ..new("deploy", &[])
        };
        s.create_tasks(&p, &[gated], &[], "t").unwrap();
        assert_eq!(
            s.plan(&p).unwrap().project.state,
            ProjectState::AwaitingApproval
        );
        let id = format!("{p}.deploy");
        assert!(
            matches!(s.claim(&id, "w", None, None), Err(Error::Conflict(m)) if m.contains("approval"))
        );
        assert!(s
            .update_plan(
                &p,
                &changes(
                    json!([{"op":"update_task","task_id":"deploy","requires_approval":false}])
                ),
                "t"
            )
            .is_err());
        assert_eq!(s.approve(&id, None, "human").unwrap().status, Status::Ready);
    }

    #[test]
    fn editing_an_approved_task_needs_approval_again() {
        let (_d, mut s) = store();
        let p = s.create_project("g", None, "t").unwrap().id;
        let gated = NewTask {
            requires_approval: true,
            ..new("deploy", &[])
        };
        s.create_tasks(&p, &[new("a", &[]), gated], &[], "t")
            .unwrap();
        let id = format!("{p}.deploy");
        for edit in [
            json!([{"op":"update_task","task_id":"deploy","title":"Drop the database"}]),
            json!([{"op":"add_dependency","task":"deploy","depends_on":"a"}]),
            json!([{"op":"remove_dependency","task":"deploy","depends_on":"a"}]),
        ] {
            s.approve(&id, None, "human").unwrap();
            s.update_plan(&p, &changes(edit), "t").unwrap();
            let t = s.task(&id).unwrap();
            assert_eq!((t.status, t.approved_at), (Status::Pending, None));
        }
    }

    #[test]
    fn a_different_result_is_not_silently_dropped() {
        let (_d, mut s) = store();
        let p = diamond(&mut s);
        let a = format!("{p}.a");
        let c = s.claim(&a, "w", None, None).unwrap();
        s.complete(&a, &done(&c.claim_token, "one")).unwrap();
        assert!(matches!(
            s.complete(&a, &done(&c.claim_token, "two")),
            Err(Error::Conflict(_))
        ));
        let kinds: Vec<_> = s
            .events(&p, Some(&a), None, 100)
            .unwrap()
            .into_iter()
            .map(|e| e.kind)
            .collect();
        assert_eq!(
            kinds,
            [
                "task_completed",
                "task_claimed",
                "task_ready",
                "task_created"
            ]
        );
    }

    #[test]
    fn deleting_a_project_leaves_others_alone() {
        let (_d, mut s) = store();
        let (p, other) = (diamond(&mut s), diamond(&mut s));
        let a = format!("{p}.a");
        let c = s.claim(&a, "w", None, None).unwrap();
        s.delete_project(&p, "human").unwrap();
        assert!(matches!(s.plan(&p), Err(Error::NotFound(_))));
        assert!(matches!(
            s.complete(&a, &done(&c.claim_token, "")),
            Err(Error::NotFound(_))
        ));
        assert!(matches!(
            s.delete_project(&p, "human"),
            Err(Error::NotFound(_))
        ));
        let left: Vec<_> = s
            .events_after(0)
            .unwrap()
            .into_iter()
            .filter(|e| e.project_id == p)
            .map(|e| e.kind)
            .collect();
        assert_eq!(left, ["project_deleted"]);
        let deps: i64 = s
            .conn
            .query_row("SELECT count(*) FROM deps", [], |r| r.get(0))
            .unwrap();
        assert_eq!((s.plan(&other).unwrap().tasks.len(), deps), (4, 4));
    }

    #[test]
    fn only_untouched_idle_projects_expire() {
        let (_d, mut s) = store();
        let day = Duration::from_secs(86400);
        let ids: Vec<String> = (0..3).map(|_| diamond(&mut s)).collect();
        let (old, busy, recent) = (&ids[0], &ids[1], &ids[2]);
        s.claim(&format!("{busy}.a"), "w", None, None).unwrap();
        let two_days_ago = now_ms() - 2 * 86_400_000;
        for id in [old, busy] {
            s.conn
                .execute(
                    "UPDATE projects SET updated_at=?2 WHERE id=?1",
                    params![id, two_days_ago],
                )
                .unwrap();
        }
        assert_eq!(s.delete_untouched(day * 3).unwrap(), 0);
        assert_eq!(s.delete_untouched(day).unwrap(), 1);
        assert!(s.plan(old).is_err());
        assert!(s.plan(busy).is_ok() && s.plan(recent).is_ok());
    }

    #[test]
    fn only_one_of_many_concurrent_claims_wins() {
        let (dir, mut s) = store();
        let p = diamond(&mut s);
        let a = format!("{p}.a");
        let barrier = std::sync::Barrier::new(16);
        let wins = std::thread::scope(|sc| {
            let hs: Vec<_> = (0..16)
                .map(|i| {
                    let (path, a, barrier) = (dir.path().join("t.db"), &a, &barrier);
                    sc.spawn(move || {
                        let mut s = Store::open(&path).unwrap();
                        barrier.wait();
                        match s.claim(a, &format!("w{i}"), None, None) {
                            Ok(_) => 1,
                            Err(Error::Conflict(_)) => 0,
                            Err(e) => panic!("{e}"),
                        }
                    })
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).sum::<i32>()
        });
        assert_eq!(wins, 1);
    }

    #[test]
    fn a_new_database_can_be_opened_concurrently() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        std::thread::scope(|sc| {
            for _ in 0..16 {
                sc.spawn(|| {
                    Store::open(&path)
                        .unwrap()
                        .create_project("g", None, "t")
                        .unwrap()
                });
            }
        });
        assert_eq!(
            Store::open(&path).unwrap().projects(None).unwrap().len(),
            16
        );
    }

    fn gated(key: &str) -> NewTask {
        NewTask {
            requires_approval: true,
            ..new(key, &[])
        }
    }

    #[test]
    fn retrying_a_gated_task_needs_approval_again() {
        let (_d, mut s) = store();
        let p = s.create_project("g", None, "t").unwrap().id;
        s.create_tasks(&p, &[gated("deploy")], &[], "t").unwrap();
        let id = format!("{p}.deploy");
        s.approve(&id, None, "human").unwrap();
        let c = s.claim(&id, "w", None, None).unwrap();
        s.complete(&id, &failed(&c.claim_token)).unwrap();
        let retry = changes(json!([{"op":"retry_task","task_id":"deploy"}]));
        let (plan, _) = s.update_plan(&p, &retry, "t").unwrap();
        assert_eq!(plan.project.state, ProjectState::AwaitingApproval);
        assert!(s.claim(&id, "w", None, None).is_err());
        s.approve(&id, None, "human").unwrap();
        s.claim(&id, "w", None, None).unwrap();
    }

    #[test]
    fn approval_only_covers_what_was_seen() {
        let (_d, mut s) = store();
        let p = s.create_project("g", None, "t").unwrap().id;
        s.create_tasks(
            &p,
            &[new("a", &[]), new("b", &[]), gated("deploy")],
            &[],
            "t",
        )
        .unwrap();
        let id = format!("{p}.deploy");
        for edit in [
            json!([{"op":"update_task","task_id":"deploy","title":"Drop it"}]),
            json!([{"op":"update_task","task_id":"deploy","description":"all of it"}]),
            json!([{"op":"update_task","task_id":"deploy","depends_on":["b","a"]}]),
        ] {
            let look = |s: &mut Store| -> Seen {
                let t = json!(s.task(&id).unwrap());
                // Empty fields are left out of the JSON that the dashboard gets.
                let or = |k: &str, d: Value| t.get(k).cloned().unwrap_or(d);
                serde_json::from_value(json!({"title": t["title"],
                    "description": or("description", json!("")), "depends_on": or("depends_on", json!([]))}))
                .unwrap()
            };
            let seen = look(&mut s);
            s.update_plan(&p, &changes(edit), "t").unwrap();
            assert!(matches!(
                s.approve(&id, Some(&seen), "human"),
                Err(Error::Conflict(_))
            ));
            assert_eq!(s.task(&id).unwrap().approved_at, None);
            let seen = look(&mut s);
            assert!(s
                .approve(&id, Some(&seen), "human")
                .unwrap()
                .approved_at
                .is_some());
        }
    }

    #[test]
    fn renewing_never_shortens_a_lease() {
        let (_d, mut s) = store();
        let p = diamond(&mut s);
        let a = format!("{p}.a");
        let ends = |s: &mut Store| s.task(&a).unwrap().lease_expires_at.unwrap();
        let start = now_ms();
        let c = s.claim(&a, "w", Some(7200), None).unwrap();
        let first = ends(&mut s);
        assert!((start + 7_200_000..=now_ms() + 7_200_000).contains(&first));
        let token = Some(c.claim_token.as_str());
        let renewed = s.claim(&a, "w", None, token).unwrap();
        assert_eq!(ends(&mut s), first);
        assert!(renewed.lease_seconds > DEFAULT_LEASE_SECS);
        s.claim(&a, "w", Some(9000), token).unwrap();
        assert!(ends(&mut s) >= start + 9_000_000);
        for bad in [9, 86_401] {
            assert!(matches!(
                s.claim(&a, "w", Some(bad), token),
                Err(Error::Invalid(_))
            ));
        }
    }

    #[test]
    fn releasing_revokes_the_claim() {
        let (_d, mut s) = store();
        let p = diamond(&mut s);
        let a = format!("{p}.a");
        let release =
            |token: &str| changes(json!([{"op":"release_task","task_id":"a","claim_token":token}]));
        let c = s.claim(&a, "w", None, None).unwrap();
        assert!(s.update_plan(&p, &release("wrong"), "t").is_err());
        assert_eq!(status(&mut s, &p, "a"), Status::Running);
        s.force_release(&a, "human").unwrap();
        assert_eq!(status(&mut s, &p, "a"), Status::Ready);
        assert!(s.complete(&a, &done(&c.claim_token, "")).is_err());
        assert!(s.claim(&a, "w", None, Some(&c.claim_token)).is_err());

        let c = s.claim(&a, "w", None, None).unwrap();
        s.update_plan(&p, &release(&c.claim_token), "t").unwrap();
        assert!(s.complete(&a, &done(&c.claim_token, "")).is_err());

        let c = s.claim(&a, "w", None, None).unwrap();
        let retry = changes(json!([{"op":"retry_task","task_id":"a"}]));
        assert!(s.update_plan(&p, &retry, "t").is_err());
        s.complete(&a, &done(&c.claim_token, "")).unwrap();
        assert!(s.force_release(&a, "human").is_err());
        assert!(s.update_plan(&p, &release(&c.claim_token), "t").is_err());
        assert!(s.update_plan(&p, &retry, "t").is_err());
        assert_eq!(status(&mut s, &p, "a"), Status::Completed);
    }

    #[test]
    fn claim_tokens_stay_out_of_plans_and_events() {
        let (_d, mut s) = store();
        let p = diamond(&mut s);
        let a = format!("{p}.a");
        let mut tokens = Vec::new();
        for _ in 0..2 {
            let c = s.claim(&a, "w", None, None).unwrap();
            s.claim(&a, "w", None, Some(&c.claim_token)).unwrap();
            tokens.push(c.claim_token);
            if tokens.len() == 1 {
                s.force_release(&a, "human").unwrap();
            }
        }
        s.complete(&a, &done(&tokens[1], "")).unwrap();
        let shown = json!([s.events_after(0).unwrap(), s.plan(&p).unwrap()]).to_string();
        assert!(tokens.iter().all(|t| !shown.contains(t.as_str())));
    }

    #[test]
    fn create_tasks_follows_the_same_rules_as_edits() {
        let (_d, mut s) = store();
        let p = diamond(&mut s);
        let dep = |task: &str, on: &str| Dependency {
            task: task.into(),
            depends_on: on.into(),
        };
        let events = s.last_event_id().unwrap();
        for (tasks, deps) in [
            (vec![new("x", &["y"]), new("y", &["x"])], vec![]),
            (vec![new("x", &["nope"])], vec![]),
            (vec![new("x", &[])], vec![dep("a", "d")]),
        ] {
            assert!(matches!(
                s.create_tasks(&p, &tasks, &deps, "t"),
                Err(Error::Invalid(_))
            ));
        }
        assert_eq!(s.plan(&p).unwrap().tasks.len(), 4);
        assert_eq!(s.last_event_id().unwrap(), events);

        s.create_tasks(&p, &[gated("deploy")], &[], "t").unwrap();
        let id = format!("{p}.deploy");
        s.approve(&id, None, "human").unwrap();
        s.create_tasks(&p, &[], &[dep("deploy", "a")], "t").unwrap();
        let t = s.task(&id).unwrap();
        assert_eq!((t.status, t.approved_at), (Status::Pending, None));
    }

    #[test]
    fn work_keeps_a_project_from_expiring() {
        let (_d, mut s) = store();
        let p = diamond(&mut s);
        s.create_tasks(&p, &[gated("deploy")], &[], "t").unwrap();
        let (a, deploy) = (format!("{p}.a"), format!("{p}.deploy"));
        let mut token = String::new();
        for step in [
            "claim", "renew", "release", "approve", "edit", "claim", "complete",
        ] {
            s.conn
                .execute("UPDATE projects SET updated_at=1", [])
                .unwrap();
            match step {
                "claim" => token = s.claim(&a, "w", None, None).unwrap().claim_token,
                "renew" => drop(s.claim(&a, "w", None, Some(&token)).unwrap()),
                "release" => drop(s.force_release(&a, "human").unwrap()),
                "approve" => drop(s.approve(&deploy, None, "human").unwrap()),
                "edit" => {
                    let edit = json!([{"op":"update_task","task_id":"b","title":"x"}]);
                    s.update_plan(&p, &changes(edit), "t").unwrap();
                }
                _ => drop(s.complete(&a, &done(&token, "")).unwrap()),
            }
            let updated = s.plan(&p).unwrap().project.updated_at;
            assert!(updated > now_ms() - 60_000, "{step}");
        }
    }

    #[test]
    fn long_chains_do_not_overflow_the_stack() {
        let (_d, mut s) = store();
        let p = s.create_project("g", None, "t").unwrap().id;
        let keys: Vec<String> = (0..20_000).map(|i| format!("k{i}")).collect();
        let tasks: Vec<NewTask> = (0..keys.len())
            .map(|i| match i {
                0 => new(&keys[0], &[]),
                _ => new(&keys[i], &[&keys[i - 1]]),
            })
            .collect();
        s.create_tasks(&p, &tasks, &[], "t").unwrap();
        let back = json!([{"op":"add_dependency","task":"k0","depends_on":"k19999"}]);
        assert!(matches!(
            s.update_plan(&p, &changes(back), "t"),
            Err(Error::Invalid(_))
        ));
    }

    #[test]
    fn deleted_content_is_erased_from_disk() {
        let (dir, mut s) = store();
        let secret = "correct-horse-battery-staple";
        let on_disk = || {
            std::fs::read_dir(dir.path()).unwrap().any(|f| {
                let bytes = std::fs::read(f.unwrap().path()).unwrap();
                bytes.windows(secret.len()).any(|w| w == secret.as_bytes())
            })
        };
        for by_age in [false, true] {
            let p = s.create_project(secret, None, "t").unwrap().id;
            let task = NewTask {
                description: secret.repeat(1000),
                ..new("a", &[])
            };
            s.create_tasks(&p, &[task], &[], "t").unwrap();
            assert!(on_disk());
            if by_age {
                s.conn
                    .execute("UPDATE projects SET updated_at=1", [])
                    .unwrap();
                assert_eq!(s.delete_untouched(Duration::from_secs(60)).unwrap(), 1);
            } else {
                s.delete_project(&p, "human").unwrap();
            }
            assert!(!on_disk(), "by_age: {by_age}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn database_files_are_private() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let path = dir.path().join("t.db");
        let modes = || -> Vec<u32> {
            fs::read_dir(dir.path())
                .unwrap()
                .map(|f| f.unwrap().metadata().unwrap().permissions().mode() & 0o777)
                .collect()
        };
        let mut s = Store::open(&path).unwrap();
        s.create_project("g", None, "t").unwrap();
        assert_eq!(modes(), [0o600; 3]);
        // Databases from before this was enforced are tightened too.
        for f in fs::read_dir(dir.path()).unwrap() {
            fs::set_permissions(f.unwrap().path(), fs::Permissions::from_mode(0o644)).unwrap();
        }
        let _again = Store::open(&path).unwrap();
        assert_eq!(modes(), [0o600; 3]);
    }

    #[test]
    fn a_newer_database_is_left_alone() {
        let (dir, s) = store();
        s.conn.pragma_update(None, "user_version", 99).unwrap();
        let path = dir.path().join("t.db");
        assert!(matches!(Store::open(&path), Err(Error::Invalid(_))));
        let version: i64 = s
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 99);
    }

    #[test]
    fn stored_fields_have_limits() {
        let (_d, mut s) = store();
        let long = "x".repeat(MAX_TEXT);
        assert!(s.create_project("g", Some(&long), "t").is_err());
        assert!(s.create_project("g", None, &long).is_err());
        let p = diamond(&mut s);
        let a = format!("{p}.a");
        let c = s.claim(&a, "w", None, None).unwrap();
        let big = Completion {
            artifacts: vec![long],
            ..done(&c.claim_token, "")
        };
        assert!(matches!(s.complete(&a, &big), Err(Error::Invalid(_))));
    }

    #[test]
    fn project_lists_can_be_limited() {
        let (_d, mut s) = store();
        let ids: Vec<String> = (0..3)
            .map(|i| {
                let id = s.create_project("g", None, "t").unwrap().id;
                s.conn
                    .execute(
                        "UPDATE projects SET updated_at=?2 WHERE id=?1",
                        params![id, i],
                    )
                    .unwrap();
                id
            })
            .collect();
        let latest = s.projects(Some(2)).unwrap();
        assert_eq!(latest.len(), 2);
        assert_eq!([&latest[0].id, &latest[1].id], [&ids[2], &ids[1]]);
        assert_eq!(s.projects(None).unwrap().len(), 3);
    }

    #[test]
    fn databases_from_released_versions_still_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch(include_str!("../tests/fixtures/schema_v1.sql"))
            .unwrap();
        let mut s = Store::open(&path).unwrap();
        assert_eq!(s.projects(None).unwrap()[0].goal, "Ship it");
        let c = s.claim("p1.b", "w", None, None).unwrap();
        assert_eq!(c.upstream[0].result.as_deref(), Some("built v1"));
        assert_eq!(c.upstream[0].artifacts, ["out.zip"]);
        s.complete("p1.b", &done(&c.claim_token, "")).unwrap();
        assert_eq!(s.plan("p1").unwrap().project.state, ProjectState::Completed);
        assert_eq!(s.events("p1", None, None, 9).unwrap().len(), 3);
    }
}
