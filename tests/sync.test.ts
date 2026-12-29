// The sync of the open project after a restart, against a small stand-in for the server: what was
// edited offline must neither count as uploaded nor overwrite anything unasked.
import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { registerHooks } from 'node:module'
import { beforeEach, test } from 'node:test'

const g = globalThis as any
const storage = new Map<string, string>()
g.localStorage = { getItem: (k: string) => storage.get(k) ?? null, setItem: (k: string, v: string) => void storage.set(k, String(v)) }

// the app around it: only what sync.ts uses
const STUBS: Record<string, string> = {
  './store': `import { signal } from '@preact/signals'
    export const source = globalThis.__source ??= signal(null)
    export const commitSource = p => { source.value = p }
    export const patchSource = x => { source.value = { ...source.value, ...x } }
    export const notify = () => {}`,
  './actions': `import { source } from './store'
    export const CLOUD_RECENT = 'cloud:'
    export const adoptProject = async p => { source.value = p }
    export const confirmDialog = async () => { globalThis.__asked++; globalThis.__onAsk?.(); return globalThis.__takeServer }
    export const forgetRecent = () => {}, rememberRecent = () => {}, reloadChangedRasters = async () => {}`,
  './project': `export const serializeProject = p => JSON.stringify({ text: p.text, sync: p.sync })
    export const parseProject = t => JSON.parse(t)`,
}
const here = new URL('../web/model/', import.meta.url)
registerHooks({
  resolve(specifier, context, next) {
    if (specifier in STUBS) return { url: `stub:${specifier}`, shortCircuit: true }
    if (specifier === './syncmarks') return { url: new URL('syncmarks.ts', here).href, shortCircuit: true }
    if (context.parentURL?.startsWith('stub:')) return next(specifier, { ...context, parentURL: import.meta.url })
    return next(specifier, context)
  },
  load(url, context, next) {
    if (url.startsWith('stub:')) return { format: 'module', source: STUBS[url.slice(5)], shortCircuit: true }
    return next(url, context)
  },
})

const sum = (text: string) => createHash('sha256').update(text).digest('hex')
/** `old`: a server that does not name the checksum with a read; `key`: needed for a new space */
const server = { rev: 0, body: '', online: true, puts: 0, gone: false, old: false, key: '', history: {} as Record<number, string>, keysSeen: [] as string[] }
g.fetch = async (url: string, init: any) => {
  if (!server.online) throw new Error('offline')
  const headers = new Headers(init.headers)
  server.keysSeen.push(headers.get('x-server-key') ?? '')
  const rev = server.gone ? 0 : server.rev
  if (init.method === 'PUT') {
    if (server.key && headers.get('x-server-key') !== server.key) return Response.json({ error: 'key' }, { status: 403 })
    if (headers.get('if-match') !== `"${rev}"`) return Response.json({ error: 'conflict' }, { status: 409 })
    server.rev = rev + 1
    server.key = ''
    server.gone = false
    server.puts++
    server.body = init.body
    server.history[server.rev] = init.body
    return Response.json({ rev: server.rev, sha256: sum(init.body) })
  }
  const old = /history\/(\d+)$/.exec(url)
  if (old) return new Response(server.history[+old[1]])
  if (server.gone) return Response.json({ error: 'no such item' }, { status: 404 })
  const answer = { 'x-revision': String(server.rev), ...(server.old ? {} : { 'x-sha256': sum(server.body) }) }
  if (headers.get('if-none-match') === `"${server.rev}"`) return new Response(null, { status: 304, headers: answer })
  return new Response(server.body, { headers: answer })
}

const project = (text: string) => ({ text, sync: { item: 'welt' } })
const other = (text: string) => { server.rev++; server.body = JSON.stringify(project(text)) }
let starts = 0
/** the app started anew with this project open; localStorage stays */
async function start(text: string) {
  const sync = await import(`../web/model/sync.ts?start=${++starts}`)
  g.__source.value = project(text)
  return sync
}
const local = () => g.__source.value.text
const remote = () => JSON.parse(server.body).text

