// Shared chat types and pure helpers: session-event reconstruction,
// per-tool display summaries, naive line diffs, relative times.

export interface ToolCall {
  id: string
  name: string
  arguments: unknown
}

export interface TextBlock {
  kind: 'text'
  text: string
}

export type ToolStatus = 'pending' | 'awaiting' | 'done' | 'denied' | 'error'

export interface ToolBlock {
  kind: 'tool'
  id: string
  name: string
  arguments: unknown
  status: ToolStatus
  result?: string
  approvalId?: string
}

export type Block = TextBlock | ToolBlock

export interface ChatMessage {
  role: 'user' | 'assistant'
  blocks: Block[]
}

// Wire shape of `SessionEvent` (serde externally-tagged, snake_case).
export type SessionEventWire =
  | { header: { id: string; created_at: string; model: string } }
  | {
      message: {
        role: string
        content: string
        tool_calls?: ToolCall[]
        tool_call_id?: string | null
        name?: string | null
      }
    }
  | { tool_call: ToolCall }
  | { tool_result: { call_id: string; output: { content: string; is_error: boolean } } }
  | { usage: { prompt_tokens: number; completion_tokens: number } }
  | { error: { message: string } }

export interface LoadedSession {
  messages: ChatMessage[]
  usage: { prompt: number; completion: number } | null
}

/** Rebuild the transcript a user saw, from the stored JSONL events.
 * Assistant messages carry their tool calls inline; `tool_result`
 * events attach to the matching call (by id, falling back to the
 * most recent unresolved block). */
export function eventsToMessages(events: SessionEventWire[]): LoadedSession {
  const messages: ChatMessage[] = []
  let usage: LoadedSession['usage'] = null
  const findTool = (id: string): ToolBlock | undefined => {
    for (let i = messages.length - 1; i >= 0; i--) {
      for (let j = messages[i].blocks.length - 1; j >= 0; j--) {
        const block = messages[i].blocks[j]
        if (block.kind === 'tool' && block.id === id) return block
      }
    }
    return undefined
  }
  const ensureAssistant = (): ChatMessage => {
    const last = messages[messages.length - 1]
    if (last?.role === 'assistant') return last
    const msg: ChatMessage = { role: 'assistant', blocks: [] }
    messages.push(msg)
    return msg
  }
  for (const event of events) {
    if ('message' in event) {
      const m = event.message
      if (m.role === 'user') {
        messages.push({ role: 'user', blocks: [{ kind: 'text', text: m.content }] })
      } else if (m.role === 'assistant') {
        const msg = ensureAssistant()
        if (m.content) msg.blocks.push({ kind: 'text', text: m.content })
        for (const call of m.tool_calls ?? []) {
          msg.blocks.push({
            kind: 'tool',
            id: call.id,
            name: call.name,
            arguments: call.arguments,
            status: 'pending',
          })
        }
      }
    } else if ('tool_call' in event) {
      if (!findTool(event.tool_call.id)) {
        ensureAssistant().blocks.push({
          kind: 'tool',
          id: event.tool_call.id,
          name: event.tool_call.name,
          arguments: event.tool_call.arguments,
          status: 'pending',
        })
      }
    } else if ('tool_result' in event) {
      const { call_id, output } = event.tool_result
      const block =
        findTool(call_id) ??
        [...messages].reverse().flatMap((m) => m.blocks).find(
          (b): b is ToolBlock => b.kind === 'tool' && b.status === 'pending',
        )
      if (block) {
        block.status = output.is_error ? 'error' : 'done'
        block.result = output.content
      }
    } else if ('usage' in event) {
      const next: { prompt: number; completion: number } = {
        prompt: (usage?.prompt ?? 0) + event.usage.prompt_tokens,
        completion: (usage?.completion ?? 0) + event.usage.completion_tokens,
      }
      usage = next
    }
  }
  return { messages, usage }
}

function arg(args: unknown, key: string): unknown {
  if (args && typeof args === 'object') return (args as Record<string, unknown>)[key]
  return undefined
}

function asString(value: unknown): string | undefined {
  return typeof value === 'string' && value.length > 0 ? value : undefined
}

export function truncate(text: string, max: number): string {
  return text.length > max ? `${text.slice(0, max - 1)}…` : text
}

/** One-line "what is this call doing" for tool cards, e.g.
 * `src/main.rs:12–40` or `npm test`. */
export function toolSummary(name: string, args: unknown): string {
  const path = asString(arg(args, 'path'))
  switch (name) {
    case 'read_file': {
      const offset = arg(args, 'offset')
      const limit = arg(args, 'limit')
      const range =
        typeof offset === 'number'
          ? `:${offset}${typeof limit === 'number' ? `–${offset + limit - 1}` : ''}`
          : ''
      return path ? `${path}${range}` : 'file'
    }
    case 'write_file':
    case 'edit_file':
      return path ?? 'file'
    case 'grep':
      return `${asString(arg(args, 'pattern')) ?? 'pattern'}${path ? ` in ${path}` : ''}`
    case 'glob':
      return asString(arg(args, 'pattern')) ?? 'pattern'
    case 'run_command': {
      const cmd = asString(arg(args, 'command')) ?? ''
      const argv = arg(args, 'args')
      const rest = Array.isArray(argv) ? argv.filter((a) => typeof a === 'string').join(' ') : ''
      return truncate(`${cmd} ${rest}`.trim(), 80)
    }
    default: {
      for (const value of Object.values((args as Record<string, unknown>) ?? {})) {
        if (typeof value === 'string' && value.length > 0) return truncate(value, 80)
      }
      return truncate(JSON.stringify(args) ?? '', 60)
    }
  }
}

