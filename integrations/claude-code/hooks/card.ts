// Muistio's session-start card for Claude Code.
//
// At a new session (or /clear) the `muistio hook SessionStart` command
// would print its note as `systemMessage`, a plain block under
// "SessionStart:startup says:". This module asks for the note in a file
// instead (`muistio_session_start_card_file` in the hook's input), and
// draws it in a framed card titled "muistio", with Muistio's mark (a
// notepad and a red pen, the site's logo) beside it. The card is display only: the model and the transcript never read it,
// so the panel link's token stays out of both.
//
// Where the module cannot draw (another surface, an older Claude Code, a
// file that never came), the hook's own note stands, or a dim line says why.
import type { EngineInterface, Register, RenderElement } from 'claude-code'

const CARD_FILE_KEY = 'muistio_session_start_card_file'
const CARD_FOLDER = 'session-start-card'
const TERMINAL_ENTRYPOINT = 'cli'
const TERMINAL_SURFACE = 'terminal'
// The first build that draws a placed row (claude-mem draws its card from
// the same one).
const MINIMUM_VERSION = [2, 1, 326]
// A compaction gives the model its memories again, so the card shows too.
const SOURCES = ['startup', 'clear', 'compact']
const SAFE_SESSION_ID = /^[A-Za-z0-9_-]+$/
// If no hook context row comes to place the card after, place it anyway.
const PLACE_AFTER_MS = 1500

const TITLE = 'muistio'
const BLUE = '#5B9BF0'
// The mark's colours: outline, paper, ruled lines, pen.
const MARK_COLORS: Record<string, number> = {
  K: 0x2c4fb8,
  W: 0xf5f7fa,
  L: 0x9aa6bf,
  R: 0xd2402a,
}
// Muistio's mark, a notepad with a red pen, 18 by 11 pixels. A dot is the
// terminal's own background, so the mark reads on dark and light alike.
const MARK = [
  '...KKKKKKKKKK.....',
  '...KWWWWWWWWK.....',
  '...KWLLLLLLWK.....',
  '...KWWWWWWWWK.....',
  '...KWLLLLLLWK.....',
  '...KWWWWWWWWK.....',
  '...KWLLLLWWWK..RR.',
  '...KWWWWWWWWK.RR..',
  '...KWWWWWWWWKRR...',
  '...KKKKKKKKKRR....',
  '...........R......',
]
const DEFAULT_COLOR = 0x01000000
const UPPER_HALF = 0x2580
const LOWER_HALF = 0x2584
const SPACE = 0x20

type Run = { text: string; color?: string; isBold: boolean; isDim: boolean }
type Card = { id: string; lines: Run[][] }
/** The card drawn, and the one waiting for its place. */
type Cards = { drawn: Card | null; waiting: Card | null }

function supported(version: string | undefined): boolean {
  const match = /^(\d+)\.(\d+)\.(\d+)/.exec(version ?? '')
  if (!match) return false
  for (let i = 0; i < MINIMUM_VERSION.length; i += 1) {
    const part = Number(match[i + 1])
    const least = MINIMUM_VERSION[i] ?? 0
    if (part !== least) return part > least
  }
  return true
}

