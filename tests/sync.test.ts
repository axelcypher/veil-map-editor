// The sync of the open project after a restart, against a small stand-in for the server: what was
// edited offline must neither count as uploaded nor overwrite anything unasked.
import assert from 'node:assert/strict'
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
    export const confirmDialog = async () => { globalThis.__asked++; return globalThis.__takeServer }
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

const server = { rev: 0, body: '', online: true, puts: 0 }
g.fetch = async (_url: string, init: any) => {
  if (!server.online) throw new Error('offline')
  const headers = new Headers(init.headers)
  if (init.method === 'PUT') {
    if (headers.get('if-match') !== `"${server.rev}"`) return Response.json({ error: 'conflict' }, { status: 409 })
    server.rev++
    server.puts++
    server.body = init.body
    return Response.json({ rev: server.rev })
  }
  if (headers.get('if-none-match') === `"${server.rev}"`) return new Response(null, { status: 304 })
  return new Response(server.body, { headers: { 'x-revision': String(server.rev) } })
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
  storage.set('veil.sync', JSON.stringify({ url: 'http://sync.test', code: 'x'.repeat(32), serverKey: '', auto: true }))
  Object.assign(server, { rev: 1, body: JSON.stringify(project('A')), online: true, puts: 0 })
  g.__asked = 0
  g.__takeServer = false
  // a first session that ends in step with the server at "B"
  const sync = await start('A')
  await sync.syncNow()
  g.__source.value = project('B')
  await sync.syncNow()
  assert.equal(remote(), 'B')
  server.puts = 0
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
