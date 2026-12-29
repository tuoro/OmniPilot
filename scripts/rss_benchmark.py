#!/usr/bin/env python3
"""OmniPilot Route A release RSS steady-state benchmark.

Starts local mock HTML/RSS/JSON sites plus the release ``omnipilot`` binary,
then drives repeated rounds of concurrent aggregate searches, SSE streams,
torrent-cache writes/eviction and site CRUD while a background thread samples
server RSS via ``ps`` at high frequency.  After the steady-state rounds it also
runs one malicious nested-HTML/500-row round and includes that round in the
runtime peak sample.
"""

from __future__ import annotations

import argparse
import base64
import collections
import concurrent.futures
import http.server
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any, cast

ITEMS_PER_SITE = 60
SEARCHES_PER_ROUND = 12
SSE_PER_ROUND = 3
RSS_SAMPLE_INTERVAL_SECONDS = 0.015
CACHE_HARD_CAP = 2000
CACHE_REFILL_ATTEMPTS = 3
MALICIOUS_ROW_COUNT = 500
MALICIOUS_NESTING_DEPTH = 2000
MAX_HTML_RESPONSE_BYTES = 4 * 1024 * 1024
CACHE_KEYWORD_RE = re.compile(r"(?:Show|Stream|Malicious)-r-?\d+-\d+")


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def title_for(keyword: str, index: int, prefix: str) -> str:
    qualities = [
        "2160p DV HDR10+ BluRay 中字",
        "1080p WEB-DL H265 国语",
        "1080p BluRay 中字",
        "720p WEB-DL H264",
    ]
    promo = ["2xFree", "Free", "50%", "30%", "2xUp", ""][index % 6]
    return f"{prefix} {keyword} S01E{index % 9 + 1:02d} {qualities[index % 4]} {promo}".strip()


def description_for(keyword: str, index: int) -> str:
    return (
        f"{keyword} episode {index} release notes " + ("details " * 12) + "1080p 中字"
    )


def read_rss_kb(pid: int) -> int | None:
    """Return the current RSS of ``pid`` in KiB, or ``None`` if unreadable."""
    try:
        output = subprocess.check_output(
            ["ps", "-o", "rss=", "-p", str(pid)],
            text=True,
            stderr=subprocess.DEVNULL,
            timeout=2.0,
        )
    except (OSError, subprocess.SubprocessError):
        return None
    text = output.strip()
    if not text:
        return None
    try:
        return int(text.splitlines()[0].strip())
    except ValueError:
        return None


class RssSampler:
    """Sample server RSS in the background until ``stop_event`` is set."""

    def __init__(self, pid: int, interval: float = RSS_SAMPLE_INTERVAL_SECONDS) -> None:
        self.pid = pid
        self.interval = interval
        self.stop_event = threading.Event()
        self._lock = threading.Lock()
        self._samples: list[int] = []
        self._thread = threading.Thread(
            target=self._run, name="route-a-rss-sampler", daemon=True
        )

    def start(self) -> None:
        self._thread.start()

    def _run(self) -> None:
        while not self.stop_event.is_set():
            rss_kb = read_rss_kb(self.pid)
            if rss_kb is not None:
                with self._lock:
                    self._samples.append(rss_kb)
            self.stop_event.wait(self.interval)

    def snapshot(self) -> tuple[int, int]:
        """Return ``(peak_rss_kb, sample_count)`` for samples taken so far."""
        with self._lock:
            samples = list(self._samples)
        return (max(samples) if samples else 0, len(samples))

    def stop(self) -> None:
        self.stop_event.set()
        if self._thread.is_alive():
            self._thread.join(timeout=5.0)


def result_site_names(data: Any) -> set[str]:
    """Collect ``torrent_info.site_name`` from search result contexts."""
    names: set[str] = set()
    if not isinstance(data, list):
        return names
    for context in data:
        if not isinstance(context, dict):
            continue
        torrent = context.get("torrent_info")
        if not isinstance(torrent, dict):
            continue
        name = torrent.get("site_name")
        if isinstance(name, str) and name:
            names.add(name)
    return names


def sse_event_site_name(event: dict[str, Any]) -> str | None:
    """Read the source-page site name from a ``site`` or ``result`` event."""
    for key in ("page", "site"):
        value = event.get(key)
        if not isinstance(value, dict):
            continue
        name = value.get("site_name")
        if isinstance(name, str) and name:
            return name
    return None


