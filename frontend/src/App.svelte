<script lang="ts">
  import {
    bootstrap,
    chatSocketUrl,
    checkStatus,
    createSession,
    deleteSession,
    getSession,
    listSessions,
    terminalSocketUrl,
    type ServerStatus,
    type SessionSummary,
  } from './api'
  import {
    diffLines,
    eventsToMessages,
    groupLabel,
    isMutating,
    relativeTime,
    splitAnsi,
    toolIcon,
    toolSummary,
    truncate,
    type Block,
    type ChatMessage,
    type ToolBlock,
    type ToolCall,
  } from './helpers'
  import { renderMarkdown } from './markdown'

  type AgentEvent =
    | { text_delta: string }
    | { tool_call_started: ToolCall }
    | { approval_requested: { id: string; session_id: string; tool_call: ToolCall } }
    | { tool_call_denied: ToolCall }
    | { tool_result: { content: string; is_error: boolean } }
    | { usage: { prompt_tokens: number; completion_tokens: number } }
    | 'done'
    | { error: string }

  let status = $state<ServerStatus | null>(null)
  let conn = $state<'connecting' | 'connected' | 'disconnected'>('connecting')
  let sessions = $state<SessionSummary[]>([])
  let activeId = $state<string | null>(null)
  let messages = $state<ChatMessage[]>([])
  let draft = $state('')
  let busy = $state(false)
  let errorMsg = $state<string | null>(null)
  let usage = $state<{ prompt: number; completion: number } | null>(null)
  let loadingSession = $state(false)
  let query = $state('')
  let sidebarOpen = $state(!window.matchMedia('(max-width: 860px)').matches)
  let terminalOpen = $state(false)
  let termLines = $state<string[]>([])
  let expanded = $state(new Set<string>())
  let elapsedSec = $state(0)

  let ws: WebSocket | null = null
  let termWs: WebSocket | null = null
  let reconnectTimer: ReturnType<typeof setTimeout> | null = null
  let unmounted = false
  let selectSeq = 0
  let scrollEl: HTMLElement | undefined
  let textareaEl: HTMLTextAreaElement | undefined
  let termEl = $state<HTMLElement | undefined>(undefined)

  const activeSession = $derived(sessions.find((s) => s.id === activeId) ?? null)
  const workspaceName = $derived(
    status?.workspace_root.split('/').filter(Boolean).pop() ?? '',
  )
  const suggestions = [
    { label: 'Explore the workspace', prompt: 'Explore this workspace and summarize what it is, how to build it, and where the main entry points are.' },
    { label: 'Fix the failing tests', prompt: 'Run the test suite, find the first failure, and fix it. Show me the diff before finishing.' },
    { label: 'Explain the codebase', prompt: 'Explain the architecture of this codebase: modules, data flow, and the trickiest parts.' },
    { label: 'Git status', prompt: 'Run `git status` and summarize the working tree: changed files and what looks uncommitted.' },
  ]
  const groups = $derived.by(() => {
    const q = query.trim().toLowerCase()
    const filtered = q
      ? sessions.filter((s) =>
          [s.preview ?? '', s.model, s.id].some((v) => v.toLowerCase().includes(q)),
        )
      : sessions
    const out: { label: string; items: SessionSummary[] }[] = []
    for (const session of filtered) {
      const label = groupLabel(session.created_at)
      const bucket = out.find((g) => g.label === label) ?? { label, items: [] }
      if (!out.includes(bucket)) out.push(bucket)
      bucket.items.push(session)
    }
    return out
  })

  $effect(() => {
    void messages
    void busy
    void loadingSession
    if (scrollEl) scrollEl.scrollTop = scrollEl.scrollHeight
  })

  $effect(() => {
    if (!textareaEl) return
    textareaEl.style.height = 'auto'
    textareaEl.style.height = `${Math.min(textareaEl.scrollHeight, 200)}px`
  })

  $effect(() => {
    if (!busy) {
      elapsedSec = 0
      return
    }
    const start = Date.now()
    const timer = setInterval(() => {
      elapsedSec = Math.floor((Date.now() - start) / 1000)
    }, 1000)
    return () => clearInterval(timer)
  })

  $effect(() => {
    if (terminalOpen && termEl) termEl.focus()
  })

  $effect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
        e.preventDefault()
        textareaEl?.focus()
      }
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  })

  function assistantMessage(): ChatMessage {
    const last = messages[messages.length - 1]
    if (last?.role === 'assistant') return last
    const msg: ChatMessage = { role: 'assistant', blocks: [] }
    messages.push(msg)
    return msg
  }

  function findToolBlock(id: string): ToolBlock | undefined {
    for (let i = messages.length - 1; i >= 0; i--) {
      for (let j = messages[i].blocks.length - 1; j >= 0; j--) {
        const block = messages[i].blocks[j]
        if (block.kind === 'tool' && block.id === id) return block
      }
    }
    return undefined
  }

  function handleEvent(event: AgentEvent): void {
    if (typeof event === 'string') {
      if (event === 'done') busy = false
      return
    }
    if ('text_delta' in event) {
      const msg = assistantMessage()
      const last = msg.blocks[msg.blocks.length - 1]
      if (last?.kind === 'text') last.text += event.text_delta
      else msg.blocks.push({ kind: 'text', text: event.text_delta })
    } else if ('tool_call_started' in event) {
      assistantMessage().blocks.push({
        kind: 'tool',
        id: event.tool_call_started.id,
        name: event.tool_call_started.name,
        arguments: event.tool_call_started.arguments,
        status: 'pending',
      })
    } else if ('approval_requested' in event) {
      const block = findToolBlock(event.approval_requested.tool_call.id)
      if (block) {
        block.status = 'awaiting'
        block.approvalId = event.approval_requested.id
      }
    } else if ('tool_call_denied' in event) {
      const denied = findToolBlock(event.tool_call_denied.id)
      if (denied) denied.status = 'denied'
    } else if ('tool_result' in event) {
      // Results arrive sequentially after their call (no call id on the
      // event), so attach to the most recent unresolved tool block.
      for (let i = messages.length - 1; i >= 0; i--) {
        for (let j = messages[i].blocks.length - 1; j >= 0; j--) {
          const block = messages[i].blocks[j]
          if (
            block.kind === 'tool' &&
            (block.status === 'pending' ||
              block.status === 'awaiting' ||
              block.status === 'denied')
          ) {
            block.status = event.tool_result.is_error ? 'error' : 'done'
            block.result = event.tool_result.content
            return
          }
        }
      }
    } else if ('usage' in event) {
      // Accumulate across turns, matching the resume path which
      // sums every recorded Usage event.
      usage = {
        prompt: (usage?.prompt ?? 0) + event.usage.prompt_tokens,
        completion: (usage?.completion ?? 0) + event.usage.completion_tokens,
      }
    } else if ('error' in event) {
      busy = false
      errorMsg = event.error
    }
  }

  function connect(): void {
    if (unmounted) return
    conn = 'connecting'
    ws = new WebSocket(chatSocketUrl())
    ws.onopen = () => {
      conn = 'connected'
    }
    ws.onmessage = (msg: MessageEvent) => {
      try {
        const frame = JSON.parse(msg.data as string) as { type?: string; event?: AgentEvent }
        if (frame.type === 'agent_event' && frame.event !== undefined) handleEvent(frame.event)
      } catch {
        // Malformed frame: ignore, keep the socket.
      }
    }
    ws.onclose = () => {
      conn = 'disconnected'
      busy = false
      if (!unmounted) {
        reconnectTimer = setTimeout(connect, 2000)
      }
    }
    ws.onerror = () => {
      // onclose follows and drives the reconnect.
    }
  }

  async function refreshSessions(): Promise<void> {
    sessions = await listSessions()
  }

  async function newSession(): Promise<void> {
    const id = await createSession()
    await refreshSessions()
    selectSeq++
    activeId = id
    messages = []
    usage = null
    errorMsg = null
    loadingSession = false
    if (window.innerWidth <= 860) sidebarOpen = false
    textareaEl?.focus()
  }

  async function selectSession(id: string): Promise<void> {
    if (busy || id === activeId || loadingSession) return
    const seq = ++selectSeq
    activeId = id
    loadingSession = true
    errorMsg = null
    try {
      const loaded = eventsToMessages(await getSession(id))
      if (seq !== selectSeq) return
      messages = loaded.messages
      usage = loaded.usage
    } catch (e) {
      if (seq === selectSeq) {
        messages = []
        usage = null
        errorMsg = e instanceof Error ? e.message : String(e)
      }
    } finally {
      if (seq === selectSeq) loadingSession = false
    }
  }

  async function removeSession(id: string): Promise<void> {
    if (busy) return
    try {
      await deleteSession(id)
      await refreshSessions()
      if (id === activeId) {
        if (sessions.length > 0) await selectSession(sessions[0].id)
        else await newSession()
      }
    } catch (e) {
      errorMsg = e instanceof Error ? e.message : String(e)
    }
  }

  function send(): void {
    const content = draft.trim()
    if (!content || busy || !activeId || ws?.readyState !== WebSocket.OPEN) return
    const command = content.toLowerCase()
    if (command === '/clear' || command === '/new') {
      draft = ''
      void newSession()
      return
    }
    if (command === '/help') {
      draft = ''
      messages.push({
        role: 'assistant',
        blocks: [
          {
            kind: 'text',
            text: '## Commands\n- `/clear` — start a new session\n- `/help` — this message\n- `/stop` — cancel the running turn\n\nEnter sends, Shift+Enter adds a newline. Ctrl/Cmd+K focuses the composer.',
          },
        ],
      })
      return
    }
    if (command === '/stop') {
      draft = ''
      stopRun()
      return
    }
    messages.push({ role: 'user', blocks: [{ kind: 'text', text: content }] })
    draft = ''
    busy = true
    errorMsg = null
    ws.send(JSON.stringify({ type: 'user_message', session_id: activeId, content }))
  }

  function stopRun(): void {
    if (!activeId) return
    if (ws?.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify({ type: 'cancel', session_id: activeId }))
    }
    busy = false
  }

  function respondApproval(approvalId: string, approved: boolean): void {
    if (ws?.readyState !== WebSocket.OPEN) return
    ws.send(JSON.stringify({ type: 'approval_response', id: approvalId, approved }))
    for (const msg of messages) {
      for (const block of msg.blocks) {
        if (block.kind === 'tool' && block.approvalId === approvalId) {
          block.status = 'pending'
        }
      }
    }
  }

  function toolKey(mi: number, bi: number): string {
    return `${mi}:${bi}`
  }

  function argString(block: ToolBlock, key: string): string | undefined {
    const args = block.arguments as Record<string, unknown> | null
    const value = args?.[key]
    return typeof value === 'string' ? value : undefined
  }

  function toggleTool(key: string): void {
    const next = new Set(expanded)
    if (next.has(key)) next.delete(key)
    else next.add(key)
    expanded = next
  }

  function closeTerminal(): void {
    terminalOpen = false
    termWs?.close()
    termWs = null
  }

  // One decoder for the terminal's lifetime: a fresh TextDecoder
  // per chunk turns a UTF-8 sequence split across chunks into
  // replacement characters. `termAnsiPending` likewise holds a
  // trailing ANSI sequence cut by a chunk boundary.
  let termDecoder: TextDecoder | null = null
  let termAnsiPending = ''

  function appendTermText(raw: string): void {
    const { complete, pending } = splitAnsi(termAnsiPending + raw)
    termAnsiPending = pending
    const merged = termLines.length > 0 ? termLines[termLines.length - 1] + complete : complete
    const parts = merged.split('\n')
    termLines = [...termLines.slice(0, -1), ...parts].slice(-500)
  }

  function openTerminal(): void {
    if (terminalOpen) {
      closeTerminal()
      return
    }
    terminalOpen = true
    termDecoder = new TextDecoder('utf-8')
    termAnsiPending = ''
    termWs = new WebSocket(terminalSocketUrl())
    termWs.binaryType = 'arraybuffer'
    termWs.onopen = () => {
      termWs?.send(JSON.stringify({ type: 'resize', rows: 24, cols: 120 }))
    }
    termWs.onmessage = (msg: MessageEvent) => {
      if (typeof msg.data === 'string') {
        appendTermText(msg.data)
        return
      }
      appendTermText(termDecoder!.decode(new Uint8Array(msg.data as ArrayBuffer), { stream: true }))
    }
    termWs.onclose = () => {
      if (terminalOpen) termLines = [...termLines, '[terminal closed]']
      termWs = null
    }
  }

  function termKeydown(e: KeyboardEvent): void {
    if (!termWs || termWs.readyState !== WebSocket.OPEN) return
    let bytes: string | null = null
    if (e.ctrlKey && !e.altKey && !e.metaKey) {
      // Control keys first: a single-character key (e.g. 'c') must
      // not win over Ctrl+C. Map the full control range, not just
      // C/D.
      const key = e.key.toLowerCase()
      if (key >= 'a' && key <= 'z') bytes = String.fromCharCode(key.charCodeAt(0) - 96)
      else if (key === ' ' || key === '@') bytes = '\x00'
      else if (key === '[') bytes = '\x1b'
      else if (key === '\\') bytes = '\x1c'
      else if (key === ']') bytes = '\x1d'
      else if (key === '^') bytes = '\x1e'
      else if (key === '_') bytes = '\x1f'
      else if (key === '?') bytes = '\x7f'
    } else if (e.key === 'Enter') bytes = '\n'
    else if (e.key === 'Backspace') bytes = '\x7f'
    else if (e.key.length === 1) bytes = e.key
    else if (e.key === 'ArrowUp') bytes = '\x1b[A'
    else if (e.key === 'ArrowDown') bytes = '\x1b[B'
    else if (e.key === 'ArrowRight') bytes = '\x1b[C'
    else if (e.key === 'ArrowLeft') bytes = '\x1b[D'
    if (bytes !== null) {
      e.preventDefault()
      termWs.send(new TextEncoder().encode(bytes))
    }
  }

  $effect(() => {
    void (async () => {
      try {
        await bootstrap()
        status = await checkStatus()
      } catch (e) {
        status = null
        errorMsg = e instanceof Error ? e.message : String(e)
      }
      // Connect regardless of session-load outcome: the chat
      // socket must not depend on refreshSessions succeeding.
      connect()
      try {
        await refreshSessions()
        if (sessions.length > 0) {
          await selectSession(sessions[0].id)
        } else {
          await newSession()
        }
      } catch (e) {
        errorMsg = e instanceof Error ? e.message : String(e)
      }
    })()
    return () => {
      unmounted = true
      if (reconnectTimer) clearTimeout(reconnectTimer)
      ws?.close()
      termWs?.close()
    }
  })
