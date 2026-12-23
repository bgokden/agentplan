import { mkdtempSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { defineConfig } from '@playwright/test'

// Workers load this file again, so pass the directory on to them.
const data = (process.env.AGENTPLAN_TEST_DATA ??= mkdtempSync(join(tmpdir(), 'agentplan-ui-')))
const baseURL = 'http://localhost:17842'

// Drives the real server. Debug builds read ui/dist from disk, so run
// `npm run build` first to test the current dashboard.
export default defineConfig({
  testDir: 'e2e',
  forbidOnly: !!process.env.CI,
  timeout: 20_000,
  use: { baseURL, channel: 'chrome', trace: 'retain-on-failure' },
  webServer: {
    command: 'cargo run --locked -- start --port 17842 --no-open',
    cwd: '..',
    env: { AGENTPLAN_HOME: data },
    url: `${baseURL}/api/health`,
    timeout: 300_000,
  },
})
