// The connection to the own sync server and which projects live there; opened from the file menu.
import { useEffect, useState } from 'preact/hooks'
import { confirmDialog } from '../model/actions'
import { dirty, project } from '../model/store'
import { DEFAULT_SYNC_URL, configured, deleteRemote, linkProject, listOldStates, listRemote, newCode, openOldState, openRemote, syncNow, syncSettings, syncStatus, testConnection, unlinkProject, uploadAgain, type OldState, type RemoteItem, type SyncSettings } from '../model/sync'
import { formatInt } from '../model/geo'
import { isViewItem, setViewShare, viewItemOf, viewShare, viewShareStatus } from '../model/viewshare'
import { Check, Field, Modal, Section } from './components'
import { CloudIcon } from './icons'

const when = (ms: number) => new Date(ms).toLocaleString('de-DE', { dateStyle: 'medium', timeStyle: 'short' })
const size = (bytes: number) => (bytes > 1e6 ? `${(bytes / 1e6).toFixed(1).replace('.', ',')} MB` : `${formatInt(Math.max(1, Math.round(bytes / 1e3)))} kB`)

function Connection() {
  const s = syncSettings.value
  const [draft, setDraft] = useState<SyncSettings>(s)
  const [report, setReport] = useState('')
  const [showCode, setShowCode] = useState(false)
  // dropped from the settings after the first upload: then it must not come back with "Übernehmen"
  useEffect(() => {
    if (!s.serverKey) setDraft(d => ({ ...d, serverKey: '' }))
  }, [s.serverKey])
  const changed = JSON.stringify(draft) !== JSON.stringify(s)
  const set = (patch: Partial<SyncSettings>) => setDraft({ ...draft, ...patch })
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(draft.code)
      setReport('Code kopiert.')
    } catch {
      setShowCode(true)
      setReport('Kopieren nicht möglich – Code ist jetzt sichtbar.')
    }
  }
  return (
    <Section title="Verbindung">
      <Field label="Server-Adresse">
        <input type="url" placeholder={DEFAULT_SYNC_URL} value={draft.url} onInput={e => set({ url: (e.target as HTMLInputElement).value })} />
      </Field>
      <Field label="Code" hint="Wie ein Passwort: derselbe Code auf allen Geräten öffnet denselben Bereich.">
        <span class="inline">
          <input type={showCode ? 'text' : 'password'} value={draft.code} placeholder="mindestens 24 Zeichen" onInput={e => set({ code: (e.target as HTMLInputElement).value })} autoComplete="off" spellcheck={false} />
          <button class="small" title={showCode ? 'Verbergen' : 'Anzeigen'} onClick={() => setShowCode(!showCode)}>
            {showCode ? '◉' : '○'}
          </button>
          <button class="small" title="In die Zwischenablage" disabled={!draft.code} onClick={copy}>
            ⧉
          </button>
          <button
            class="small"
            title="Neuen zufälligen Code erzeugen"
            onClick={async () => {
              if (draft.code && !(await confirmDialog('Einen neuen Code erzeugen? Mit dem neuen Code beginnt ein leerer Bereich; der alte bleibt auf dem Server, ist aber nur mit dem alten Code erreichbar.', { yes: 'Neuen Code erzeugen' }))) return
              setShowCode(true)
              set({ code: newCode() })
            }}
          >
            Neu
          </button>
        </span>
      </Field>
      <Field label="Server-Schlüssel" hint="Nur nötig, wenn der Server ihn verlangt – und nur einmal, beim Anlegen des Bereichs. Nach dem ersten Upload wird er hier entfernt.">
        <input type="password" value={draft.serverKey} placeholder="optional" onInput={e => set({ serverKey: (e.target as HTMLInputElement).value })} autoComplete="off" />
      </Field>
      <Check checked={draft.auto} onChange={auto => set({ auto })} label="Automatisch synchronisieren (Änderungen hochladen, neue Stände holen)" />
      <div class="list-actions">
        <button class="primary" disabled={!changed} onClick={() => (syncSettings.value = { ...draft, url: draft.url.trim(), code: draft.code.trim(), serverKey: draft.serverKey.trim() })}>
          Übernehmen
        </button>
        <button
          onClick={async () => {
            setReport('Prüfe …')
            setReport(await testConnection(draft))
          }}
          disabled={!draft.url.trim()}
        >
          Verbindung testen
        </button>
        {report && <span class="muted">{report}</span>}
      </div>
    </Section>
  )
}

