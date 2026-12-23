<script lang="ts">
  // Scaffold shell (#2): proves the embedded frontend talks to the core
  // server. Chat, sessions, approvals and the terminal land in #13/#16.
  let status = $state<'checking' | 'ok' | 'unreachable'>('checking')

  async function checkHealth(): Promise<void> {
    try {
      const res = await fetch('/api/health')
      status = res.ok ? 'ok' : 'unreachable'
    } catch {
      status = 'unreachable'
    }
  }

  $effect(() => {
    checkHealth()
  })
</script>

<main>
  <h1>localrig</h1>
  <p>Local agentic AI harness — Phase 1 scaffold.</p>
  <p>
    Server:
    {#if status === 'checking'}
      checking…
    {:else if status === 'ok'}
      <strong>connected</strong>
    {:else}
      <strong>unreachable</strong> — start the server with <code>cargo run</code>
    {/if}
  </p>
  <p>Chat and terminal UIs land in issues #13 and #16.</p>
</main>
