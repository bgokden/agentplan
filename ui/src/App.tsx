import { useCallback, useEffect, useRef, useState } from 'react'
import { api, live, type Change, type Plan, type PlanEvent, type Project, type Status } from './api'
import { Graph } from './Graph'
import { History, TaskForm, TaskPanel } from './Panel'

const ORDER: Status[] = ['completed', 'running', 'ready', 'failed', 'pending']
const STATE_LABEL: Record<Project['state'], string> = {
  empty: 'No tasks yet',
  active: 'In progress',
  awaiting_approval: 'Waiting for your approval',
  blocked: 'Blocked by a failure',
  completed: 'Completed',
}

const total = (p: Project) => ORDER.reduce((n, s) => n + p.counts[s], 0)

function useHashProject() {
  const read = () => location.hash.slice(1) || undefined
  const [id, setId] = useState(read)
  useEffect(() => {
    const update = () => setId(read())
    addEventListener('hashchange', update)
    return () => removeEventListener('hashchange', update)
  }, [])
  return id
}

export function App() {
  const chosen = useHashProject()
  const [projects, setProjects] = useState<Project[]>()
  const [plan, setPlan] = useState<Plan>()
  const [events, setEvents] = useState<PlanEvent[]>([])
  const [connected, setConnected] = useState(true)
  const [selected, setSelected] = useState<string>()
  const [adding, setAdding] = useState(false)
  const [expiry, setExpiry] = useState<number | null>(null)
  const [error, setError] = useState<string>()

  // Fall back to the latest project if the chosen one has been deleted.
  const known = !projects || projects.some((p) => p.id === chosen)
  const projectId = chosen && known ? chosen : projects?.[0]?.id
  const current = useRef(projectId)
  current.current = projectId

  /** Whether the open plan is out of date, or only the project list. */
  const planStale = useRef(true)
  const loading = useRef(false)
  const again = useRef(false)
  const load = useCallback(async () => {
    // One load at a time, so that an old response never replaces a newer one.
    again.current = true
    if (loading.current) return
    loading.current = true
    while (again.current) {
      again.current = false
      const withPlan = planStale.current
      planStale.current = false
      try {
        const list = await api.projects()
        setProjects(list)
        const id = current.current
        if (!withPlan || !id || !list.some((p) => p.id === id)) continue
        const [p, e] = await Promise.all([api.plan(id), api.events(id)])
        if (current.current !== id) continue
        setPlan(p)
        setEvents((old) => {
          // Keep older pages the user loaded, unless so much happened that there is a gap.
          const oldest = e[e.length - 1]?.id
          const joined = old.some((o) => o.project_id === id && o.id === oldest)
          return joined ? [...e, ...old.filter((o) => o.id < oldest)] : e
        })
      } catch (e) {
        if (withPlan) planStale.current = true
        setError((e as Error).message)
      }
    }
    loading.current = false
  }, [])

  // One agent action emits several events; fold them into a single refresh.
  const timer = useRef<number>(undefined)
  const refresh = useCallback((changed?: string) => {
    if (!changed || changed === current.current) planStale.current = true
    clearTimeout(timer.current)
    timer.current = window.setTimeout(load, 60)
  }, [load])

  useEffect(() => live(refresh, setConnected), [refresh])
  useEffect(() => {
    // Checked again on reconnect, since the server may have restarted with other options.
    if (connected) api.health().then((h) => setExpiry(h.delete_after_days), () => {})
  }, [connected])
  useEffect(() => {
    setSelected(undefined)
    setAdding(false)
    setPlan((p) => (p?.id === projectId ? p : undefined))
    setEvents([])
    planStale.current = true
    if (projectId) load()
  }, [projectId, load])

  const act = async (work: () => Promise<unknown>) => {
    try {
      await work()
      setError(undefined)
      refresh()
      return true
    } catch (e) {
      setError((e as Error).message)
      // It may have failed because this page is out of date.
      refresh()
      return false
    }
  }
  const change = (changes: Change[]) => act(() => api.change(projectId!, changes))

  const showOlder = async () => {
    const last = events[events.length - 1]
    try {
      const more = await api.events(last.project_id, last.id)
      setEvents((e) => (e[e.length - 1]?.id === last.id ? [...e, ...more] : e))
    } catch (e) {
      setError((e as Error).message)
    }
  }

  const task = plan?.tasks.find((t) => t.id === selected)
  const select = (id?: string) => {
    setAdding(false)
    setSelected(id)
  }

  return (
    <div className="app">
      <nav className="sidebar" aria-label="Projects">
        <h1>AgentPlan</h1>
        <ul>
          {projects?.map((p) => (
            <li key={p.id}>
              <a href={`#${p.id}`} aria-current={p.id === projectId ? 'page' : undefined}>
                <span className="goal">{p.goal}</span>
                <Meter project={p} />
                <span className="meta">
                  {p.counts.completed}/{total(p)} · {STATE_LABEL[p.state]}
                </span>
              </a>
            </li>
          ))}
        </ul>
        {expiry && (
          <p className="expiry">Projects are deleted after {expiry === 1 ? 'a day' : `${expiry} days`} without changes.</p>
        )}
        <p className="connection" data-on={connected}>
          {connected ? 'Live' : 'Disconnected, retrying… If the server has stopped, run “agentplan start”.'}
        </p>
      </nav>

      {error && (
        <div className="error" role="alert">
          {error}
          <button onClick={() => setError(undefined)}>Dismiss</button>
        </div>
      )}

      {plan ? (
        <>
          <main>
            <header>
              <div className="heading">
                <h2>{plan.goal}</h2>
                <p className="meta">
                  <strong data-state={plan.state}>{STATE_LABEL[plan.state]}</strong>
                  {plan.workspace && <span title="Where the plan was created">{plan.workspace}</span>}
                </p>
              </div>
              <button onClick={() => { setSelected(undefined); setAdding(true) }}>Add task</button>
              <DeleteProject key={plan.id} project={plan} onDelete={() => act(() => api.deleteProject(plan.id))} />
            </header>
            <ul className="legend" aria-label="Task counts">
              {ORDER.map((s) => (
                <li key={s} data-status={s} data-zero={!plan.counts[s]}>
                  <i /> {plan.counts[s]} {s}
                </li>
              ))}
            </ul>
            <Graph key={plan.id} tasks={plan.tasks} selected={selected} onSelect={select} />
          </main>
          <aside aria-label={adding ? 'New task' : task ? 'Task' : 'History'}>
            {adding ? (
              <TaskForm tasks={plan.tasks} onSave={change} onClose={() => setAdding(false)} />
            ) : task ? (
              <TaskPanel
                key={task.id}
                task={task}
                tasks={plan.tasks}
                projectId={plan.id}
                latestEvent={events[0]?.id}
                onSelect={select}
                onChange={change}
                onApprove={() => act(() => api.approve(task))}
                onRelease={() => act(() => api.release(task.id))}
              />
            ) : (
              <History
                events={events}
                tasks={plan.tasks}
                onSelect={select}
                onMore={events.length && events[events.length - 1].kind !== 'project_created' ? showOlder : undefined}
              />
            )}
          </aside>
        </>
      ) : (
        projects?.length === 0 && <Welcome />
      )}
    </div>
  )
}

