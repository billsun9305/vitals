import { describe, expect, it } from 'vitest'
import { ago, coreLabels, gb, levelFor, pct, uptime } from './format'
import type { Core } from './types'

describe('levelFor', () => {
  it('uses the panel thresholds at 70% and 90%', () => {
    expect(levelFor(0)).toBe('nominal')
    expect(levelFor(69.9)).toBe('nominal')
    expect(levelFor(70)).toBe('warning')
    expect(levelFor(89.9)).toBe('warning')
    expect(levelFor(90)).toBe('critical')
    expect(levelFor(100)).toBe('critical')
  })
})

describe('formatters', () => {
  it('formats percentages, gigabytes and uptime', () => {
    expect(pct(12.34)).toBe('12.3%')
    expect(pct(12.34, 0)).toBe('12%')
    expect(gb(16384)).toBe('16.0 GB')
    expect(uptime(90)).toBe('1m')
    expect(uptime(3661)).toBe('1h 1m')
    expect(uptime(90061)).toBe('1d 1h')
  })

  it('labels how long ago a sample was', () => {
    expect(ago(0)).toBe('now')
    expect(ago(42)).toBe('−42s')
    expect(ago(90)).toBe('−1.5m')
    expect(ago(120)).toBe('−2m')
  })
})

describe('coreLabels', () => {
  it('numbers cores by position within their kind', () => {
    const core = (id: number, kind: Core['kind'], core_id: number): Core => ({
      id,
      kind,
      die_id: 0,
      core_id,
      pct: 0,
      freq_mhz: 0,
    })
    // The API's core_id is a cluster encoding (0, 10, 20 …), not a
    // count; the labels people read are positional.
    expect(coreLabels([core(0, 'E', 0), core(1, 'E', 10), core(2, 'P', 20), core(3, 'P', 30)])).toEqual([
      'E0',
      'E1',
      'P0',
      'P1',
    ])
  })
})
