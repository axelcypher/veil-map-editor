// Keeping a project in step through the own sync server (sync-server/ in this repo). The server
// stores bytes per item and revision and refuses a write that does not build on the newest one;
// what an item means is decided here: one item per project, the .veil JSON.
import { effect, signal } from '@preact/signals'
import { adoptProject, CLOUD_RECENT, confirmDialog, forgetRecent, reloadChangedRasters, rememberRecent } from './actions'
import { parseProject, serializeProject } from './project'
import { commitSource, notify, patchSource, source } from './store'
import { isLatest, mark, unmark, wasExchanged, type Marks } from './syncmarks'
import type { Project } from './types'

export interface SyncSettings {
  /** e.g. https://sync.example.org */
  url: string
  /** the secret that opens the space; the same on every device */
  code: string
  /** only needed once, when the space is made, if the server asks for it; dropped after that */
  serverKey: string
  /** upload changes and fetch new ones by itself */
  auto: boolean
}

export interface RemoteItem {
  name: string
  rev: number
  size: number
  updated: number
}

export type SyncState = 'off' | 'idle' | 'busy' | 'offline' | 'conflict' | 'error'

const SETTINGS_KEY = 'veil.sync'
const REVS_KEY = 'veil.sync.revs'
const MARKS_KEY = 'veil.sync.marks'
const SHAS_KEY = 'veil.sync.shas'
const PUSH_DELAY = 2000
const POLL_EVERY = 20_000

function readJson<T>(key: string, fallback: T): T {
  try {
    return { ...fallback, ...JSON.parse(localStorage.getItem(key) ?? '{}') }
  } catch {
    return fallback
  }
}
function writeJson(key: string, value: unknown) {
  try {
    localStorage.setItem(key, JSON.stringify(value))
  } catch {
    /* storage blocked */
  }
}

/** the own server; any other can be entered in the dialog */
export const DEFAULT_SYNC_URL = 'https://veilmap.pendzialek.net'

function readSettings(): SyncSettings {
  const stored = readJson<SyncSettings>(SETTINGS_KEY, { url: '', code: '', serverKey: '', auto: true })
  return { ...stored, url: stored.url.trim() || DEFAULT_SYNC_URL }
}

/** per device, never in the project file: the code is a password */
export const syncSettings = signal<SyncSettings>(readSettings())
syncSettings.subscribe(value => writeJson(SETTINGS_KEY, value))

export const syncStatus = signal<{ state: SyncState; text: string; rev?: number; at?: number; /** the item is gone from the server */ missing?: boolean }>({ state: 'off', text: 'Nicht verbunden' })

/** the project name of each item, for the recent list (the item name is only a slug) */
const NAMES_KEY = 'veil.sync.names'
export const remoteNames = signal<Record<string, string>>(readJson(NAMES_KEY, {}))
function remember(item: string, name: string) {
  remoteNames.value = { ...remoteNames.value, [item]: name }
  writeJson(NAMES_KEY, remoteNames.value)
  rememberRecent(CLOUD_RECENT + item)
}

/** the revision each item was last exchanged at, on this device */
const revs: Record<string, number> = readJson(REVS_KEY, {})
/** fingerprints of the states exchanged; the last one belongs to the revision in `revs` */
const marks: Marks = readJson(MARKS_KEY, {})
/**
 * The server's checksum of the revision in `revs`: a server put back to an older backup gives the
 * same numbers out again for other content. Older servers do not name it with a read, then only the number counts.
 */
const shas: Record<string, string> = readJson(SHAS_KEY, {})
const setSha = (item: string, sha: string | null | undefined) => {
  if (sha) shas[item] = sha
  else delete shas[item]
  writeJson(SHAS_KEY, shas)
}
const shaOf = (response: Response) => response.headers.get('x-sha256')
/** remembers that the server holds the state `json` (syncJson) at `rev` */
const record = (item: string, rev: number, json: string, sha?: string | null) => {
  revs[item] = rev
  mark(marks, item, json)
  writeJson(REVS_KEY, revs)
  writeJson(MARKS_KEY, marks)
  setSha(item, sha)
}
/** the same for the open project, which is compared with the server by that */
const setExchanged = (item: string, rev: number, json: string, sha?: string | null) => {
  record(item, rev, json, sha)
  exchanged = { item, json }
}

export const configured = () => {
  const s = syncSettings.value
  return !!s.url.trim() && s.code.trim().length >= 24
}