export function toolIcon(name: string): string {
  switch (name) {
    case 'read_file':
      return '▤'
    case 'write_file':
    case 'edit_file':
      return '✎'
    case 'grep':
      return '⌕'
    case 'glob':
      return '▦'
    case 'run_command':
      return '$'
    default:
      return '⚙'
  }
}

/** Read-only tools never mutate; everything else (including MCP
 * tools) is treated as needing a second look in approval cards. */
export function isMutating(name: string): boolean {
  return !['read_file', 'grep', 'glob'].includes(name)
}

export interface DiffLine {
  type: 'ctx' | 'del' | 'add'
  text: string
}

/** Naive LCS line diff, capped so pathological inputs degrade to a
 * plain remove-all/add-all instead of quadratic blow-up. */
export function diffLines(oldText: string, newText: string): DiffLine[] {
  const oldLines = oldText.split('\n')
  const newLines = newText.split('\n')
  if (oldLines.length * newLines.length > 4_000_000) {
    return [
      ...oldLines.map((text) => ({ type: 'del' as const, text })),
      ...newLines.map((text) => ({ type: 'add' as const, text })),
    ]
  }
  const rows = oldLines.length + 1
  const cols = newLines.length + 1
  const dp: number[][] = Array.from({ length: rows }, () => new Array<number>(cols).fill(0))
  for (let i = oldLines.length - 1; i >= 0; i--) {
    for (let j = newLines.length - 1; j >= 0; j--) {
      dp[i][j] =
        oldLines[i] === newLines[j]
          ? dp[i + 1][j + 1] + 1
          : Math.max(dp[i + 1][j], dp[i][j + 1])
    }
  }
  const out: DiffLine[] = []
  let i = 0
  let j = 0
  while (i < oldLines.length && j < newLines.length) {
    if (oldLines[i] === newLines[j]) {
      out.push({ type: 'ctx', text: oldLines[i] })
      i++
      j++
    }
    else if (dp[i + 1][j] >= dp[i][j + 1]) out.push({ type: 'del', text: oldLines[i++] })
    else out.push({ type: 'add', text: newLines[j++] })
  }
  while (i < oldLines.length) out.push({ type: 'del', text: oldLines[i++] })
  while (j < newLines.length) out.push({ type: 'add', text: newLines[j++] })
  return out
}

export function relativeTime(iso: string): string {
  const then = Date.parse(iso)
  if (Number.isNaN(then)) return ''
  const secs = Math.max(0, (Date.now() - then) / 1000)
  if (secs < 60) return 'just now'
  if (secs < 3600) return `${Math.floor(secs / 60)}m ago`
  if (secs < 86_400) return `${Math.floor(secs / 3600)}h ago`
  if (secs < 86_400 * 7) return `${Math.floor(secs / 86_400)}d ago`
  return new Date(then).toLocaleDateString(undefined, {
    month: 'short',
    day: 'numeric',
  })
}

export function groupLabel(iso: string): 'Today' | 'Yesterday' | 'Older' {
  const then = new Date(iso)
  const now = new Date()
  const startOf = (d: Date) => new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime()
  if (startOf(then) === startOf(now)) return 'Today'
  if (startOf(now) - startOf(then) === 86_400_000) return 'Yesterday'
  return 'Older'
}

/** Strip the ANSI escapes a PTY emits so the plain terminal drawer
 * shows readable text instead of escape soup. */
export function stripAnsi(text: string): string {
  return text
    .replace(/\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)/g, '')
    .replace(/\x1b\[[0-?]*[ -/]*[@-~]/g, '')
    .replace(/\x1b[()#%]./g, '')
    .replace(/\x1b[@-Z\\-_]/g, '')
    .replace(/\r/g, '')
}

/** Split off a trailing ANSI escape sequence that may be incomplete
 * because a PTY chunk boundary cut it in half. The caller keeps
 * `pending` and prepends it to the next chunk, so split sequences
 * are stripped whole instead of leaking as escape soup. */
export function splitAnsi(text: string): { complete: string; pending: string } {
  const esc = text.lastIndexOf('\x1b')
  if (esc === -1) return { complete: text, pending: '' }
  const tail = text.slice(esc)
  if (isCompleteAnsi(tail)) return { complete: stripAnsi(text), pending: '' }
  return { complete: stripAnsi(text.slice(0, esc)), pending: tail }
}

function isCompleteAnsi(tail: string): boolean {
  if (tail.length < 2) return false
  const next = tail[1]
  if (next === '(' || next === ')' || next === '#' || next === '%') return tail.length >= 3
  if (next === '[') return /^\x1b\[[0-?]*[ -/]*[@-~]$/.test(tail)
  if (next === ']') return tail.includes('\x07') || tail.includes('\x1b\\')
  // Two-character escape, e.g. ESC c or ESC 7.
  return true
}
