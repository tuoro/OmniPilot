#!/usr/bin/env python3
"""Phase 2 release RSS smoke benchmark.

Starts mock TMDB/Douban endpoints and the release `omnipilot` binary, then drives
multiple rounds of local recognition plus cached/scraped HTTP requests while
sampling the server's RSS via `ps`.
"""

from __future__ import annotations

import argparse
import collections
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


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def json_response(handler: http.server.BaseHTTPRequestHandler, payload: dict) -> None:
    body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
    handler.send_response(200)
    handler.send_header("Content-Type", "application/json; charset=utf-8")
    handler.send_header("Content-Length", str(len(body)))
    handler.end_headers()
    handler.wfile.write(body)


class MockHandler(http.server.BaseHTTPRequestHandler):
    provider = "tmdb"

    def log_message(self, *_args: object) -> None:
        return

    def do_GET(self) -> None:  # noqa: N802
        parsed = urllib.parse.urlparse(self.path)
        path = parsed.path.rstrip("/") or "/"
        if self.provider == "tmdb":
            json_response(self, tmdb_payload(path))
        else:
            json_response(self, douban_payload(path))


def tmdb_payload(path: str) -> dict:
    movie = {
        "id": 550,
        "media_type": "movie",
        "title": "Fight Club",
        "original_title": "Fight Club",
        "release_date": "1999-10-15",
        "overview": "A ticking-time-bomb insomniac and a slippery soap salesman.",
        "poster_path": "/poster.jpg",
        "poster": "/poster.jpg",
        "backdrop_path": "/backdrop.jpg",
        "vote_average": 8.4,
        "genre_ids": [18, 53],
    }
    tv = {
        "id": 1396,
        "media_type": "tv",
        "name": "Breaking Bad",
        "title": "Breaking Bad",
        "original_name": "Breaking Bad",
        "original_title": "Breaking Bad",
        "first_air_date": "2008-01-20",
        "release_date": "2008-01-20",
        "overview": "A chemistry teacher turns to crime.",
        "poster_path": "/bb-poster.jpg",
        "poster": "/bb-poster.jpg",
        "backdrop_path": "/bb-backdrop.jpg",
        "vote_average": 9.3,
        "genre_ids": [18, 80],
    }
    if path.startswith("/search/"):
        results = [movie, tv] if path.endswith("/multi") else ([movie] if path.endswith("/movie") else [tv])
        return {"page": 1, "total_pages": 1, "total_results": len(results), "results": results}
    if path.startswith("/movie/"):
        detail = dict(movie)
        detail.update(
            {
                "imdb_id": "tt0137523",
                "runtime": 139,
                "status": "Released",
                "tagline": "Mischief. Mayhem. Soap.",
                "genres": [{"id": 18, "name": "Drama"}],
            }
        )
        return detail
    if "/season/" in path:
        return {
            "id": 3577,
            "air_date": "2008-01-20",
            "name": "Season 1",
            "overview": "First season",
            "poster_path": "/s1.jpg",
            "season_number": 1,
            "vote_average": 8.9,
            "episodes": [
                {
                    "id": 62085,
                    "air_date": "2008-01-20",
                    "episode_number": 1,
                    "episode_type": "standard",
                    "name": "Pilot",
                    "overview": "Walter White starts cooking.",
                    "runtime": 58,
                    "season_number": 1,
                    "still_path": "/e1.jpg",
                    "vote_average": 8.2,
                }
            ],
        }
    if path.startswith("/tv/"):
        detail = dict(tv)
        detail.update(
            {
                "number_of_seasons": 5,
                "number_of_episodes": 62,
                "status": "Ended",
                "tagline": "Remember my name.",
                "genres": [{"id": 18, "name": "Drama"}],
                "seasons": [
                    {
                        "id": 3577,
                        "air_date": "2008-01-20",
                        "episode_count": 7,
                        "name": "Season 1",
                        "overview": "First season",
                        "poster_path": "/s1.jpg",
                        "season_number": 1,
                        "vote_average": 8.9,
                    },
                    {
                        "id": 3578,
                        "air_date": "2009-03-08",
                        "episode_count": 13,
                        "name": "Season 2",
                        "overview": "Second season",
                        "poster_path": "/s2.jpg",
                        "season_number": 2,
                        "vote_average": 9.1,
                    },
                ],
            }
        )
        return detail
    return {"status": "ok"}


def douban_payload(path: str) -> dict:
    item = {
        "id": "1292052",
        "title": "肖申克的救赎",
        "original_title": "The Shawshank Redemption",
        "year": "1994",
        "rating": {"average": 9.7, "value": 9.7},
        "images": {"large": "https://img.example/poster.jpg", "medium": "https://img.example/poster.jpg"},
        "pic": "https://img.example/poster.jpg",
        "cover": "https://img.example/poster.jpg",
        "uri": "https://movie.douban.com/subject/1292052/",
        "card_subtitle": "1994 / 美国 / 剧情 犯罪",
        "episodes_count": 0,
        "type": "movie",
    }
    if path.startswith("/search/"):
        return {"total": 1, "count": 1, "start": 0, "subjects": [item], "items": [item]}
    detail = dict(item)
    detail.update(
        {
            "intro": "Two imprisoned men bond over a number of years.",
            "genres": ["剧情", "犯罪"],
            "countries": ["美国"],
            "pubdate": ["1994-09-10"],
            "duration": "142分钟",
            "episodes_count": 0,
            "seasons_count": 0,
        }
    )
    return detail


