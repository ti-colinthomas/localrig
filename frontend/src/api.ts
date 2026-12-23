export interface SessionSummary {
  id: string
  created_at: string
  model: string
}

/** First hit sets the HttpOnly per-run-token cookie (see /api/bootstrap
 * in localrig-server). The token never reaches JS. */
export async function bootstrap(): Promise<void> {
  const res = await fetch('/api/bootstrap')
  if (!res.ok) throw new Error(`bootstrap failed: ${res.status}`)
}

export async function checkHealth(): Promise<boolean> {
  try {
    return (await fetch('/api/health')).ok
  } catch {
    return false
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

export function chatSocketUrl(): string {
  const proto = location.protocol === 'https:' ? 'wss:' : 'ws:'
  return `${proto}//${location.host}/ws/chat`
}
