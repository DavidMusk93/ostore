//! Integration tests: drive the router in-process with tower::ServiceExt
//! (no real port). Uses a tempfile::TempDir as the object root.

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use ostore::{AppState, build_router};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

const TOKEN: &str = "test-token";

struct Fixture {
    app: Router,
    state: AppState,
    _root: TempDir,
}

fn fixture() -> Fixture {
    let root = tempfile::tempdir().expect("tempdir");
    let state = AppState::new(root.path().to_path_buf(), TOKEN.to_string()).expect("state");
    let app = build_router(state.clone());
    Fixture { app, state, _root: root }
}

fn req(method: &str, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .body(Body::empty())
        .expect("request")
}

fn req_json(method: &str, uri: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("request")
}

async fn body_bytes(resp: axum::response::Response) -> Bytes {
    resp.into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes()
}

async fn body_json(resp: axum::response::Response) -> Value {
    let b = body_bytes(resp).await;
    serde_json::from_slice(&b).expect("json body")
}

async fn put_file(app: &Router, path: &str, data: &[u8]) -> axum::response::Response {
    let r = Request::builder()
        .method("PUT")
        .uri(format!("/api/files/{path}"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .body(Body::from(data.to_vec()))
        .expect("request");
    app.clone().oneshot(r).await.expect("response")
}

#[tokio::test]
async fn healthz_is_unauthenticated() {
    let f = fixture();
    let resp = f
        .app
        .clone()
        .oneshot(Request::builder().uri("/healthz").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    assert_eq!(j["status"], "ok");
}

#[tokio::test]
async fn put_list_stat_download_move_mkdir_delete_flow() {
    let f = fixture();
    let data = b"hello ostore world";

    // PUT upload.
    let resp = put_file(&f.app, "a/b/hello.txt", data).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    assert_eq!(j["path"], "a/b/hello.txt");
    assert_eq!(j["size"], data.len() as u64);
    assert_eq!(j["md5"].as_str().unwrap().len(), 32);
    assert!(j["sha256"].as_str().unwrap().len() == 64);

    // List root (recursive) sees the new object; .ostore stays hidden.
    let resp = f.app.clone().oneshot(req("GET", "/api/list?recursive=1")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    let entries = j["entries"].as_array().unwrap();
    let paths: Vec<&str> = entries.iter().map(|e| e["path"].as_str().unwrap()).collect();
    assert!(paths.contains(&"a"));
    assert!(paths.contains(&"a/b"));
    assert!(paths.contains(&"a/b/hello.txt"));
    assert!(!paths.iter().any(|p| p.contains(".ostore")));
    // Directories sort before files within a directory.
    let names: Vec<&str> = entries.iter().map(|e| e["name"].as_str().unwrap()).collect();
    let mut sorted_names = names.clone();
    sorted_names.sort_unstable();
    assert_eq!(names, sorted_names, "entries not grouped/sorted as expected");

    // Stat.
    let resp = f.app.clone().oneshot(req("GET", "/api/stat?path=a/b/hello.txt")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    assert_eq!(j["type"], "file");
    assert_eq!(j["size"], data.len() as u64);

    // Download full.
    let resp = f.app.clone().oneshot(req("GET", "/api/files/a/b/hello.txt")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["accept-ranges"], "bytes");
    assert_eq!(
        resp.headers()["content-type"],
        "text/plain; charset=utf-8",
        "mime_guess should detect .txt with utf-8 charset"
    );
    assert_eq!(body_bytes(resp).await, &data[..]);

    // Download with range.
    let r = Request::builder()
        .uri("/api/files/a/b/hello.txt")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::RANGE, "bytes=6-12")
        .body(Body::empty())
        .unwrap();
    let resp = f.app.clone().oneshot(r).await.unwrap();
    assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        resp.headers()["content-range"].to_str().unwrap(),
        format!("bytes 6-12/{}", data.len())
    );
    assert_eq!(body_bytes(resp).await, &data[6..=12]);

    // Suffix range.
    let r = Request::builder()
        .uri("/api/files/a/b/hello.txt")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::RANGE, "bytes=-5")
        .body(Body::empty())
        .unwrap();
    let resp = f.app.clone().oneshot(r).await.unwrap();
    assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(body_bytes(resp).await, &data[data.len() - 5..]);

    // Unsatisfiable range → 416 with Content-Range: bytes */size.
    let r = Request::builder()
        .uri("/api/files/a/b/hello.txt")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::RANGE, "bytes=9999-10000")
        .body(Body::empty())
        .unwrap();
    let resp = f.app.clone().oneshot(r).await.unwrap();
    assert_eq!(resp.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        resp.headers()["content-range"].to_str().unwrap(),
        format!("bytes */{}", data.len())
    );

    // Move.
    let resp = f
        .app
        .clone()
        .oneshot(req_json("POST", "/api/move", json!({"from": "a/b/hello.txt", "to": "x/y/bye.txt"})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = f.app.clone().oneshot(req("GET", "/api/stat?path=a/b/hello.txt")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let resp = f.app.clone().oneshot(req("GET", "/api/stat?path=x/y/bye.txt")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Mkdir (idempotent).
    for _ in 0..2 {
        let resp = f
            .app
            .clone()
            .oneshot(req_json("POST", "/api/mkdir", json!({"path": "d/e/f"})))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
    let resp = f.app.clone().oneshot(req("GET", "/api/stat?path=d/e/f")).await.unwrap();
    let j = body_json(resp).await;
    assert_eq!(j["type"], "dir");

    // Delete file.
    let resp = f.app.clone().oneshot(req("DELETE", "/api/files/x/y/bye.txt")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = f.app.clone().oneshot(req("GET", "/api/stat?path=x/y/bye.txt")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Delete non-empty dir without recursive → 409, with recursive → OK.
    let resp = f.app.clone().oneshot(req("DELETE", "/api/files/d")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let resp = f.app.clone().oneshot(req("DELETE", "/api/files/d?recursive=1")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Delete missing → 404.
    let resp = f.app.clone().oneshot(req("DELETE", "/api/files/nope.txt")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let j = body_json(resp).await;
    assert_eq!(j["code"], "NOT_FOUND");
}

#[tokio::test]
async fn overwrite_publishes_updated_event() {
    let f = fixture();
    put_file(&f.app, "f.bin", b"v1").await;
    put_file(&f.app, "f.bin", b"v2-longer").await;
    let resp = f.app.clone().oneshot(req("GET", "/api/files/f.bin")).await.unwrap();
    assert_eq!(&body_bytes(resp).await[..], &b"v2-longer"[..]);
    let events = f.state.events.snapshot();
    let kinds: Vec<&str> = events.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(kinds, vec!["object.created", "object.updated"]);
}

#[tokio::test]
async fn put_publishes_created_event_in_ring_buffer() {
    let f = fixture();
    put_file(&f.app, "dir/new.txt", b"data").await;
    let events = f.state.events.snapshot();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "object.created");
    assert_eq!(events[0].path, "dir/new.txt");
    assert_eq!(events[0].size, Some(4));
}

#[tokio::test]
async fn move_publishes_from_and_to() {
    let f = fixture();
    put_file(&f.app, "m.txt", b"x").await;
    f.app
        .clone()
        .oneshot(req_json("POST", "/api/move", json!({"from": "m.txt", "to": "m2.txt"})))
        .await
        .unwrap();
    let events = f.state.events.snapshot();
    let mv = events.iter().find(|e| e.kind == "object.moved").expect("moved event");
    assert_eq!(mv.from.as_deref(), Some("m.txt"));
    assert_eq!(mv.path, "m2.txt");
}

#[tokio::test]
async fn path_traversal_is_rejected() {
    let f = fixture();
    for uri in [
        "/api/files/../evil.txt",
        "/api/files/..%2Fevil.txt",
        "/api/files/a/..%2F..%2Fevil.txt",
        "/api/files/%2e%2e/evil.txt",
    ] {
        let resp = put_file(&f.app, &uri["/api/files/".len()..], b"x").await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "uri {uri}");
        let j = body_json(resp).await;
        assert_eq!(j["code"], "BAD_PATH");
    }
    // Nothing escaped onto the real filesystem outside the root.
    assert!(!f._root.path().parent().unwrap().join("evil.txt").exists());
}

#[tokio::test]
async fn auth_required_and_query_token_works() {
    let f = fixture();
    put_file(&f.app, "secret.txt", b"s").await;

    // Missing token → 401.
    let r = Request::builder().uri("/api/list").body(Body::empty()).unwrap();
    let resp = f.app.clone().oneshot(r).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let j = body_json(resp).await;
    assert_eq!(j["code"], "UNAUTHORIZED");

    // Wrong token → 401.
    let r = Request::builder()
        .uri("/api/list")
        .header(header::AUTHORIZATION, "Bearer wrong")
        .body(Body::empty())
        .unwrap();
    let resp = f.app.clone().oneshot(r).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // ?token= query param works (for <video src> / EventSource).
    let resp = f.app.clone().oneshot(
        Request::builder()
            .uri(format!("/api/files/secret.txt?token={TOKEN}"))
            .body(Body::empty())
            .unwrap(),
    ).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(&body_bytes(resp).await[..], &b"s"[..]);

    // /healthz never requires auth.
    let resp = f.app.clone().oneshot(
        Request::builder().uri("/healthz").body(Body::empty()).unwrap(),
    ).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn multipart_upload_sanitizes_filenames() {
    let f = fixture();
    let boundary = "X-BOUNDARY";
    let body = format!(
        "--{b}\r\nContent-Disposition: form-data; name=\"file1\"; filename=\"hello.txt\"\r\nContent-Type: text/plain\r\n\r\nfirst\r\n\
         --{b}\r\nContent-Disposition: form-data; name=\"file2\"; filename=\"../evil.txt\"\r\nContent-Type: text/plain\r\n\r\nsecond\r\n\
         --{b}--\r\n",
        b = boundary
    );
    let r = Request::builder()
        .method("POST")
        .uri("/api/upload?path=docs")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={boundary}"))
        .body(Body::from(body))
        .unwrap();
    let resp = f.app.clone().oneshot(r).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    let uploaded = j["uploaded"].as_array().unwrap();
    let paths: Vec<&str> = uploaded.iter().map(|u| u["path"].as_str().unwrap()).collect();
    assert_eq!(paths, vec!["docs/hello.txt", "docs/evil.txt"]);

    let resp = f.app.clone().oneshot(req("GET", "/api/files/docs/hello.txt")).await.unwrap();
    assert_eq!(&body_bytes(resp).await[..], &b"first"[..]);
    let resp = f.app.clone().oneshot(req("GET", "/api/files/docs/evil.txt")).await.unwrap();
    assert_eq!(&body_bytes(resp).await[..], &b"second"[..]);
    // The traversal attempt did not escape the target dir.
    assert!(!f._root.path().join("evil.txt").exists());
}

#[tokio::test]
async fn multipart_accepts_any_field_name() {
    // The xstream frontend appends parts under the field name "files"; any
    // field name must work, and plain (filename-less) fields are skipped.
    let f = fixture();
    let boundary = "B2";
    let body = format!(
        "--{b}\r\nContent-Disposition: form-data; name=\"files\"; filename=\"one.bin\"\r\nContent-Type: application/octet-stream\r\n\r\nAAA\r\n\
         --{b}\r\nContent-Disposition: form-data; name=\"files\"; filename=\"two.bin\"\r\nContent-Type: application/octet-stream\r\n\r\nBBB\r\n\
         --{b}\r\nContent-Disposition: form-data; name=\"comment\"\r\n\r\nnot a file\r\n\
         --{b}--\r\n",
        b = boundary
    );
    let r = Request::builder()
        .method("POST")
        .uri("/api/upload?path=up")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={boundary}"))
        .body(Body::from(body))
        .unwrap();
    let resp = f.app.clone().oneshot(r).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    let uploaded = j["uploaded"].as_array().unwrap();
    let paths: Vec<&str> = uploaded.iter().map(|u| u["path"].as_str().unwrap()).collect();
    assert_eq!(paths, vec!["up/one.bin", "up/two.bin"]);
    let resp = f.app.clone().oneshot(req("GET", "/api/files/up/two.bin")).await.unwrap();
    assert_eq!(&body_bytes(resp).await[..], &b"BBB"[..]);
}

#[tokio::test]
async fn webhooks_crud() {
    let f = fixture();
    // Create.
    let resp = f
        .app
        .clone()
        .oneshot(req_json("POST", "/api/webhooks", json!({"url": "http://127.0.0.1:9/hook", "events": ["object.created"]})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    let id = j["id"].as_str().unwrap().to_string();
    assert_eq!(j["url"], "http://127.0.0.1:9/hook");

    // Bad URL → 400.
    let resp = f
        .app
        .clone()
        .oneshot(req_json("POST", "/api/webhooks", json!({"url": "ftp://nope"})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // List.
    let resp = f.app.clone().oneshot(req("GET", "/api/webhooks")).await.unwrap();
    let j = body_json(resp).await;
    assert_eq!(j["webhooks"].as_array().unwrap().len(), 1);

    // Registration is persisted under .ostore.
    let persisted = f._root.path().join(".ostore").join("webhooks.json");
    assert!(persisted.exists());
    let on_disk: Value = serde_json::from_str(&std::fs::read_to_string(persisted).unwrap()).unwrap();
    assert_eq!(on_disk.as_array().unwrap()[0]["id"], id);

    // Delete.
    let resp = f.app.clone().oneshot(req("DELETE", &format!("/api/webhooks/{id}"))).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = f.app.clone().oneshot(req("GET", "/api/webhooks")).await.unwrap();
    let j = body_json(resp).await;
    assert_eq!(j["webhooks"].as_array().unwrap().len(), 0);

    // Delete again → 404.
    let resp = f.app.clone().oneshot(req("DELETE", &format!("/api/webhooks/{id}"))).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn sse_replays_recent_events() {
    let f = fixture();
    put_file(&f.app, "watched.bin", b"payload").await;

    let resp = f
        .app
        .clone()
        .oneshot(req("GET", "/api/events"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Read a bounded amount of the body stream with a timeout; the replayed
    // object.created frame must appear.
    let mut body = resp.into_body();
    let mut acc = String::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while !acc.contains("object.created") {
        let frame = tokio::time::timeout_at(deadline, body.frame())
            .await
            .expect("timed out waiting for replay frame")
            .expect("stream ended before replay")
            .expect("frame error");
        if let Some(data) = frame.data_ref() {
            acc.push_str(&String::from_utf8_lossy(data));
        }
        assert!(acc.len() < 64 * 1024, "replay frame never arrived");
    }
    assert!(acc.contains("event: object.created"));
    assert!(acc.contains("\"path\":\"watched.bin\""));
}

#[tokio::test]
async fn move_refuses_to_overwrite_nonempty_dir() {
    let f = fixture();
    put_file(&f.app, "src/a.txt", b"a").await;
    put_file(&f.app, "dst/b.txt", b"b").await;
    let resp = f
        .app
        .clone()
        .oneshot(req_json("POST", "/api/move", json!({"from": "src", "to": "dst"})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let j = body_json(resp).await;
    assert_eq!(j["code"], "DIR_NOT_EMPTY");
}

/// Read SSE frames until `pred` matches the accumulated text (5s cap).
async fn read_sse_until(resp: axum::response::Response, pred: impl Fn(&str) -> bool) -> String {
    let mut body = resp.into_body();
    let mut acc = String::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while !pred(&acc) {
        let frame = tokio::time::timeout_at(deadline, body.frame())
            .await
            .expect("timed out waiting for SSE frame")
            .expect("stream ended")
            .expect("frame error");
        if let Some(data) = frame.data_ref() {
            acc.push_str(&String::from_utf8_lossy(data));
        }
    }
    acc
}

#[tokio::test]
async fn multipart_accepts_bodies_over_2mb() {
    let f = fixture();
    let boundary = "X-BOUNDARY";
    let payload = vec![b'v'; 3 * 1024 * 1024];
    let mut body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"files\"; filename=\"big.mp4\"\r\nContent-Type: video/mp4\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(&payload);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let r = Request::builder()
        .method("POST")
        .uri("/api/upload?path=v")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={boundary}"))
        .body(Body::from(body))
        .unwrap();
    let resp = f.app.clone().oneshot(r).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    assert_eq!(j["uploaded"][0]["size"], payload.len());
    // No temp file left behind after commit.
    let names: Vec<String> = std::fs::read_dir(f._root.path().join("v"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["big.mp4".to_string()]);
}

#[tokio::test]
async fn events_carry_ids_and_type() {
    let f = fixture();
    put_file(&f.app, "d/a.bin", b"a").await;
    f.app.clone().oneshot(req_json("POST", "/api/mkdir", json!({"path": "e"}))).await.unwrap();
    let evs = f.state.events.snapshot();
    assert_eq!(evs.len(), 2);
    assert!(evs[0].id < evs[1].id);
    assert_eq!(evs[0].entry_type, "file");
    assert_eq!(evs[1].entry_type, "dir");
}

#[tokio::test]
async fn sse_resumes_after_cursor() {
    let f = fixture();
    put_file(&f.app, "one.bin", b"1").await;
    put_file(&f.app, "two.bin", b"2").await;
    let first = f.state.events.snapshot()[0].id;

    let resp = f.app.clone().oneshot(req("GET", &format!("/api/events?since={first}"))).await.unwrap();
    let acc = read_sse_until(resp, |a| a.contains("two.bin")).await;
    assert!(!acc.contains("one.bin"), "event before the cursor was replayed");

    // Browser reconnect path: Last-Event-ID header.
    let r = Request::builder()
        .uri("/api/events")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header("Last-Event-ID", first.to_string())
        .body(Body::empty())
        .unwrap();
    let acc = read_sse_until(f.app.clone().oneshot(r).await.unwrap(), |a| a.contains("two.bin")).await;
    assert!(!acc.contains("one.bin"));
    assert!(acc.contains(&format!("id: {}", first + 1)));
}

#[tokio::test]
async fn sse_stale_cursor_sends_reset() {
    let f = fixture();
    put_file(&f.app, "x.bin", b"x").await;
    let resp = f.app.clone().oneshot(req("GET", "/api/events?since=5")).await.unwrap();
    let acc = read_sse_until(resp, |a| a.contains("stream.reset")).await;
    assert!(!acc.contains("x.bin"));
}

#[tokio::test]
async fn sse_ends_on_shutdown() {
    let f = fixture();
    let resp = f.app.clone().oneshot(req("GET", "/api/events?replay=0")).await.unwrap();
    f.state.shutdown.cancel();
    let collected = tokio::time::timeout(std::time::Duration::from_secs(5), resp.into_body().collect()).await;
    assert!(collected.is_ok(), "SSE stream did not end after shutdown");
}

#[tokio::test]
async fn download_etag_revalidates() {
    let f = fixture();
    put_file(&f.app, "c.bin", b"cached").await;
    let resp = f.app.clone().oneshot(req("GET", "/api/files/c.bin")).await.unwrap();
    let etag = resp.headers()[header::ETAG].to_str().unwrap().to_string();
    let r = Request::builder()
        .uri("/api/files/c.bin")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::IF_NONE_MATCH, &etag)
        .body(Body::empty())
        .unwrap();
    let resp = f.app.clone().oneshot(r).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
}

#[tokio::test]
async fn metrics_exposition() {
    let f = fixture();
    put_file(&f.app, "m.bin", b"12345").await;
    let resp = f.app.clone().oneshot(req("GET", "/api/files/m.bin")).await.unwrap();
    body_bytes(resp).await;
    let resp = f.app.clone().oneshot(Request::builder().uri("/api/metrics").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    let resp = f.app.clone().oneshot(req("GET", "/api/metrics")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let text = String::from_utf8(body_bytes(resp).await.to_vec()).unwrap();
    assert!(text.contains("ostore_upload_bytes_total 5"), "{text}");
    assert!(text.contains("ostore_download_bytes_total 5"));
    assert!(text.contains("ostore_objects_written_total 1"));
    assert!(text.contains("ostore_events_published_total{kind=\"object.created\"} 1"));
    assert!(text.contains("route=\"/api/files/{*path}\",method=\"PUT\",status=\"200\""), "{text}");
    assert!(text.contains("route=\"/api/metrics\",method=\"GET\",status=\"401\""));
    assert!(text.contains("ostore_root_disk_available_bytes"));
    assert!(text.contains("ostore_sync_in_progress"));
    assert!(text.contains("ostore_checksum_cache_requests_total{result=\"hit\"}"));
    assert!(text.contains("ostore_checksum_cache_requests_total{result=\"miss\"}"));
    assert!(text.contains("ostore_sync_phase_duration_seconds{phase=\"local_scan\"}"));
}

#[tokio::test]
async fn metrics_summary_json() {
    let f = fixture();
    put_file(&f.app, "summary_test.bin", b"hello world metrics").await;
    let resp = f.app.clone().oneshot(req("GET", "/api/metrics/summary")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = body_bytes(resp).await;
    let val: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(val["status"], "healthy");
    assert!(val["uptime_seconds"].as_u64().is_some());
    assert_eq!(val["version"], "0.1.0");
    assert!(val["system"]["host_cpu_pct"].as_f64().is_some());
    assert!(val["system"]["disk_total_bytes"].as_u64().is_some());
    assert!(val["traffic"]["objects_written_total"].as_u64().unwrap() >= 1);
    assert!(val["checksum_cache"]["hit_ratio_pct"].as_f64().is_some());
}

#[test]
fn sweep_removes_stale_tmp_files() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("a/b")).unwrap();
    std::fs::write(root.path().join("a/b/v.mp4.ostore-tmp-1-0"), b"x").unwrap();
    std::fs::write(root.path().join("a/keep.mp4"), b"x").unwrap();
    assert_eq!(ostore::sweep_stale_tmp(root.path()), 1);
    assert!(root.path().join("a/keep.mp4").exists());
}

fn png_bytes(w: u32, h: u32) -> Vec<u8> {
    let img = image::RgbaImage::from_fn(w, h, |x, _| image::Rgba([(x % 255) as u8, 80, 160, if x < w / 2 { 255 } else { 0 }]));
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

#[tokio::test]
async fn thumbnail_fits_box_and_caches() {
    let f = fixture();
    put_file(&f.app, "pics/wide.png", &png_bytes(400, 200)).await;

    let resp = f.app.clone().oneshot(req("GET", "/api/thumb/pics/wide.png?w=100")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CONTENT_TYPE], "image/jpeg");
    let etag = resp.headers()[header::ETAG].to_str().unwrap().to_string();
    let bytes = body_bytes(resp).await;
    let thumb = image::load_from_memory(&bytes).unwrap();
    // w=100 snaps to 128; 2:1 aspect preserved, never cropped.
    assert_eq!((thumb.width(), thumb.height()), (128, 64));

    let resp = f.app.clone().oneshot(req("GET", "/api/thumb/pics/wide.png?w=128")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(f.state.metrics.thumbs_hit.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert_eq!(f.state.metrics.thumbs_generated.load(std::sync::atomic::Ordering::Relaxed), 1);

    let r = Request::builder()
        .uri("/api/thumb/pics/wide.png?w=128")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::IF_NONE_MATCH, &etag)
        .body(Body::empty())
        .unwrap();
    assert_eq!(f.app.clone().oneshot(r).await.unwrap().status(), StatusCode::NOT_MODIFIED);

    // Cache lives in the hidden meta dir, never in listings.
    let resp = f.app.clone().oneshot(req("GET", "/api/list?recursive=1")).await.unwrap();
    let j = body_json(resp).await;
    assert!(j["entries"].as_array().unwrap().iter().all(|e| !e["path"].as_str().unwrap().contains("thumbs")));
}

#[tokio::test]
async fn thumbnail_rejects_non_images() {
    let f = fixture();
    put_file(&f.app, "notes.txt", b"hello").await;
    let resp = f.app.clone().oneshot(req("GET", "/api/thumb/notes.txt")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    put_file(&f.app, "fake.jpg", b"not really a jpeg").await;
    let resp = f.app.clone().oneshot(req("GET", "/api/thumb/fake.jpg")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn ui_serves_html_at_root_and_ostore() {
    let f = fixture();
    let resp = f.app.clone().oneshot(Request::builder().uri("/").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = body_bytes(resp).await;
    let html = String::from_utf8_lossy(&bytes);
    assert!(html.contains("ostore"));
    assert!(html.contains("Distributed Object Storage"));
    assert!(html.contains("getFileCategory"));
    assert!(html.contains("CADDYFILE"));
    assert!(html.contains("mediaDownloadBtn"));

    let resp_ostore = f.app.clone().oneshot(Request::builder().uri("/ostore").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(resp_ostore.status(), StatusCode::OK);

    let resp_ostore_slash = f.app.clone().oneshot(Request::builder().uri("/ostore/").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(resp_ostore_slash.status(), StatusCode::OK);
}

#[tokio::test]
async fn cluster_nodes_endpoint_standalone() {
    let f = fixture();
    let resp = f.app.clone().oneshot(req("GET", "/api/cluster/nodes")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    let nodes = j["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0]["is_local"], true);
    assert_eq!(nodes[0]["healthy"], true);
}

#[tokio::test]
async fn cluster_topology_endpoint_standalone() {
    let f = fixture();
    let resp = f.app.clone().oneshot(req("GET", "/api/cluster/topology")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    assert!(j["control_plane"].is_object());
    assert_eq!(j["control_plane"]["id"], "local");
}

#[tokio::test]
async fn cluster_file_status_endpoint_standalone() {
    let f = fixture();
    put_file(&f.app, "doc.txt", b"ostore replica test").await;
    let resp = f.app.clone().oneshot(req("GET", "/api/cluster/file-status?path=doc.txt")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    assert_eq!(j["fully_synced"], true);
    assert_eq!(j["main"]["exists"], true);
    assert!(j["metrics"]["total_ms"].is_number());
}

#[tokio::test]
async fn utf8_multilingual_content_type_preserved() {
    let f = fixture();
    let utf8_text = "Distributed storage UTF-8 test — International Characters: café, naïve, résumé, Straße, fête, smörgåsbord 2026";
    put_file(&f.app, "utf8.txt", utf8_text.as_bytes()).await;
    let resp = f.app.clone().oneshot(req("GET", "/api/files/utf8.txt")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let ct = resp.headers()[header::CONTENT_TYPE].to_str().unwrap();
    assert!(ct.contains("charset=utf-8"));
    let bytes = body_bytes(resp).await;
    let s = String::from_utf8(bytes.to_vec()).unwrap();
    assert_eq!(s, utf8_text);
}

#[tokio::test]
async fn directory_shows_aggregated_size_and_pagination() {
    let f = fixture();
    put_file(&f.app, "folder/file1.bin", &[1u8; 100]).await;
    put_file(&f.app, "folder/file2.bin", &[2u8; 250]).await;

    // Check directory size in list
    let resp = f.app.clone().oneshot(req("GET", "/api/list")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    let entries = j["entries"].as_array().unwrap();
    let folder_entry = entries.iter().find(|e| e["name"] == "folder").unwrap();
    assert_eq!(folder_entry["type"], "dir");
    assert_eq!(folder_entry["size"], 350); // Aggregated 100 + 250 bytes
    assert_eq!(folder_entry["item_count"], 2); // Aggregated total items count

    // Check pagination
    let resp_page = f.app.clone().oneshot(req("GET", "/api/list?path=folder&limit=1&offset=0")).await.unwrap();
    assert_eq!(resp_page.status(), StatusCode::OK);
    let j_page = body_json(resp_page).await;
    assert_eq!(j_page["total_count"], 2);
    assert_eq!(j_page["total_bytes"], 350);
    assert_eq!(j_page["has_more"], true);
    assert_eq!(j_page["entries"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn download_directory_archive_tar_streaming() {
    let f = fixture();
    put_file(&f.app, "archive_test/sub/f1.txt", b"hello tar archive").await;
    let resp = f.app.clone().oneshot(req("GET", "/api/archive?path=archive_test")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CONTENT_TYPE], "application/x-tar");
    let bytes = body_bytes(resp).await;
    assert!(bytes.len() > 512);
    // Posix ustar header magic check
    let s = String::from_utf8_lossy(&bytes[..512]);
    assert!(s.contains("ustar") || bytes.windows(5).any(|w| w == b"ustar"));
}

#[tokio::test]
async fn totp_authenticator_login_and_session_access() {
    let f = fixture();

    // 1. Unauthenticated request to /api/list without token should yield 401
    let unauth_req = Request::builder().uri("/api/list").body(Body::empty()).unwrap();
    let resp = f.app.clone().oneshot(unauth_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // 2. Query /api/auth/setup to get secret
    let setup_req = Request::builder().uri("/api/auth/setup").body(Body::empty()).unwrap();
    let resp = f.app.clone().oneshot(setup_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    assert!(j["secret"].as_str().is_some());
    assert!(j["otpauth_uri"].as_str().unwrap().starts_with("otpauth://totp/"));

    // 3. Compute valid current OTP using the state's secret
    let duration = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    let step = duration.as_secs() / 30;
    let secret_bytes = ostore::auth_otp::base32_decode(f.state.totp.get_secret_base32()).unwrap();
    use hmac::{Hmac, Mac};
    use sha1::Sha1;
    let mut mac = Hmac::<Sha1>::new_from_slice(&secret_bytes).unwrap();
    mac.update(&step.to_be_bytes());
    let h = mac.finalize().into_bytes();
    let offset = (h[19] & 0x0f) as usize;
    let code_u32 = (((h[offset] & 0x7f) as u32) << 24)
        | ((h[offset + 1] as u32) << 16)
        | ((h[offset + 2] as u32) << 8)
        | (h[offset + 3] as u32);
    let valid_otp = format!("{:06}", code_u32 % 1_000_000);

    // 4. Try invalid code -> 401
    let bad_login = Request::builder()
        .method("POST")
        .uri("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"code":"000000"}"#))
        .unwrap();
    let resp = f.app.clone().oneshot(bad_login).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // 5. Submit valid code -> 200 and receive session
    let good_login = Request::builder()
        .method("POST")
        .uri("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(format!(r#"{{"code":"{valid_otp}"}}"#)))
        .unwrap();
    let resp = f.app.clone().oneshot(good_login).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let set_cookie = resp.headers().get(header::SET_COOKIE).unwrap().to_str().unwrap().to_string();
    assert!(set_cookie.contains("ostore_sess="));
    let j = body_json(resp).await;
    let sess_token = j["token"].as_str().unwrap().to_string();
    assert!(sess_token.starts_with("sess_"));

    // 6. Access protected API using session token Bearer
    let sess_req = Request::builder()
        .uri("/api/list")
        .header(header::AUTHORIZATION, format!("Bearer {sess_token}"))
        .body(Body::empty())
        .unwrap();
    let resp = f.app.clone().oneshot(sess_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // 7. Test /api/auth/verify endpoint
    let unauth_verify = Request::builder().uri("/api/auth/verify").body(Body::empty()).unwrap();
    let resp = f.app.clone().oneshot(unauth_verify).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    assert_eq!(j["authenticated"], false);

    let auth_verify = Request::builder()
        .uri("/api/auth/verify")
        .header(header::AUTHORIZATION, format!("Bearer {sess_token}"))
        .body(Body::empty())
        .unwrap();
    let resp = f.app.clone().oneshot(auth_verify).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    assert_eq!(j["authenticated"], true);

    // 8. Test session persistence across AppState restart
    let reopened_state = ostore::AppState::new(f.state.root.clone(), TOKEN.to_string()).unwrap();
    assert!(reopened_state.sessions.verify_session(&sess_token).await);
}

#[tokio::test]
async fn ostore_prefix_routes_api() {
    let f = fixture();
    put_file(&f.app, "doc.txt", b"ostore path test").await;
    let resp = f.app.clone().oneshot(req("GET", "/ostore/api/list")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    assert_eq!(j["entries"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn caddyfile_and_timestamped_backup_content_type() {
    let f = fixture();
    let caddy_data = b":8080 {\n  respond \"hello\"\n}\n";
    put_file(&f.app, "backups/caddy/Caddyfile.20261102-214513", caddy_data).await;
    put_file(&f.app, "Caddyfile", caddy_data).await;

    let resp = f
        .app
        .clone()
        .oneshot(req("GET", "/api/files/backups/caddy/Caddyfile.20261102-214513"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["content-type"], "text/plain; charset=utf-8");
    assert_eq!(
        resp.headers()["content-disposition"],
        "inline; filename=\"Caddyfile.20261102-214513\"; filename*=UTF-8''Caddyfile.20261102-214513"
    );

    let resp_dl = f
        .app
        .clone()
        .oneshot(req("GET", "/api/files/backups/caddy/Caddyfile.20261102-214513?download=1"))
        .await
        .unwrap();
    assert_eq!(resp_dl.status(), StatusCode::OK);
    assert_eq!(
        resp_dl.headers()["content-disposition"],
        "attachment; filename=\"Caddyfile.20261102-214513\"; filename*=UTF-8''Caddyfile.20261102-214513"
    );

    let resp = f
        .app
        .clone()
        .oneshot(req("GET", "/api/files/Caddyfile"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["content-type"], "text/plain; charset=utf-8");
    assert_eq!(
        resp.headers()["content-disposition"],
        "inline; filename=\"Caddyfile\"; filename*=UTF-8''Caddyfile"
    );
}

#[tokio::test]
async fn cluster_sync_status_and_dir_status_standalone() {
    let f = fixture();
    put_file(&f.app, "doc.txt", b"hello").await;

    let resp = f
        .app
        .clone()
        .oneshot(req("GET", "/api/cluster/sync-status"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    assert_eq!(v["is_syncing"], false);

    let resp = f
        .app
        .clone()
        .oneshot(req("GET", "/api/cluster/dir-status?prefix="))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    assert_eq!(v["prefix"], "");
}


// ---------------------------------------------------------------------------
// GET /api/events?prefix= — server-side prefix filter
// ---------------------------------------------------------------------------

/// Assert no SSE body frame arrives within `ms` (the stream stays open).
async fn assert_no_sse_frame(body: &mut Body, ms: u64) {
    let r = tokio::time::timeout(std::time::Duration::from_millis(ms), body.frame()).await;
    if let Ok(Some(Ok(frame))) = &r {
        panic!("unexpected SSE frame: {:?}", frame.data_ref().map(|d| String::from_utf8_lossy(d).into_owned()));
    }
    assert!(r.is_err(), "SSE stream ended or errored: {r:?}");
}

/// Read SSE frames from a body until `pred` matches the accumulated text (5s cap).
async fn read_body_until(body: &mut Body, acc: &mut String, pred: impl Fn(&str) -> bool) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while !pred(acc) {
        let frame = tokio::time::timeout_at(deadline, body.frame())
            .await
            .expect("timed out waiting for SSE frame")
            .expect("stream ended")
            .expect("frame error");
        if let Some(data) = frame.data_ref() {
            acc.push_str(&String::from_utf8_lossy(data));
        }
    }
}

#[tokio::test]
async fn sse_prefix_filters_replay() {
    let f = fixture();
    put_file(&f.app, "clip/v1/a.json", b"a").await;
    put_file(&f.app, "videos/big.mp4", b"v").await;
    put_file(&f.app, "clip/v1/b.json", b"b").await;

    let resp = f.app.clone().oneshot(req("GET", "/api/events?prefix=clip/v1/")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let acc = read_sse_until(resp, |a| a.contains("clip/v1/b.json")).await;
    assert!(acc.contains("clip/v1/a.json"));
    assert!(!acc.contains("videos/big.mp4"), "non-matching event replayed: {acc}");
    assert_eq!(acc.matches("event: object.created").count(), 2, "{acc}");

    // replay=N counts matching events: the newest matching one only.
    let resp = f.app.clone().oneshot(req("GET", "/api/events?prefix=clip/v1/&replay=1")).await.unwrap();
    let mut body = resp.into_body();
    let mut acc = String::new();
    read_body_until(&mut body, &mut acc, |a| a.contains("clip/v1/b.json")).await;
    assert!(!acc.contains("clip/v1/a.json") && !acc.contains("videos/"), "{acc}");
    assert_no_sse_frame(&mut body, 200).await;
}

#[tokio::test]
async fn sse_prefix_filters_live_stream() {
    let f = fixture();
    let resp = f.app.clone().oneshot(req("GET", "/api/events?prefix=clip/v1/&replay=0")).await.unwrap();
    let mut body = resp.into_body();
    put_file(&f.app, "videos/live.mp4", b"x").await;
    put_file(&f.app, "clip/v10/near-miss.json", b"x").await;
    put_file(&f.app, "clip/v1/live.json", b"y").await;
    let mut acc = String::new();
    read_body_until(&mut body, &mut acc, |a| a.contains("clip/v1/live.json")).await;
    assert!(!acc.contains("videos/live.mp4"), "{acc}");
    assert!(!acc.contains("near-miss"), "{acc}");
    assert_eq!(acc.matches("event: ").count(), 1, "{acc}");
    assert_eq!(f.state.metrics.sse_filtered.load(std::sync::atomic::Ordering::Relaxed), 2);
}

#[tokio::test]
async fn sse_prefix_matching_nothing_writes_nothing() {
    let f = fixture();
    put_file(&f.app, "a/1.bin", b"1").await;
    put_file(&f.app, "b/2.bin", b"2").await;
    let resp = f.app.clone().oneshot(req("GET", "/api/events?prefix=nothing/here/")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mut body = resp.into_body();
    // Nothing replayed (ring has 2 events, none match) ...
    assert_no_sse_frame(&mut body, 300).await;
    // ... and nothing live either.
    put_file(&f.app, "a/3.bin", b"3").await;
    f.app.clone().oneshot(req_json("POST", "/api/mkdir", json!({"path": "c/d"}))).await.unwrap();
    assert_no_sse_frame(&mut body, 300).await;
}

#[tokio::test]
async fn sse_prefix_matches_moved_by_from_and_mkdir_by_path() {
    let f = fixture();
    put_file(&f.app, "clip/v1/m.json", b"m").await;
    let resp = f.app.clone().oneshot(req("GET", "/api/events?prefix=clip/v1/&replay=0")).await.unwrap();
    let mut body = resp.into_body();

    // Move out of the prefix: `path` no longer matches, `from` does.
    let r = f
        .app
        .clone()
        .oneshot(req_json("POST", "/api/move", json!({"from": "clip/v1/m.json", "to": "trash/m.json"})))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    // A move entirely outside the prefix is filtered.
    put_file(&f.app, "tmp/x", b"x").await;
    f.app.clone().oneshot(req_json("POST", "/api/move", json!({"from": "tmp/x", "to": "tmp/y"}))).await.unwrap();
    // mkdir matches on path.
    f.app.clone().oneshot(req_json("POST", "/api/mkdir", json!({"path": "clip/v1/sub"}))).await.unwrap();

    let mut acc = String::new();
    read_body_until(&mut body, &mut acc, |a| a.contains("event: object.mkdir")).await;
    assert!(acc.contains("event: object.moved"), "{acc}");
    assert!(acc.contains("\"path\":\"trash/m.json\""), "{acc}");
    assert!(acc.contains("\"from\":\"clip/v1/m.json\""), "{acc}");
    assert!(acc.contains("\"path\":\"clip/v1/sub\""), "{acc}");
    assert!(!acc.contains("tmp/"), "{acc}");
    assert_eq!(acc.matches("event: ").count(), 2, "{acc}");
}

#[tokio::test]
async fn sse_prefix_keeps_global_cursor_semantics() {
    let f = fixture();
    put_file(&f.app, "k/1", b"1").await;
    put_file(&f.app, "o/1", b"1").await;
    put_file(&f.app, "k/2", b"2").await;
    let evs = f.state.events.snapshot();
    let (k1, o1) = (evs[0].id, evs[1].id);

    // since=<non-matching id> is a valid cursor: replay matching events after it.
    let resp = f.app.clone().oneshot(req("GET", &format!("/api/events?prefix=k/&since={o1}"))).await.unwrap();
    let mut body = resp.into_body();
    let mut acc = String::new();
    read_body_until(&mut body, &mut acc, |a| a.contains("\"path\":\"k/2\"")).await;
    assert!(!acc.contains("\"path\":\"k/1\""), "{acc}");

    // Last-Event-ID works the same with a filter.
    let r = Request::builder()
        .uri("/api/events?prefix=k/")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header("Last-Event-ID", k1.to_string())
        .body(Body::empty())
        .unwrap();
    let acc = read_sse_until(f.app.clone().oneshot(r).await.unwrap(), |a| a.contains("\"path\":\"k/2\"")).await;
    assert!(!acc.contains("\"path\":\"k/1\"") && !acc.contains("o/1"), "{acc}");

    // Stale and future cursors reset, judged against the unfiltered ring.
    let resp = f.app.clone().oneshot(req("GET", "/api/events?prefix=k/&since=5")).await.unwrap();
    let acc = read_sse_until(resp, |a| a.contains("stream.reset")).await;
    assert!(!acc.contains("k/2"));
    let future = f.state.events.last_id() + 10;
    let resp = f.app.clone().oneshot(req("GET", &format!("/api/events?prefix=k/&since={future}"))).await.unwrap();
    read_sse_until(resp, |a| a.contains("stream.reset")).await;

    // A cursor at the newest (non-matching) id replays nothing, no reset.
    put_file(&f.app, "o/2", b"2").await;
    let last = f.state.events.last_id();
    let resp = f.app.clone().oneshot(req("GET", &format!("/api/events?prefix=k/&since={last}"))).await.unwrap();
    let mut body = resp.into_body();
    assert_no_sse_frame(&mut body, 200).await;
}

#[tokio::test]
async fn sse_without_prefix_is_unchanged() {
    let f = fixture();
    put_file(&f.app, "clip/v1/a.json", b"a").await;
    put_file(&f.app, "videos/b.mp4", b"b").await;
    for uri in ["/api/events", "/api/events?prefix="] {
        let resp = f.app.clone().oneshot(req("GET", uri)).await.unwrap();
        let acc = read_sse_until(resp, |a| a.contains("videos/b.mp4")).await;
        assert!(acc.contains("clip/v1/a.json"), "{uri}: {acc}");
    }
    // Live, unfiltered.
    let resp = f.app.clone().oneshot(req("GET", "/api/events?replay=0")).await.unwrap();
    let mut body = resp.into_body();
    put_file(&f.app, "x/1", b"1").await;
    put_file(&f.app, "clip/v1/2", b"2").await;
    let mut acc = String::new();
    read_body_until(&mut body, &mut acc, |a| a.contains("clip/v1/2")).await;
    assert!(acc.contains("\"path\":\"x/1\""), "{acc}");
    assert_eq!(f.state.metrics.sse_filtered.load(std::sync::atomic::Ordering::Relaxed), 0);
}

// ---------------------------------------------------------------------------
// POST /api/batch
// ---------------------------------------------------------------------------

fn b64(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(data)
}

fn md5_hex(data: &[u8]) -> String {
    use md5::Digest;
    hex::encode(md5::Md5::digest(data))
}

fn sha256_hex(data: &[u8]) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(data))
}

async fn post_batch(app: &Router, objects: Value) -> axum::response::Response {
    app.clone().oneshot(req_json("POST", "/api/batch", json!({ "objects": objects }))).await.unwrap()
}

/// Every file under the fixture root (excluding the `.ostore` meta dir).
fn files_on_disk(root: &std::path::Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if e.file_name() == ".ostore" {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p.strip_prefix(root).unwrap().to_string_lossy().into_owned());
            }
        }
    }
    out.sort();
    out
}

#[tokio::test]
async fn batch_writes_objects_events_and_refreshes_cache() {
    let f = fixture();
    let old = b"old contents";
    put_file(&f.app, "cv/trx/exists.json", old).await;
    // Prime the checksum cache with the old content.
    let st = body_json(f.app.clone().oneshot(req("GET", "/api/stat?path=cv/trx/exists.json&checksums=1")).await.unwrap()).await;
    assert_eq!(st["md5"], md5_hex(old));
    let ring_before = f.state.events.snapshot().len();

    let new_obj = br#"{"v":1}"#;
    let upd_obj = br#"{"v":2,"note":"updated"}"#;
    let resp = post_batch(
        &f.app,
        json!([
            {"path": "cv/trx/host-a/0000000000000042.json", "data_b64": b64(new_obj), "content_type": "application/json"},
            {"path": "cv/trx/exists.json", "data_b64": b64(upd_obj)},
        ]),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    assert_eq!(j["failed"], json!([]));
    let w = j["written"].as_array().unwrap();
    assert_eq!(w.len(), 2);
    assert_eq!(w[0]["path"], "cv/trx/host-a/0000000000000042.json");
    assert_eq!(w[0]["size"], new_obj.len());
    assert_eq!(w[0]["md5"], md5_hex(new_obj));
    assert_eq!(w[0]["sha256"], sha256_hex(new_obj));
    assert_eq!(w[0]["created"], true);
    assert_eq!(w[1]["path"], "cv/trx/exists.json");
    assert_eq!(w[1]["md5"], md5_hex(upd_obj));
    assert_eq!(w[1]["sha256"], sha256_hex(upd_obj));
    assert_eq!(w[1]["created"], false);

    // Bytes on disk, no temp files left behind.
    let root = f._root.path();
    assert_eq!(std::fs::read(root.join("cv/trx/host-a/0000000000000042.json")).unwrap(), new_obj);
    assert_eq!(std::fs::read(root.join("cv/trx/exists.json")).unwrap(), upd_obj);
    assert!(files_on_disk(root).iter().all(|p| !p.contains(ostore::TMP_MARKER)));

    // One event per object, in request order, exactly like PUT.
    let evs = f.state.events.snapshot();
    assert_eq!(evs.len(), ring_before + 2);
    let (a, b) = (&evs[ring_before], &evs[ring_before + 1]);
    assert_eq!((a.kind.as_str(), a.path.as_str(), a.size), ("object.created", "cv/trx/host-a/0000000000000042.json", Some(new_obj.len() as u64)));
    assert_eq!((b.kind.as_str(), b.path.as_str(), b.size), ("object.updated", "cv/trx/exists.json", Some(upd_obj.len() as u64)));
    assert!(a.id < b.id);

    // Checksum cache reflects the new content, not the primed old entry.
    let st = body_json(f.app.clone().oneshot(req("GET", "/api/stat?path=cv/trx/exists.json&checksums=1")).await.unwrap()).await;
    assert_eq!(st["md5"], md5_hex(upd_obj));
    assert_eq!(st["sha256"], sha256_hex(upd_obj));

    // Upload + batch metrics.
    let m = &f.state.metrics;
    use std::sync::atomic::Ordering::Relaxed;
    assert_eq!(m.objects_written.load(Relaxed), 3);
    assert_eq!(m.upload_bytes.load(Relaxed), (old.len() + new_obj.len() + upd_obj.len()) as u64);
    assert_eq!(m.batch_ok.load(Relaxed), 1);
    assert_eq!(m.batch_objects_written.load(Relaxed), 2);
    let text = String::from_utf8(body_bytes(f.app.clone().oneshot(req("GET", "/api/metrics")).await.unwrap()).await.to_vec()).unwrap();
    assert!(text.contains("ostore_batch_requests_total{result=\"ok\"} 1"), "{text}");
    assert!(text.contains("ostore_batch_objects_total{result=\"written\"} 2"));
}

#[tokio::test]
async fn batch_is_visible_to_prefix_sse_subscriber() {
    let f = fixture();
    let resp = f.app.clone().oneshot(req("GET", "/api/events?prefix=cv/&replay=0")).await.unwrap();
    let mut body = resp.into_body();
    let r = post_batch(
        &f.app,
        json!([
            {"path": "cv/1.json", "data_b64": b64(b"1")},
            {"path": "other/2.json", "data_b64": b64(b"2")},
            {"path": "cv/3.json", "data_b64": b64(b"3")},
        ]),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let mut acc = String::new();
    read_body_until(&mut body, &mut acc, |a| a.contains("cv/3.json")).await;
    assert_eq!(acc.matches("event: object.created").count(), 2, "{acc}");
    assert!(acc.find("cv/1.json").unwrap() < acc.find("cv/3.json").unwrap());
    assert!(!acc.contains("other/2.json"));
}

/// A rejected batch: 400 with `code`, nothing written, no events.
async fn assert_batch_rejected(f: &Fixture, objects: Value, code: &str) {
    let files_before = files_on_disk(f._root.path());
    let events_before = f.state.events.snapshot().len();
    let resp = post_batch(&f.app, objects).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let j = body_json(resp).await;
    assert_eq!(j["code"], code, "{j}");
    assert_eq!(files_on_disk(f._root.path()), files_before, "rejected batch touched the disk");
    assert_eq!(f.state.events.snapshot().len(), events_before, "rejected batch published events");
}

#[tokio::test]
async fn batch_validation_errors_write_nothing() {
    let f = fixture();
    let ok = json!({"path": "v/ok.json", "data_b64": b64(b"ok")});
    // The invalid object comes last, so a non-atomic validator would already
    // have written the valid ones.
    for bad_path in ["", "/", "/etc/passwd", "../escape", "a/../../b", ".ostore/webhooks.json"] {
        assert_batch_rejected(&f, json!([ok.clone(), {"path": bad_path, "data_b64": b64(b"x")}]), "BAD_PATH").await;
    }
    assert_batch_rejected(&f, json!([ok.clone(), {"path": "v/b.json", "data_b64": "%%% not base64"}]), "BAD_BASE64").await;
    let too_many: Vec<Value> = (0..257).map(|i| json!({"path": format!("v/{i}"), "data_b64": b64(b"x")})).collect();
    assert_batch_rejected(&f, json!(too_many), "TOO_MANY_OBJECTS").await;
    let half = b64(&vec![b'h'; 8 * 1024 * 1024]);
    assert_batch_rejected(
        &f,
        json!([{"path": "v/h1", "data_b64": half}, {"path": "v/h2", "data_b64": half}, {"path": "v/h3", "data_b64": b64(b"!")}]),
        "BODY_TOO_LARGE",
    )
    .await;

    // Malformed JSON, and a raw body over the route's transport limit.
    let r = Request::builder()
        .method("POST")
        .uri("/api/batch")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .body(Body::from("{\"objects\":"))
        .unwrap();
    let resp = f.app.clone().oneshot(r).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(resp).await["code"], "BAD_JSON");
    let r = Request::builder()
        .method("POST")
        .uri("/api/batch")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .body(Body::from(vec![b' '; 26 * 1024 * 1024]))
        .unwrap();
    let resp = f.app.clone().oneshot(r).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(resp).await["code"], "BODY_TOO_LARGE");

    assert!(files_on_disk(f._root.path()).is_empty());
    assert_eq!(f.state.metrics.batch_rejected.load(std::sync::atomic::Ordering::Relaxed), 11);
}

#[tokio::test]
async fn batch_reports_per_object_failures_and_continues() {
    let f = fixture();
    f.app.clone().oneshot(req_json("POST", "/api/mkdir", json!({"path": "p/adir"}))).await.unwrap();
    put_file(&f.app, "p/afile", b"f").await;
    let resp = post_batch(
        &f.app,
        json!([
            {"path": "p/adir", "data_b64": b64(b"target is a directory")},
            {"path": "p/good.json", "data_b64": b64(b"good")},
            {"path": "p/afile/child", "data_b64": b64(b"parent is a file")},
            {"path": "p/good2.json", "data_b64": b64(b"good2")},
        ]),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    let written: Vec<&str> = j["written"].as_array().unwrap().iter().map(|w| w["path"].as_str().unwrap()).collect();
    assert_eq!(written, ["p/good.json", "p/good2.json"]);
    let failed = j["failed"].as_array().unwrap();
    assert_eq!(failed.len(), 2, "{j}");
    assert_eq!(failed[0]["path"], "p/adir");
    assert!(failed[0]["error"].as_str().unwrap().starts_with("IS_A_DIR"), "{j}");
    assert_eq!(failed[1]["path"], "p/afile/child");
    assert!(failed[1]["error"].is_string());
    assert!(f._root.path().join("p/adir").is_dir());
    assert_eq!(std::fs::read(f._root.path().join("p/afile")).unwrap(), b"f");
    assert_eq!(std::fs::read(f._root.path().join("p/good2.json")).unwrap(), b"good2");
    // Only the successful objects produced events.
    let created: Vec<String> = f.state.events.snapshot().iter().filter(|e| e.kind == "object.created").map(|e| e.path.clone()).collect();
    assert_eq!(created, ["p/afile", "p/good.json", "p/good2.json"]);
    assert_eq!(f.state.metrics.batch_objects_failed.load(std::sync::atomic::Ordering::Relaxed), 2);
}

#[tokio::test]
async fn batch_accepts_exactly_256_objects() {
    let f = fixture();
    let objs: Vec<Value> = (0..256).map(|i| json!({"path": format!("cap/{i:04}.json"), "data_b64": b64(format!("{i}").as_bytes())})).collect();
    let resp = post_batch(&f.app, json!(objs)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    assert_eq!(j["written"].as_array().unwrap().len(), 256);
    assert_eq!(j["failed"], json!([]));
    assert_eq!(std::fs::read_dir(f._root.path().join("cap")).unwrap().count(), 256);
    assert_eq!(f.state.events.snapshot().len(), 256);
}

#[tokio::test]
async fn batch_accepts_full_16_mib_body_past_default_limit() {
    let f = fixture();
    let half = vec![b'z'; 8 * 1024 * 1024];
    let resp = post_batch(&f.app, json!([{"path": "big/a", "data_b64": b64(&half)}, {"path": "big/b", "data_b64": b64(&half)}])).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let j = body_json(resp).await;
    assert_eq!(j["written"][1]["size"], half.len());
    assert_eq!(j["written"][1]["md5"], md5_hex(&half));
    assert_eq!(std::fs::metadata(f._root.path().join("big/b")).unwrap().len(), half.len() as u64);
}

// ---------------------------------------------------------------------------
// Content-addressed hardlink deduplication (/api/dedup/*)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dedup_links_identical_uploads_across_envs_and_gc_reclaims() {
    let f = fixture();
    let payload = b"shared clipvault blob across host-a and host-b";

    put_file(&f.app, "backup/hosts/host-a/blobs/abc.bin", payload).await;
    put_file(&f.app, "backup/hosts/host-b/blobs/abc.bin", payload).await;
    put_file(&f.app, "sync/v1/attach/abc.bin", payload).await;

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m1 = std::fs::metadata(f._root.path().join("backup/hosts/host-a/blobs/abc.bin")).unwrap();
        let m2 = std::fs::metadata(f._root.path().join("backup/hosts/host-b/blobs/abc.bin")).unwrap();
        let m3 = std::fs::metadata(f._root.path().join("sync/v1/attach/abc.bin")).unwrap();
        assert_eq!(m1.ino(), m2.ino());
        assert_eq!(m2.ino(), m3.ino());
        assert_eq!(m1.nlink(), 4); // 3 object paths + 1 CAS anchor
    }

    let st = body_json(f.app.clone().oneshot(req("GET", "/api/dedup/stats")).await.unwrap()).await;
    assert_eq!(st["cas_objects"], 1);
    assert_eq!(st["shared_objects"], 1);
    assert_eq!(st["extra_references"], 2);
    assert_eq!(st["reclaimed_bytes"], (payload.len() * 2) as u64);
    assert_eq!(st["online_hits"], 2);

    // Overwriting one path does NOT corrupt the other hardlinked copies.
    let updated = b"host-a updated independently";
    put_file(&f.app, "backup/hosts/host-a/blobs/abc.bin", updated).await;
    assert_eq!(std::fs::read(f._root.path().join("backup/hosts/host-a/blobs/abc.bin")).unwrap(), updated);
    assert_eq!(std::fs::read(f._root.path().join("backup/hosts/host-b/blobs/abc.bin")).unwrap(), payload);

    // Deleting remaining copies of the original payload reclaims the CAS blob.
    let r1 = f.app.clone().oneshot(req("DELETE", "/api/files/backup/hosts/host-b/blobs/abc.bin")).await.unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let r2 = f.app.clone().oneshot(req("DELETE", "/api/files/sync/v1/attach/abc.bin")).await.unwrap();
    assert_eq!(r2.status(), StatusCode::OK);

    // Trigger GC (idempotent even if opportunistic delete-time GC already freed it).
    let gc = body_json(f.app.clone().oneshot(req("POST", "/api/dedup/gc")).await.unwrap()).await;
    assert!(gc["removed"].as_u64().is_some());
    let st2 = body_json(f.app.clone().oneshot(req("GET", "/api/dedup/stats")).await.unwrap()).await;
    assert_eq!(st2["cas_objects"], 1); // only `updated` remains
    assert_eq!(st2["orphaned_objects"], 0);
}

#[tokio::test]
async fn dedup_scan_endpoint_reclaims_preexisting_duplicates() {
    let f = fixture();
    let payload = b"preexisting duplicate written outside ostore";
    let p1 = f._root.path().join("env1/file.bin");
    let p2 = f._root.path().join("env2/file.bin");
    std::fs::create_dir_all(p1.parent().unwrap()).unwrap();
    std::fs::create_dir_all(p2.parent().unwrap()).unwrap();
    std::fs::write(&p1, payload).unwrap();
    std::fs::write(&p2, payload).unwrap();

    let scan = body_json(f.app.clone().oneshot(req("POST", "/api/dedup/scan")).await.unwrap()).await;
    assert_eq!(scan["scanned_files"], 2);
    assert_eq!(scan["anchored_new"], 1);
    assert_eq!(scan["deduplicated"], 1);
    assert_eq!(scan["bytes_saved"], payload.len() as u64);

    // Re-scanning is idempotent.
    let scan2 = body_json(f.app.clone().oneshot(req("POST", "/api/dedup/scan")).await.unwrap()).await;
    assert_eq!(scan2["deduplicated"], 0);
    assert_eq!(scan2["already_linked"], 2);
}

#[tokio::test]
async fn head_if_range_and_no_gzip_on_object_downloads() {
    let f = fixture();
    // Use compressible repetitive text so CompressionLayer would definitely
    // gzip it if our predicate didn't protect object downloads.
    let payload = "ostore-chunked-download-test-line-0123456789\n".repeat(200);
    let data = payload.as_bytes();
    let put_resp = put_file(&f.app, "dl/big.txt", data).await;
    assert_eq!(put_resp.status(), StatusCode::OK);
    let put_json = body_json(put_resp).await;
    let expected_sha = put_json["sha256"].as_str().unwrap().to_string();

    // 1. HEAD returns metadata, exact Content-Length, strong ETag, Last-Modified, cached checksums, and empty body.
    let head = f.app.clone().oneshot(req("HEAD", "/api/files/dl/big.txt")).await.unwrap();
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(head.headers()[header::CONTENT_LENGTH], data.len().to_string());
    assert_eq!(head.headers()[header::ACCEPT_RANGES], "bytes");
    let etag = head.headers()[header::ETAG].to_str().unwrap().to_string();
    assert!(etag.starts_with('"') && etag.ends_with('"'), "expected strong ETag, got {etag}");
    let last_modified = head.headers()[header::LAST_MODIFIED].to_str().unwrap().to_string();
    assert!(!last_modified.is_empty());
    assert_eq!(head.headers()["x-checksum-sha256"].to_str().unwrap(), expected_sha);
    assert!(body_bytes(head).await.is_empty());

    // 2. GET with Accept-Encoding: gzip must NOT compress object downloads and must preserve Content-Length.
    let r = Request::builder()
        .uri("/api/files/dl/big.txt")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::ACCEPT_ENCODING, "gzip")
        .body(Body::empty())
        .unwrap();
    let resp = f.app.clone().oneshot(r).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers().get(header::CONTENT_ENCODING).is_none());
    assert_eq!(resp.headers()[header::CONTENT_LENGTH], data.len().to_string());
    assert_eq!(body_bytes(resp).await, data);

    // 3. Range + matching strong If-Range + Accept-Encoding: gzip -> 206 uncompressed with exact Content-Length.
    let r = Request::builder()
        .uri("/api/files/dl/big.txt")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::ACCEPT_ENCODING, "gzip")
        .header(header::RANGE, "bytes=100-599")
        .header(header::IF_RANGE, &etag)
        .body(Body::empty())
        .unwrap();
    let resp = f.app.clone().oneshot(r).await.unwrap();
    assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
    assert!(resp.headers().get(header::CONTENT_ENCODING).is_none());
    assert_eq!(resp.headers()[header::CONTENT_LENGTH], "500");
    assert_eq!(body_bytes(resp).await, &data[100..=599]);

    // 4. Range + matching Last-Modified in If-Range -> 206.
    let r = Request::builder()
        .uri("/api/files/dl/big.txt")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::RANGE, "bytes=0-31")
        .header(header::IF_RANGE, &last_modified)
        .body(Body::empty())
        .unwrap();
    let resp = f.app.clone().oneshot(r).await.unwrap();
    assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(body_bytes(resp).await, &data[0..=31]);

    // 5. Range + weak ETag in If-Range -> 200 full body per RFC 9110 §13.1.5.
    let r = Request::builder()
        .uri("/api/files/dl/big.txt")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::RANGE, "bytes=0-31")
        .header(header::IF_RANGE, format!("W/{etag}"))
        .body(Body::empty())
        .unwrap();
    let resp = f.app.clone().oneshot(r).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_bytes(resp).await, data);

    // 6. Overwrite file, then send stale ETag in If-Range -> 200 full NEW body.
    let updated = b"completely-new-content";
    put_file(&f.app, "dl/big.txt", updated).await;
    let r = Request::builder()
        .uri("/api/files/dl/big.txt")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::RANGE, "bytes=0-5")
        .header(header::IF_RANGE, &etag)
        .body(Body::empty())
        .unwrap();
    let resp = f.app.clone().oneshot(r).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_bytes(resp).await, &updated[..]);
}

#[tokio::test]
async fn resumable_multipart_upload_flow() {
    use sha2::{Digest, Sha256};

    let f = fixture();
    let p1 = b"first-part-payload-1111111111111111";
    let p2 = b"second-part-payload-222222222222222";
    let p3 = b"third-part-payload-3333";
    let mut full = Vec::new();
    full.extend_from_slice(p1);
    full.extend_from_slice(p2);
    full.extend_from_slice(p3);
    let full_sha = hex::encode(Sha256::digest(&full));

    // 1. Initiate session.
    let init = f
        .app
        .clone()
        .oneshot(req_json(
            "POST",
            "/api/uploads",
            json!({
                "path": "bundles/model.bin",
                "size": full.len(),
                "chunk_size": 65536,
                "sha256": full_sha
            }),
        ))
        .await
        .unwrap();
    assert_eq!(init.status(), StatusCode::OK);
    let init_j = body_json(init).await;
    let upload_id = init_j["upload_id"].as_str().unwrap().to_string();

    // 2. Bad X-Content-Sha256 is rejected with 400 CHECKSUM_MISMATCH.
    let bad = Request::builder()
        .method("PUT")
        .uri(format!("/api/uploads/{upload_id}/parts/1"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header("x-content-sha256", "0".repeat(64))
        .body(Body::from(p1.to_vec()))
        .unwrap();
    let bad_resp = f.app.clone().oneshot(bad).await.unwrap();
    assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(bad_resp).await["code"], "CHECKSUM_MISMATCH");

    // 3. Upload parts out of order (part 2, then part 1) with valid X-Content-Sha256.
    for (num, bytes) in [(2u32, &p2[..]), (1u32, &p1[..])] {
        let sha = hex::encode(Sha256::digest(bytes));
        let r = Request::builder()
            .method("PUT")
            .uri(format!("/api/uploads/{upload_id}/parts/{num}"))
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .header("x-content-sha256", sha)
            .body(Body::from(bytes.to_vec()))
            .unwrap();
        let resp = f.app.clone().oneshot(r).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    // 4. Inspect session (resume query) shows sorted parts 1 and 2.
    let st = body_json(
        f.app
            .clone()
            .oneshot(req("GET", &format!("/api/uploads/{upload_id}")))
            .await
            .unwrap(),
    )
    .await;
    let parts = st["uploaded_parts"].as_array().unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0]["part"], 1);
    assert_eq!(parts[1]["part"], 2);
    assert_eq!(st["uploaded_bytes"], (p1.len() + p2.len()) as u64);

    // 5. Upload final part 3 and complete.
    let r3 = Request::builder()
        .method("PUT")
        .uri(format!("/api/uploads/{upload_id}/parts/3"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .body(Body::from(p3.to_vec()))
        .unwrap();
    assert_eq!(f.app.clone().oneshot(r3).await.unwrap().status(), StatusCode::OK);

    let comp = f
        .app
        .clone()
        .oneshot(req("POST", &format!("/api/uploads/{upload_id}/complete")))
        .await
        .unwrap();
    assert_eq!(comp.status(), StatusCode::OK);
    let comp_j = body_json(comp).await;
    assert_eq!(comp_j["path"], "bundles/model.bin");
    assert_eq!(comp_j["size"], full.len() as u64);
    assert_eq!(comp_j["sha256"], full_sha);
    assert_eq!(comp_j["parts"], 3);

    // 6. Assembled object is readable and matches byte-for-byte.
    let dl = f.app.clone().oneshot(req("GET", "/api/files/bundles/model.bin")).await.unwrap();
    assert_eq!(dl.status(), StatusCode::OK);
    assert_eq!(body_bytes(dl).await, full);

    // 7. Session directory was cleaned up.
    let gone = f.app.clone().oneshot(req("GET", &format!("/api/uploads/{upload_id}"))).await.unwrap();
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);

    // 8. Abort flow.
    let init2 = body_json(
        f.app
            .clone()
            .oneshot(req_json("POST", "/api/uploads", json!({ "path": "bundles/abort.bin" })))
            .await
            .unwrap(),
    )
    .await;
    let id2 = init2["upload_id"].as_str().unwrap();
    let del = f.app.clone().oneshot(req("DELETE", &format!("/api/uploads/{id2}"))).await.unwrap();
    assert_eq!(del.status(), StatusCode::OK);
    let gone2 = f.app.clone().oneshot(req("GET", &format!("/api/uploads/{id2}"))).await.unwrap();
    assert_eq!(gone2.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn dedup_identical_overwrite_leaves_no_link_files_and_recursive_list_aggregates() {
    let f = fixture();
    let payload = b"same-content-overwritten-repeatedly";
    put_file(&f.app, "sync/v1/trx/a.json", payload).await;
    put_file(&f.app, "sync/v1/trx/a.json", payload).await;
    put_file(&f.app, "sync/v1/trx/a.json", payload).await;
    put_file(&f.app, "sync/v1/heads/h.json", b"12345").await;

    // Verify ZERO leaked .link or .ostore-tmp-* files in trx dir.
    let trx_dir = f._root.path().join("sync/v1/trx");
    let names: Vec<String> = std::fs::read_dir(&trx_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["a.json".to_string()], "unexpected leftover files: {names:?}");

    // Verify recursive=1&dir_sizes=1 aggregates nested directory sizes accurately in a single pass.
    let list_j = body_json(
        f.app
            .clone()
            .oneshot(req("GET", "/api/list?path=sync&recursive=1&dir_sizes=1"))
            .await
            .unwrap(),
    )
    .await;
    let entries = list_j["entries"].as_array().unwrap();
    let v1 = entries.iter().find(|e| e["path"] == "sync/v1").unwrap();
    let trx = entries.iter().find(|e| e["path"] == "sync/v1/trx").unwrap();
    assert_eq!(trx["size"], payload.len() as u64);
    assert_eq!(trx["item_count"], 1);
    assert_eq!(v1["size"], (payload.len() + 5) as u64);
    assert_eq!(v1["item_count"], 2);
}

#[tokio::test]
async fn help_exposes_agent_recipes_and_xfer_tool_script() {
    let f = fixture();
    let help = body_json(f.app.clone().oneshot(req("GET", "/api/help")).await.unwrap()).await;
    assert_eq!(help["tools"]["xfer_cli"]["path"], "/api/tools/xfer.py");
    assert!(help["recipes"]["large_file_download"].is_object());
    assert!(help["recipes"]["large_file_upload"].is_object());
    assert!(help["recipes"]["small_file_sync"].is_object());

    let tool = f.app.clone().oneshot(req("GET", "/api/tools/xfer.py")).await.unwrap();
    assert_eq!(tool.status(), StatusCode::OK);
    let body = String::from_utf8(body_bytes(tool).await.to_vec()).unwrap();
    assert!(body.contains("ostore-xfer.py"));
    assert!(body.contains("/api/uploads"));
}

#[tokio::test]
async fn put_rejects_truncated_body_and_checksum_mismatch_without_committing() {
    use sha2::{Digest, Sha256};

    let f = fixture();
    // Seed an existing valid object to ensure failed overwrites never clobber it.
    let original = b"valid-original-content";
    let seed = put_file(&f.app, "safe/blob.bin", original).await;
    assert_eq!(seed.status(), StatusCode::OK);

    // 1. Interrupted/0-byte PUT with declared Content-Length: 8388608 -> 400 INCOMPLETE_BODY, never committed!
    let r = Request::builder()
        .method("PUT")
        .uri("/api/files/safe/truncated.bin")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_LENGTH, "8388608")
        .body(Body::empty())
        .unwrap();
    let resp = f.app.clone().oneshot(r).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(resp).await["code"], "INCOMPLETE_BODY");
    // Must NOT exist on disk.
    let stat = f.app.clone().oneshot(req("GET", "/api/stat?path=safe/truncated.bin")).await.unwrap();
    assert_eq!(stat.status(), StatusCode::NOT_FOUND);

    // 2. Truncated overwrite of existing file -> 400 INCOMPLETE_BODY, original object untouched!
    let r = Request::builder()
        .method("PUT")
        .uri("/api/files/safe/blob.bin")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_LENGTH, "100")
        .body(Body::from(b"only-10-by".to_vec()))
        .unwrap();
    let resp = f.app.clone().oneshot(r).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(resp).await["code"], "INCOMPLETE_BODY");
    let dl = f.app.clone().oneshot(req("GET", "/api/files/safe/blob.bin")).await.unwrap();
    assert_eq!(body_bytes(dl).await, &original[..]);

    // 3. PUT with wrong X-Content-Sha256 -> 400 CHECKSUM_MISMATCH, original untouched!
    let r = Request::builder()
        .method("PUT")
        .uri("/api/files/safe/blob.bin")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header("x-content-sha256", "0".repeat(64))
        .body(Body::from(b"new-bytes".to_vec()))
        .unwrap();
    let resp = f.app.clone().oneshot(r).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(resp).await["code"], "CHECKSUM_MISMATCH");
    let dl = f.app.clone().oneshot(req("GET", "/api/files/safe/blob.bin")).await.unwrap();
    assert_eq!(body_bytes(dl).await, &original[..]);

    // 4. PUT with matching Content-Length + X-Content-Sha256 -> 200 OK.
    let new_data = b"verified-payload";
    let sha = hex::encode(Sha256::digest(new_data));
    let r = Request::builder()
        .method("PUT")
        .uri("/api/files/safe/blob.bin")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_LENGTH, new_data.len().to_string())
        .header("x-content-sha256", &sha)
        .body(Body::from(new_data.to_vec()))
        .unwrap();
    let resp = f.app.clone().oneshot(r).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let dl = f.app.clone().oneshot(req("GET", "/api/files/safe/blob.bin")).await.unwrap();
    assert_eq!(body_bytes(dl).await, &new_data[..]);

    // 5. Multipart part PUT with truncated Content-Length -> 400 INCOMPLETE_BODY.
    let init = body_json(
        f.app
            .clone()
            .oneshot(req_json("POST", "/api/uploads", json!({ "path": "safe/mp.bin" })))
            .await
            .unwrap(),
    )
    .await;
    let uid = init["upload_id"].as_str().unwrap();
    let r = Request::builder()
        .method("PUT")
        .uri(format!("/api/uploads/{uid}/parts/1"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_LENGTH, "1024")
        .body(Body::empty())
        .unwrap();
    let resp = f.app.clone().oneshot(r).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(resp).await["code"], "INCOMPLETE_BODY");
}

#[tokio::test]
async fn agent_feedback_crud_persistence_and_error_help_header() {
    let f = fixture();

    // 1. Any API error advertises X-Ostore-Help: /api/help for agent self-discovery.
    let err_resp = f.app.clone().oneshot(req("GET", "/api/stat?path=does-not-exist")).await.unwrap();
    assert_eq!(err_resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(err_resp.headers()["x-ostore-help"], "/api/help");

    // 2. /api/help advertises agent_protocol and /api/feedback.
    let help = body_json(f.app.clone().oneshot(req("GET", "/api/help")).await.unwrap()).await;
    assert!(help["agent_protocol"]["rules"].as_array().unwrap().len() >= 3);

    // 3. Submit feedback.
    let created = f
        .app
        .clone()
        .oneshot(req_json(
            "POST",
            "/api/feedback",
            json!({
                "agent": "personal-lm-sync",
                "kind": "bug",
                "severity": "high",
                "endpoint": "PUT /api/files/{path}",
                "title": "Interrupted PUT committed 0-byte file",
                "detail": "Connection reset produced 200 OK with size=0",
                "workaround": "Manual read-back size check and DELETE retry loop"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::OK);
    let item = body_json(created).await;
    let id = item["id"].as_str().unwrap().to_string();
    assert_eq!(item["status"], "open");
    assert_eq!(item["agent"], "personal-lm-sync");

    // 4. List open feedback.
    let list_j = body_json(f.app.clone().oneshot(req("GET", "/api/feedback?status=open")).await.unwrap()).await;
    assert_eq!(list_j["total"], 1);
    assert_eq!(list_j["open"], 1);
    assert_eq!(list_j["items"][0]["id"], id);

    // 5. Resolve feedback via PATCH.
    let resolved = f
        .app
        .clone()
        .oneshot(req_json(
            "PATCH",
            &format!("/api/feedback/{id}"),
            json!({ "status": "resolved", "resolution": "Fixed in 71621fe: enforce Content-Length before commit" }),
        ))
        .await
        .unwrap();
    assert_eq!(resolved.status(), StatusCode::OK);
    let res_j = body_json(resolved).await;
    assert_eq!(res_j["status"], "resolved");
    assert!(res_j["resolution"].as_str().unwrap().contains("71621fe"));

    // 6. Filter open now returns 0 items; persisted file exists under .ostore/feedback.json.
    let open_after = body_json(f.app.clone().oneshot(req("GET", "/api/feedback?status=open")).await.unwrap()).await;
    assert_eq!(open_after["open"], 0);
    assert!(open_after["items"].as_array().unwrap().is_empty());
    assert!(f._root.path().join(".ostore/feedback.json").is_file());

    // 7. Delete feedback.
    let del = f.app.clone().oneshot(req("DELETE", &format!("/api/feedback/{id}"))).await.unwrap();
    assert_eq!(del.status(), StatusCode::OK);
    let list_end = body_json(f.app.clone().oneshot(req("GET", "/api/feedback")).await.unwrap()).await;
    assert_eq!(list_end["total"], 0);
}

#[tokio::test]
async fn trash_endpoint_reports_disabled_without_gdrive() {
    let f = fixture();
    let trash = body_json(f.app.clone().oneshot(req("GET", "/api/trash")).await.unwrap()).await;
    assert_eq!(trash["enabled"], false);
    assert_eq!(trash["backend"], "none");

    let r = f.app.clone().oneshot(req("POST", "/api/trash/some-id/restore")).await.unwrap();
    assert_eq!(r.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn p1_recursive_dir_delete_prune_empty_flag_and_events() {
    let f = fixture();
    put_file(&f.app, "a/b/c.txt", b"hello").await;
    // Delete file without prune_empty -> leaves empty dir tombstone with empty:true.
    let del = f.app.clone().oneshot(req("DELETE", "/api/files/a/b/c.txt")).await.unwrap();
    assert_eq!(del.status(), StatusCode::OK);
    let list = body_json(f.app.clone().oneshot(req("GET", "/api/list?path=a")).await.unwrap()).await;
    let b_entry = &list["entries"][0];
    assert_eq!(b_entry["type"], "dir");
    assert_eq!(b_entry["item_count"], 0);
    assert_eq!(b_entry["empty"], true);

    // Dry-run prune previews without deleting.
    let dry = body_json(f.app.clone().oneshot(req("POST", "/api/prune?path=a&dry_run=1")).await.unwrap()).await;
    assert_eq!(dry["dirs_removed"], 1);
    assert!(f._root.path().join("a/b").is_dir());

    // Real prune sweeps a/b and emits dir.deleted.
    let pruned = body_json(f.app.clone().oneshot(req("POST", "/api/prune?path=a")).await.unwrap()).await;
    assert_eq!(pruned["dirs_removed"], 1);
    assert!(!f._root.path().join("a/b").exists());
    assert!(f.state.events.snapshot().iter().any(|e| e.kind == "dir.deleted" && e.path == "a/b"));

    // DELETE /api/dir?path=&recursive=1 deletes subtree + rejects root / non-empty without recursive.
    put_file(&f.app, "tree/sub/1.bin", b"1234").await;
    put_file(&f.app, "tree/2.bin", b"56789").await;
    let bad_root = f.app.clone().oneshot(req("DELETE", "/api/dir?path=&recursive=1")).await.unwrap();
    assert_eq!(bad_root.status(), StatusCode::BAD_REQUEST);
    let conflict = f.app.clone().oneshot(req("DELETE", "/api/dir?path=tree")).await.unwrap();
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    let ok = body_json(f.app.clone().oneshot(req("DELETE", "/api/dir?path=tree&recursive=1")).await.unwrap()).await;
    assert_eq!(ok["files_removed"], 2);
    assert_eq!(ok["dirs_removed"], 2);
    assert_eq!(ok["bytes_freed"], 9);
    assert!(!f._root.path().join("tree").exists());

    // DELETE /api/files/...?prune_empty=1 removes newly-emptied ancestors.
    put_file(&f.app, "p/q/r.txt", b"x").await;
    let d2 = f.app.clone().oneshot(req("DELETE", "/api/files/p/q/r.txt?prune_empty=1")).await.unwrap();
    assert_eq!(d2.status(), StatusCode::OK);
    assert!(!f._root.path().join("p").exists());
}

#[tokio::test]
async fn p2_list_total_bytes_no_double_count_ndjson_fields_since() {
    let f = fixture();
    put_file(&f.app, "t/sub/a.bin", &[1u8; 1000]).await;
    put_file(&f.app, "t/b.bin", &[2u8; 500]).await;

    // Default recursive=1: total_bytes == 1500, dir sizes are 0 unless dir_sizes=1.
    let j0 = body_json(f.app.clone().oneshot(req("GET", "/api/list?path=t&recursive=1")).await.unwrap()).await;
    assert_eq!(j0["total_bytes"], 1500);
    let sub0 = j0["entries"].as_array().unwrap().iter().find(|e| e["path"] == "t/sub").unwrap();
    assert_eq!(sub0["size"], 0);

    // With dir_sizes=1: dir sizes populated, total_bytes STILL 1500 (never 2500!).
    let j1 = body_json(f.app.clone().oneshot(req("GET", "/api/list?path=t&recursive=1&dir_sizes=1")).await.unwrap()).await;
    assert_eq!(j1["total_bytes"], 1500);
    let sub1 = j1["entries"].as_array().unwrap().iter().find(|e| e["path"] == "t/sub").unwrap();
    assert_eq!(sub1["size"], 1000);

    // format=ndjson + fields=path,size
    let nd = f.app.clone().oneshot(req("GET", "/api/list?path=t&recursive=1&type=file&format=ndjson&fields=path,size")).await.unwrap();
    assert_eq!(nd.status(), StatusCode::OK);
    assert!(nd.headers().get(header::CONTENT_TYPE).unwrap().to_str().unwrap().contains("ndjson"));
    assert_eq!(nd.headers().get("X-Ostore-Total-Bytes").unwrap(), "1500");
    let text = String::from_utf8(body_bytes(nd).await.to_vec()).unwrap();
    let lines: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0].as_object().unwrap().len(), 2);

    // since= cursor filters by mtime
    let cutoff = chrono::Utc::now() + chrono::Duration::seconds(5);
    let empty_since = body_json(
        f.app
            .clone()
            .oneshot(req("GET", &format!("/api/list?path=t&recursive=1&type=file&since={}", urlencoding::encode(&cutoff.to_rfc3339()))))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(empty_since["total_count"], 0);

    // Invalid fields/since return 400.
    assert_eq!(f.app.clone().oneshot(req("GET", "/api/list?fields=bogus")).await.unwrap().status(), StatusCode::BAD_REQUEST);
    assert_eq!(f.app.clone().oneshot(req("GET", "/api/list?since=notadate")).await.unwrap().status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn p3_digest_first_put_cas_head_link_skip_and_batch_link() {
    use base64::Engine;
    let f = fixture();
    let payload = b"cas-dedup-payload-bytes-for-p3";
    let put1 = body_json(put_file(&f.app, "orig.bin", payload).await).await;
    let sha = put1["sha256"].as_str().unwrap().to_string();

    // HEAD /api/cas/{sha} -> 200 with Content-Length and X-Cas-Nlink.
    let h = f.app.clone().oneshot(req("HEAD", &format!("/api/cas/{sha}"))).await.unwrap();
    assert_eq!(h.status(), StatusCode::OK);
    assert_eq!(h.headers().get(header::CONTENT_LENGTH).unwrap(), &payload.len().to_string());
    assert_eq!(h.headers().get("X-Cas-Nlink").unwrap(), "2");

    // PUT with X-Link-Sha256 and empty body -> hardlinks without transferring bytes.
    let link_req = Request::builder()
        .method("PUT")
        .uri("/api/files/linked.bin")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header("X-Link-Sha256", &sha)
        .body(Body::empty())
        .unwrap();
    let link_resp = f.app.clone().oneshot(link_req).await.unwrap();
    assert_eq!(link_resp.status(), StatusCode::OK);
    assert!(link_resp.headers().get(header::ETAG).is_some());
    let link_j = body_json(link_resp).await;
    assert_eq!(link_j["linked"], true);
    assert_eq!(body_bytes(f.app.clone().oneshot(req("GET", "/api/files/linked.bin")).await.unwrap()).await.as_ref(), payload);

    // X-Link-Sha256 with missing hash -> 404 CAS_MISS.
    let miss_req = Request::builder()
        .method("PUT")
        .uri("/api/files/miss.bin")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header("X-Link-Sha256", "0".repeat(64))
        .body(Body::empty())
        .unwrap();
    let miss_resp = f.app.clone().oneshot(miss_req).await.unwrap();
    assert_eq!(miss_resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(body_json(miss_resp).await["code"], "CAS_MISS");

    // X-Skip-If-Same: 1 + X-Content-Sha256 skips without writing or emitting event.
    let events_before = f.state.events.last_id();
    let skip_req = Request::builder()
        .method("PUT")
        .uri("/api/files/orig.bin")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header("X-Content-Sha256", &sha)
        .header("X-Skip-If-Same", "1")
        .body(Body::from(payload.to_vec()))
        .unwrap();
    let skip_resp = f.app.clone().oneshot(skip_req).await.unwrap();
    assert_eq!(skip_resp.status(), StatusCode::OK);
    assert_eq!(skip_resp.headers().get("X-Ostore-Skipped").unwrap(), "1");
    assert_eq!(body_json(skip_resp).await["skipped"], true);
    assert_eq!(f.state.events.last_id(), events_before);

    // POST /api/batch with data_b64 + valid link_sha256 + missing link_sha256.
    let b = req_json(
        "POST",
        "/api/batch",
        json!({
            "objects": [
                { "path": "b/inline.txt", "data_b64": base64::engine::general_purpose::STANDARD.encode(b"hi") },
                { "path": "b/linked.bin", "link_sha256": sha },
                { "path": "b/missing.bin", "link_sha256": "1".repeat(64) }
            ]
        }),
    );
    let bj = body_json(f.app.clone().oneshot(b).await.unwrap()).await;
    assert_eq!(bj["written"].as_array().unwrap().len(), 2);
    assert_eq!(bj["failed"].as_array().unwrap().len(), 1);
    assert!(bj["failed"][0]["error"].as_str().unwrap().contains("CAS_MISS"));
}

#[tokio::test]
async fn p4_chunked_cas_and_x_chunk_manifest() {
    use sha2::{Digest, Sha256};
    let f = fixture();
    let c1 = b"chunk-one-payload-aaaa";
    let c2 = b"chunk-two-payload-bbbb";
    let s1 = hex::encode(Sha256::digest(c1));
    let s2 = hex::encode(Sha256::digest(c2));
    let full: Vec<u8> = [c1.as_slice(), c2.as_slice()].concat();
    let full_sha = hex::encode(Sha256::digest(&full));

    let manifest_body = json!({
        "chunk_size": 1048576,
        "chunks": [
            { "sha256": s1, "size": c1.len() },
            { "sha256": s2, "size": c2.len() }
        ],
        "sha256": full_sha
    });

    // 1. Assemble before uploading chunks -> 409 MISSING_CHUNKS listing both.
    let m1 = Request::builder()
        .method("PUT")
        .uri("/api/files/big.bin")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header("X-Chunk-Manifest", "1")
        .body(Body::from(manifest_body.to_string()))
        .unwrap();
    let r1 = f.app.clone().oneshot(m1).await.unwrap();
    assert_eq!(r1.status(), StatusCode::CONFLICT);
    let j1 = body_json(r1).await;
    assert_eq!(j1["code"], "MISSING_CHUNKS");
    assert_eq!(j1["missing"].as_array().unwrap().len(), 2);

    // 2. Upload c1, check POST /api/cas/chunks/exists -> c1 present, c2 missing.
    let up1 = Request::builder()
        .method("PUT")
        .uri(format!("/api/cas/chunks/{s1}"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .body(Body::from(c1.to_vec()))
        .unwrap();
    assert_eq!(f.app.clone().oneshot(up1).await.unwrap().status(), StatusCode::OK);

    let ex = body_json(
        f.app
            .clone()
            .oneshot(req_json("POST", "/api/cas/chunks/exists", json!({ "digests": [s1, s2] })))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(ex["present"].as_array().unwrap().len(), 1);
    assert_eq!(ex["missing"].as_array().unwrap().len(), 1);

    // 3. Upload c2, then assemble -> 200, GET returns full bytes, GET ?manifest=1 returns manifest.
    let up2 = Request::builder()
        .method("PUT")
        .uri(format!("/api/cas/chunks/{s2}"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .body(Body::from(c2.to_vec()))
        .unwrap();
    assert_eq!(f.app.clone().oneshot(up2).await.unwrap().status(), StatusCode::OK);

    let m2 = Request::builder()
        .method("PUT")
        .uri("/api/files/big.bin")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header("X-Chunk-Manifest", "1")
        .body(Body::from(manifest_body.to_string()))
        .unwrap();
    let r2 = f.app.clone().oneshot(m2).await.unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    let j2 = body_json(r2).await;
    assert_eq!(j2["chunks"], 2);
    assert_eq!(j2["sha256"], full_sha);

    let got = body_bytes(f.app.clone().oneshot(req("GET", "/api/files/big.bin")).await.unwrap()).await;
    assert_eq!(got.as_ref(), full.as_slice());

    let got_m = body_json(f.app.clone().oneshot(req("GET", "/api/files/big.bin?manifest=1")).await.unwrap()).await;
    assert_eq!(got_m["chunks"].as_array().unwrap().len(), 2);
    assert_eq!(got_m["sha256"], full_sha);

    // 4. Delete object and run GC with chunk_grace_sec=0 -> orphaned manifest & chunks removed.
    assert_eq!(f.app.clone().oneshot(req("DELETE", "/api/files/big.bin")).await.unwrap().status(), StatusCode::OK);
    let gc = body_json(f.app.clone().oneshot(req("POST", "/api/dedup/gc?chunk_grace_sec=0")).await.unwrap()).await;
    assert_eq!(gc["manifests_removed"], 1);
    assert_eq!(gc["chunks_removed"], 2);
}

#[tokio::test]
async fn p5_server_side_retention_apply() {
    let f = fixture();
    for day in 1..=5 {
        put_file(&f.app, &format!("snaps/2026-01-0{day}/data.bin"), b"snap").await;
    }
    // Dry run keeps 2, reports 3 to delete without deleting.
    let dry = body_json(
        f.app
            .clone()
            .oneshot(req_json(
                "POST",
                "/api/retention/apply",
                json!({ "prefix": "snaps", "keep_last": 2, "dry_run": true }),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(dry["kept"].as_array().unwrap().len(), 2);
    assert_eq!(dry["deleted"].as_array().unwrap().len(), 3);
    assert!(f._root.path().join("snaps/2026-01-01").is_dir());

    // Live apply deletes the 3 oldest.
    let live = body_json(
        f.app
            .clone()
            .oneshot(req_json(
                "POST",
                "/api/retention/apply",
                json!({ "prefix": "snaps", "keep_last": 2, "dry_run": false }),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(live["files_removed"], 3);
    assert_eq!(live["dirs_removed"], 3);
    assert!(!f._root.path().join("snaps/2026-01-01").exists());
    assert!(f._root.path().join("snaps/2026-01-04/data.bin").is_file());
    assert!(f._root.path().join("snaps/2026-01-05/data.bin").is_file());
}

#[tokio::test]
async fn p6_runtime_scoped_tokens_and_prefix_hardening() {
    let f = fixture();
    put_file(&f.app, "backups/laptop/a.txt", b"secret-ok").await;
    put_file(&f.app, "private/root.txt", b"no-access").await;

    // Mint RO token scoped to backups/laptop.
    let created = f
        .app
        .clone()
        .oneshot(req_json(
            "POST",
            "/api/tokens",
            json!({ "label": "laptop-restore", "perm": "ro", "prefixes": ["backups/laptop"] }),
        ))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let cj = body_json(created).await;
    let tok = cj["token"].as_str().unwrap().to_string();
    let tid = cj["id"].as_str().unwrap().to_string();

    let with_tok = |method: &str, uri: &str| {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {tok}"))
            .body(Body::empty())
            .unwrap()
    };

    // Allowed reads (including /api/stat?path=... and /ostore/api/...).
    assert_eq!(f.app.clone().oneshot(with_tok("GET", "/api/list?path=backups/laptop")).await.unwrap().status(), StatusCode::OK);
    assert_eq!(f.app.clone().oneshot(with_tok("GET", "/api/stat?path=backups/laptop/a.txt")).await.unwrap().status(), StatusCode::OK);
    assert_eq!(f.app.clone().oneshot(with_tok("GET", "/api/files/backups/laptop/a.txt")).await.unwrap().status(), StatusCode::OK);
    assert_eq!(f.app.clone().oneshot(with_tok("GET", "/ostore/api/files/backups/laptop/a.txt")).await.unwrap().status(), StatusCode::OK);

    // Denied: write, other prefix, traversal, admin endpoint.
    assert_eq!(f.app.clone().oneshot(with_tok("DELETE", "/api/files/backups/laptop/a.txt")).await.unwrap().status(), StatusCode::FORBIDDEN);
    assert_eq!(f.app.clone().oneshot(with_tok("GET", "/api/files/private/root.txt")).await.unwrap().status(), StatusCode::FORBIDDEN);
    assert_eq!(f.app.clone().oneshot(with_tok("GET", "/api/list?path=backups/laptop/../../private")).await.unwrap().status(), StatusCode::FORBIDDEN);
    assert_eq!(f.app.clone().oneshot(with_tok("GET", "/api/tokens")).await.unwrap().status(), StatusCode::FORBIDDEN);

    // Revoke token -> immediately 401.
    assert_eq!(f.app.clone().oneshot(req("DELETE", &format!("/api/tokens/{tid}"))).await.unwrap().status(), StatusCode::OK);
    assert_eq!(f.app.clone().oneshot(with_tok("GET", "/api/files/backups/laptop/a.txt")).await.unwrap().status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn p7_freshness_watchdog_and_prometheus_gauges() {
    let f = fixture();
    put_file(&f.app, "arch/old.bin", b"1").await;
    put_file(&f.app, "arch/meta.json", b"{}").await;

    let ok = f.app.clone().oneshot(req("GET", "/api/freshness?prefix=arch&max_age_sec=3600&suffix=meta.json")).await.unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
    let j = body_json(ok).await;
    assert_eq!(j["newest_path"], "arch/meta.json");
    assert_eq!(j["file_count"], 1);
    assert_eq!(j["stale"], false);

    // Backdate meta.json by 2 hours -> stale=true and fail_on_stale=1 returns 503.
    let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
    std::fs::File::open(f._root.path().join("arch/meta.json")).unwrap().set_modified(old_time).unwrap();
    let stale_resp = f.app.clone().oneshot(req("GET", "/api/freshness?prefix=arch&max_age_sec=3600&suffix=meta.json&fail_on_stale=1")).await.unwrap();
    assert_eq!(stale_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body_json(stale_resp).await["stale"], true);

    // Prometheus metrics include freshness gauges.
    let m_text = String::from_utf8(body_bytes(f.app.clone().oneshot(req("GET", "/api/metrics")).await.unwrap()).await.to_vec()).unwrap();
    assert!(m_text.contains("ostore_prefix_newest_mtime_seconds{prefix=\"arch\"}"));
    assert!(m_text.contains("ostore_prefix_age_seconds{prefix=\"arch\"}"));
}

#[tokio::test]
async fn p8_atomic_batch_and_dir_commit() {
    use base64::Engine;
    let f = fixture();
    // Create an existing directory that will conflict with the 2nd batch item.
    f.app.clone().oneshot(req_json("POST", "/api/mkdir", json!({ "path": "conflict_dir" }))).await.unwrap();
    let b64 = base64::engine::general_purpose::STANDARD.encode(b"payload");
    let bad = f
        .app
        .clone()
        .oneshot(req_json(
            "POST",
            "/api/batch?atomic=1",
            json!({
                "objects": [
                    { "path": "should_not_exist.txt", "data_b64": b64 },
                    { "path": "conflict_dir", "data_b64": b64 }
                ]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::CONFLICT);
    assert!(!f._root.path().join("should_not_exist.txt").exists());

    // Valid atomic batch writes all objects.
    let good = body_json(
        f.app
            .clone()
            .oneshot(req_json(
                "POST",
                "/api/batch?atomic=1",
                json!({
                    "objects": [
                        { "path": "tx/a.txt", "data_b64": b64 },
                        { "path": "tx/meta.json", "data_b64": b64 }
                    ]
                }),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(good["atomic"], true);
    assert_eq!(good["written"].as_array().unwrap().len(), 2);
    assert_eq!(good["written"][0]["existed"], false);

    // POST /api/commit swaps staging dir atomically.
    put_file(&f.app, "staging/r1/f.txt", b"ok").await;
    let c = f
        .app
        .clone()
        .oneshot(req_json("POST", "/api/commit", json!({ "staging_dir": "staging/r1", "target_dir": "snaps/r1" })))
        .await
        .unwrap();
    assert_eq!(c.status(), StatusCode::OK);
    assert!(f._root.path().join("snaps/r1/f.txt").is_file());
    assert!(!f._root.path().join("staging/r1").exists());
}

#[tokio::test]
async fn p10_contract_cleanups_existed_etag_idempotent_delete_missing_ok() {
    let f = fixture();
    // First PUT -> existed:false + ETag matching HEAD.
    let r1 = put_file(&f.app, "k.txt", b"v1").await;
    assert_eq!(r1.status(), StatusCode::OK);
    let etag1 = r1.headers().get(header::ETAG).unwrap().to_str().unwrap().to_string();
    assert_eq!(body_json(r1).await["existed"], false);
    let h1 = f.app.clone().oneshot(req("HEAD", "/api/files/k.txt")).await.unwrap();
    assert_eq!(h1.headers().get(header::ETAG).unwrap().to_str().unwrap(), etag1);

    // Second PUT -> existed:true.
    let r2 = put_file(&f.app, "k.txt", b"v2-longer").await;
    assert_eq!(body_json(r2).await["existed"], true);

    // DELETE missing -> 404 by default, 200 existed:false with idempotent=1.
    assert_eq!(f.app.clone().oneshot(req("DELETE", "/api/files/nope.txt")).await.unwrap().status(), StatusCode::NOT_FOUND);
    let idem = body_json(f.app.clone().oneshot(req("DELETE", "/api/files/nope.txt?idempotent=1")).await.unwrap()).await;
    assert_eq!(idem["existed"], false);

    // GET /api/list missing -> 404 by default, 200 empty with missing_ok=1.
    assert_eq!(f.app.clone().oneshot(req("GET", "/api/list?path=nope")).await.unwrap().status(), StatusCode::NOT_FOUND);
    let mok = body_json(f.app.clone().oneshot(req("GET", "/api/list?path=nope&missing_ok=1")).await.unwrap()).await;
    assert_eq!(mok["exists"], false);
    assert!(mok["entries"].as_array().unwrap().is_empty());

    // /api/help documents all new contracts.
    let help = body_json(f.app.clone().oneshot(req("GET", "/api/help")).await.unwrap()).await;
    let help_s = help.to_string();
    for kw in ["idempotent", "missing_ok", "ETag", "existed", "dir.deleted", "/api/freshness", "/api/retention/apply", "/api/tokens"] {
        assert!(help_s.contains(kw), "/api/help missing {kw}");
    }
}

#[tokio::test]
async fn conditional_put_if_none_match_and_if_match_and_move_if_absent() {
    let f = fixture();
    async fn put(app: &Router, path: &str, data: &[u8], header_name: Option<&str>, header_value: Option<&str>) -> axum::response::Response {
        let mut b = Request::builder()
            .method("PUT")
            .uri(format!("/api/files/{path}"))
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
        if let (Some(name), Some(value)) = (header_name, header_value) {
            b = b.header(name, value);
        }
        app.clone().oneshot(b.body(Body::from(data.to_vec())).unwrap()).await.unwrap()
    }
    let created = put(&f.app, "cas/a.json", b"v1", Some("if-none-match"), Some("*")).await;
    assert_eq!(created.status(), StatusCode::OK);
    let etag1 = created.headers()[header::ETAG].to_str().unwrap().to_string();
    let duplicate = put(&f.app, "cas/a.json", b"v2", Some("if-none-match"), Some("*")).await;
    assert_eq!(duplicate.status(), StatusCode::PRECONDITION_FAILED);
    assert_eq!(body_json(duplicate).await["code"], "PRECONDITION_FAILED");
    let stale = put(&f.app, "cas/a.json", b"v2", Some("if-match"), Some("\"stale\"")).await;
    assert_eq!(stale.status(), StatusCode::PRECONDITION_FAILED);
    let updated = put(&f.app, "cas/a.json", b"v2", Some("if-match"), Some(&etag1)).await;
    assert_eq!(updated.status(), StatusCode::OK);
    let etag2 = updated.headers()[header::ETAG].to_str().unwrap().to_string();
    assert_ne!(etag1, etag2);
    let missing = put(&f.app, "cas/new.json", b"v1", Some("if-match"), Some(&etag2)).await;
    assert_eq!(missing.status(), StatusCode::PRECONDITION_FAILED);

    let moved = f.app.clone().oneshot(req_json("POST", "/api/move", json!({"from": "cas/a.json", "to": "cas/b.json", "if_absent": true}))).await.unwrap();
    assert_eq!(moved.status(), StatusCode::OK);
    let created2 = put(&f.app, "cas/c.json", b"other", None, None).await;
    assert_eq!(created2.status(), StatusCode::OK);
    let conflict = f.app.clone().oneshot(req_json("POST", "/api/move", json!({"from": "cas/b.json", "to": "cas/c.json", "if_absent": true}))).await.unwrap();
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    assert_eq!(body_json(conflict).await["code"], "ALREADY_EXISTS");
    let source = f.app.clone().oneshot(req("GET", "/api/stat?path=cas/b.json")).await.unwrap();
    assert_eq!(source.status(), StatusCode::OK);
}
