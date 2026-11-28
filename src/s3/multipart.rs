//! S3 Multipart Upload (`CreateMultipartUpload`, `UploadPart`, `CompleteMultipartUpload`,
//! `AbortMultipartUpload`) enabling `aws s3 cp`, `boto3`, `rclone`, `huggingface_hub`,
//! and PyTorch checkpoint savers to write multi-gigabyte objects directly to `ostore`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use md5::Md5;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufWriter};

use crate::AppState;
use crate::events;
use crate::paths;
use crate::s3::xml::{content_md5_etag, escape_xml, strong_etag, xml_error};

static MP_SEQ: AtomicU64 = AtomicU64::new(1);

fn upload_dir(root: &Path, upload_id: &str) -> Result<PathBuf, &'static str> {
    if upload_id.is_empty()
        || upload_id.len() > 96
        || !upload_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("invalid uploadId");
    }
    Ok(root
        .join(paths::META_DIR)
        .join("uploads")
        .join(format!("s3-{upload_id}")))
}

fn part_path(dir: &Path, part_number: u32) -> PathBuf {
    dir.join(format!("part-{part_number:05}"))
}

/// Extract a query parameter value from a raw query string (percent-decoded).
pub(super) fn query_param(query: &str, name: &str) -> Option<String> {
    for pair in query.split('&') {
        if pair == name {
            return Some(String::new());
        }
        if let Some((k, v)) = pair.split_once('=') {
            if k == name {
                return Some(urlencoding::decode(v).ok()?.into_owned());
            }
        }
    }
    None
}

/// Extract ordered `<PartNumber>N</PartNumber>` integers from a CompleteMultipartUpload XML body.
pub(super) fn parse_complete_part_numbers(xml_body: &str) -> Vec<u32> {
    let mut parts = Vec::new();
    let mut rest = xml_body;
    while let Some(start) = rest.find("<PartNumber>") {
        let after = &rest[start + "<PartNumber>".len()..];
        let Some(end) = after.find("</PartNumber>") else {
            break;
        };
        if let Ok(n) = after[..end].trim().parse::<u32>() {
            if (1..=10_000).contains(&n) {
                parts.push(n);
            }
        }
        rest = &after[end + "</PartNumber>".len()..];
    }
    parts
}

