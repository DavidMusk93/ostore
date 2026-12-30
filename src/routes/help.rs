//! GET /api/help — machine-readable API listing & usage recipes for agent self-discovery.
//! GET /api/tools/xfer.py — zero-dependency parallel resumable transfer CLI served directly by ostore.

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

const XFER_PY: &str = include_str!("../../scripts/ostore-xfer.py");

/// `GET /api/tools/xfer.py` — serves the zero-dependency Python 3 parallel
/// resumable download/upload CLI directly from the daemon so any agent can
/// bootstrap fast transfers with a single `curl`.
pub async fn xfer_script() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("text/x-python; charset=utf-8")),
            (header::CONTENT_DISPOSITION, HeaderValue::from_static("inline; filename=\"ostore-xfer.py\"")),
            (header::CACHE_CONTROL, HeaderValue::from_static("private, no-cache")),
        ],
        XFER_PY,
    )
        .into_response()
}

pub async fn help() -> Json<Value> {
    let agent_protocol = json!({
        "principle": "Self-describing API + feedback-driven self-iteration. Agents should understand ostore directly from GET /api/help without hunting for external docs, reuse built-in primitives instead of reinventing wheels, and report friction via POST /api/feedback.",
        "rules": [
            "1. Always inspect GET /api/help first to discover endpoints, transfer recipes, and built-in tools (/api/tools/xfer.py).",
            "2. Do NOT build ad-hoc chunking, retry, or multipart wrappers when ostore already provides /api/uploads, Range+If-Range, /api/batch, and /api/tools/xfer.py.",
            "3. Whenever you hit a bug, performance bottleneck, missing capability, or feel forced to build a workaround, submit it to POST /api/feedback (include endpoint, title, detail, and workaround) so ostore can fix it at the root."
        ]
    });

    let tools = json!({
        "xfer_cli": {
            "path": "/api/tools/xfer.py",
            "runtime": "python3 (stdlib only, zero pip dependencies; supports --proxy socks5h://... via curl)",
            "bootstrap": "curl -sfH 'Authorization: Bearer $OSTORE_TOKEN' \"$OSTORE_URL/api/tools/xfer.py\" -o /tmp/ostore-xfer.py && chmod +x /tmp/ostore-xfer.py",
            "download_example": "OSTORE_URL=\"$OSTORE_URL\" OSTORE_TOKEN=\"$OSTORE_TOKEN\" python3 /tmp/ostore-xfer.py get <remote_path> <local_path> -j 6 -c 4M",
            "upload_example": "OSTORE_URL=\"$OSTORE_URL\" OSTORE_TOKEN=\"$OSTORE_TOKEN\" python3 /tmp/ostore-xfer.py put <local_path> <remote_path> -j 4 -c 8M",
            "sync_example": "OSTORE_URL=\"$OSTORE_URL\" OSTORE_TOKEN=\"$OSTORE_TOKEN\" python3 /tmp/ostore-xfer.py sync ./local_dir backups/host --delete",
            "restore_example": "OSTORE_URL=\"$OSTORE_URL\" OSTORE_TOKEN=\"$OSTORE_RO_TOKEN\" python3 /tmp/ostore-xfer.py restore backups/host ./restored"
        }
    });

    let recipes = json!({
        "large_file_download": {
            "when": "File >= 8 MiB or over high-latency / lossy links",
            "recommended": "Use parallel HTTP Range chunks (4-6 streams, 4 MiB/chunk) with If-Range: <ETag> and per-chunk retries, or run /api/tools/xfer.py get. Single-stream resume also works via `curl -C -`.",
            "steps": [
                "1. HEAD /api/files/{path} -> read Content-Length, ETag, Accept-Ranges: bytes, and optional X-Checksum-Sha256.",
                "2. Fetch chunks concurrently with `Range: bytes=start-end` and `If-Range: <ETag>` (206 Partial Content; if 200, object changed -> restart).",
                "3. Persist completed chunk indices locally so interrupted downloads resume only missing chunks; verify SHA-256 at the end."
            ]
        },
        "large_file_upload": {
            "when": "File >= 16 MiB or over slow / flaky links (avoids restarting full PUT on timeout)",
            "recommended": "Use the resumable multipart API (/api/uploads) with 4 parallel 8 MiB parts, or run /api/tools/xfer.py put.",
            "steps": [
                "1. POST /api/uploads {\"path\",\"size\",\"chunk_size\":8388608,\"sha256\"} -> save upload_id.",
                "2. PUT /api/uploads/{id}/parts/{1..N} concurrently with `X-Content-Sha256: <part_sha256>`. On disconnect, GET /api/uploads/{id} to skip already-uploaded parts.",
                "3. POST /api/uploads/{id}/complete {\"parts\":[1..N],\"sha256\":\"...\"} -> atomic commit + dedup + cluster replication."
            ]
        },
        "small_file_sync": {
            "when": "Syncing many small JSON/metadata objects",
            "recommended": "Use POST /api/batch (up to 256 objects / 16 MiB per request) for writes and GET /api/events?prefix=<dir>/ for incremental watching instead of polling GET /api/list?recursive=1."
        }
    });

    let endpoints = vec![
        json!({"method": "GET", "path": "/healthz", "auth": false, "description": "Liveness probe."}),
        json!({"method": "GET", "path": "/api/help", "description": "This self-discovery document (agent_protocol, endpoints, recipes, and built-in transfer CLI)."}),
        json!({"method": "GET", "path": "/api/tools/xfer.py", "description": "Zero-dependency Python 3 CLI for parallel resumable chunked downloads & multipart uploads (supports SOCKS5 proxy)."}),
        json!({"method": "POST", "path": "/api/feedback", "body": {"title": "required short summary", "kind": "bug|perf|feature|dx|question (default bug)", "severity": "low|medium|high|critical (default medium)", "agent": "optional caller/agent name", "endpoint": "optional endpoint involved", "detail": "optional reproduction / observed vs expected", "workaround": "optional workaround you had to build"}, "description": "Report friction, bugs, or missing capabilities directly to ostore so the service can self-iterate instead of agents reinventing wheels."}),
        json!({"method": "GET", "path": "/api/feedback", "params": {"status": "open|acknowledged|resolved|wontfix|all", "kind": "optional kind filter", "limit": "max items (default 100)"}, "description": "List submitted agent feedback items (newest first)."}),
        json!({"method": "PATCH", "path": "/api/feedback/{id}", "body": {"status": "open|acknowledged|resolved|wontfix", "resolution": "optional fix/commit note"}, "description": "Update feedback status and resolution."}),
        json!({"method": "DELETE", "path": "/api/feedback/{id}", "description": "Delete a feedback entry."}),
        json!({"method": "GET", "path": "/api/list", "params": {"path": "dir path (default root); returns 404 NOT_FOUND if prefix does not exist unless missing_ok=1", "recursive": "1/true to recurse (total_bytes always counts files only)", "dir_sizes": "1/true to populate recursive dir sizes on recursive=1 (default 0 on recursive=1, 1 on flat)", "checksums": "1/true to include md5+sha256 for files", "format": "json (default) | ndjson (one entry per line, totals in X-Ostore-Total-Count/Bytes/Has-More)", "fields": "comma-separated subset of name,path,type,size,item_count,empty,mtime,md5,sha256", "since": "RFC 3339 or Unix seconds mtime cursor (returns entries with mtime > since)", "type": "file | dir | all", "missing_ok": "1/true to return 200 empty list with exists:false instead of 404 for missing prefix"}, "description": "List a directory. Dirs first (with explicit empty:bool), then files, sorted by name. Missing prefix returns 404 NOT_FOUND by default (pass missing_ok=1 for empty 200)."}),
        json!({"method": "GET", "path": "/api/stat", "params": {"path": "object path", "checksums": "1/true to include sha256"}, "description": "Metadata for one object (includes empty:bool for dirs)."}),
        json!({"method": "GET", "path": "/api/freshness", "params": {"prefix": "single prefix to inspect", "prefixes": "comma-separated prefixes for batch watchdog", "max_age_sec": "staleness threshold in seconds", "fail_on_stale": "1/true to return HTTP 503 when stale", "suffix": "optional filename suffix filter (e.g. meta.json)"}, "description": "Watchdog endpoint returning newest_mtime, newest_path, age_seconds, and stale flag per prefix (also exported as Prometheus gauges)."}),
        json!({"method": "PUT", "path": "/api/files/{path}", "headers": {"Content-Length": "strictly enforced when present (truncated/interrupted body -> 400 INCOMPLETE_BODY, never committed)", "X-Content-Sha256": "optional 64-hex sha256 verified before commit (mismatch -> 400 CHECKSUM_MISMATCH)", "X-Skip-If-Same": "1/true with X-Content-Sha256: checked before polling body (short-circuits Expect: 100-continue with 200 skipped:true, X-Ostore-Skipped: 1)",
            "If-None-Match": "* for create-only CAS: 412 PRECONDITION_FAILED when object exists",
            "If-Match": "current ETag for compare-and-swap update: 412 PRECONDITION_FAILED on missing/stale ETag", "X-Link-Sha256": "64-hex CAS digest with empty body: hardlinks existing CAS blob without transferring bytes (404 CAS_MISS if absent)", "X-Chunk-Manifest": "1/true with JSON {chunk_size, chunks:[{sha256,size?}], sha256?}: assembles object from /api/cas/chunks (409 MISSING_CHUNKS listing missing digests)"}, "body": "raw bytes (or JSON manifest when X-Chunk-Manifest: 1, or empty when X-Link-Sha256)", "description": "Stream-upload to an exact path. Returns strong ETag header and {path,size,md5,sha256,existed}."}),
        json!({"method": "POST", "path": "/api/batch", "params": {"atomic": "1/true for two-phase all-or-nothing staging+fsync before commit (rejects duplicate paths, dir conflicts, or CAS misses before modifying any live path)"}, "body": {"atomic": "optional bool (same as ?atomic=1)", "objects": "[{path, data_b64 | link_sha256, content_type? (ignored)}]"}, "description": "Write up to 256 small objects (16 MiB decoded total) in one request, each with PUT semantics (or CAS hardlink via link_sha256). Returns 200 {atomic, written:[{path,size,md5,sha256,created,existed}], failed:[{path,error}]}."}),
        json!({"method": "POST", "path": "/api/commit", "body": {"staging_dir": "source staged dir", "target_dir": "final target dir (must not exist)"}, "description": "Kernel-atomic directory swap (rename) for committing a staged snapshot directory."}),
        json!({"method": "HEAD", "path": "/api/cas/{sha256}", "description": "Probe whether a whole-file CAS blob exists (200 with Content-Length + X-Cas-Nlink, or 404)."}),
        json!({"method": "PUT|HEAD", "path": "/api/cas/chunks/{sha256}", "description": "Upload (with SHA-256 verification) or probe a content-addressed chunk (up to 16 MiB, default 1 MiB) for X-Chunk-Manifest assembly."}),
        json!({"method": "POST", "path": "/api/cas/chunks/exists", "body": {"digests": "array of up to 4096 64-hex sha256 strings"}, "description": "Batch-check which chunk digests are present vs missing in 1 RTT."}),
        json!({"method": "POST", "path": "/api/upload", "params": {"path": "target dir (default root)"}, "body": "multipart/form-data", "description": "Browser FormData upload; each file field's filename becomes the object name. Returns {uploaded:[{path,size,md5,sha256,existed}]}."}),
        json!({"method": "POST", "path": "/api/uploads", "body": {"path": "target object path", "size": "optional expected total bytes", "chunk_size": "optional part size (default 8 MiB)", "sha256": "optional expected full sha256"}, "description": "Initiate a resumable multipart upload session. Persists across restarts under .ostore/uploads/."}),
        json!({"method": "GET", "path": "/api/uploads/{id}", "description": "Inspect a multipart upload session and its uploaded_parts list (for resume after disconnect/timeout)."}),
        json!({"method": "PUT", "path": "/api/uploads/{id}/parts/{part}", "headers": {"X-Content-Sha256": "optional part sha256 hex for verification"}, "body": "raw part bytes", "description": "Upload one 1-based part (idempotent; supports parallel part uploads)."}),
        json!({"method": "POST", "path": "/api/uploads/{id}/complete", "body": {"parts": "optional sorted part numbers (default contiguous 1..=N)", "sha256": "optional expected full sha256"}, "description": "Atomically assemble parts into the target object (with dedup, events, and cluster replication)."}),
        json!({"method": "DELETE", "path": "/api/uploads/{id}", "description": "Abort a multipart upload session and remove its temporary parts."}),
        json!({"method": "GET|HEAD", "path": "/api/files/{path}", "params": {"manifest": "1/true to return stored chunk manifest JSON (404 NO_MANIFEST unless compute=1)", "compute": "1/true with manifest=1 to compute a 1 MiB chunk manifest on the fly"}, "headers": {"Range": "bytes=start-end | start- | -suffix", "If-Range": "strong ETag or Last-Modified (mismatch -> 200 full)", "If-None-Match": "ETag -> 304"}, "description": "Download or HEAD probe (never gzip-compressed so Content-Length is always exact). 206 + Content-Range on ranges; 416 if unsatisfiable; strong ETag + Last-Modified + cached X-Checksum-Sha256/Md5."}),
        json!({"method": "GET", "path": "/api/thumb/{path}", "params": {"w": "box size, snaps to 128/256/512/1024 (default 256)"}, "description": "JPEG thumbnail of an image (jpg/png/gif/webp/bmp): fitted, never cropped, EXIF-rotated, cached. 415 NOT_AN_IMAGE for other types."}),
        json!({"method": "DELETE", "path": "/api/files/{path}", "params": {"recursive": "1/true to delete non-empty dirs", "prune_empty": "1/true to remove newly-emptied ancestor dirs", "idempotent": "1/true to return 200 {deleted, existed:false} instead of 404 when missing"}, "description": "Delete a file, or a dir only if empty unless recursive. Returns 404 NOT_FOUND when missing unless idempotent=1 (unlike S3 DELETE which is always idempotent)."}),
        json!({"method": "DELETE", "path": "/api/dir", "params": {"path": "directory path (non-root)", "recursive": "1/true to delete subtree with CAS GC and dir.deleted event", "dry_run": "1/true to preview counts", "idempotent": "1/true to return 200 existed:false when missing"}, "description": "Delete a directory (recursively when recursive=1) and report files_removed, dirs_removed, bytes_freed."}),
        json!({"method": "POST", "path": "/api/prune", "params": {"path": "root prefix to sweep (default root)", "dry_run": "1/true to preview", "include_self": "1/true to also remove path if empty"}, "description": "Sweep empty directory tombstones bottom-up and emit dir.deleted events."}),
        json!({"method": "POST", "path": "/api/retention/apply", "body": {"prefix": "target dir", "unit": "dirs|files (default dirs)", "match_glob": "optional * glob", "sort_by": "name|mtime (default name)", "keep_last": "optional N", "max_age_days": "optional N", "keep_daily": "optional N", "keep_weekly": "optional N", "dry_run": "bool (default true)"}, "description": "Evaluate and optionally execute a server-side retention policy in one request."}),
        json!({"method": "POST|GET", "path": "/api/tokens", "description": "Root-only: mint (POST {label,perm:ro|rw,prefixes,expires_in_secs?}) or list (GET) prefix-scoped capability tokens persisted in .ostore/tokens.json."}),
        json!({"method": "DELETE", "path": "/api/tokens/{id}", "description": "Root-only: immediately revoke a runtime scoped token."}),
        json!({"method": "GET", "path": "/api/trash", "description": "List items in Google Drive Trash (deletes free local disk immediately and trash the GDrive copy)."}),
        json!({"method": "POST", "path": "/api/trash/{id}/restore", "description": "Untrash an item in Google Drive."}),
        json!({"method": "DELETE", "path": "/api/trash/{id}", "description": "Permanently delete an item from Google Drive Trash."}),
        json!({"method": "POST", "path": "/api/mkdir", "body": {"path": "dir path"}, "description": "mkdir -p (idempotent)."}),
        json!({"method": "POST", "path": "/api/move", "body": {"from": "source", "to": "destination", "if_absent": "optional bool: fail 409 ALREADY_EXISTS if destination exists"}, "description": "Rename/move. Destination parents auto-created; refuses to overwrite a non-empty dir; if_absent=1 makes claim/rename atomic and conflict-safe."}),
        json!({"method": "GET", "path": "/api/events", "params": {"since": "resume after this event id", "replay": "events to replay when no cursor (default 100, 0 = live only); with prefix, counts matching events", "prefix": "optional root-relative path prefix (no leading '/'), e.g. 'clipvault/sync/v1/': only events whose path starts with it, or object.moved whose from starts with it, are sent (replay and live). Plain string prefix; end with '/' to scope to a directory"}, "headers": {"Last-Event-ID": "same as since; browsers send it on reconnect"}, "description": "SSE stream. Frame: 'id: <seq>' + 'event: <type>' + 'data: {id,path,type(file|dir),size?,from?,ts}'. Ids are monotonic across restarts; a stale cursor yields one 'stream.reset' frame. Cursor/reset checks use the unfiltered event ring; prefix filtering happens after, so a filtered stream may replay fewer or zero frames."}),
        json!({"method": "POST", "path": "/api/webhooks", "body": {"url": "http(s) callback", "events": "optional subset of event types (default all)"}, "description": "Register a webhook. Delivery: POST JSON {event,path,size?,from?,ts}, 3 retries (1s/5s/15s), then dropped."}),
        json!({"method": "GET", "path": "/api/webhooks", "description": "List webhook registrations."}),
        json!({"method": "DELETE", "path": "/api/webhooks/{id}", "description": "Remove a webhook registration."}),
        json!({"method": "GET", "path": "/api/metrics", "description": "Prometheus text exposition: HTTP requests/latency by route, upload/download bytes, uploads in flight, events by kind, SSE subscribers/resets, webhook outcomes, root disk space, S3-surface counters, and deduplication counters."}),
        json!({"method": "GET", "path": "/api/dedup/stats", "description": "Inspect content-addressed hardlink deduplication stats (CAS objects, shared blobs, extra references, reclaimed bytes, orphaned blobs)."}),
        json!({"method": "POST", "path": "/api/dedup/scan", "description": "Retroactively scan OSTORE_ROOT and hardlink-deduplicate identical existing files into .ostore/cas/."}),
        json!({"method": "POST", "path": "/api/dedup/gc", "description": "Garbage-collect unreferenced CAS blobs (nlink <= 1)."}),
        json!({"method": "GET|HEAD", "path": "/{bucket}/{key}", "auth": "aws-sigv4", "description": "S3 GetObject/HeadObject (path-style). Range -> 206 + Content-Range; 416 + bytes */SIZE; strong ETag; S3 XML errors."}),
        json!({"method": "PUT", "path": "/{bucket}/{key}", "auth": "aws-sigv4", "headers": {"x-amz-content-sha256": "body sha256 hex or UNSIGNED-PAYLOAD"}, "description": "S3 PutObject; atomic write; publishes object.created/updated."}),
        json!({"method": "DELETE", "path": "/{bucket}/{key}", "auth": "aws-sigv4", "description": "S3 DeleteObject (idempotent); publishes object.deleted."}),
        json!({"method": "GET", "path": "/{bucket}?list-type=2", "auth": "aws-sigv4", "params": {"prefix": "", "delimiter": "/", "max-keys": "1-1000", "continuation-token": ""}, "description": "S3 ListObjectsV2 XML. HEAD /{bucket} = HeadBucket. No multipart/ACL/versioning. Enabled when OSTORE_S3_ACCESS_KEY/SECRET are set."}),
    ];

    Json(json!({
        "service": "ostore",
        "description": "Minimal, self-describing object-storage daemon over HTTP. All paths are relative to the server root. Auth: 'Authorization: Bearer <token>' header or '?token=<token>' query parameter on every /api endpoint.",
        "agent_protocol": agent_protocol,
        "errors": {"shape": {"error": "human message", "code": "MACHINE_CODE"}, "hint_header": "X-Ostore-Help: /api/help"},
        "events": ["object.created", "object.updated", "object.deleted", "object.moved", "object.mkdir", "dir.deleted"],
        "control_events": {"stream.reset": "SSE only: your cursor can't be honored (gap or lag) - re-list, then continue."},
        "tools": tools,
        "recipes": recipes,
        "endpoints": endpoints
    }))
}
