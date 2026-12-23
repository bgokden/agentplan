import dagre from '@dagrejs/dagre'
import {
  Background, Controls, Handle, Position, ReactFlow, useNodesInitialized, useReactFlow, ReactFlowProvider,
  type Edge, type Node, type NodeProps,
} from '@xyflow/react'
import { memo, useEffect, useMemo } from 'react'
import { keyOf, needsApproval, type Task } from './api'

const WIDTH = 220
const HEIGHT = 84
const GAP = 22

type TaskNode = Node<{ task: Task }, 'task'>

const TaskCard = memo(({ data: { task }, selected }: NodeProps<TaskNode>) => {
  const gated = needsApproval(task)
  return (
    <div className="node" data-status={task.status} data-gated={gated} data-selected={selected}>
      <Handle type="target" position={Position.Left} isConnectable={false} />
      <span className="node-status">
        <i /> {gated ? 'needs approval' : task.status}
        {task.attempts > 1 && <span> · attempt {task.attempts}</span>}
      </span>
      <strong title={task.title}>{task.title}</strong>
      <span className="node-foot">{task.status === 'running' ? task.assignee : keyOf(task.id)}</span>
      <Handle type="source" position={Position.Right} isConnectable={false} />
    </div>
  )
})

const nodeTypes = { task: TaskCard }

/** Positions depend only on the shape of the graph, so status updates never move nodes. */
function useLayout(tasks: Task[]) {
  const shape = JSON.stringify(tasks.map((t) => [t.id, t.depends_on ?? []]))
  return useMemo(() => {
    const g = new dagre.graphlib.Graph()
    g.setGraph({ rankdir: 'LR', nodesep: GAP, ranksep: 70 })
    g.setDefaultEdgeLabel(() => ({}))
    const list = JSON.parse(shape) as [string, string[]][]
    const linked = new Set(list.flatMap(([id, deps]) => (deps.length ? [id, ...deps] : [])))
    for (const id of linked) g.setNode(id, { width: WIDTH, height: HEIGHT })
    for (const [id, deps] of list) for (const d of deps) g.setEdge(d, id)
    dagre.layout(g)
    const at = new Map<string, { x: number; y: number }>()
    let bottom = 0
    for (const id of linked) {
      const n = g.node(id)
      at.set(id, { x: n.x - WIDTH / 2, y: n.y - HEIGHT / 2 })
      bottom = Math.max(bottom, n.y + HEIGHT / 2 + GAP * 2)
    }
    // Dagre would stack unconnected tasks in one tall column; use a grid instead.
    const loose = list.filter(([id]) => !linked.has(id))
    const columns = Math.max(1, Math.ceil(Math.sqrt(loose.length / 2)))
    loose.forEach(([id], i) => at.set(id, {
      x: (i % columns) * (WIDTH + GAP),
      y: bottom + Math.floor(i / columns) * (HEIGHT + GAP),
    }))
    return { shape, at }
  }, [shape])
}

interface Props {
  tasks: Task[]
  selected?: string
  onSelect: (id?: string) => void
}

function Flow({ tasks, selected, onSelect }: Props) {
  const { shape, at } = useLayout(tasks)
  const nodes: TaskNode[] = tasks.map((task) => ({
    id: task.id, type: 'task', position: at.get(task.id)!, data: { task }, selected: task.id === selected,
    // Sizes are fixed, so report them as measured instead of waiting for React Flow to do it.
    width: WIDTH, height: HEIGHT, measured: { width: WIDTH, height: HEIGHT }, ariaLabel: `${task.title}, ${task.status}`,
  }))
  const status = new Map(tasks.map((t) => [t.id, t.status]))
  const edges: Edge[] = tasks.flatMap((t) =>
    (t.depends_on ?? []).map((d) => ({
      id: `${d}>${t.id}`, source: d, target: t.id, focusable: false,
      animated: t.status === 'running',
      className: [status.get(d) === 'completed' ? 'met' : '', selected === d || selected === t.id ? 'near' : ''].join(' '),
    })),
  )
  const { fitView } = useReactFlow()
  const ready = useNodesInitialized()
  useEffect(() => {
    if (ready) fitView({ padding: '24px', maxZoom: 1, duration: 200 })
  }, [ready, shape, fitView])

  return (
    <ReactFlow
      nodes={nodes} edges={edges} nodeTypes={nodeTypes} minZoom={0.1}
      nodesDraggable={false} nodesConnectable={false} deleteKeyCode={null}
      onNodeClick={(_, n) => onSelect(n.id)} onPaneClick={() => onSelect(undefined)}
      onNodesChange={(cs) => {
        // Keyboard selection (Tab, then Enter) arrives here rather than as a click.
        for (const c of cs) if (c.type === 'select' && c.selected) onSelect(c.id)
      }}
    >
      <Background gap={22} />
      <Controls showInteractive={false} />
    </ReactFlow>
  )
}

export function Graph(props: Props) {
  return (
    <div className="graph">
      {props.tasks.length ? (
        <ReactFlowProvider><Flow {...props} /></ReactFlowProvider>
      ) : (
        <p className="placeholder">Waiting for the agent to add tasks.</p>
      )}
    </div>
  )
}
