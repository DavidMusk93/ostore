#!/usr/bin/env python3
"""ostore-xfer.py — Resumable, parallel chunked download & multipart upload CLI for ostore.

Zero external dependencies (Python 3 stdlib only). Supports:
  - Parallel HTTP Range chunked downloads with automatic resume (.ostore-part + .ostore-state.json)
  - Per-chunk timeout, retry with exponential backoff, and If-Range ETag validation
  - Full SHA-256 verification on download completion
  - Parallel resumable multipart uploads via POST /api/uploads + PUT /api/uploads/{id}/parts/{n}
  - SOCKS5 / HTTP proxy support (automatically uses curl when socks5:// or socks5h:// proxy is given,
    or when --use-curl is passed, so cc-tunnel / 2080 SOCKS works out of the box)

Usage:
  export OSTORE_URL="https://cc.guohuasun.com/ostore"
  export OSTORE_TOKEN="..."

  # Resumable parallel download (auto-resumes if interrupted!)
  ./scripts/ostore-xfer.py get clipvault/models/bundle.tar ./bundle.tar -j 6 -c 4M

  # Download through local SOCKS5 proxy (e.g. 127.0.0.1:2080)
  ./scripts/ostore-xfer.py get clipvault/models/bundle.tar ./bundle.tar --proxy socks5h://127.0.0.1:2080 -j 6

  # Resumable parallel multipart upload (auto-resumes if interrupted!)
  ./scripts/ostore-xfer.py put ./bundle.tar clipvault/models/bundle.tar -j 4 -c 8M
"""

from __future__ import annotations

import argparse
import base64
import concurrent.futures
import fnmatch
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Dict, List, Optional, Tuple


def parse_size(spec: str) -> int:
    s = spec.strip().upper()
    mult = 1
    for suffix, m in (("G", 1024**3), ("M", 1024**2), ("K", 1024)):
        if s.endswith(suffix + "B"):
            mult = m
            s = s[:-2]
            break
        if s.endswith(suffix):
            mult = m
            s = s[:-1]
            break
    val = int(float(s) * mult)
    if val <= 0:
        raise ValueError(f"invalid size: {spec}")
    return val


def fmt_bytes(n: float) -> str:
    for unit in ("B", "KiB", "MiB", "GiB", "TiB"):
        if abs(n) < 1024.0 or unit == "TiB":
            return f"{n:.1f} {unit}" if unit != "B" else f"{int(n)} B"
        n /= 1024.0
    return f"{n:.1f} TiB"


def encode_remote_path(remote_path: str) -> str:
    clean = remote_path.lstrip("/")
    return "/".join(urllib.parse.quote(seg, safe="") for seg in clean.split("/") if seg)


class HttpClient:
    """Thin HTTP client supporting both stdlib urllib and curl (for SOCKS5 / HTTP2)."""

    def __init__(self, base_url: str, token: str, proxy: Optional[str], timeout: int, use_curl: bool):
        self.base_url = base_url.rstrip("/")
        self.token = token
        self.proxy = proxy
        self.timeout = timeout
        self.use_curl = use_curl or bool(proxy and proxy.lower().startswith("socks"))
        if self.use_curl and not shutil.which("curl"):
            raise RuntimeError("curl is required for SOCKS proxy or --use-curl mode, but was not found in PATH")

    def _auth_header(self) -> Dict[str, str]:
        return {"Authorization": f"Bearer {self.token}"} if self.token else {}

    def request(
        self,
        method: str,
        path: str,
        headers: Optional[Dict[str, str]] = None,
        data: Optional[bytes] = None,
        timeout: Optional[int] = None,
    ) -> Tuple[int, Dict[str, str], bytes]:
        url = f"{self.base_url}{path}"
        hdrs = self._auth_header()
        if headers:
            hdrs.update(headers)
        t = timeout or self.timeout

        if self.use_curl:
            return self._curl_request(method, url, hdrs, data, t)
        return self._urllib_request(method, url, hdrs, data, t)

    def _urllib_request(
        self,
        method: str,
        url: str,
        headers: Dict[str, str],
        data: Optional[bytes],
        timeout: int,
    ) -> Tuple[int, Dict[str, str], bytes]:
        req = urllib.request.Request(url, data=data, headers=headers, method=method)
        handlers = []
        if self.proxy:
            handlers.append(urllib.request.ProxyHandler({"http": self.proxy, "https": self.proxy}))
        opener = urllib.request.build_opener(*handlers)
        try:
            with opener.open(req, timeout=timeout) as resp:
                body = b"" if method == "HEAD" else resp.read()
                resp_hdrs = {k.lower(): v for k, v in resp.headers.items()}
                return resp.status, resp_hdrs, body
        except urllib.error.HTTPError as e:
            body = e.read() if e.fp else b""
            resp_hdrs = {k.lower(): v for k, v in e.headers.items()} if e.headers else {}
            return e.code, resp_hdrs, body

    def _curl_request(
        self,
        method: str,
        url: str,
        headers: Dict[str, str],
        data: Optional[bytes],
        timeout: int,
    ) -> Tuple[int, Dict[str, str], bytes]:
        hdr_fd, hdr_path = tempfile.mkstemp(prefix="ostore-hdr-")
        os.close(hdr_fd)
        body_fd, body_path = tempfile.mkstemp(prefix="ostore-body-")
        os.close(body_fd)
        data_path = None
        try:
            cmd = [
                "curl",
                "-sS",
                "-X",
                method,
                "--max-time",
                str(timeout),
                "--connect-timeout",
                str(min(15, timeout)),
                "-D",
                hdr_path,
                "-o",
                body_path,
                "-w",
                "%{http_code}",
            ]
            if method == "HEAD":
                cmd.append("--head")
            if self.proxy:
                cmd.extend(["--proxy", self.proxy])
            for k, v in headers.items():
                cmd.extend(["-H", f"{k}: {v}"])
            if data is not None:
                d_fd, data_path = tempfile.mkstemp(prefix="ostore-in-")
                with os.fdopen(d_fd, "wb") as f:
                    f.write(data)
                cmd.extend(["--data-binary", f"@{data_path}"])
            cmd.append(url)
            res = subprocess.run(cmd, capture_output=True, text=True)
            if res.returncode != 0:
                raise RuntimeError(f"curl failed ({res.returncode}): {res.stderr.strip()}")
            status = int(res.stdout.strip() or "0")
            resp_hdrs: Dict[str, str] = {}
            with open(hdr_path, "r", encoding="utf-8", errors="replace") as hf:
                for line in hf:
                    line = line.strip()
                    if not line or line.upper().startswith("HTTP/"):
                        continue
                    if ":" in line:
                        k, v = line.split(":", 1)
                        resp_hdrs[k.strip().lower()] = v.strip()
            body = b""
            if method != "HEAD":
                with open(body_path, "rb") as bf:
                    body = bf.read()
            return status, resp_hdrs, body
        finally:
            for p in (hdr_path, body_path, data_path):
                if p and os.path.exists(p):
                    try:
                        os.unlink(p)
                    except OSError:
                        pass


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        while True:
            buf = f.read(1024 * 1024)
            if not buf:
                break
            h.update(buf)
    return h.hexdigest()


