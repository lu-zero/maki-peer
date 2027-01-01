import { basename, dirname } from "node:path"

import { validId } from "./shared/protocol.ts"

export const ORIGIN_HOST = "vibe"
export const ID_PREFIX = "vb"
export const LABEL = "vibe"

/**
 * How much of a delivery a hook will attach. Vibe accepts a megabyte of
 * hook stdout. The cap here matches the other host that attaches mail to a
 * tool result, so a burst reads the same length on both.
 */
export const MAX_DELIVERY_CHARS = 9000

/** Vibe session ids. A path segment that fails this is not a session. */
const SESSION_ID = /^[A-Za-z0-9][A-Za-z0-9_-]{0,127}$/

export function isSessionId(value: string): boolean {
  return SESSION_ID.test(value) && validId(value)
}

/** The directories Vibe roots a session's plugin data under. */
const SESSION_DATA_ROOTS = ["data", "plugin-data"]

/**
 * The identity a bound plugin runs under.
 *
 * `PLUGIN_DATA` is `<storage>/plugin-data/<segment>/<plugin>`. On current
 * Vibes the segment is what the install is keyed by: the sha256 of the
 * install path, truncated; layouts that keyed data per session put the
 * session id there instead. Either way it is the one name the plugin owns,
 * and the only one every part of this plugin agrees on: the MCP tools and
 * the presence publisher derive the peer from it alone, so the hook does
 * the same. The hook stdin payload carries Vibe's session id (a UUID), a
 * different namespace that must not be compared against the segment.
 */
export function sessionIdFromPluginData(pluginData: string): string | undefined {
  if (!SESSION_DATA_ROOTS.includes(basename(dirname(dirname(pluginData))))) return undefined
  const sessionId = basename(dirname(pluginData))
  return isSessionId(sessionId) ? sessionId : undefined
}
