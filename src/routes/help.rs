//! GET /api/help — machine-readable API listing for agent self-discovery.

use axum::Json;
use serde_json::{Value, json};

pub async fn help() -> Json<Value> {
    Json(json!({
        "service": "ostore",
        "description": "Minimal object-storage daemon over HTTP. All paths are relative to the server root. Auth: 'Authorization: Bearer <token>' header or '?token=<token>' query parameter on every /api endpoint.",
        "errors": {"shape": {"error": "human message", "code": "MACHINE_CODE"}},
        "events": ["object.created", "object.updated", "object.deleted", "object.moved", "object.mkdir"],
        "control_events": {"stream.reset": "SSE only: your cursor can't be honored (gap or lag) - re-list, then continue."},
        "endpoints": [
            {"method": "GET", "path": "/healthz", "auth": false, "description": "Liveness probe."},
            {"method": "GET", "path": "/api/help", "description": "This document."},
            {"method": "GET", "path": "/api/list", "params": {"path": "dir path (default root)", "recursive": "1/true to recurse", "checksums": "1/true to include sha256 for files"}, "description": "List a directory. Dirs first, then files, sorted by name."},
            {"method": "GET", "path": "/api/stat", "params": {"path": "object path", "checksums": "1/true to include sha256"}, "description": "Metadata for one object."},
            {"method": "PUT", "path": "/api/files/{path}", "body": "raw bytes", "description": "Stream-upload to an exact path. Parents auto-created; overwrites. Returns {path,size,sha256}."},
            {"method": "POST", "path": "/api/batch", "body": {"objects": "[{path, data_b64 (standard padded base64), content_type? (ignored)}]"}, "description": "Write up to 256 small objects (16 MiB decoded total) in one request, each with PUT semantics (atomic, one object.created/updated event per object, in order). Whole request validated first; 400 TOO_MANY_OBJECTS | BODY_TOO_LARGE | BAD_PATH | BAD_BASE64 | BAD_JSON writes nothing. Returns 200 {written:[{path,size,md5,sha256,created}], failed:[{path,error}]}; per-object I/O failures land in failed without aborting the rest."},
            {"method": "POST", "path": "/api/upload", "params": {"path": "target dir (default root)"}, "body": "multipart/form-data", "description": "Browser FormData upload; each file field's filename becomes the object name."},
            {"method": "POST", "path": "/api/uploads", "body": {"path": "target object path", "size": "optional expected total bytes", "chunk_size": "optional part size (default 8 MiB)", "sha256": "optional expected full sha256"}, "description": "Initiate a resumable multipart upload session. Persists across restarts under .ostore/uploads/."},
            {"method": "GET", "path": "/api/uploads/{id}", "description": "Inspect a multipart upload session and its uploaded_parts list (for resume after disconnect/timeout)."},
            {"method": "PUT", "path": "/api/uploads/{id}/parts/{part}", "headers": {"X-Content-Sha256": "optional part sha256 hex for verification"}, "body": "raw part bytes", "description": "Upload one 1-based part (idempotent; supports parallel part uploads)."},
            {"method": "POST", "path": "/api/uploads/{id}/complete", "body": {"parts": "optional sorted part numbers (default contiguous 1..=N)", "sha256": "optional expected full sha256"}, "description": "Atomically assemble parts into the target object (with dedup, events, and cluster replication)."},
            {"method": "DELETE", "path": "/api/uploads/{id}", "description": "Abort a multipart upload session and remove its temporary parts."},
            {"method": "GET|HEAD", "path": "/api/files/{path}", "headers": {"Range": "bytes=start-end | start- | -suffix", "If-Range": "strong ETag or Last-Modified (mismatch -> 200 full)", "If-None-Match": "ETag -> 304"}, "description": "Download or HEAD probe (never gzip-compressed so Content-Length is always exact). 206 + Content-Range on ranges; 416 if unsatisfiable; strong ETag + Last-Modified + cached X-Checksum-Sha256/Md5."},
            {"method": "GET", "path": "/api/thumb/{path}", "params": {"w": "box size, snaps to 128/256/512/1024 (default 256)"}, "description": "JPEG thumbnail of an image (jpg/png/gif/webp/bmp): fitted, never cropped, EXIF-rotated, cached. 415 NOT_AN_IMAGE for other types."},
            {"method": "DELETE", "path": "/api/files/{path}", "params": {"recursive": "1/true to delete non-empty dirs"}, "description": "Delete a file, or a dir only if empty unless recursive."},
            {"method": "POST", "path": "/api/mkdir", "body": {"path": "dir path"}, "description": "mkdir -p (idempotent)."},
            {"method": "POST", "path": "/api/move", "body": {"from": "source", "to": "destination"}, "description": "Rename/move. Destination parents auto-created; refuses to overwrite a non-empty dir."},
            {"method": "GET", "path": "/api/events", "params": {"since": "resume after this event id", "replay": "events to replay when no cursor (default 100, 0 = live only); with prefix, counts matching events", "prefix": "optional root-relative path prefix (no leading '/'), e.g. 'clipvault/sync/v1/': only events whose path starts with it, or object.moved whose from starts with it, are sent (replay and live). Plain string prefix; end with '/' to scope to a directory"}, "headers": {"Last-Event-ID": "same as since; browsers send it on reconnect"}, "description": "SSE stream. Frame: 'id: <seq>' + 'event: <type>' + 'data: {id,path,type(file|dir),size?,from?,ts}'. Ids are monotonic across restarts; a stale cursor yields one 'stream.reset' frame. Cursor/reset checks use the unfiltered event ring; prefix filtering happens after, so a filtered stream may replay fewer or zero frames."},
            {"method": "POST", "path": "/api/webhooks", "body": {"url": "http(s) callback", "events": "optional subset of event types (default all)"}, "description": "Register a webhook. Delivery: POST JSON {event,path,size?,from?,ts}, 3 retries (1s/5s/15s), then dropped."},
            {"method": "GET", "path": "/api/webhooks", "description": "List webhook registrations."},
            {"method": "DELETE", "path": "/api/webhooks/{id}", "description": "Remove a webhook registration."},
            {"method": "GET", "path": "/api/metrics", "description": "Prometheus text exposition: HTTP requests/latency by route, upload/download bytes, uploads in flight, events by kind, SSE subscribers/resets, webhook outcomes, root disk space, S3-surface counters, and deduplication counters."},
            {"method": "GET", "path": "/api/dedup/stats", "description": "Inspect content-addressed hardlink deduplication stats (CAS objects, shared blobs, extra references, reclaimed bytes, orphaned blobs)."},
            {"method": "POST", "path": "/api/dedup/scan", "description": "Retroactively scan OSTORE_ROOT and hardlink-deduplicate identical existing files into .ostore/cas/."},
            {"method": "POST", "path": "/api/dedup/gc", "description": "Garbage-collect unreferenced CAS blobs (nlink <= 1)."},
            {"method": "GET|HEAD", "path": "/{bucket}/{key}", "auth": "aws-sigv4", "description": "S3 GetObject/HeadObject (path-style). Range -> 206 + Content-Range; 416 + bytes */SIZE; strong ETag; S3 XML errors."},
            {"method": "PUT", "path": "/{bucket}/{key}", "auth": "aws-sigv4", "headers": {"x-amz-content-sha256": "body sha256 hex or UNSIGNED-PAYLOAD"}, "description": "S3 PutObject; atomic write; publishes object.created/updated."},
            {"method": "DELETE", "path": "/{bucket}/{key}", "auth": "aws-sigv4", "description": "S3 DeleteObject (idempotent); publishes object.deleted."},
            {"method": "GET", "path": "/{bucket}?list-type=2", "auth": "aws-sigv4", "params": {"prefix": "", "delimiter": "/", "max-keys": "1-1000", "continuation-token": ""}, "description": "S3 ListObjectsV2 XML. HEAD /{bucket} = HeadBucket. No multipart/ACL/versioning. Enabled when OSTORE_S3_ACCESS_KEY/SECRET are set."}
        ]
    }))
}
