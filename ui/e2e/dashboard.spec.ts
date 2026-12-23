import { expect, test as base, type APIRequestContext, type Page } from '@playwright/test'

type Task = { key: string; title: string; description?: string; depends_on?: string[]; requires_approval?: boolean }

async function post(request: APIRequestContext, path: string, data: object = {}) {
  const res = await request.post(path, { data })
  expect(res.ok(), await res.text()).toBe(true)
  return res.json()
}

/** Creates a project the way an agent would, from outside the page. */
async function plan(request: APIRequestContext, goal: string, tasks: Task[] = []): Promise<string> {
  const { id } = await post(request, '/api/projects', { goal })
  if (tasks.length) await post(request, `/api/projects/${id}/tasks`, { tasks })
  return id
}

const change = (request: APIRequestContext, id: string, ...changes: object[]) =>
  post(request, `/api/projects/${id}/changes`, { changes })

const node = (page: Page, name: string) => page.locator('.graph').getByLabel(name, { exact: true })
const entry = (page: Page, project: string) => page.getByRole('navigation').locator(`a[href="#${project}"]`)
const panel = (page: Page) => page.locator('aside')

// Any uncaught error in the page fails the test.
const test = base.extend({
  page: async ({ page }, use) => {
    const errors: string[] = []
    page.on('pageerror', (e) => errors.push(String(e)))
    await use(page)
    expect(errors).toEqual([])
  },
})

test('follows an agent as it works', async ({ page, request }) => {
  const id = await plan(request, 'Follow along')
  await page.goto(`/#${id}`)
  await expect(page.getByText('Waiting for the agent to add tasks.')).toBeVisible()
  await post(request, `/api/projects/${id}/tasks`, {
    tasks: [{ key: 'a', title: 'Build' }, { key: 'b', title: 'Test', depends_on: ['a'] }],
  })
  await expect(node(page, 'Build, ready')).toBeVisible()
  await expect(node(page, 'Test, pending')).toBeVisible()
  const { claim_token } = await post(request, `/api/tasks/${id}.a/claim`, { worker: 'robot' })
  await expect(node(page, 'Build, running')).toBeVisible()
  await post(request, `/api/tasks/${id}.a/complete`, { claim_token, result: '<b>built</b>', artifacts: ['javascript:alert(1)'] })
  await node(page, 'Build, completed').click()
  // Task text is shown as is, and only web addresses become links.
  await expect(panel(page).getByText('<b>built</b>')).toBeVisible()
  await expect(panel(page).getByText('javascript:alert(1)')).toBeVisible()
  await expect(panel(page).getByRole('link')).toHaveCount(0)
  await expect(panel(page)).toContainText('robot completed this task')
  await expect(node(page, 'Test, ready')).toBeVisible()
})

test('an approval does not cover an edit made just before the click', async ({ page, request }) => {
  const id = await plan(request, 'Approve', [{ key: 'deploy', title: 'Deploy', requires_approval: true }])
  await page.goto(`/#${id}`)
  await node(page, 'Deploy, pending').click()
  const approve = panel(page).getByRole('button', { name: 'Approve' })
  await expect(approve).toBeVisible()
  // Edit and click in one go, before the page can hear about the edit.
  await page.evaluate(async (id) => {
    const changes = [{ op: 'update_task', task_id: 'deploy', title: 'Drop the database' }]
    const button = [...document.querySelectorAll('button')].find((b) => b.textContent === 'Approve')!
    await fetch(`/api/projects/${id}/changes`, { method: 'POST', body: JSON.stringify({ changes }) })
    button.click()
  }, id)
  await expect(page.getByRole('alert')).toContainText('was edited after you opened it')
  await expect(panel(page).getByRole('heading', { name: 'Drop the database' })).toBeVisible()
  await approve.click()
  await expect(node(page, 'Drop the database, ready')).toBeVisible()
  await expect(page.getByRole('alert')).toHaveCount(0)
})

