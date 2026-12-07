import { deliveryText } from "./shared/peer.ts"
import { DETAIL_REFRESH_SECONDS, validId, type PeerMessage } from "./shared/protocol.ts"
import { receiveOnce } from "./shared/receive.ts"
import { Spool } from "./shared/spool.ts"
import { readSummary } from "./summary.ts"
import {
  appendPending,
  listStates,
  loadState,
  peerIdOf,
  publish,
  removeState,
  saveState,
  takePending,
  unpublish,
  type PendingNote,
  type SessionState,
} from "./state.ts"

/** Under the host cap of 10,000 characters on `additionalContext`. */
export const MAX_HOOK_CHARS = 9000

/**
 * `systemMessage` is drawn as a hook annotation and the host clips it at 256
 * characters. A longer value gains a cut marker, so the line stays under that.
 */
const MAX_NOTICE_CHARS = 256

const CONTINUED = "\n[continued]"

const EVENT_NAMES: Record<string, string> = {
  session_start: "SessionStart",
  session_end: "SessionEnd",
  user_prompt_submit: "UserPromptSubmit",
  pre_tool_use: "PreToolUse",
  post_tool_use: "PostToolUse",
  stop: "Stop",
  stop_cancelled: "StopCancelled",
  notification: "Notification",
}

function record(value: unknown): Record<string, unknown> {
  return typeof value === "object" && value !== null ? (value as Record<string, unknown>) : {}
}

function text(value: unknown): string | undefined {
  return typeof value === "string" && value !== "" ? value : undefined
}

/** Claude's PascalCase name when it is present, otherwise grok's snake_case one. */
export function canonicalEvent(event: unknown): string {
  const body = record(event)
  const pascal = text(body.hook_event_name)
  if (pascal) return pascal
  const snake = text(body.hookEventName) ?? ""
  return EVENT_NAMES[snake] ?? snake
}

function sessionOf(event: unknown): string | undefined {
  const body = record(event)
  const id = text(body.sessionId) ?? text(body.session_id)
  return id && validId(id) ? id : undefined
}

function subagentOf(event: unknown): boolean {
  const body = record(event)
  return text(body.subagentType) !== undefined || text(body.subagent_type) !== undefined
}

function noteOf(event: unknown): string {
  const body = record(event)
  return text(body.notificationType) ?? text(body.notification_type) ?? ""
}

function cwdOf(event: unknown): string | undefined {
  const body = record(event)
  return text(body.cwd) ?? text(body.workspaceRoot)
}

export type DeliveryNote = PendingNote

/**
 * How many of `notes` fit in one hook.
 *
 * A note that fits goes out whole. Notes after it wait for the next hook.
 * Only a note that is itself longer than the cap is split, and every piece
 * but the last ends with `[continued]` so the tail stays the same note.
 */
export function packDelivery(notes: DeliveryNote[], max = MAX_HOOK_CHARS): { included: DeliveryNote[]; rest: DeliveryNote[] } {
  const included: DeliveryNote[] = []
  let used = 0
  for (let i = 0; i < notes.length; i++) {
    const note = notes[i]
    if (!note) continue
    const sep = included.length === 0 ? 0 : 1
    if (used + sep + note.text.length <= max) {
      included.push(note)
      used += sep + note.text.length
      continue
    }
    if (included.length > 0) return { included, rest: notes.slice(i) }
    const room = max - CONTINUED.length
    const head = takePrefix(note.text, room)
    if (head.length === 0 || head.length >= note.text.length) {
      included.push(note)
      return { included, rest: notes.slice(i + 1) }
    }
    included.push({ ...note, text: head + CONTINUED })
    const tail = note.text.slice(head.length)
    const rest = notes.slice(i + 1)
    if (tail !== "") rest.unshift({ ...note, text: tail, continued: true })
    return { included, rest }
  }
  return { included, rest: [] }
}

/** A code-point prefix whose UTF-16 length stays within `max`. */
function takePrefix(text: string, max: number): string {
  let out = ""
  for (const char of text) {
    if (out.length + char.length > max) break
    out += char
  }
  return out
}

/** One short line for the transcript. The model still reads the full text. */
function systemNotice(notes: DeliveryNote[]): string {
  const lines = notes.map((note) => note.text.replace(/[\u0000-\u001f]+/g, " ").replace(/ +/g, " ").trim())
  const chosen: string[] = []
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i]
    if (!line) continue
    const hiddenAfter = lines.length - (chosen.length + 1)
    const suffix = hiddenAfter > 0 ? `\n(+${hiddenAfter} more)` : ""
    const candidate = [...chosen, line].join("\n") + suffix
    if ([...candidate].length <= MAX_NOTICE_CHARS) {
      chosen.push(line)
      continue
    }
    if (chosen.length === 0) {
      const mark = hiddenAfter > 0 ? ` (+${hiddenAfter} more)` : ""
      const room = MAX_NOTICE_CHARS - [...mark].length - 1
      return `${takePrefix(line, Math.max(room, 1))}…${mark}`
    }
    break
  }
  const hidden = lines.length - chosen.length
  return chosen.join("\n") + (hidden > 0 ? `\n(+${hidden} more)` : "")
}

