// agent-hibernate's Claude Code mod: keeps the prompt draft across a sleep.
//
// The wrapper loads it with `--plugin-dir` (for that process only) and names
// two files in the environment:
//   AGENT_HIBERNATE_DRAFT_OUT  where to report the prompt box as it stands
//   AGENT_HIBERNATE_DRAFT_IN   on a resume, the draft to put back
// Without them it does nothing.
import type { Register } from 'claude-code'

let out: string | undefined
let last = ''
let lastAt = 0
/** When the draft was put back after a resume; -1 when the box never took it. */
let restored = 0
let draft = ''
let tries = 0
let restoring = false
let polling = false
/** The conversation the draft belongs to. */
let draftFor: string | undefined

/** Writes the prompt box to `out` on a change, and every few seconds so the
 *  wrapper can tell a report is newer than the last key it passed through.
 *  The wrapper takes the draft from the last report before it stops Claude
 *  (as Claude exits its box already reads empty). */
async function report($: any, force: boolean) {
  if (!out) return
  const box = await $.prompt.read()
  const now: number = await $.clock.now()
  if (!force && box.text === last && now - lastAt < 5000) return
  last = box.text
  lastAt = now
  // The conversation the box belongs to: the wrapper keeps a draft only for it.
  const session = await $.session.id()
  await $.fs.write(out, JSON.stringify({ text: box.text, cursor: box.cursor, at: now, restored, session }))
}

/** The prompt box mounts after session.start: try until it takes the draft. */
async function restore($: any) {
  // Switched to another conversation meanwhile: not there.
  if (draft && draftFor && (await $.session.id()) !== draftFor) {
    draft = ''
    restored = -1
  }
  if (!draft) {
    restoring = false
    return
  }
  const filled = await $.prompt.fill({ text: draft, mode: 'replace' })
  if (filled.isFilled || ++tries >= 60) {
    restored = filled.isFilled ? await $.clock.now() : -1
    draft = '' // once: a later session.start in this process must not fill it again
    restoring = false
    await report($, true)
    return
  }
  $.clock.after(100, () => void restore($))
}

export const register: Register = on => {
  on('session.start', async ($, e, next) => {
    const r = await next(e)
    if (!e.isInteractive) return r
    out = await $.env.get('AGENT_HIBERNATE_DRAFT_OUT')
    if (!out) return r
    const from = await $.env.get('AGENT_HIBERNATE_DRAFT_IN')
    // Only into the conversation the draft came from, never a fresh one.
    const expect = await $.env.get('AGENT_HIBERNATE_DRAFT_SESSION')
    const here = await $.session.id()
    if (from && expect && here !== expect) {
      restored = -1
      await $.env.set('AGENT_HIBERNATE_DRAFT_IN', undefined)
    } else if (from) {
      draftFor = expect || here
      try {
        draft = JSON.parse(await $.fs.read(from)).text ?? ''
      } catch {
        draft = '' // already put back (the wrapper removes the file), or none
      }
      await $.env.set('AGENT_HIBERNATE_DRAFT_IN', undefined)
    }
    if (draft && !restored && !restoring) {
      restoring = true
      $.clock.after(0, () => void restore($))
    }
    if (!polling) {
      polling = true
      $.clock.every(1000, () => void report($, false))
    }
    await report($, true)
    return r
  })
}
