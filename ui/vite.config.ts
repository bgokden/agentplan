import react from '@vitejs/plugin-react'
import { defineConfig } from 'vite'

export default defineConfig({
  plugins: [react()],
  // `npm run dev` alongside `agentplan start --port 7843 --no-open`. Not the
  // default port, which may be serving your real plans. The Host header is
  // kept as is, so the server's same-origin check passes through the proxy.
  server: { proxy: { '/api': { target: 'http://127.0.0.1:7843', ws: true, changeOrigin: false } } },
})
