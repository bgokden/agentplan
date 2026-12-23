import { useEffect, useState, type FormEvent } from 'react'
import { ago, api, duration, keyOf, needsApproval, type Change, type PlanEvent, type Task } from './api'

const VERB: Record<string, string> = {
  project_created: 'created the project',
  task_created: 'added',
  task_updated: 'edited',
  task_removed: 'removed',
  task_ready: 'is ready',
  task_claimed: 'started',
  task_completed: 'completed',
  task_failed: 'failed',
  task_retried: 'queued a retry of',
  task_released: 'released',
  task_approved: 'approved',
  lease_expired: 'lease expired, back in the queue',
  lease_renewed: 'extended the lease on',
  dependency_added: 'added a dependency to',
  dependency_removed: 'removed a dependency from',
}
/** Things that happen to a task, as opposed to things someone does. */
const PASSIVE = new Set(['task_ready', 'lease_expired'])

function useNow() {
  const [now, setNow] = useState(Date.now)
  useEffect(() => {
    const t = setInterval(() => setNow(Date.now()), 1000)
    return () => clearInterval(t)
  }, [])
  return now
}

function EventRow({ e, now, name }: { e: PlanEvent; now: number; name?: React.ReactNode }) {
  const verb = VERB[e.kind] ?? e.kind
  return (
    <li>
      <span>
        {PASSIVE.has(e.kind) ? <>{name ?? 'Task'} {verb}</> : <><b>{e.actor}</b> {verb} {name ?? (e.task_id && 'this task')}</>}
      </span>
      <time dateTime={new Date(e.at).toISOString()} title={new Date(e.at).toLocaleString()}>{ago(e.at, now)}</time>
    </li>
  )
}

export function History({ events, tasks, onSelect, onMore }: {
  events: PlanEvent[]
  tasks: Task[]
  onSelect: (id: string) => void
  onMore?: () => void
}) {
  const now = useNow()
  const titles = new Map(tasks.map((t) => [t.id, t.title]))
  const name = (e: PlanEvent) => {
    if (!e.task_id) return ''
    const title = titles.get(e.task_id)
    return title
      ? <button className="link" onClick={() => onSelect(e.task_id!)}>{title}</button>
      : <em>{keyOf(e.task_id)}</em>
  }
  return (
    <>
      <h3>History</h3>
      <ol className="events">{events.map((e) => <EventRow key={e.id} e={e} now={now} name={name(e)} />)}</ol>
      {onMore && <button onClick={onMore}>Show older</button>}
    </>
  )
}

