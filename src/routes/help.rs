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
            "upload_example": "OSTORE_URL=\"$OSTORE_URL\" OSTORE_TOKEN=\"$OSTORE_TOKEN\" python3 /tmp/ostore-xfer.py put <local_path> <remote_path> -j 4 -c 8M"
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
        json!({"method": "GET", "path": "/api/list", "params": {"path": "dir path (default root)", "recursive": "1/true to recurse", "checksums": "1/true to include sha256 for files"}, "description": "List a directory. Dirs first, then files, sorted by name."}),
        json!({"method": "GET", "path": "/api/stat", "params": {"path": "object path", "checksums": "1/true to include sha256"}, "description": "Metadata for one object."}),
        json!({"method": "PUT", "path": "/api/files/{path}", "headers": {"Content-Length": "strictly enforced when present (truncated/interrupted body -> 400 INCOMPLETE_BODY, never committed)", "X-Content-Sha256": "optional 64-hex sha256 verified before commit (mismatch -> 400 CHECKSUM_MISMATCH)"}, "body": "raw bytes", "description": "Stream-upload to an exact path. Parents auto-created; overwrites atomically only after full length & optional sha256 match. Returns {path,size,md5,sha256}."}),
        json!({"method": "POST", "path": "/api/batch", "body": {"objects": "[{path, data_b64 (standard padded base64), content_type? (ignored)}]"}, "description": "Write up to 256 small objects (16 MiB decoded total) in one request, each with PUT semantics (atomic, one object.created/updated event per object, in order). Whole request validated first; 400 TOO_MANY_OBJECTS | BODY_TOO_LARGE | BAD_PATH | BAD_BASE64 | BAD_JSON writes nothing. Returns 200 {written:[{path,size,md5,sha256,created}], failed:[{path,error}]}; per-object I/O failures land in failed without aborting the rest."}),
        json!({"method": "POST", "path": "/api/upload", "params": {"path": "target dir (default root)"}, "body": "multipart/form-data", "description": "Browser FormData upload; each file field's filename becomes the object name."}),
        json!({"method": "POST", "path": "/api/uploads", "body": {"path": "target object path", "size": "optional expected total bytes", "chunk_size": "optional part size (default 8 MiB)", "sha256": "optional expected full sha256"}, "description": "Initiate a resumable multipart upload session. Persists across restarts under .ostore/uploads/."}),
        json!({"method": "GET", "path": "/api/uploads/{id}", "description": "Inspect a multipart upload session and its uploaded_parts list (for resume after disconnect/timeout)."}),
        json!({"method": "PUT", "path": "/api/uploads/{id}/parts/{part}", "headers": {"X-Content-Sha256": "optional part sha256 hex for verification"}, "body": "raw part bytes", "description": "Upload one 1-based part (idempotent; supports parallel part uploads)."}),
        json!({"method": "POST", "path": "/api/uploads/{id}/complete", "body": {"parts": "optional sorted part numbers (default contiguous 1..=N)", "sha256": "optional expected full sha256"}, "description": "Atomically assemble parts into the target object (with dedup, events, and cluster replication)."}),
        json!({"method": "DELETE", "path": "/api/uploads/{id}", "description": "Abort a multipart upload session and remove its temporary parts."}),
        json!({"method": "GET|HEAD", "path": "/api/files/{path}", "headers": {"Range": "bytes=start-end | start- | -suffix", "If-Range": "strong ETag or Last-Modified (mismatch -> 200 full)", "If-None-Match": "ETag -> 304"}, "description": "Download or HEAD probe (never gzip-compressed so Content-Length is always exact). 206 + Content-Range on ranges; 416 if unsatisfiable; strong ETag + Last-Modified + cached X-Checksum-Sha256/Md5."}),
        json!({"method": "GET", "path": "/api/thumb/{path}", "params": {"w": "box size, snaps to 128/256/512/1024 (default 256)"}, "description": "JPEG thumbnail of an image (jpg/png/gif/webp/bmp): fitted, never cropped, EXIF-rotated, cached. 415 NOT_AN_IMAGE for other types."}),
        json!({"method": "DELETE", "path": "/api/files/{path}", "params": {"recursive": "1/true to delete non-empty dirs"}, "description": "Delete a file, or a dir only if empty unless recursive."}),
        json!({"method": "GET", "path": "/api/trash", "description": "List soft-deleted entries (deletes move data to .ostore/trash; kept OSTORE_TRASH_DAYS, default 7)."}),
        json!({"method": "POST", "path": "/api/trash/{id}/restore", "description": "Restore a trash entry to its original path (409 if occupied)."}),
        json!({"method": "DELETE", "path": "/api/trash/{id}", "description": "Permanently delete a trash entry and GC its CAS blobs."}),
        json!({"method": "POST", "path": "/api/mkdir", "body": {"path": "dir path"}, "description": "mkdir -p (idempotent)."}),
        json!({"method": "POST", "path": "/api/move", "body": {"from": "source", "to": "destination"}, "description": "Rename/move. Destination parents auto-created; refuses to overwrite a non-empty dir."}),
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
        "events": ["object.created", "object.updated", "object.deleted", "object.moved", "object.mkdir"],
        "control_events": {"stream.reset": "SSE only: your cursor can't be honored (gap or lag) - re-list, then continue."},
        "tools": tools,
        "recipes": recipes,
        "endpoints": endpoints
    }))
}