/** a new code: 24 random bytes, URL-safe, 32 characters */
export function newCode() {
  const bytes = crypto.getRandomValues(new Uint8Array(24))
  return btoa(String.fromCharCode(...bytes)).replace(/\+/g, '-').replace(/\//g, '_')
}

export class SyncError extends Error {
  /** HTTP status; 0 when the server was not reached */
  status: number
  body: Record<string, unknown>
  constructor(message: string, status = 0, body: Record<string, unknown> = {}) {
    super(message)
    this.status = status
    this.body = body
  }
}

/** the code is a password: it only leaves the device over https (or stays on it) */
export function addressProblem(url: string): string | null {
  let u: URL
  try {
    u = new URL(url)
  } catch {
    return 'Die Server-Adresse ist ungültig – sie beginnt mit https://.'
  }
  const local = /^(localhost|.+\.localhost|127\.\d+\.\d+\.\d+|\[::1\])$/.test(u.hostname)
  return u.protocol === 'https:' || (u.protocol === 'http:' && local) ? null : 'Die Server-Adresse muss mit https:// beginnen, sonst ginge der Code unverschlüsselt durchs Netz.'
}

/** One call to the server. The server key only goes along when an upload was refused without it. */
export async function request(path: string, init: RequestInit = {}, settings = syncSettings.peek()): Promise<Response> {
  const base = settings.url.trim().replace(/\/+$/, '')
  if (!base) throw new SyncError('Keine Server-Adresse eingetragen.')
  const problem = addressProblem(base)
  if (problem) throw new SyncError(problem)
  const headers = new Headers(init.headers)
  headers.set('Authorization', `Bearer ${settings.code.trim()}`)
  const key = init.method === 'PUT' ? settings.serverKey.trim() : ''
  const send = () => fetch(`${base}${path}`, { ...init, headers, cache: 'no-store', signal: AbortSignal.timeout(20_000) })
  let response: Response
  try {
    response = await send()
    if (response.status === 403 && key) {
      headers.set('X-Server-Key', key)
      response = await send()
    }
  } catch (error) {
    throw new SyncError(`Server nicht erreichbar (${error instanceof Error ? error.message : error})`)
  }
  // the space exists now and opens with its code alone: the key need not stay on the device
  const stored = syncSettings.peek()
  if (response.ok && key && stored.url === settings.url && stored.code === settings.code) syncSettings.value = { ...stored, serverKey: '' }
  if (response.ok || response.status === 304) return response
  const body = (await response.json().catch(() => ({}))) as Record<string, unknown>
  throw new SyncError(String(body.error ?? `HTTP ${response.status}`), response.status, body)
}

const describe = (error: unknown) => (error instanceof Error ? error.message : String(error))

/** checks address, code and server; answers with a short report */
export async function testConnection(settings: SyncSettings): Promise<string> {
  const base = settings.url.trim().replace(/\/+$/, '')
  const problem = addressProblem(base)
  if (problem) return problem
  try {
    const health = await fetch(`${base}/health`, { signal: AbortSignal.timeout(10_000) })
    if (!health.ok) return `Server antwortet mit HTTP ${health.status}.`
  } catch (error) {
    return `Server nicht erreichbar: ${describe(error)}`
  }
  try {
    const items = (await (await request('/v1/items', {}, settings)).json()) as RemoteItem[]
    return items.length ? `Verbunden – ${items.length} Einträge in diesem Bereich.` : 'Verbunden – der Bereich ist noch leer.'
  } catch (error) {
    return `Server erreichbar, aber: ${describe(error)}`
  }
}

export async function listRemote(): Promise<RemoteItem[]> {
  return (await (await request('/v1/items')).json()) as RemoteItem[]
}

// ---------------------------------------------------------------------------------------------
// one project, one item

/**
 * The JSON last exchanged with the server for the current item: what "no local change" means.
 * Null until the open project was compared with the server; only then may it be uploaded.
 */
let exchanged: { item: string; json: string } | null = null
let running = false
/** a first upload is under way: until it is through, the item is missing on the server */
let linking = false
let conflictOpen = false

const itemOf = (p: Project) => p.sync?.item ?? null
/** another project was opened while the server was asked about this one */
const movedOn = (item: string) => itemOf(source.peek()) !== item

/** what is exchanged: the project without the map view, which belongs to each device */
const syncJson = (p: Project) => serializeProject({ ...p, view: undefined as unknown as Project['view'] })

function slug(name: string) {
  const base = name.toLowerCase().normalize('NFKD').replace(/[^a-z0-9]+/g, '-').replace(/^-+|-+$/g, '').slice(0, 60) || 'projekt'
  const tail = Array.from(crypto.getRandomValues(new Uint8Array(3)), b => b.toString(16).padStart(2, '0')).join('')
  return `${base}-${tail}`
}

/** uploads the open project as an item the server does not have */
async function uploadNew(item: string) {
  const p = source.peek()
  const json = syncJson(p)
  setStatus('busy', 'Lädt hoch …')
  const response = await request(`/v1/items/${item}`, { method: 'PUT', headers: { 'If-Match': '"0"', 'Content-Type': 'application/json' }, body: json })
  const meta = (await response.json()) as { rev: number; sha256?: string }
  if (movedOn(item)) record(item, meta.rev, json, meta.sha256)
  else {
    setExchanged(item, meta.rev, json, meta.sha256)
    setStatus('idle', 'Synchronisiert', meta.rev)
  }
  remember(item, p.name)
}

/** uploads the open project as a new item and keeps it in step from now on */
export async function linkProject() {
  if (linking) return
  const item = slug(source.peek().name)
  linking = true
  try {
    patchSource({ sync: { item } })
    await uploadNew(item)
    notify('Projekt liegt jetzt auf dem Sync-Server.', 'ok')
  } catch (error) {
    if (!movedOn(item)) {
      patchSource({ sync: null })
      setStatus('error', describe(error))
    }
    notify(`Verknüpfen fehlgeschlagen: ${describe(error)}`, 'error')
  } finally {
    linking = false
  }
}

/** puts a project back that was deleted on the server; only ever on request */
export async function uploadAgain() {
  const item = itemOf(source.peek())
  if (!item || linking) return
  linking = true
  try {
    await uploadNew(item)
    notify('Projekt liegt wieder auf dem Sync-Server.', 'ok')
  } catch (error) {
    if (!movedOn(item)) setStatus('error', describe(error))
    notify(`Hochladen fehlgeschlagen: ${describe(error)}`, 'error')
  } finally {
    linking = false
  }
  // refused, because another device was faster: compare with its state
  if (exchanged?.item !== item) await syncNow()
}

export function unlinkProject() {
  exchanged = null
  patchSource({ sync: null })
  setStatus('off', 'Nicht verbunden')
}

/** opens an item from the server in place of the open project */
export async function openRemote(item: string) {
  try {
    const response = await request(`/v1/items/${item}`)
    const rev = Number(response.headers.get('x-revision') ?? 0)
    const next = parseProject(await response.text())
    next.sync = { item }
    // known before the project changes, so the check that follows the switch finds it current
    setExchanged(item, rev, syncJson(next), shaOf(response))
    await adoptProject(next, null)
    setStatus('idle', 'Synchronisiert', rev)
    remember(item, next.name)
  } catch (error) {
    notify(`Laden vom Server fehlgeschlagen: ${describe(error)}`, 'error')
  }
}

/**
 * Removes an item with its history from the server; `rev` is the revision it was seen at, so a
 * newer upload from another device is not removed unseen. The open project only loses its link.
 */
export async function deleteRemote(item: string, rev: number) {
  try {
    await request(`/v1/items/${item}`, { method: 'DELETE', headers: { 'If-Match': `"${rev}"` } })
  } catch (error) {
    if (error instanceof SyncError && error.status === 409) notify('Der Stand wurde inzwischen von einem anderen Gerät geändert – Liste neu laden und erneut löschen.', 'error')
    else notify(`Löschen fehlgeschlagen: ${describe(error)}`, 'error')
    return false
  }
  // the shared view of the project (viewshare.ts) goes with it
  await request(`/v1/items/${item}.view`, { method: 'DELETE', headers: { 'If-Match': '*' } }).catch(() => {})
  delete revs[item]
  delete marks[item]
  writeJson(REVS_KEY, revs)
  writeJson(MARKS_KEY, marks)
  setSha(item, null)
  forgetRecent(CLOUD_RECENT + item)
  if (source.peek().sync?.item === item) unlinkProject()
  notify('Vom Server gelöscht.', 'ok')
  return true
}

export interface OldState {
  rev: number
  size: number
  updated: number
}

/** the states the server still keeps of an item, newest first; the first one is the current */
export async function listOldStates(item: string): Promise<OldState[]> {
  return (await (await request(`/v1/items/${item}/history`)).json()) as OldState[]
}

/** brings an older state back into the open project: an undo step, uploaded like any other edit */
export async function openOldState(item: string, rev: number) {
  try {
    const text = await (await request(`/v1/items/${item}/history/${rev}`)).text()
    if (movedOn(item)) return
    const before = source.peek()
    const next = parseProject(text)
    next.sync = { item }
    next.view = before.view
    // chosen on purpose: after a restart it must not pass for an old file with nothing new in it
    unmark(marks, item, syncJson(next))
    writeJson(MARKS_KEY, marks)
    commitSource(next)
    await reloadChangedRasters(before, next)
    notify(`Stand der Revision ${rev} ist geöffnet.`, 'ok')
  } catch (error) {
    notify(`Laden vom Server fehlgeschlagen: ${describe(error)}`, 'error')
  }
}

function setStatus(state: SyncState, text: string, rev?: number, missing?: boolean) {
  syncStatus.value = { state, text, rev: rev ?? syncStatus.peek().rev, at: Date.now(), missing }
}

/** a state read from the server */
interface Remote {
  text: string
  /** syncJson of it */
  json: string
  rev: number
  sha: string | null
  updated: number | null
}

/** takes over the server's state: an undo step, so it can be taken back */
async function applyRemote(item: string, { text, rev, sha }: Remote) {
  const before = source.peek()
  const next = parseProject(text)
  next.sync = { item }
  // the view is local to each device
  next.view = before.view
  commitSource(next)
  setExchanged(item, rev, syncJson(source.peek()), sha)
  setStatus('idle', 'Synchronisiert', rev)
  await reloadChangedRasters(before, next)
}

/** `setBack`: the server does not hold what this device exchanged with it, see `pull` */
async function resolveConflict(item: string, remote: Remote, setBack: boolean) {
  if (conflictOpen) return
  conflictOpen = true
  setStatus('conflict', 'Konflikt mit dem Server-Stand')
  const when = remote.updated ? new Date(remote.updated).toLocaleString('de-DE', { dateStyle: 'medium', timeStyle: 'short' }) : 'unbekannt'
  try {
    const name = source.peek().name
    const what = setBack
      ? `Der Server hat nicht mehr den Stand von „${name}“, der zuletzt abgeglichen wurde, vermutlich nach dem Einspielen einer Sicherung. Dort liegt jetzt Revision ${remote.rev} (${when}), und der Stand hier weicht davon ab.`
      : `Auf dem Server liegt ein anderer Stand von „${name}“ (Revision ${remote.rev}, ${when}), und der Stand hier weicht davon ab.`
    const takeServer = await confirmDialog(
      `${what} Welcher Stand soll bleiben? Der Stand von hier ist danach über Rückgängig erreichbar, der vom Server unter „Synchronisierung → Ältere Stände“, solange er dort aufgehoben wird.`,
      { title: 'Synchronisierung', yes: 'Server-Stand übernehmen', no: 'Meinen Stand behalten' },
    )
    // the answer was about a project that is no longer open
    if (movedOn(item)) return
    if (takeServer) await applyRemote(item, remote)
    else {
      // overwrite on purpose, building on exactly the revision just seen
      setExchanged(item, remote.rev, remote.json, remote.sha)
      conflictOpen = false
      await push()
    }
  } finally {
    conflictOpen = false
  }
}

/** uploads local changes, building on the revision last seen */
async function push() {
  const p = source.peek()
  const item = itemOf(p)
  if (!item || !configured() || conflictOpen) return
  const json = syncJson(p)
  // not compared with the server yet (it did not answer, or the item is gone there): this may be an
  // older file or a project deleted on purpose, so no upload
  if (exchanged?.item !== item || exchanged.json === json) return
  setStatus('busy', 'Lädt hoch …')
  try {
    const response = await request(`/v1/items/${item}`, {
      method: 'PUT',
      headers: { 'If-Match': `"${revs[item] ?? 0}"`, 'Content-Type': 'application/json' },
      body: json,
    })
    const meta = (await response.json()) as { rev: number; sha256?: string }
    if (movedOn(item)) {
      record(item, meta.rev, json, meta.sha256)
      return
    }
    setExchanged(item, meta.rev, json, meta.sha256)
    setStatus('idle', 'Synchronisiert', meta.rev)
  } catch (error) {
    if (movedOn(item)) return
    if (error instanceof SyncError && error.status === 409) {
      // someone else was first: fetch theirs and decide
      await pull(true)
      return
    }
    setStatus(error instanceof SyncError && error.status === 0 ? 'offline' : 'error', describe(error))
  }
}

/** fetches a newer server state; `force` reads it even when the revision looks current */
async function pull(force = false) {
  const p = source.peek()
  const item = itemOf(p)
  if (!item || !configured() || conflictOpen) return
  const known = revs[item]
  // after a restart: exactly the state of the last exchange, so asking for something newer is enough
  if (exchanged?.item !== item && known !== undefined) {
    const json = syncJson(p)
    if (isLatest(marks, item, json)) exchanged = { item, json }
  }
  // otherwise the server's state is read once to compare: "304, nothing new" would only speak for
  // the server, not for what was edited here while it was out of reach
  const compared = exchanged?.item === item
  try {
    const response = await request(`/v1/items/${item}`, { headers: known && compared && !force ? { 'If-None-Match': `"${known}"` } : {} })
    const sha = shaOf(response)
    if (response.status === 304) {
      if (movedOn(item)) return
      // the number is the same, the content is not
      if (sha && shas[item] && sha !== shas[item]) return await pull(true)
      if (sha && !shas[item]) setSha(item, sha)
      if (syncStatus.peek().state !== 'busy') setStatus('idle', 'Synchronisiert', known)
      return
    }
    const text = await response.text()
    if (movedOn(item)) return
    const rev = Number(response.headers.get('x-revision') ?? 0)
    const updated = Number(response.headers.get('x-updated') ?? 0) || null
    const local = syncJson(source.peek())
    const json = syncJson({ ...parseProject(text), sync: { item } })
    if (json === local) {
      setExchanged(item, rev, local, sha)
      setStatus('idle', 'Synchronisiert', rev)
      return
    }
    // The server went back behind what this device has seen (an older backup was put in place), or
    // gave the number out again for something else. Then "unchanged here" says nothing about which
    // state is newer, so nothing is replaced unasked in either direction.
    const setBack = known !== undefined && (rev < known || (rev === known && !isLatest(marks, item, json)))
    if (compared && rev === known && !setBack) {
      // nothing newer than what this device builds on: local changes simply go up
      setSha(item, sha)
      setStatus('idle', 'Änderungen noch nicht hochgeladen', rev)
      return
    }
    // no local change since the last exchange, or a file from an earlier one: simply take the
    // server's state
    const untouched = !setBack && (exchanged?.item === item ? exchanged.json === local : wasExchanged(marks, item, local))
    const remote = { text, json, rev, sha, updated }
    if (untouched) await applyRemote(item, remote)
    else await resolveConflict(item, remote, setBack)
  } catch (error) {
    if (movedOn(item)) return
    if (error instanceof SyncError && error.status === 404) {
      // deleted on purpose, perhaps: it only comes back on request (uploadAgain)
      exchanged = null
      setStatus('error', 'Das Projekt gibt es auf dem Server nicht mehr.', undefined, true)
      return
    }
    setStatus(error instanceof SyncError && error.status === 0 ? 'offline' : 'error', describe(error))
  }
}

/** one sync step at a time: fetch first, then upload what is left */
export async function syncNow() {
  if (running || linking) return
  running = true
  try {
    let item: string | null
    do {
      item = itemOf(source.peek())
      await pull()
      await push()
      // another project was opened meanwhile: its turn
    } while (itemOf(source.peek()) !== item)
  } finally {
    running = false
  }
}

/** runs for the life of the app: uploads after a pause in editing, fetches on a timer and on focus */
export function startSync() {
  let timer = 0
  let item: string | null = null
  const stopEffect = effect(() => {
    const p = source.value
    const s = syncSettings.value
    const current = itemOf(p)
    // before any return: an upload still waiting must not go out once the automatic is off
    clearTimeout(timer)
    if (current !== item) {
      item = current
      if (exchanged?.item !== current) exchanged = null
      if (current && configured()) syncNow()
    }
    if (!current) {
      if (syncStatus.peek().state !== 'off') setStatus('off', 'Nicht verbunden')
      return
    }
    if (!configured()) {
      setStatus('off', 'Sync nicht eingerichtet')
      return
    }
    if (!s.auto) return
    timer = window.setTimeout(() => syncNow(), PUSH_DELAY)
  })
  const poll = window.setInterval(() => {
    if (syncSettings.peek().auto) syncNow()
  }, POLL_EVERY)
  const onFocus = () => {
    if (syncSettings.peek().auto) syncNow()
  }
  window.addEventListener('focus', onFocus)
  return () => {
    stopEffect()
    clearTimeout(timer)
    clearInterval(poll)
    window.removeEventListener('focus', onFocus)
  }
}
