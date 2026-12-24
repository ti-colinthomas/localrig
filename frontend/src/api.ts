import type { SessionEventWire } from './helpers'

export interface SessionSummary {
  id: string
  created_at: string
  model: string
  /** First line of the first user message, if any. */
  preview: string | null
  message_count: number
}

export interface ServerStatus {
  ok: boolean
  model: string
  workspace_root: string
  tools: string[]
}

/** First hit sets the HttpOnly per-run-token cookie (see /api/bootstrap
 * in localrig-server). The token never reaches JS. */
export async function bootstrap(): Promise<void> {
  const res = await fetch('/api/bootstrap')
  if (!res.ok) throw new Error(`bootstrap failed: ${res.status}`)
}

/** `null` when the server is unreachable, so the UI can show a
 * disconnected state instead of a stale status. */
export async function checkStatus(): Promise<ServerStatus | null> {
  try {
    const res = await fetch('/api/health')
    if (!res.ok) return null
    return (await res.json()) as ServerStatus
  } catch {
    return null
  }
}

export async function listSessions(): Promise<SessionSummary[]> {
  const res = await fetch('/api/sessions')
  if (!res.ok) throw new Error(`list sessions failed: ${res.status}`)
  return (await res.json()) as SessionSummary[]
}

export async function createSession(): Promise<string> {
  const res = await fetch('/api/sessions', { method: 'POST' })
  if (!res.ok) throw new Error(`create session failed: ${res.status}`)
  const body = (await res.json()) as { session_id: string }
  return body.session_id
}

export async function getSession(id: string): Promise<SessionEventWire[]> {
  const res = await fetch(`/api/sessions/${encodeURIComponent(id)}`)
  if (!res.ok) throw new Error(`load session failed: ${res.status}`)
  return (await res.json()) as SessionEventWire[]
}

export async function deleteSession(id: string): Promise<void> {
  const res = await fetch(`/api/sessions/${encodeURIComponent(id)}`, {
    method: 'DELETE',
  })
  if (!res.ok) throw new Error(`delete session failed: ${res.status}`)
}

export function chatSocketUrl(): string {
  const proto = location.protocol === 'https:' ? 'wss:' : 'ws:'
  return `${proto}//${location.host}/ws/chat`
}

export function terminalSocketUrl(): string {
  const proto = location.protocol === 'https:' ? 'wss:' : 'ws:'
  return `${proto}//${location.host}/ws/terminal`
}
