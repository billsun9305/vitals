// @vitest-environment jsdom
//
// Component tests for the dashboard's failure surface: what the page
// shows when the sampler is stale (HTTP 503 from /api/snapshot), that
// Retry recovers it, and that a mid-session failure keeps the last
// good sample on screen behind a stale banner instead of blanking.
// The pure API error contract is covered in api.test.ts; these render
// the real App against a stubbed fetch, so they also pin the React /
// react-dom pairing — a version skew between the two throws on import
// and every test here fails before it starts.
import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import App from './App'
import type { Snapshot } from './types'

const SNAPSHOT: Snapshot = {
  schema_version: 1,
  sampled_at: '2026-12-30T07:00:00Z',
  sample_ms: 12,
  host: { chip: 'Apple M4', model: 'Mac16,1', ecpu_cores: 4, pcpu_cores: 6, gpu_cores: 10, ncpu: 10 },
  cpu_pct: 23.5,
  cpu_scaled_pct: 31.2,
  ecpu_pct: 18,
  ecpu_freq_mhz: 2400,
  pcpu_pct: 27,
  pcpu_freq_mhz: 3800,
  cores: [
    { id: 0, kind: 'E', die_id: 0, core_id: 0, pct: 18, freq_mhz: 2400 },
    { id: 1, kind: 'P', die_id: 0, core_id: 4, pct: 27, freq_mhz: 3800 },
  ],
  gpu_pct: 9.5,
  gpu_freq_mhz: 900,
  mem_total_mb: 32768,
  mem_used_mb: 16384,
  swap_total_mb: 0,
  swap_used_mb: 0,
  mem_pressure: 'normal',
  power_total_w: 8.25,
  power_cpu_w: 3.5,
  power_gpu_w: 1.25,
  power_ane_w: 0,
  power_ram_w: 1,
  power_sys_w: 2.5,
  temp_cpu_c: 52,
  temp_gpu_c: 48,
  load_avg: [1.2, 1.1, 1.0],
  uptime_s: 86400,
  thermal_state: 'nominal',
}

const STALE_ERROR = 'sampler stale: no successful sample for 42s'

/** Mutable server behaviour the tests flip mid-render. */
let snapshotFails = true
let snapshotCalls = 0

function jsonResponse(ok: boolean, status: number, body: unknown) {
  return { ok, status, json: async () => body }
}

beforeEach(() => {
  snapshotFails = true
  snapshotCalls = 0
  // jsdom has no layout engine, hence no ResizeObserver; the charts
  // only use it to track pixel width, which stays 0 under test.
  vi.stubGlobal(
    'ResizeObserver',
    class {
      observe() {}
      unobserve() {}
      disconnect() {}
    },
  )
  vi.stubGlobal(
    'fetch',
    vi.fn(async (path: string) => {
      if (path === '/api/snapshot') {
        snapshotCalls++
        return snapshotFails
          ? jsonResponse(false, 503, { error: STALE_ERROR })
          : jsonResponse(true, 200, SNAPSHOT)
      }
      if (path === '/api/version') return jsonResponse(true, 200, { schema_version: 1, version: '0.2.0' })
      // /api/top and /api/pressure: the App tolerates these failing and
      // simply omits the process table and verdict, which keeps these
      // tests about the snapshot path.
      return jsonResponse(false, 503, { error: STALE_ERROR })
    }),
  )
})

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
})

describe('App when the sampler is stale', () => {
  it('shows the server error and a Retry button instead of a blank page', async () => {
    render(<App />)
    expect(await screen.findByText('Vitals is not responding')).toBeTruthy()
    // The App renders String(error), so the server's words arrive with
    // the Error prefix; pin both halves of what the user actually sees.
    expect(screen.getByText(`Error: ${STALE_ERROR}`)).toBeTruthy()
    expect(screen.getByRole('button', { name: 'Retry now' })).toBeTruthy()
  })

  it('recovers when Retry is clicked after the sampler comes back', async () => {
    render(<App />)
    const retry = await screen.findByRole('button', { name: 'Retry now' })
    snapshotFails = false
    const callsBeforeClick = snapshotCalls
    fireEvent.click(retry)
    // The click itself asks again immediately, rather than waiting for
    // the next one-second poll tick.
    expect(snapshotCalls).toBeGreaterThan(callsBeforeClick)
    expect(await screen.findByText('Apple M4')).toBeTruthy()
    expect(screen.queryByText('Vitals is not responding')).toBeNull()
    expect(screen.getByText('live · 1 s')).toBeTruthy()
  })

  it('keeps the last good sample behind a stale banner when polling starts failing', async () => {
    snapshotFails = false
    render(<App />)
    expect(await screen.findByText('Apple M4')).toBeTruthy()
    expect(screen.getByText('live · 1 s')).toBeTruthy()

    snapshotFails = true
    const banner = await screen.findByRole('alert', {}, { timeout: 3000 })
    expect(banner.textContent).toContain('Not live — showing the last good sample')
    expect(banner.textContent).toContain(STALE_ERROR)
    // The dashboard itself stays up; only the banner is new.
    expect(screen.getByText('Apple M4')).toBeTruthy()
    expect(screen.queryByText('Vitals is not responding')).toBeNull()
  })
})