/** the states the server still has of the open project */
function OldStates({ item, rev }: { item: string; rev?: number }) {
  const [states, setStates] = useState<OldState[] | null>(null)
  const [error, setError] = useState('')
  const load = () => {
    setError('')
    listOldStates(item)
      .then(setStates)
      .catch(e => setError(e instanceof Error ? e.message : String(e)))
  }
  // once shown, the list follows each new revision
  useEffect(() => {
    if (states) load()
  }, [rev])
  if (!states)
    return (
      <>
        <button onClick={load}>Ältere Stände …</button>
        {error && <p class="warn-text">{error}</p>}
      </>
    )
  return (
    <>
      <p class="hint">Ältere Stände auf dem Server. Er hebt die letzten 20 auf, dazu einen je Stunde für einen Tag und einen je Tag für 30 Tage. Wird der Platz knapp, fallen die ältesten weg.</p>
      {error && <p class="warn-text">{error}</p>}
      {states.length < 2 && <p class="empty">Noch keine älteren Stände.</p>}
      <ul class="remote-items">
        {states.slice(1).map(state => (
          <li key={state.rev}>
            <span class="remote-name">Revision {state.rev}</span>
            <span class="muted">
              {size(state.size)} · {when(state.updated)}
            </span>
            <button
              class="small"
              onClick={async () => {
                const text = `Das offene Projekt durch den Stand vom ${when(state.updated)} (Revision ${state.rev}) ersetzen? Rückgängig holt den jetzigen Stand zurück. Beim nächsten Abgleich gilt der geöffnete Stand auch für die anderen Geräte.`
                if (await confirmDialog(text, { title: 'Älterer Stand', yes: 'Öffnen' })) await openOldState(item, state.rev)
              }}
            >
              Öffnen
            </button>
          </li>
        ))}
      </ul>
    </>
  )
}

function ThisProject() {
  const p = project.value
  const status = syncStatus.value
  const ready = configured()
  if (!p.sync) {
    return (
      <Section title="Dieses Projekt">
        <p class="hint">„{p.name}“ wird noch nicht synchronisiert. Beim Verknüpfen wird es hochgeladen; danach halten sich alle Geräte mit demselben Code gegenseitig auf Stand. Gelände und Bilder bleiben auf jedem Gerät lokal.</p>
        <button class="primary" disabled={!ready} onClick={() => linkProject()}>
          <CloudIcon /> Mit dem Server verknüpfen
        </button>
        {!ready && <p class="hint">Erst Server-Adresse und Code eintragen und übernehmen.</p>}
      </Section>
    )
  }
  return (
    <Section title="Dieses Projekt">
      <dl class="stats">
        <dt>Eintrag</dt>
        <dd>{p.sync.item}</dd>
        <dt>Status</dt>
        <dd class={`sync-${status.state}`}>{status.text}</dd>
        {status.rev ? (
          <>
            <dt>Revision</dt>
            <dd>{status.rev}</dd>
          </>
        ) : null}
        {status.at ? (
          <>
            <dt>Zuletzt</dt>
            <dd>{when(status.at)}</dd>
          </>
        ) : null}
      </dl>
      <Check checked={!!viewShare.value[p.sync.item]} onChange={on => setViewShare(p.sync!.item, on)} label="Ansicht teilen (Strang, Jahr, Ebenen, Ausschnitt)" />
      <p class="hint">
        Für das Stream-Overlay: Dieses Gerät legt seine Ansicht als „{viewItemOf(p.sync.item)}“ auf den Server, je Strang ein eigener Stand, der sich nur ändert, während der Strang gezeigt wird. Was davon gezeigt
        wird, entscheidet das Overlay.
      </p>
      {viewShare.value[p.sync.item] && viewShareStatus.value && <p class={viewShareStatus.value.error ? 'warn-text' : 'muted'}>{viewShareStatus.value.text}</p>}
      {status.missing && <p class="hint">Es wurde dort gelöscht oder liegt in einem anderen Bereich. Von selbst wird es nicht wieder angelegt.</p>}
      <div class="list-actions">
        <button disabled={!ready} onClick={() => syncNow()}>
          Jetzt synchronisieren
        </button>
        {status.missing && (
          <button disabled={!ready} onClick={() => uploadAgain()}>
            Neu hochladen
          </button>
        )}
        <button
          onClick={async () => {
            if (await confirmDialog('Die Verknüpfung lösen? Das Projekt bleibt auf dem Server und hier erhalten, wird aber nicht mehr abgeglichen.', { yes: 'Lösen' })) unlinkProject()
          }}
        >
          Verknüpfung lösen
        </button>
      </div>
      {ready && !status.missing && <OldStates key={p.sync.item} item={p.sync.item} rev={status.rev} />}
    </Section>
  )
}