/**
 * The text a hook prints. Empty means the hook has nothing to add.
 *
 * `additionalContext` is the note the model reads. Stop treats it as a reason
 * to keep the turn going. PostToolUse attaches it to the tool result.
 * `systemMessage` is the short line Grok draws for the user. Callers pass
 * notes that already fit; `packDelivery` is what keeps the rest.
 */
export function hookReply(event: "PostToolUse" | "Stop", notes: DeliveryNote[]): string {
  if (notes.length === 0) return ""
  return JSON.stringify({
    systemMessage: systemNotice(notes),
    hookSpecificOutput: { hookEventName: event, additionalContext: notes.map((note) => note.text).join("\n") },
  })
}

async function drain(input: {
  spool: Spool
  runtime: string
  sessionId: string
  ownSessions: ReadonlySet<string>
}): Promise<DeliveryNote[]> {
  const lines: DeliveryNote[] = []
  await receiveOnce({
    spool: input.spool,
    peerID: peerIdOf(input.sessionId),
    instance: `grok-${process.pid}`,
    host: "grok",
    addressing: {
      ownSession: input.sessionId,
      owns: (id) => input.ownSessions.has(id),
    },
    deliver: async (message: PeerMessage, target: string) => {
      const rendered = deliveryText(message)
      const flags = { wake: message.wake === true }
      if (target === input.sessionId) {
        lines.push({ text: rendered, expires: message.expires, wake: flags.wake, continued: false })
        return "delivered"
      }
      if (input.ownSessions.has(target)) {
        await appendPending(input.runtime, target, rendered, message.expires, flags)
        return "delivered"
      }
      // addressFor already drops an own-host address we do not own. If a
      // future change reaches here, no later pass could deliver it either.
      return "dead"
    },
  })
  const pending = await takePending(input.runtime, input.sessionId)
  // A wake request cannot start a turn on this host, so when the next turn
  // does start, its mail goes first. The tail of a note split across hooks
  // goes ahead of that, so the pieces stay one note. The sort is stable, so
  // everything else keeps the oldest-first order.
  const all = [...lines, ...pending]
  all.sort((a, b) => {
    const continued = Number(b.continued) - Number(a.continued)
    if (continued !== 0) return continued
    return Number(b.wake) - Number(a.wake)
  })
  return all
}

/**
 * Apply one hook event.
 *
 * A subagent event is ignored. Its session is not a peer, and its teardown
 * must not retire the session that spawned it. Presence is written here, and
 * the daemon writes it again on a timer so an idle session stays visible.
 */
export async function handleEvent(input: {
  event: unknown
  grokPid: number
  spoolRoot: string
  runtime: string
  env?: NodeJS.ProcessEnv
}): Promise<string> {
  if (subagentOf(input.event)) return ""
  const sessionId = sessionOf(input.event)
  if (!sessionId) return ""
  const spool = new Spool(input.spoolRoot)
  await spool.prepare()
  const name = canonicalEvent(input.event)
  if (name === "SessionEnd") {
    await unpublish(spool, sessionId)
    await removeState(input.runtime, sessionId)
    return ""
  }

  const now = Date.now()
  const existing = await loadState(input.runtime, sessionId)
  const state: SessionState = existing ?? {
    sessionId,
    grokPid: input.grokPid,
    busy: false,
    waiting: false,
    started: Math.floor(now / 1000),
    detailChecked: 0,
  }
  if (input.grokPid > 0) state.grokPid = input.grokPid
  const cwd = cwdOf(input.event)
  if (cwd) state.cwd = cwd

  const note = noteOf(input.event)
  if (name === "SessionStart" || name === "StopCancelled" || note === "idle_prompt") {
    state.busy = false
    state.waiting = false
  }
  if (name === "UserPromptSubmit" || name === "PostToolUse") {
    state.busy = true
    state.waiting = false
  }
  if (note === "permission_prompt") state.waiting = true

  let reply = ""
  if (name === "PostToolUse" || name === "Stop") {
    const own = new Set((await listStates(input.runtime)).map((item) => item.sessionId))
    own.add(sessionId)
    const notes = await drain({ spool, runtime: input.runtime, sessionId, ownSessions: own })
    const packed = packDelivery(notes)
    for (const note of packed.rest) {
      await appendPending(input.runtime, sessionId, note.text, note.expires, {
        wake: note.wake,
        continued: note.continued,
      })
    }
    reply = hookReply(name, packed.included)
    if (name === "Stop") {
      state.busy = packed.included.length > 0
      state.waiting = false
    }
  }

  if (name === "SessionStart" || now - state.detailChecked >= DETAIL_REFRESH_SECONDS * 1000) {
    try {
      const detail = readSummary(sessionId, state.cwd, input.env)
      if (detail.title) state.title = detail.title
      if (detail.model) state.model = detail.model
      state.detailChecked = now
    } catch {
      /* a missing session store leaves the title blank until the next pass */
    }
  }

  await saveState(input.runtime, state)
  await publish(spool, state).catch(() => {})
  return reply
}