const SGR = /\x1b\[([0-9;]*)m/g
// What a drawn text refuses: control characters and lone surrogates.
const UNDRAWABLE = /[\x00-\x08\x0b\x0c\x0e-\x1f\x7f-\x9f\uD800-\uDFFF]/gu

function hex(r: number, g: number, b: number): string {
  return '#' + [r, g, b].map((n) => n.toString(16).padStart(2, '0')).join('')
}

/** The note's escape codes (as `src/banner.rs` writes them) as styled runs. */
export function parseLines(text: string): Run[][] {
  return text.split(/\r?\n/).map((line) => {
    const runs: Run[] = []
    let color: string | undefined
    let isBold = false
    let isDim = false
    let from = 0
    const add = (raw: string) => {
      const t = raw.replace(UNDRAWABLE, '')
      if (t) runs.push({ text: t, color, isBold, isDim })
    }
    for (const m of line.matchAll(SGR)) {
      add(line.slice(from, m.index))
      const codes = (m[1] || '0').split(';').map(Number)
      for (let i = 0; i < codes.length; i += 1) {
        const c = codes[i]
        if (c === 0) {
          color = undefined
          isBold = false
          isDim = false
        } else if (c === 1) isBold = true
        else if (c === 2) isDim = true
        else if (c === 22) {
          isBold = false
          isDim = false
        } else if (c === 33) color = 'warning'
        else if (c === 39 || c === 97) color = undefined
        else if ((c === 38 || c === 48) && codes[i + 1] === 2) {
          if (c === 38) color = hex(codes[i + 2] ?? 0, codes[i + 3] ?? 0, codes[i + 4] ?? 0)
          i += 4
        }
      }
      from = (m.index ?? 0) + m[0].length
    }
    add(line.slice(from))
    return runs
  })
}

/**
 * Muistio's mark in half blocks: `scale` 1 is 18 by 11 pixels, 6 rows of the
 * terminal; `scale` 2 doubles each pixel.
 */
export function mark(scale: number): { columns: number; rows: number; cells: string } {
  const width = 18 * scale
  const height = 11 * scale
  const rows = Math.ceil(height / 2)
  const pixel = (x: number, y: number) => {
    const at = MARK[Math.floor(y / scale)]?.[Math.floor(x / scale)] ?? '.'
    return MARK_COLORS[at] ?? DEFAULT_COLOR
  }
  const words = new Uint32Array(width * rows * 3)
  let i = 0
  for (let r = 0; r < rows; r += 1) {
    for (let x = 0; x < width; x += 1) {
      const top = pixel(x, 2 * r)
      const bottom = pixel(x, 2 * r + 1)
      // A cell with an empty half draws only the other half on the
      // terminal's own background: a half block in the default colour would
      // show as a grey stripe.
      if (top === DEFAULT_COLOR && bottom === DEFAULT_COLOR) {
        words[i++] = SPACE
        words[i++] = DEFAULT_COLOR
        words[i++] = DEFAULT_COLOR
      } else if (top === DEFAULT_COLOR) {
        words[i++] = LOWER_HALF
        words[i++] = bottom
        words[i++] = DEFAULT_COLOR
      } else {
        words[i++] = UPPER_HALF
        words[i++] = top
        words[i++] = bottom
      }
    }
  }
  const bytes = new Uint8Array(words.buffer)
  let binary = ''
  for (let b = 0; b < bytes.length; b += 1) binary += String.fromCharCode(bytes[b] ?? 0)
  return { columns: width, rows, cells: btoa(binary) }
}

function cardFrom(fileText: string, id: string): Card | null {
  let slot: unknown
  try {
    slot = JSON.parse(fileText)
  } catch {
    return null
  }
  const text = (slot as { text?: unknown } | null)?.text
  if (typeof text !== 'string' || text.trim() === '') return null
  return { id, lines: parseLines(text) }
}

function notShown(error: unknown): string {
  return `muistio: the session-start card is not shown: ${error instanceof Error ? error.message : String(error)}`
}

/** Places `next` in the conversation; the card drawn before stays if it cannot. */
async function place($: EngineInterface, cards: Cards, next: Card): Promise<void> {
  const before = cards.drawn
  cards.drawn = next
  try {
    const placed = await $.ui.place({ id: next.id })
    if (!placed.isPlaced && !('requestId' in placed && placed.requestId)) {
      throw new Error('reason' in placed ? String(placed.reason) : 'not placed')
    }
    $.ui.invalidate('ui.render')
  } catch (error) {
    cards.drawn = before
    $.ui.log(notShown(error))
  }
}

export const register: Register = (on) => {
  const cards: Cards = { drawn: null, waiting: null }

  on('classic.SessionStart', async ($, e, next) => {
    cards.waiting = null
    if (!SOURCES.includes(String(e.source)) || !SAFE_SESSION_ID.test(String(e.session_id))) return next(e)
    let slot: string | null = null
    let startedAt = 0
    try {
      if ((await $.env.get('CLAUDE_CODE_ENTRYPOINT')) === TERMINAL_ENTRYPOINT) {
        const engine = await $.session.version()
        if (supported(engine.base ?? engine.version)) {
          const data = (await $.process.hookEnv()).CLAUDE_PLUGIN_DATA
          if (data) {
            startedAt = await $.clock.now()
            slot = `${data.replace(/[\\/]+$/, '')}/${CARD_FOLDER}/${e.session_id}.${startedAt}.json`
          }
        }
      }
    } catch (error) {
      $.ui.log(notShown(error), { to: 'debug' })
    }
    if (slot === null) return next(e)

    // The hook reads the extra field from its input; the engine passes it on.
    const result = await next({ ...e, [CARD_FILE_KEY]: slot } as typeof e)
    try {
      // No file: the hook showed nothing, or its own note (MUISTIO_BANNER=0,
      // an empty store, an older muistio).
      if (!(await $.fs.exists(slot))) return result
      const found = cardFrom(await $.fs.read(slot), `session-start-${startedAt}`)
      await $.fs.remove(slot).catch(() => undefined)
      if (!found) throw new Error(`${slot} holds no note`)
      // Placed after the start's context rows, so it reads below them.
      cards.waiting = found
      $.clock.after(PLACE_AFTER_MS, async () => {
        if (cards.waiting !== found) return
        cards.waiting = null
        await place($, cards, found)
      })
    } catch (error) {
      $.ui.log(notShown(error))
    }
    return result
  })

  on(
    'session.append',
    { door: 'hook-context', origin: { kind: 'hook', event: 'SessionStart' }, message: { name: 'hook_additional_context' } },
    async ($, e, next) => {
      const kept = await next(e)
      const found = cards.waiting
      if (found) {
        cards.waiting = null
        await place($, cards, found)
      }
      return kept
    },
  )

  on('ui.render', { component: 'Placed' }, async ($, e, next) => {
    const card = cards.drawn
    if (!card || e.props.plugin !== $.plugin.name || e.props.id !== card.id) return next(e)
    const { Box, Text } = $.ui.resolve(e)
    const frame = { flexDirection: 'column', borderStyle: 'round', borderColor: BLUE, paddingX: 1 } as const
    const title = h(Text, { weight: 'bold', color: BLUE }, TITLE)
    const lines = card.lines.map((runs) =>
      h(
        Text,
        // A line longer than the card is cut, not wrapped under itself.
        { wrap: 'truncate-end' },
        // An empty Text takes no row: a space keeps the blank line.
        runs.length === 0
          ? ' '
          : runs.map((r) => h(Text, { color: r.color, dimColor: r.isDim, weight: r.isBold ? 'bold' : undefined }, r.text)),
      ),
    )
    const columns = e.surface === TERMINAL_SURFACE ? (e.viewport?.columns ?? 0) : 0
    const scale = columns >= 140 ? 2 : columns >= 90 ? 1 : 0
    if (e.surface !== TERMINAL_SURFACE || scale === 0) return h(Box, frame, title, lines) as RenderElement
    const { Raster } = $.ui.resolve(e)
    return h(
      Box,
      frame,
      h(
        Box,
        { flexDirection: 'row', columnGap: 3 },
        h(Box, { flexDirection: 'column', minWidth: 0, flexGrow: 1 }, title, lines),
        h(Box, { flexDirection: 'column', flexShrink: 0, paddingTop: 1 }, h(Raster, { key: 'mark', ...mark(scale) })),
      ),
    ) as RenderElement
  })
}