def start_mock(provider: str) -> tuple[http.server.ThreadingHTTPServer, int]:
    handler = type(f"{provider.title()}Handler", (MockHandler,), {"provider": provider})
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, int(server.server_address[1])


def request(
    method: str,
    url: str,
    *,
    bearer: str | None = None,
    body: bytes | None = None,
    content_type: str | None = None,
    timeout: float = 15.0,
) -> tuple[int, dict[str, str], bytes]:
    headers: dict[str, str] = {}
    if bearer:
        headers["Authorization"] = f"Bearer {bearer}"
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
    parser.add_argument("--warmup-rounds", type=int, default=40)
    parser.add_argument("--rounds", type=int, default=6)
    parser.add_argument("--requests-per-round", type=int, default=120)
    parser.add_argument("--max-rss-kb", type=int, default=20 * 1024)
    parser.add_argument("--max-growth-kb", type=int, default=1024)
    args = parser.parse_args()

    binary = Path(args.binary).resolve()
    if not binary.is_file():
        print(f"binary not found: {binary}", file=sys.stderr)
        return 2

    tmdb_server, tmdb_port = start_mock("tmdb")
    douban_server, douban_port = start_mock("douban")
    data_dir = Path(tempfile.mkdtemp(prefix="omnipilot-rss-"))
    port = free_port()
    env = os.environ.copy()
    env.update(
        {
            "OMNIPILOT_TMDB_API_KEY": "rss-benchmark-key",
            "OMNIPILOT_TMDB_API_DOMAIN": f"http://127.0.0.1:{tmdb_port}",
            "OMNIPILOT_DOUBAN_API_DOMAIN": f"http://127.0.0.1:{douban_port}",
            "OMNIPILOT_DOUBAN_ENABLED": "true",
        }
    )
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
        for _ in range(100):
            try:
                status, _, _ = request("GET", f"{base}/health/live", timeout=1.0)
                if status == 200:
                    break
            except OSError:
                time.sleep(0.05)
        else:
            raise RuntimeError("server did not become healthy")

        password = "RssBenchAdminPass1!"
        api_key = "rss-benchmark-api-key-123456"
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
        status, _, body = request(
            "POST",
            f"{base}/api/v1/login/access-token",
            body=form,
            content_type="application/x-www-form-urlencoded",
        )
        if status != 200:
            raise RuntimeError(f"login failed: {status} {body!r}")
        token = json.loads(body)["access_token"]

        def call(path: str) -> int:
            status, _, _ = request("GET", f"{base}{path}", bearer=token)
            return status

        def drive(round_index: int) -> None:
            for index in range(args.requests_per_round):
                kind = index % 6
                suffix = f"{round_index}-{index}"
                if kind == 0:
                    path = "/api/v1/media/recognize?title=" + urllib.parse.quote(
                        f"Show {suffix} S01E01 1080p WEB-DL H264 AAC"
                    )
                elif kind == 1:
                    path = "/api/v1/media/recognize_file?path=" + urllib.parse.quote(
                        f"/tv/Show {suffix} (2024)/Season 1/Show.S01E{index % 9 + 1}.1080p.mkv"
                    )
                elif kind == 2:
                    path = "/api/v1/media/search?title=" + urllib.parse.quote(
                        f"Breaking Bad {suffix}"
                    )
                elif kind == 3:
                    path = "/api/v1/media/tmdb:1396?type_name=" + urllib.parse.quote("电视剧")
                elif kind == 4:
                    path = "/api/v1/tmdb/1396/1"
                else:
                    path = "/api/v1/douban/1292052"
                status = call(path)
                if status != 200:
                    raise RuntimeError(f"request failed ({status}): {path}")

        # Warm the bounded L1/L2 caches to steady state before sampling; RSS
        # growth during this phase is bounded-cache fill, not a leak.
        for warmup_index in range(args.warmup_rounds):
            drive(-2 - warmup_index)
        samples: list[int] = []
        for round_index in range(args.rounds):
            drive(round_index)
            rss_kb = int(
                subprocess.check_output(["ps", "-o", "rss=", "-p", str(proc.pid)], text=True).strip()
            )
            samples.append(rss_kb)
            print(f"round {round_index + 1}: RSS {rss_kb} KB ({rss_kb / 1024:.2f} MB)")

        peak = max(samples)
        growth = samples[-1] - samples[0]
        print(f"peak RSS: {peak} KB ({peak / 1024:.2f} MB); growth round1->last: {growth} KB")
        if peak > args.max_rss_kb:
            print(f"FAIL: peak RSS {peak} KB exceeds {args.max_rss_kb} KB", file=sys.stderr)
            return 1
        if growth > args.max_growth_kb:
            print(f"FAIL: RSS growth {growth} KB exceeds {args.max_growth_kb} KB", file=sys.stderr)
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
        tmdb_server.shutdown()
        douban_server.shutdown()
        shutil.rmtree(data_dir, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
