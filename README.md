# ostore

A minimal, agent-friendly object-storage daemon. ostore binds one server
directory (`OSTORE_ROOT`) and exposes S3-flavored semantics over plain HTTP:
upload to a specified path, list, stat, download (with `Range`), delete,
mkdir, move — plus an event subscription system (SSE stream + webhook
callbacks) so observers, including AI agents, can watch object mutations.

Designed as the video "network drive" backend for the xstream project, and
generally for machine→server file backup. Single static binary, no database,
no dependencies at runtime.

## Quickstart

Environment variables:

| Var | Default | Meaning |
|---|---|---|
| `OSTORE_ROOT` | (required) | Bound root directory. Created if missing; `<root>/.ostore/` meta dir is created at startup. |
| `OSTORE_TOKEN` | (required) | Bearer token for all `/api` requests. |
| `OSTORE_HOST` | `127.0.0.1` | Bind address. |
| `OSTORE_PORT` | `8781` | Bind port. |
| `OSTORE_S3_ACCESS_KEY` | (unset) | Access key ID for the [S3 read surface](#s3-read-surface). Setting it (with the secret) enables the surface. |
| `OSTORE_S3_SECRET_KEY` | (unset) | Secret access key. Must be set together with the access key. |
| `OSTORE_S3_REGION` | any | When set, only SigV4 scopes naming this region are accepted. |
| `OSTORE_S3_BUCKET` | any | When set, only this bucket name is served; otherwise the first path segment is accepted and ignored. |

Run from source:

```bash
export OSTORE_ROOT=/srv/ostore OSTORE_TOKEN='change-me'
cargo run --release
```

Or as a systemd service (see `deploy/ostore.service`):

```bash
cargo build --release
sudo cp deploy/ostore.service /etc/systemd/system/
sudo tee /etc/ostore.env <<'EOF'
OSTORE_ROOT=/srv/ostore
OSTORE_TOKEN=change-me
OSTORE_HOST=127.0.0.1
OSTORE_PORT=8781
# Optional: S3 read surface (lets a cache such as cachey read through ostore).
# OSTORE_S3_ACCESS_KEY=cachey
# OSTORE_S3_SECRET_KEY=change-me-too
# OSTORE_S3_REGION=us-east-1
# OSTORE_S3_BUCKET=media
EOF
sudo systemctl enable --now ostore
```

Sanity check:

```bash
curl http://127.0.0.1:8781/healthz          # {"status":"ok"} (no auth)
curl -H "Authorization: Bearer change-me" http://127.0.0.1:8781/api/help
```

## Authentication

Every `/api` endpoint requires either:

- `Authorization: Bearer <OSTORE_TOKEN>` header, or
- `?token=<token>` query parameter — needed because browser `<video src>`
  and `EventSource` cannot set headers.

Errors are always JSON: `{"error": "human message", "code": "MACHINE_CODE"}`
with an appropriate HTTP status (`400 BAD_PATH`, `401 UNAUTHORIZED`,
`404 NOT_FOUND`, `409 DIR_NOT_EMPTY`, `416 RANGE_NOT_SATISFIABLE`, …).

## API reference

All paths are relative to the server root; `""`, `/` and `.` mean the root.
Absolute paths, `..` components, NUL bytes, and the reserved `.ostore` name
are rejected with `400 BAD_PATH`.

| Method | Path | Description |
|---|---|---|
| GET | `/` / `/ostore` | Modern Web UI single-page frontend (embedded). |
| GET | `/healthz` | Liveness probe (unauthenticated). |
| GET | `/api/help` | Machine-readable listing of all endpoints, `agent_protocol`, transfer recipes, and built-in CLI bootstrap. |
| GET | `/api/tools/xfer.py` | Zero-dependency Python 3 parallel resumable download/upload CLI served directly by ostore. |
| POST/GET | `/api/feedback` | Agent feedback loop: submit or list bugs, perf issues, feature gaps, and workarounds (`PATCH`/`DELETE /api/feedback/{id}`). |
| GET | `/api/list?path=&recursive=&checksums=` | List a directory. |
| GET | `/api/stat?path=&checksums=` | Metadata for one object. |
| PUT | `/api/files/{path}` | Raw-body streaming upload to an exact path. Supports `If-None-Match: *` create-only and `If-Match: <etag>` compare-and-swap update (412 `PRECONDITION_FAILED` on conflict). |
| POST | `/api/upload?path=<dir>` | multipart/form-data upload (browser FormData). |
| POST | `/api/uploads` | Initiate a resumable multipart upload session (`{"path","size"?,"chunk_size"?,"sha256"?}`). |
| GET | `/api/uploads/{id}` | Inspect a multipart upload session and its uploaded parts (for resume). |
| PUT | `/api/uploads/{id}/parts/{part}` | Upload a 1-based part (idempotent, parallel-safe, optional `X-Content-Sha256`). |
| POST | `/api/uploads/{id}/complete` | Atomically assemble uploaded parts into the target object. |
| DELETE | `/api/uploads/{id}` | Abort a multipart upload session and clean up temporary parts. |
| POST | `/api/batch` | `{"objects":[{"path","data_b64","content_type"?}]}` — write ≤256 small objects (≤16 MiB decoded) in one request (see [Batch writes](#batch-writes)). |
| GET/HEAD | `/api/files/{path}` | Download or metadata probe; supports `Range`, `If-Range`, strong `ETag`, `Last-Modified`, and cached `X-Checksum-Sha256`/`Md5`. Never gzip-compressed so `Content-Length` is always exact. |
| GET | `/api/thumb/{path}?w=` | JPEG thumbnail of an image (see [Thumbnails](#thumbnails)). |
| DELETE | `/api/files/{path}?recursive=` | Delete file, or dir if empty (or `recursive=1`). Frees local disk immediately; GDrive copy moves to Google Drive Trash. |
| GET | `/api/trash` | List items in Google Drive Trash. |
| POST | `/api/trash/{id}/restore` | Untrash an item in Google Drive. |
| DELETE | `/api/trash/{id}` | Permanently delete an item from Google Drive Trash. |
| POST | `/api/mkdir` | `{"path"}` — mkdir -p, idempotent. |
| POST | `/api/move` | `{"from","to","if_absent"?}` — rename/move; `if_absent=true` returns 409 `ALREADY_EXISTS` when destination exists (claim-safe). |
| GET | `/api/events?since=&replay=&prefix=` | SSE stream; resumable by event id, optionally filtered to a path prefix (see [Events](#events)). |
| POST | `/api/webhooks` | `{"url","events"?}` — register webhook. |
| GET | `/api/webhooks` | List webhook registrations. |
| DELETE | `/api/webhooks/{id}` | Remove a registration. |
| GET | `/api/cluster/nodes` | Multi-node storage cluster fleet status and aggregated capacity. |
| POST | `/api/cluster/sync?prefix=` | Trigger cluster self-healing and replication sync across nodes. |
| GET | `/api/metrics` | Prometheus metrics (see [Metrics](#metrics)). |
| GET | `/api/dedup/stats` | Content-addressed hardlink deduplication stats (`.ostore/cas/`). |
| POST | `/api/dedup/scan` | Retroactively deduplicate existing identical files under `OSTORE_ROOT`. |
| POST | `/api/dedup/gc` | Garbage-collect unreferenced CAS entries (`nlink <= 1`). |
| GET/HEAD | `/{bucket}/{key}` | S3-compatible object read, SigV4-signed (see [S3 read surface](#s3-read-surface)). |

The S3 surface is the only part of the server outside `/api` that is not the
liveness probe; it authenticates with its own credentials, not `OSTORE_TOKEN`.
An unknown `/api/...` path still answers with the JSON error shape.

### Examples

```bash
T=http://127.0.0.1:8781
AUTH="Authorization: Bearer change-me"

# Upload a file to an exact path (parents auto-created, atomic tmp+rename,
# overwrite allowed). Response: {"path","size","sha256"}
curl -X PUT -H "$AUTH" --data-binary @video.mp4 "$T/api/files/videos/2026/video.mp4"

# List (dirs first, then files, sorted by name; recursive + sha256 checksums)
curl -H "$AUTH" "$T/api/list?path=videos&recursive=1&checksums=1"
# {"path":"videos","entries":[{"name":"2026","path":"videos/2026","type":"dir",
#   "size":0,"mtime":"2026-10-23T10:00:00Z"}, ..., {"name":"video.mp4",...,
#   "type":"file","size":12345,"mtime":"...","sha256":"..."}]}

# Stat one object (checksums=1 adds sha256 for files)
curl -H "$AUTH" "$T/api/stat?path=videos/2026/video.mp4&checksums=1"

# Download, full or ranged (206 + Content-Range; 416 + 'Content-Range: bytes */SIZE' if invalid)
curl -H "$AUTH" -o video.mp4 "$T/api/files/videos/2026/video.mp4"
curl -H "$AUTH" -C - -o video.mp4 "$T/api/files/videos/2026/video.mp4"
curl -H "$AUTH" -H "Range: bytes=0-1048575" -o part.bin "$T/api/files/videos/2026/video.mp4"
curl -H "$AUTH" -H "Range: bytes=-1048576" -o tail.bin "$T/api/files/videos/2026/video.mp4"

# Resumable parallel chunked download & multipart upload (zero-dependency Python 3 CLI)
OSTORE_URL="$T" OSTORE_TOKEN="change-me" ./scripts/ostore-xfer.py get videos/2026/video.mp4 ./video.mp4 -j 6 -c 4M
OSTORE_URL="$T" OSTORE_TOKEN="change-me" ./scripts/ostore-xfer.py get videos/2026/video.mp4 ./video.mp4 --proxy socks5h://127.0.0.1:2080 -j 6
OSTORE_URL="$T" OSTORE_TOKEN="change-me" ./scripts/ostore-xfer.py put ./bundle.tar bundles/bundle.tar -j 4 -c 8M

# Multipart upload (browser FormData); any form field name works, each
# field's filename (directory components stripped) becomes the object name.
curl -X POST -H "$AUTH" -F "files=@a.jpg" -F "files=@b.jpg" "$T/api/upload?path=photos"
# {"uploaded":[{"path":"photos/a.jpg","size":...},{"path":"photos/b.jpg","size":...}]}

# mkdir -p (idempotent)
curl -X POST -H "$AUTH" -H 'Content-Type: application/json' \
  -d '{"path":"backups/host1"}' "$T/api/mkdir"

# Move/rename (destination parents auto-created; refuses to overwrite a
# non-empty directory; overwriting a file is fine)
curl -X POST -H "$AUTH" -H 'Content-Type: application/json' \
  -d '{"from":"photos/a.jpg","to":"archive/a.jpg"}' "$T/api/move"

# Delete (dir must be empty unless recursive=1)
curl -X DELETE -H "$AUTH" "$T/api/files/archive/a.jpg"
curl -X DELETE -H "$AUTH" "$T/api/files/archive?recursive=1"

# Watch events over SSE (replays last 100 events, then streams live);
# resume after a disconnect with ?since=<last id seen>, live-only with ?replay=0
curl -N -H "$AUTH" "$T/api/events"
curl -N -H "$AUTH" "$T/api/events?since=1792807221000123"
# Only events under one prefix (replay + live), e.g. a sync log:
curl -N -H "$AUTH" "$T/api/events?prefix=clipvault/sync/v1/&replay=0"
# ... or from a browser where headers are impossible:
#   new EventSource('/api/events?token=change-me')

# Batch-write small objects in one round trip (base64 payloads)
curl -X POST -H "$AUTH" -H 'Content-Type: application/json' \
  -d '{"objects":[{"path":"clipvault/sync/v1/trx/host-a/0000000000000042.json","data_b64":"eyJ2IjoxfQ=="}]}' \
  "$T/api/batch"
# {"written":[{"path":"clipvault/...0042.json","size":7,"md5":"...","sha256":"...","created":true}],"failed":[]}

# Webhooks: register / list / delete (persisted in <root>/.ostore/webhooks.json)
curl -X POST -H "$AUTH" -H 'Content-Type: application/json' \
  -d '{"url":"https://example.com/hook","events":["object.created","object.deleted"]}' \
  "$T/api/webhooks"
curl -H "$AUTH" "$T/api/webhooks"
curl -X DELETE -H "$AUTH" "$T/api/webhooks/<id>"
```

## Backup semantics

`GET /api/list?recursive=1&checksums=1` gives every file with its sha256, so a
client can mirror a local directory up with three operations: PUT changed
files, DELETE extra remote files. Uploads are atomic (`.ostore-tmp-<pid>` +
rename), so a reader never sees a partial object.

```bash
#!/usr/bin/env bash
# mirror-up.sh SRC_DIR REMOTE_PREFIX — push-based mirror to ostore.
set -euo pipefail
SRC=$1; PREFIX=$2
T=http://127.0.0.1:8781; TOKEN=change-me

# Remote state: path <TAB> sha256
curl -sf -H "Authorization: Bearer $TOKEN" \
  "$T/api/list?path=$PREFIX&recursive=1&checksums=1" |
  jq -r '.entries[] | select(.type=="file") | [.path, .sha256] | @tsv' |
  sort > /tmp/remote.tsv

# Local state.
( cd "$SRC" && find . -type f -print0 |
  while IFS= read -r -d '' f; do
    f=${f#./}
    printf '%s/%s\t%s\n' "$PREFIX" "$f" "$(sha256sum "$f" | cut -d' ' -f1)"
  done ) | sort > /tmp/local.tsv

# Upload new or changed files.
join -t $'\t' -v 1 <(cut -f1 /tmp/local.tsv) <(cut -f1 /tmp/remote.tsv) |
while IFS= read -r p; do
  rel=${p#"$PREFIX"/}
  curl -sf -X PUT -H "Authorization: Bearer $TOKEN" \
    --data-binary @"$SRC/$rel" "$T/api/files/$p"
done
# Changed content, same path:
join -t $'\t' /tmp/local.tsv /tmp/remote.tsv |
  awk -F'\t' '$2 != $3 {print $1}' |
while IFS= read -r p; do
  curl -sf -X PUT -H "Authorization: Bearer $TOKEN" \
    --data-binary @"$SRC/${p#"$PREFIX"/}" "$T/api/files/$p"
done

# Delete remote files that no longer exist locally.
join -t $'\t' -v 2 <(cut -f1 /tmp/local.tsv) <(cut -f1 /tmp/remote.tsv) |
while IFS= read -r p; do
  curl -sf -X DELETE -H "Authorization: Bearer $TOKEN" "$T/api/files/$p"
done
```

## Events

Every mutation publishes an event, delivered two ways: the SSE stream
(`GET /api/events`) and registered webhooks.

| Type | Fired when | Extra fields |
|---|---|---|
| `object.created` | New object uploaded | `size` |
| `object.updated` | Existing object overwritten | `size` |
| `object.deleted` | File or directory deleted | — |
| `object.moved` | Object renamed/moved | `from`, `size` (files) |
| `object.mkdir` | Directory created by `/api/mkdir` | — |

Every event has a monotonically increasing `id` (seeded from the boot time
in microseconds, so ids keep increasing across restarts) and a `type`
(`file` / `dir`) describing the object. SSE frame:

```
id: 1792807221000123
event: object.created
data: {"id":1792807221000123,"path":"videos/2026/video.mp4","type":"file","size":12345,"ts":"2026-10-23T10:00:00Z"}
```

Cursor rules for `GET /api/events` (the last 1024 events are retained):

| Request | Replay before live events |
|---|---|
| `?since=<id>` or `Last-Event-ID: <id>` | Exactly the events after `<id>` |
| no cursor | The last `?replay=N` events (default 100; `0` = live only) |
| cursor older than the ring, or from a previous process | One `stream.reset` frame |

`?prefix=<path>` (root-relative, no leading `/`, e.g. `clipvault/sync/v1/`)
filters server-side: only events whose `path` starts with the prefix — or
`object.moved` events whose `from` starts with it — are written, in both the
replay and the live stream; `object.mkdir` matches on `path`. It is a plain
string prefix (`a/b` also matches `a/bc/…`; end with `/` to scope to one
directory). Cursors remain global event ids and the reset rules above are
evaluated against the unfiltered ring; filtering happens after that
selection, so a filtered stream may replay fewer (or zero) frames, and
`?replay=N` counts matching events. Unrelated traffic still ages events out
of the shared 1024-event ring, so a long-disconnected filtered client can
still get `stream.reset`.

Browsers send `Last-Event-ID` automatically when `EventSource` reconnects, so
a reconnect never re-delivers old events. On `stream.reset` (also sent when
a subscriber falls behind the live broadcast) a client must re-list what it
mirrors, then keep consuming. Streams end cleanly on SIGTERM.

Webhook delivery: `POST` JSON to the registered URL with the SSE `data`
payload plus an `"event"` field:

```json
{"event":"object.moved","path":"archive/a.jpg","from":"photos/a.jpg","size":123,"ts":"..."}
```

Delivery runs on background tasks (at most 32 in flight, so one slow
target can't delay others or pile up unbounded) and never blocks API
handlers. On failure
it retries 3 times with backoff (1s, 5s, 15s), then drops that delivery — the
registration itself is kept. Registrations persist across restarts in
`<root>/.ostore/webhooks.json`.

## Batch writes

`POST /api/batch` writes a burst of small objects in one request:

```json
{"objects":[{"path":"clipvault/sync/v1/trx/host-a/0000000000000042.json","data_b64":"eyJ2IjoxfQ==","content_type":"application/json"}]}
```

```json
{"written":[{"path":"clipvault/sync/v1/trx/host-a/0000000000000042.json","size":7,"md5":"…","sha256":"…","created":true}],"failed":[]}
```

- Limits: at most 256 objects and 16 MiB of decoded payload per request
  (the route accepts request bodies up to ~25 MiB, above the 2 MB default).
- The whole request is validated before anything is written; a violation is
  `400` with code `TOO_MANY_OBJECTS`, `BODY_TOO_LARGE`, `BAD_PATH` (resolved
  exactly like `PUT /api/files/{path}`, root rejected), `BAD_BASE64`
  (standard, padded alphabet) or `BAD_JSON`, and nothing is written.
- Objects are committed in request order with the same code path as `PUT`:
  atomic temp file + fsync + rename, checksum cache refresh, upload metrics,
  and one `object.created` / `object.updated` event each. `created` says
  whether the path was new.
- A per-object failure after validation (e.g. the target is a directory)
  goes into `failed` as `{"path","error"}`; the others are still written
  and the response is `200`.
- `content_type` is accepted and ignored — as with `PUT`, the served type is
  detected from the path/content on read.

## Thumbnails

`GET /api/thumb/{path}?w=256` returns a JPEG of an image object (jpg, png,
gif, webp, bmp) fitted inside a `w`×`w` box: aspect ratio preserved, never
cropped or upscaled, EXIF orientation applied, transparency flattened onto
white. `w` snaps up to 128 / 256 / 512 / 1024. Thumbnails are cached in
`<root>/.ostore/thumbs/` keyed by path + size + mtime + width (an overwrite
gets a fresh one), served with a strong `ETag` and
`Cache-Control: private, max-age=86400`, and swept at startup after 30 days
without regeneration. Decodes run on the blocking pool behind a
`cores - 1` semaphore with 16384 px / 512 MiB limits; sources over 64 MiB get
`413`, non-images `415 NOT_AN_IMAGE`, undecodable files
`422 DECODE_FAILED`.

## Metrics

`GET /api/metrics` (bearer auth like every `/api` route) returns Prometheus
text format. Scrape config: `authorization: {credentials: <token>}`.

| Metric | Type | Meaning |
|---|---|---|
| `ostore_http_requests_total{route,method,status}` | counter | Requests by matched route template |
| `ostore_http_request_duration_seconds{route,method}` | histogram | Time to response headers |
| `ostore_http_requests_in_flight` | gauge | Requests not yet answered |
| `ostore_upload_bytes_total` / `ostore_download_bytes_total` | counter | Bytes written / streamed |
| `ostore_uploads_in_flight` | gauge | Objects being written right now |
| `ostore_objects_written_total` / `ostore_upload_failures_total` | counter | Commits / aborted uploads |
| `ostore_events_published_total{kind}` | counter | Events by kind |
| `ostore_event_last_id`, `ostore_event_ring_len` | gauge | Event cursor head / retained events |
| `ostore_sse_subscribers` | gauge | Open SSE streams |
| `ostore_sse_resets_total` | counter | `stream.reset` frames (gaps, lagging clients) |
| `ostore_sse_filtered_total` | counter | Live events withheld by subscribers' `?prefix=` filters |
| `ostore_batch_requests_total{result=ok\|rejected}` | counter | `POST /api/batch` requests accepted / rejected with 400 |
| `ostore_batch_objects_total{result=written\|failed}` | counter | Objects in accepted batches by outcome |
| `ostore_webhook_deliveries_total{result=ok\|retry\|dropped}` | counter | Webhook outcomes |
| `ostore_webhook_deliveries_in_flight`, `ostore_webhooks_registered` | gauge | Webhook load |
| `ostore_root_disk_total_bytes` / `ostore_root_disk_available_bytes` | gauge | Space under `OSTORE_ROOT` |
| `ostore_tmp_files_swept_total` | counter | Crash leftovers removed at startup |
| `ostore_thumbnails_total{result=hit\|generated\|failed}` | counter | Thumbnail cache outcomes |
| `ostore_s3_requests_total{method}` | counter | S3-surface `GET`/`HEAD` counts |
| `ostore_s3_denied_total` | counter | S3-surface requests rejected by signature verification |
| `ostore_s3_bytes_total` | counter | Bytes streamed by the S3 surface |

## Cluster & multi-node storage control plane

ostore can act as a unified distributed control plane managing multiple
remote ostore storage workers (e.g. across VPS instances).

Set `OSTORE_CLUSTER_CONFIG` to a JSON path (or JSON string). Default:
`/etc/ostore-cluster.json`.

```json
{
  "nodes": [
    { "id": "cc", "name": "cc-master", "is_local": true, "url": "", "token": "" },
    { "id": "cc2", "name": "cc2-worker", "is_local": false, "url": "http://113.20.5.130:8783", "token": "..." },
    { "id": "racknerd", "name": "racknerd-worker", "is_local": false, "url": "http://192.129.240.103:8783", "token": "..." }
  ],
  "replicate_prefixes": ["clipvault"]
}
```

Key capabilities:
- **Fleet health & capacity monitoring**: background task probes worker
  `/healthz` and scrapes `/api/metrics` every 15s, tracking RTT and storage watermarks.
- **Write-time replication**: writes to paths matching `replicate_prefixes`
  are automatically replicated to all healthy worker nodes.
- **On-demand self-healing sync**: `POST /api/cluster/sync?prefix=clipvault`
  computes diffs via remote checksums and concurrently syncs missing or
  modified blobs with concurrency limit.

## Web frontend (FE)

ostore embeds a modern zero-dependency responsive SPA at `/` and `/ostore`:
- Fleet dashboard: aggregated storage capacity progress bar and node cards
  with live RTT and online badges.
- File explorer: breadcrumbs, file search filter, type icons, SHA-256 badges.
- Manual upload: drag-and-drop zone with multi-file progress drawer.
- Preview modal: in-browser streaming player for videos, image zoom, text code viewer.
- Token management: secure browser localStorage persistence with URL query auto-import.

## S3 API subset

Setting `OSTORE_S3_ACCESS_KEY` and `OSTORE_S3_SECRET_KEY` exposes an
S3-shaped API at the server root so `aws s3 sync`, rclone, and [cachey](https://github.com/s2-streamstore/cachey)
can talk to ostore without a shim. This is **not** full S3 (no multipart,
ACL, versioning, CopyObject, presigned URLs). See [ClipVault backup](deploy/clipvault-backup.md).

```bash
export OSTORE_S3_ACCESS_KEY=ostore
export OSTORE_S3_SECRET_KEY=$(openssl rand -hex 24)
export OSTORE_S3_REGION=us-east-1   # optional
export OSTORE_S3_BUCKET=media       # optional; pins the only accepted bucket
```

| Method | Path | Notes |
|---|---|---|
| GET | `/{bucket}/{key}` | GetObject. `Range` supported. |
| HEAD | `/{bucket}/{key}` | HeadObject. |
| PUT | `/{bucket}/{key}` | PutObject (`x-amz-content-sha256` required). |
| DELETE | `/{bucket}/{key}` | DeleteObject (idempotent). |
| GET | `/{bucket}?list-type=2` | ListObjectsV2 (XML). |
| HEAD | `/{bucket}` | HeadBucket. |

Behavior worth knowing:

- **Path-style only.** The first segment is the bucket; everything after it is
  the key (slashes preserved). Virtual-host addressing is not implemented.
  When `OSTORE_S3_BUCKET` is unset any bucket name is accepted and ignored,
  because ostore binds exactly one root.
- **SigV4 header auth only.** Presigned query URLs (`X-Amz-Signature`) are
  rejected with `InvalidRequest`; so is any algorithm other than
  `AWS4-HMAC-SHA256`. Clock skew beyond 15 minutes yields
  `RequestTimeTooSkewed`. Verification itself is in `src/s3/sigv4.rs` and is
  checked against the [AWS signing test vectors](https://github.com/awslabs/aws-c-auth/tree/main/tests/aws-signing-test-suite).
- **A `Range` always gets `206`**, even when it spans the whole object, and
  always carries `Content-Range`. RFC 9110 permits a `200` for a full-span
  range, but S3 does not, and S3 clients validate `Content-Range` on ranged
  reads.
- **Unsatisfiable ranges** return `416` with `Content-Range: bytes */<size>`
  and an `InvalidRange` XML body. SDKs and caches recover the object size from
  that header, so it is always sent.
- **Strong `ETag`** of size + mtime (the JSON API's is weak), plus
  `Last-Modified`. `If-None-Match` answers `304`. Any overwrite changes the
  ETag, which is what makes a *revalidating* client see new bytes.
- **Errors are S3 XML**, not the JSON shape used under `/api`:
  `NoSuchKey`, `NoSuchBucket`, `InvalidRange`, `AccessDenied`,
  `SignatureDoesNotMatch`, `InvalidAccessKeyId`, `RequestTimeTooSkewed`.
  `HEAD` answers carry no body, so a client only sees the status code — as
  with real S3.
- **Writes** via S3 publish the same SSE/webhook events as `/api`. The JSON API
  remains the browser/agent path (`/api/upload` for multipart). Multipart S3
  uploads are not implemented.

### Caching in front of ostore

ostore's JSON API allows overwriting, moving and deleting objects, while
cachey is built for immutable blobs and keys its entries by `(kind, object,
range)` with no version. Consequences when the two are combined:

- Overwrites, moves and deletes are **not** visible through cachey until the
  entry is evicted from memory and disk. `scripts/cachey_check.sh` asserts
  this behavior, so a change is noticed.
- Only front ostore with cachey for write-once data (recordings, backups,
  exported artifacts), or accept stale reads within the cache's retention.
- cachey needs `AWS_ENDPOINT_URL` pointing at ostore. Path-style addressing is
  the default for a custom endpoint, so `C0-Config: fps=true` is only needed if
  the environment forces virtual-host addressing. See `deploy/cachey.md` for a
  working pair of configs.

Example with a raw HTTP client (signing is easier via an SDK):

```bash
aws --endpoint-url http://127.0.0.1:8781 s3api head-object --bucket media --key videos/clip.mp4
aws --endpoint-url http://127.0.0.1:8781 s3api get-object --bucket media --key videos/clip.mp4 \
  --range bytes=0-1048575 part.bin
```

## Trash & delete confirmation

Local disk space is freed immediately on `DELETE /api/files/...` and S3
`DeleteObject` (no local trash directory). When Google Drive replication is
configured, deleted files and folders on GDrive-replicated prefixes are moved to
**Google Drive Trash** (`trashed = true`, ~30-day Google Drive retention) rather
than permanently destroyed, so Google Drive acts as the recovery TTL layer at
zero local disk cost.

The web UI shows a dedicated confirmation dialog before any delete: single-file
deletes require checking a confirmation box, and recursive folder deletes require
typing the folder name. The **Trash** modal lists, restores, or permanently
purges items in Google Drive Trash.

## Durability

Uploads stream into a unique sibling temp file
(`<name>.ostore-tmp-<pid>-<seq>`), are fsync'd, then atomically renamed, so
readers only ever see complete objects and a committed object survives a
crash. Temp files orphaned by a crash are swept at startup. Multipart
uploads have no body size limit (videos are multi-GB); downloads carry a
weak `ETag` (size + mtime) and answer `If-None-Match` with `304`.

## Security notes

- **Bearer token** guards every `/api` endpoint; keep `OSTORE_TOKEN` secret
  and serve behind TLS (e.g. Caddy) when exposed beyond localhost.
- **`?token=` caveat**: the query-token variant exists so browser
  `<video src>` / `EventSource` work, but URLs leak into access logs, browser
  history and proxies. Prefer the header wherever you can set it, and treat
  the token as compromised if query-token URLs are widely logged.
- **Path confinement**: absolute paths, `..` components, NUL bytes and the
  reserved `.ostore` meta dir are rejected; every resolved path is verified
  to stay under `OSTORE_ROOT`. The `.ostore` meta dir and in-flight
  `.ostore-tmp-*` upload files are hidden from listings and unreachable
  through the API. The S3 surface reuses the same resolver, so a key can no
  more escape the root than an `/api` path can.
- **S3 credentials are separate from `OSTORE_TOKEN`** and grant read access to
  every object. Use them only for the cache tier, keep them out of client
  devices, and rotate them independently.
- The daemon binds `127.0.0.1` by default — expose it only through a
  TLS-terminating reverse proxy.

## Development

```bash
cargo test            # unit (paths, range) + integration (in-process router)
cargo build --release # binary at target/release/ostore
```

Integration tests mount `build_router(state)` on a `tempfile::TempDir` and
drive it with `tower::ServiceExt::oneshot` — no port needed.
