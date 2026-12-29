// Which states of an item this device has exchanged with the sync server, as short fingerprints.
// Kept beside the revisions, so a restart can still tell "unchanged since the last exchange" from
// "edited while offline" (sync.ts).

/** how many exchanged states are remembered per item, newest last */
const KEEP = 20

/** a short, stable fingerprint (cyrb53 and the length); it only has to notice changes */
export function fingerprint(text: string): string {
  let a = 0xdeadbeef
  let b = 0x41c6ce57
  for (let i = 0; i < text.length; i++) {
    const c = text.charCodeAt(i)
    a = Math.imul(a ^ c, 2654435761)
    b = Math.imul(b ^ c, 1597334677)
  }
  a = Math.imul(a ^ (a >>> 16), 2246822507) ^ Math.imul(b ^ (b >>> 13), 3266489909)
  b = Math.imul(b ^ (b >>> 16), 2246822507) ^ Math.imul(a ^ (a >>> 13), 3266489909)
  return `${(4294967296 * (2097151 & b) + (a >>> 0)).toString(36)}-${text.length.toString(36)}`
}

export type Marks = Record<string, string[]>

/** `json` is now the state of the revision last exchanged */
export function mark(marks: Marks, item: string, json: string) {
  const print = fingerprint(json)
  marks[item] = [...(marks[item] ?? []).filter(m => m !== print), print].slice(-KEEP)
}

/** `json` counts as new again, unless it is the state of the revision last exchanged */
export function unmark(marks: Marks, item: string, json: string) {
  if (marks[item] && !isLatest(marks, item, json)) marks[item] = marks[item].filter(m => m !== fingerprint(json))
}

/** exactly the state of the revision last exchanged */
export const isLatest = (marks: Marks, item: string, json: string) => marks[item]?.at(-1) === fingerprint(json)

/** a state that has been on the server before, e.g. a project file saved earlier: nothing in it is new */
export const wasExchanged = (marks: Marks, item: string, json: string) => !!marks[item]?.includes(fingerprint(json))
