import { describe, expect, test } from 'claude-code/testing'
import { mark, parseLines } from '../hooks/card.ts'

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

describe('the mark', () => {
  test('is 18 by 11 pixels in half blocks, doubled at scale 2', async () => {
    const small = mark(1)
    expect([small.columns, small.rows]).toEqual([18, 6])
    const large = mark(2)
    expect([large.columns, large.rows]).toEqual([36, 11])
    // Three little-endian u32 words a cell.
    expect(atob(small.cells).length).toBe(18 * 6 * 12)
    // No Finnish flag blue left anywhere in it.
    const words = new Uint32Array(Uint8Array.from(atob(large.cells), (c) => c.charCodeAt(0)).buffer)
    expect(words.includes(0x002f6c)).toBe(false)
    expect(words.includes(0xd2402a)).toBe(true)
    // No half block is drawn in the terminal's default colour: that shows
    // as a grey stripe beside the mark.
    for (let c = 0; c < words.length; c += 3) {
      if (words[c] === 0x2580) expect(words[c + 1]).not.toBe(0x01000000)
      if (words[c] === 0x2584) expect(words[c + 1]).not.toBe(0x01000000)
    }
  })
})
