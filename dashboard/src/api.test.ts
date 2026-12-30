import { afterEach, describe, expect, it, vi } from 'vitest'
import { getJSON } from './api'

function stubFetch(response: { ok: boolean; status: number; body: unknown }) {
  vi.stubGlobal(
    'fetch',
    vi.fn(async () => ({
      ok: response.ok,
      status: response.status,
      json: async () => {
        if (response.body instanceof Error) throw response.body
        return response.body
      },
    })),
  )
}

afterEach(() => {
  vi.unstubAllGlobals()
})

describe('getJSON', () => {
  it('returns the parsed body on success', async () => {
    stubFetch({ ok: true, status: 200, body: { version: '0.2.0' } })
    await expect(getJSON('/api/version')).resolves.toEqual({ version: '0.2.0' })
  })

  it("surfaces the server's error message on 503", async () => {
    // The sampler-stale case: the dashboard shows this text verbatim
    // next to the Retry button, so it must be the server's words,
    // not a bare status code.
    stubFetch({
      ok: false,
      status: 503,
      body: { error: 'sampler stale: no successful sample for 42s' },
    })
    await expect(getJSON('/api/snapshot')).rejects.toThrow(
      'sampler stale: no successful sample for 42s',
    )
  })

  it('falls back to the status when the error body is not JSON', async () => {
    stubFetch({ ok: false, status: 503, body: new Error('not json') })
    await expect(getJSON('/api/snapshot')).rejects.toThrow('/api/snapshot → HTTP 503')
  })

  it('falls back to the status when the error body has no message', async () => {
    stubFetch({ ok: false, status: 500, body: {} })
    await expect(getJSON('/api/top')).rejects.toThrow('/api/top → HTTP 500')
  })
})
