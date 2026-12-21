import { describe, expect, test } from 'claude-code/testing'
import { flag, parseLines } from '../hooks/card.ts'

describe('the note as the card reads it', () => {
  test('colours, bold and dim become runs; escape codes are gone', async () => {
    const [line] = parseLines('\x1b[1;38;2;91;155;240mGiven\x1b[0m \x1b[2m#12\x1b[0m \x1b[33m▲\x1b[0m')
    expect(line).toEqual([
      { text: 'Given', color: '#5b9bf0', isBold: true, isDim: false },
      { text: ' ', color: undefined, isBold: false, isDim: false },
      { text: '#12', color: undefined, isBold: false, isDim: true },
      { text: ' ', color: undefined, isBold: false, isDim: false },
      { text: '▲', color: 'warning', isBold: false, isDim: false },
    ])
  })
  test('a blank line stays a line', async () => {
    expect(parseLines('a\n\nb').map((l) => l.length)).toEqual([1, 0, 1])
  })
})

describe('the flag', () => {
  test('keeps the flag proportions, 18 by 11, in half blocks', async () => {
    const small = flag(1)
    expect([small.columns, small.rows]).toEqual([18, 6])
    const large = flag(2)
    expect([large.columns, large.rows]).toEqual([36, 11])
    // Three little-endian u32 words a cell.
    expect(atob(small.cells).length).toBe(18 * 6 * 12)
  })
})