class MockSiteHandler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args: object) -> None:
        return

    def _send(self, status: int, content_type: str, body: bytes) -> None:
        try:
            self.send_response(status)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            return

    def do_GET(self) -> None:
        parsed = urllib.parse.urlparse(self.path)
        query = urllib.parse.parse_qs(parsed.query)
        keyword = (query.get("search") or query.get("q") or ["Show"])[0][:120]
        page = int((query.get("page") or ["1"])[0] or "1")
        port = cast(Any, self.server).server_port
        base = f"http://127.0.0.1:{port}"
        if parsed.path.startswith("/html"):
            self._send(200, "text/html; charset=utf-8", self._html(base, keyword, page))
        elif parsed.path.startswith("/rss"):
            self._send(
                200,
                "application/rss+xml; charset=utf-8",
                self._rss(base, keyword, page),
            )
        elif parsed.path.startswith("/json"):
            self._send(
                200, "application/json; charset=utf-8", self._json(base, keyword, page)
            )
        else:
            self._send(404, "text/plain; charset=utf-8", b"not found")

    @staticmethod
    def _rows(keyword: str, page: int) -> range:
        start = max(0, (page - 1) * ITEMS_PER_SITE)
        return range(start, start + ITEMS_PER_SITE)

    def _html(self, base: str, keyword: str, page: int) -> bytes:
        if "malicious" in keyword.lower():
            return self._malicious_html(base, keyword)
        rows = [
            self._html_row(base, keyword, index) for index in self._rows(keyword, page)
        ]
        return self._wrap_html(rows)

    @staticmethod
    def _wrap_html(rows: list[str]) -> bytes:
        html = (
            '<!doctype html><html><body><table class="torrents"><tbody>'
            + "".join(rows)
            + "</tbody></table></body></html>"
        )
        return html.encode("utf-8")

    def _html_row(
        self, base: str, keyword: str, index: int, extra_html: str = ""
    ) -> str:
        title = title_for(keyword, index, "HTML")
        description = description_for(keyword, index)
        size = f"{(index % 9) + 1}.5 GB"
        return (
            '<tr class="torrents">'
            f'<td class="rowfollow">Movie{extra_html}</td>'
            '<td class="rowfollow"><table class="torrentname"><tr><td class="embedded">'
            f'<a href="{base}/html/details.php?id={index}" title="{title}">{title}</a>'
            f"<br><span>{description}</span>"
            "</td></tr></table></td>"
            '<td class="rowfollow">1</td>'
            '<td class="rowfollow">2025-01-01 12:00:00</td>'
            f'<td class="rowfollow">{size}</td>'
            f'<td class="rowfollow">{100 + index % 50}</td>'
            f'<td class="rowfollow">{10 + index % 7}</td>'
            f'<td class="rowfollow">{5 + index % 3}</td>'
            f'<td class="rowfollow"><a href="{base}/html/download.php?id={index}">download</a></td>'
            f"<td class=\"rowfollow\">{'H&R' if index % 11 == 0 else ''}</td>"
            "</tr>"
        )

    def _malicious_html(self, base: str, keyword: str) -> bytes:
        nested = (
            '<div class="promo">a' * MALICIOUS_NESTING_DEPTH
            + "</div>" * MALICIOUS_NESTING_DEPTH
        )

        def minimal_row(index: int, extra: str) -> str:
            # 保持 500 行有效种子行，但使用最小字段集合，避免把测试夹具的
            # 冗余 HTML 字段误算成解析器内存成本；首行仍带 2000 层恶意嵌套。
            title = f"Malicious {keyword} S01E01 1080p"
            return (
                "<tr>"
                '<td class="rowfollow"><table class="torrentname"><tr><td class="embedded">'
                f'<a href="{base}/html/details.php?id={index}" title="{title}">{title}</a>'
                f"{extra}</td></tr></table></td>"
                f'<td class="rowfollow"><a href="{base}/html/download.php?id={index}">download</a></td>'
                f'<td class="rowfollow">{1000 + index}</td>'
                f'<td class="rowfollow">{10 + index % 7}</td>'
                '<td class="rowfollow">2025-01-01 12:00:00</td>'
                "</tr>"
            )

        rows = [minimal_row(0, nested)]
        rows.extend(minimal_row(index, "") for index in range(1, MALICIOUS_ROW_COUNT))
        body = self._wrap_html(rows)
        if len(body) > MAX_HTML_RESPONSE_BYTES:
            raise RuntimeError(
                f"malicious HTML payload exceeds {MAX_HTML_RESPONSE_BYTES} bytes"
            )
        return body

    def _rss(self, base: str, keyword: str, page: int) -> bytes:
        items: list[str] = []
        for index in self._rows(keyword, page):
            title = title_for(keyword, index, "RSS")
            description = description_for(keyword, index)
            size = ((index % 9) + 1) * 1024 * 1024 * 1024 + 123456
            promo = ["2xFree", "Free", "50%", "30%", "2xUp", ""][index % 6]
            download_factor = {"2xFree": 0.0, "Free": 0.0, "50%": 0.5, "30%": 0.3}.get(
                promo, 1.0
            )
            upload_factor = 2.0 if promo in ("2xFree", "2xUp") else 1.0
            items.append(
                "<item>"
                f"<title>{title}</title>"
                f"<description>{description}</description>"
                f"<link>{base}/rss/details.php?id={index}</link>"
                f'<enclosure url="{base}/rss/download.php?id={index}" length="{size}" type="application/x-bittorrent"/>'
                f'<torznab:attr name="seeders" value="{100 + index % 50}"/>'
                f'<torznab:attr name="peers" value="{10 + index % 7}"/>'
                f'<torznab:attr name="grabs" value="{5 + index % 3}"/>'
                f'<torznab:attr name="size" value="{size}"/>'
                f'<torznab:attr name="downloadvolumefactor" value="{download_factor}"/>'
                f'<torznab:attr name="uploadvolumefactor" value="{upload_factor}"/>'
                f'<torznab:attr name="imdb" value="tt{1000000 + index}"/>'
                f'<torznab:attr name="category" value="2000"/>'
                "</item>"
            )
        xml = (
            '<?xml version="1.0" encoding="utf-8"?>'
            '<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>'
            "<title>Mock Torznab</title>" + "".join(items) + "</channel></rss>"
        )
        return xml.encode("utf-8")

    def _json(self, base: str, keyword: str, page: int) -> bytes:
        data: list[dict[str, Any]] = []
        for index in self._rows(keyword, page):
            title = title_for(keyword, index, "JSON")
            description = description_for(keyword, index)
            size = ((index % 9) + 1) * 1024 * 1024 * 1024 + 654321
            data.append(
                {
                    "id": index,
                    "attributes": {
                        "name": title,
                        "description": description,
                        "size": size,
                        "seeders": 100 + index % 50,
                        "leechers": 10 + index % 7,
                        "completed": 5 + index % 3,
                        "created_at": "2025-01-01T12:00:00Z",
                        "download_link": f"{base}/json/download.php?id={index}",
                        "details_link": f"{base}/json/details.php?id={index}",
                        "freeleech": index % 6 == 0,
                        "doubleup": index % 6 == 0,
                        "imdb": f"tt{2000000 + index}",
                    },
                }
            )
        return json.dumps({"data": data}, ensure_ascii=False).encode("utf-8")


class MockHttpServer(http.server.ThreadingHTTPServer):
    request_queue_size = 128
    daemon_threads = True
    allow_reuse_address = True


class MockServer:
    def __init__(self) -> None:
        self.server = MockHttpServer(("127.0.0.1", 0), MockSiteHandler)
        self.port = int(self.server.server_address[1])
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def shutdown(self) -> None:
        self.server.shutdown()
        self.server.server_close()