export function TaskPanel({ task, tasks, projectId, latestEvent, onSelect, onChange, onApprove, onRelease }: {
  task: Task
  tasks: Task[]
  projectId: string
  /** Newest event in the project; the task's history is refetched when it changes. */
  latestEvent?: number
  onSelect: (id?: string) => void
  onChange: (c: Change[]) => Promise<boolean>
  onApprove: () => void
  onRelease: () => void
}) {
  const now = useNow()
  const [editing, setEditing] = useState(false)
  const [confirming, setConfirming] = useState(false)
  const [events, setEvents] = useState<PlanEvent[]>([])
  useEffect(() => {
    let stale = false
    // On failure the last known history stays up; the app shows connection problems.
    api.taskEvents(projectId, task.id).then((e) => { if (!stale) setEvents(e) }, () => {})
    return () => { stale = true }
  }, [projectId, task.id, latestEvent])
  const editable = task.status !== 'running' && task.status !== 'completed'
  const dependents = tasks.filter((t) => t.depends_on?.includes(task.id))
  const byId = new Map(tasks.map((t) => [t.id, t]))

  if (editing && editable) {
    return <TaskForm task={task} tasks={tasks} onSave={onChange} onClose={() => setEditing(false)} />
  }
  return (
    <>
      <div className="panel-top">
        <span className="pill" data-status={task.status}><i /> {task.status}</span>
        <button className="link" onClick={() => onSelect(undefined)}>Close</button>
      </div>
      <h3>{task.title}</h3>
      <code className="id">{task.id}</code>

      {needsApproval(task) && (
        <div className="gate">
          <p>This task will not start until you approve it.</p>
          <button className="primary" onClick={onApprove}>Approve</button>
        </div>
      )}

      {task.approved_at && task.status === 'ready' && (
        <p className="note" role="status">
          Approved and ready to start. If the agent has stopped and doesn't pick this up, tell it to continue.
        </p>
      )}

      <div className="actions">
        {task.status === 'failed' && (
          <button className="primary" onClick={() => onChange([{ op: 'retry_task', task_id: task.id }])}>Retry</button>
        )}
        {task.status === 'running' && (
          <button onClick={onRelease} title="Return the task to the queue and reject this worker's result">Take back from worker</button>
        )}
        {editable && <button onClick={() => setEditing(true)}>Edit</button>}
        {editable && (dependents.length ? (
          <button disabled title={`Needed by ${dependents.map((d) => d.title).join(', ')}`}>Remove</button>
        ) : confirming ? (
          <button className="danger" onBlur={() => setConfirming(false)} autoFocus
            onClick={() => onChange([{ op: 'remove_task', task_id: task.id }])}>Confirm removal</button>
        ) : (
          <button onClick={() => setConfirming(true)}>Remove</button>
        ))}
      </div>

      <dl>
        {task.assignee && <><dt>{task.status === 'running' ? 'Worker' : 'Last worker'}</dt><dd>{task.assignee}</dd></>}
        {task.attempts > 0 && <><dt>Attempts</dt><dd>{task.attempts}</dd></>}
        {task.started_at && (task.finished_at || task.status === 'running') && (
          <><dt>Time</dt><dd>{duration((task.finished_at ?? now) - task.started_at)}</dd></>
        )}
        {task.lease_expires_at && <><dt>Lease ends in</dt><dd>{duration(task.lease_expires_at - now)}</dd></>}
        {task.approved_at && <><dt>Approved</dt><dd>{ago(task.approved_at, now)}</dd></>}
      </dl>

      {task.result && (
        <section>
          <h4>{task.status === 'completed' ? 'Result' : 'Failure report'}</h4>
          <pre>{task.result}</pre>
        </section>
      )}
      {!!task.artifacts?.length && (
        <section>
          <h4>Artifacts</h4>
          <ul className="plain">
            {task.artifacts.map((a) => (
              <li key={a}>{/^https?:\/\//.test(a) ? <a href={a} target="_blank" rel="noreferrer">{a}</a> : <code>{a}</code>}</li>
            ))}
          </ul>
        </section>
      )}
      {task.description && <section><h4>Instructions</h4><pre>{task.description}</pre></section>}
      <Links title="Depends on" tasks={(task.depends_on ?? []).map((d) => byId.get(d)!).filter(Boolean)} onSelect={onSelect} />
      <Links title="Needed by" tasks={dependents} onSelect={onSelect} />
      {events.length > 0 && (
        <section>
          <h4>History</h4>
          <ol className="events">{events.map((e) => <EventRow key={e.id} e={e} now={now} />)}</ol>
        </section>
      )}
    </>
  )
}

function Links({ title, tasks, onSelect }: { title: string; tasks: Task[]; onSelect: (id: string) => void }) {
  if (!tasks.length) return null
  return (
    <section>
      <h4>{title}</h4>
      <ul className="plain">
        {tasks.map((t) => (
          <li key={t.id} data-status={t.status}><i /> <button className="link" onClick={() => onSelect(t.id)}>{t.title}</button></li>
        ))}
      </ul>
    </section>
  )
}

export function TaskForm({ task, tasks, onSave, onClose }: {
  task?: Task
  tasks: Task[]
  onSave: (c: Change[]) => Promise<boolean>
  onClose: () => void
}) {
  const [title, setTitle] = useState(task?.title ?? '')
  const [description, setDescription] = useState(task?.description ?? '')
  const [deps, setDeps] = useState(new Set(task?.depends_on))
  const [gate, setGate] = useState(!!task?.requires_approval)

  // The task as it was when the form opened. Only what the user changed is
  // sent, so edits an agent makes in the meantime are not overwritten.
  const [before] = useState(task)

  const save = async (e: FormEvent) => {
    e.preventDefault()
    const fields = { title, description, depends_on: [...deps], requires_approval: gate }
    if (!before) {
      if (await onSave([{ op: 'add_task', ...fields }])) onClose()
      return
    }
    const old = before.depends_on ?? []
    const edit: Change = { op: 'update_task', task_id: before.id }
    if (title !== before.title) edit.title = title
    if (description !== (before.description ?? '')) edit.description = description
    if (old.length !== deps.size || old.some((d) => !deps.has(d))) edit.depends_on = [...deps]
    if (gate !== !!before.requires_approval) edit.requires_approval = gate
    if (Object.keys(edit).length === 2 || (await onSave([edit]))) onClose()
  }
  const toggle = (id: string) => setDeps((d) => {
    const next = new Set(d)
    if (!next.delete(id)) next.add(id)
    return next
  })
  const others = tasks.filter((t) => t.id !== task?.id)
  return (
    <form onSubmit={save}>
      <h3>{task ? 'Edit task' : 'New task'}</h3>
      <label>Title<input value={title} onChange={(e) => setTitle(e.target.value)} required maxLength={300} autoFocus /></label>
      <label>Instructions<textarea value={description} onChange={(e) => setDescription(e.target.value)} rows={7} /></label>
      {others.length > 0 && (
        <fieldset>
          <legend>Depends on</legend>
          <div className="choices">
            {others.map((t) => (
              <label key={t.id} className="check">
                <input type="checkbox" checked={deps.has(t.id)} onChange={() => toggle(t.id)} /> {t.title}
              </label>
            ))}
          </div>
        </fieldset>
      )}
      <label className="check">
        <input type="checkbox" checked={gate} disabled={task?.requires_approval} onChange={(e) => setGate(e.target.checked)} />
        Wait for my approval before starting
      </label>
      <div className="actions">
        <button className="primary">Save</button>
        <button type="button" onClick={onClose}>Cancel</button>
      </div>
    </form>
  )
}