/// `POST /{bucket}/{*key}?uploads` — initiate a new S3 multipart upload.
pub(super) async fn create_multipart(
    st: &AppState,
    bucket: &str,
    rel: &str,
    uri: &Uri,
) -> Response {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = MP_SEQ.fetch_add(1, Ordering::Relaxed);
    let upload_id = format!("mp-{ts}-{seq}");
    let Ok(dir) = upload_dir(&st.root, &upload_id) else {
        return xml_error(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", "invalid upload id", uri.path());
    };
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        return xml_error(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", &e.to_string(), uri.path());
    }

    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <InitiateMultipartUploadResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
         <Bucket>{}</Bucket><Key>{}</Key><UploadId>{}</UploadId>\
         </InitiateMultipartUploadResult>",
        escape_xml(bucket),
        escape_xml(rel),
        escape_xml(&upload_id),
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/xml")
        .body(Body::from(xml))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// `PUT /{bucket}/{*key}?partNumber=N&uploadId=ID` — stream one part to staging disk.
pub(super) async fn upload_part(
    st: &AppState,
    upload_id: &str,
    part_number: u32,
    body: Body,
    uri: &Uri,
) -> Response {
    if !(1..=10_000).contains(&part_number) {
        return xml_error(StatusCode::BAD_REQUEST, "InvalidArgument", "partNumber must be 1..=10000", uri.path());
    }
    let Ok(dir) = upload_dir(&st.root, upload_id) else {
        return xml_error(StatusCode::NOT_FOUND, "NoSuchUpload", "invalid uploadId", uri.path());
    };
    if !dir.is_dir() {
        return xml_error(StatusCode::NOT_FOUND, "NoSuchUpload", "upload session not found", uri.path());
    }

    let target = part_path(&dir, part_number);
    let tmp = dir.join(format!("part-{part_number:05}.tmp"));
    let file = match tokio::fs::File::create(&tmp).await {
        Ok(f) => f,
        Err(e) => return xml_error(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", &e.to_string(), uri.path()),
    };
    let mut writer = BufWriter::with_capacity(512 * 1024, file);
    let mut md5_hasher = Md5::new();
    let mut stream = body.into_data_stream();

    while let Some(chunk_res) = stream.next().await {
        let chunk = match chunk_res {
            Ok(c) => c,
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                return xml_error(StatusCode::BAD_REQUEST, "IncompleteBody", &e.to_string(), uri.path());
            }
        };
        if let Err(e) = writer.write_all(&chunk).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return xml_error(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", &e.to_string(), uri.path());
        }
        md5_hasher.update(&chunk);
        st.metrics.upload_bytes.fetch_add(chunk.len() as u64, Ordering::Relaxed);
    }

    if let Err(e) = writer.flush().await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return xml_error(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", &e.to_string(), uri.path());
    }
    if let Err(e) = tokio::fs::rename(&tmp, &target).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return xml_error(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", &e.to_string(), uri.path());
    }

    let md5_hex = hex::encode(md5_hasher.finalize());
    Response::builder()
        .status(StatusCode::OK)
        .header(header::ETAG, content_md5_etag(&md5_hex))
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// `POST /{bucket}/{*key}?uploadId=ID` — assemble parts into final object atomically.
pub(super) async fn complete_multipart(
    st: &AppState,
    bucket: &str,
    abs: &Path,
    rel: &str,
    upload_id: &str,
    body: Body,
    _headers: &HeaderMap,
    uri: &Uri,
) -> Response {
    let Ok(dir) = upload_dir(&st.root, upload_id) else {
        return xml_error(StatusCode::NOT_FOUND, "NoSuchUpload", "invalid uploadId", uri.path());
    };
    if !dir.is_dir() {
        return xml_error(StatusCode::NOT_FOUND, "NoSuchUpload", "upload session not found", uri.path());
    }

    let body_bytes = match axum::body::to_bytes(body, 2 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => return xml_error(StatusCode::BAD_REQUEST, "MalformedXML", &e.to_string(), uri.path()),
    };
    let mut part_nums = parse_complete_part_numbers(&String::from_utf8_lossy(&body_bytes));
    if part_nums.is_empty() {
        // Fallback: discover staged part files in ascending partNumber order.
        if let Ok(mut rd) = tokio::fs::read_dir(&dir).await {
            while let Ok(Some(entry)) = rd.next_entry().await {
                let name = entry.file_name().to_string_lossy().to_string();
                if let Some(num_str) = name.strip_prefix("part-") {
                    if let Ok(n) = num_str.parse::<u32>() {
                        part_nums.push(n);
                    }
                }
            }
        }
        part_nums.sort_unstable();
    }
    if part_nums.is_empty() {
        return xml_error(StatusCode::BAD_REQUEST, "InvalidPart", "no parts found to complete", uri.path());
    }

    if let Some(parent) = abs.parent() {
        if let Err(e) = tokio::fs::create_dir_all(parent).await {
            return xml_error(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", &e.to_string(), uri.path());
        }
    }
    let existed = tokio::fs::metadata(abs).await.is_ok();
    let tmp_final = PathBuf::from(format!(
        "{}{}{}-mp-{}",
        abs.display(),
        crate::TMP_MARKER,
        std::process::id(),
        MP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));

    let out_file = match tokio::fs::File::create(&tmp_final).await {
        Ok(f) => f,
        Err(e) => return xml_error(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", &e.to_string(), uri.path()),
    };
    let mut writer = BufWriter::with_capacity(1 << 20, out_file);
    let mut md5_hasher = Md5::new();
    let mut sha_hasher = Sha256::new();
    let mut total_size: u64 = 0;
    let mut buf = vec![0u8; 512 * 1024];

    for pnum in &part_nums {
        let pp = part_path(&dir, *pnum);
        let mut pf = match tokio::fs::File::open(&pp).await {
            Ok(f) => f,
            Err(_) => {
                let _ = tokio::fs::remove_file(&tmp_final).await;
                return xml_error(
                    StatusCode::BAD_REQUEST,
                    "InvalidPart",
                    &format!("missing uploaded part {pnum}"),
                    uri.path(),
                );
            }
        };
        loop {
            let n = match pf.read(&mut buf).await {
                Ok(n) => n,
                Err(e) => {
                    let _ = tokio::fs::remove_file(&tmp_final).await;
                    return xml_error(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", &e.to_string(), uri.path());
                }
            };
            if n == 0 {
                break;
            }
            if let Err(e) = writer.write_all(&buf[..n]).await {
                let _ = tokio::fs::remove_file(&tmp_final).await;
                return xml_error(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", &e.to_string(), uri.path());
            }
            md5_hasher.update(&buf[..n]);
            sha_hasher.update(&buf[..n]);
            total_size = total_size.saturating_add(n as u64);
        }
    }

    if let Err(e) = writer.flush().await {
        let _ = tokio::fs::remove_file(&tmp_final).await;
        return xml_error(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", &e.to_string(), uri.path());
    }
    if let Err(e) = writer.get_ref().sync_all().await {
        let _ = tokio::fs::remove_file(&tmp_final).await;
        return xml_error(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", &e.to_string(), uri.path());
    }
    drop(writer);

    let md5_hex = hex::encode(md5_hasher.finalize());
    let sha_hex = hex::encode(sha_hasher.finalize());
    if let Err(e) = st.dedup.commit_temp(&tmp_final, abs, total_size, &sha_hex).await {
        let _ = tokio::fs::remove_file(&tmp_final).await;
        return xml_error(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", &e.to_string(), uri.path());
    }
    let _ = tokio::fs::remove_dir_all(&dir).await;

    if let Ok(m) = tokio::fs::metadata(abs).await {
        let mtime = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        st.checksum_cache
            .insert_both(abs, total_size, mtime, md5_hex.clone(), sha_hex)
            .await;
    }
    st.invalidate_caches(abs).await;
    st.metrics.s3_puts.fetch_add(1, Ordering::Relaxed);
    st.metrics.objects_written.fetch_add(1, Ordering::Relaxed);
    let kind = if existed { events::UPDATED } else { events::CREATED };
    st.publish(kind, rel, false, Some(total_size), None);
    if let Some(cluster) = &st.cluster {
        cluster.clone().replicate_put_bg(rel.to_string(), abs.to_path_buf());
    }
    tracing::info!(kind, path = %rel, size = total_size, parts = part_nums.len(), "s3 multipart object completed");

    let meta = tokio::fs::metadata(abs).await.ok();
    let etag = meta
        .as_ref()
        .map(strong_etag)
        .unwrap_or_else(|| content_md5_etag(&md5_hex));
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <CompleteMultipartUploadResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
         <Bucket>{}</Bucket><Key>{}</Key><ETag>{}</ETag>\
         </CompleteMultipartUploadResult>",
        escape_xml(bucket),
        escape_xml(rel),
        escape_xml(&etag),
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/xml")
        .header(header::ETAG, etag)
        .body(Body::from(xml))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// `DELETE /{bucket}/{*key}?uploadId=ID` — abort an in-progress multipart upload.
pub(super) async fn abort_multipart(st: &AppState, upload_id: &str, uri: &Uri) -> Response {
    let Ok(dir) = upload_dir(&st.root, upload_id) else {
        return xml_error(StatusCode::NOT_FOUND, "NoSuchUpload", "invalid uploadId", uri.path());
    };
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::NO_CONTENT.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_part_numbers_from_complete_xml() {
        let xml = r#"<CompleteMultipartUpload>
            <Part><PartNumber>1</PartNumber><ETag>"aaa"</ETag></Part>
            <Part><PartNumber>2</PartNumber><ETag>"bbb"</ETag></Part>
            <Part><PartNumber>3</PartNumber><ETag>"ccc"</ETag></Part>
        </CompleteMultipartUpload>"#;
        assert_eq!(parse_complete_part_numbers(xml), vec![1, 2, 3]);
    }

    #[test]
    fn extracts_multipart_query_params() {
        assert_eq!(query_param("uploads", "uploads"), Some(String::new()));
        assert_eq!(query_param("partNumber=2&uploadId=mp-123", "partNumber"), Some("2".to_string()));
        assert_eq!(query_param("partNumber=2&uploadId=mp-123", "uploadId"), Some("mp-123".to_string()));
    }
}