class DownloaderMockHandler(http.server.BaseHTTPRequestHandler):
    """Stateful qBittorrent v2 + Transmission JSON-RPC mock for RSS rounds."""

    protocol_version = "HTTP/1.1"

    def log_message(self, *_args: object) -> None:
        return

    def _send(
        self,
        status: int,
        content_type: str,
        body: bytes,
        extra_headers: dict[str, str] | None = None,
    ) -> None:
        try:
            self.send_response(status)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(body)))
            for key, value in (extra_headers or {}).items():
                self.send_header(key, value)
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            return

    def _read_body(self) -> bytes:
        try:
            length = int(self.headers.get("Content-Length") or "0")
        except ValueError:
            length = 0
        return self.rfile.read(max(0, min(length, 4 * 1024 * 1024)))

    def _qb_authorized(self) -> bool:
        return "SID=bench-sid" in (self.headers.get("Cookie") or "")

    def do_GET(self) -> None:
        parsed = urllib.parse.urlparse(self.path)
        if parsed.path == "/api/v2/app/version":
            if not self._qb_authorized():
                self._send(403, "text/plain", b"Forbidden")
                return
            self._send(200, "text/plain", b"v4.6.0")
            return
        if parsed.path == "/api/v2/torrents/info":
            if not self._qb_authorized():
                self._send(403, "text/plain", b"Forbidden")
                return
            server = cast(Any, self.server)
            with server.lock:
                body = json.dumps(list(server.qb_torrents.values())).encode()
            self._send(200, "application/json", body)
            return
        self._send(404, "text/plain", b"Not Found")

    def _qb_add(self, body: bytes) -> None:
        server = cast(Any, self.server)
        content_type = self.headers.get("Content-Type") or ""
        fields: dict[str, str] = {}
        urls = ""
        if content_type.startswith("multipart/form-data"):
            marker = b'name="urls"\r\n\r\n'
            start = body.find(marker)
            if start >= 0:
                start += len(marker)
                end = body.find(b"\r\n--", start)
                if end >= 0:
                    urls = body[start:end].decode("utf-8", errors="replace")
            for key in ("savepath", "category", "tags", "paused"):
                needle = f'name="{key}"\r\n\r\n'.encode()
                pos = body.find(needle)
                if pos >= 0:
                    pos += len(needle)
                    stop = body.find(b"\r\n--", pos)
                    if stop >= 0:
                        fields[key] = body[pos:stop].decode("utf-8", errors="replace")
        else:
            parsed_form = urllib.parse.parse_qs(body.decode("utf-8", errors="replace"))
            urls = (parsed_form.get("urls") or [""])[0]
            for key in ("savepath", "category", "tags", "paused"):
                if key in parsed_form:
                    fields[key] = parsed_form[key][0]
        match = re.search(r"xt=urn:btih:([0-9a-fA-F]{40})", urls)
        if not match:
            self._send(200, "text/plain", b"Fails.")
            return
        info_hash = match.group(1).lower()
        dn_match = re.search(r"[?&]dn=([^&]+)", urls)
        name = urllib.parse.unquote(dn_match.group(1)) if dn_match else f"Bench {info_hash[:12]}"
        with server.lock:
            if info_hash in server.qb_torrents:
                self._send(200, "text/plain", b"Fails.")
                return
            server.qb_torrents[info_hash] = {
                "hash": info_hash,
                "name": name,
                "state": "pausedDL" if fields.get("paused") == "true" else "downloading",
                "progress": 0.25,
                "dlspeed": 1024,
                "upspeed": 128,
                "eta": 60,
                "size": 2048,
                "total_size": 2048,
                "save_path": fields.get("savepath") or "/downloads",
                "category": fields.get("category") or "",
                "tags": fields.get("tags") or "",
                "ratio": 0.5,
                "num_seeds": 2,
                "num_leechs": 1,
                "added_on": 1_700_000_000,
                "completion_on": 0,
                "dl_limit": -1,
                "up_limit": -1,
            }
        self._send(200, "text/plain", b"Ok.")

    def _qb_action(self, path: str, body: bytes) -> None:
        server = cast(Any, self.server)
        form = urllib.parse.parse_qs(body.decode("utf-8", errors="replace"))
        info_hash = (form.get("hashes") or [""])[0].lower()
        with server.lock:
            torrent = server.qb_torrents.get(info_hash)
            if path.endswith("/delete"):
                server.qb_torrents.pop(info_hash, None)
                self._send(200, "text/plain", b"")
                return
            if torrent is not None:
                if path.endswith("/pause") or path.endswith("/stop"):
                    torrent["state"] = "pausedDL"
                elif path.endswith("/resume") or path.endswith("/start"):
                    torrent["state"] = "downloading"
                elif path.endswith("/setDownloadLimit"):
                    torrent["dl_limit"] = int((form.get("limit") or ["-1"])[0])
                elif path.endswith("/setUploadLimit"):
                    torrent["up_limit"] = int((form.get("limit") or ["-1"])[0])
                elif path.endswith("/setCategory"):
                    torrent["category"] = (form.get("category") or [""])[0]
                elif path.endswith("/addTags"):
                    new_tags = (form.get("tags") or [""])[0]
                    existing = torrent["tags"]
                    torrent["tags"] = new_tags if not existing else f"{existing},{new_tags}"
                elif path.endswith("/setLocation"):
                    torrent["save_path"] = (form.get("location") or [""])[0]
                elif path.endswith("/setShareLimits"):
                    torrent["ratio"] = float((form.get("ratioLimit") or ["0.5"])[0])
        self._send(200, "text/plain", b"")

    def _transmission(self, body: bytes) -> None:
        server = cast(Any, self.server)
        expected_auth = "Basic " + base64.b64encode(b"admin:bench-pass").decode()
        if self.headers.get("Authorization") != expected_auth:
            self._send(401, "text/plain", b"Unauthorized")
            return
        if self.headers.get("X-Transmission-Session-Id") != "bench-tr-session":
            self._send(
                409,
                "text/plain",
                b"409: Conflict",
                {"X-Transmission-Session-Id": "bench-tr-session"},
            )
            return
        try:
            payload = json.loads(body.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            self._send(400, "text/plain", b"Bad Request")
            return
        method = payload.get("method")
        arguments = payload.get("arguments") or {}
        result_arguments: dict[str, Any] = {}
        with server.lock:
            if method == "session-get":
                result_arguments = {"version": "4.0.6"}
            elif method == "torrent-add":
                link = arguments.get("filename") or ""
                match = re.search(r"xt=urn:btih:([0-9a-fA-F]{40})", link)
                if not match:
                    self._send(200, "application/json", json.dumps({"result": "invalid or corrupt torrent file", "arguments": {}}).encode())
                    return
                info_hash = match.group(1).lower()
                dn_match = re.search(r"[?&]dn=([^&]+)", link)
                name = urllib.parse.unquote(dn_match.group(1)) if dn_match else f"Bench {info_hash[:12]}"
                existing = next((item for item in server.tr_torrents.values() if item["hashString"] == info_hash), None)
                if existing is not None:
                    result_arguments = {"torrent-duplicate": existing}
                else:
                    server.tr_next_id += 1
                    entry = {
                        "id": server.tr_next_id,
                        "hashString": info_hash,
                        "name": name,
                        "status": 0 if arguments.get("paused") else 4,
                        "percentDone": 0.25,
                        "rateDownload": 1024,
                        "rateUpload": 128,
                        "eta": 60,
                        "totalSize": 2048,
                        "downloadDir": arguments.get("download-dir") or "/downloads",
                        "labels": arguments.get("labels") or [],
                        "uploadRatio": 0.5,
                        "error": 0,
                        "errorString": "",
                        "addedDate": 1_700_000_000,
                        "doneDate": 0,
                        "downloadLimit": 0,
                        "uploadLimit": 0,
                        "downloadLimited": False,
                        "uploadLimited": False,
                        "peersSendingToUs": 2,
                        "peersGettingFromUs": 1,
                        "isFinished": False,
                    }
                    server.tr_torrents[server.tr_next_id] = entry
                    result_arguments = {"torrent-added": entry}
            elif method == "torrent-get":
                result_arguments = {"torrents": list(server.tr_torrents.values())}
            elif method in ("torrent-stop", "torrent-start"):
                ids = arguments.get("ids") or []
                for torrent_id in ids:
                    torrent = server.tr_torrents.get(torrent_id)
                    if torrent is not None:
                        torrent["status"] = 0 if method == "torrent-stop" else 4
            elif method == "torrent-remove":
                for torrent_id in arguments.get("ids") or []:
                    server.tr_torrents.pop(torrent_id, None)
            elif method == "torrent-set":
                for torrent_id in arguments.get("ids") or []:
                    torrent = server.tr_torrents.get(torrent_id)
                    if torrent is None:
                        continue
                    if "downloadLimited" in arguments:
                        torrent["downloadLimited"] = bool(arguments["downloadLimited"])
                    if "downloadLimit" in arguments:
                        torrent["downloadLimit"] = int(arguments["downloadLimit"])
                    if "uploadLimited" in arguments:
                        torrent["uploadLimited"] = bool(arguments["uploadLimited"])
                    if "uploadLimit" in arguments:
                        torrent["uploadLimit"] = int(arguments["uploadLimit"])
                    if "labels" in arguments:
                        torrent["labels"] = list(arguments["labels"])
                    if "seedRatioLimit" in arguments:
                        torrent["uploadRatio"] = float(arguments["seedRatioLimit"])
            elif method == "torrent-set-location":
                for torrent_id in arguments.get("ids") or []:
                    torrent = server.tr_torrents.get(torrent_id)
                    if torrent is not None:
                        torrent["downloadDir"] = arguments.get("location") or "/downloads"
        response = json.dumps({"result": "success", "arguments": result_arguments}).encode()
        self._send(200, "application/json", response)

    def do_POST(self) -> None:
        body = self._read_body()
        parsed = urllib.parse.urlparse(self.path)
        path = parsed.path
        if path == "/api/v2/auth/login":
            if b"password=bench-pass" in body:
                self._send(
                    200,
                    "text/plain",
                    b"Ok.",
                    {"Set-Cookie": "SID=bench-sid; HttpOnly; Path=/"},
                )
            else:
                self._send(403, "text/plain", b"Fails.")
            return
        if path == "/transmission/rpc":
            self._transmission(body)
            return
        if path.startswith("/api/v2/"):
            if not self._qb_authorized():
                self._send(403, "text/plain", b"Forbidden")
                return
            if path == "/api/v2/torrents/add":
                self._qb_add(body)
                return
            self._qb_action(path, body)
            return
        self._send(404, "text/plain", b"Not Found")


class DownloaderMockServer:
    def __init__(self) -> None:
        self.server = MockHttpServer(("127.0.0.1", 0), DownloaderMockHandler)
        self.server.lock = threading.Lock()  # type: ignore[attr-defined]
        self.server.qb_torrents = {}  # type: ignore[attr-defined]
        self.server.tr_torrents = {}  # type: ignore[attr-defined]
        self.server.tr_next_id = 0  # type: ignore[attr-defined]
        self.port = int(self.server.server_address[1])
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def shutdown(self) -> None:
        self.server.shutdown()
        self.server.server_close()



def request(
    method: str,
    url: str,
    *,
    bearer: str | None = None,
    cookie: str | None = None,
    body: bytes | None = None,
    content_type: str | None = None,
    timeout: float = 30.0,
) -> tuple[int, dict[str, str], bytes]:
    headers: dict[str, str] = {}
    if bearer:
        headers["Authorization"] = f"Bearer {bearer}"
    if cookie:
        headers["Cookie"] = cookie
    if content_type:
        headers["Content-Type"] = content_type
    req = urllib.request.Request(url, data=body, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return resp.status, dict(resp.headers), resp.read()
    except urllib.error.HTTPError as error:
        return error.code, dict(error.headers), error.read()


def page_items(payload: Any) -> list[Any]:
    if not isinstance(payload, dict):
        raise TypeError(f"expected Page object, got {type(payload).__name__}")
    for key in ("items", "total", "page", "page_size"):
        if key not in payload:
            raise RuntimeError(f"Page response missing {key!r}: {str(payload)[:200]}")
    items = payload["items"]
    if not isinstance(items, list):
        raise TypeError("Page.items is not a list")
    return items


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", default="target/release/omnipilot")
    parser.add_argument("--warmup-rounds", type=int, default=2)
    parser.add_argument("--rounds", type=int, default=6)
    parser.add_argument("--max-rss-kb", type=int, default=26 * 1024)
    parser.add_argument("--max-peak-rss-kb", type=int, default=29 * 1024)
    parser.add_argument("--max-growth-kb", type=int, default=2 * 1024)
    args = parser.parse_args()

    binary = Path(args.binary).resolve()
    if not binary.is_file():
        print(f"binary not found: {binary}", file=sys.stderr)
        return 2

    mock = MockServer()
    downloader_mock = DownloaderMockServer()
    data_dir = Path(tempfile.mkdtemp(prefix="omnipilot-route-a-rss-"))
    port = free_port()
    env = os.environ.copy()
    proc: subprocess.Popen[bytes] | None = None
    sampler: RssSampler | None = None
    drain_threads: list[threading.Thread] = []
    stdout_tail: collections.deque[str] = collections.deque(maxlen=40)
    stderr_tail: collections.deque[str] = collections.deque(maxlen=40)
    try:
        proc = subprocess.Popen(
            [
                str(binary),
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                str(port),
                "--data-dir",
                str(data_dir),
            ],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )

        def drain(stream: object, sink: collections.deque[str]) -> None:
            try:
                for raw_line in iter(stream.readline, b""):  # type: ignore[attr-defined]
                    sink.append(raw_line.decode("utf-8", errors="replace").rstrip())
            except (OSError, ValueError):
                return

        drain_threads = [
            threading.Thread(target=drain, args=(proc.stdout, stdout_tail), daemon=True),
            threading.Thread(target=drain, args=(proc.stderr, stderr_tail), daemon=True),
        ]
        for thread in drain_threads:
            thread.start()
        base = f"http://127.0.0.1:{port}"
        for _ in range(120):
            try:
                status, _, _ = request("GET", f"{base}/health/live", timeout=1.0)
                if status == 200:
                    break
            except OSError:
                time.sleep(0.05)
        else:
            raise RuntimeError("server did not become healthy")

        sampler = RssSampler(proc.pid)
        sampler.start()

        password = "route-a-admin-password"
        api_key = "route-a-benchmark-api-key"
        init_body = json.dumps(
            {
                "username": "admin",
                "password": password,
                "confirm_password": password,
                "api_key": api_key,
            }
        ).encode()
        status, _, body = request(
            "POST",
            f"{base}/api/v1/auth/initialization",
            body=init_body,
            content_type="application/json",
        )
        if status != 201:
            raise RuntimeError(f"initialization failed: {status} {body!r}")
        login_body = json.dumps(
            {"username": "admin", "password": password}
        ).encode()
        status, headers, body = request(
            "POST",
            f"{base}/api/v1/auth/login",
            body=login_body,
            content_type="application/json",
        )
        if status != 200:
            raise RuntimeError(f"login failed: {status} {body!r}")
        token = json.loads(body)["access_token"]
        set_cookie = headers.get("Set-Cookie") or headers.get("set-cookie") or ""
        cookie = set_cookie.split(";", 1)[0]
        if not cookie.startswith("omnipilot_resource="):
            raise RuntimeError(f"login response did not issue resource cookie: {cookie!r}")

        def api(
            method: str,
            path: str,
            payload: Any | None = None,
            expected: tuple[int, ...] = (200,),
            auth_cookie: str | None = None,
        ) -> Any:
            body_bytes = None if payload is None else json.dumps(payload).encode()
            status, _, response = request(
                method,
                f"{base}{path}",
                bearer=None if auth_cookie else token,
                cookie=auth_cookie,
                body=body_bytes,
                content_type="application/json" if payload is not None else None,
            )
            if status not in expected:
                raise RuntimeError(
                    f"API failed ({status}) {method} {path}: {response[:300]!r}"
                )
            if status == 204 or not response:
                return None
            return json.loads(response)

        site_specs = [
            (
                "HTML Site",
                "html.site",
                f"http://127.0.0.1:{mock.port}/html/",
                {
                    "schema": "nexusphp",
                    "search_path": "/html/torrents.php?search={keyword}&page={page}",
                },
                None,
            ),
            (
                "RSS Site",
                "rss.site",
                f"http://127.0.0.1:{mock.port}/rss/",
                {"schema": "torznab"},
                f"http://127.0.0.1:{mock.port}/rss/rss.xml",
            ),
            (
                "JSON Site",
                "json.site",
                f"http://127.0.0.1:{mock.port}/json/",
                {
                    "schema": "unit3d",
                    "search_path": "/json/api/torrents?search={keyword}&page={page}&perPage=100",
                },
                None,
            ),
        ]
        site_ids: list[int] = []
        site_id_by_domain: dict[str, int] = {}
        site_name_by_domain = {spec[1]: spec[0] for spec in site_specs}
        expected_site_names = {spec[0] for spec in site_specs}
        for index, (name, domain, url, note, rss) in enumerate(site_specs):
            payload: dict[str, Any] = {
                "name": name,
                "domain": domain,
                "url": url,
                "priority": index + 1,
                "is_active": True,
                "timeout": 10,
                "note": note,
                "cookie": "session=mock-cookie",
            }
            if rss is not None:
                payload["rss"] = rss
            created = api("POST", "/api/v1/sites", payload, expected=(201,))
            site_id = int(created["id"])
            site_ids.append(site_id)
            site_id_by_domain[domain] = site_id
        qb_downloader = api(
            "POST",
            "/api/v1/downloaders",
            {
                "name": "Bench qBittorrent",
                "kind": "qbittorrent",
                "base_url": f"http://127.0.0.1:{downloader_mock.port}",
                "username": "admin",
                "password": "bench-pass",
                "is_default": True,
                "timeout_secs": 5,
            },
            expected=(201,),
        )
        tr_downloader = api(
            "POST",
            "/api/v1/downloaders",
            {
                "name": "Bench Transmission",
                "kind": "transmission",
                "base_url": f"http://127.0.0.1:{downloader_mock.port}",
                "username": "admin",
                "password": "bench-pass",
                "is_default": False,
                "timeout_secs": 5,
            },
            expected=(201,),
        )
        qb_downloader_id = int(qb_downloader["id"])
        tr_downloader_id = int(tr_downloader["id"])
        listed = api("GET", "/api/v1/sites?page=1&page_size=50")
        listed_items = page_items(listed)
        if len(listed_items) != 3:
            raise RuntimeError(f"expected 3 sites, got {len(listed_items)}")
        html_site_id = site_id_by_domain["html.site"]
        html_site_name = "HTML Site"
        def search_title_path_for(keyword: str, ids: list[int]) -> str:
            return (
                f"/api/v1/search/title?keyword={urllib.parse.quote(keyword)}"
                f"&media_type=tv&page=1&page_size=200&sites="
                + ",".join(str(site_id) for site_id in ids)
            )

        def search_title_path(keyword: str) -> str:
            return search_title_path_for(keyword, site_ids)

        def stream_title_path(keyword: str) -> str:
            return (
                f"/api/v1/search/title/stream?keyword={urllib.parse.quote(keyword)}"
                f"&media_type=tv&sites="
                + ",".join(str(site_id) for site_id in site_ids)
            )

        def parse_sse(payload: bytes) -> list[dict[str, Any]]:
            events: list[dict[str, Any]] = []
            data_lines: list[str] = []

            def flush() -> None:
                if not data_lines:
                    return
                raw = "\n".join(data_lines)
                data_lines.clear()
                try:
                    value = json.loads(raw)
                except json.JSONDecodeError as error:
                    raise RuntimeError(
                        f"SSE data is not valid JSON: {raw[:200]!r}"
                    ) from error
                if not isinstance(value, dict) or not isinstance(value.get("type"), str):
                    raise TypeError(f"SSE frame missing string 'type': {raw[:200]!r}")
                events.append(value)

            for line in payload.decode("utf-8", errors="replace").splitlines():
                if not line:
                    flush()
                elif line.startswith(":"):
                    continue
                elif line.startswith("event:"):
                    raise RuntimeError("unexpected named SSE event")
                elif line.startswith("data:"):
                    data_lines.append(line[len("data:") :].removeprefix(" "))
            flush()
            return events

        def validate_sse_events(events: list[dict[str, Any]]) -> str:
            types = [event["type"] for event in events]
            if "error" in types:
                errors = [event for event in events if event["type"] == "error"]
                raise RuntimeError(
                    "SSE error event: "
                    + json.dumps(errors[0], ensure_ascii=False)[:300]
                )
            expected_types = (
                ["start"] + ["site", "result"] * len(expected_site_names) + ["done"]
            )
            if types != expected_types:
                raise RuntimeError(
                    f"SSE type sequence mismatch: got {types}, expected {expected_types}"
                )
            site_event_names: set[str] = set()
            result_event_site_names: set[str] = set()
            result_context_names: set[str] = set()
            for event in events:
                if event["type"] == "site":
                    name = sse_event_site_name(event)
                    if name:
                        site_event_names.add(name)
                elif event["type"] == "result":
                    name = sse_event_site_name(event)
                    if name:
                        result_event_site_names.add(name)
                    results = event.get("results")
                    if not isinstance(results, list) or not results:
                        raise RuntimeError(f"SSE result event for {name} has no results")
                    result_context_names |= result_site_names(results)
            done_names = result_site_names(events[-1].get("results"))
            for label, names in (
                ("site events", site_event_names),
                ("result event sites", result_event_site_names),
                ("result event results", result_context_names),
                ("done results", done_names),
            ):
                missing = expected_site_names - names
                if missing:
                    raise RuntimeError(
                        f"SSE {label} missing sites {sorted(missing)}; got {sorted(names)}"
                    )
            return (
                "types="
                + ",".join(types)
                + "; site events="
                + ",".join(sorted(site_event_names))
                + "; result sites="
                + ",".join(sorted(result_event_site_names))
                + "; result results="
                + ",".join(sorted(result_context_names))
                + "; done results="
                + ",".join(sorted(done_names))
            )

        def assert_search_payload(
            payload: Any, keyword: str, expected: set[str] | None = None
        ) -> set[str]:
            data = page_items(payload)
            if not data:
                raise RuntimeError(f"search returned no items for {keyword!r}")
            if payload["page"] != 1 or payload["page_size"] != 200:
                raise RuntimeError(f"unexpected page metadata: {payload['page']}/{payload['page_size']}")
            names = result_site_names(data)
            missing = (expected if expected is not None else expected_site_names) - names
            if missing:
                raise RuntimeError(
                    f"search {keyword!r} missed sites {sorted(missing)}; got {sorted(names)}"
                )
            return names

        def run_search(keyword: str) -> set[str]:
            status, _, response = request(
                "GET", f"{base}{search_title_path(keyword)}", bearer=token
            )
            if status != 200:
                raise RuntimeError(
                    f"search failed ({status}) keyword={keyword!r}: {response[:200]!r}"
                )
            return assert_search_payload(json.loads(response), keyword)

        def run_sse(keyword: str) -> str:
            status, headers, response = request(
                "GET",
                f"{base}{stream_title_path(keyword)}",
                cookie=cookie,
                timeout=30.0,
            )
            if status != 200:
                raise RuntimeError(
                    f"SSE failed ({status}) keyword={keyword!r}: {response[:200]!r}"
                )
            content_type = headers.get("Content-Type") or headers.get("content-type") or ""
            if "text/event-stream" not in content_type:
                raise RuntimeError(f"unexpected SSE content type: {content_type!r}")
            return validate_sse_events(parse_sse(response))

        def list_torrent_cache() -> tuple[int, list[Any]]:
            body = api(
                "GET",
                "/api/v1/torrents/cache?page=1&page_size=200&brief=true",
            )
            items = page_items(body)
            count = int(body["total"])
            return count, items

        def assert_cache_count(count: int, where: str) -> None:
            if count <= 0:
                raise RuntimeError(f"torrent cache is empty ({where})")
            if count > CACHE_HARD_CAP:
                raise RuntimeError(
                    f"torrent cache exceeded hard cap {CACHE_HARD_CAP}: {count} ({where})"
                )

        def cache_entry_key(entry: Any) -> tuple[str, str]:
            if not isinstance(entry, dict):
                return ("", "")
            domain = entry.get("domain")
            torrent_hash = entry.get("hash")
            if not isinstance(domain, str) or not isinstance(torrent_hash, str):
                return ("", "")
            return (domain, torrent_hash)

        def has_cache_entry(entries: list[Any], key: tuple[str, str]) -> bool:
            return any(cache_entry_key(entry) == key for entry in entries)

        def choose_cache_victim(
            entries: list[Any], round_index: int
        ) -> tuple[str, str, str]:
            candidates: list[tuple[str, str, str]] = []
            for entry in entries:
                if not isinstance(entry, dict):
                    continue
                title = entry.get("title")
                domain = entry.get("domain")
                torrent_hash = entry.get("hash")
                if not isinstance(title, str) or not title:
                    continue
                if not isinstance(domain, str) or not domain:
                    continue
                if not isinstance(torrent_hash, str) or not torrent_hash:
                    continue
                match = CACHE_KEYWORD_RE.search(title)
                if match is None:
                    continue
                candidates.append((match.group(0), domain, torrent_hash))
            if not candidates:
                raise RuntimeError(
                    "no torrent cache entry has an extractable Show/Stream keyword; "
                    f"sample titles: {[str(e.get('title'))[:120] for e in entries[:3] if isinstance(e, dict)]}"
                )
            prefixes = (f"Show-r{round_index}-", f"Stream-r{round_index}-")
            for keyword, domain, torrent_hash in candidates:
                if keyword.startswith(prefixes):
                    return keyword, domain, torrent_hash
            return candidates[0]

        def cache_round(round_index: int) -> int:
            count, entries = list_torrent_cache()
            assert_cache_count(count, f"round {round_index} initial")
            if not entries:
                raise RuntimeError(f"torrent cache reports {count} entries but returned no data")
            keyword, domain, torrent_hash = choose_cache_victim(entries, round_index)
            key = (domain, torrent_hash)
            delete_path = (
                "/api/v1/torrents/cache/"
                + urllib.parse.quote(domain, safe="")
                + "/"
                + urllib.parse.quote(torrent_hash, safe="")
            )
            api("DELETE", delete_path, expected=(204,))
            _, after_delete = list_torrent_cache()
            if has_cache_entry(after_delete, key):
                raise RuntimeError(f"torrent cache entry still present after delete: {key}")
            refill_site_id = site_id_by_domain.get(domain)
            refill_site_name = site_name_by_domain.get(domain)
            refill_expected = (
                {refill_site_name} if refill_site_name is not None else expected_site_names
            )
            for attempt in range(1, CACHE_REFILL_ATTEMPTS + 1):
                path = (
                    search_title_path_for(keyword, [refill_site_id])
                    if refill_site_id is not None
                    else search_title_path(keyword)
                )
                status, _, response = request("GET", f"{base}{path}", bearer=token)
                if status != 200:
                    raise RuntimeError(
                        f"cache refill search failed ({status}) keyword={keyword!r}: "
                        f"{response[:200]!r}"
                    )
                assert_search_payload(json.loads(response), keyword, refill_expected)
                refill_count, refilled = list_torrent_cache()
                assert_cache_count(
                    refill_count, f"round {round_index} refill attempt {attempt}"
                )
                if has_cache_entry(refilled, key):
                    return refill_count
                time.sleep(0.05)
            raise RuntimeError(
                f"torrent cache entry {key} was not refilled by keyword {keyword!r} "
                f"after {CACHE_REFILL_ATTEMPTS} searches"
            )

        def downloader_round(round_index: int) -> None:
            created: list[tuple[int, str]] = []
            for index in range(4):
                hash_hex = f"{round_index & 0xFFFF:04x}{index:04x}" + "ab" * 16
                magnet = (
                    f"magnet:?xt=urn:btih:{hash_hex}&dn="
                    f"Bench%20Torrent%20{round_index}-{index}"
                )
                downloader_id = (
                    qb_downloader_id if index % 2 == 0 else tr_downloader_id
                )
                payload = api(
                    "POST",
                    "/api/v1/downloads",
                    {
                        "enclosure": magnet,
                        "downloader_id": downloader_id,
                        "media_type": "movie",
                        "title": f"Bench Torrent {round_index}-{index}",
                        "tags": ["bench"],
                    },
                    expected=(201,),
                )
                if payload["info_hash"] != hash_hex:
                    raise RuntimeError(
                        f"download hash mismatch: {payload['info_hash']} != {hash_hex}"
                    )
                created.append((downloader_id, hash_hex))
            live = api("GET", "/api/v1/downloads?page=1&page_size=50")
            if int(live["total"]) < 4:
                raise RuntimeError(f"live downloads total too small: {live['total']}")
            if live.get("warnings"):
                raise RuntimeError(f"unexpected downloader warnings: {live['warnings']}")
            listed_hashes = {item["info_hash"] for item in live["items"]}
            for _, hash_hex in created:
                if hash_hex not in listed_hashes:
                    raise RuntimeError(f"live downloads missing {hash_hex}")
            qb_hash = created[0][1]
            api(
                "POST",
                f"/api/v1/downloads/{qb_downloader_id}/{qb_hash}/pause",
                expected=(204,),
            )
            paused = api(
                "GET",
                f"/api/v1/downloads?downloader_id={qb_downloader_id}&status=paused",
            )
            if int(paused["total"]) < 1:
                raise RuntimeError("paused filter returned no paused torrent")
            api(
                "POST",
                f"/api/v1/downloads/{qb_downloader_id}/{qb_hash}/resume",
                expected=(204,),
            )
            api(
                "PATCH",
                f"/api/v1/downloads/{qb_downloader_id}/{qb_hash}",
                {
                    "download_limit": 1024,
                    "upload_limit": 0,
                    "tags": ["bench", "hd"],
                    "category": "bench",
                    "save_path": "/downloads/bench",
                },
                expected=(200,),
            )
            for downloader_id, hash_hex in created:
                api(
                    "DELETE",
                    f"/api/v1/downloads/{downloader_id}/{hash_hex}?delete_files=false",
                    expected=(204,),
                )
            remaining = api("GET", "/api/v1/downloads?page=1&page_size=50")
            if int(remaining["total"]) != 0:
                raise RuntimeError(
                    f"deleted downloads still live: {remaining['total']}"
                )
            print(
                f"  downloader round {round_index}: pushed=4 live=4 paused=1 "
                f"updated=1 deleted=4"
            )

        def round_work(round_index: int) -> int:
            keywords = [
                f"Show-r{round_index}-{index}" for index in range(SEARCHES_PER_ROUND)
            ]
            with concurrent.futures.ThreadPoolExecutor(
                max_workers=SEARCHES_PER_ROUND
            ) as pool:
                list(pool.map(run_search, keywords))
            stream_keywords = [
                f"Stream-r{round_index}-{index}" for index in range(SSE_PER_ROUND)
            ]
            with concurrent.futures.ThreadPoolExecutor(
                max_workers=SSE_PER_ROUND
            ) as pool:
                sse_summaries = list(pool.map(run_sse, stream_keywords))
            for index, summary in enumerate(sse_summaries):
                print(f"  SSE[{round_index}:{index}] {summary}")
            cache_count = cache_round(round_index)
            temp_payload = {
                "name": f"Temp Site {round_index}",
                "domain": f"temp-{round_index}.site",
                "url": f"http://127.0.0.1:{mock.port}/html/",
                "priority": 100 + round_index,
                "is_active": True,
                "timeout": 10,
                "note": {"schema": "nexusphp"},
            }
            created = api("POST", "/api/v1/sites", temp_payload, expected=(201,))
            temp_id = int(created["id"])
            fetched = api("GET", f"/api/v1/sites/{temp_id}")
            if int(fetched["id"]) != temp_id:
                raise RuntimeError("temporary site id mismatch")
            api(
                "PUT",
                "/api/v1/sites/priorities",
                [{"id": temp_id, "priority": 200}],
                expected=(204,),
            )
            api("DELETE", f"/api/v1/sites/{temp_id}", expected=(204,))
            downloader_round(round_index)
            return cache_count

        def malicious_round(round_index: int) -> int:
            keyword = f"Malicious-r{round_index}-0"
            path = (
                f"/api/v1/sites/{html_site_id}/resources?keyword="
                f"{urllib.parse.quote(keyword)}&media_type=tv&page=1&page_size=200"
            )
            status, _, response = request("GET", f"{base}{path}", bearer=token)
            if status != 200:
                raise RuntimeError(
                    f"malicious browse failed ({status}) keyword={keyword!r}: "
                    f"{response[:200]!r}"
                )
            payload = json.loads(response)
            items = page_items(payload)
            if int(payload["total"]) != MALICIOUS_ROW_COUNT:
                raise RuntimeError(
                    f"malicious browse expected total {MALICIOUS_ROW_COUNT}, got {payload['total']}"
                )
            if len(items) != 200 or int(payload["page_size"]) != 200:
                raise RuntimeError(
                    f"malicious browse expected 200 sliced items, got {len(items)}"
                )
            names: set[str] = set()
            for item in items:
                if isinstance(item, dict):
                    site_name = item.get("site_name")
                    if isinstance(site_name, str):
                        names.add(site_name)
            if html_site_name not in names:
                raise RuntimeError(
                    f"malicious browse did not hit {html_site_name!r}; got {sorted(names)}"
                )
            cache_count, _ = list_torrent_cache()
            assert_cache_count(cache_count, "malicious round")
            print(
                f"malicious round: total={payload['total']} nested-HTML rows parsed "
                f"via {html_site_name!r} resources; cache entries {cache_count}"
            )
            downloader_round(round_index)
            return cache_count

        for warmup_index in range(args.warmup_rounds):
            round_work(-1 - warmup_index)

        steady_samples: list[int] = []
        for round_index in range(args.rounds):
            cache_count = round_work(round_index)
            rss_kb = read_rss_kb(proc.pid)
            if rss_kb is None:
                raise RuntimeError("failed to read server RSS after steady round")
            steady_samples.append(rss_kb)
            print(
                f"round {round_index + 1}: end RSS {rss_kb} KB "
                f"({rss_kb / 1024:.2f} MB), cache entries {cache_count}"
            )

        malicious_cache_count = malicious_round(args.rounds)
        malicious_end_rss = read_rss_kb(proc.pid)
        if malicious_end_rss is None:
            raise RuntimeError("failed to read server RSS after malicious round")
        runtime_peak, sample_count = sampler.snapshot()
        print(
            f"malicious round: end RSS {malicious_end_rss} KB "
            f"({malicious_end_rss / 1024:.2f} MB), runtime peak {runtime_peak} KB "
            f"({runtime_peak / 1024:.2f} MB), samples {sample_count}, "
            f"cache entries {malicious_cache_count}"
        )
        sampler.stop()
        runtime_peak, sample_count = sampler.snapshot()
        if sample_count <= 0:
            raise RuntimeError("RSS sampler collected no samples")
        if not steady_samples:
            raise RuntimeError("no steady-state round samples collected")
        steady_peak = max(steady_samples)
        growth = steady_samples[-1] - steady_samples[0]
        print(
            "steady end-of-round RSS: "
            + ", ".join(f"{value} KB" for value in steady_samples)
        )
        print(
            f"RSS samples: {sample_count} (interval "
            f"{RSS_SAMPLE_INTERVAL_SECONDS * 1000:.0f} ms); "
            f"steady peak {steady_peak} KB ({steady_peak / 1024:.2f} MB); "
            f"runtime peak {runtime_peak} KB ({runtime_peak / 1024:.2f} MB); "
            f"growth round1->last {growth} KB"
        )
        failed = False
        if steady_peak > args.max_rss_kb:
            print(
                f"FAIL: steady peak RSS {steady_peak} KB exceeds {args.max_rss_kb} KB",
                file=sys.stderr,
            )
            failed = True
        if runtime_peak > args.max_peak_rss_kb:
            print(
                f"FAIL: runtime peak RSS {runtime_peak} KB exceeds {args.max_peak_rss_kb} KB",
                file=sys.stderr,
            )
            failed = True
        if malicious_end_rss > args.max_peak_rss_kb:
            print(
                f"FAIL: malicious-round end RSS {malicious_end_rss} KB exceeds "
                f"{args.max_peak_rss_kb} KB",
                file=sys.stderr,
            )
            failed = True
        if growth > args.max_growth_kb:
            print(
                f"FAIL: RSS growth {growth} KB exceeds {args.max_growth_kb} KB",
                file=sys.stderr,
            )
            failed = True
        if failed:
            return 1
        print("PASS: steady and peak RSS within budget")
        return 0
    finally:
        if sampler is not None:
            sampler.stop()
        if proc is not None:
            try:
                try:
                    proc.send_signal(signal.SIGTERM)
                except OSError:
                    pass
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    try:
                        proc.kill()
                    except OSError:
                        pass
                    try:
                        proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        pass
                for thread in drain_threads:
                    thread.join(timeout=1)
                if proc.returncode not in (0, None) and stderr_tail:
                    print("server stderr tail:\n" + "\n".join(stderr_tail), file=sys.stderr)
            finally:
                mock.shutdown()
                downloader_mock.shutdown()
                shutil.rmtree(data_dir, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