beforeEach(async () => {
  storage.clear()
  storage.set('veil.sync', JSON.stringify({ url: 'https://sync.test', code: 'x'.repeat(32), serverKey: '', auto: true }))
  Object.assign(server, { rev: 1, body: JSON.stringify(project('A')), online: true, puts: 0, gone: false, old: false, key: '', history: {} })
  g.__asked = 0
  g.__onAsk = undefined
  g.__takeServer = false
  // a first session that ends in step with the server at "B"
  const sync = await start('A')
  await sync.syncNow()
  g.__source.value = project('B')
  await sync.syncNow()
  assert.equal(remote(), 'B')
  server.puts = 0
  server.keysSeen = []
})

test('unchanged after a restart: nothing to ask, nothing to upload', async () => {
  const sync = await start('B')
  await sync.syncNow()
  assert.deepEqual([g.__asked, server.puts, sync.syncStatus.value.state], [0, 0, 'idle'])
})

test('switched off while an upload waits: the old timer uploads nothing', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout', 'setInterval'] })
  g.window = Object.assign(new EventTarget(), { setTimeout: g.setTimeout, setInterval: g.setInterval })
  const settle = async () => { for (let i = 0; i < 20; i++) await new Promise((done) => setImmediate(done)) }
  const sync = await start('B')
  const stop = sync.startSync()
  await settle()
  g.__source.value = project('B, edited')
  await settle()
  sync.syncSettings.value = { ...sync.syncSettings.value, auto: false }
  t.mock.timers.tick(5000)
  await settle()
  assert.deepEqual([server.puts, remote()], [0, 'B'])
  sync.syncSettings.value = { ...sync.syncSettings.value, auto: true }
  t.mock.timers.tick(5000)
  await settle()
  stop()
  assert.equal(remote(), 'B, edited')
})

test('edited offline, server unchanged: asked once, then uploaded', async () => {
  const sync = await start('B, offline')
  await sync.syncNow()
  assert.deepEqual([g.__asked, remote()], [1, 'B, offline'])
  await sync.syncNow()
  assert.deepEqual([g.__asked, server.puts], [1, 1])
})

test('edited offline, then another device writes: never replaced unasked', async () => {
  other('C')
  const sync = await start('B, offline')
  await sync.syncNow()
  assert.deepEqual([g.__asked, local(), remote()], [1, 'B, offline', 'B, offline'])
})

test('an older project file takes the server state and overwrites nothing', async () => {
  const sync = await start('A')
  await sync.syncNow()
  assert.deepEqual([g.__asked, local(), remote(), server.puts], [0, 'B', 'B', 0])
})

test('no upload before the server was compared', async () => {
  const sync = await start('B, offline')
  server.online = false
  await sync.syncNow()
  assert.equal(sync.syncStatus.value.state, 'offline')
  const fetchAll = g.fetch
  // only the read fails
  server.online = true
  g.fetch = async (url: string, init: any) => { if (init.method !== 'PUT') throw new Error('offline'); return fetchAll(url, init) }
  await sync.syncNow()
  g.fetch = fetchAll
  assert.equal(remote(), 'B')
})

test('revisions from a version without fingerprints: compared by content', async () => {
  storage.delete('veil.sync.marks')
  const same = await start('B')
  await same.syncNow()
  assert.deepEqual([g.__asked, server.puts], [0, 0])
  storage.delete('veil.sync.marks')
  const changed = await start('B, offline')
  await changed.syncNow()
  assert.deepEqual([g.__asked, remote()], [1, 'B, offline'])
})

/** the server's data put back to a backup */
const restore = (rev: number, text: string) => { server.rev = rev; server.body = JSON.stringify(project(text)) }

