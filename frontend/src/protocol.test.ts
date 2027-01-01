import { describe, expect, it } from 'vitest'
import { manifestText } from './protocol'
import { nextConcurrency } from './transfer'

describe('transfer protocol', () => {
  it('uses the same canonical form for an empty manifest as Rust', () => {
    expect(manifestText(0, [])).toBe('parcel-v1\n0\n4194304\n\n')
  })

  it('bounds upload concurrency and lowers it after retries', () => {
    expect(nextConcurrency(2, 120, 100, false)).toBe(3)
    expect(nextConcurrency(3, 120, 100, false)).toBe(3)
    expect(nextConcurrency(3, 120, 100, true)).toBe(2)
    expect(nextConcurrency(2, 50, 100, false)).toBe(1)
    expect(nextConcurrency(1, 20, 100, true)).toBe(1)
  })
})
