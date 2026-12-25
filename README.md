# AgentPlan

A persistent, visual planning workspace for any AI agent.

An agent breaks an objective into a graph of tasks. AgentPlan stores the graph, works out which tasks can start, and makes sure two workers never take the same one. The plan survives context resets and closed sessions, and you can watch and step in from a browser.

It is one executable with an embedded database and dashboard. It does not run a model and needs no API key.

## Get started

Install it with Homebrew (macOS or Linux):

```bash
brew install bgokden/tap/agentplan
```

or with [Rust](https://rustup.rs) 1.91 or later:

```bash
cargo install --locked agentplan
```

or download a binary for Linux, macOS or Windows from [Releases](https://github.com/bgokden/agentplan/releases). The macOS binaries are not notarized, so if you download one with a browser, run `xattr -d com.apple.quarantine agentplan` before you start it. Homebrew and cargo don't need this. The Linux binaries need glibc 2.35 or later, as in Ubuntu 22.04.

Then connect your agent:

```bash
agentplan setup claude     # or: codex, cursor
```

Claude Code and Codex can also use the [plugin](plugins/agentplan/README.md) instead of `setup`.

Start a new agent session and ask for something with several steps. The dashboard starts by itself, and the agent gives you the link, normally http://localhost:7842. For any other MCP client, register `agentplan mcp` as a stdio server.

AgentPlan's name in the [MCP Registry](https://registry.modelcontextprotocol.io) is `mcp-name: io.github.bgokden/agentplan`

## How it works

```text
pending -> ready -> running -> completed
             ^         |
             |         +-> failed -> (retry)
             +---------+   released, or lease expired
```

- **Ready** means every dependency is completed and any required approval has been given. The server decides this, not the model.
- **Claiming** is atomic across processes. The worker gets the task's instructions, the results of the tasks it depends on, and a claim token that it needs to finish the task.
- **Leases** (30 minutes by default) return a task to the queue if its worker disappears. A worker can extend its lease, which never shortens it. A late worker can still finish, unless the task was reclaimed or changed in the meantime.
- **Failures** block only the tasks downstream. The report is passed to the next worker after a retry.
- **Plan changes** apply all or nothing. Cycles and missing dependencies are rejected, and running or completed tasks cannot be edited or removed.
- **Waiting:** `agentplan wait <project_id>` exits when a task becomes ready or there is nothing left to wait for. An agent that can run it in the background, such as Claude Code, picks up by itself after you approve a task, as long as its session is still open. It gives up after 24 hours with exit code 2; change that with `--timeout <seconds>`. With other agents you may have to say "continue".
- **Approval gates** hold a task until someone approves it in the dashboard. Editing or retrying an approved task clears the approval, and the dashboard refuses an approval if the task was edited after you opened it.

## The dashboard server

Agents work on the database directly, so they don't need the server. You need it to follow a plan and to approve tasks. The first time an agent uses AgentPlan, it starts the server in the background, for this computer only. The server keeps running after the agent stops, and a newer version of AgentPlan replaces it.

| Command | |
|---|---|
| `agentplan start` | Open the dashboard, starting the server in this terminal if it isn't running |
| `agentplan start --background` | The same, without keeping the terminal |
| `agentplan status` | Show where it is running |
| `agentplan stop` | Stop it. The next agent session that uses AgentPlan starts it again |

- **At login:** with Homebrew, `brew services start agentplan` also starts it whenever you log in.
- **Never by itself:** run `agentplan setup <client> --no-dashboard`, or set `AGENTPLAN_NO_DASHBOARD=true`.
- **Port:** if 7842 is taken, the server uses the next free port up to 7851. `--port` picks a specific one.
- **Windows:** run `agentplan stop` and close your agent sessions before upgrading, because Windows doesn't replace programs that are running.

### From another computer

The server has no login, so by default only the computer it runs on can reach it. If your agents run on another machine, forward the port over SSH and open http://localhost:7842 as usual:

```bash
ssh -L 7842:localhost:7842 <machine>
```

On a private network that you trust, such as a VPN, you can listen on the machine's address there instead: `agentplan start --background --host <address>`. Everyone who can reach that address can read, change and delete your plans. To open it by name rather than IP address, add `--allow-host <name>`. Never expose it to the internet.

## MCP tools

| Tool | Purpose |
|---|---|
| `create_project(goal)` | Start a plan, and get a link to it |
| `create_tasks(project_id, tasks, dependencies?)` | Add tasks; they can refer to each other by key |
| `get_ready_tasks(project_id?, detail?, task_id?)` | See what can start, or read one task in full; with no arguments, list projects to resume |
| `claim_task(task_id, worker?, lease_seconds?, claim_token?)` | Take a task, or extend a claim. Very long upstream results are shortened and marked |
| `complete_task(task_id, claim_token, result, outcome?, artifacts?)` | Report success or failure |
| `update_plan(project_id, changes)` | Add, edit, rewire, remove, retry or release tasks |

## REST API

Requests and responses are JSON. Errors look like `{"error": "..."}`:

| Status | Meaning |
|---|---|
| 400 | The request is not valid |
| 403 | Refused `Host` or `Origin` header; see [Data and security](#data-and-security) |
| 404 | No such project, task or endpoint |
| 409 | Not possible in the current state, such as claiming a task that is taken |
| 500 | Database error |

A few errors that come before a request is handled, such as 413 for a body over 8 MiB, are plain text.

| Method and path | Body |
|---|---|
| `GET /api/health` | |
| `POST /api/shutdown` | |
| `GET /api/projects` | |
| `POST /api/projects` | `goal`, `workspace?`, `actor?` |
| `GET /api/projects/{id}` | |
| `DELETE /api/projects/{id}` | |
| `GET /api/projects/{id}/ready` | |
| `GET /api/projects/{id}/events?task_id=&before=&limit=&brief=` | |
| `POST /api/projects/{id}/tasks` | `tasks`, `dependencies?`, `actor?` |
| `POST /api/projects/{id}/changes` | `changes`, `actor?` |
| `GET /api/tasks/{id}` | |
| `POST /api/tasks/{id}/claim` | `worker?`, `lease_seconds?`, `claim_token?` |
| `POST /api/tasks/{id}/complete` | `claim_token`, `outcome?`, `result?`, `artifacts?` |
| `POST /api/tasks/{id}/approve` | `seen?`: the `title`, `description` and `depends_on` you reviewed; 409 if they have changed |
| `POST /api/tasks/{id}/release` | |
| `GET /api/live` | WebSocket stream of events, without their `data` |

`brief=true` leaves `data`, which can include whole results, out of the event list too.

`tasks` and `dependencies` look like this. Only `title` is required:

```json
{
  "tasks": [
    {"key": "build", "title": "Build", "description": "Run the release build"},
    {"key": "deploy", "title": "Deploy", "depends_on": ["build"], "requires_approval": true}
  ],
  "dependencies": [{"task": "deploy", "depends_on": "build"}]
}
```

`changes` is a list of operations. Tasks can be given by key or full ID:

| `op` | Fields |
|---|---|
| `add_task` | The same as in `tasks` |
| `update_task` | `task_id`, and any of `title`, `description`, `depends_on` (replaces the list), `requires_approval` |
| `add_dependency`, `remove_dependency` | `task`, `depends_on` |
| `remove_task`, `retry_task` | `task_id` |
| `release_task` | `task_id`, `claim_token` |

```bash
curl http://localhost:7842/api/projects/<project_id>/changes \
  -d '{"changes": [{"op": "retry_task", "task_id": "deploy"}]}'
```

## Data and security

Everything is stored in `~/.agentplan`, readable only by you. To back it up, stop AgentPlan and your agent sessions, then copy the whole folder. **Delete project** in the dashboard permanently removes a project with its tasks, results and history; agents have no tool for this. To clean up automatically, run `agentplan start --delete-after 30` (or set `AGENTPLAN_DELETE_AFTER=30`): while the server runs, it deletes projects that nobody has changed for 30 days, finished or not, unless a task is running. This is off by default. To keep the data elsewhere, pass the same `--data-dir` (or `AGENTPLAN_HOME`) to `setup`, `start` and `wait`; with a different one, the dashboard does not show your agent's plans.

The server listens on localhost only and refuses requests from other websites. It has no login; see [From another computer](#from-another-computer). For the same reason, approval gates guide cooperative agents but do not restrain a hostile one, which could call the REST API itself.

## Development

Building from source also needs Node.js 22.12 or later, for the dashboard:

```bash
(cd ui && npm ci && npm run build)
cargo install --locked --path .
```

While working on it:

```bash
cargo test
(cd ui && npm run build && npm test)   # dashboard tests; need Chrome
cargo run -- --data-dir /tmp/agentplan-dev start --port 7843 --no-open
cd ui && npm run dev       # hot reload, proxied to port 7843
```

Release builds embed `ui/dist`, so run `npm run build` before `cargo build --release`.

Pushing a tag such as `v0.1.0` that matches the version in `Cargo.toml` and `server.json` runs the tests, builds binaries for Linux, macOS and Windows, creates a GitHub release with checksums and a Homebrew formula to copy into a tap, publishes to crates.io through [trusted publishing](https://crates.io/docs/trusted-publishing) once the `release` environment is approved, and then updates the listing in the MCP Registry. To check that a download was built by that workflow, run `gh attestation verify <file> --repo bgokden/agentplan`.

No performance claims are made here; see section 9 of the [design](agentplan_design.md) for how they should be measured.

## License

Licensed under either the [Apache License 2.0](LICENSE-APACHE) or the [MIT license](LICENSE-MIT), at your option.
