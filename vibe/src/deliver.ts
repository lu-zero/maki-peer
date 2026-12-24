import { deliveryText } from "./shared/peer.ts"
import { receiveOnce } from "./shared/receive.ts"
import { Spool } from "./shared/spool.ts"
import { MAX_DELIVERY_CHARS, ORIGIN_HOST } from "./identity.ts"
import { peerIdOf } from "./presence.ts"

/**
 * Claim this session's inbox and return the hook stdout that carries it.
 *
 * The pre_agent and post_tool hooks return it as `additional_context`; either
 * may claim. Empty means there was nothing to add. post_agent cannot carry
 * this text: its stdout can only accept the turn or ask for a retry.
 */
export async function takeMail(spool: Spool, sessionId: string): Promise<string> {
  const lines: { wake: boolean; text: string }[] = []
  await receiveOnce({
    spool,
    peerID: peerIdOf(sessionId),
    instance: `vibe-${process.pid}`,
    host: ORIGIN_HOST,
    addressing: {
      ownSession: sessionId,
      owns: (id) => id === sessionId,
    },
    deliver: async (message) => {
      lines.push({ wake: message.wake === true, text: deliveryText(message) })
      return "delivered"
    },
  })
  if (lines.length === 0) return ""
  // A wake request cannot start a turn on this host, so when the next turn
  // does start its mail goes first, putting the note the sender cared about
  // at the top of the attached context. The sort is stable: the rest keeps
  // the oldest-first order.
  lines.sort((a, b) => Number(b.wake) - Number(a.wake))
  let text = lines.map((line) => line.text).join("\n")
  if (text.length > MAX_DELIVERY_CHARS) {
    // The cap counts UTF-16 units, so a cut can land inside a surrogate pair.
    // Keep the whole code point: half of one is not text a model can read.
    let cut = MAX_DELIVERY_CHARS
    const last = text.charCodeAt(cut - 1)
    const next = text.charCodeAt(cut)
    if (last >= 0xd800 && last <= 0xdbff && next >= 0xdc00 && next <= 0xdfff) cut += 1
    text = `${text.slice(0, cut)}\n[truncated]`
  }
  return JSON.stringify({ hook_specific_output: { additional_context: text } })
}
