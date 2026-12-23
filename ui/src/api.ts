export type Status = 'pending' | 'ready' | 'running' | 'completed' | 'failed'
export type Counts = Record<Status, number>

export interface Project {
  id: string
  goal: string
  workspace?: string
  state: 'empty' | 'active' | 'awaiting_approval' | 'blocked' | 'completed'
  counts: Counts
  created_at: number
  updated_at: number
}

export interface Task {
  id: string
  title: string
  description?: string
  status: Status
  depends_on?: string[]
  requires_approval?: boolean
  approved_at?: number
  assignee?: string
  lease_expires_at?: number
  attempts: number
  result?: string
  artifacts?: string[]
  started_at?: number
  finished_at?: number
}

export interface Plan extends Project {
  tasks: Task[]
}

export interface PlanEvent {
  id: number
  project_id: string
  task_id?: string
  kind: string
  actor: string
  at: number
}

export type Change = { op: string; [field: string]: unknown }

async function call<T>(path: string, body?: unknown, method = body === undefined ? 'GET' : 'POST'): Promise<T> {
  const res = await fetch(`/api${path}`, { method, body: JSON.stringify(body) })
  const data = await res.json().catch(() => null)
  if (!res.ok) throw new Error(data?.error ?? `Request failed (${res.status})`)
  return data as T
}

export const api = {
  health: () => call<{ delete_after_days: number | null }>('/health'),
  projects: () => call<Project[]>('/projects'),
  plan: (id: string) => call<Plan>(`/projects/${id}`),
  events: (id: string, before?: number) =>
    call<PlanEvent[]>(`/projects/${id}/events?brief=true&limit=100${before ? `&before=${before}` : ''}`),
  taskEvents: (id: string, task: string) =>
    call<PlanEvent[]>(`/projects/${id}/events?brief=true&limit=500&task_id=${task}`),
  change: (id: string, changes: Change[]) => call<Plan>(`/projects/${id}/changes`, { changes, actor: 'human' }),
  deleteProject: (id: string) => call(`/projects/${id}`, undefined, 'DELETE'),
  /** Sends what was on screen, so the server can refuse if the task has been edited since. */
  approve: ({ id, title, description = '', depends_on = [] }: Task) =>
    call(`/tasks/${id}/approve`, { seen: { title, description, depends_on } }),
  release: (task: string) => call(`/tasks/${task}/release`, {}),
}

/** Calls `onEvent(projectId)` on each change, or with no ID when anything may have changed. */
export function live(onEvent: (projectId?: string) => void, onStatus: (connected: boolean) => void) {
  let socket: WebSocket
  let timer: number | undefined
  let closed = false
  const connect = () => {
    socket = new WebSocket(`${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}/api/live`)
    socket.onopen = () => {
      onStatus(true)
      onEvent()
    }
    socket.onmessage = (m) => onEvent(JSON.parse(m.data).project_id)
    socket.onclose = () => {
      if (closed) return
      onStatus(false)
      timer = window.setTimeout(connect, 1000)
    }
  }
  connect()
  return () => {
    closed = true
    clearTimeout(timer)
    socket.close()
  }
}

export const keyOf = (id: string) => id.slice(id.indexOf('.') + 1)
export const needsApproval = (t: Task) => !!t.requires_approval && !t.approved_at && t.status === 'pending'

export function ago(ms: number, now = Date.now()) {
  const s = Math.max(0, Math.round((now - ms) / 1000))
  if (s < 5) return 'just now'
  if (s < 60) return `${s}s ago`
  if (s < 3600) return `${Math.floor(s / 60)}m ago`
  if (s < 86400) return `${Math.floor(s / 3600)}h ago`
  return new Date(ms).toLocaleDateString()
}

export function duration(ms: number) {
  const s = Math.max(0, Math.round(ms / 1000))
  if (s < 60) return `${s}s`
  if (s < 3600) return `${Math.floor(s / 60)}m ${s % 60}s`
  return `${Math.floor(s / 3600)}h ${Math.floor((s % 3600) / 60)}m`
}
