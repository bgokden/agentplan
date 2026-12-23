# AgentPlan: General Agent Optimization

> This is the original proposal. For how AgentPlan works today, see the [README](README.md).

**Status:** Initial design proposal  
**Purpose:** Improve the efficiency, reliability and observability of existing AI agents through persistent, structured planning.

AgentPlan is a provisional name. The project is intended to be a small, independent, open source utility, not another agent framework or traditional project management application.

## 1. Concept

Give any agent a persistent, visual planning workspace in under 60 seconds.

An agent decomposes an objective into a directed acyclic graph (DAG). Each node represents a task; dependency edges establish which tasks must finish before others can start. The agent can inspect available work, claim tasks, record results and revise the remaining plan. Independent tasks may run concurrently.

The graph acts as an external representation of the agent's operational state, independent of its conversational context window. Humans can observe progress and intervene through a browser dashboard.

## 2. Optimization objectives

- Reduce repeated planning and unnecessary context tokens.
- Allow concurrent execution when task dependencies permit.
- Resume work after interrupted sessions or context resets.
- Avoid duplicate work through atomic task claiming.
- Retrieve only relevant task context and upstream outputs.
- Resolve task dependencies deterministically rather than asking the LLM to infer readiness.
- Preserve results, artifacts and execution history.
- Support targeted replanning without restarting an entire project.

These are intended benefits, not measured performance claims.

## 3. System boundaries

AgentPlan is a planning and execution coordination service. It does not host an LLM or replace an existing agent runtime.

- **Agent:** interprets objectives, creates plans, performs work, evaluates results and proposes changes.
- **Server:** validates the DAG, persists state, computes ready tasks and coordinates concurrent workers.
- **Dashboard:** displays the plan and execution state, with human intervention where appropriate.

Existing agents bring their own models, tools, credentials and execution environments. The server does not need an LLM API key.

## 4. Architecture

```mermaid
flowchart TB
    A[Existing AI agents] -->|MCP or REST| C
    subgraph B[Rust server]
      C[Task graph and validation]
      D[Dependency scheduler and task claims]
      E[State and execution history]
      C --> D
      D --> E
    end
    E --> F[(SQLite)]
    E -->|WebSocket events| G[Browser dashboard]
    G -->|Inspect and intervene| C
```

| Component | Proposed technology |
|---|---|
| Server | Rust, Axum and Tokio |
| Graph operations | Petgraph |
| Persistence | Embedded SQLite |
| Agent interface | MCP and REST |
| Live updates | WebSocket |
| Dashboard | React Flow, compiled and embedded in the binary |
| Distribution | Native release binaries |

The compiled web UI is served directly by the Rust process. Frontend development may use Node.js tooling, but end users do not need a Node.js runtime.

## 5. Agent API

Start with six essential MCP tools, also accessible through the service API.

```python
create_project(goal)
create_tasks(tasks, dependencies)
get_ready_tasks(project_id)
claim_task(task_id)
complete_task(task_id, result)
update_plan(project_id, changes)
```

Illustrative task fields include a stable identifier, title, description, dependencies, status, assignee, result and artifact references.

Suggested lifecycle:

```text
pending -> ready -> running -> completed
                      |
                      +-> failed
```

A pending task becomes ready when its required dependencies are satisfied. Claims must be atomic, preventing multiple workers from unintentionally taking the same task. Failed tasks can be retried or trigger an agent to propose a revised plan.

Plan edits must preserve DAG acyclicity and respect active task claims. Completed results should remain available for provenance and reuse. A task may reference relevant upstream outputs rather than requiring the full plan in every model context.

Exact tool schemas and retry, lease and mutation semantics remain to be designed.

## 6. Browser interface

The UI is an observation and intervention layer, not a workflow designer that must be manually configured before an agent can start.

- Live DAG with task nodes and dependency edges.
- Pending, ready, running, completed and failed statuses.
- Task details, responsible worker, results and artifacts.
- Project progress and execution history.
- Human inspection, approval, retries and plan changes where supported.

The agent creates and maintains the work graph. Humans do not need to draw it themselves.

## 7. Installation and distribution

Ship the server and dashboard as one self-contained executable.

Target platforms: Linux, macOS and Windows.

Proposed installation channels:

```bash
brew install agentplan
cargo install agentplan
pip install agentplan
```

GitHub Releases can provide precompiled binaries for supported operating systems and architectures. GitHub Actions can automate release builds and distribution.

Prefer downloadable binaries and Homebrew initially. Cargo and pip distribution can follow. These commands illustrate the intended user experience; packages have not been published and the name has not been reserved.

### First run

```bash
agentplan init
agentplan start
```

The service starts locally and opens the dashboard, for example at `http://localhost:7842`.

### Agent connection

```bash
agentplan mcp
```

Optional setup commands can configure supported agent clients automatically:

```bash
agentplan setup claude
agentplan setup codex
agentplan setup cursor
```

The precise integration methods will depend on each client's supported MCP configuration.

There should be no required Docker installation, external database, Node.js runtime or AgentPlan-specific model credentials.

## 8. MVP scope

1. Native executable with embedded web UI.
2. Persistent DAG creation, editing and validation.
3. Task readiness, claiming, completion and result storage.
4. MCP and REST access for external agents.
5. Live browser dashboard.
6. Basic automatic agent configuration.
7. Native installation for common desktop platforms.

Avoid built-in model inference, a custom agent framework, complex organizational hierarchies or a distributed database in the first version.

## 9. Evaluation

Compare agents using AgentPlan with the same agents using their ordinary planning tools, controlling for model, task, tools and execution conditions.

Primary metrics:

- Total input and output tokens.
- End-to-end execution latency.
- Task completion and correctness rate.

Secondary metrics:

- Duplicate task execution.
- Recovery after context resets and interruptions.
- Parallel utilization and dependency scheduling overhead.
- Replanning cost and amount of work reused.

Rust and the local database should minimize coordination overhead, but the end-to-end benefit must be benchmarked rather than assumed. Model latency may dominate many workloads.

## 10. Existing reference projects

| Project | Relevant capability |
|---|---|
| [Beads](https://github.com/gastownhall/beads) | Persistent dependency-aware task tracking |
| [Beads Rust](https://github.com/Dicklesworthstone/beads_rust) | Native local task tracker |
| [Bead Forge](https://github.com/jedarden/bead-forge) | Concurrent task claiming and coordination |
| [Zeph](https://github.com/bug-ops/zeph) | Rust agent orchestration with dynamic task graphs |
| [Orca DAG](https://github.com/ZinkLu/Orca-Orchestration) | Agent-created plans and visual parallel execution |
| [FlowAgent](https://github.com/memory-overflow/flowagent) | Dynamic DAG execution with a web UI |
| [Plandeck](https://github.com/OthmanAdi/plandeck) | Persistent visual agent planning board |

The underlying idea already exists in several forms. The proposed differentiation is a small, general-purpose, runtime-independent optimization utility with a simple installation and integration experience. These projects were reviewed through their documentation, not benchmarked or tested.

## 11. Longer-term direction

AgentPlan should remain useful for any agent and any task domain. Integration with other memory or retrieval systems, including ReasonGraph, may be considered later, without becoming a requirement.

The central principle is to let agents handle intelligence while deterministic software handles the structure and coordination of their work.
