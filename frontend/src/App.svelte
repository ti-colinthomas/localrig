<script lang="ts">
  import {
    bootstrap,
    chatSocketUrl,
    checkHealth,
    createSession,
    listSessions,
    type SessionSummary,
  } from './api'

  interface ToolCall {
    id: string
    name: string
    arguments: unknown
  }

  interface TextBlock {
    kind: 'text'
    text: string
  }

  type ToolStatus = 'pending' | 'awaiting' | 'done' | 'denied' | 'error'

  interface ToolBlock {
    kind: 'tool'
    id: string
    name: string
    arguments: unknown
    status: ToolStatus
    result?: string
    approvalId?: string
  }

  type Block = TextBlock | ToolBlock

  interface ChatMessage {
    role: 'user' | 'assistant'
    blocks: Block[]
  }

  type AgentEvent =
    | { text_delta: string }
    | { tool_call_started: ToolCall }
    | { approval_requested: { id: string; session_id: string; tool_call: ToolCall } }
    | { tool_call_denied: ToolCall }
    | { tool_result: { content: string; is_error: boolean } }
    | { usage: { prompt_tokens: number; completion_tokens: number } }
    | 'done'
    | { error: string }

  let health = $state<'checking' | 'ok' | 'unreachable'>('checking')
  let conn = $state<'connecting' | 'connected' | 'disconnected'>('connecting')
  let sessions = $state<SessionSummary[]>([])
  let activeId = $state<string | null>(null)
  let messages = $state<ChatMessage[]>([])
  let draft = $state('')
  let busy = $state(false)
  let errorMsg = $state<string | null>(null)
  let usage = $state<{ prompt: number; completion: number } | null>(null)

  let ws: WebSocket | null = null
  let reconnectTimer: ReturnType<typeof setTimeout> | null = null
  let unmounted = false
  let scrollEl: HTMLElement | undefined

  $effect(() => {
    void messages
    void busy
    if (scrollEl) scrollEl.scrollTop = scrollEl.scrollHeight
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
      usage = {
        prompt: event.usage.prompt_tokens,
        completion: event.usage.completion_tokens,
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
    activeId = id
    messages = []
    usage = null
    errorMsg = null
  }

  function selectSession(id: string): void {
    if (busy || id === activeId) return
    activeId = id
    messages = []
    usage = null
    errorMsg = null
  }

  function send(): void {
    const content = draft.trim()
    if (!content || busy || !activeId || ws?.readyState !== WebSocket.OPEN) return
    messages.push({ role: 'user', blocks: [{ kind: 'text', text: content }] })
    draft = ''
    busy = true
    errorMsg = null
    ws.send(JSON.stringify({ type: 'user_message', session_id: activeId, content }))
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

  $effect(() => {
    void (async () => {
      try {
        await bootstrap()
        health = (await checkHealth()) ? 'ok' : 'unreachable'
        await refreshSessions()
        if (sessions.length > 0) {
          activeId = sessions[0].id
        } else {
          await newSession()
        }
        connect()
      } catch (e) {
        health = 'unreachable'
        errorMsg = e instanceof Error ? e.message : String(e)
      }
    })()
    return () => {
      unmounted = true
      if (reconnectTimer) clearTimeout(reconnectTimer)
      ws?.close()
    }
  })
</script>

<main class="layout">
  <aside>
    <h1>localrig</h1>
    <p class="status">
      Server: {health === 'checking' ? 'checking…' : health === 'ok' ? 'connected' : 'unreachable'}
      · Chat: {conn}
      {#if usage}· {usage.prompt + usage.completion} tokens{/if}
    </p>
    <button type="button" onclick={newSession} disabled={busy}>New session</button>
    <ul class="sessions">
      {#each sessions as session (session.id)}
        <li>
          <button
            type="button"
            class={session.id === activeId ? 'active' : ''}
            onclick={() => selectSession(session.id)}
            disabled={busy}
          >
            {session.id.slice(0, 8)} · {session.model} · {session.created_at}
          </button>
        </li>
      {/each}
    </ul>
  </aside>

  <section class="chat">
    {#if errorMsg}
      <p class="error" role="alert">{errorMsg}</p>
    {/if}
    <div class="messages" bind:this={scrollEl}>
      {#if messages.length === 0}
        <p class="empty">Ask the model to do something in the workspace.</p>
      {/if}
      {#each messages as msg, mi (mi)}
        <div class="message {msg.role}">
          {#each msg.blocks as block, bi (bi)}
            {#if block.kind === 'text'}
              <p class="text">{block.text}</p>
            {:else}
              <article class="tool {block.status}">
                <header>
                  <strong>{block.name}</strong>
                  <span>{block.status}</span>
                </header>
                <pre>{JSON.stringify(block.arguments, null, 2)}</pre>
                {#if block.status === 'awaiting' && block.approvalId}
                  <div class="approvals">
                    <button type="button" onclick={() => respondApproval(block.approvalId!, true)}>
                      Allow
                    </button>
                    <button type="button" onclick={() => respondApproval(block.approvalId!, false)}>
                      Deny
                    </button>
                  </div>
                {/if}
                {#if block.result !== undefined}
                  <pre class="result">{block.result}</pre>
                {/if}
              </article>
            {/if}
          {/each}
        </div>
      {/each}
      {#if busy}
        <p class="working">working…</p>
      {/if}
    </div>
    <form
      onsubmit={(e) => {
        e.preventDefault()
        send()
      }}
    >
      <textarea
        bind:value={draft}
        rows="3"
        placeholder="Message…"
        disabled={busy || conn !== 'connected' || !activeId}
      ></textarea>
      <button type="submit" disabled={busy || conn !== 'connected' || !draft.trim() || !activeId}>
        Send
      </button>
    </form>
  </section>
</main>