for (const old of [false, true]) {
  test(`server set back to an older revision: asked, then in step again (${old ? 'old' : 'new'} server)`, async () => {
    server.old = old
    const sync = await start('B')
    await sync.syncNow()
    restore(1, 'A')
    await sync.syncNow()
    // unchanged here, but the state here is the newer one: not replaced unasked
    assert.deepEqual([g.__asked, local(), remote(), sync.syncStatus.value.state], [1, 'B', 'B', 'idle'])
    g.__source.value = project('B2')
    await sync.syncNow()
    assert.deepEqual([g.__asked, remote()], [1, 'B2'])
  })
}

test('server set back, its state taken: goes on from there', async () => {
  const sync = await start('B, offline')
  restore(1, 'A')
  g.__takeServer = true
  await sync.syncNow()
  g.__source.value = project('A2')
  await sync.syncNow()
  assert.deepEqual([g.__asked, remote(), server.rev], [1, 'A2', 2])
})

test('the same number for other content is noticed', async () => {
  restore(2, 'foreign')
  const sync = await start('B')
  g.__source.value = project('B')
  await sync.syncNow()
  assert.deepEqual([g.__asked, local(), remote()], [1, 'B', 'B'])
  await sync.syncNow()
  assert.deepEqual([g.__asked, server.puts], [1, 1])
})

test('another project opened during the request: neither replaced nor asked about', async () => {
  const sync = await start('B')
  await sync.syncNow()
  other('C')
  const running = sync.syncNow()
  g.__source.value = { text: 'other project' }
  await running
  assert.deepEqual([g.__asked, local()], [0, 'other project'])
})

test('another project opened while the question is open: the answer does not touch it', async () => {
  other('C')
  g.__takeServer = true
  g.__onAsk = () => { g.__source.value = { text: 'other project' } }
  const sync = await start('B, offline')
  await sync.syncNow()
  assert.deepEqual([g.__asked, local(), remote()], [1, 'other project', 'C'])
})

test('deleted on the server: comes back only on request', async () => {
  server.gone = true
  // a device that never exchanged the item
  for (const key of ['revs', 'marks', 'shas']) storage.delete(`veil.sync.${key}`)
  const sync = await start('B')
  await sync.syncNow()
  await sync.syncNow()
  assert.deepEqual([server.puts, sync.syncStatus.value.missing], [0, true])
  await sync.uploadAgain()
  assert.deepEqual([server.puts, remote(), sync.syncStatus.value.state], [1, 'B', 'idle'])
})

test('the server key goes along only when asked for, and is dropped afterwards', async () => {
  storage.set('veil.sync', JSON.stringify({ url: 'https://sync.test', code: 'x'.repeat(32), serverKey: 'secret', auto: true }))
  const sync = await start('B')
  await sync.syncNow()
  assert.deepEqual(server.keysSeen.filter(Boolean), [])
  server.gone = true
  server.key = 'secret'
  await sync.uploadAgain()
  assert.deepEqual([server.puts, server.keysSeen.filter(Boolean), sync.syncSettings.value.serverKey], [1, ['secret'], ''])
})

test('the code leaves the device only over https', async () => {
  const { addressProblem } = await start('B')
  for (const url of ['https://sync.example.org', 'http://localhost:8787', 'http://127.0.0.1:8787']) assert.equal(addressProblem(url), null)
  for (const url of ['http://sync.example.org', 'http://localhost.example.org', 'sync.example.org', '']) assert.ok(addressProblem(url))
})

test('an older state opened from the history goes up as a new revision, also after a restart', async () => {
  const sync = await start('B')
  await sync.syncNow()
  server.history[1] = JSON.stringify(project('A'))
  await sync.openOldState('welt', 1)
  assert.equal(local(), 'A')
  // closed before the upload: the chosen state is not taken for an old file
  const again = await start('A')
  await again.syncNow()
  assert.deepEqual([g.__asked, local(), remote(), server.rev], [1, 'A', 'A', 3])
})
