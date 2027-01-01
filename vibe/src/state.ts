import { mkdir, readFile, readdir, rename, rm, stat, utimes, writeFile } from "node:fs/promises"
import { dirname, join } from "node:path"

import { isSessionId } from "./identity.ts"

export type SessionState = {
  sessionId: string
  cwd?: string
  busy: boolean
  started: number
  // Milliseconds at the last write; session files only. The file's mtime
  // decides staleness, this decides which session spoke last, and the
  // mtime's finer grain breaks same-millisecond ties.
  updated?: number
}

// A session file silent this long no longer counts as working: a crashed
// session must not pin presence, and a mid-turn gap only costs a truthful
// "idle", never lost mail. The file itself dies a day later.
const STALE_AFTER_SECONDS = 900
export const GC_AFTER_SECONDS = 86400

function statePath(pluginData: string): string {
  return join(pluginData, "state.json")
}

function sessionStatePath(pluginData: string, sessionId: string): string {
  return join(pluginData, `state-${sessionId}.json`)
}

const LOCK_STALE_MS = 5000

/**
 * The hook and the MCP server are different processes and both rewrite the
 * same state file. `mkdir` is the lock. A lock older than a few seconds is
 * dropped, so a killed hook cannot leave the session stuck.
 */
export async function withStateLock<T>(pluginData: string, job: () => Promise<T>): Promise<T> {
  const lock = join(pluginData, "state.lock")
  await mkdir(pluginData, { recursive: true })
  for (;;) {
    try {
      await mkdir(lock)
      break
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "EEXIST") throw error
      const info = await stat(lock).catch(() => undefined)
      if (info && Date.now() - info.mtimeMs > LOCK_STALE_MS) {
        // Move the stale lock aside in one atomic step. Two waiters cannot
        // both win the rename, which a plain remove then mkdir could not stop.
        const aside = `${lock}.${process.pid}.${Math.random().toString(36).slice(2)}.stale`
        try {
          await rename(lock, aside)
        } catch {
          continue
        }
        await rm(aside, { recursive: true, force: true }).catch(() => {})
        continue
      }
      await new Promise((resolve) => setTimeout(resolve, 10))
    }
  }
  // A slow job must not look like a killed one. Keep the lock's mtime fresh
  // while it runs; the holder clears this before it leaves.
  const heartbeat = setInterval(() => {
    void utimes(lock, new Date(), new Date()).catch(() => {})
  }, 1000)
  heartbeat.unref?.()
  try {
    return await job()
  } finally {
    clearInterval(heartbeat)
    await rm(lock, { recursive: true, force: true })
  }
}

async function writeJson(path: string, value: unknown): Promise<void> {
  await mkdir(dirname(path), { recursive: true })
  const temp = `${path}.${process.pid}.${Math.random().toString(36).slice(2)}.tmp`
  try {
    await writeFile(temp, JSON.stringify(value))
    await rename(temp, path)
  } catch (error) {
    await rm(temp, { force: true }).catch(() => {})
    throw error
  }
}

function parseState(value: unknown, sessionId: string): SessionState | undefined {
  if (typeof value !== "object" || value === null) return undefined
  const record = value as Record<string, unknown>
  if (record.sessionId !== sessionId) return undefined
  if (typeof record.started !== "number" || !Number.isFinite(record.started)) return undefined
  return {
    sessionId,
    ...(typeof record.cwd === "string" && record.cwd !== "" ? { cwd: record.cwd } : {}),
    busy: record.busy === true,
    started: record.started,
    ...(typeof record.updated === "number" && Number.isFinite(record.updated)
      ? { updated: record.updated }
      : {}),
  }
}

async function readState(path: string, sessionId: string): Promise<SessionState | undefined> {
  try {
    const value = JSON.parse(await readFile(path, "utf8")) as unknown
    return parseState(value, sessionId)
  } catch {
    return undefined
  }
}

export async function loadState(pluginData: string, sessionId: string): Promise<SessionState | undefined> {
  if (!isSessionId(sessionId)) return undefined
  return readState(sessionStatePath(pluginData, sessionId), sessionId)
}

/** Create the install's liveness record on first use; `started` never moves. */
export async function installState(pluginData: string, installKey: string): Promise<SessionState | undefined> {
  if (!isSessionId(installKey)) return undefined
  const path = statePath(pluginData)
  const existing = await readState(path, installKey)
  if (existing) return existing
  const next: SessionState = { sessionId: installKey, busy: false, started: Math.floor(Date.now() / 1000) }
  await writeJson(path, next)
  return next
}

/** Create or patch one Vibe session's state; the file's mtime is its liveness. */
export async function updateSessionState(
  pluginData: string,
  sessionId: string,
  patch: { cwd?: string; busy?: boolean },
): Promise<SessionState | undefined> {
  if (!isSessionId(sessionId)) return undefined
  const path = sessionStatePath(pluginData, sessionId)
  const existing = await readState(path, sessionId)
  const next: SessionState = {
    sessionId,
    busy: patch.busy ?? existing?.busy ?? false,
    started: existing?.started ?? Math.floor(Date.now() / 1000),
    updated: Date.now(),
  }
  const cwd = patch.cwd ?? existing?.cwd
  if (cwd) next.cwd = cwd
  await writeJson(path, next)
  return next
}

/**
 * The presence view of the whole install: identity and `started` from the
 * install record, `busy` from any session alive in the last
 * STALE_AFTER_SECONDS, `cwd` from the most recently active one. Files past
 * GC_AFTER_SECONDS are deleted on the way.
 */
export async function aggregateState(pluginData: string, installKey: string): Promise<SessionState | undefined> {
  if (!isSessionId(installKey)) return undefined
  const base = await readState(statePath(pluginData), installKey)
  if (!base) return undefined
  const live: { state: SessionState; mtimeMs: number }[] = []
  for (const entry of await readdir(pluginData).catch(() => [])) {
    const match = entry.match(/^state-(.+)\.json$/)
    if (!match) continue
    const path = join(pluginData, entry)
    const info = await stat(path).catch(() => undefined)
    if (!info) continue
    const ageSeconds = (Date.now() - info.mtimeMs) / 1000
    if (ageSeconds > GC_AFTER_SECONDS) {
      await rm(path, { force: true }).catch(() => {})
      continue
    }
    if (ageSeconds > STALE_AFTER_SECONDS) continue
    const state = await readState(path, match[1])
    if (state) live.push({ state, mtimeMs: info.mtimeMs })
  }
  // The working session's directory is the truthful one; when none is
  // working, the directory of whichever session spoke last.
  const sorted = live.sort(
    (a, b) =>
      (b.state.updated ?? 0) - (a.state.updated ?? 0) || b.mtimeMs - a.mtimeMs,
  )
  const active = sorted.find((item) => item.state.busy && item.state.cwd) ??
    sorted.find((item) => item.state.cwd)
  return {
    sessionId: installKey,
    busy: live.some((item) => item.state.busy),
    started: base.started,
    ...(active?.state.cwd ? { cwd: active.state.cwd } : {}),
  }
}
