import { svelte } from '@sveltejs/vite-plugin-svelte'
import { defineConfig } from 'vite'

// Dev mode proxies API/WebSocket traffic to the Rust server on :8787.
// Production builds emit dist/, which the server embeds via rust-embed.
export default defineConfig({
  plugins: [svelte()],
  server: {
    proxy: {
      '/api': 'http://127.0.0.1:8787',
      '/ws': { target: 'http://127.0.0.1:8787', ws: true },
    },
  },
})