class Progress:
    def __init__(self, total: int, label: str, initial: int = 0):
        self.total = max(total, 1)
        self.label = label
        self.done = initial
        self.initial = initial
        self.start = time.monotonic()
        self.lock = threading.Lock()
        self._last_print = 0.0

    def add(self, n: int, force: bool = False) -> None:
        with self.lock:
            self.done += n
            now = time.monotonic()
            if not force and now - self._last_print < 0.25 and self.done < self.total:
                return
            self._last_print = now
            elapsed = max(now - self.start, 0.001)
            session_bytes = max(self.done - self.initial, 0)
            speed = session_bytes / elapsed
            pct = min(100.0, (self.done / self.total) * 100.0)
            eta = (self.total - self.done) / speed if speed > 1 else 0
            sys.stderr.write(
                f"\r{self.label}: {pct:5.1f}%  {fmt_bytes(self.done)} / {fmt_bytes(self.total)}  "
                f"{fmt_bytes(speed)}/s  ETA {int(eta)}s   "
            )
            sys.stderr.flush()

    def finish(self) -> None:
        self.add(0, force=True)
        sys.stderr.write("\n")
        sys.stderr.flush()


def cmd_get(client: HttpClient, args: argparse.Namespace) -> int:
    remote = args.remote.lstrip("/")
    enc_remote = encode_remote_path(remote)
    local = Path(args.local) if args.local else Path(os.path.basename(remote) or "download.bin")
    local.parent.mkdir(parents=True, exist_ok=True)
    part_file = Path(str(local) + ".ostore-part")
    state_file = Path(str(local) + ".ostore-state.json")

    status, hdrs, _ = client.request("HEAD", f"/api/files/{enc_remote}")
    if status != 200:
        print(f"error: HEAD /api/files/{remote} returned HTTP {status}", file=sys.stderr)
        return 1

    size = int(hdrs.get("content-length", "0"))
    etag = hdrs.get("etag", "")
    expected_sha256 = hdrs.get("x-checksum-sha256", "")
    chunk_size = parse_size(args.chunk_size)

    if size == 0:
        local.write_bytes(b"")
        print(f"Downloaded empty file -> {local}")
        return 0

    num_chunks = (size + chunk_size - 1) // chunk_size
    done_chunks: set[int] = set()

    if state_file.exists() and part_file.exists() and not args.no_resume:
        try:
            st = json.loads(state_file.read_text(encoding="utf-8"))
            if (
                st.get("size") == size
                and st.get("etag") == etag
                and st.get("chunk_size") == chunk_size
            ):
                done_chunks = set(st.get("done_chunks", []))
                print(
                    f"Resuming {remote}: {len(done_chunks)}/{num_chunks} chunks already downloaded",
                    file=sys.stderr,
                )
            else:
                print("Remote object changed (ETag/size mismatch); starting fresh download", file=sys.stderr)
        except Exception:
            done_chunks = set()

    if not part_file.exists() or part_file.stat().st_size != size:
        with open(part_file, "wb") as f:
            f.truncate(size)
        done_chunks = set()

    state_lock = threading.Lock()
    file_lock = threading.Lock()
    etag_changed = threading.Event()

    def save_state() -> None:
        tmp_st = Path(str(state_file) + ".tmp")
        payload = {
            "remote": remote,
            "size": size,
            "etag": etag,
            "chunk_size": chunk_size,
            "done_chunks": sorted(done_chunks),
        }
        tmp_st.write_text(json.dumps(payload), encoding="utf-8")
        os.replace(tmp_st, state_file)

    initial_bytes = sum(
        min(chunk_size, size - i * chunk_size) for i in done_chunks if 0 <= i < num_chunks
    )
    progress = Progress(size, f"GET {os.path.basename(remote)}", initial=initial_bytes)

    pending = [i for i in range(num_chunks) if i not in done_chunks]
    fd = os.open(str(part_file), os.O_RDWR)

    def fetch_chunk(idx: int) -> None:
        start = idx * chunk_size
        end = min(size - 1, start + chunk_size - 1)
        expected_len = end - start + 1
        req_hdrs = {"Range": f"bytes={start}-{end}"}
        if etag:
            req_hdrs["If-Range"] = etag

        last_err: Optional[Exception] = None
        for attempt in range(1, args.retries + 1):
            if etag_changed.is_set():
                return
            try:
                st_code, _, body = client.request("GET", f"/api/files/{enc_remote}", headers=req_hdrs)
                if st_code == 200 and etag:
                    etag_changed.set()
                    raise RuntimeError("remote object changed during download (If-Range triggered 200)")
                if st_code != 206:
                    raise RuntimeError(f"unexpected HTTP {st_code} for chunk {idx}")
                if len(body) != expected_len:
                    raise RuntimeError(f"short read for chunk {idx}: got {len(body)}, expected {expected_len}")
                with file_lock:
                    os.lseek(fd, start, os.SEEK_SET)
                    written = 0
                    while written < len(body):
                        n = os.write(fd, body[written:])
                        written += n
                with state_lock:
                    done_chunks.add(idx)
                    save_state()
                progress.add(expected_len)
                return
            except Exception as e:
                last_err = e
                if attempt < args.retries and not etag_changed.is_set():
                    backoff = min(15.0, 0.5 * (2 ** (attempt - 1)))
                    time.sleep(backoff)
        raise RuntimeError(f"chunk {idx} ({start}-{end}) failed after {args.retries} attempts: {last_err}")

    try:
        with concurrent.futures.ThreadPoolExecutor(max_workers=args.concurrency) as pool:
            futs = [pool.submit(fetch_chunk, idx) for idx in pending]
            for fut in concurrent.futures.as_completed(futs):
                fut.result()
    finally:
        os.fsync(fd)
        os.close(fd)

    progress.finish()

    if not args.no_verify:
        if not expected_sha256:
            st_code, _, stat_body = client.request(
                "GET", f"/api/stat?path={urllib.parse.quote(remote)}&checksums=1"
            )
            if st_code == 200:
                expected_sha256 = json.loads(stat_body.decode("utf-8")).get("sha256", "")
        if expected_sha256:
            actual = sha256_file(part_file)
            if actual != expected_sha256:
                print(
                    f"error: SHA-256 mismatch! expected {expected_sha256}, got {actual}",
                    file=sys.stderr,
                )
                return 2

    os.replace(part_file, local)
    if state_file.exists():
        state_file.unlink()
    print(f"OK: {remote} -> {local} ({fmt_bytes(size)})")
    return 0