function DeleteProject({ project, onDelete }: { project: Project; onDelete: () => Promise<boolean> }) {
  const dialog = useRef<HTMLDialogElement>(null)
  const { running } = project.counts
  const tasks = total(project)
  return (
    <>
      <button onClick={() => dialog.current?.showModal()}>Delete project</button>
      <dialog ref={dialog} aria-labelledby="delete-title">
        <h3 id="delete-title">Delete this project?</h3>
        <p className="goal">{project.goal}</p>
        <p>
          {tasks > 0 ? `Its ${tasks} ${tasks === 1 ? 'task' : 'tasks'}, results and history` : 'Its history'} will be
          permanently deleted. Files the agent created are not touched.
        </p>
        {running > 0 && (
          <p className="warning">
            {running === 1 ? '1 task is' : `${running} tasks are`} still running. Deleting won't stop the agent, but it
            can no longer save its results here.
          </p>
        )}
        <div className="actions">
          <button autoFocus onClick={() => dialog.current?.close()}>Cancel</button>
          <button className="danger" onClick={async () => { await onDelete(); dialog.current?.close() }}>Delete project</button>
        </div>
      </dialog>
    </>
  )
}

function Meter({ project }: { project: Project }) {
  return (
    <span className="meter" aria-hidden>
      {ORDER.map((s) => project.counts[s] > 0 && <i key={s} data-status={s} style={{ flexGrow: project.counts[s] }} />)}
    </span>
  )
}

function Welcome() {
  return (
    <main className="welcome">
      <h2>Connect an agent to see its plan here</h2>
      <pre>agentplan setup claude{'\n'}agentplan setup codex{'\n'}agentplan setup cursor</pre>
      <p>Start a new agent session and ask for something with a few steps, for example:</p>
      <blockquote>Use AgentPlan to plan and carry out a dependency upgrade for this repo.</blockquote>
      <p>The plan shows up on this page as soon as the agent creates it.</p>
    </main>
  )
}