</script>

<div class="app">
  {#if sidebarOpen}
    <aside class="sidebar" aria-label="Sessions">
      <div class="brand">
        <span class="logo" aria-hidden="true">⌁</span>
        <span class="wordmark">localrig</span>
        <button
          type="button"
          class="icon-btn"
          aria-label="Hide sidebar"
          onclick={() => (sidebarOpen = false)}
        >‹</button>
      </div>
      <button type="button" class="new-chat" onclick={newSession} disabled={busy}>
        + New session
      </button>
      <label class="search">
        <span aria-hidden="true">⌕</span>
        <input bind:value={query} type="search" placeholder="Search sessions…" aria-label="Search sessions" />
      </label>
      <nav class="session-list" aria-label="Chat history">
        {#each groups as group (group.label)}
          <p class="group-label">{group.label}</p>
          {#each group.items as session (session.id)}
            <div class="session-row {session.id === activeId ? 'active' : ''}">
              <button
                type="button"
                class="session-item"
                aria-current={session.id === activeId}
                onclick={() => selectSession(session.id)}
                disabled={busy || loadingSession}
              >
                <span class="session-title">{session.preview ?? 'New session'}</span>
                <span class="session-meta">
                  {session.model} · {relativeTime(session.created_at)}
                  {#if session.message_count > 0}· {session.message_count} msg{/if}
                </span>
              </button>
              <button
                type="button"
                class="delete-btn"
                aria-label={`Delete session ${truncate(session.preview ?? session.id, 24)}`}
                onclick={() => removeSession(session.id)}
                disabled={busy}
              >×</button>
            </div>
          {/each}
        {:else}
          <p class="no-results">{query ? 'No sessions match.' : 'No sessions yet.'}</p>
        {/each}
      </nav>
      <footer class="sidebar-foot">
        <span class="conn {conn === 'connected' ? 'ok' : ''}">
          <i aria-hidden="true"></i>{conn}
        </span>
        {#if status}
          <span>{workspaceName || status.workspace_root}</span>
          <span>{status.tools.length} tools</span>
        {:else}
          <span>server unreachable</span>
        {/if}
      </footer>
    </aside>
  {/if}

  <div class="main">
    <header class="topbar">
      <button
        type="button"
        class="icon-btn"
        aria-label="Show sidebar"
        onclick={() => (sidebarOpen = true)}
        hidden={sidebarOpen}
      >☰</button>
      <div class="session-head">
        <strong>{activeSession?.preview ?? 'New session'}</strong>
        <span class="chip">{status?.model ?? '—'}</span>
      </div>
      <div class="top-actions">
        {#if usage}
          <span class="usage" title="Prompt / completion tokens">↑{usage.prompt} ↓{usage.completion}</span>
        {/if}
        {#if busy}
          <button type="button" class="stop-btn" onclick={stopRun}>■ Stop</button>
        {/if}
        <button
          type="button"
          class="ghost-btn {terminalOpen ? 'on' : ''}"
          aria-pressed={terminalOpen}
          onclick={openTerminal}
        >Terminal</button>
      </div>
    </header>

    {#if errorMsg}
      <div class="error" role="alert">
        <span>{errorMsg}</span>
        <button type="button" aria-label="Dismiss error" onclick={() => (errorMsg = null)}>×</button>
      </div>
    {/if}

    <div class="messages" bind:this={scrollEl} aria-live="polite">
      {#if loadingSession}
        <div class="loading" aria-busy="true"><span class="spinner"></span> Loading session…</div>
      {:else if messages.length === 0}
        <div class="empty">
          <span class="logo big" aria-hidden="true">⌁</span>
          <h1>What should localrig do?</h1>
          <p>
            A local agent for <strong>{workspaceName || 'this workspace'}</strong>
            {#if status}· running <strong>{status.model}</strong>{/if}.
            Nothing leaves the machine.
          </p>
          <div class="suggestions">
            {#each suggestions as s (s.label)}
              <button type="button" onclick={() => { draft = s.prompt; send() }}>{s.label}</button>
            {/each}
          </div>
          <p class="hint">
            Tool calls need your approval by default. Try <code>/help</code> for commands.
          </p>
        </div>
      {:else}
        {#each messages as msg, mi (mi)}
          <div class="message {msg.role}">
            {#if msg.role === 'assistant'}
              <span class="avatar" aria-hidden="true">⌁</span>
            {/if}
            <div class="blocks">
              {#each msg.blocks as block, bi (bi)}
                {#if block.kind === 'text'}
                  {#if msg.role === 'user'}
                    <p class="bubble">{block.text}</p>
                  {:else}
                    <div class="markdown">{@html renderMarkdown(block.text)}</div>
                  {/if}
                {:else}
                  {@render toolCard(block, toolKey(mi, bi))}
                {/if}
              {/each}
            </div>
          </div>
        {/each}
      {/if}
      {#if busy}
        <p class="working" aria-live="polite">
          <span class="spinner" aria-hidden="true"></span>
          Working…{#if elapsedSec > 0} {elapsedSec}s{/if}
        </p>
      {/if}
    </div>

    <form
      class="composer"
      onsubmit={(e) => {
        e.preventDefault()
        send()
      }}
    >
      <textarea
        bind:this={textareaEl}
        bind:value={draft}
        rows="1"
        placeholder="Message localrig…"
        aria-label="Message"
        disabled={busy || conn !== 'connected' || !activeId}
        onkeydown={(e) => {
          if (e.key === 'Enter' && !e.shiftKey) {
            e.preventDefault()
            send()
          }
        }}
      ></textarea>
      <div class="composer-foot">
        <span class="hint">Enter to send · Shift+Enter for newline · Ctrl+K to focus</span>
        <button
          type="submit"
          disabled={busy || conn !== 'connected' || !draft.trim() || !activeId}
        >
          {busy ? 'Working…' : 'Send ↵'}
        </button>
      </div>
    </form>

    {#if terminalOpen}
      <section class="terminal" aria-label="Terminal">
        <header>
          <span>Terminal · {workspaceName || 'workspace'}</span>
          <span class="term-note">click to type</span>
          <button type="button" class="icon-btn" aria-label="Close terminal" onclick={closeTerminal}>×</button>
        </header>
        <div
          class="term-body"
          role="textbox"
          aria-multiline="true"
          bind:this={termEl}
          tabindex="0"
          onkeydown={termKeydown}
          aria-label="Terminal input"
        >
          {#each termLines as line, i (i)}<div>{line || ' '}</div>{/each}
          <span class="term-cursor" aria-hidden="true">▌</span>
        </div>
      </section>
    {/if}
  </div>
</div>

{#snippet toolCard(block: ToolBlock, key: string)}
  <article class="tool {block.status}">
    <button
      type="button"
      class="tool-head"
      aria-expanded={expanded.has(key) || block.status === 'awaiting' || block.status === 'error'}
      onclick={() => toggleTool(key)}
    >
      <span class="tool-icon" aria-hidden="true">{toolIcon(block.name)}</span>
      <span class="tool-name">{block.name}</span>
      <span class="tool-summary">{toolSummary(block.name, block.arguments)}</span>
      <span class="status-pill {block.status}">{block.status}</span>
      <span class="chevron" aria-hidden="true">{expanded.has(key) || block.status === 'awaiting' || block.status === 'error' ? '▾' : '▸'}</span>
    </button>
    {#if expanded.has(key) || block.status === 'awaiting' || block.status === 'error'}
      <div class="tool-body">
        {#if block.name === 'edit_file' && argString(block, 'old_text') !== undefined && argString(block, 'new_text') !== undefined}
          <div class="diff" aria-label="Edit diff">
            {#each diffLines(argString(block, 'old_text')!, argString(block, 'new_text')!) as line, i (i)}
              <div class="diff-line {line.type}">
                <span aria-hidden="true">{line.type === 'add' ? '+' : line.type === 'del' ? '−' : ' '}</span>
                <span>{line.text || ' '}</span>
              </div>
            {/each}
          </div>
        {/if}
        {#if block.status === 'awaiting' && block.approvalId}
          <div class="approval" role="alert">
            <p>
              <strong>Approval needed</strong> — {isMutating(block.name) ? 'this call mutates the workspace' : 'this call is gated'}.
              {block.name} <code>{toolSummary(block.name, block.arguments)}</code>
            </p>
            <div class="approval-actions">
              <button type="button" class="allow" onclick={() => respondApproval(block.approvalId!, true)}>Allow</button>
              <button type="button" class="deny" onclick={() => respondApproval(block.approvalId!, false)}>Deny</button>
            </div>
          </div>
        {/if}
        {#if block.result !== undefined && block.result !== ''}
          <pre class="result">{block.result}</pre>
        {/if}
        <details class="args">
          <summary>arguments</summary>
          <pre>{JSON.stringify(block.arguments, null, 2)}</pre>
        </details>
      </div>
    {/if}
  </article>
{/snippet}