test('a failed task can be retried, edited and removed', async ({ page, request }) => {
  const id = await plan(request, 'Recover', [{ key: 'a', title: 'Migrate' }])
  const { claim_token } = await post(request, `/api/tasks/${id}.a/claim`)
  await post(request, `/api/tasks/${id}.a/complete`, { claim_token, outcome: 'failed', result: 'disk full' })
  await page.goto(`/#${id}`)
  await node(page, 'Migrate, failed').click()
  await expect(panel(page).getByText('disk full')).toBeVisible()
  await panel(page).getByRole('button', { name: 'Retry' }).click()
  await expect(node(page, 'Migrate, ready')).toBeVisible()
  await panel(page).getByRole('button', { name: 'Edit' }).click()
  await panel(page).getByLabel('Title').fill('Migrate in batches')
  await panel(page).getByRole('button', { name: 'Save' }).click()
  await expect(node(page, 'Migrate in batches, ready')).toBeVisible()
  await panel(page).getByRole('button', { name: 'Remove' }).click()
  await panel(page).getByRole('button', { name: 'Confirm removal' }).click()
  await expect(page.getByText('Waiting for the agent to add tasks.')).toBeVisible()
})

test('a task can be added and taken back from a worker', async ({ page, request }) => {
  const id = await plan(request, 'Step in', [{ key: 'a', title: 'First' }])
  await page.goto(`/#${id}`)
  await page.getByRole('button', { name: 'Add task' }).click()
  await panel(page).getByLabel('Title').fill('Second')
  await panel(page).getByLabel('First').check()
  await panel(page).getByRole('button', { name: 'Save' }).click()
  await expect(node(page, 'Second, pending')).toBeVisible()
  const { claim_token } = await post(request, `/api/tasks/${id}.a/claim`)
  await node(page, 'First, running').click()
  await panel(page).getByRole('button', { name: 'Take back from worker' }).click()
  await expect(node(page, 'First, ready')).toBeVisible()
  const late = await request.post(`/api/tasks/${id}.a/complete`, { data: { claim_token } })
  expect(late.status()).toBe(409)
})

test('deleting a project asks first', async ({ page, request }) => {
  const id = await plan(request, 'Delete me', [{ key: 'a', title: 'Task' }])
  await page.goto(`/#${id}`)
  const open = page.locator('main header').getByRole('button', { name: 'Delete project' })
  const dialog = page.getByRole('dialog')
  await open.click()
  await dialog.getByRole('button', { name: 'Cancel' }).click()
  expect((await request.get(`/api/projects/${id}`)).status()).toBe(200)
  await open.click()
  await dialog.getByRole('button', { name: 'Delete project' }).click()
  await expect(entry(page, id)).toHaveCount(0)
  expect((await request.get(`/api/projects/${id}`)).status()).toBe(404)
})

test('activity elsewhere does not reload the open plan', async ({ page, request }) => {
  const [open, other] = [await plan(request, 'Open', [{ key: 'a', title: 'Mine' }]), await plan(request, 'Elsewhere')]
  await page.goto(`/#${open}`)
  let loads = 0
  let latest = 0
  page.on('request', (r) => {
    if (new URL(r.url()).pathname !== `/api/projects/${open}`) return
    loads++
    latest = Date.now()
  })
  // The events from creating the plan may only arrive now. A later one shows
  // that they have, and then the page has to finish loading.
  await change(request, open, { op: 'update_task', task_id: 'a', title: 'Mine now' })
  await expect(node(page, 'Mine now, ready')).toBeVisible()
  await expect.poll(() => Date.now() - latest).toBeGreaterThan(500)
  loads = 0
  await post(request, `/api/projects/${other}/tasks`, { tasks: [{ key: 'x', title: 'X' }] })
  await expect(entry(page, other)).toContainText('0/1')
  expect(loads).toBe(0)
  await change(request, open, { op: 'update_task', task_id: 'a', title: 'Mine too' })
  await expect(node(page, 'Mine too, ready')).toBeVisible()
})

test('catches up after losing the connection', async ({ page, request }) => {
  const id = await plan(request, 'Reconnect', [{ key: 'a', title: 'Before' }])
  let drop = () => {}
  let down = false
  await page.routeWebSocket('**/api/live', (ws) => {
    if (down) return void ws.close()
    ws.connectToServer()
    drop = () => { down = true; ws.close() }
  })
  await page.goto(`/#${id}`)
  await expect(page.getByText('Live', { exact: true })).toBeVisible()
  await expect(node(page, 'Before, ready')).toBeVisible()
  drop()
  await expect(page.getByText('Disconnected, retrying…')).toBeVisible()
  await change(request, id, { op: 'update_task', task_id: 'a', title: 'After' })
  down = false
  await expect(page.getByText('Live', { exact: true })).toBeVisible()
  await expect(node(page, 'After, ready')).toBeVisible()
})
