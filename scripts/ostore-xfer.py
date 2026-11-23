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
import concurrent.futures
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


def main() -> int:
    common = argparse.ArgumentParser(add_help=False)
    common.add_argument("--url", default=argparse.SUPPRESS, help="ostore base URL (env: OSTORE_URL)")
    common.add_argument("--token", default=argparse.SUPPRESS, help="Bearer token (env: OSTORE_TOKEN)")
    common.add_argument("--proxy", default=argparse.SUPPRESS, help="HTTP/HTTPS/SOCKS5 proxy URL (env: OSTORE_PROXY)")
    common.add_argument("--use-curl", action="store_true", default=argparse.SUPPRESS, help="Force curl transport (HTTP/2 + SOCKS5)")
    common.add_argument("--timeout", type=int, default=argparse.SUPPRESS, help="Per-chunk timeout in seconds (default: 45)")
    common.add_argument("--retries", type=int, default=argparse.SUPPRESS, help="Retries per chunk (default: 8)")

    parser = argparse.ArgumentParser(
        description="Resumable parallel chunked download & multipart upload CLI for ostore",
        parents=[common],
    )
    parser.set_defaults(
        url=os.environ.get("OSTORE_URL", "http://127.0.0.1:8781"),
        token=os.environ.get("OSTORE_TOKEN", ""),
        proxy=os.environ.get("OSTORE_PROXY", None),
        use_curl=False,
        timeout=45,
        retries=8,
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

    args = parser.parse_args()
    client = HttpClient(args.url, args.token, args.proxy, args.timeout, args.use_curl)
    if args.cmd == "get":
        return cmd_get(client, args)
    return cmd_put(client, args)


if __name__ == "__main__":
    sys.exit(main())
