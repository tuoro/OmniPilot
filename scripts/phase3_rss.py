#!/usr/bin/env python3
"""Phase 3 release RSS steady-state benchmark for OmniPilot.

Starts local mock HTML/RSS/JSON sites plus the release ``omnipilot`` binary,
then drives repeated rounds of concurrent aggregate searches, SSE streams,
torrent-cache writes/eviction and site CRUD while sampling server RSS via ``ps``.
"""

from __future__ import annotations

import argparse
import collections
import concurrent.futures
import http.server
import json
import os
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
from typing import Any


ITEMS_PER_SITE = 60
SEARCHES_PER_ROUND = 12
SSE_PER_ROUND = 3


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
        f"{keyword} episode {index} release notes "
        + ("details " * 12)
        + "1080p 中字"
    )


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

    def do_GET(self) -> None:  # noqa: N802
        parsed = urllib.parse.urlparse(self.path)
        query = urllib.parse.parse_qs(parsed.query)
        keyword = (query.get("search") or query.get("q") or ["Show"])[0][:120]
        page = int((query.get("page") or ["1"])[0] or "1")
        base = f"http://127.0.0.1:{self.server.server_port}"
        if parsed.path.startswith("/html"):
            self._send(200, "text/html; charset=utf-8", self._html(base, keyword, page))
        elif parsed.path.startswith("/rss"):
            self._send(200, "application/rss+xml; charset=utf-8", self._rss(base, keyword, page))
        elif parsed.path.startswith("/json"):
            self._send(200, "application/json; charset=utf-8", self._json(base, keyword, page))
        else:
            self._send(404, "text/plain; charset=utf-8", b"not found")

    @staticmethod
    def _rows(keyword: str, page: int) -> range:
        start = max(0, (page - 1) * ITEMS_PER_SITE)
        return range(start, start + ITEMS_PER_SITE)

    def _html(self, base: str, keyword: str, page: int) -> bytes:
        rows: list[str] = []
        for index in self._rows(keyword, page):
            title = title_for(keyword, index, "HTML")
            description = description_for(keyword, index)
            size = f"{(index % 9) + 1}.5 GB"
            rows.append(
                "<tr class=\"torrents\">"
                "<td class=\"rowfollow\">Movie</td>"
                "<td class=\"rowfollow\"><table class=\"torrentname\"><tr><td class=\"embedded\">"
                f"<a href=\"{base}/details.php?id={index}\" title=\"{title}\">{title}</a>"
                f"<br><span>{description}</span>"
                "</td></tr></table></td>"
                "<td class=\"rowfollow\">1</td>"
                "<td class=\"rowfollow\">2025-01-01 12:00:00</td>"
                f"<td class=\"rowfollow\">{size}</td>"
                f"<td class=\"rowfollow\">{100 + index % 50}</td>"
                f"<td class=\"rowfollow\">{10 + index % 7}</td>"
                f"<td class=\"rowfollow\">{5 + index % 3}</td>"
                f"<td class=\"rowfollow\"><a href=\"{base}/download.php?id={index}\">download</a></td>"
                f"<td class=\"rowfollow\">{'H&R' if index % 11 == 0 else ''}</td>"
                "</tr>"
            )
        html = (
            "<!doctype html><html><body><table class=\"torrents\"><tbody>"
            + "".join(rows)
            + "</tbody></table></body></html>"
        )
        return html.encode("utf-8")

    def _rss(self, base: str, keyword: str, page: int) -> bytes:
        items: list[str] = []
        for index in self._rows(keyword, page):
            title = title_for(keyword, index, "RSS")
            description = description_for(keyword, index)
            size = ((index % 9) + 1) * 1024 * 1024 * 1024 + 123456
            promo = ["2xFree", "Free", "50%", "30%", "2xUp", ""][index % 6]
            download_factor = {"2xFree": 0.0, "Free": 0.0, "50%": 0.5, "30%": 0.3}.get(promo, 1.0)
            upload_factor = 2.0 if promo in ("2xFree", "2xUp") else 1.0
            items.append(
                "<item>"
                f"<title>{title}</title>"
                f"<description>{description}</description>"
                f"<link>{base}/details.php?id={index}</link>"
                f"<enclosure url=\"{base}/download.php?id={index}\" length=\"{size}\" type=\"application/x-bittorrent\"/>"
                f"<torznab:attr name=\"seeders\" value=\"{100 + index % 50}\"/>"
                f"<torznab:attr name=\"peers\" value=\"{10 + index % 7}\"/>"
                f"<torznab:attr name=\"grabs\" value=\"{5 + index % 3}\"/>"
                f"<torznab:attr name=\"size\" value=\"{size}\"/>"
                f"<torznab:attr name=\"downloadvolumefactor\" value=\"{download_factor}\"/>"
                f"<torznab:attr name=\"uploadvolumefactor\" value=\"{upload_factor}\"/>"
                f"<torznab:attr name=\"imdb\" value=\"tt{1000000 + index}\"/>"
                f"<torznab:attr name=\"category\" value=\"2000\"/>"
                "</item>"
            )
        xml = (
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>"
            "<rss version=\"2.0\" xmlns:torznab=\"http://torznab.com/schemas/2015/feed\"><channel>"
            "<title>Mock Torznab</title>"
            + "".join(items)
            + "</channel></rss>"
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
                        "download_link": f"{base}/download.php?id={index}",
                        "details_link": f"{base}/details.php?id={index}",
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


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", default="target/release/omnipilot")
    parser.add_argument("--warmup-rounds", type=int, default=2)
    parser.add_argument("--rounds", type=int, default=6)
    parser.add_argument("--max-rss-kb", type=int, default=25 * 1024)
    parser.add_argument("--max-growth-kb", type=int, default=2 * 1024)
    args = parser.parse_args()

    binary = Path(args.binary).resolve()
    if not binary.is_file():
        print(f"binary not found: {binary}", file=sys.stderr)
        return 2

    mock = MockServer()
    data_dir = Path(tempfile.mkdtemp(prefix="omnipilot-phase3-rss-"))
    port = free_port()
    env = os.environ.copy()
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

    stdout_tail: collections.deque[str] = collections.deque(maxlen=40)
    stderr_tail: collections.deque[str] = collections.deque(maxlen=40)
    drain_threads = [
        threading.Thread(target=drain, args=(proc.stdout, stdout_tail), daemon=True),
        threading.Thread(target=drain, args=(proc.stderr, stderr_tail), daemon=True),
    ]
    for thread in drain_threads:
        thread.start()
    base = f"http://127.0.0.1:{port}"
    try:
        for _ in range(120):
            try:
                status, _, _ = request("GET", f"{base}/health/live", timeout=1.0)
                if status == 200:
                    break
            except OSError:
                time.sleep(0.05)
        else:
            raise RuntimeError("server did not become healthy")

        password = "phase3-admin-password"
        api_key = "phase3-benchmark-api-key"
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
            f"{base}/api/v1/login/initialization",
            body=init_body,
            content_type="application/json",
        )
        if status != 200:
            raise RuntimeError(f"initialization failed: {status} {body!r}")
        form = urllib.parse.urlencode(
            {"username": "admin", "password": password, "grant_type": "password"}
        ).encode()
        status, headers, body = request(
            "POST",
            f"{base}/api/v1/login/access-token",
            body=form,
            content_type="application/x-www-form-urlencoded",
        )
        if status != 200:
            raise RuntimeError(f"login failed: {status} {body!r}")
        token = json.loads(body)["access_token"]
        set_cookie = headers.get("Set-Cookie") or headers.get("set-cookie") or ""
        cookie = set_cookie.split(";", 1)[0]
        if not cookie:
            raise RuntimeError("login response did not issue resource cookie")

        def api_json(method: str, path: str, payload: Any | None = None) -> Any:
            body_bytes = None if payload is None else json.dumps(payload).encode()
            status, _, response = request(
                method,
                f"{base}{path}",
                bearer=token,
                body=body_bytes,
                content_type="application/json" if payload is not None else None,
            )
            if status != 200:
                raise RuntimeError(f"API failed ({status}) {method} {path}: {response!r}")
            return json.loads(response)

        site_ids: list[int] = []
        site_specs = [
            (
                "HTML Site",
                "html.site",
                f"http://127.0.0.1:{mock.port}/html/",
                {"schema": "nexusphp", "search_path": "/html/torrents.php?search={keyword}&page={page}"},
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
        for name, domain, url, note, rss in site_specs:
            payload = {
                "name": name,
                "domain": domain,
                "url": url,
                "pri": len(site_ids) + 1,
                "is_active": True,
                "timeout": 10,
                "note": note,
                "cookie": "session=mock-cookie",
            }
            if rss is not None:
                payload["rss"] = rss
            api_json("POST", "/api/v1/site/", payload)
        sites_body = api_json("GET", "/api/v1/site/?page=1&count=50")
        for item in sites_body["data"]:
            if item.get("domain") in {spec[1] for spec in site_specs}:
                site_ids.append(int(item["id"]))
        if len(site_ids) != 3:
            raise RuntimeError(f"expected 3 sites, got {site_ids}")
        site_ids.sort()

        def parse_sse(payload: bytes) -> list[str]:
            events: list[str] = []
            for line in payload.decode("utf-8", errors="replace").splitlines():
                if line.startswith("event:"):
                    events.append(line.split(":", 1)[1].strip())
            return events

        def round_work(round_index: int) -> None:
            search_paths = []
            for index in range(SEARCHES_PER_ROUND):
                keyword = urllib.parse.quote(f"Show-r{round_index}-{index}")
                search_paths.append(
                    f"/api/v1/search/title?keyword={keyword}&mtype="
                    f"{urllib.parse.quote('电视剧')}&page=0&sites="
                    + ",".join(str(site_id) for site_id in site_ids)
                )

            def run_search(path: str) -> None:
                status, _, response = request("GET", f"{base}{path}", bearer=token)
                if status != 200:
                    raise RuntimeError(f"search failed ({status}) {path}: {response[:200]!r}")
                payload = json.loads(response)
                if not payload.get("success") or not payload.get("data"):
                    raise RuntimeError(f"search returned no data: {path}")

            with concurrent.futures.ThreadPoolExecutor(max_workers=SEARCHES_PER_ROUND) as pool:
                list(pool.map(run_search, search_paths))

            def run_sse(index: int) -> None:
                keyword = urllib.parse.quote(f"Stream-r{round_index}-{index}")
                path = (
                    f"/api/v1/search/title/stream?keyword={keyword}&mtype="
                    f"{urllib.parse.quote('电视剧')}&page=0&sites="
                    + ",".join(str(site_id) for site_id in site_ids)
                )
                status, headers, response = request(
                    "GET", f"{base}{path}", cookie=cookie, timeout=30.0
                )
                if status != 200:
                    raise RuntimeError(f"SSE failed ({status}) {path}: {response[:200]!r}")
                content_type = headers.get("Content-Type") or headers.get("content-type") or ""
                if "text/event-stream" not in content_type:
                    raise RuntimeError(f"unexpected SSE content type: {content_type!r}")
                events = parse_sse(response)
                for required in ("start", "site", "result", "done"):
                    if required not in events:
                        raise RuntimeError(
                            f"SSE missing {required!r} event: {events[:20]}"
                        )

            with concurrent.futures.ThreadPoolExecutor(max_workers=SSE_PER_ROUND) as pool:
                list(pool.map(run_sse, range(SSE_PER_ROUND)))

            # Torrent cache writes/eviction: read a page, delete one entry, then
            # the next search round repopulates it.
            cache_body = api_json("GET", "/api/v1/torrent/cache?page=1&count=20&brief=true")
            cache_data = cache_body.get("data") or {}
            cache_count = int(cache_data.get("count") or 0)
            if cache_count > 2000:
                raise RuntimeError(f"torrent cache exceeded hard cap: {cache_count}")
            entries = cache_data.get("data") or []
            if entries:
                first = entries[0]
                api_json(
                    "DELETE",
                    f"/api/v1/torrent/cache/{first['domain']}/{first['hash']}",
                )

            # Site CRUD each round: create -> update priority -> delete.
            temp_domain = f"temp-{round_index}.site"
            temp_payload = {
                "name": f"Temp Site {round_index}",
                "domain": temp_domain,
                "url": f"http://127.0.0.1:{mock.port}/html/",
                "pri": 100 + round_index,
                "is_active": True,
                "timeout": 10,
                "note": {"schema": "nexusphp"},
            }
            api_json("POST", "/api/v1/site/", temp_payload)
            temp_site = api_json("GET", f"/api/v1/site/domain/{temp_domain}")
            temp_id = int(temp_site["data"]["id"])
            api_json("POST", "/api/v1/site/priorities", [{"id": temp_id, "pri": 200}])
            api_json("DELETE", f"/api/v1/site/{temp_id}")

        for warmup_index in range(args.warmup_rounds):
            round_work(-1 - warmup_index)
        samples: list[int] = []
        for round_index in range(args.rounds):
            round_work(round_index)
            rss_kb = int(
                subprocess.check_output(
                    ["ps", "-o", "rss=", "-p", str(proc.pid)], text=True
                ).strip()
            )
            samples.append(rss_kb)
            cache_body = api_json("GET", "/api/v1/torrent/cache?page=1&count=1&brief=true")
            cache_count = int((cache_body.get("data") or {}).get("count") or 0)
            if cache_count > 2000:
                raise RuntimeError(f"torrent cache exceeded hard cap: {cache_count}")
            print(
                f"round {round_index + 1}: RSS {rss_kb} KB ({rss_kb / 1024:.2f} MB), "
                f"cache entries {cache_count}"
            )

        peak = max(samples)
        growth = samples[-1] - samples[0]
        print(
            f"peak RSS: {peak} KB ({peak / 1024:.2f} MB); "
            f"growth round1->last: {growth} KB"
        )
        if peak > args.max_rss_kb:
            print(
                f"FAIL: peak RSS {peak} KB exceeds {args.max_rss_kb} KB",
                file=sys.stderr,
            )
            return 1
        if growth > args.max_growth_kb:
            print(
                f"FAIL: RSS growth {growth} KB exceeds {args.max_growth_kb} KB",
                file=sys.stderr,
            )
            return 1
        print("PASS: steady RSS within budget")
        return 0
    finally:
        proc.send_signal(signal.SIGTERM)
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)
        for thread in drain_threads:
            thread.join(timeout=1)
        if proc.returncode not in (0, None) and stderr_tail:
            print("server stderr tail:\n" + "\n".join(stderr_tail), file=sys.stderr)
        mock.shutdown()
        shutil.rmtree(data_dir, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
