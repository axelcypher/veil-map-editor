# sync-server

A small store for keeping your own apps in step across devices. It knows nothing about the data:
clients put bytes under a name, get them back, and the server refuses a write that does not build
on the newest revision. What an item means is up to the app (the VEIL Editor stores one project
per item).

- **Space by code:** `Authorization: Bearer <code>` opens a space. The same code on every device
  means the same space. Codes have 24–512 characters; the apps generate 32 random ones. The server
  stores only a hash of the code as folder name.
- **No silent overwrites:** every write names the revision it builds on (`If-Match`). If the item
  moved on in the meantime, the answer is `409` with the current revision, and the app decides.
- **History:** the last `SYNC_HISTORY` revisions of each item are kept. Beyond them, the last one of each hour stays
  for a day and the last one of each day (UTC) for 30 days.
- **Storage:** plain files in `/data`, each written to a temporary file, flushed and renamed, so a
  crash never leaves half an item.

## API

| Request | Purpose |
|---|---|
| `GET /health` | `ok` (no code needed) |
| `GET /v1/items` | all items of the space: `name`, `rev`, `size`, `sha256`, `updated` (ms), `content_type` |
| `GET /v1/items/{name}` | current data; `ETag`/`X-Revision` carry the revision, `X-Sha256` the checksum of the data. With `If-None-Match: "<rev>"` → `304` if unchanged |
| `PUT /v1/items/{name}` | new revision. `If-Match: "<rev>"` (`"0"` for a new item, `*` to overwrite). `201`/`200` with the new meta, `409` if outdated |
| `DELETE /v1/items/{name}` | removes item and history (`If-Match` as above) |
| `GET /v1/items/{name}/history` | kept revisions, newest first |
| `GET /v1/items/{name}/history/{rev}` | data of an older revision |

Item names: letters, digits, `.`, `-`, `_`, at most 128 characters.

Code, item name, `If-Match` and, for a new space, the server key are checked before the data of a
`PUT` is taken in; a refused upload is never kept in memory. Two uploads run at the same time,
others wait. An upload that takes longer than 60 s is answered with `408`.

When a space is full, the oldest revisions kept beyond the last `SYNC_HISTORY` go first, whichever item they belong
to. Only if that is not enough, the answer is `507` and nothing is removed. What the upload pushes out of the history
does not count against the limit.

After `/data` was put back to an older backup, numbers are given out a second time. A client that
remembers the `X-Sha256` of its last exchange can tell such states apart.

## Configuration

| Variable | Default | |
|---|---|---|
| `SYNC_SERVER_KEY` | empty | if set, creating a **new** space needs `X-Server-Key: <key>`; existing spaces work with their code alone |
| `SYNC_MAX_ITEM_MB` | 64 | largest single upload |
| `SYNC_MAX_SPACE_MB` | 1024 | per space, history included |
| `SYNC_MAX_SPACES` | 100 | |
| `SYNC_HISTORY` | 20 | newest revisions always kept per item |
| `SYNC_PORT` | 8080 | |
| `SYNC_DATA` | `/data` | |

Without `SYNC_SERVER_KEY` anybody who knows the address can open a space of their own; the limits
above cap what that can cost.

## Deploy

The image is on the GitHub Container Registry (GHCR): `ghcr.io/axelcypher/sync-server`. Pin a
build with its `sha-<commit>` tag; `latest` moves with every change.

1. Copy `deploy/compose.yaml` and `deploy/prod.env`. They are a general example, not a running
   stack. In `prod.env` set `SYNC_IMAGE_VERSION` to a `sha-<commit>` tag, `SYNC_HOST` to your
   public hostname, and optionally `SYNC_SERVER_KEY` to restrict creation of new spaces.
2. Adapt the Traefik labels and the external network `proxy` to your reverse proxy.
3. Start it with `docker compose --env-file prod.env up -d`. Keep the `sync_data` volume mounted
   at `/data`. An existing installation keeps its own stack and volume names; other names would
   start with an empty volume. Keep `mem_limit` well above twice `SYNC_MAX_ITEM_MB`.
4. Run behind any reverse proxy that terminates TLS with a valid certificate for
   your public hostname and forwards requests to the service over HTTP on port
   `8080`. The template publishes no host port; a proxy outside the container
   network needs an appropriate port mapping, restricted to the proxy's access.
   Check `/health` through the public HTTPS endpoint, then use that endpoint's
   base URL in the app.

## Local

```
cargo run --release            # SYNC_DATA=./data SYNC_PORT=8787 …
sync-server healthcheck        # exit code 0 when the server answers (used by the image)
```