def cmd_put(client: HttpClient, args: argparse.Namespace) -> int:
    local = Path(args.local)
    if not local.is_file():
        print(f"error: local file not found: {local}", file=sys.stderr)
        return 1

    remote = args.remote.lstrip("/")
    size = local.stat().st_size
    mtime_ns = local.stat().st_mtime_ns
    chunk_size = parse_size(args.chunk_size)
    state_file = Path(str(local) + ".ostore-upload.json")

    print(f"Computing SHA-256 of {local.name} ({fmt_bytes(size)})...", file=sys.stderr)
    full_sha256 = sha256_file(local)

    upload_id: Optional[str] = None
    uploaded_parts: Dict[int, Dict[str, object]] = {}

    if state_file.exists() and not args.no_resume:
        try:
            st = json.loads(state_file.read_text(encoding="utf-8"))
            if (
                st.get("remote") == remote
                and st.get("size") == size
                and st.get("mtime_ns") == mtime_ns
                and st.get("chunk_size") == chunk_size
                and st.get("upload_id")
            ):
                cid = st["upload_id"]
                sc, _, body = client.request("GET", f"/api/uploads/{cid}")
                if sc == 200:
                    info = json.loads(body.decode("utf-8"))
                    upload_id = cid
                    for p in info.get("uploaded_parts", []):
                        uploaded_parts[int(p["part"])] = p
                    print(
                        f"Resuming multipart upload {upload_id}: {len(uploaded_parts)} parts already on server",
                        file=sys.stderr,
                    )
        except Exception:
            upload_id = None

    if not upload_id:
        init_payload = json.dumps(
            {
                "path": remote,
                "size": size,
                "chunk_size": chunk_size,
                "sha256": full_sha256,
            }
        ).encode("utf-8")
        sc, _, body = client.request(
            "POST",
            "/api/uploads",
            headers={"Content-Type": "application/json"},
            data=init_payload,
        )
        if sc != 200:
            print(f"error: POST /api/uploads failed (HTTP {sc}): {body.decode('utf-8', 'replace')}", file=sys.stderr)
            return 1
        info = json.loads(body.decode("utf-8"))
        upload_id = info["upload_id"]
        chunk_size = int(info["chunk_size"])
        state_file.write_text(
            json.dumps(
                {
                    "upload_id": upload_id,
                    "remote": remote,
                    "size": size,
                    "mtime_ns": mtime_ns,
                    "chunk_size": chunk_size,
                }
            ),
            encoding="utf-8",
        )

    num_parts = max(1, (size + chunk_size - 1) // chunk_size)
    initial_bytes = sum(int(p.get("size", 0)) for p in uploaded_parts.values())
    progress = Progress(max(size, 1), f"PUT {local.name}", initial=initial_bytes)
    pending = [p for p in range(1, num_parts + 1) if p not in uploaded_parts]

    def upload_part(part_num: int) -> None:
        offset = (part_num - 1) * chunk_size
        length = min(chunk_size, max(size - offset, 0))
        with open(local, "rb") as f:
            f.seek(offset)
            chunk = f.read(length)
        part_sha = hashlib.sha256(chunk).hexdigest()
        last_err: Optional[Exception] = None
        for attempt in range(1, args.retries + 1):
            try:
                sc, _, body = client.request(
                    "PUT",
                    f"/api/uploads/{upload_id}/parts/{part_num}",
                    headers={
                        "Content-Type": "application/octet-stream",
                        "X-Content-Sha256": part_sha,
                    },
                    data=chunk,
                )
                if sc != 200:
                    raise RuntimeError(f"HTTP {sc}: {body.decode('utf-8', 'replace')}")
                progress.add(len(chunk))
                return
            except Exception as e:
                last_err = e
                if attempt < args.retries:
                    time.sleep(min(15.0, 0.5 * (2 ** (attempt - 1))))
        raise RuntimeError(f"part {part_num} failed after {args.retries} attempts: {last_err}")

    with concurrent.futures.ThreadPoolExecutor(max_workers=args.concurrency) as pool:
        futs = [pool.submit(upload_part, p) for p in pending]
        for fut in concurrent.futures.as_completed(futs):
            fut.result()

    progress.finish()

    comp_payload = json.dumps(
        {"parts": list(range(1, num_parts + 1)), "sha256": full_sha256}
    ).encode("utf-8")
    sc, _, body = client.request(
        "POST",
        f"/api/uploads/{upload_id}/complete",
        headers={"Content-Type": "application/json"},
        data=comp_payload,
        timeout=max(args.timeout, 120),
    )
    if sc != 200:
        print(f"error: complete failed (HTTP {sc}): {body.decode('utf-8', 'replace')}", file=sys.stderr)
        return 1

    if state_file.exists():
        state_file.unlink()
    res = json.loads(body.decode("utf-8"))
    print(f"OK: {local} -> {res['path']} ({fmt_bytes(res['size'])}, sha256={res['sha256'][:12]}...)")
    return 0


def _sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        while True:
            b = f.read(1024 * 1024)
            if not b:
                break
            h.update(b)
    return h.hexdigest()


def _list_remote_files(client: HttpClient, prefix: str, include_sha: bool = True) -> List[Dict]:
    q = {
        "path": prefix.strip("/"),
        "recursive": "1",
        "type": "file",
        "missing_ok": "1",
        "format": "ndjson",
        "fields": "path,size,mtime,sha256" if include_sha else "path,size,mtime",
    }
    qs = urllib.parse.urlencode(q)
    sc, hdrs, body = client.request("GET", f"/api/list?{qs}")
    if sc == 404:
        return []
    if sc != 200:
        raise RuntimeError(f"list failed (HTTP {sc}): {body.decode('utf-8', 'replace')}")
    ct = hdrs.get("content-type", "")
    text = body.decode("utf-8", "replace")
    if "ndjson" in ct:
        return [json.loads(line) for line in text.splitlines() if line.strip()]
    data = json.loads(text)
    return [e for e in data.get("entries", []) if e.get("type", "file") == "file"]


def _upload_chunked(client: HttpClient, local: Path, remote_path: str, chunk_size: int = 1024 * 1024) -> Tuple[bool, int]:
    """Upload a large file via P4 chunked CAS + X-Chunk-Manifest. Returns (used_chunked, bytes_uploaded)."""
    chunks_meta: List[Dict] = []
    chunk_offsets: Dict[str, Tuple[int, int]] = {}
    full_hasher = hashlib.sha256()
    offset = 0
    with open(local, "rb") as f:
        while True:
            buf = f.read(chunk_size)
            if not buf:
                break
            full_hasher.update(buf)
            csha = hashlib.sha256(buf).hexdigest()
            chunks_meta.append({"sha256": csha, "size": len(buf)})
            chunk_offsets.setdefault(csha, (offset, len(buf)))
            offset += len(buf)
    full_sha = full_hasher.hexdigest()
    unique_digests = list(chunk_offsets.keys())
    sc, _, body = client.request(
        "POST",
        "/api/cas/chunks/exists",
        headers={"Content-Type": "application/json"},
        data=json.dumps({"digests": unique_digests}).encode("utf-8"),
    )
    if sc == 404:
        return False, 0
    if sc != 200:
        raise RuntimeError(f"chunks/exists failed (HTTP {sc}): {body.decode('utf-8', 'replace')}")
    missing = json.loads(body.decode("utf-8")).get("missing", [])
    bytes_sent = 0
    with open(local, "rb") as f:
        for csha in missing:
            off, length = chunk_offsets[csha]
            f.seek(off)
            chunk_bytes = f.read(length)
            psc, _, pbody = client.request(
                "PUT",
                f"/api/cas/chunks/{csha}",
                headers={"Content-Type": "application/octet-stream"},
                data=chunk_bytes,
            )
            if psc != 200:
                raise RuntimeError(f"PUT chunk {csha} failed (HTTP {psc}): {pbody.decode('utf-8', 'replace')}")
            bytes_sent += len(chunk_bytes)

    manifest = {
        "chunk_size": chunk_size,
        "chunks": chunks_meta,
        "sha256": full_sha,
    }
    enc = encode_remote_path(remote_path)
    msc, _, mbody = client.request(
        "PUT",
        f"/api/files/{enc}",
        headers={
            "Content-Type": "application/json",
            "X-Chunk-Manifest": "1",
        },
        data=json.dumps(manifest).encode("utf-8"),
    )
    if msc != 200:
        raise RuntimeError(f"X-Chunk-Manifest PUT failed (HTTP {msc}): {mbody.decode('utf-8', 'replace')}")
    return True, bytes_sent


def cmd_sync(client: HttpClient, args: argparse.Namespace) -> int:
    local_root = Path(args.local_dir).resolve()
    if not local_root.is_dir():
        print(f"error: local_dir is not a directory: {local_root}", file=sys.stderr)
        return 1
    remote_prefix = args.remote_prefix.strip("/")
    excludes = args.exclude or []
    batch_max = parse_size(args.batch_max_size)
    chunked_threshold = parse_size(args.chunked_threshold)

    # 1. Scan local tree
    local_files: Dict[str, Path] = {}
    for dirpath, dirnames, filenames in os.walk(local_root):
        dirnames[:] = [d for d in dirnames if not any(fnmatch.fnmatch(d, pat) for pat in excludes)]
        for fn in filenames:
            full = Path(dirpath) / fn
            rel = full.relative_to(local_root).as_posix()
            if any(fnmatch.fnmatch(rel, pat) or fnmatch.fnmatch(fn, pat) for pat in excludes):
                continue
            local_files[rel] = full

    # 2. Fetch remote tree
    remote_entries = _list_remote_files(client, remote_prefix, include_sha=True)
    remote_map: Dict[str, Dict] = {}
    pfx = f"{remote_prefix}/" if remote_prefix else ""
    for e in remote_entries:
        p = e["path"]
        rel = p[len(pfx):] if pfx and p.startswith(pfx) else p
        remote_map[rel] = e

    uploaded = 0
    linked = 0
    skipped = 0
    deleted = 0
    bytes_transferred = 0
    bytes_saved = 0
    lock = threading.Lock()

    to_batch: List[Tuple[str, Path, str, int]] = []
    to_upload: List[Tuple[str, Path, str, int]] = []

    for rel, lpath in sorted(local_files.items()):
        lsize = lpath.stat().st_size
        lsha = _sha256_file(lpath)
        rem = remote_map.get(rel)
        if rem and rem.get("size") == lsize and rem.get("sha256") == lsha:
            skipped += 1
            bytes_saved += lsize
            continue
        rpath = f"{pfx}{rel}"
        if lsize <= batch_max:
            to_batch.append((rpath, lpath, lsha, lsize))
        else:
            to_upload.append((rpath, lpath, lsha, lsize))

    # 3. Handle small files in batches (probing CAS for link_sha256 when size > 0)
    if args.dry_run:
        for rpath, _, _, sz in to_batch + to_upload:
            print(f"[dry-run] PUT {rpath} ({fmt_bytes(sz)})")
        uploaded = len(to_batch) + len(to_upload)
    else:
        batch_objs: List[Dict] = []
        batch_bytes = 0
        batch_meta: List[Tuple[bool, int]] = []

        def flush_batch() -> None:
            nonlocal batch_objs, batch_bytes, batch_meta, uploaded, linked, bytes_transferred, bytes_saved
            if not batch_objs:
                return
            sc, _, body = client.request(
                "POST",
                "/api/batch",
                headers={"Content-Type": "application/json"},
                data=json.dumps({"objects": batch_objs}).encode("utf-8"),
            )
            if sc != 200:
                raise RuntimeError(f"batch failed (HTTP {sc}): {body.decode('utf-8', 'replace')}")
            for is_link, sz in batch_meta:
                if is_link:
                    linked += 1
                    bytes_saved += sz
                else:
                    uploaded += 1
                    bytes_transferred += sz
            batch_objs = []
            batch_bytes = 0
            batch_meta = []

        for rpath, lpath, lsha, lsize in to_batch:
            use_link = False
            if lsize > 0:
                hsc, _, _ = client.request("HEAD", f"/api/cas/{lsha}")
                use_link = hsc == 200
            if use_link:
                entry = {"path": rpath, "link_sha256": lsha}
                add_bytes = 0
            else:
                raw = lpath.read_bytes()
                entry = {"path": rpath, "data_b64": base64.b64encode(raw).decode("ascii")}
                add_bytes = len(raw)
            if len(batch_objs) >= 200 or batch_bytes + add_bytes > 12 * 1024 * 1024:
                flush_batch()
            batch_objs.append(entry)
            batch_bytes += add_bytes
            batch_meta.append((use_link, lsize))
        flush_batch()

        # 4. Handle larger files concurrently (CAS link -> chunked CAS -> plain PUT)
        def upload_one(item: Tuple[str, Path, str, int]) -> None:
            nonlocal uploaded, linked, bytes_transferred, bytes_saved
            rpath, lpath, lsha, lsize = item
            enc = encode_remote_path(rpath)
            if lsize > 0:
                hsc, _, _ = client.request("HEAD", f"/api/cas/{lsha}")
                if hsc == 200:
                    lsc, _, lbody = client.request(
                        "PUT",
                        f"/api/files/{enc}",
                        headers={"X-Link-Sha256": lsha},
                        data=b"",
                    )
                    if lsc == 200:
                        with lock:
                            linked += 1
                            bytes_saved += lsize
                        return
            if lsize >= chunked_threshold:
                ok, sent = _upload_chunked(client, lpath, rpath)
                if ok:
                    with lock:
                        uploaded += 1
                        bytes_transferred += sent
                        bytes_saved += max(0, lsize - sent)
                    return
            data = lpath.read_bytes()
            psc, _, pbody = client.request(
                "PUT",
                f"/api/files/{enc}",
                headers={
                    "Content-Type": "application/octet-stream",
                    "X-Content-Sha256": lsha,
                    "X-Skip-If-Same": "1",
                },
                data=data,
            )
            if psc != 200:
                raise RuntimeError(f"PUT {rpath} failed (HTTP {psc}): {pbody.decode('utf-8', 'replace')}")
            with lock:
                uploaded += 1
                bytes_transferred += lsize

        if to_upload:
            with concurrent.futures.ThreadPoolExecutor(max_workers=args.concurrency) as pool:
                futs = [pool.submit(upload_one, it) for it in to_upload]
                for fut in concurrent.futures.as_completed(futs):
                    fut.result()

    # 5. Optional --delete + server-side prune
    if args.delete:
        extras = sorted(set(remote_map.keys()) - set(local_files.keys()))
        for rel in extras:
            rpath = f"{pfx}{rel}"
            if args.dry_run:
                print(f"[dry-run] DELETE {rpath}")
                deleted += 1
            else:
                enc = encode_remote_path(rpath)
                dsc, _, dbody = client.request("DELETE", f"/api/files/{enc}?idempotent=1")
                if dsc != 200:
                    raise RuntimeError(f"DELETE {rpath} failed (HTTP {dsc}): {dbody.decode('utf-8', 'replace')}")
                deleted += 1
        if extras and not args.dry_run:
            qs = urllib.parse.urlencode({"path": remote_prefix})
            client.request("POST", f"/api/prune?{qs}")

    print(
        f"SYNC OK: uploaded={uploaded} linked={linked} skipped={skipped} deleted={deleted} "
        f"transferred={fmt_bytes(bytes_transferred)} saved={fmt_bytes(bytes_saved)}"
    )
    return 0


def cmd_restore(client: HttpClient, args: argparse.Namespace) -> int:
    remote_prefix = args.remote_prefix.strip("/")
    local_root = Path(args.local_dir).resolve()
    local_root.mkdir(parents=True, exist_ok=True)
    pfx = f"{remote_prefix}/" if remote_prefix else ""

    remote_entries = _list_remote_files(client, remote_prefix, include_sha=True)
    downloaded = 0
    skipped = 0
    bytes_transferred = 0
    lock = threading.Lock()
    remote_rels = set()

    def restore_one(e: Dict) -> None:
        nonlocal downloaded, skipped, bytes_transferred
        rpath = e["path"]
        rel = rpath[len(pfx):] if pfx and rpath.startswith(pfx) else rpath
        dest = local_root / rel
        rsize = int(e.get("size", 0))
        rsha = e.get("sha256")
        if dest.is_file() and dest.stat().st_size == rsize:
            if not rsha or _sha256_file(dest) == rsha:
                with lock:
                    skipped += 1
                return
        if args.dry_run:
            print(f"[dry-run] GET {rpath} -> {dest} ({fmt_bytes(rsize)})")
            with lock:
                downloaded += 1
            return
        dest.parent.mkdir(parents=True, exist_ok=True)
        enc = encode_remote_path(rpath)
        sc, _, body = client.request("GET", f"/api/files/{enc}")
        if sc != 200:
            raise RuntimeError(f"GET {rpath} failed (HTTP {sc}): {body.decode('utf-8', 'replace')}")
        if not args.no_verify and rsha:
            got = hashlib.sha256(body).hexdigest()
            if got != rsha:
                raise RuntimeError(f"SHA-256 mismatch on {rpath}: expected {rsha}, got {got}")
        tmp = dest.with_name(f".{dest.name}.ostore-restore-{os.getpid()}-{threading.get_ident()}")
        tmp.write_bytes(body)
        os.replace(tmp, dest)
        with lock:
            downloaded += 1
            bytes_transferred += len(body)

    for e in remote_entries:
        rpath = e["path"]
        rel = rpath[len(pfx):] if pfx and rpath.startswith(pfx) else rpath
        remote_rels.add(rel)

    with concurrent.futures.ThreadPoolExecutor(max_workers=args.concurrency) as pool:
        futs = [pool.submit(restore_one, e) for e in remote_entries]
        for fut in concurrent.futures.as_completed(futs):
            fut.result()

    deleted = 0
    if args.delete:
        for dirpath, _, filenames in os.walk(local_root, topdown=False):
            for fn in filenames:
                full = Path(dirpath) / fn
                rel = full.relative_to(local_root).as_posix()
                if rel not in remote_rels:
                    if args.dry_run:
                        print(f"[dry-run] REMOVE {full}")
                    else:
                        full.unlink()
                    deleted += 1

    print(
        f"RESTORE OK: downloaded={downloaded} skipped={skipped} deleted={deleted} "
        f"transferred={fmt_bytes(bytes_transferred)}"
    )
    return 0


def cmd_ls(client: HttpClient, args: argparse.Namespace) -> int:
    q = {"path": (args.remote_prefix or "").strip("/"), "missing_ok": "1"}
    if args.recursive:
        q["recursive"] = "1"
    sc, _, body = client.request("GET", f"/api/list?{urllib.parse.urlencode(q)}")
    if sc != 200:
        print(f"error: HTTP {sc}: {body.decode('utf-8', 'replace')}", file=sys.stderr)
        return 1
    if args.json:
        print(body.decode("utf-8"))
        return 0
    data = json.loads(body.decode("utf-8"))
    for e in data.get("entries", []):
        kind = "d" if e["type"] == "dir" else "-"
        sz = fmt_bytes(e.get("size", 0))
        print(f"{kind}  {sz:>10}  {e.get('mtime', '')[:19]}  {e['path']}")
    return 0


def cmd_rm(client: HttpClient, args: argparse.Namespace) -> int:
    clean = args.remote_path.strip("/")
    if args.recursive:
        qs = urllib.parse.urlencode({"path": clean, "recursive": "1", "idempotent": "1"})
        sc, _, body = client.request("DELETE", f"/api/dir?{qs}")
    else:
        enc = encode_remote_path(clean)
        sc, _, body = client.request("DELETE", f"/api/files/{enc}?idempotent=1")
    if sc != 200:
        print(f"error: HTTP {sc}: {body.decode('utf-8', 'replace')}", file=sys.stderr)
        return 1
    print(body.decode("utf-8"))
    return 0


def cmd_prune(client: HttpClient, args: argparse.Namespace) -> int:
    q = {"path": (args.remote_prefix or "").strip("/")}
    if args.dry_run:
        q["dry_run"] = "1"
    sc, _, body = client.request("POST", f"/api/prune?{urllib.parse.urlencode(q)}")
    if sc != 200:
        print(f"error: HTTP {sc}: {body.decode('utf-8', 'replace')}", file=sys.stderr)
        return 1
    print(body.decode("utf-8"))
    return 0


def cmd_freshness(client: HttpClient, args: argparse.Namespace) -> int:
    q = {"prefix": (args.remote_prefix or "").strip("/")}
    if args.max_age is not None:
        q["max_age_sec"] = str(args.max_age)
    if args.suffix:
        q["suffix"] = args.suffix
    sc, _, body = client.request("GET", f"/api/freshness?{urllib.parse.urlencode(q)}")
    if sc != 200:
        print(f"error: HTTP {sc}: {body.decode('utf-8', 'replace')}", file=sys.stderr)
        return 1
    data = json.loads(body.decode("utf-8"))
    print(json.dumps(data, indent=2))
    return 1 if data.get("stale") else 0


def main() -> int:
    common = argparse.ArgumentParser(add_help=False)
    common.add_argument("--url", default=argparse.SUPPRESS, help="ostore base URL (env: OSTORE_URL)")
    common.add_argument("--token", default=argparse.SUPPRESS, help="Bearer token (env: OSTORE_TOKEN)")
    common.add_argument("--proxy", default=argparse.SUPPRESS, help="HTTP/HTTPS/SOCKS5 proxy URL (env: OSTORE_PROXY)")
    common.add_argument("--use-curl", action="store_true", default=argparse.SUPPRESS, help="Force curl transport (HTTP/2 + SOCKS5)")
    common.add_argument("--timeout", type=int, default=argparse.SUPPRESS, help="Per-chunk timeout in seconds (default: 45)")
    common.add_argument("--retries", type=int, default=argparse.SUPPRESS, help="Retries per chunk (default: 8)")

    parser = argparse.ArgumentParser(
        description="Resumable parallel transfer, sync, and restore CLI for ostore",
        parents=[common],
    )

    sub = parser.add_subparsers(dest="cmd", required=True)

    p_get = sub.add_parser("get", help="Resumable parallel chunked download", parents=[common])
    p_get.add_argument("remote", help="Remote ostore object path")
    p_get.add_argument("local", nargs="?", help="Local output file path")
    p_get.add_argument("-j", "--concurrency", type=int, default=6, help="Parallel chunk streams (default: 6)")
    p_get.add_argument("-c", "--chunk-size", default="4M", help="Chunk size, e.g. 2M, 4M, 8M (default: 4M)")
    p_get.add_argument("--no-resume", action="store_true", help="Ignore existing partial state")
    p_get.add_argument("--no-verify", action="store_true", help="Skip SHA-256 verification")

    p_put = sub.add_parser("put", help="Resumable parallel multipart upload", parents=[common])
    p_put.add_argument("local", help="Local file path")
    p_put.add_argument("remote", help="Remote ostore object path")
    p_put.add_argument("-j", "--concurrency", type=int, default=4, help="Parallel upload streams (default: 4)")
    p_put.add_argument("-c", "--chunk-size", default="8M", help="Part size, e.g. 4M, 8M, 16M (default: 8M)")
    p_put.add_argument("--no-resume", action="store_true", help="Start a fresh upload session")

    p_sync = sub.add_parser("sync", help="Sync local directory to remote prefix (CAS link + batch + chunked)", parents=[common])
    p_sync.add_argument("local_dir", help="Local directory to sync")
    p_sync.add_argument("remote_prefix", help="Remote ostore prefix")
    p_sync.add_argument("-j", "--concurrency", type=int, default=6, help="Parallel workers (default: 6)")
    p_sync.add_argument("--delete", action="store_true", help="Delete remote files missing locally and prune empty dirs")
    p_sync.add_argument("--dry-run", action="store_true", help="Preview changes without modifying remote")
    p_sync.add_argument("--exclude", action="append", default=[], help="Glob pattern to exclude (repeatable)")
    p_sync.add_argument("--batch-max-size", default="256K", help="Max single-file size to pack into /api/batch (default: 256K)")
    p_sync.add_argument("--chunked-threshold", default="4M", help="Min file size for chunked CAS assembly (default: 4M)")

    p_restore = sub.add_parser("restore", help="Restore remote prefix to local directory (works with RO tokens)", parents=[common])
    p_restore.add_argument("remote_prefix", help="Remote ostore prefix")
    p_restore.add_argument("local_dir", help="Local destination directory")
    p_restore.add_argument("-j", "--concurrency", type=int, default=6, help="Parallel downloads (default: 6)")
    p_restore.add_argument("--delete", action="store_true", help="Remove local files not present remotely")
    p_restore.add_argument("--dry-run", action="store_true", help="Preview changes without writing locally")
    p_restore.add_argument("--no-verify", action="store_true", help="Skip SHA-256 verification")

    p_ls = sub.add_parser("ls", help="List remote prefix", parents=[common])
    p_ls.add_argument("remote_prefix", nargs="?", default="", help="Remote prefix (default root)")
    p_ls.add_argument("-r", "--recursive", action="store_true", help="List recursively")
    p_ls.add_argument("--json", action="store_true", help="Raw JSON output")

    p_rm = sub.add_parser("rm", help="Delete remote file or directory", parents=[common])
    p_rm.add_argument("remote_path", help="Remote path")
    p_rm.add_argument("-r", "--recursive", action="store_true", help="Recursively delete directory")

    p_prune = sub.add_parser("prune", help="Prune empty directory tombstones", parents=[common])
    p_prune.add_argument("remote_prefix", nargs="?", default="", help="Remote prefix (default root)")
    p_prune.add_argument("--dry-run", action="store_true", help="Preview empty dirs without deleting")

    p_fresh = sub.add_parser("freshness", help="Check prefix freshness (exits non-zero if stale)", parents=[common])
    p_fresh.add_argument("remote_prefix", nargs="?", default="", help="Remote prefix")
    p_fresh.add_argument("--max-age", type=int, default=None, help="Max age in seconds before stale")
    p_fresh.add_argument("--suffix", default=None, help="Optional filename suffix filter")

    args = parser.parse_args()
    args.url = getattr(args, "url", None) or os.environ.get("OSTORE_URL", "http://127.0.0.1:8781")
    args.token = getattr(args, "token", None) or os.environ.get("OSTORE_TOKEN", "")
    args.proxy = getattr(args, "proxy", None) or os.environ.get("OSTORE_PROXY", None)
    args.use_curl = getattr(args, "use_curl", False)
    args.timeout = getattr(args, "timeout", 45)
    args.retries = getattr(args, "retries", 8)
    client = HttpClient(args.url, args.token, args.proxy, args.timeout, args.use_curl)
    dispatch = {
        "get": cmd_get,
        "put": cmd_put,
        "sync": cmd_sync,
        "restore": cmd_restore,
        "ls": cmd_ls,
        "rm": cmd_rm,
        "prune": cmd_prune,
        "freshness": cmd_freshness,
    }
    return dispatch[args.cmd](client, args)


if __name__ == "__main__":
    sys.exit(main())
