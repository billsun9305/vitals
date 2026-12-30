// The one fetch helper every poll goes through, kept out of App.tsx
// so the error contract can be tested without rendering.

export async function getJSON<T>(path: string): Promise<T> {
  const r = await fetch(path)
  if (!r.ok) {
    // Every error body is JSON with an `error` message (docs/agents.md);
    // surface the server's own words — "sampler stale: no successful
    // sample for 42s (last error: …)" tells the user what happened in a
    // way "HTTP 503" does not.
    const body = (await r.json().catch(() => null)) as { error?: string } | null
    throw new Error(body?.error ?? `${path} → HTTP ${r.status}`)
  }
  return (await r.json()) as T
}