function OnServer() {
  const [items, setItems] = useState<RemoteItem[] | null>(null)
  const [error, setError] = useState('')
  const ready = configured()
  const load = () => {
    setError('')
    listRemote()
      .then(list => setItems(list.filter(i => !isViewItem(i.name))))
      .catch(e => setError(e instanceof Error ? e.message : String(e)))
  }
  useEffect(() => {
    if (ready) load()
  }, [ready, syncSettings.value.url, syncSettings.value.code])
  const current = project.value.sync?.item
  if (!ready) return null
  return (
    <Section title="Auf dem Server" actions={<button class="small" onClick={load}>↻</button>}>
      {error && <p class="warn-text">{error}</p>}
      {items && !items.length && <p class="empty">Noch nichts hochgeladen.</p>}
      {items && items.length > 0 && (
        <ul class="remote-items">
          {items.map(item => (
            <li key={item.name}>
              <span class="remote-name">
                {item.name}
                {item.name === current && <span class="muted"> · offen</span>}
              </span>
              <span class="muted">
                {size(item.size)} · {when(item.updated)}
              </span>
              <button
                class="small"
                disabled={item.name === current}
                onClick={async () => {
                  if (dirty.value && !(await confirmDialog('Ungespeicherte Änderungen am offenen Projekt verwerfen und das Projekt vom Server öffnen?', { yes: 'Öffnen' }))) return
                  await openRemote(item.name)
                }}
              >
                Öffnen
              </button>
              <button
                class="small icon danger"
                title="Vom Server löschen, samt allen alten Ständen"
                onClick={async () => {
                  const open = item.name === current
                  const text = `„${item.name}“ mit allen gespeicherten Ständen vom Server löschen? Das kann nicht rückgängig gemacht werden.${open ? ' Das offene Projekt bleibt hier erhalten, wird aber nicht mehr synchronisiert.' : ''} Andere Geräte, die es offen haben, verlieren die Verbindung.`
                  if (!(await confirmDialog(text, { title: 'Vom Server löschen', yes: 'Löschen' }))) return
                  if (await deleteRemote(item.name, item.rev)) load()
                }}
              >
                🗑
              </button>
            </li>
          ))}
        </ul>
      )}
    </Section>
  )
}

export function SyncDialog({ onClose }: { onClose: () => void }) {
  return (
    <Modal title="Synchronisierung" onClose={onClose}>
      <div class="dialog-panel">
        <Connection />
        <ThisProject />
        <OnServer />
      </div>
    </Modal>
  )
}

/** the cloud next to the project name: state at a glance, a click opens the dialog */
export function SyncBadge({ onClick }: { onClick: () => void }) {
  const p = project.value
  const status = syncStatus.value
  if (!p.sync) return null
  return (
    <button class={`icon sync-badge sync-${status.state}`} title={`Synchronisierung: ${status.text}`} onClick={onClick}>
      <CloudIcon />
    </button>
  )
}
