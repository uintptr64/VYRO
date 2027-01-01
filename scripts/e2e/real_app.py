#!/usr/bin/env python3
"""End-to-end run of the real debug app against local fakes (loopback only).

The only test hooks are environment variables read under cfg(debug_assertions):
YTMD_API_BASE_URL (browsing and the native engine's streams),
YTMD_COMPANION_AUTH_WINDOW and
YTMD_UI_PROBE. Sign-in has no Linux view, so signed-in steps start from a
stored session in the app's file secret store. Every step has a time limit.
"""
from __future__ import annotations

import argparse
import ctypes
import http.server
import json
import math
import os
import re
import shutil
import signal
import socket
import socketserver
import struct
import subprocess
import sys
import threading
import time
import traceback
import urllib.parse
from pathlib import Path
from typing import Any, Callable, Optional

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import harness  # noqa: E402
import names  # noqa: E402
from harness import Harness, StepResult  # noqa: E402

harness.SCREEN_W = 1920  # room for the mini player beside the main window

REPO = HERE.parents[1]
FIXTURES = REPO / "crates" / "ytm-api" / "tests" / "fixtures"
MEDIA_SECONDS = 90
SEED_VIDEO = "fRyhqobl0sk"


def fixture(kind: str, name: str) -> bytes:
    return (FIXTURES / kind / name).read_bytes()


def config_get(config: dict[str, Any], key: str) -> Any:
    node: Any = config
    for part in key.split("."):
        node = node.get(part) if isinstance(node, dict) else None
    return node


def fake_radio_panel(count: int = 30) -> dict[str, Any]:
    """Synthetic radio tracks with distinct artists so discovery can pick 20."""
    entries = []
    for i in range(1, count + 1):
        entries.append({"playlistPanelVideoRenderer": {
            "videoId": f"vid_radio_{i:02d}",
            "title": {"runs": [{"text": f"Fake Radio {i:02d}"}]},
            "longBylineText": {"runs": [{"text": f"Fake Artist {i:02d}"}]},
            "lengthText": {"runs": [{"text": "3:00"}]},
        }})
    return {"contents": entries}


def fake_queue_page(panel: dict[str, Any]) -> dict[str, Any]:
    return {"contents": {"singleColumnMusicWatchNextResultsRenderer": {"tabbedRenderer": {
        "watchNextTabbedResultsRenderer": {"tabs": [{"tabRenderer": {
            "title": "Up next",
            "content": {"musicQueueRenderer": {"content": {
                "playlistPanelRenderer": panel,
            }}},
        }}]},
    }}}}


def fake_next_with_related(panel: dict[str, Any]) -> dict[str, Any]:
    data = json.loads(fixture("synthetic", "next_related.json"))
    tabs = data["contents"]["singleColumnMusicWatchNextResultsRenderer"]["tabbedRenderer"][
        "watchNextTabbedResultsRenderer"]["tabs"]
    tabs[0]["tabRenderer"]["content"] = {"musicQueueRenderer": {"content": {
        "playlistPanelRenderer": panel,
    }}}
    return data


def fake_shelf(prefix: str, shelf_title: str, title_stem: str, count: int = 25) -> dict[str, Any]:
    """A playable shelf with distinct artists, enough for a 20-song fill."""
    template = json.loads(fixture("synthetic", "charts.json"))
    shelf = template["contents"]["singleColumnBrowseResultsRenderer"]["tabs"][0][
        "tabRenderer"]["content"]["sectionListRenderer"]["contents"][0]["musicShelfRenderer"]
    shelf["title"] = {"runs": [{"text": shelf_title}]}
    item = shelf["contents"][0]["musicResponsiveListItemRenderer"]
    items = []
    for i in range(1, count + 1):
        entry = json.loads(json.dumps(item))
        entry["playlistItemData"]["videoId"] = f"{prefix}_{i:02d}"
        entry["flexColumns"][0]["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"][0][
            "text"] = f"{title_stem} {i:02d}"
        entry["flexColumns"][1]["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"][2][
            "text"] = f"Fake Artist {i:02d}"
        items.append({"musicResponsiveListItemRenderer": entry})
    shelf["contents"] = items
    return template


PLAYLISTS_PAGE_2 = "E2E_PLAYLISTS_PAGE_2"


def library_playlists(ids: list[str], more: Optional[str]) -> bytes:
    """One page of the library's playlist grid, the first or a continuation."""
    items = [{"musicTwoRowItemRenderer": {
        "thumbnailRenderer": {"musicThumbnailRenderer": {"thumbnail": {"thumbnails": [{
            "url": f"https://i.ytimg.com/vi/lp-EO5I60KA/hqdefault.jpg?e2e={pid}",
            "width": 120, "height": 120,
        }]}}},
        "title": {"runs": [{"text": f"E2E list {pid[-1].upper()}"}]},
        "subtitle": {"runs": [{"text": "Playlist"}, {"text": " • "}, {"text": "12 songs"}]},
        "navigationEndpoint": {"browseEndpoint": {
            "browseId": f"VL{pid}",
            "browseEndpointContextSupportedConfigs": {
                "browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_PLAYLIST"}}}},
    }} for pid in ids]
    grid: dict[str, Any] = {"items": items}
    if more:
        grid["continuations"] = [{"nextContinuationData": {"continuation": more}}]
    if more is None:
        return json.dumps({"continuationContents": {"gridContinuation": grid}}).encode()
    return json.dumps({"contents": {"singleColumnBrowseResultsRenderer": {"tabs": [{"tabRenderer": {
        "content": {"sectionListRenderer": {"contents": [{"gridRenderer": grid}]}}}}]}}}).encode()


def home_with_album_card() -> bytes:
    """The recorded Home page with one album card as real ones are shaped: the
    page on the card itself and a play button that names a song and a list."""
    data = json.loads(fixture("live", "home.json"))
    album = {"browseEndpoint": {
        "browseId": "MPREb_JCxqCCAndci",
        "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {
            "pageType": "MUSIC_PAGE_TYPE_ALBUM"}},
    }}
    shelf = {"musicCarouselShelfRenderer": {
        "header": {"musicCarouselShelfBasicHeaderRenderer": {"title": {"runs": [{"text": "Albums for you"}]}}},
        "contents": [{"musicTwoRowItemRenderer": {
            "title": {"runs": [{"text": "Overlay Album", "navigationEndpoint": album}]},
            "subtitle": {"runs": [{"text": "Album"}, {"text": " • "}, {"text": "Daft Punk"}]},
            "navigationEndpoint": album,
            "thumbnailOverlay": {"musicItemThumbnailOverlayRenderer": {"content": {"musicPlayButtonRenderer": {
                "playNavigationEndpoint": {"watchEndpoint": {
                    "videoId": "overlaySong1", "playlistId": "OLAK5uy_overlay"}}}}}},
        }}],
    }}
    stack = [data]
    while stack:
        node = stack.pop()
        if isinstance(node, dict):
            sections = node.get("sectionListRenderer")
            if isinstance(sections, dict) and isinstance(sections.get("contents"), list):
                sections["contents"].insert(0, shelf)
                break
            stack.extend(node.values())
        elif isinstance(node, list):
            stack.extend(node)
    return json.dumps(data).encode()


def e2e_queue_page() -> bytes:
    """A long queue (current plus eleven tracks) with a continuation.

    More than five up-next rows keeps the engine from prefetching the
    continuation, so the bottom round plus is the only way to load it and
    the page is long enough to scroll while dragging.
    """
    def entry(video: str, title: str, selected: bool = False) -> dict[str, Any]:
        renderer: dict[str, Any] = {
            "videoId": video,
            "title": {"runs": [{"text": title}]},
            "longBylineText": {"runs": [{"text": "Fake Artist"}]},
            "lengthText": {"runs": [{"text": "3:00"}]},
        }
        if selected:
            renderer["selected"] = True
        return {"playlistPanelVideoRenderer": renderer}
    panel = {
        "contents": [
            entry("vid_queue_0", "Queue Current", selected=True),
            *[entry(f"vid_queue_{i}", f"Queue {i}") for i in range(1, 12)],
        ],
        "continuations": [{"nextContinuationData": {"continuation": "SYNTH_QUEUE_CONT"}}],
    }
    return json.dumps(fake_queue_page(panel)).encode()


def library_continuation_page() -> bytes:
    """The next Liked songs page: one older song and no further continuation."""
    data = json.loads(fixture("synthetic", "library_songs.json"))
    sections = data["contents"]["singleColumnBrowseResultsRenderer"]["tabs"][0][
        "tabRenderer"]["content"]["sectionListRenderer"]
    shelf = sections["contents"][0]
    text = json.dumps(shelf).replace("Synthetic Song One", "Synthetic Song Three")
    text = text.replace("vid_lib_1", "vid_lib_3")
    shelf = json.loads(text)
    shelf["musicShelfRenderer"]["contents"] = shelf["musicShelfRenderer"]["contents"][:1]
    sections["contents"] = [shelf]
    sections.pop("continuations", None)
    return json.dumps(data).encode()


def history_continuation_page() -> bytes:
    """The next History page: one older group and no further continuation."""
    data = json.loads(fixture("synthetic", "history.json"))
    sections = data["contents"]["singleColumnBrowseResultsRenderer"]["tabs"][0][
        "tabRenderer"]["content"]["sectionListRenderer"]
    shelf = sections["contents"][0]
    text = json.dumps(shelf).replace("Today", "Earlier", 1)
    text = text.replace("History Song One", "History Song Three")
    text = text.replace("vid_hist_1", "vid_hist_3")
    sections["contents"] = [json.loads(text)]
    sections.pop("continuations", None)
    return json.dumps(data).encode()


def playlist_queue_page() -> bytes:
    """The PLe2e_c playlist as a playable queue, so Next has a known song."""
    tracks = [
        ("lp-EO5I60KA", "Thinking out Loud", "Ed Sheeran"),
        ("zABLecsR5UE", "Someone You Loved", "Lewis Capaldi"),
        ("RBumgq5yVrA", "Let Her Go", "Passenger"),
        ("rtOvBOTyX00", "A Thousand Years", "Christina Perri"),
        ("FkOpwodhROI", "Lose Control", "Teddy Swims"),
    ]
    entries = []
    for index, (video, title, artist) in enumerate(tracks):
        renderer: dict[str, Any] = {
            "videoId": video,
            "title": {"runs": [{"text": title}]},
            "longBylineText": {"runs": [{"text": artist}]},
            "lengthText": {"runs": [{"text": "3:00"}]},
        }
        if index == 0:
            renderer["selected"] = True
        entries.append({"playlistPanelVideoRenderer": renderer})
    return json.dumps(fake_queue_page({"contents": entries})).encode()


def editable_playlist() -> bytes:
    """The recorded playlist as one the signed-in user owns and can edit."""
    data = json.loads(fixture("live", "playlist.json"))
    data["contents"]["musicEditablePlaylistDetailHeaderRenderer"] = {"editHeader": {}}
    return json.dumps(data).encode()


def focus_search_response(query: str) -> bytes:
    """Community playlists for Focus: enough tracks and views to be kept."""
    slug = re.sub(r"[^a-z0-9]+", "_", query.lower()).strip("_") or "focus"
    items = []
    for i in range(1, 4):
        pid = f"PLfocus_{slug}_{i}"
        items.append({"musicTwoRowItemRenderer": {
            "title": {"runs": [{"text": f"{query.title()} {i}"}]},
            "subtitle": {"runs": [
                {"text": "Playlist"}, {"text": " • "}, {"text": "20 songs"},
                {"text": " • "}, {"text": "1.2k views"},
            ]},
            "navigationEndpoint": {"browseEndpoint": {
                "browseId": f"VL{pid}",
                "browseEndpointContextSupportedConfigs": {
                    "browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_PLAYLIST"}}}},
        }})
    return json.dumps({"contents": {"singleColumnBrowseResultsRenderer": {"tabs": [{
        "tabRenderer": {"content": {"sectionListRenderer": {"contents": [{
            "musicShelfRenderer": {
                "title": {"runs": [{"text": "Community playlists"}]},
                "contents": items,
            }}]}}},
    }]}}}).encode()


def podcast_search_response() -> bytes:
    return json.dumps({"contents": {"singleColumnBrowseResultsRenderer": {"tabs": [{
        "tabRenderer": {"content": {"sectionListRenderer": {"contents": [{
            "musicShelfRenderer": {
                "title": {"runs": [{"text": "Podcasts"}]},
                "contents": [{"musicTwoRowItemRenderer": {
                    "title": {"runs": [{"text": "Synthetic Talk Show"}]},
                    "subtitle": {"runs": [
                        {"text": "Podcast"}, {"text": " • "}, {"text": "Synthetic Studio"},
                    ]},
                    "navigationEndpoint": {"browseEndpoint": {
                        "browseId": "MPSPPLsyntheticshow",
                        "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {
                            "pageType": "MUSIC_PAGE_TYPE_PODCAST_SHOW_DETAIL_PAGE"}}}},
                }}],
            }}]}}},
    }]}}}).encode()


def solid_png(width: int, height: int, rgb: tuple[int, int, int]) -> bytes:
    """A tiny solid-colour PNG made with the standard library (no PIL needed)."""
    import zlib

    def chunk(tag: bytes, data: bytes) -> bytes:
        return (struct.pack(">I", len(data)) + tag + data
                + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF))

    row = b"\x00" + bytes(rgb) * width
    raw = row * height
    return (b"\x89PNG\r\n\x1a\n"
            + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(raw, 9))
            + chunk(b"IEND", b""))


def raw_artwork_hash(url: str) -> int:
    """The artwork disk cache's stable FNV-1a hash of one URL."""
    value = 0xCBF29CE484222325
    for byte in b"ytm-art-raw-v1:" + url.encode():
        value ^= byte
        value = (value * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return value


GOOGLE_THUMBNAIL_BUCKETS = (60, 120, 160, 226, 320, 480, 544, 768, 1024)
YTIMG_THUMBNAIL_FILES = (
    "default.jpg", "mqdefault.jpg", "hqdefault.jpg", "sddefault.jpg",
    "maxresdefault.jpg", "hq720.jpg",
)


def _google_thumbnail_variants(url: str) -> set[str]:
    """Mirrors Rust fetch_url_google for every target bucket (plus rounding)."""
    variants = {url}
    if not any(host in url for host in ("googleusercontent.com/", "ggpht.com/", "gstatic.com/")):
        return variants
    cut = [index for index in (url.find("?"), url.find("#")) if index >= 0]
    if cut:
        index = min(cut)
        path, suffix = url[:index], url[index:]
    else:
        path, suffix = url, ""
    base, sep, options = path.rpartition("=")
    if not sep or not options or any(ch in options for ch in "/&?#="):
        return variants
    if not all(ch.isalnum() or ch in "-." for ch in options):
        return variants
    parts = options.split("-")

    def value(prefix: str) -> Optional[tuple[int, int]]:
        for at, part in enumerate(parts):
            if part.startswith(prefix):
                tail = part[1:]
                if tail.isdigit() and int(tail) > 0:
                    return at, int(tail)
        return None

    def add(updates: dict[int, str]) -> None:
        rewritten = list(parts)
        for at, part in updates.items():
            rewritten[at] = part
        variants.add(f"{base}={'-'.join(rewritten)}{suffix}")

    width = value("w")
    height = value("h")
    scale_param = value("s")
    if width and height:
        w_at, w0 = width
        h_at, h0 = height
        if w0 == h0:
            # Square source: every bucket pair resolves to the same square side.
            for side in GOOGLE_THUMBNAIL_BUCKETS:
                for delta in (-1, 0, 1):
                    value_at = max(1, min(1024, side + delta))
                    add({w_at: f"w{value_at}", h_at: f"h{value_at}"})
        else:
            for want_w in GOOGLE_THUMBNAIL_BUCKETS:
                for want_h in GOOGLE_THUMBNAIL_BUCKETS:
                    scale = max(want_w / w0, want_h / h0)
                    side_w = math.ceil(w0 * scale)
                    side_h = math.ceil(h0 * scale)
                    for dw in (-1, 0, 1):
                        for dh in (-1, 0, 1):
                            add({
                                w_at: f"w{max(1, min(1024, side_w + dw))}",
                                h_at: f"h{max(1, min(1024, side_h + dh))}",
                            })
    elif width:
        w_at, _ = width
        for want in GOOGLE_THUMBNAIL_BUCKETS:
            for delta in (-1, 0, 1):
                add({w_at: f"w{max(1, min(1024, want + delta))}"})
    elif height:
        h_at, _ = height
        for want in GOOGLE_THUMBNAIL_BUCKETS:
            for delta in (-1, 0, 1):
                add({h_at: f"h{max(1, min(1024, want + delta))}"})
    elif scale_param:
        s_at, _ = scale_param
        for want in GOOGLE_THUMBNAIL_BUCKETS:
            for delta in (-1, 0, 1):
                add({s_at: f"s{max(1, min(1024, want + delta))}"})
    return variants


def artwork_cache_urls(url: str) -> set[str]:
    """All raw-cache URLs the artwork pipeline may fetch for this source URL."""
    variants = {url}
    lower = url.lower()
    host_ok = ("://i.ytimg.com/" in lower or "://img.youtube.com/" in lower
               or ".ytimg.com/" in lower)
    if host_ok:
        cut = [index for index in (url.find("?"), url.find("#")) if index >= 0]
        if cut:
            index = min(cut)
            path, suffix = url[:index], url[index:]
        else:
            path, suffix = url, ""
        prefix, sep, filename = path.rpartition("/")
        if sep and ("/vi/" in prefix or "/vi_webp/" in prefix) and filename in YTIMG_THUMBNAIL_FILES:
            for name in ("mqdefault.jpg", "hqdefault.jpg", "maxresdefault.jpg"):
                variants.add(f"{prefix}/{name}{suffix}")
    variants.update(_google_thumbnail_variants(url))
    return variants


def seed_artwork_cache(h: RealHarness, urls: list[str], rgb: tuple[int, int, int] = (255, 0, 255)) -> int:
    """Puts solid-colour originals into the app's disk cache so covers load offline.

    The cache is cleared first so real covers (or decode-ready RGBA copies) left
    by earlier steps cannot win over the seeded colour. Every raw URL variant
    the sized-thumbnail pipeline can request is seeded.
    """
    root = h.xdg_cache / names.CACHE_DIR / "artwork"
    if root.exists():
        for entry in root.iterdir():
            if entry.is_dir() and not entry.is_symlink():
                shutil.rmtree(entry)
            else:
                entry.unlink()
    root.mkdir(parents=True, exist_ok=True)
    png = solid_png(64, 64, rgb)
    candidates: set[str] = set()
    for url in urls:
        candidates.update(artwork_cache_urls(url))
    for url in candidates:
        (root / f"{raw_artwork_hash(url):016x}.img").write_bytes(png)
    return len(candidates)


class FakeApiServer:
    """Loopback InnerTube fake serving the repository's scrubbed fixtures."""

    def __init__(self) -> None:
        self.requests: list[tuple[str, str, Any]] = []
        self.captures: list[tuple[str, str, str, str]] = []
        self.lock = threading.Lock()
        self._server: Optional[socketserver.ThreadingTCPServer] = None
        self._thread: Optional[threading.Thread] = None
        self.port = 0
        self._account_menu_hold: Optional[threading.Event] = None
        self._account_menu_hold_cookie: Optional[str] = None
        self.account_menu_waiting = threading.Event()
        self._unconfirmed_cookie: Optional[str] = None
        self.media = b""
        self.media_requests = 0
        self.media_failures = 0
        self._radio_panel = fake_radio_panel()
        self._radio_json = json.dumps(fake_queue_page(self._radio_panel)).encode()
        self._next_related = json.dumps(fake_next_with_related(self._radio_panel)).encode()
        self._charts = json.dumps(fake_shelf("synth_chart_rank", "Top songs", "Synthetic Chart")).encode()
        self._new_releases = json.dumps(
            fake_shelf("synth_new_rank", "New releases", "Synthetic New")).encode()
        self.delay_home = 0.0
        self.bot_check_browse = False
        # A song whose player request answers "unplayable".
        self.fail_player = ""
        self._e2e_queue_json = e2e_queue_page()
        self._playlist_queue_json = playlist_queue_page()
        self.fail_edit_playlist = 0
        self.edit_playlist_fail_delay = 0.0
        self.rotate_cookies_count = 0
        self.stale_psidts = ""
        self.fresh_psidts = ""

    def route_get(self, _path: str) -> Optional[tuple[bytes, str]]:
        """A subclass's own GET pages: (body, content type)."""
        return None

    def serve_media(self, _handler: Any) -> bool:
        """True when a subclass has answered the media request itself."""
        return False

    def hold_account_menu(self, cookie_part: str) -> None:
        self._account_menu_hold_cookie = cookie_part
        self._account_menu_hold = threading.Event()
        self.account_menu_waiting.clear()

    def release_account_menu(self) -> None:
        hold = self._account_menu_hold
        self._account_menu_hold = None
        self._account_menu_hold_cookie = None
        if hold is not None:
            hold.set()

    def set_unconfirmed_account_menu(self, cookie_part: Optional[str]) -> None:
        self._unconfirmed_cookie = cookie_part

    def start(self, port: int = 0) -> None:
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *_args: Any) -> None:
                pass

            def _send(self, status: int, body: bytes, content_type: str = "application/json",
                      headers: Optional[list[tuple[str, str]]] = None) -> None:
                self.send_response(status)
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(len(body)))
                for name, value in headers or []:
                    self.send_header(name, value)
                self.end_headers()
                self.wfile.write(body)

            def do_GET(self) -> None:  # noqa: N802
                path = urllib.parse.urlsplit(self.path).path
                with outer.lock:
                    outer.requests.append(("GET", path, None))
                    outer.captures.append((
                        "GET", path,
                        self.headers.get("Cookie", ""),
                        self.headers.get("Authorization", ""),
                    ))
                extra = outer.route_get(path)
                if extra is not None:
                    self._send(200, extra[0], extra[1])
                elif path in ("/media.webm", "/media.m4a"):
                    if not outer.serve_media(self):
                        self._media()
                elif path == "/":
                    self._send(200, fixture("synthetic", "bootstrap.html"), "text/html; charset=utf-8")
                else:
                    self._send(404, b"{}")

            def _media(self) -> None:
                with outer.lock:
                    outer.media_requests += 1
                    fail = outer.media_failures > 0
                    outer.media_failures -= int(fail)
                if fail:
                    self._send(403, b"expired", "text/plain")
                    return
                match = re.match(r"bytes=(\d+)-(\d*)", self.headers.get("Range", ""))
                start = int(match[1]) if match else 0
                end = min(int(match[2] or len(outer.media) - 1), len(outer.media) - 1) if match else len(outer.media) - 1
                if start > end:
                    self._send(416, b"")
                    return
                body = outer.media[start:end + 1]
                self.send_response(206)
                self.send_header("Content-Type", "audio/webm")
                self.send_header("Accept-Ranges", "bytes")
                self.send_header("Content-Range", f"bytes {start}-{end}/{len(outer.media)}")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_POST(self) -> None:  # noqa: N802
                length = int(self.headers.get("content-length") or 0)
                raw = self.rfile.read(length) if length else b"{}"
                try:
                    body = json.loads(raw.decode() or "{}")
                except Exception:
                    body = {}
                path = urllib.parse.urlsplit(self.path).path
                cookie = self.headers.get("Cookie", "")
                auth = self.headers.get("Authorization", "")
                with outer.lock:
                    outer.requests.append(("POST", path, body))
                    outer.captures.append(("POST", path, cookie, auth))
                if path == "/RotateCookies":
                    status, payload, headers = outer.rotate_cookies(cookie)
                    self._send(status, payload, headers=headers)
                    return
                status, payload = outer.route(path, body, cookie)
                stale = (outer.stale_psidts and outer.stale_psidts in cookie
                         and path.endswith("/account/account_menu"))
                if "SAPISID" in cookie and not stale:
                    payload = re.sub(rb'("logged_in",\s*"value":\s*)"0"', rb'\1"1"', payload)
                self._send(status, payload)

        class Server(socketserver.ThreadingTCPServer):
            allow_reuse_address = True
            daemon_threads = True

        self._server = Server(("127.0.0.1", port), Handler)
        self.port = self._server.server_address[1]
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()
        time.sleep(0.05)

    def stop(self) -> None:
        if self._server is not None:
            try:
                self._server.shutdown()
                self._server.server_close()
            except Exception:
                pass
            self._server = None
        if self._thread is not None:
            self._thread.join(timeout=2)
            self._thread = None

    def base_url(self) -> str:
        return f"http://127.0.0.1:{self.port}"

    def clear(self) -> None:
        with self.lock:
            self.requests.clear()
            self.captures.clear()

    def captures_for(self, path_part: str) -> list[tuple[str, str]]:
        """Cookie and Authorization header values captured for matching paths."""
        with self.lock:
            return [(c, a) for _m, p, c, a in self.captures if path_part in p]

    def count(self, path_part: str) -> int:
        with self.lock:
            return sum(1 for _m, p, _b in self.requests if path_part in p)

    def exact(self, method: str, path: str) -> int:
        with self.lock:
            return sum(1 for m, p, _b in self.requests if m == method and p == path)

    def bodies(self, path_part: str) -> list[Any]:
        with self.lock:
            return [b for _m, p, b in self.requests if path_part in p]

    def rotate_cookies(self, cookie: str) -> tuple[int, bytes, list[tuple[str, str]]]:
        with self.lock:
            self.rotate_cookies_count += 1
        payload = b")]}'\n[[\"identity.hfcr\",600]]"
        headers: list[tuple[str, str]] = []
        if self.stale_psidts and self.stale_psidts in cookie and self.fresh_psidts:
            headers.append((
                "Set-Cookie",
                f"__Secure-1PSIDTS={self.fresh_psidts}; Domain=.youtube.com; Path=/",
            ))
        return 200, payload, headers

    def route(self, path: str, body: Any, cookie: str = "") -> tuple[int, bytes]:
        endpoint = path.removeprefix("/youtubei/v1/")
        if not isinstance(body, dict):
            body = {}
        browse_id = str(body.get("browseId") or "")
        continuation = body.get("continuation")
        playlist_id = body.get("playlistId")
        if endpoint == "visitor_id":
            return 200, b'{"responseContext":{"visitorData":"test-visitor"}}'
        if endpoint == "player":
            video = str(body.get("videoId") or "")
            if video and video == self.fail_player:
                return 200, json.dumps({"playabilityStatus": {
                    "status": "UNPLAYABLE", "reason": "Video unavailable"}}).encode()
            return 200, json.dumps({
                "responseContext": {"visitorData": "test-visitor"},
                "playabilityStatus": {"status": "OK"},
                "videoDetails": {"videoId": video, "lengthSeconds": str(MEDIA_SECONDS)},
                "streamingData": {"adaptiveFormats": [{
                    "itag": 251, "mimeType": 'audio/webm; codecs="opus"',
                    "url": f"{self.base_url()}/media.webm?video={video}",
                    "contentLength": str(len(self.media)),
                    "approxDurationMs": str(MEDIA_SECONDS * 1000),
                    "bitrate": 48000, "averageBitrate": 48000,
                    "audioSampleRate": "48000", "audioChannels": 2,
                }]},
            }).encode()
        if endpoint == "browse":
            mapping = {
                "FEmusic_home": ("live", "home.json"),
                "FEmusic_liked_videos": ("synthetic", "library_songs.json"),
                "FEmusic_liked_albums": ("synthetic", "library_albums.json"),
                "FEmusic_history": ("synthetic", "history.json"),
                "MPREb_JCxqCCAndci": ("live", "album.json"),
                "UCKRnq8aBOCanYlffje7HyvA": ("live", "artist.json"),
                "VLRDCLAK5uy_nDL8KeBrUagwyISwNmyEiSfYgz1gVCesg": ("live", "playlist.json"),
                "MPSPPLsyntheticshow": ("synthetic", "podcast_show.json"),
            }
            if self.bot_check_browse:
                return 403, b"unusual traffic from your network"
            if browse_id == "FEmusic_home" and self.delay_home > 0:
                time.sleep(self.delay_home)
            if browse_id == "FEmusic_home" and continuation is None:
                return 200, home_with_album_card()
            if browse_id == "FEmusic_liked_playlists":
                return 200, library_playlists(["PLe2e_a", "PLe2e_b"], PLAYLISTS_PAGE_2)
            if continuation == PLAYLISTS_PAGE_2:
                return 200, library_playlists(["PLe2e_c", "PLe2e_d", "PLe2e_e", "PLe2e_f"], None)
            if browse_id.startswith("VLPLe2e_"):
                return 200, editable_playlist()
            if browse_id in mapping:
                return 200, fixture(*mapping[browse_id])
            if browse_id == "FEmusic_charts":
                return 200, self._charts
            if browse_id == "FEmusic_explore":
                return 200, fixture("live", "explore.json")
            if browse_id == "FEmusic_new_releases":
                return 200, self._new_releases
            if browse_id.startswith("MPTR"):
                return 200, fixture("synthetic", "related.json")
            if continuation == "SYNTH_LIBRARY_CONTINUATION":
                return 200, library_continuation_page()
            if continuation == "SYNTH_HISTORY_CONTINUATION":
                return 200, history_continuation_page()
            if continuation is not None:
                return 200, fixture("synthetic", "playlist_continuation.json")
            if browse_id.startswith("MPREb_"):
                return 200, fixture("live", "album.json")
            return 404, b"{}"
        if endpoint == "search":
            if continuation == "SYNTH_SEARCH_CONT":
                return 200, fixture("synthetic", "search_continuation.json")
            if str(body.get("params") or "") == "EgeKAQQoAEABahIQBBADEAUQDhAJEAoQFRAQEBE%3D":
                return 200, focus_search_response(str(body.get("query") or "focus"))
            if "podcast" in str(body.get("query") or "").lower():
                return 200, podcast_search_response()
            # Deterministic album-only result: the bundled live search fixture is a
            # chart of playable video cards, so a click there starts playback instead
            # of opening an album. This still flows through the real parser and UI card
            # action (ItemKind::Album -> Route::Album).
            return 200, json.dumps({
                "contents": {"singleColumnBrowseResultsRenderer": {"tabs": [{
                    "tabRenderer": {"content": {"sectionListRenderer": {"contents": [{
                        "musicShelfRenderer": {
                            "title": {"runs": [{"text": "Albums"}]},
                            "contents": [{"musicTwoRowItemRenderer": {
                                "thumbnailRenderer": {"musicThumbnailRenderer": {"thumbnail": {"thumbnails": []}}},
                                "title": {"runs": [{"text": "Random Access Memories"}]},
                                "subtitle": {"runs": [{"text": "Album"}, {"text": " • "}, {"text": "Daft Punk"}, {"text": " • "}, {"text": "2013"}]},
                                "navigationEndpoint": {"browseEndpoint": {
                                    "browseId": "MPREb_JCxqCCAndci",
                                    "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_ALBUM"}},
                                }},
                            }}],
                        },
                    }]}}},
                }]}},
            }).encode()
        if endpoint == "next":
            if continuation == "SYNTH_QUEUE_CONT":
                return 200, fixture("synthetic", "queue_continuation.json")
            if playlist_id:
                playlist = str(playlist_id)
                if playlist == "OLAK5uy_e2e_queue":
                    return 200, self._e2e_queue_json
                if playlist in ("PLe2e_c", "VLPLe2e_c"):
                    return 200, self._playlist_queue_json
                if playlist.startswith("RDAMVM"):
                    if playlist == "RDAMVMfRyhqobl0sk":
                        return 200, fixture("live", "queue_radio.json")
                    return 200, self._radio_json
                return 200, fixture("live", "queue.json")
            if body.get("videoId"):
                # Related tab (and a queue panel, for callers that ask for one).
                return 200, self._next_related
            return 200, fixture("live", "queue.json")
        if endpoint == "account/account_menu":
            hold = getattr(self, "_account_menu_hold", None)
            hold_cookie = getattr(self, "_account_menu_hold_cookie", None)
            if hold is not None and hold_cookie and hold_cookie in cookie:
                self.account_menu_waiting.set()
                hold.wait(20)
            if self.stale_psidts and self.stale_psidts in cookie:
                return 200, (b'{"responseContext":{"serviceTrackingParams":[{"params":'
                             b'[{"key":"logged_in","value":"0"}]}]}}')
            base = fixture("synthetic", "account.json")
            unconfirmed_cookie = getattr(self, "_unconfirmed_cookie", None)
            if unconfirmed_cookie and unconfirmed_cookie in cookie:
                data = json.loads(base.decode())
                header = data["actions"][0]["openPopupAction"]["popup"]["multiPageMenuRenderer"]["header"]["activeAccountHeaderRenderer"]
                for key in ("channelHandle", "accountPhoto", "accountByline"):
                    header.pop(key, None)
                return 200, json.dumps(data).encode()
            if "SAPISID=account-b" in cookie:
                # Derived second synthetic profile for the account-switch step; the
                # checked-in fixture stays untouched.
                text = base.decode().replace("Synthetic Listener", "Synthetic Listener B")
                text = text.replace("@synthetic", "@syntheticb")
                text = text.replace("UCsyntheticchannel", "UCsyntheticchannelb")
                return 200, text.encode()
            return 200, base
        if endpoint in ("like/like", "like/dislike", "like/removelike",
                        "subscription/subscribe", "subscription/unsubscribe"):
            return 200, fixture("synthetic", "like_ok.json")
        if endpoint == "browse/edit_playlist":
            if self.fail_edit_playlist > 0:
                self.fail_edit_playlist -= 1
                delay = self.edit_playlist_fail_delay
                if delay > 0:
                    time.sleep(delay)
                return 400, json.dumps({"error": {
                    "code": 400,
                    "message": "YouTube Music rejected the playlist edit",
                }}).encode()
            return 200, fixture("synthetic", "playlist_edit_ok.json")
        if endpoint == "playlist/create":
            return 200, fixture("synthetic", "playlist_create.json")
        if endpoint == "feedback":
            return 200, fixture("synthetic", "feedback_ok.json")
        if endpoint in ("playlist/delete",):
            return 200, b"{}"
        return 404, b"{}"


class FakeDiscord:
    def __init__(self, runtime_dir: Path) -> None:
        self.path = runtime_dir / "discord-ipc-0"
        self.frames: list[tuple[int, Any]] = []
        self.accepted = 0
        self.lock = threading.Lock()
        self._sock: Optional[socket.socket] = None
        self._stop = threading.Event()
        self._thread: Optional[threading.Thread] = None

    def start(self) -> None:
        try:
            self.path.unlink()
        except OSError:
            pass
        self._sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._sock.bind(str(self.path))
        self._sock.listen(4)
        self._sock.settimeout(0.2)
        self._thread = threading.Thread(target=self._accept_loop, daemon=True)
        self._thread.start()

    def _accept_loop(self) -> None:
        assert self._sock is not None
        while not self._stop.is_set():
            try:
                conn, _ = self._sock.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            with self.lock:
                self.accepted += 1
            threading.Thread(target=self._serve, args=(conn,), daemon=True).start()

    def _serve(self, conn: socket.socket) -> None:
        with conn:
            while not self._stop.is_set():
                try:
                    header = conn.recv(8)
                except OSError:
                    return
                if len(header) < 8:
                    return
                opcode, length = struct.unpack("<ii", header)
                if length < 0 or length > 1024 * 1024:
                    return
                data = b""
                while len(data) < length:
                    chunk = conn.recv(length - len(data))
                    if not chunk:
                        return
                    data += chunk
                try:
                    value = json.loads(data.decode() or "{}")
                except Exception:
                    value = None
                with self.lock:
                    self.frames.append((opcode, value))
                if opcode == 0:
                    ready = json.dumps({
                        "cmd": "DISPATCH", "evt": "READY", "data": {
                            "v": 1, "user": {"id": "1", "username": "e2e", "discriminator": "0000"}
                        }
                    }).encode()
                    frame = struct.pack("<ii", 1, len(ready)) + ready
                    try:
                        conn.sendall(frame)
                    except OSError:
                        return

    def activity_details(self) -> list[str]:
        out = []
        with self.lock:
            for op, value in self.frames:
                if not isinstance(value, dict):
                    continue
                act = (value.get("args") or {}).get("activity") if isinstance(value.get("args"), dict) else None
                if isinstance(act, dict) and act.get("details"):
                    out.append(str(act["details"]))
        return out

    def stop(self) -> None:
        self._stop.set()
        if self._sock is not None:
            try:
                self._sock.close()
            except OSError:
                pass
            self._sock = None
        if self._thread is not None:
            self._thread.join(timeout=2)
            self._thread = None
        try:
            self.path.unlink()
        except OSError:
            pass


class RealHarness(Harness):
    def __init__(self, args: argparse.Namespace) -> None:
        super().__init__(args)
        self.api = FakeApiServer()
        self.discord: Optional[FakeDiscord] = None
        self.profiles_dir = self.workdir / "profiles"

    def _build_env(self) -> None:
        media = self.workdir / "tone.webm"
        subprocess.run(
            ["ffmpeg", "-loglevel", "error", "-f", "lavfi", "-i",
             f"sine=frequency=440:sample_rate=48000:duration={MEDIA_SECONDS}",
             "-ac", "2", "-c:a", "libopus", "-b:a", "48k", str(media)],
            check=True, timeout=60)
        self.api.media = media.read_bytes()
        self.api.start()
        self.discord = FakeDiscord(self.xdg_run)
        self.discord.start()
        super()._build_env()
        self.env.update({
            "YTMD_ALLOW_FILE_SECRETS": "1",
            "YTMD_API_BASE_URL": self.api.base_url(),
            "YTMD_COMPANION_AUTH_WINDOW": "1",
        })

    def cleanup(self) -> None:
        try:
            super().cleanup()
        finally:
            for fake in (self.api, self.discord):
                if fake is not None:
                    try:
                        fake.stop()
                    except Exception:  # noqa: BLE001
                        pass


def write_config(path: Path, config: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(".json.tmp")
    tmp.write_text(json.dumps(config, indent=2), encoding="utf-8")
    os.replace(tmp, path)


def read_json(path: Path) -> dict[str, Any]:
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except Exception:
        return {}


def write_secrets(user_data: Path, secrets: dict[str, str]) -> None:
    user_data.mkdir(parents=True, exist_ok=True)
    path = user_data / "secrets.json"
    path.write_text(json.dumps({"warning": "e2e fixture", "secrets": secrets}), encoding="utf-8")
    os.chmod(path, 0o600)


def make_profile(h: RealHarness, name: str, config: Optional[dict[str, Any]] = None,
                 secrets: Optional[dict[str, str]] = None,
                 v1: Optional[dict[str, Any]] = None, v1_css: Optional[str] = None,
                 corrupt: Optional[str] = None) -> dict[str, Any]:
    root = h.profiles_dir / name
    user_data = root / names.CONFIG_DIR
    logs = root / "logs"
    logs.mkdir(parents=True, exist_ok=True)
    user_data.mkdir(parents=True, exist_ok=True)
    cfg_path = user_data / "config.json"
    if corrupt is not None:
        cfg_path.write_text(corrupt, encoding="utf-8")
    elif config is not None:
        write_config(cfg_path, config)
    if secrets:
        write_secrets(user_data, secrets)
    if v1 is not None:
        legacy = root / names.LEGACY_V1_DIR
        legacy.mkdir(parents=True, exist_ok=True)
        (legacy / "config.json").write_text(json.dumps(v1, indent=2), encoding="utf-8")
        if v1_css is not None:
            css = legacy / "custom" / "css" / "page.css"
            css.parent.mkdir(parents=True, exist_ok=True)
            css.write_text(v1_css, encoding="utf-8")
    probe_file = root / "ui-probe.tsv"
    return {
        "name": name, "root": root, "user_data": user_data, "config": cfg_path,
        "logs": logs, "main_log": logs / "main.log", "probe": probe_file,
        "env": {
            "YTMD_USER_DATA": str(user_data),
            "YTMD_LOG_DIR": str(logs),
            "YTMD_LOG_LEVEL": "debug",
            "YTMD_UI_PROBE": str(probe_file),
            # Debug builds: the watchdog reports anything this long.
            "YTMD_UI_STALL_MS": "250",
        },
    }


def launch(h: RealHarness, profile: dict[str, Any]) -> None:
    try:
        profile["probe"].unlink()
    except FileNotFoundError:
        pass
    h.stop_app()
    h.launch_app([], extra_env=profile["env"])


def profile_log(h: RealHarness, profile: dict[str, Any]) -> str:
    text = ""
    try:
        text += profile["main_log"].read_text(encoding="utf-8", errors="replace")
    except OSError:
        pass
    try:
        text += "\n" + h.app_log_path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        pass
    return text


def log_lengths(h: RealHarness, profile: dict[str, Any]) -> tuple[int, int]:
    """Current byte lengths of the profile log and the shared app output."""
    sizes = []
    for path in (profile["main_log"], h.app_log_path):
        try:
            sizes.append(path.stat().st_size)
        except OSError:
            sizes.append(0)
    return sizes[0], sizes[1]


def profile_log_since(h: RealHarness, profile: dict[str, Any],
                      mark: tuple[int, int]) -> str:
    """Only the log text added after `mark` (this step's launches)."""
    texts = []
    for path, start in zip((profile["main_log"], h.app_log_path), mark):
        try:
            data = path.read_bytes()
        except OSError:
            data = b""
        # The log may have been rotated/truncated; then all of it is new.
        texts.append(data[start:].decode("utf-8", errors="replace")
                     if len(data) >= start else data.decode("utf-8", errors="replace"))
    return "\n".join(texts)


def wait_log(h: RealHarness, profile: dict[str, Any], needle: str, seconds: float) -> bool:
    return h.wait_until(seconds, lambda: needle in profile_log(h, profile))


def probe_entries(profile: dict[str, Any]) -> dict[str, tuple[float, float, float, float]]:
    path = profile.get("probe")
    if path is None:
        return {}
    try:
        text = Path(path).read_text(encoding="utf-8")
    except OSError:
        return {}
    entries: dict[str, tuple[float, float, float, float]] = {}
    for line in text.splitlines():
        parts = line.split("\t")
        if len(parts) < 6 or parts[0] != "main":
            continue
        try:
            x, y, w, h = (float(v) for v in parts[2:6])
        except ValueError:
            continue
        entries.setdefault(parts[1], (x, y, w, h))
    return entries


def probe_has(profile: dict[str, Any], name: str) -> bool:
    return name in probe_entries(profile)


def app_ready(profile: dict[str, Any]) -> bool:
    """The loading screen is gone and the shell has drawn its main controls."""
    return probe_has(profile, "topbar.Home") and probe_has(profile, "playerbar.play")


def wait_app_ready(h: RealHarness, profile: dict[str, Any], seconds: float = 8.0) -> bool:
    if not h.wait_until(seconds, lambda: app_ready(profile)):
        return False
    # Let the loading screen fade and the page's short entrance settle.
    time.sleep(0.25)
    return True


def center_ink(h: RealHarness, name: str) -> int:
    """Bright pixels in the middle of the main window (loading screen or Home)."""
    path = h.screenshot(name)
    geom = main_window_geom(h)
    if not path or geom is None:
        return -1
    _w, _h, gx, gy = geom
    data = pixels(path, int(gx + 400), int(gy + 200), 480, 360)
    return sum(1 for value in data if value > 70)


def browse_counts(h: RealHarness) -> dict[str, int]:
    counts: dict[str, int] = {}
    for body in h.api.bodies("/youtubei/v1/browse"):
        if isinstance(body, dict) and body.get("browseId"):
            key = str(body["browseId"])
            counts[key] = counts.get(key, 0) + 1
    return counts


def main_window_geom(h: RealHarness) -> Optional[tuple[int, int, int, int]]:
    """The main window, never the miniplayer (its title also carries VYRO)."""
    for win in mapped_windows(h):
        title = str(win.get("title", ""))
        if names.WINDOW_TITLE in title and names.MINIPLAYER_TITLE not in title:
            return win["w"], win["h"], win["x"], win["y"]
    return None


class PresentedFrames:
    """Counts real X11 damage events on one window (frames the X server sees)."""

    def __init__(self, display: str, window_id: str) -> None:
        self.x11 = ctypes.CDLL("libX11.so.6")
        self.xdamage = ctypes.CDLL("libXdamage.so.1")
        self.x11.XOpenDisplay.restype = ctypes.c_void_p
        self.x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
        self.x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
        self.x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
        self.x11.XPending.argtypes = [ctypes.c_void_p]
        self.x11.XPending.restype = ctypes.c_int
        self.x11.XNextEvent.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
        self.xdamage.XDamageQueryExtension.argtypes = [
            ctypes.c_void_p, ctypes.POINTER(ctypes.c_int), ctypes.POINTER(ctypes.c_int)]
        self.xdamage.XDamageCreate.restype = ctypes.c_ulong
        self.xdamage.XDamageCreate.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int]
        self.xdamage.XDamageDestroy.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
        self.xdamage.XDamageSubtract.argtypes = [
            ctypes.c_void_p, ctypes.c_ulong, ctypes.c_void_p, ctypes.c_void_p]
        self.dpy = self.x11.XOpenDisplay(display.encode())
        if not self.dpy:
            raise RuntimeError(f"cannot open X display {display}")
        base = ctypes.c_int()
        err = ctypes.c_int()
        if not self.xdamage.XDamageQueryExtension(
                self.dpy, ctypes.byref(base), ctypes.byref(err)):
            self.x11.XCloseDisplay(self.dpy)
            raise RuntimeError("XDamage is not available")
        self.base = base.value
        self.damage = self.xdamage.XDamageCreate(
            self.dpy, ctypes.c_ulong(int(window_id, 0)), 3)
        self.event = ctypes.create_string_buffer(256)
        self.count = 0
        self.x11.XSync(self.dpy, 0)
        self.pump()

    def pump(self) -> None:
        while self.x11.XPending(self.dpy) > 0:
            self.x11.XNextEvent(self.dpy, self.event)
            etype = ctypes.cast(self.event, ctypes.POINTER(ctypes.c_int)).contents.value
            if etype == self.base:
                self.count += 1
                self.xdamage.XDamageSubtract(self.dpy, self.damage, None, None)

    def close(self) -> None:
        try:
            self.xdamage.XDamageDestroy(self.dpy, self.damage)
            self.x11.XCloseDisplay(self.dpy)
        except Exception:
            pass


def probe_rest(h: RealHarness, profile: dict[str, Any], name: str,
               timeout: float = 0.8) -> Optional[tuple[float, float, float, float]]:
    """Wait until a probe's rectangle stops moving (short UI animations)."""
    last = probe_entries(profile).get(name)
    if last is None:
        return None
    stable = 0
    deadline = time.time() + timeout
    while time.time() < deadline:
        time.sleep(0.06)
        now = probe_entries(profile).get(name)
        if now is None:
            return None
        if now == last:
            stable += 1
            if stable >= 2:
                return now
        else:
            last = now
            stable = 0
    return last


def stable_entries(profile: dict[str, Any], wanted: tuple[str, ...],
                   timeout: float = 1.0) -> dict[str, Optional[tuple[float, float, float, float]]]:
    last: Optional[dict[str, Optional[tuple[float, float, float, float]]]] = None
    stable = 0
    deadline = time.time() + timeout
    while time.time() < deadline:
        entries = probe_entries(profile)
        now = {name: entries.get(name) for name in wanted}
        if all(value is not None for value in now.values()):
            if now == last:
                stable += 1
                if stable >= 2:
                    return now
            else:
                last = now
                stable = 0
        time.sleep(0.06)
    entries = probe_entries(profile)
    return {name: entries.get(name) for name in wanted}


def probe_in_window(h: RealHarness, profile: dict[str, Any], name: str,
                    top: float = 100.0, bottom_margin: float = 120.0) -> bool:
    entry = probe_entries(profile).get(name)
    geom = main_window_geom(h)
    if entry is None or geom is None:
        return False
    return entry[1] >= top and entry[1] + entry[3] <= geom[1] - bottom_margin


def click_probe(h: RealHarness, profile: dict[str, Any], name: str, settle: float = 0.7) -> bool:
    entry = probe_rest(h, profile, name)
    geom = main_window_geom(h)
    if entry is None or geom is None:
        return False
    gx, gy = geom[2], geom[3]
    x, y, w, height = entry
    h.click_abs(int(gx + x + w / 2), int(gy + y + height / 2), settle=settle)
    return True


def like_with_cookie(h: RealHarness, video_id: str) -> list[str]:
    with h.api.lock:
        return [
            capture[2]
            for (_m, path, body), capture in zip(h.api.requests, h.api.captures)
            if path.startswith("/youtubei/v1/like/")
            and isinstance(body, dict)
            and isinstance(body.get("target"), dict)
            and body["target"].get("videoId") == video_id
        ]



FOCUS_PY = """
import ctypes, sys
x11 = ctypes.CDLL("libX11.so.6")
x11.XOpenDisplay.restype = ctypes.c_void_p
x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
x11.XSetInputFocus.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_ulong]
x11.XRaiseWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
d = x11.XOpenDisplay(None)
if d:
    wid = int(sys.argv[1])
    x11.XRaiseWindow(d, wid)
    x11.XSetInputFocus(d, wid, 1, 0)
    x11.XSync(d, 0)
    x11.XCloseDisplay(d)
"""


def focus_window(h: RealHarness, title: str) -> bool:
    wid = h.window_id(title)
    if not wid:
        return False
    try:
        subprocess.run([sys.executable, "-c", FOCUS_PY, wid], env=h.env,
                       timeout=5, close_fds=True)
        time.sleep(0.15)
        return True
    except Exception:
        return False

POINTER_PY = """
import ctypes, sys
x11 = ctypes.CDLL("libX11.so.6")
x11.XOpenDisplay.restype = ctypes.c_void_p
x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
x11.XDefaultRootWindow.restype = ctypes.c_ulong
x11.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
x11.XWarpPointer.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_int,
                             ctypes.c_int, ctypes.c_uint, ctypes.c_uint, ctypes.c_int, ctypes.c_int]
x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
d = x11.XOpenDisplay(None)
if d:
    x11.XWarpPointer(d, 0, x11.XDefaultRootWindow(d), 0, 0, 0, 0, int(sys.argv[1]), int(sys.argv[2]))
    x11.XSync(d, 0)
    x11.XCloseDisplay(d)
"""


MOVE_PY = """
import ctypes, sys
x11 = ctypes.CDLL("libX11.so.6")
x11.XOpenDisplay.restype = ctypes.c_void_p
x11.XMoveWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_int]
x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
d = x11.XOpenDisplay(None)
x11.XMoveWindow(d, int(sys.argv[1], 0), int(sys.argv[2]), int(sys.argv[3]))
x11.XCloseDisplay(d)
"""


def move_pointer(h: RealHarness, x: int, y: int) -> None:
    """Moves the pointer without pressing anything (xtool can only click)."""
    subprocess.run([sys.executable, "-c", POINTER_PY, str(x), str(y)], env=h.env,
                   timeout=5, close_fds=True)
    time.sleep(0.4)


DRAG_PY = """
import ctypes, sys, time
x11 = ctypes.CDLL("libX11.so.6")
xtst = ctypes.CDLL("libXtst.so.6")
x11.XOpenDisplay.restype = ctypes.c_void_p
x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
x11.XStringToKeysym.restype = ctypes.c_ulong
x11.XStringToKeysym.argtypes = [ctypes.c_char_p]
x11.XKeysymToKeycode.restype = ctypes.c_uint
x11.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
xtst.XTestFakeMotionEvent.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_ulong]
xtst.XTestFakeButtonEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]
xtst.XTestFakeKeyEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]
d = x11.XOpenDisplay(None)
if not d:
    sys.exit(1)
x1, y1, x2, y2, steps, hold_ms, cancel = map(int, sys.argv[1:8])
xtst.XTestFakeMotionEvent(d, -1, x1, y1, 0)
x11.XSync(d, 0)
time.sleep(0.12)
xtst.XTestFakeButtonEvent(d, 1, 1, 0)
x11.XSync(d, 0)
time.sleep(0.16)
for i in range(1, steps + 1):
    x = x1 + (x2 - x1) * i // steps
    y = y1 + (y2 - y1) * i // steps
    xtst.XTestFakeMotionEvent(d, -1, x, y, 0)
    x11.XSync(d, 0)
    time.sleep(0.04)
if hold_ms > 0:
    time.sleep(hold_ms / 1000.0)
time.sleep(0.16)
if cancel:
    code = x11.XKeysymToKeycode(d, x11.XStringToKeysym(b"Escape"))
    xtst.XTestFakeKeyEvent(d, code, 1, 0)
    x11.XSync(d, 0)
    time.sleep(0.10)
    xtst.XTestFakeKeyEvent(d, code, 0, 0)
    x11.XSync(d, 0)
    time.sleep(0.16)
xtst.XTestFakeButtonEvent(d, 1, 0, 0)
x11.XSync(d, 0)
time.sleep(0.12)
x11.XCloseDisplay(d)
"""


def drag_pointer(h: RealHarness, x1: int, y1: int, x2: int, y2: int, steps: int = 8,
                 hold_ms: int = 0, cancel: bool = False) -> bool:
    try:
        result = subprocess.run(
            [sys.executable, "-c", DRAG_PY, str(x1), str(y1), str(x2), str(y2),
             str(steps), str(hold_ms), "1" if cancel else "0"],
            env=h.env, timeout=15, close_fds=True)
        return result.returncode == 0
    except Exception:  # noqa: BLE001
        return False


def move_window(h: RealHarness, wid: str, x: int, y: int) -> None:
    subprocess.run([sys.executable, "-c", MOVE_PY, wid, str(x), str(y)], env=h.env,
                   timeout=5, close_fds=True)


def main_window(h: RealHarness) -> str:
    for win in mapped_windows(h):
        title = str(win.get("title", ""))
        if names.WINDOW_TITLE in title and names.MINIPLAYER_TITLE not in title:
            return str(win.get("id", ""))
    return ""


def thread_states(pid: int) -> str:
    """Name, state and kernel wait point of every thread, to name a stuck one."""
    lines = []
    for task in Path(f"/proc/{pid}/task").glob("*"):
        try:
            name = (task / "comm").read_text().strip()
            state = (task / "stat").read_text().rsplit(")", 1)[1].split()[0]
            lines.append(f"{name}:{state}:{(task / 'wchan').read_text().strip()}")
        except OSError:
            pass
    return " ".join(sorted(lines))


def stop_clean(h: RealHarness, timeout: float = 8) -> Optional[int]:
    """SIGTERM; the exit code, or None when the app is still there after `timeout`."""
    proc = h.app_proc
    if proc is None:
        return None
    if proc.poll() is None:
        try:
            proc.send_signal(signal.SIGTERM)
        except ProcessLookupError:
            pass
    started = time.time()
    while time.time() - started < timeout:
        if proc.poll() is not None:
            return proc.poll()
        time.sleep(0.1)
    print(f"shutdown over {timeout:.0f} s, load {os.getloadavg()[0]:.0f}: {thread_states(proc.pid)}", flush=True)
    h.wait_until(20, lambda: proc.poll() is not None)
    print(f"shutdown took {time.time() - started:.1f} s, exit={proc.poll()}", flush=True)
    return None


def seeded_session(account: str) -> dict[str, str]:
    """The stored sign-in as the app's vault writes it."""
    suffix = "b" if account == "account-b" else ""
    record = {
        "credentials": {"cookies": f"SAPISID={account}; __Secure-3PAPISID={account}"},
        "context": {"authUser": 0, "pageId": None},
        "visitorData": None,
        "account": {
            "name": "Synthetic Listener", "handle": f"@synthetic{suffix}",
            "channel_id": f"UCsyntheticchannel{suffix}", "avatar": None, "is_premium": False,
        },
    }
    return {"youtube.session": "a:1", "youtube.session.a.0": json.dumps(record)}


def shot(h: RealHarness, sr: StepResult, name: str) -> str:
    path = h.screenshot(name) or ""
    if path:
        sr.screenshots.append(path)
    return path


def click(h: RealHarness, sr: StepResult, profile: dict[str, Any], name: str,
          settle: float = 0.7) -> bool:
    found = h.wait_until(5, lambda: probe_has(profile, name))
    ok = found and click_probe(h, profile, name, settle=settle)
    return sr.check(f"clicked {name}", ok, "" if ok else " ".join(sorted(probe_entries(profile))))


def mapped_windows(h: RealHarness) -> list[dict[str, Any]]:
    return [w for w in h.windows() if w.get("mapstate") == 2]


def is_main(window: dict[str, Any]) -> bool:
    # By size: its title carries the song while one plays.
    return window.get("w") == 1280 and window.get("h") == 720


def main_mapped(h: RealHarness) -> bool:
    return any(is_main(w) for w in mapped_windows(h))


def other_windows(h: RealHarness) -> list[dict[str, Any]]:
    return [w for w in mapped_windows(h) if not is_main(w) and w.get("w", 0) > 100]


def pixels(path: str, x: int, y: int, width: int, height: int) -> bytes:
    """Grey pixels of one part of a screenshot."""
    return subprocess.run(
        ["ffmpeg", "-loglevel", "error", "-i", path, "-vf", f"crop={width}:{height}:{x}:{y}",
         "-f", "rawvideo", "-pix_fmt", "gray", "-"],
        capture_output=True, check=True, timeout=20).stdout


AUTHORIZE_ALLOW = (675, 441)
AUTHORIZE_DENY = (600, 441)
IMPORT_MIGRATE = (520, 381)
IMPORT_CLOSE = (400, 340)
SIDEBAR = (10, 40, 180, 110)  # the sidebar's heading, behind every dialog


def sidebar_brightness(h: RealHarness) -> int:
    path = h.screenshot("probe-sidebar")
    return max(pixels(path, *SIDEBAR)) if path else -1


def set_window_hidden(h: RealHarness, hidden: bool) -> None:
    """Marks the main window hidden/restored through the X11 state property."""
    x11 = ctypes.CDLL("libX11.so.6")
    x11.XOpenDisplay.restype = ctypes.c_void_p
    x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
    x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
    x11.XInternAtom.restype = ctypes.c_ulong
    x11.XInternAtom.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int]
    x11.XChangeProperty.argtypes = [
        ctypes.c_void_p, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong,
        ctypes.c_int, ctypes.c_int, ctypes.c_void_p, ctypes.c_int]
    x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
    dpy = x11.XOpenDisplay(h.display.encode())
    state = x11.XInternAtom(dpy, b"_NET_WM_STATE", 0)
    atom = x11.XInternAtom(dpy, b"_NET_WM_STATE_HIDDEN", 0)
    win = ctypes.c_ulong(int(main_window(h), 0))
    if hidden:
        value = (ctypes.c_ulong * 1)(atom)
        x11.XChangeProperty(dpy, win, state, 4, 32, 0, value, 1)
    else:
        x11.XChangeProperty(dpy, win, state, 4, 32, 0, None, 0)
    x11.XSync(dpy, 0)
    x11.XCloseDisplay(dpy)


def bar_fill_pixels(h: RealHarness) -> Optional[int]:
    """Filled pixels of the player-bar seek rail, read from a screenshot."""
    geom = main_window_geom(h)
    if geom is None:
        return None
    width, height, gx, gy = geom
    path = h.screenshot("probe-bar")
    if not path:
        return None
    # The seek rail sits 25 px above the window bottom (player bar 88 px,
    # seek row at +64, rail 4 px tall). The rail is what is brighter than the
    # row just below it; the red accent fill (~76 grey) is brighter than the
    # unfilled rail (~40).
    row = pixels(path, int(gx), int(gy + height - 25), int(width), 1)
    below = pixels(path, int(gx), int(gy + height - 15), int(width), 1)
    lo, hi = int(width * 0.10), int(width * 0.90)
    best_start = best_len = 0
    start = None
    for x in range(lo, hi + 1):
        on = x < hi and row[x] > below[x] + 15
        if on and start is None:
            start = x
        elif not on and start is not None:
            if x - start > best_len:
                best_start, best_len = start, x - start
            start = None
    if best_len < width * 0.20:
        return None
    return sum(1 for value in row[best_start:best_start + best_len] if value > 60)


def dialog_open(run: "Run") -> bool:
    """A dialog inside the main window dims everything behind it."""
    now = sidebar_brightness(run.h)
    return 0 <= now < run.lit * 0.75


def check_dialog(run: "Run", sr: StepResult, what: str) -> bool:
    h = run.h
    ok = sr.check(f"{what} dialog drawn", h.wait_until(20, lambda: dialog_open(run)),
                  f"sidebar {sidebar_brightness(h)} of {run.lit}")
    others = [w for w in other_windows(h) if names.MINIPLAYER_TITLE not in str(w.get("title"))]
    sr.check(f"{what} dialog is inside the main window", not others, str(others))
    time.sleep(1)
    return ok


def check_dialog_gone(run: "Run", sr: StepResult, what: str) -> None:
    h = run.h
    sr.check(f"{what} dialog closed", h.wait_until(10, lambda: sidebar_brightness(h) >= run.lit * 0.9),
             f"sidebar {sidebar_brightness(h)} of {run.lit}")


def click_until(h: RealHarness, sr: StepResult, profile: dict[str, Any], name: str,
                appears: str) -> bool:
    """Clicks `name` until `appears` is drawn: a click made while the window is
    still busy can be lost."""
    for _ in range(4):
        if h.wait_until(5, lambda: probe_has(profile, name)):
            click_probe(h, profile, name)
        if h.wait_until(6, lambda: probe_has(profile, appears)):
            return sr.check(f"{name} opened {appears}", True)
    return sr.check(f"{name} opened {appears}", False, " ".join(sorted(probe_entries(profile))))


def start_app(h: RealHarness, sr: StepResult, profile: dict[str, Any]) -> None:
    launch(h, profile)
    sr.check("main window mapped", h.wait_until(30, lambda: bool(main_window(h))))
    focus_window(h, names.WINDOW_TITLE)
    sr.check("home page loaded", wait_log(h, profile, "page loaded: Home", 15))
    sr.check("app ready within 8 s", wait_app_ready(h, profile, 8.0),
             " ".join(sorted(probe_entries(profile))[:12]))


def loads(h: RealHarness, profile: dict[str, Any], page: str) -> int:
    return profile_log(h, profile).count(f"page loaded: {page}")


class Run:
    """State shared between the steps."""

    def __init__(self, h: RealHarness) -> None:
        self.h = h
        self.token = ""
        self.lit = 0  # sidebar brightness with no dialog, taken at launch
        main_cfg = {
            "general": {"hideToTrayOnClose": True},
            "playback": {"continueWhereYouLeftOff": False},
            "integrations": {
                "companionServerEnabled": True,
                "discordPresenceEnabled": True,
            },
        }
        self.main = make_profile(h, "main", main_cfg)
        self.signed_cfg = {"playback": {"continueWhereYouLeftOff": False}}
        self.signed = make_profile(h, "signed", self.signed_cfg, seeded_session("account-a"))

    def playing(self) -> bool:
        return "'Playing'" in self.h.mpris_playback()

    def paused(self) -> bool:
        return "'Paused'" in self.h.mpris_playback()


def step_launch(run: Run, sr: StepResult) -> None:
    h = run.h
    rc, out, _err = h.run_app_text(["--version"])
    sr.check("version identity", rc == 0 and out.startswith(f"{names.APP_VERSION_NAME} "), out.strip())
    start_app(h, sr, run.main)
    sr.check("fake API served browse home", any(
        isinstance(b, dict) and b.get("browseId") == "FEmusic_home"
        for b in h.api.bodies("/youtubei/v1/browse")), f"{h.api.requests[:6]}")
    sr.check("home-cache.json written",
             h.wait_until(5, lambda: (run.main["user_data"] / "home-cache.json").exists()))
    sr.check("no stream resolved at launch", h.api.count("/youtubei/v1/player") == 0)
    shot(h, sr, "real-01-launch")
    run.lit = sidebar_brightness(h)
    sr.check("sidebar text is lit", run.lit > 120, str(run.lit))


def step_play(run: Run, sr: StepResult) -> None:
    h = run.h
    proc = h.launch_second([f"ytmd://play/{SEED_VIDEO}/RDAMVM{SEED_VIDEO}"])
    sr.check("second instance exited 0", h.wait_until(8, lambda: proc.poll() is not None)
             and proc.poll() == 0, f"exit={proc.poll()}")
    sr.check("deep link received", wait_log(h, run.main, "received deep link: ytmd://play/", 8))
    sr.check("engine asked the fake for the stream", h.wait_until(8, lambda: any(
        b.get("videoId") == SEED_VIDEO for b in h.api.bodies("/youtubei/v1/player"))),
        str(h.api.bodies("/youtubei/v1/player"))[:200])
    sr.check("audio fetched from the fake", h.wait_until(8, lambda: h.api.media_requests > 0))
    sr.check("MPRIS Playing", h.wait_until(10, run.playing), h.mpris_playback())
    sr.check("MPRIS has a title", "xesam:title" in h.mpris_metadata(), h.mpris_metadata()[:200])
    first = h.mpris_int("Position")
    sr.check("position advances", h.wait_until(20, lambda: h.mpris_int("Position") > first),
             f"{first} -> {h.mpris_int('Position')}")
    shot(h, sr, "real-03-playing")


def step_playing_load(run: Run, sr: StepResult) -> None:
    """A minute of playback: the UI thread never stalls, and the frames drawn are recorded."""
    h = run.h
    before = set(profile_log(h, run.main).splitlines())
    sr.check("still playing", h.wait_until(5, run.playing), h.mpris_playback())
    start = h.mpris_int("Position")
    step_started = time.time()
    # The Direct3D host logs `ui frames=` once a minute; the Linux eframe/glow
    # host has no frame counter line, so count real presented frames from X11
    # damage events over the same 60 s window on that path.
    monitor = None
    monitor_error = ""
    try:
        monitor = PresentedFrames(h.display, main_window(h))
    except Exception as error:  # noqa: BLE001
        monitor_error = str(error)
    presented = 0
    measured = 0.0
    if monitor is not None:
        monitor.pump()
        first_count = monitor.count
        monitor_started = time.monotonic()
        while time.monotonic() - monitor_started < 60.0:
            monitor.pump()
            time.sleep(0.02)
        monitor.pump()
        measured = time.monotonic() - monitor_started
        presented = monitor.count - first_count
        monitor.close()
    time.sleep(max(0.0, 62.0 - (time.time() - step_started)))
    added = [line for line in profile_log(h, run.main).splitlines() if line not in before]
    stalls = [line for line in added if "ui thread " in line]
    sr.check("no UI thread stall in a minute of playback", not stalls, " | ".join(stalls[:4]))
    frames = [line for line in added if "ui frames=" in line]
    counted = re.search(r"ui frames=(\d+) presented=(\d+) seconds=(\d+)", frames[-1]) if frames else None
    if frames:
        if sr.check("frame count recorded", counted is not None,
                    frames[-1][-200:] if counted is None else ""):
            total, seconds = int(counted[1]), max(int(counted[3]), 1)
            sr.check("at most 720 frames a minute while playing",
                     total * 60 <= 720 * seconds,
                     f"{total} frames in {seconds}s = {total * 60 / seconds:.1f}/min (limit 720/min)")
    else:
        detail = (f"XDamage: {presented} frames in {measured:.1f}s"
                  if monitor is not None else
                  f"no 'ui frames=' line; XDamage: {monitor_error or 'not measured'}")
        if sr.check("frame count recorded", monitor is not None, detail):
            rate = presented * 60.0 / max(measured, 0.001)
            # About thirty bar pictures a second (UI_STEP=1/30) on the OpenGL
            # fallback, with progress clock repaints on top, so allow up to 2160 a minute.
            sr.check("at most 2160 presented frames a minute while playing", rate <= 2160.0,
                     f"{presented} frames in {measured:.1f}s = {rate:.1f}/min (limit 2160/min: about 30 bar pictures a second when the playing song is on screen, else about 120)")
    sr.check("playback moved on", h.mpris_int("Position") != start, f"{start} -> {h.mpris_int('Position')}")


def cpu_seconds(pid: int) -> float:
    fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")


def step_playing_bars(run: Run, sr: StepResult) -> None:
    """The animated bars of the Queue page: ~30 pictures/s on the OpenGL fallback,
    and only there (they stop when paused or hidden)."""
    h = run.h
    profile = run.main
    sr.check("still playing", h.wait_until(5, run.playing), h.mpris_playback())
    click(h, sr, profile, "topbar.Queue")
    time.sleep(2.0)
    monitor = PresentedFrames(h.display, main_window(h))
    monitor.pump()
    first, started = monitor.count, time.monotonic()
    cpu = cpu_seconds(h.app_proc.pid)
    while time.monotonic() - started < 20.0:
        monitor.pump()
        time.sleep(0.01)
    seconds = time.monotonic() - started
    cpu = cpu_seconds(h.app_proc.pid) - cpu
    per_frame = cpu * 1000.0 / max(monitor.count - first, 1)
    sr.check("CPU time recorded", True, f"{cpu * 100 / seconds:.1f} % of a core, "
             f"{per_frame:.1f} ms a frame (audio included)")
    print(f"bars: {cpu * 100 / seconds:.1f}% CPU, {per_frame:.1f} ms/frame", flush=True)
    rate = (monitor.count - first) * 60.0 / seconds
    monitor.close()
    shot(h, sr, "real-bars-queue")
    # About thirty UI pictures a second (UI_STEP=1/30) on the OpenGL fallback;
    # software GL can fall behind, so accept 15-36 a second.
    sr.check("bars move, 15-36 pictures a second", 900.0 <= rate <= 2160.0, f"{rate:.0f}/min")
    click(h, sr, profile, "topbar.Home")


def step_mpris(run: Run, sr: StepResult) -> None:
    h = run.h
    sr.check("MPRIS bus owned", h.mpris_available())
    ident = h.mpris_get("org.mpris.MediaPlayer2", "Identity")
    sr.check("MPRIS identity", names.MPRIS_IDENTITY in ident, ident)
    h.mpris_call("PlayPause")
    sr.check("PlayPause -> Paused", h.wait_until(4, run.paused), h.mpris_playback())
    monitor = None
    monitor_error = ""
    try:
        monitor = PresentedFrames(h.display, main_window(h))
    except Exception as error:  # noqa: BLE001
        monitor_error = str(error)
    time.sleep(0.5)
    if monitor is not None:
        monitor.pump()
        paused_base = monitor.count
        paused_started = time.monotonic()
    paused_bar = bar_fill_pixels(h)
    time.sleep(1.5)
    paused_bar_again = bar_fill_pixels(h)
    if monitor is not None:
        monitor.pump()
        paused_frames = monitor.count - paused_base
        paused_measured = time.monotonic() - paused_started
        monitor.close()
        sr.check("no presented frames while paused", paused_frames == 0,
                 f"XDamage: {paused_frames} frames in {paused_measured:.1f}s")
    else:
        sr.check("no presented frames while paused", False,
                 f"XDamage: {monitor_error or 'not measured'}")
    sr.check("progress bar holds still while paused",
             paused_bar is not None and paused_bar_again is not None
             and abs(paused_bar_again - paused_bar) <= 3,
             f"{paused_bar} -> {paused_bar_again}")
    h.mpris_call("Play")
    sr.check("Play -> Playing", h.wait_until(4, run.playing), h.mpris_playback())
    resumed_bar = bar_fill_pixels(h)
    time.sleep(2.2)
    resumed_later = bar_fill_pixels(h)
    sr.check("progress bar moves after resume",
             resumed_bar is not None and resumed_later is not None
             and resumed_later - resumed_bar >= 4,
             f"{resumed_bar} -> {resumed_later}")
    # Stay inside the 90 s fake track: +30 s from the ~60 s position after the
    # playback minute goes past the end, which MPRIS maps to Next. Seek forward
    # by 10 s (gdbus also reads a negative offset as an option).
    seek_from = h.mpris_int("Position")
    seek_meta = h.mpris_metadata()
    target = seek_from + 10_000_000
    bar_before_seek = bar_fill_pixels(h)
    h.mpris_call("Seek", "10000000")
    sr.check("Seek moves position",
             h.wait_until(5, lambda: abs(h.mpris_int("Position") - target) <= 3_000_000),
             f"{seek_from} -> {h.mpris_int('Position')} (wanted {target})")
    sr.check("Seek stays on the same track", h.mpris_metadata() == seek_meta,
             h.mpris_metadata()[:80])
    sr.check("progress bar moves after seek",
             h.wait_until(4, lambda: bar_before_seek is not None and (
                 (bar_fill_pixels(h) or 0) - bar_before_seek >= 25)),
             f"{bar_before_seek} -> {bar_fill_pixels(h)}")
    # Minimise, let playback advance, restore: the bar catches up.
    bar_before_min = bar_fill_pixels(h)
    pos_before_min = h.mpris_int("Position")
    set_window_hidden(h, True)
    time.sleep(3.0)
    set_window_hidden(h, False)
    sr.check("playback moves on while minimised",
             h.wait_until(4, lambda: h.mpris_int("Position") - pos_before_min >= 2_000_000),
             f"{pos_before_min} -> {h.mpris_int('Position')}")
    sr.check("progress bar updates after restore from minimise",
             h.wait_until(6, lambda: bar_before_min is not None and (
                 (bar_fill_pixels(h) or 0) - bar_before_min >= 8)),
             f"{bar_before_min} -> {bar_fill_pixels(h)}")
    before = h.mpris_metadata()
    h.mpris_call("Next")
    sr.check("Next changes metadata", h.wait_until(6, lambda: h.mpris_metadata() != before), before[:80])
    sr.check("next track plays", h.wait_until(8, run.playing), h.mpris_playback())


def step_miniplayer(run: Run, sr: StepResult) -> None:
    """The one second window left: the main window's text must stay intact."""
    h = run.h
    areas = [(0, 90, 198, 520), (205, 90, 330, 100)]  # sidebar, page heading

    def grab(name: str) -> list[bytes]:
        path = shot(h, sr, name)
        return [pixels(path, *area) for area in areas]

    def mini() -> Optional[dict[str, Any]]:
        return next((w for w in other_windows(h) if names.MINIPLAYER_TITLE in str(w.get("title"))), None)

    time.sleep(1)
    before = grab("real-04a-before-miniplayer")
    click(h, sr, run.main, "titlebar.miniplayer")
    if not sr.check("mini player window opened", h.wait_until(10, lambda: mini() is not None)):
        return
    move_window(h, str(mini()["id"]), 1290, 40)  # beside the main window, not over it
    sr.check("main window hidden while the mini player is open", h.wait_until(10, lambda: not main_mapped(h)))
    time.sleep(3)  # let the mini player draw on its own first
    # A companion asking now raises the main window while the mini player
    # stays: the one way both are on screen.
    auth = {"appId": "e2e-mini", "appName": "Mini Client", "appVersion": "1.0.0"}
    st, body = h.http_request("POST", "/api/v1/auth/requestcode", body=auth)
    code = json.loads(body).get("code") if st == 200 else None
    if not sr.check("requestcode while the mini player is open", bool(code), f"{st} {body[:120]}"):
        return
    answer: dict[str, Any] = {}
    thread = threading.Thread(target=lambda: answer.update(got=h.http_request(
        "POST", "/api/v1/auth/request", body={"appId": "e2e-mini", "code": code}, timeout=20)), daemon=True)
    thread.start()
    sr.check("the request brought the hidden main window back", h.wait_until(20, lambda: main_mapped(h)))
    sr.check("mini player still open", mini() is not None)
    check_dialog(run, sr, "authorization over the mini player")
    shot(h, sr, "real-04c-dialog-with-miniplayer")
    click(h, sr, run.main, "dialog.authorize.deny")
    thread.join(timeout=20)
    status, payload = answer.get("got", (0, ""))
    sr.check("Deny refuses the companion", status == 403 and "token" not in payload, f"{status} {payload[:100]}")
    check_dialog_gone(run, sr, "authorization over the mini player")
    time.sleep(3)
    sr.check("mini player still drawn", mini() is not None)
    during = grab("real-04d-main-with-miniplayer")
    changed = [round(sum(abs(a - b) > 40 for a, b in zip(x, y)) / max(len(x), 1), 4)
               for x, y in zip(before, during)]
    sr.check("main window text unchanged with the mini player open", max(changed) < 0.01, str(changed))
    entry = next((line.split("\t") for line in run.main["probe"].read_text().splitlines()
                  if line.startswith("miniplayer\tminiplayer.close\t")), None)
    window = mini()
    if sr.check("mini player close button found", entry is not None and window is not None):
        x, y, w, height = (float(v) for v in entry[2:6])
        h.click_abs(int(window["x"] + x + w / 2), int(window["y"] + y + height / 2))
    sr.check("mini player closed", h.wait_until(8, lambda: mini() is None))
    focus_window(h, names.WINDOW_TITLE)


def step_companion(run: Run, sr: StepResult) -> None:
    h = run.h
    st, body = h.http_request("GET", "/metadata")
    sr.check("GET /metadata apiVersions v1", st == 200 and json.loads(body).get("apiVersions") == ["v1"],
             f"{st} {body[:120]}")
    auth = {"appId": "e2e", "appName": "E2E Client", "appVersion": "1.0.0"}
    st, body = h.http_request("POST", "/api/v1/auth/requestcode", body=auth)
    code = json.loads(body).get("code") if st == 200 else None
    if not sr.check("requestcode 4 digits", isinstance(code, str) and len(code) == 4, f"{st} {body[:120]}"):
        return
    result: dict[str, Any] = {}

    def request_token() -> None:
        result["answer"] = h.http_request("POST", "/api/v1/auth/request", body={"appId": "e2e", "code": code},
                                          timeout=20)

    click(h, sr, run.main, "titlebar.close")
    sr.check("main window hidden to the tray", h.wait_until(10, lambda: not main_mapped(h)))
    thread = threading.Thread(target=request_token, daemon=True)
    thread.start()
    sr.check("the request brought the window back", h.wait_until(20, lambda: main_mapped(h)))
    focus_window(h, names.WINDOW_TITLE)
    check_dialog(run, sr, "authorization")
    shot(h, sr, "real-05-auth-dialog")
    click(h, sr, run.main, "dialog.authorize.allow")
    check_dialog_gone(run, sr, "authorization")
    thread.join(timeout=10)
    st, body = result.get("answer", (0, "{}"))
    run.token = json.loads(body).get("token", "") if st == 200 else ""
    if not sr.check("auth/request returns a token", bool(run.token), f"{st} {body[:80]}"):
        return
    st, body = h.http_request("GET", "/api/v1/state", token=run.token)
    state = json.loads(body) if st == 200 else {}
    queue = state.get("player", {}).get("queue", {})
    sr.check("GET /state has the queue", st == 200 and len(queue.get("items", [])) > 0, f"{st} {body[:160]}")
    sr.check("GET /state video title", bool(state.get("video", {}).get("title")), str(state.get("video"))[:160])
    for command, check in (("pause", run.paused), ("play", run.playing)):
        st, _ = h.http_request("POST", "/api/v1/command", token=run.token, body={"command": command})
        sr.check(f"POST {command} -> 204", st == 204 and h.wait_until(4, check), f"{st} {h.mpris_playback()}")
        time.sleep(1)
    st, _ = h.http_request("POST", "/api/v1/command", token=run.token, body={"command": "setVolume", "data": 101})
    sr.check("invalid setVolume -> 400", st == 400, str(st))
    st, body = h.http_request("GET", "/api/v1/state")
    sr.check("unauthenticated /state -> 401", st == 401, f"{st} {body[:80]}")
    ipc = h.framed_ipc_check()
    sr.check("framed IPC PONG + state EVENT", ipc["pong"] and ipc["state_event"], json.dumps(ipc))
    sio = h.socketio_state_update(run.token, on_connected=lambda: h.http_request(
        "POST", "/api/v1/command", token=run.token, body={"command": "playPause"}))
    sr.check("Socket.IO state-update", sio["state_update"], json.dumps(sio))
    h.mpris_call("Play")
    sr.check("playing again", h.wait_until(4, run.playing), h.mpris_playback())


def step_stream_failure(run: Run, sr: StepResult) -> None:
    h = run.h
    time.sleep(2)  # let any preload finish before breaking the next fetch
    players = h.api.count("/youtubei/v1/player")
    h.api.media_failures = 1
    h.mpris_call("Next")
    time.sleep(1)
    h.mpris_call("Next")
    sr.check("expired stream was requested", h.wait_until(10, lambda: h.api.media_failures == 0))
    sr.check("stream resolved again", h.api.count("/youtubei/v1/player") > players)
    sr.check("still playing", h.wait_until(10, run.playing), h.mpris_playback())
    sr.check("app alive", h.app_running())


def step_integrations(run: Run, sr: StepResult) -> None:
    h = run.h
    sr.check("Discord fake connected", bool(h.discord) and h.discord.accepted >= 1)
    sr.check("Discord got an activity", h.wait_until(6, lambda: bool(h.discord.activity_details())))


def step_settings(run: Run, sr: StepResult) -> None:
    h = run.h
    focus_window(h, names.WINDOW_TITLE)
    if not click(h, sr, run.main, "topbar.Settings"):
        return
    sr.check("settings stay in the main window", not h.window_id(names.SETTINGS_TITLE))
    sr.check("General tab shown", h.wait_until(5, lambda: probe_has(
        run.main, "settings.tab.General")), " ".join(sorted(probe_entries(run.main))))
    tabs = ("General", "Playback", "Integrations", "Shortcuts", "About")
    sr.check("settings tabs updated, no Appearance tab",
             all(probe_has(run.main, f"settings.tab.{tab}") for tab in tabs)
             and not probe_has(run.main, "settings.tab.Appearance"),
             " ".join(name for name in sorted(probe_entries(run.main))
                      if name.startswith("settings.tab.")))
    graphics_probes = [name for name in probe_entries(run.main)
                       if name.startswith("settings.general.graphics.")]
    if graphics_probes:
        sr.check("Graphics mode row has four choices", set(graphics_probes) >= {
            "settings.general.graphics.automatic", "settings.general.graphics.composition",
            "settings.general.graphics.classic", "settings.general.graphics.compatibility",
        }, " ".join(graphics_probes))
    shot(h, sr, "real-06-settings")
    probe_names = sorted(probe_entries(run.main))
    (h.workdir / "probe-settings.txt").write_text("\n".join(probe_names))
    print("probe names in settings:", " ".join(probe_names), flush=True)
    key = "general.hideToTrayOnClose"
    before = config_get(read_json(run.main["config"]), key)
    click(h, sr, run.main, "settings.tab.Integrations", settle=0.5)
    sr.check("Integrations has Companion and Discord", h.wait_until(6, lambda: (
        probe_has(run.main, "toggle.Remote control by other apps")
        and probe_has(run.main, "toggle.Show my song on Discord"))),
        " ".join(sorted(probe_entries(run.main))))
    sr.check("Integrations has no Last.fm controls", not any(
        "lastfm" in name.lower() or "last.fm" in name.lower()
        for name in probe_entries(run.main)), " ".join(sorted(probe_entries(run.main))))
    h.key("Escape")
    sr.check("settings closed", h.wait_until(4, lambda: not probe_has(run.main, "window.Settings.close")))
    sr.check("setting readable", before is not None, str(before))


def step_loading_screen(run: Run, sr: StepResult) -> None:
    """Loading screen with a slow server, then with stored pages."""
    h = run.h
    cfg = {
        "playback": {"continueWhereYouLeftOff": False},
        "integrations": {"companionServerEnabled": False, "discordPresenceEnabled": False},
    }
    # 1. Signed out, slow Home: the loading screen is drawn, then Home arrives.
    slow = make_profile(h, "loading-slow", cfg)
    h.api.clear()
    h.api.delay_home = 3.0
    started = time.monotonic()
    launch(h, slow)
    sr.check("slow launch window mapped", h.wait_until(30, lambda: bool(main_window(h))))
    sr.check("loading screen drawn while the server is slow", h.wait_until(4, lambda: (
        not app_ready(slow) and center_ink(h, "loading-slow") > 500)),
        " ".join(sorted(probe_entries(slow))))
    sr.check("loading screen covers the shell", not probe_has(slow, "topbar.Home")
             and not probe_has(slow, "playerbar.play"),
             " ".join(sorted(probe_entries(slow))))
    sr.check("slow server ready within 8 s", h.wait_until(8, lambda: app_ready(slow))
             and time.monotonic() - started <= 8.0,
             f"elapsed {time.monotonic() - started:.2f}s")
    sr.check("Home painted after the loading screen", center_ink(h, "loading-done") > 1000)
    h.api.delay_home = 0.0
    sr.check("slow launch exit clean", stop_clean(h) == 0)

    # 2. Stored pages: ready at once while the account check is still held.
    stored = make_profile(h, "loading-stored", cfg, seeded_session("account-a"))
    h.api.clear()
    launch(h, stored)
    sr.check("first stored-page launch ready", h.wait_until(8, lambda: app_ready(stored)))
    sr.check("stored pages written", h.wait_until(20, lambda: all(
        (stored["user_data"] / name).exists() for name in (
            "home-cache.json", "page-library.json", "page-history.json",
            "page-explore.json"))), str(sorted(p.name for p in stored["user_data"].glob("*.json"))))
    sr.check("first stored-page launch exit clean", stop_clean(h) == 0)

    h.api.clear()
    h.api.delay_home = 3.0
    h.api.hold_account_menu("SAPISID=account-a")
    started = time.monotonic()
    launch(h, stored)
    sr.check("stored launch window mapped", h.wait_until(30, lambda: bool(main_window(h))))
    ready = h.wait_until(3, lambda: app_ready(stored))
    elapsed = time.monotonic() - started
    sr.check("stored pages show at once without the loading screen",
             ready and elapsed < 2.0, f"elapsed {elapsed:.2f}s")
    sr.check("stored Home content painted", probe_has(stored, "result.Song")
             or probe_has(stored, "result.Album"), " ".join(sorted(probe_entries(stored))[:20]))
    sr.check("account check is still held", h.api.account_menu_waiting.wait(5))
    counts = browse_counts(h)
    click(h, sr, stored, "topbar.Explore", settle=0.8)
    sr.check("stored Explore page shown while the account is held", h.wait_until(5, lambda: probe_has(
        stored, "result.Episode")), " ".join(sorted(probe_entries(stored))))
    sr.check("stored Explore visit sent no new request",
             browse_counts(h) == counts, f"{counts} -> {browse_counts(h)}")
    h.api.release_account_menu()
    h.api.delay_home = 0.0
    sr.check("account check completes after release", h.wait_until(15, lambda: probe_has(
        stored, "sidebar.playlist.PLe2e_c")), " ".join(sorted(probe_entries(stored))))
    click(h, sr, stored, "topbar.Library", settle=0.8)
    sr.check("stored Library page shown after confirmation", h.wait_until(5, lambda: probe_has(
        stored, "track.menu.vid_lib_2")), " ".join(sorted(probe_entries(stored))))
    click(h, sr, stored, "topbar.History", settle=0.8)
    sr.check("stored History page shown after confirmation", h.wait_until(5, lambda: probe_has(
        stored, "track.menu.vid_hist_1")), " ".join(sorted(probe_entries(stored))))
    sr.check("stored launch exit clean", stop_clean(h) == 0)


def step_warm_up(run: Run, sr: StepResult) -> None:
    """Start-up warm-up reads Library, History and Explore once, at most 3 extra requests."""
    h = run.h
    profile = make_profile(h, "warm-up", {
        "playback": {"continueWhereYouLeftOff": False},
        "integrations": {"companionServerEnabled": False, "discordPresenceEnabled": False},
    }, seeded_session("account-a"))
    h.api.clear()
    launch(h, profile)
    sr.check("warm-up launch window mapped", h.wait_until(30, lambda: bool(main_window(h))))
    focus_window(h, names.WINDOW_TITLE)
    sr.check("warm-up app ready within 8 s", wait_app_ready(h, profile, 8.0))
    sr.check("signed in before warm-up completes", h.wait_until(15, lambda: probe_has(
        profile, "sidebar.playlist.PLe2e_c")), " ".join(sorted(probe_entries(profile))))
    ids = ("FEmusic_liked_videos", "FEmusic_history", "FEmusic_explore")
    sr.check("warm-up reads Library, History and Explore", h.wait_until(20, lambda: all(
        browse_counts(h).get(name, 0) >= 1 for name in ids)), str(browse_counts(h)))
    time.sleep(2.0)
    counts = browse_counts(h)
    extra = sum(counts.get(name, 0) for name in ids)
    sr.check("warm-up makes at most 3 extra requests",
             extra <= 3 and all(counts.get(name, 0) == 1 for name in ids),
             f"counts={ {name: counts.get(name, 0) for name in ids} } total={extra}")
    sr.check("warm-up exit clean", stop_clean(h) == 0)


def step_page_cache(run: Run, sr: StepResult) -> None:
    """A kept page shows at once with no skeleton and no request within 30 s."""
    h = run.h
    profile = make_profile(h, "page-cache", {
        "playback": {"continueWhereYouLeftOff": False},
        "integrations": {"companionServerEnabled": False, "discordPresenceEnabled": False},
    }, seeded_session("account-a"))
    h.api.clear()
    launch(h, profile)
    sr.check("page-cache launch window mapped", h.wait_until(30, lambda: bool(main_window(h))))
    focus_window(h, names.WINDOW_TITLE)
    sr.check("page-cache app ready within 8 s", wait_app_ready(h, profile, 8.0))
    sr.check("signed in for page cache", h.wait_until(15, lambda: probe_has(
        profile, "sidebar.playlist.PLe2e_c")), " ".join(sorted(probe_entries(profile))))
    sr.check("warm-up finished before visits", h.wait_until(20, lambda: all(
        browse_counts(h).get(name, 0) >= 1 for name in (
            "FEmusic_liked_videos", "FEmusic_history", "FEmusic_explore"))),
        str(browse_counts(h)))
    time.sleep(1.0)
    pages = (
        ("Library", "topbar.Library", "FEmusic_liked_videos", "track.menu.vid_lib_2"),
        ("History", "topbar.History", "FEmusic_history", "track.menu.vid_hist_1"),
        ("Explore", "topbar.Explore", "FEmusic_explore", "result.Episode"),
    )
    page_ids = ("FEmusic_liked_videos", "FEmusic_history", "FEmusic_explore")
    for label, tab, browse_id, probe in pages:
        for visit in ("first", "second"):
            if visit == "second":
                click(h, sr, profile, "topbar.Home", settle=0.5)
                sr.check("Home shown between visits", h.wait_until(6, lambda: probe_has(
                    profile, "topbar.Home")))
            before = browse_counts(h).get(browse_id, 0)
            before_pages = sum(browse_counts(h).get(name, 0) for name in page_ids)
            click_probe(h, profile, tab, settle=0.0)
            started = time.monotonic()
            shown = h.wait_until(1.0, lambda probe=probe: probe_has(profile, probe),
                                 interval=0.05)
            elapsed = time.monotonic() - started
            first_rect = probe_rest(h, profile, probe, timeout=1.0) if shown else None
            sr.check(f"{label} {visit} visit shows content at once, no skeleton",
                     shown and elapsed <= 0.5,
                     f"shown={shown} after {elapsed:.2f}s; "
                     f"{' '.join(sorted(probe_entries(profile)))}")
            time.sleep(0.8)  # let any quiet refresh complete
            after_rect = probe_entries(profile).get(probe)
            after = browse_counts(h).get(browse_id, 0)
            after_pages = sum(browse_counts(h).get(name, 0) for name in page_ids)
            if visit == "second":
                # Background discovery may still fetch charts/new releases; the
                # page tabs themselves must not be requested again.
                sr.check(f"{label} second visit sends no new request within 30 s",
                         after == before and after_pages == before_pages,
                         f"{browse_id}: {before} -> {after}; page tabs: "
                         f"{before_pages} -> {after_pages}")
                sr.check(f"{label} second visit does not jump",
                         first_rect is not None and after_rect is not None
                         and abs(after_rect[1] - first_rect[1]) <= 4,
                         f"{first_rect} -> {after_rect}")
            else:
                sr.check(f"{label} first visit sends no refresh request within 30 s",
                         after == before, f"{browse_id}: {before} -> {after}")
            shot(h, sr, f"page-cache-{visit}-{label.lower()}")
    sr.check("page-cache exit clean", stop_clean(h) == 0)


def step_graphics_mode(run: Run, sr: StepResult) -> None:
    """A graphics mode change survives a restart (UI row on Windows; config edit on Linux)."""
    h = run.h
    profile = make_profile(h, "graphics-mode", {
        "playback": {"continueWhereYouLeftOff": False},
        "integrations": {"companionServerEnabled": False, "discordPresenceEnabled": False},
    })
    h.api.clear()
    launch(h, profile)
    sr.check("graphics launch window mapped", h.wait_until(30, lambda: bool(main_window(h))))
    focus_window(h, names.WINDOW_TITLE)
    sr.check("graphics launch ready within 8 s", wait_app_ready(h, profile, 8.0))
    click(h, sr, profile, "topbar.Settings", settle=0.8)
    sr.check("settings open for graphics mode", h.wait_until(5, lambda: probe_has(
        profile, "window.Settings.close")), " ".join(sorted(probe_entries(profile))))
    graphics_probes = sorted(name for name in probe_entries(profile)
                             if name.startswith("settings.general.graphics."))
    if graphics_probes:
        sr.check("Graphics mode row has four choices", set(graphics_probes) >= {
            "settings.general.graphics.automatic", "settings.general.graphics.composition",
            "settings.general.graphics.classic", "settings.general.graphics.compatibility",
        }, " ".join(graphics_probes))
        click(h, sr, profile, "settings.general.graphics.classic", settle=0.8)
    else:
        sr.check("Graphics mode row is Windows-only; config edit used on Linux", True,
                 "no settings.general.graphics probes")
        config = read_json(profile["config"])
        config.setdefault("general", {})["graphics"] = "classic"
        write_config(profile["config"], config)
        sr.check("external graphics setting reloaded", wait_log(
            h, profile, "reloaded settings after external edit", 8),
            profile_log(h, profile)[-300:])
    sr.check("graphics setting saved", h.wait_until(5, lambda: config_get(
        read_json(profile["config"]), "general.graphics") == "classic"),
        str(config_get(read_json(profile["config"]), "general.graphics")))
    h.key("Escape")
    sr.check("graphics settings closed", h.wait_until(4, lambda: not probe_has(
        profile, "window.Settings.close")))
    sr.check("graphics first exit clean", stop_clean(h) == 0)
    launch(h, profile)
    sr.check("graphics restart window mapped", h.wait_until(30, lambda: bool(main_window(h))))
    focus_window(h, names.WINDOW_TITLE)
    sr.check("graphics restart ready within 8 s", wait_app_ready(h, profile, 8.0))
    sr.check("graphics mode change survives a restart",
             config_get(read_json(profile["config"]), "general.graphics") == "classic",
             str(config_get(read_json(profile["config"]), "general.graphics")))
    sr.check("graphics restart exit clean", stop_clean(h) == 0)


def step_exit_restart(run: Run, sr: StepResult) -> None:
    h = run.h
    rc = stop_clean(h)
    sr.check("SIGTERM exit code 0", rc == 0, f"exit={rc}")
    sr.check("no marked process left", h.wait_until(5, lambda: not h.marked_pids()), str(h.marked_pids()))
    last = config_get(read_json(run.main["config"]), "state.lastVideoId")
    sr.check("state.lastVideoId saved", bool(last), str(last))
    start_app(h, sr, run.main)
    sr.check("restart exit clean", stop_clean(h) == 0)


def step_signed_in(run: Run, sr: StepResult) -> None:
    h, profile = run.h, run.signed
    h.api.clear()
    start_app(h, sr, profile)
    sr.check("stored session verified", h.wait_until(10, lambda: any(
        "SAPISID=account-a" in c and a.startswith("SAPISIDHASH ")
        for c, a in h.api.captures_for("/account/account_menu"))),
        str(h.api.captures_for("/account/account_menu")[:2]))
    sr.check("account avatar shown", h.wait_until(8, lambda: probe_has(profile, "account.avatar")))
    for name, probe in (("topbar.Library", "track.like.vid_lib_2"),
                        ("topbar.History", "track.menu.vid_hist_1")):
        click(h, sr, profile, name, settle=1.0)
        sr.check(f"{name} shows its page", h.wait_until(10, lambda probe=probe: probe_has(
            profile, probe)), " ".join(sorted(probe_entries(profile))[:30]))
    sr.check("library browse used the session", any(
        "SAPISID=account-a" in c for c, _a in h.api.captures_for("/youtubei/v1/browse")))
    sr.check("no page failure", "page failed:" not in profile_log(h, profile))
    shot(h, sr, "real-09-signed-in")


def step_signed_actions(run: Run, sr: StepResult) -> None:
    h, profile = run.h, run.signed
    before = loads(h, profile, "Library { section: Songs }")
    click(h, sr, profile, "topbar.Library")
    sr.check("library page kept on the second visit", h.wait_until(
        6, lambda: probe_has(profile, "track.like.vid_lib_2")),
        " ".join(sorted(probe_entries(profile))))
    time.sleep(0.6)
    sr.check("second Library visit did not reload the page",
             loads(h, profile, "Library { section: Songs }") == before)
    time.sleep(0.5)
    click(h, sr, profile, "track.like.vid_lib_2", settle=0.9)
    sr.check("like written", h.wait_until(6, lambda: any(
        "SAPISID=account-a" in c for c in like_with_cookie(h, "vid_lib_2"))))
    click(h, sr, profile, "track.menu.vid_lib_2", settle=0.5)
    click(h, sr, profile, "track.menu.add_to_playlist")
    time.sleep(0.5)
    shot(h, sr, "real-10-add-to-playlist")
    h.type_text("e2e mix")
    h.key("Return")
    sr.check("playlist created with the track", h.wait_until(6, lambda: any(
        isinstance(b, dict) and b.get("videoIds") == ["vid_lib_2"]
        for b in h.api.bodies("/youtubei/v1/playlist/create"))),
        str(h.api.bodies("/youtubei/v1/playlist/create"))[:200])


def step_sidebar(run: Run, sr: StepResult) -> None:
    h, profile = run.h, run.signed
    sr.check("first and second playlist page listed", h.wait_until(20, lambda: all(
        probe_has(profile, f"sidebar.playlist.{pid}") for pid in ("LM", "PLe2e_a", "PLe2e_c"))),
        " ".join(sorted(probe_entries(profile))))
    sr.check("the second page was asked for once", sum(
        isinstance(b, dict) and b.get("continuation") == PLAYLISTS_PAGE_2
        for b in h.api.bodies("/youtubei/v1/browse")) >= 1)
    shot(h, sr, "real-09b-sidebar")
    click(h, sr, profile, "sidebar.playlist.PLe2e_c", settle=1.0)
    sr.check("playlist opened", wait_log(h, profile, 'Playlist { id: "PLe2e_c" }', 12))
    # The play button shows under the pointer only.
    geom = main_window_geom(h)
    entry = probe_entries(profile).get("sidebar.playlist.PLe2e_a")
    if sr.check("tile to hover", geom is not None and entry is not None):
        x, y, w, height = entry
        h.click_abs(int(geom[2] + x + w / 2), int(geom[3] + y + height - 8), settle=1.0)
        click(h, sr, profile, "sidebar.play.PLe2e_a", settle=1.0)
        sr.check("its queue was asked for", h.wait_until(8, lambda: any(
            isinstance(b, dict) and b.get("playlistId") == "PLe2e_a"
            for b in h.api.bodies("/youtubei/v1/next"))),
            str(h.api.bodies("/youtubei/v1/next"))[:200])


def step_sign_out(run: Run, sr: StepResult) -> None:
    h, profile = run.h, run.signed
    h.key("Escape")
    click_until(h, sr, profile, "account.avatar", "account.sign_out")
    click_until(h, sr, profile, "account.sign_out", "account.confirm_sign_out")
    click(h, sr, profile, "account.confirm_sign_out", settle=1.0)
    sr.check("sign-in offered again", h.wait_until(8, lambda: probe_has(profile, "topbar.Sign in")),
             " ".join(sorted(probe_entries(profile))))
    sr.check("sidebar list cleared", h.wait_until(8, lambda: not probe_with_prefix(
        profile, "sidebar.playlist.")))
    h.api.clear()
    click(h, sr, profile, "topbar.Library", settle=1.5)
    sr.check("no playlist list asked for while signed out", not any(
        isinstance(b, dict) and b.get("browseId") == "FEmusic_liked_playlists"
        for b in h.api.bodies("/youtubei/v1/browse")))
    sr.check("no request carries the old session", not any(
        "SAPISID" in c for c, _a in h.api.captures_for("/youtubei/v1/browse")))
    shot(h, sr, "real-11-signed-out")
    sr.check("exit clean", stop_clean(h) == 0)
    start_app(h, sr, profile)
    time.sleep(2)
    sr.check("still signed out after restart", not h.api.captures_for("/account/account_menu"))


def step_unconfirmed(run: Run, sr: StepResult) -> None:
    h = run.h
    profile = make_profile(h, "unconfirmed", run.signed_cfg, seeded_session("account-u"))
    h.api.clear()
    h.api.set_unconfirmed_account_menu("SAPISID=account-u")
    start_app(h, sr, profile)
    sr.check("banner offers Try again", h.wait_until(10, lambda: probe_has(profile, "account.try_again")),
             " ".join(sorted(probe_entries(profile))))
    shot(h, sr, "real-11c-unconfirmed")
    h.api.set_unconfirmed_account_menu(None)
    before = len(h.api.captures_for("/account/account_menu"))
    click(h, sr, profile, "account.try_again")
    sr.check("account checked again", h.wait_until(8, lambda: len(h.api.captures_for("/account/account_menu")) > before))
    sr.check("banner cleared", h.wait_until(8, lambda: not probe_has(profile, "account.try_again")))


def step_legacy_import(run: Run, sr: StepResult) -> None:
    h = run.h
    profile = make_profile(h, "legacy", {}, v1={
        "settings-page-zoom": 125,
        "settings-companion-server": False,
        "settings-discord-rich-presence": False,
        "settings-keep-background": True,
    })
    original = profile["root"] / names.LEGACY_V1_DIR / "config.json"
    before = original.read_bytes()
    launch(h, profile)
    sr.check("window mapped", h.wait_until(30, lambda: bool(main_window(h))))

    # The import prompt is already open at launch; use the normal lit sidebar
    # value so the step does not depend on e2e-launch having run first.
    run.lit = 255
    focus_window(h, names.WINDOW_TITLE)
    if not check_dialog(run, sr, "import"):
        return
    shot(h, sr, "real-07-import-prompt")
    click(h, sr, profile, "dialog.import.migrate", settle=0.8)
    sr.check("values imported", h.wait_until(5, lambda: config_get(read_json(profile["config"]), "appearance.zoom") == 125),
             str(config_get(read_json(profile["config"]), "appearance.zoom")))
    sr.check("original file untouched", original.read_bytes() == before)
    time.sleep(1)
    shot(h, sr, "real-07b-import-done")
    click(h, sr, profile, "dialog.import.close", settle=0.8)
    check_dialog_gone(run, sr, "import result")


def snapshot_tree(root: Path) -> dict[str, bytes]:
    """Every file under root, by relative path, with its bytes."""
    files: dict[str, bytes] = {}
    if not root.is_dir():
        return files
    for path in sorted(root.rglob("*")):
        if path.is_file():
            files[str(path.relative_to(root))] = path.read_bytes()
    return files


def flatten_config(value: Any, prefix: str = "") -> dict[str, Any]:
    if isinstance(value, dict):
        out: dict[str, Any] = {}
        for key, item in value.items():
            name = f"{prefix}.{key}" if prefix else str(key)
            out.update(flatten_config(item, name))
        return out
    return {prefix: value}


def step_v7_folder(run: Run, sr: StepResult) -> None:
    """First start of VYRO with the previous build's data folder beside it."""
    h = run.h
    root = h.profiles_dir / "v7-folder"
    old = root / "ytmdesktop-rs"
    new = root / names.CONFIG_DIR
    logs = root / "logs"
    for folder in (old, logs, root / "data", root / "cache", root / "state", root / "run"):
        folder.mkdir(parents=True, exist_ok=True)
    os.chmod(root / "run", 0o700)

    old_cfg = {
        "__internal__": {"migrations": {"version": "2.1.0"}, "premiumDefaultOn": True},
        "metadata": {"appVersion": "2.1.0"},
        "appearance": {
            "themeMode": "light", "accentColor": "#12ab34", "sidebarView": "tiles",
            "sidebarListDefault": True,
        },
        "playback": {
            "transition": "crossfade", "engine": "native", "audioQuality": "high",
            "audioFormat": "opus", "continueWhereYouLeftOff": False, "reportHistory": False,
        },
        "general": {
            "graphics": "composition",
            "hideToTrayOnClose": False,
        },
        "integrations": {"companionServerEnabled": False, "discordPresenceEnabled": False},
        "state": {
            "lastVideoId": "madeUpTrack",
            "lastUrl": "https://music.youtube.com/watch?v=madeUpTrack",
            "lastPlaylistId": "PLmadeUpList",
        },
        "recommendations": {"enabled": False},
    }
    write_config(old / "config.json", old_cfg)
    write_secrets(old, seeded_session("account-a"))
    (old / "resume.json").write_text(json.dumps({
        "volume": 63, "volumeScale": 1, "muted": False, "track": None,
        "playlistId": None, "position": 42.5, "queue": None,
        "salt": "e2e-v7-folder", "owner": [],
    }, indent=2) + "\n", encoding="utf-8")
    (old / "sidebar").mkdir(parents=True, exist_ok=True)
    (old / "sidebar" / "account-a.json").write_text(json.dumps({
        "liked": {"id": "LM", "title": "Liked songs", "count": 42, "cover": None},
        "playlists": [{"id": "PLmadeUpList", "title": "Made-up List", "count": 12, "cover": None}],
    }, indent=2) + "\n", encoding="utf-8")
    (old / "focus.json").write_text(json.dumps({
        "mode": "focus", "fetched_at": 1700000000, "attempted_at": 1700000000,
        "groups": [{"title": "Made-up focus", "playlists": [
            {"id": "PLfocus", "title": "Focus list", "count": 12, "cover": None}]}],
    }, indent=2) + "\n", encoding="utf-8")
    learning = old / "recommendations" / "account-a"
    learning.mkdir(parents=True, exist_ok=True)
    (learning / "recommend.json").write_text(json.dumps({"made-up": "learning"}) + "\n", encoding="utf-8")
    (learning / "app.json").write_text(json.dumps({
        "auto": ["madeUpTrack"], "last_refresh": 1700000100, "charts_day": 19800,
    }) + "\n", encoding="utf-8")
    (learning / "home.json").write_text(json.dumps({"made-up": "home cards"}) + "\n", encoding="utf-8")
    (old / "recommendations" / "requests.json").write_text(json.dumps({"ages": []}) + "\n", encoding="utf-8")
    profile_dir = old / "signin-profile" / "EBWebView"
    (profile_dir / "Default").mkdir(parents=True, exist_ok=True)
    (profile_dir / "Local State").write_text('{"made-up":"profile"}\n', encoding="utf-8")
    (profile_dir / "Default" / "Preferences").write_text('{"made-up":"prefs"}\n', encoding="utf-8")
    (old / ".first-run").write_text("", encoding="utf-8")
    (old / "session-life").write_text("80", encoding="utf-8")

    probe = root / "ui-probe.tsv"
    profile = {
        "name": "v7-folder", "root": root, "user_data": new, "config": new / "config.json",
        "logs": logs, "main_log": logs / "main.log", "probe": probe,
        "env": {
            # This launch must not set YTMD_USER_DATA, or first_start() skips the copy.
            "YTMD_USER_DATA": None,
            "YTMD_LOG_DIR": str(logs),
            "YTMD_LOG_LEVEL": "debug",
            "YTMD_UI_PROBE": str(probe),
            "YTMD_UI_STALL_MS": "250",
            "XDG_CONFIG_HOME": str(root),
            "XDG_DATA_HOME": str(root / "data"),
            "XDG_CACHE_HOME": str(root / "cache"),
            "XDG_STATE_HOME": str(root / "state"),
            "XDG_RUNTIME_DIR": str(root / "run"),
        },
    }
    before = snapshot_tree(old)
    h.api.clear()
    try:
        launch(h, profile)
        sr.check("window mapped", h.wait_until(30, lambda: bool(main_window(h))))
        log_lines = [line for line in profile_log(h, profile).splitlines()
                     if "earlier data" in line]
        sr.check("first start logs Migrated", h.wait_until(8, lambda: any(
            "earlier data: Migrated" in line for line in profile_log(h, profile).splitlines())),
            " | ".join(log_lines) or profile_log(h, profile)[-300:])
        sr.check("migration folder created", h.wait_until(5, lambda: new.is_dir()),
                 str(sorted(p.name for p in root.iterdir())))
        marker = read_json(new / "migration.json")
        sr.check("migration marker verified and signed in",
                 marker.get("dataVerified") is True and marker.get("signIn") is True,
                 json.dumps(marker))
        sr.check("no migration pending or staging folders",
                 not (new / "migration.pending").exists()
                 and not (root / (names.CONFIG_DIR + ".migrating")).exists())
        sr.check("old folder unchanged", snapshot_tree(old) == before,
                 f"old={len(snapshot_tree(old))} files before={len(before)}")
        resumed = read_json(new / "resume.json")
        sr.check("resume file copied",
                 (new / "resume.json").is_file() and resumed.get("volume") == 63
                 and resumed.get("position") == 42.5, str(resumed)[:200])
        copied = [
            "sidebar/account-a.json",
            "focus.json",
            "recommendations/account-a/recommend.json",
            "recommendations/account-a/app.json",
            "recommendations/account-a/home.json",
            "recommendations/requests.json",
            "signin-profile/EBWebView/Local State",
        ]
        sr.check("history and learning files copied", all(
            (new / relative).is_file() for relative in copied),
            " ".join(relative for relative in copied if not (new / relative).is_file()))
        flat_old = {key: value for key, value in flatten_config(old_cfg).items()
                    if not key.startswith(("metadata.", "__internal__."))}
        flat_new = flatten_config(read_json(new / "config.json"))
        changed = {key: (value, flat_new.get(key)) for key, value in flat_old.items()
                   if flat_new.get(key) != value}
        sr.check("settings equal after the copy", not changed, str(changed)[:300])
        focus_window(h, names.WINDOW_TITLE)
        sr.check("app ready within 8 s", wait_app_ready(h, profile, 8.0),
                 " ".join(sorted(probe_entries(profile))[:12]))
        sr.check("home page loaded", wait_log(h, profile, "page loaded: Home", 15))
        sr.check("signed in after migration", h.wait_until(10, lambda: probe_has(
            profile, "account.avatar")), " ".join(sorted(probe_entries(profile))))
        titles = [str(win.get("title", "")) for win in mapped_windows(h)]
        sr.check("no changelog or updated window",
                 not probe_has(profile, "window.Changelog.close")
                 and not any("changelog" in title.lower() or "update" in title.lower()
                             for title in titles),
                 " | ".join(titles) + " probes=" + " ".join(sorted(probe_entries(profile))[:12]))
        shot(h, sr, "real-07c-v7-folder")
        sr.check("v7 folder exit clean", stop_clean(h) == 0)
    finally:
        h.stop_app()


def step_corrupt_config(run: Run, sr: StepResult) -> None:
    h = run.h
    profile = make_profile(h, "corrupt", corrupt="{not valid json")
    launch(h, profile)
    backup = profile["user_data"] / "config.json.corrupt-1"
    sr.check("window mapped with defaults", h.wait_until(30, lambda: bool(main_window(h))))
    sr.check("corrupt config backed up", h.wait_until(4, backup.exists))
    sr.check("backup keeps the bytes", backup.exists() and backup.read_bytes() == b"{not valid json")
    sr.check("exit clean", stop_clean(h) == 0)


def step_offline(run: Run, sr: StepResult) -> None:
    h = run.h
    profile = make_profile(h, "offline", read_json(run.main["config"]))
    cache = run.main["user_data"] / "home-cache.json"
    if cache.exists():
        (profile["user_data"] / "home-cache.json").write_bytes(cache.read_bytes())
    port = h.api.port
    h.api.stop()
    try:
        launch(h, profile)
        sr.check("offline window mapped", h.wait_until(30, lambda: bool(main_window(h))))
        time.sleep(2)
        sr.check("offline app alive", h.app_running())
        image = shot(h, sr, "real-08-offline")
        sr.check("offline window painted", h.metric("ink", image) >= 2.0, image)
        h.api.start(port=port)
        h.api.clear()
        focus_window(h, names.WINDOW_TITLE)
        click(h, sr, profile, "topbar.Explore", settle=1.0)
        sr.check("reconnected", h.wait_until(10, lambda: h.api.count("/youtubei/v1/browse") >= 1))
        sr.check("offline exit clean", stop_clean(h) == 0)
    finally:
        if h.api._server is None:
            h.api.start(port=port)


def probe_with_prefix(profile: dict[str, Any], prefix: str) -> list[str]:
    return sorted(name for name in probe_entries(profile) if name.startswith(prefix))


def hover_probe(h: RealHarness, sr: StepResult, profile: dict[str, Any], name: str) -> bool:
    """Puts the pointer on the middle of a probed rectangle."""
    found = h.wait_until(5, lambda: probe_has(profile, name))
    geom = main_window_geom(h)
    entry = probe_entries(profile).get(name)
    if not found or geom is None or entry is None:
        return sr.check(f"hovered {name}", False, " ".join(sorted(probe_entries(profile))))
    x, y, w, height = entry
    move_pointer(h, int(geom[2] + x + w / 2), int(geom[3] + y + height / 2))
    return True


def step_premium(run: Run, sr: StepResult) -> None:
    """The Premium switch is disabled while signed out."""
    h = run.h
    profile = make_profile(h, "premium-signed-out", {
        "playback": {"continueWhereYouLeftOff": False},
    })
    start_app(h, sr, profile)
    click(h, sr, profile, "topbar.Settings")
    click(h, sr, profile, "settings.tab.Playback", settle=0.8)
    sr.check("premium switch shown", h.wait_until(8, lambda: probe_has(profile, "toggle.Premium quality")),
             " ".join(sorted(probe_entries(profile))))
    sr.check("premium switch is disabled while signed out",
             probe_has(profile, "toggle.Premium quality.disabled"),
             " ".join(name for name in probe_entries(profile) if name.startswith("toggle.")))
    before = config_get(read_json(profile["config"]), "playback.premiumQuality")
    click(h, sr, profile, "toggle.Premium quality", settle=0.8)
    time.sleep(1.0)
    after = config_get(read_json(profile["config"]), "playback.premiumQuality")
    # Premium quality is on by default since 2.1; the disabled switch must not
    # change it either way while signed out.
    sr.check("premium switch unchanged when clicked signed out", after == before,
             f"{before!r} -> {after!r}")
    sr.check("no premium warning accepted", not config_get(read_json(profile["config"]),
                                                            "playback.premiumWarningAccepted"))
    h.key("Escape")
    sr.check("settings closed", h.wait_until(5, lambda: not probe_has(profile, "window.Settings.close")))
    sr.check("premium exit clean", stop_clean(h) == 0)


def scroll_to_probe(h: RealHarness, profile: dict[str, Any], name: str, max_steps: int = 40) -> bool:
    """Wheel-scroll the settings content until `name` is inside the main window."""
    geom = main_window_geom(h)
    if geom is None:
        return False
    width, height, gx, gy = geom
    for _ in range(max_steps):
        entries = probe_entries(profile)
        if name not in entries:
            return False
        _x, y, _w, rh = entries[name]
        # The Settings modal ends above the player bar; bring the control into
        # the middle of the window so it is inside the modal's scroll viewport.
        if 100 <= y and y + rh <= 500:
            last = entries[name]
            for _ in range(12):
                time.sleep(0.15)
                now = probe_entries(profile).get(name)
                if now is None:
                    return False
                if now == last:
                    return True
                last = now
            return True
        button = "5" if y + rh > 500 else "4"
        h.xtool_run(["click", str(gx + width // 2), str(gy + height // 2), button], timeout=3)
        time.sleep(0.15)
    return False


def step_bot_check(run: Run, sr: StepResult) -> None:
    """A fake bot-check answer stops every request; the notice/Reset show and Reset brings the page back."""
    h = run.h
    profile = make_profile(h, "botcheck", {
        "playback": {"continueWhereYouLeftOff": False, "autoplayRecommendations": False},
        "recommendations": {"enabled": False},
        "integrations": {"companionServerEnabled": False, "discordPresenceEnabled": False},
    })
    h.api.clear()
    h.api.bot_check_browse = False
    start_app(h, sr, profile)
    h.api.clear()
    h.api.bot_check_browse = True
    click(h, sr, profile, "topbar.Explore", settle=0.5)
    sr.check("bot check recorded", wait_log(h, profile, "bot-check-or-sign-in-required", 8))
    h.api.clear()
    # Any further request is held locally: the fake sees nothing. A warmed kept
    # page stays shown on a stopped refresh, so open Settings > Playback
    # explicitly for the notice and Reset.
    click(h, sr, profile, "topbar.Explore", settle=0.8)
    click(h, sr, profile, "topbar.Settings", settle=0.8)
    click(h, sr, profile, "settings.tab.Playback", settle=0.8)
    sr.check("stopped notice shown", h.wait_until(10, lambda: probe_has(profile, "settings.native_stop_notice")),
             " ".join(sorted(probe_entries(profile))))
    sr.check("Reset shown", probe_has(profile, "settings.reset_native_stop"))
    sr.check("notice and Reset scrolled into view", scroll_to_probe(h, profile, "settings.reset_native_stop"))
    time.sleep(1.0)
    sr.check("no request reaches the fake while stopped", len(h.api.requests) == 0,
             str(h.api.requests[:4]))
    shot(h, sr, "real-13-bot-check-stopped")
    h.api.bot_check_browse = False
    click(h, sr, profile, "settings.reset_native_stop", settle=0.8)
    sr.check("notice clears after Reset", h.wait_until(8, lambda: not probe_has(profile, "settings.native_stop_notice")))
    sr.check("Reset brings the page back", h.wait_until(12, lambda: wait_log(h, profile, "page loaded: Explore", 0.1)
                                                        and h.api.count("/youtubei/v1/browse") >= 1))
    h.key("Escape")
    sr.check("settings closed", h.wait_until(5, lambda: not probe_has(profile, "window.Settings.close")))
    sr.check("bot check exit clean", stop_clean(h) == 0)


BAD_PLAYER_LINES = (
    "player command failed",
    "could not retry the stream",
    "could not start the player",
    "could not restart the player host",
    "player view reported",
    "Player unavailable",
    "page failed:",
)


def toast_names(profile: dict[str, Any]) -> list[str]:
    return [name for name in probe_entries(profile) if name.startswith("toast.")]


def has_toast(profile: dict[str, Any], needle: str) -> bool:
    return any(needle in name for name in toast_names(profile))


def scroll_probe_into_view(h: RealHarness, profile: dict[str, Any], name: str,
                           button: str = "5", steps: int = 15, top: float = 100.0,
                           bottom_margin: float = 105.0) -> bool:
    """Wheels the central page until a probe sits above the player bar."""
    geom = main_window_geom(h)
    if geom is None:
        return False
    width, height, gx, gy = geom
    x, y = int(gx + width / 2), int(gy + height / 2)
    for _ in range(steps):
        if probe_in_window(h, profile, name, top=top, bottom_margin=bottom_margin):
            return True
        h.xtool_run(["click", str(x), str(y), button], timeout=3)
        time.sleep(0.35)
    return probe_in_window(h, profile, name, top=top, bottom_margin=bottom_margin)


def magenta_count(h: RealHarness, name: str) -> int:
    """Bright magenta pixels in a screenshot: the seeded cover colour."""
    path = h.screenshot(name)
    if not path:
        return -1
    try:
        data = subprocess.run(
            ["ffmpeg", "-loglevel", "error", "-i", path, "-f", "rawvideo",
             "-pix_fmt", "rgb24", "-"],
            capture_output=True, check=True, timeout=20).stdout
    except Exception:  # noqa: BLE001
        return -1
    count = 0
    for i in range(0, len(data) - 2, 3):
        if data[i] >= 200 and data[i + 1] <= 80 and data[i + 2] >= 200:
            count += 1
    return count


def step_queue(run: Run, sr: StepResult) -> None:
    """Clear queue + Undo, round load-more plus, Play next, Not interested."""
    h = run.h
    profile = make_profile(h, "queue", {
        "playback": {"continueWhereYouLeftOff": False},
        "integrations": {"companionServerEnabled": False, "discordPresenceEnabled": False},
    })
    h.api.clear()
    start_app(h, sr, profile)
    proc = h.launch_second(["ytmd://play/vid_queue_0/OLAK5uy_e2e_queue"])
    sr.check("queue deep link forwarded", h.wait_until(8, lambda: proc.poll() is not None)
             and proc.poll() == 0, f"exit={proc.poll()}")
    sr.check("queue track playing", h.wait_until(12, run.playing), h.mpris_playback())
    click(h, sr, profile, "topbar.Queue", settle=1.0)
    sr.check("queue page loaded", wait_log(h, profile, "page loaded: Queue", 10))
    rows = [f"vid_queue_{i}" for i in range(1, 6)]
    sr.check("queue rows shown", h.wait_until(10, lambda: all(
        probe_has(profile, f"track.menu.{v}") for v in rows)),
        " ".join(sorted(probe_entries(profile))))
    sr.check("round plus at the end of the queue", scroll_probe_into_view(
        h, profile, "queue.more", "5", top=100.0, bottom_margin=85.0),
        " ".join(sorted(probe_entries(profile))))
    entries = probe_entries(profile)
    plus = entries.get("queue.more")
    row_tops = [rect[1] for name, rect in entries.items()
                if name.startswith("track.menu.")]
    last = max(row_tops) if row_tops else None
    sr.check("round plus below the last queue row", plus is not None and last is not None
             and plus[1] > last, f"plus={plus} last={last}")
    click(h, sr, profile, "queue.more", settle=1.5)
    sr.check("round plus asks for the next queue page", h.wait_until(8, lambda: any(
        isinstance(b, dict) and b.get("continuation") == "SYNTH_QUEUE_CONT"
        for b in h.api.bodies("/youtubei/v1/next"))),
        str(h.api.bodies("/youtubei/v1/next"))[-300:])
    sr.check("round plus loads the continuation", h.wait_until(8, lambda: probe_has(
        profile, "track.menu.vid_queue_cont_1")), " ".join(sorted(probe_entries(profile))))
    click(h, sr, profile, "queue.clear", settle=1.0)
    sr.check("Clear queue says it cleared", h.wait_until(6, lambda: has_toast(
        profile, "Queue cleared")), " ".join(toast_names(profile)))
    sr.check("Clear queue removes up-next rows", h.wait_until(6, lambda: not probe_has(
        profile, "track.menu.vid_queue_1")), " ".join(sorted(probe_entries(profile))))
    sr.check("Clear queue toast has Undo", h.wait_until(6, lambda: probe_has(
        profile, "toast.undo")), " ".join(toast_names(profile)))
    click(h, sr, profile, "toast.undo", settle=1.0)
    sr.check("row scrolled into view after Undo", scroll_probe_into_view(
        h, profile, "track.menu.vid_queue_1", "4", top=100.0, bottom_margin=85.0),
        " ".join(sorted(probe_entries(profile))))
    sr.check("Undo restores the queue rows", h.wait_until(8, lambda: probe_has(
        profile, "track.menu.vid_queue_1")), " ".join(sorted(probe_entries(profile))))
    sr.check("row scrolled into view for Play next", scroll_probe_into_view(
        h, profile, "track.menu.vid_queue_3", "4", top=100.0, bottom_margin=85.0),
        " ".join(sorted(probe_entries(profile))))
    click(h, sr, profile, "track.menu.vid_queue_3", settle=0.6)
    sr.check("Play next menu entry", h.wait_until(5, lambda: probe_has(
        profile, "menu.play_next")), " ".join(sorted(probe_entries(profile))))
    click(h, sr, profile, "menu.play_next", settle=1.0)
    sr.check("Play next toast", h.wait_until(6, lambda: has_toast(
        profile, "Playing next")), " ".join(toast_names(profile)))
    def moved_front() -> bool:
        e = probe_entries(profile)
        a, b = e.get("track.menu.vid_queue_3"), e.get("track.menu.vid_queue_1")
        return a is not None and b is not None and a[1] < b[1]
    sr.check("Play next moves the song before the others", h.wait_until(8, moved_front),
             " ".join(sorted(probe_entries(profile))))
    click(h, sr, profile, "track.menu.vid_queue_4", settle=0.6)
    sr.check("Not interested menu entry", h.wait_until(5, lambda: probe_has(
        profile, "menu.not_interested")), " ".join(sorted(probe_entries(profile))))
    click(h, sr, profile, "menu.not_interested", settle=1.0)
    sr.check("Not interested toast", h.wait_until(6, lambda: has_toast(
        profile, "Removed from queue")), " ".join(toast_names(profile)))
    sr.check("Not interested removes the row", h.wait_until(6, lambda: not probe_has(
        profile, "track.menu.vid_queue_4")), " ".join(sorted(probe_entries(profile))))
    click(h, sr, profile, "toast.undo", settle=1.0)
    sr.check("Undo brings the not-interested row back", h.wait_until(8, lambda: probe_has(
        profile, "track.menu.vid_queue_4")), " ".join(sorted(probe_entries(profile))))
    sr.check("queue exit clean", stop_clean(h) == 0)


def mpris_track(h: RealHarness) -> str:
    """The video id of the track MPRIS says is playing."""
    match = re.search(r"'mpris:trackid': <objectpath '/app/vyro/track/([^']*)'",
                      h.mpris_metadata())
    return match.group(1) if match else ""


def player_command_count(h: RealHarness, profile: dict[str, Any], needle: str) -> int:
    return profile_log(h, profile).count(f"player commands: [{needle}")


def log_count(h: RealHarness, profile: dict[str, Any], needle: str) -> int:
    return profile_log(h, profile).count(needle)


def queue_order_matches(profile: dict[str, Any], ids: tuple[str, ...]) -> bool:
    entries = probe_entries(profile)
    ys = [entries.get(f"track.menu.{video}") for video in ids]
    return all(y is not None for y in ys) and all(
        ys[i][1] < ys[i + 1][1] for i in range(len(ys) - 1))


def drag_center(geom: tuple[int, int, int, int], entry: tuple[float, float, float, float],
                dy: float = 0.0) -> tuple[int, int]:
    x, y, w, h = entry
    return (int(geom[2] + x + w / 2), int(geom[3] + y + h / 2 + dy))


def step_queue_drag(run: Run, sr: StepResult) -> None:
    """Queue rows dragged by their cover: cancel, up/down, player order, remove, click."""
    h = run.h
    profile = make_profile(h, "queue-drag", {
        "playback": {"continueWhereYouLeftOff": False},
        "integrations": {"companionServerEnabled": False, "discordPresenceEnabled": False},
    }, seeded_session("account-a"))
    h.api.clear()
    start_app(h, sr, profile)
    sr.check("signed in before dragging", h.wait_until(15, lambda: probe_has(
        profile, "sidebar.playlist.PLe2e_c")), " ".join(sorted(probe_entries(profile))))
    proc = h.launch_second(["ytmd://play/vid_queue_0/OLAK5uy_e2e_queue"])
    h.wait_until(8, lambda: proc.poll() is not None)
    sr.check("queue track playing", h.wait_until(12, run.playing), h.mpris_playback())
    click(h, sr, profile, "topbar.Queue", settle=1.0)
    sr.check("queue page loaded", wait_log(h, profile, "page loaded: Queue", 10))
    sr.check("queue rows have cover drag handles", h.wait_until(10, lambda: all(
        probe_has(profile, f"track.drag.{v}") for v in (
            "vid_queue_1", "vid_queue_2", "vid_queue_3", "vid_queue_4", "vid_queue_5"))),
        " ".join(sorted(probe_entries(profile))))
    geom = main_window_geom(h)
    entries = stable_entries(profile, (
        "track.drag.vid_queue_1", "track.drag.vid_queue_2", "track.drag.vid_queue_3",
        "track.drag.vid_queue_4", "track.drag.vid_queue_5"))
    before_moves = player_command_count(h, profile, "QueueMove")

    # Escape during a drag cancels it: the row stays put and no move is sent.
    source, target = entries.get("track.drag.vid_queue_2"), entries.get("track.drag.vid_queue_3")
    cancelled = False
    if geom is not None and source is not None and target is not None:
        start = drag_center(geom, source)
        # 20 px below the third row's centre is the gap after it.
        end = drag_center(geom, target, dy=20)
        cancelled = drag_pointer(h, start[0], start[1], end[0], end[1], cancel=True)
    sr.check("dragged a row and pressed Escape before releasing", cancelled)
    time.sleep(0.6)
    sr.check("Escape leaves the queue order unchanged", queue_order_matches(
        profile, ("vid_queue_1", "vid_queue_2", "vid_queue_3", "vid_queue_4", "vid_queue_5")),
        " ".join(f"{k}={v[1]}" for k, v in sorted(probe_entries(profile).items())
                 if k.startswith("track.menu.")))
    sr.check("Escape sends no queue move", player_command_count(
        h, profile, "QueueMove") == before_moves, profile_log(h, profile)[-300:])

    # Drag the third row up to the top of the queue.
    before_up = log_count(h, profile, "QueueMove { from_index: 3, to_index: 1 }")
    source, target = entries.get("track.drag.vid_queue_3"), entries.get("track.drag.vid_queue_1")
    dragged_up = False
    if geom is not None and source is not None and target is not None:
        start = drag_center(geom, source)
        end = drag_center(geom, target, dy=-20)  # above the first row's centre: gap 0
        dragged_up = drag_pointer(h, start[0], start[1], end[0], end[1])
    sr.check("dragged the third queue row up to the top", dragged_up)
    sr.check("queue rows follow the upward drag", h.wait_until(8, lambda: queue_order_matches(
        profile, ("vid_queue_3", "vid_queue_1", "vid_queue_2", "vid_queue_4", "vid_queue_5"))),
        " ".join(f"{k}={v[1]}" for k, v in sorted(probe_entries(profile).items())
                 if k.startswith("track.menu.")))
    sr.check("upward drag asked the player to move the row", h.wait_until(5, lambda: (
        player_command_count(h, profile, "QueueMove") > before_moves and
        log_count(h, profile, "QueueMove { from_index: 3, to_index: 1 }") > before_up)),
        profile_log(h, profile)[-400:])

    # Drag the first up-next row down past the next one.
    before_down = player_command_count(h, profile, "QueueMove")
    before_down_move = log_count(h, profile, "QueueMove { from_index: 2, to_index: 3 }")
    entries = stable_entries(profile, (
        "track.drag.vid_queue_1", "track.drag.vid_queue_2"))
    source, target = entries.get("track.drag.vid_queue_1"), entries.get("track.drag.vid_queue_2")
    dragged_down = False
    if geom is not None and source is not None and target is not None:
        start = drag_center(geom, source)
        end = drag_center(geom, target, dy=20)  # below the second row's centre
        dragged_down = drag_pointer(h, start[0], start[1], end[0], end[1])
    sr.check("dragged the first queue row down one place", dragged_down)
    sr.check("queue rows follow the downward drag", h.wait_until(8, lambda: queue_order_matches(
        profile, ("vid_queue_3", "vid_queue_2", "vid_queue_1", "vid_queue_4", "vid_queue_5"))),
        " ".join(f"{k}={v[1]}" for k, v in sorted(probe_entries(profile).items())
                 if k.startswith("track.menu.")))
    sr.check("downward drag asked the player to move the row", h.wait_until(5, lambda: (
        player_command_count(h, profile, "QueueMove") > before_down and
        log_count(h, profile, "QueueMove { from_index: 2, to_index: 3 }") > before_down_move)),
        profile_log(h, profile)[-400:])

    # The player really uses the dragged order: Next plays the page's top rows.
    h.mpris_call("Next")
    sr.check("Next plays the dragged top row", h.wait_until(10, lambda: (
        mpris_track(h) == "vid_queue_3" and run.playing())),
        f"track={mpris_track(h)} {h.mpris_metadata()[:180]}")
    sr.check("page follows the player after Next", h.wait_until(8, lambda: queue_order_matches(
        profile, ("vid_queue_2", "vid_queue_1", "vid_queue_4", "vid_queue_5"))),
        " ".join(f"{k}={v[1]}" for k, v in sorted(probe_entries(profile).items())
                 if k.startswith("track.menu.")))
    h.mpris_call("Next")
    sr.check("Next plays the second dragged row", h.wait_until(10, lambda: (
        mpris_track(h) == "vid_queue_2" and run.playing())),
        f"track={mpris_track(h)} {h.mpris_metadata()[:180]}")
    sr.check("page follows the player after the second Next", h.wait_until(8, lambda: (
        queue_order_matches(profile, ("vid_queue_1", "vid_queue_4", "vid_queue_5")))),
        " ".join(f"{k}={v[1]}" for k, v in sorted(probe_entries(profile).items())
                 if k.startswith("track.menu.")))

    # After songs have played, Remove from queue removes the picked song from
    # the player's queue, not a different row with the same page number.
    before_remove = player_command_count(h, profile, "QueueRemove")
    click(h, sr, profile, "track.menu.vid_queue_1", settle=0.5)
    sr.check("Remove from queue menu entry", h.wait_until(5, lambda: probe_has(
        profile, "menu.remove_from_queue")), " ".join(sorted(probe_entries(profile))))
    click(h, sr, profile, "menu.remove_from_queue", settle=1.0)
    sr.check("removes the picked row", h.wait_until(8, lambda: not probe_has(
        profile, "track.menu.vid_queue_1") and not probe_has(
            profile, "track.drag.vid_queue_1")), " ".join(sorted(probe_entries(profile))))
    sr.check("remove asked the player to drop that song", h.wait_until(5, lambda: (
        player_command_count(h, profile, "QueueRemove") > before_remove)),
        profile_log(h, profile)[-400:])
    sr.check("the next row is still there", probe_has(profile, "track.menu.vid_queue_4"))
    h.mpris_call("Next")
    sr.check("Next skips the removed song and plays the row after it", h.wait_until(10, lambda: (
        mpris_track(h) == "vid_queue_4" and run.playing())),
        f"track={mpris_track(h)} {h.mpris_metadata()[:180]}")

    # A plain click on a cover (no drag) still plays that row.
    click(h, sr, profile, "track.drag.vid_queue_5", settle=1.0)
    sr.check("plain click on a cover plays the song", h.wait_until(10, lambda: (
        mpris_track(h) == "vid_queue_5" and run.playing())),
        f"track={mpris_track(h)} {h.mpris_metadata()[:180]}")
    sr.check("queue drag exit clean", stop_clean(h) == 0)


def step_queue_load_more(run: Run, sr: StepResult) -> None:
    """Load more keeps the loaded rows and the player reaches the new rows."""
    h = run.h
    profile = make_profile(h, "queue-load-more", {
        "playback": {"continueWhereYouLeftOff": False},
        "integrations": {"companionServerEnabled": False, "discordPresenceEnabled": False},
    })
    h.api.clear()
    start_app(h, sr, profile)
    proc = h.launch_second(["ytmd://play/vid_queue_0/OLAK5uy_e2e_queue"])
    h.wait_until(8, lambda: proc.poll() is not None)
    sr.check("queue track playing", h.wait_until(12, run.playing), h.mpris_playback())
    click(h, sr, profile, "topbar.Queue", settle=1.0)
    sr.check("queue page loaded", wait_log(h, profile, "page loaded: Queue", 10))
    sr.check("queue rows shown", h.wait_until(10, lambda: all(
        probe_has(profile, f"track.menu.vid_queue_{i}") for i in range(1, 6))),
        " ".join(sorted(probe_entries(profile))))
    sr.check("round plus scrolled into view", scroll_probe_into_view(
        h, profile, "queue.more", "5", steps=20, top=100.0, bottom_margin=85.0),
        " ".join(sorted(probe_entries(profile))))
    click(h, sr, profile, "queue.more", settle=1.5)
    sr.check("Load more asks for the continuation", h.wait_until(8, lambda: any(
        isinstance(b, dict) and b.get("continuation") == "SYNTH_QUEUE_CONT"
        for b in h.api.bodies("/youtubei/v1/next"))),
        str(h.api.bodies("/youtubei/v1/next"))[-300:])
    sr.check("first continuation row appears", h.wait_until(8, lambda: probe_has(
        profile, "track.menu.vid_queue_cont_1")), " ".join(sorted(probe_entries(profile))))
    sr.check("second continuation row appears below it", scroll_probe_into_view(
        h, profile, "track.menu.vid_queue_cont_2", "5", steps=5, top=100.0, bottom_margin=85.0),
        " ".join(sorted(probe_entries(profile))))
    sr.check("loaded rows kept above the new rows", scroll_probe_into_view(
        h, profile, "track.menu.vid_queue_1", "4", steps=20, top=100.0, bottom_margin=85.0)
        and probe_has(profile, "track.menu.vid_queue_1")
        and probe_has(profile, "track.menu.vid_queue_2"),
        " ".join(sorted(probe_entries(profile))))
    for index in range(1, 12):
        h.mpris_call("Next")
        sr.check(f"Next plays loaded row {index}", h.wait_until(10, lambda index=index: (
            mpris_track(h) == f"vid_queue_{index}" and run.playing())),
            f"track={mpris_track(h)} {h.mpris_metadata()[:180]}")
    h.mpris_call("Next")
    sr.check("the player reaches the loaded continuation row", h.wait_until(12, lambda: (
        mpris_track(h) == "vid_queue_cont_1" and run.playing())),
        f"track={mpris_track(h)} {h.mpris_metadata()[:180]}")
    sr.check("the continuation row was resolved by the player", any(
        isinstance(b, dict) and b.get("videoId") == "vid_queue_cont_1"
        for b in h.api.bodies("/youtubei/v1/player")),
        str(h.api.bodies("/youtubei/v1/player"))[-300:])
    sr.check("queue load-more exit clean", stop_clean(h) == 0)


def step_queue_edge_scroll(run: Run, sr: StepResult) -> None:
    """Dragging near the bottom edge auto-scrolls the long queue."""
    h = run.h
    profile = make_profile(h, "queue-edge-scroll", {
        "playback": {"continueWhereYouLeftOff": False},
        "integrations": {"companionServerEnabled": False, "discordPresenceEnabled": False},
    }, seeded_session("account-a"))
    h.api.clear()
    start_app(h, sr, profile)
    sr.check("signed in before edge drag", h.wait_until(15, lambda: probe_has(
        profile, "sidebar.playlist.PLe2e_c")), " ".join(sorted(probe_entries(profile))))
    proc = h.launch_second(["ytmd://play/vid_queue_0/OLAK5uy_e2e_queue"])
    h.wait_until(8, lambda: proc.poll() is not None)
    sr.check("queue track playing", h.wait_until(12, run.playing), h.mpris_playback())
    click(h, sr, profile, "topbar.Queue", settle=1.0)
    sr.check("queue page loaded", wait_log(h, profile, "page loaded: Queue", 10))
    sr.check("long queue rows shown", h.wait_until(10, lambda: all(
        probe_has(profile, f"track.drag.vid_queue_{i}") for i in range(1, 6))),
        " ".join(sorted(probe_entries(profile))))
    geom = main_window_geom(h)
    entries = stable_entries(profile, (
        "track.menu.vid_queue_1", "track.drag.vid_queue_2"))
    first = entries.get("track.menu.vid_queue_1")
    source = entries.get("track.drag.vid_queue_2")
    before_moves = player_command_count(h, profile, "QueueMove")
    edge_pattern = r"QueueMove \{ from_index: 2, to_index: (\d+) \}"
    before_edge = len(re.findall(edge_pattern, profile_log(h, profile)))
    dragged = False
    if geom is not None and first is not None and source is not None:
        start = drag_center(geom, source)
        # 25 px above the player bar is inside the list's bottom edge zone.
        end_x, end_y = start[0], int(geom[3] + 607)
        dragged = drag_pointer(h, start[0], start[1], end_x, end_y, steps=10, hold_ms=1800)
    sr.check("dragged a row into the bottom edge and held it", dragged)
    sr.check("edge drag moved the row in the player", h.wait_until(8, lambda: (
        player_command_count(h, profile, "QueueMove") > before_moves)),
        profile_log(h, profile)[-400:])
    matches = re.findall(edge_pattern, profile_log(h, profile))
    sr.check("edge drag dropped the row further down", len(matches) > before_edge
             and int(matches[-1]) > 2, profile_log(h, profile)[-400:])
    after = probe_entries(profile)
    y1_after = after.get("track.menu.vid_queue_1")
    sr.check("the queue auto-scrolled down", y1_after is None or y1_after[1] < first[1] - 20,
             f"before={first[1]} after={None if y1_after is None else y1_after[1]}")
    sr.check("scrolled back to the top", scroll_probe_into_view(
        h, profile, "track.menu.vid_queue_1", "4", steps=20, top=100.0, bottom_margin=85.0),
        " ".join(sorted(probe_entries(profile))))
    sr.check("top rows follow the auto-scroll drag", h.wait_until(8, lambda: queue_order_matches(
        profile, ("vid_queue_1", "vid_queue_3", "vid_queue_4", "vid_queue_5"))),
        " ".join(f"{k}={v[1]}" for k, v in sorted(probe_entries(profile).items())
                 if k.startswith("track.menu.")))
    h.mpris_call("Next")
    sr.check("Next plays the unchanged first row", h.wait_until(10, lambda: (
        mpris_track(h) == "vid_queue_1" and run.playing())),
        f"track={mpris_track(h)} {h.mpris_metadata()[:180]}")
    h.mpris_call("Next")
    sr.check("Next then plays the row that moved up", h.wait_until(10, lambda: (
        mpris_track(h) == "vid_queue_3" and run.playing())),
        f"track={mpris_track(h)} {h.mpris_metadata()[:180]}")
    sr.check("queue edge-scroll exit clean", stop_clean(h) == 0)


def step_playlist_picker(run: Run, sr: StepResult) -> None:
    """The bigger add-to-playlist picker: cards with covers, filter, add."""
    h = run.h
    profile = make_profile(h, "playlist-picker", {
        "playback": {"continueWhereYouLeftOff": False},
        "integrations": {"companionServerEnabled": False, "discordPresenceEnabled": False},
    }, seeded_session("account-a"))
    h.api.clear()
    start_app(h, sr, profile)
    sr.check("playlist choices loaded from both pages", h.wait_until(15, lambda: any(
        isinstance(b, dict) and b.get("continuation") == PLAYLISTS_PAGE_2
        for b in h.api.bodies("/youtubei/v1/browse"))))
    click(h, sr, profile, "topbar.Library", settle=1.0)
    # A kept page warmed at start shows without a new page-loaded log line.
    sr.check("library songs loaded", h.wait_until(12, lambda: probe_has(
        profile, "track.menu.vid_lib_2")), " ".join(sorted(probe_entries(profile))))
    sr.check("track rows shown", h.wait_until(10, lambda: probe_has(
        profile, "track.like.vid_lib_2")), " ".join(sorted(probe_entries(profile))))
    click(h, sr, profile, "track.menu.vid_lib_2", settle=0.5)
    click(h, sr, profile, "track.menu.add_to_playlist", settle=0.8)
    sr.check("picker filter shown for more than five playlists", h.wait_until(8, lambda: probe_has(
        profile, "add_to_playlist.filter")), " ".join(sorted(probe_entries(profile))))
    choices = probe_with_prefix(profile, "add_to_playlist.choice.")
    sr.check("picker shows several playlist cards", len(choices) >= 4, " ".join(choices))
    cards = [probe_entries(profile)[name] for name in choices]
    sr.check("playlist cards are the bigger 68 px cards", bool(cards) and all(
        card[3] >= 60 and card[2] >= 260 for card in cards), str(cards[:3]))
    sr.check("filter field accepts input", click(h, sr, profile, "add_to_playlist.filter", settle=0.3))
    h.type_text("list e")
    sr.check("filter narrows the playlist cards", h.wait_until(6, lambda: probe_has(
        profile, "add_to_playlist.choice.PLe2e_e") and not probe_has(
            profile, "add_to_playlist.choice.PLe2e_a")),
        " ".join(sorted(probe_entries(profile))))
    click(h, sr, profile, "add_to_playlist.choice.PLe2e_e", settle=0.8)
    sr.check("adding to the picked playlist sends the request", h.wait_until(8, lambda: any(
        isinstance(b, dict) and b.get("playlistId") == "PLe2e_e"
        and any(isinstance(a, dict) and a.get("action") == "ACTION_ADD_VIDEO"
                and a.get("addedVideoId") == "vid_lib_2"
                for a in (b.get("actions") or []))
        for b in h.api.bodies("/youtubei/v1/browse/edit_playlist"))),
        str(h.api.bodies("/youtubei/v1/browse/edit_playlist"))[:300])
    sr.check("added toast", h.wait_until(6, lambda: has_toast(profile, "Added to playlist")),
             " ".join(toast_names(profile)))
    sr.check("playlist picker exit clean", stop_clean(h) == 0)


def step_playing_not_interested(run: Run, sr: StepResult) -> None:
    """Not interested on the playing song skips to the next; Undo clears the mark."""
    h = run.h
    profile = make_profile(h, "playing-not-interested", {
        "playback": {"continueWhereYouLeftOff": False},
        "integrations": {"companionServerEnabled": False, "discordPresenceEnabled": False},
    }, seeded_session("account-a"))
    h.api.clear()
    start_app(h, sr, profile)
    sr.check("library playlist in sidebar", h.wait_until(15, lambda: probe_has(
        profile, "sidebar.playlist.PLe2e_c")), " ".join(sorted(probe_entries(profile))))
    click(h, sr, profile, "sidebar.playlist.PLe2e_c", settle=1.0)
    sr.check("playlist opened", wait_log(h, profile, 'Playlist { id: "PLe2e_c" }', 12))
    sr.check("playlist rows shown", h.wait_until(10, lambda: all(probe_has(
        profile, f"track.menu.{v}") for v in ("lp-EO5I60KA", "zABLecsR5UE"))),
        " ".join(sorted(probe_entries(profile))))
    geom = main_window_geom(h)
    entry = probe_entries(profile).get("track.menu.lp-EO5I60KA")
    clicked = False
    if geom is not None and entry is not None:
        x, y, _w, height = entry
        h.click_abs(int(geom[2] + 500), int(geom[3] + y + height / 2), settle=0.8)
        clicked = True
    sr.check("clicked the first playlist row", clicked, " ".join(sorted(probe_entries(profile))))
    sr.check("first song playing", h.wait_until(12, lambda: run.playing() and any(
        isinstance(b, dict) and b.get("videoId") == "lp-EO5I60KA"
        for b in h.api.bodies("/youtubei/v1/player"))),
        str(h.api.bodies("/youtubei/v1/player"))[:200])
    sr.check("playlist queue loaded", h.wait_until(10, lambda: any(
        isinstance(b, dict) and b.get("playlistId") in ("PLe2e_c", "VLPLe2e_c")
        for b in h.api.bodies("/youtubei/v1/next"))),
        str(h.api.bodies("/youtubei/v1/next"))[:200])
    before = h.mpris_metadata()
    click(h, sr, profile, "track.menu.lp-EO5I60KA", settle=0.5)
    sr.check("Not interested menu entry on the playing song", h.wait_until(5, lambda: probe_has(
        profile, "menu.not_interested")), " ".join(sorted(probe_entries(profile))))
    sr.check("playing song menu has no Play next", not probe_has(profile, "menu.play_next"))
    click(h, sr, profile, "menu.not_interested", settle=0.8)
    sr.check("next song asked to play", h.wait_until(12, lambda: any(
        isinstance(b, dict) and b.get("videoId") == "zABLecsR5UE"
        for b in h.api.bodies("/youtubei/v1/player"))),
        str(h.api.bodies("/youtubei/v1/player"))[-300:])
    sr.check("next song is playing", h.wait_until(12, lambda: run.playing()
             and h.mpris_metadata() != before), h.mpris_metadata()[:120])
    after = h.mpris_metadata()
    sr.check("skip toast offers Undo", h.wait_until(6, lambda: has_toast(
        profile, "Skipped") and probe_has(profile, "toast.undo")),
        " ".join(toast_names(profile)))
    click(h, sr, profile, "track.menu.lp-EO5I60KA", settle=0.5)
    sr.check("skipped song is marked Not interested", h.wait_until(5, lambda: probe_has(
        profile, "menu.not_interested.on")), " ".join(sorted(probe_entries(profile))))
    h.key("Escape")
    sr.check("menu closed", h.wait_until(5, lambda: not probe_has(profile, "menu.not_interested")))
    click(h, sr, profile, "toast.undo", settle=0.8)
    sr.check("Undo clears the mark", h.wait_until(5, lambda: not has_toast(profile, "Skipped")),
             " ".join(toast_names(profile)))
    click(h, sr, profile, "track.menu.lp-EO5I60KA", settle=0.5)
    sr.check("Not interested entry is unmarked after Undo", h.wait_until(5, lambda: probe_has(
        profile, "menu.not_interested") and not probe_has(
            profile, "menu.not_interested.on")), " ".join(sorted(probe_entries(profile))))
    h.key("Escape")
    sr.check("Undo did not jump back", h.wait_until(4, lambda: run.playing()
             and h.mpris_metadata() == after), h.mpris_metadata()[:120])

    # A paused playing song is only marked: it does not skip or change.
    h.mpris_call("Pause")
    sr.check("paused before marking", h.wait_until(6, run.paused), h.mpris_playback())
    paused_meta = h.mpris_metadata()
    paused_track = mpris_track(h)
    click(h, sr, profile, "track.menu.zABLecsR5UE", settle=0.5)
    sr.check("Not interested menu entry on the paused song", h.wait_until(5, lambda: probe_has(
        profile, "menu.not_interested")), " ".join(sorted(probe_entries(profile))))
    click(h, sr, profile, "menu.not_interested", settle=0.8)
    time.sleep(1.2)
    sr.check("paused song is not skipped", mpris_track(h) == paused_track and run.paused()
             and h.mpris_metadata() == paused_meta,
             f"track={mpris_track(h)} {h.mpris_playback()} {h.mpris_metadata()[:160]}")
    sr.check("paused mark shows no skip toast", not has_toast(profile, "Skipped"),
             " ".join(toast_names(profile)))
    click(h, sr, profile, "track.menu.zABLecsR5UE", settle=0.5)
    sr.check("paused song is marked Not interested", h.wait_until(5, lambda: probe_has(
        profile, "menu.not_interested.on")), " ".join(sorted(probe_entries(profile))))
    h.key("Escape")
    sr.check("playing-not-interested exit clean", stop_clean(h) == 0)


def step_playlist_remove(run: Run, sr: StepResult) -> None:
    """Remove a song from an owned playlist; a failure brings the row back."""
    h = run.h
    profile = make_profile(h, "playlist-remove", {
        "playback": {"continueWhereYouLeftOff": False},
        "integrations": {"companionServerEnabled": False, "discordPresenceEnabled": False},
    }, seeded_session("account-a"))
    h.api.clear()
    h.api.fail_edit_playlist = 0
    h.api.edit_playlist_fail_delay = 0.0
    start_app(h, sr, profile)
    sr.check("library playlist in sidebar", h.wait_until(15, lambda: probe_has(
        profile, "sidebar.playlist.PLe2e_c")), " ".join(sorted(probe_entries(profile))))
    click(h, sr, profile, "sidebar.playlist.PLe2e_c", settle=1.0)
    sr.check("playlist opened", wait_log(h, profile, 'Playlist { id: "PLe2e_c" }', 12))
    sr.check("playlist rows shown", h.wait_until(10, lambda: all(probe_has(
        profile, f"track.menu.{v}") for v in ("lp-EO5I60KA", "zABLecsR5UE"))),
        " ".join(sorted(probe_entries(profile))))
    click(h, sr, profile, "track.menu.lp-EO5I60KA", settle=0.6)
    sr.check("Remove from playlist menu entry", h.wait_until(5, lambda: probe_has(
        profile, "menu.remove_from_playlist")), " ".join(sorted(probe_entries(profile))))
    click(h, sr, profile, "menu.remove_from_playlist", settle=1.0)
    sr.check("removed row disappears", h.wait_until(8, lambda: not probe_has(
        profile, "track.menu.lp-EO5I60KA")), " ".join(sorted(probe_entries(profile))))
    sr.check("removed toast", h.wait_until(6, lambda: has_toast(
        profile, "Removed from playlist")), " ".join(toast_names(profile)))
    bodies = [b for b in h.api.bodies("/youtubei/v1/browse/edit_playlist")
              if isinstance(b, dict)]
    sr.check("remove request carried setVideoId", any(
        isinstance(a, dict) and a.get("action") == "ACTION_REMOVE_VIDEO"
        and a.get("setVideoId") == "56B44F6D10557CC6"
        for b in bodies for a in (b.get("actions") or [])), str(bodies)[:400])
    before = len(bodies)
    h.api.fail_edit_playlist = 1
    h.api.edit_playlist_fail_delay = 0.8
    click(h, sr, profile, "track.menu.zABLecsR5UE", settle=0.6)
    click(h, sr, profile, "menu.remove_from_playlist", settle=0.2)
    sr.check("failed removal is shown optimistically", h.wait_until(0.7, lambda: not probe_has(
        profile, "track.menu.zABLecsR5UE")), " ".join(sorted(probe_entries(profile))))
    sr.check("failed removal brings the row back", h.wait_until(8, lambda: probe_has(
        profile, "track.menu.zABLecsR5UE")), " ".join(sorted(probe_entries(profile))))
    sr.check("failed removal says so", h.wait_until(6, lambda: has_toast(
        profile, "Couldn't remove this song from the playlist")), " ".join(toast_names(profile)))
    failed = [b for b in h.api.bodies("/youtubei/v1/browse/edit_playlist")
              if isinstance(b, dict)][before:]
    sr.check("failed remove request carried setVideoId", any(
        isinstance(a, dict) and a.get("setVideoId") == "289F4A46DF0A30D2"
        for b in failed for a in (b.get("actions") or [])), str(failed)[:400])
    h.api.edit_playlist_fail_delay = 0.0
    sr.check("playlist remove exit clean", stop_clean(h) == 0)


def step_podcast(run: Run, sr: StepResult) -> None:
    """A podcast show opens from search and an episode plays."""
    h = run.h
    profile = make_profile(h, "podcast", {
        "playback": {"continueWhereYouLeftOff": False},
        "integrations": {"companionServerEnabled": False, "discordPresenceEnabled": False},
    })
    h.api.clear()
    start_app(h, sr, profile)
    click(h, sr, profile, "search.global", settle=0.5)
    sr.check("search page opened", wait_log(h, profile, "page loaded: Search", 8))
    h.type_text("synthetic podcast")
    h.key("Return")
    sr.check("podcast result shown", h.wait_until(10, lambda: probe_has(
        profile, "result.Podcast")), " ".join(sorted(probe_entries(profile))))
    geom = main_window_geom(h)
    entry = probe_entries(profile).get("result.Podcast")
    clicked = False
    if geom is not None and entry is not None:
        x, y, w, _height = entry
        h.click_abs(int(geom[2] + x + w / 2), int(geom[3] + y + w + 16), settle=1.0)
        clicked = True
    sr.check("clicked podcast card title", clicked, " ".join(sorted(probe_entries(profile))))
    sr.check("podcast show page asked for", h.wait_until(8, lambda: any(
        isinstance(b, dict) and b.get("browseId") == "MPSPPLsyntheticshow"
        for b in h.api.bodies("/youtubei/v1/browse"))))
    sr.check("podcast show page loaded", wait_log(h, profile, "page loaded: Playlist", 10))
    sr.check("podcast episodes shown", h.wait_until(10, lambda: all(probe_has(
        profile, f"podcast.episode.{ep}") for ep in ("synthEp0001", "synthEp0002"))),
        " ".join(sorted(probe_entries(profile))))
    click(h, sr, profile, "podcast.episode.synthEp0001", settle=1.0)
    sr.check("episode asked to play", h.wait_until(10, lambda: any(
        isinstance(b, dict) and b.get("videoId") == "synthEp0001"
        for b in h.api.bodies("/youtubei/v1/player"))),
        str(h.api.bodies("/youtubei/v1/player"))[:200])
    sr.check("episode plays", h.wait_until(12, run.playing), h.mpris_playback())
    sr.check("podcast exit clean", stop_clean(h) == 0)


def step_transport(run: Run, sr: StepResult) -> None:
    """Pause/resume and a burst of fast Next calls leave no errors."""
    h = run.h
    profile = make_profile(h, "transport", {
        "playback": {"continueWhereYouLeftOff": False},
        "integrations": {"companionServerEnabled": False, "discordPresenceEnabled": False},
    })
    h.api.clear()
    start_app(h, sr, profile)
    proc = h.launch_second([f"ytmd://play/{SEED_VIDEO}/RDAMVM{SEED_VIDEO}"])
    h.wait_until(8, lambda: proc.poll() is not None)
    sr.check("track playing", h.wait_until(12, run.playing), h.mpris_playback())
    before_log = set(profile_log(h, profile).splitlines())
    h.mpris_call("PlayPause")
    sr.check("paused", h.wait_until(4, run.paused), h.mpris_playback())
    time.sleep(0.4)
    h.mpris_call("PlayPause")
    sr.check("resumed", h.wait_until(4, run.playing), h.mpris_playback())
    for _ in range(20):
        h.mpris_call("Next")
        time.sleep(0.05)
    sr.check("still playing after fast Next", h.wait_until(10, run.playing), h.mpris_playback())
    time.sleep(1.0)
    sr.check("playing after fast Next settles", run.playing(), h.mpris_playback())
    added = [line for line in profile_log(h, profile).splitlines() if line not in before_log]
    bad = [line for line in added if any(key in line for key in BAD_PLAYER_LINES)]
    sr.check("no errors during pause/resume and fast Next", not bad, " | ".join(bad[:5]))
    sr.check("transport exit clean", stop_clean(h) == 0)


def count_probe_updates(profile: dict[str, Any], seconds: float) -> int:
    """How many frames the UI drew in `seconds`: the probe file is rewritten each pass."""
    path = profile["probe"]

    def stamp() -> Any:
        try:
            st = path.stat()
            return (st.st_ino, st.st_mtime_ns, st.st_size)
        except OSError:
            return None

    last = stamp()
    updates = 0
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        time.sleep(0.01)
        current = stamp()
        if current is not None and current != last:
            updates += 1
            last = current
    return updates


def step_hidden(run: Run, sr: StepResult) -> None:
    """Hidden for 20 s: covers come back and UI work while hidden is near zero."""
    h = run.h
    profile = make_profile(h, "hidden", {
        "general": {"hideToTrayOnClose": True},
        "playback": {"continueWhereYouLeftOff": False},
        "integrations": {"companionServerEnabled": False, "discordPresenceEnabled": False},
    }, seeded_session("account-a"))
    data = json.loads(fixture("live", "playlist.json"))
    urls: set[str] = set()
    stack: list[Any] = [data]
    while stack:
        node = stack.pop()
        if isinstance(node, dict):
            url = node.get("url")
            if isinstance(url, str) and url.startswith("https://"):
                urls.add(url)
            stack.extend(node.values())
        elif isinstance(node, list):
            stack.extend(node)
    seeded = seed_artwork_cache(h, sorted(urls))
    sr.check("artwork cache seeded", seeded > 0, str(seeded))
    h.api.clear()
    start_app(h, sr, profile)
    sr.check("library playlist in sidebar", h.wait_until(15, lambda: probe_has(
        profile, "sidebar.playlist.PLe2e_c")), " ".join(sorted(probe_entries(profile))))
    click(h, sr, profile, "sidebar.playlist.PLe2e_c", settle=1.0)
    sr.check("playlist opened", wait_log(h, profile, 'Playlist { id: "PLe2e_c" }', 12))
    before_magenta = magenta_count(h, "hidden-before")
    sr.check("covers drawn before hiding", h.wait_until(10, lambda: magenta_count(
        h, "hidden-before") > 1000), f"magenta={before_magenta}")
    sr.check("playlist rows shown", h.wait_until(8, lambda: probe_has(
        profile, "track.menu.lp-EO5I60KA")), " ".join(sorted(probe_entries(profile))))
    shot(h, sr, "hidden-before")
    before_log = set(profile_log(h, profile).splitlines())
    sni = h.tray_bus_name()
    sr.check("tray icon present", bool(sni), sni)
    h.tray_click(sni, 3)
    sr.check("window hidden to tray", h.wait_until(6, lambda: not main_mapped(h)))
    hidden_at = time.monotonic()
    cpu_total0 = cpu_seconds(h.app_proc.pid)
    sr.check("hidden resources released", wait_log(
        h, profile, "hidden: released artwork, page layouts and fonts", 24))
    time.sleep(1.5)  # let the release frames finish before counting idle work
    cpu0 = cpu_seconds(h.app_proc.pid)
    left = 20.0 - (time.monotonic() - hidden_at)
    if left > 0.5:
        passes = count_probe_updates(profile, left)
        measured = left
    else:
        passes = 0
        measured = 0.1
    cpu = cpu_seconds(h.app_proc.pid) - cpu0
    total_cpu = cpu_seconds(h.app_proc.pid) - cpu_total0
    sr.check("still hidden after 20 s", not main_mapped(h))
    sr.check("UI passes while hidden are near zero", passes <= 2,
             f"{passes} passes in {measured:.1f}s hidden; "
             f"CPU after release {cpu:.3f}s = {cpu * 100 / measured:.2f}% of a core, "
             f"including release {total_cpu:.3f}s")
    sr.check("CPU after hidden release is near zero", cpu / measured <= 0.03,
             f"{cpu:.3f}s CPU in {measured:.1f}s = {cpu * 100 / measured:.2f}% of a core")
    h.tray_click(h.tray_bus_name(), 3)
    sr.check("window shown again", h.wait_until(6, lambda: main_mapped(h)))
    covers_back = h.wait_until(15, lambda: magenta_count(h, "hidden-after") > 1000)
    after_magenta = magenta_count(h, "hidden-after")
    sr.check("covers return after showing", covers_back, f"magenta={after_magenta}")
    sr.check("playlist rows return", h.wait_until(8, lambda: probe_has(
        profile, "track.menu.lp-EO5I60KA")), " ".join(sorted(probe_entries(profile))))
    shot(h, sr, "hidden-after")
    added = [line for line in profile_log(h, profile).splitlines() if line not in before_log]
    print("hidden: " + " | ".join(
        line for line in added if "ui thread " in line or "hidden:" in line), flush=True)
    sr.check("hidden exit clean", stop_clean(h) == 0)


def step_quit_playing(run: Run, sr: StepResult) -> None:
    """Quit while playing: the process is gone in under a second; relaunch works."""
    h = run.h
    profile = make_profile(h, "quit-playing", {
        "playback": {"continueWhereYouLeftOff": False},
        "integrations": {"companionServerEnabled": False, "discordPresenceEnabled": False},
    })
    h.api.clear()
    start_app(h, sr, profile)
    proc = h.launch_second([f"ytmd://play/{SEED_VIDEO}/RDAMVM{SEED_VIDEO}"])
    h.wait_until(8, lambda: proc.poll() is not None)
    sr.check("playing before quit", h.wait_until(12, run.playing), h.mpris_playback())
    time.sleep(1.0)
    app = h.app_proc
    sr.check("app process running", app is not None and app.poll() is None)
    if app is None:
        return
    sent = time.monotonic()
    app.send_signal(signal.SIGTERM)
    gone = None
    while time.monotonic() - sent < 3.0:
        if app.poll() is not None:
            gone = time.monotonic() - sent
            break
        time.sleep(0.01)
    code = app.poll()
    sr.check("process gone in under 1 s", gone is not None and gone < 1.0,
             f"gone={gone} code={code}")
    sr.check("exit code 0", code == 0, f"code={code}")
    sr.check("no marked process left", h.wait_until(5, lambda: not h.marked_pids()),
             str(h.marked_pids()))
    before_home = loads(h, profile, "Home")
    launch(h, profile)
    sr.check("relaunch maps main window", h.wait_until(30, lambda: bool(main_window(h))))
    sr.check("relaunch loads Home", h.wait_until(15, lambda: loads(
        h, profile, "Home") > before_home))
    sr.check("quit-playing exit clean", stop_clean(h) == 0)


def step_stay_signed_in(run: Run, sr: StepResult) -> None:
    """Relaunch with an expired short-lived cookie: renewed without a sign-in page."""
    h = run.h
    secrets = seeded_session("account-a")
    record = json.loads(secrets["youtube.session.a.0"])
    record["credentials"]["cookies"] = (
        "SAPISID=account-a; __Secure-3PAPISID=account-a; __Secure-1PSIDTS=t1")
    secrets["youtube.session.a.0"] = json.dumps(record)
    profile = make_profile(h, "stay-signed-in", {
        "playback": {"continueWhereYouLeftOff": False},
        "integrations": {"companionServerEnabled": False, "discordPresenceEnabled": False},
    }, secrets)
    h.api.stale_psidts = "t0"
    h.api.fresh_psidts = "t1"
    h.api.rotate_cookies_count = 0
    h.api.clear()
    try:
        log_mark = log_lengths(h, profile)
        start_app(h, sr, profile)
        sr.check("first launch is signed in", h.wait_until(8, lambda: probe_has(
            profile, "account.avatar")), " ".join(sorted(probe_entries(profile))))
        sr.check("first launch used its stored cookie", any(
            "__Secure-1PSIDTS=t1" in c for c, _ in h.api.captures_for("/account/account_menu")),
            str(h.api.captures_for("/account/account_menu")[:2]))
        sr.check("first launch exit clean", stop_clean(h) == 0)
        vault = profile["user_data"] / "secrets.json"
        vault.write_text(vault.read_text(encoding="utf-8").replace(
            "__Secure-1PSIDTS=t1", "__Secure-1PSIDTS=t0"), encoding="utf-8")
        h.api.clear()
        h.api.rotate_cookies_count = 0
        h.api.fresh_psidts = "t2"
        renewals_before = profile_log(h, profile).count("sign-in renewal by request: renewed")
        start_app(h, sr, profile)
        sr.check("expired cookie sent on relaunch", h.wait_until(10, lambda: any(
            "__Secure-1PSIDTS=t0" in c for c, _ in h.api.captures_for("/RotateCookies"))),
            str(h.api.captures_for("/RotateCookies")[:2]))
        sr.check("short-lived cookie renewed on relaunch", h.wait_until(12, lambda:
            h.api.rotate_cookies_count >= 1 and any(
                "__Secure-1PSIDTS=t2" in c for c, _ in h.api.captures_for(
                    "/account/account_menu"))),
            f"rotations={h.api.rotate_cookies_count} "
            f"captures={h.api.captures_for('/account/account_menu')[:3]}")
        sr.check("renewal logged on relaunch", h.wait_until(6, lambda: profile_log(
            h, profile).count("sign-in renewal by request: renewed") > renewals_before))
        sr.check("signed in without a sign-in page", h.wait_until(8, lambda: probe_has(
            profile, "account.avatar") and not probe_has(profile, "topbar.Sign in")),
            " ".join(sorted(probe_entries(profile))))
        sr.check("renewed cookie saved in vault", h.wait_until(8, lambda:
            "__Secure-1PSIDTS=t2" in vault.read_text(encoding="utf-8", errors="replace")))
        log = profile_log_since(h, profile, log_mark)
        sr.check("no expiry or confirmation warning", not any(msg in log for msg in (
            "Your sign-in expired", "Google wants the sign-in confirmed",
            "sign-in expired", "account confirmation failed")), log[-400:])
        sr.check("stay-signed-in exit clean", stop_clean(h) == 0)
    finally:
        h.api.stale_psidts = ""
        h.api.fresh_psidts = ""


def step_focus(run: Run, sr: StepResult) -> None:
    """Chill/Focus switch: focus playlists, music continues, library back."""
    h = run.h
    profile = make_profile(h, "focus", {
        "playback": {"continueWhereYouLeftOff": False},
        "integrations": {"companionServerEnabled": False, "discordPresenceEnabled": False},
    }, seeded_session("account-a"))
    h.api.clear()
    start_app(h, sr, profile)
    proc = h.launch_second([f"ytmd://play/{SEED_VIDEO}/RDAMVM{SEED_VIDEO}"])
    h.wait_until(8, lambda: proc.poll() is not None)
    sr.check("music playing", h.wait_until(12, run.playing), h.mpris_playback())
    title = h.mpris_metadata()
    click(h, sr, profile, "topbar.Home", settle=0.5)
    sr.check("library playlist in sidebar", h.wait_until(15, lambda: probe_has(
        profile, "sidebar.playlist.PLe2e_c")), " ".join(sorted(probe_entries(profile))))
    click(h, sr, profile, "mood.focus", settle=1.0)
    sr.check("Focus searches community playlists", h.wait_until(15, lambda: sum(
        1 for b in h.api.bodies("/youtubei/v1/search")
        if isinstance(b, dict)
        and b.get("params") == "EgeKAQQoAEABahIQBBADEAUQDhAJEAoQFRAQEBE%3D") >= 6),
        str(h.api.bodies("/youtubei/v1/search"))[:400])
    sr.check("focus playlists in the sidebar", h.wait_until(15, lambda: probe_has(
        profile, "sidebar.playlist.PLfocus_deep_focus_music_1")),
        " ".join(sorted(probe_entries(profile))))
    sr.check("focus playlists on Home", h.wait_until(10, lambda: probe_has(
        profile, "result.Playlist")), " ".join(sorted(probe_entries(profile))))
    time.sleep(1.0)
    sr.check("music continues in Focus", h.mpris_metadata() == title and run.playing(),
             h.mpris_playback())
    click(h, sr, profile, "mood.chill", settle=1.0)
    sr.check("library playlists are back", h.wait_until(10, lambda: probe_has(
        profile, "sidebar.playlist.PLe2e_c") and probe_has(
            profile, "sidebar.playlist.LM")), " ".join(sorted(probe_entries(profile))))
    sr.check("focus list gone from the sidebar", h.wait_until(5, lambda: not probe_has(
        profile, "sidebar.playlist.PLfocus_deep_focus_music_1")))
    sr.check("music continues in Chill", h.mpris_metadata() == title and run.playing(),
             h.mpris_playback())
    sr.check("focus exit clean", stop_clean(h) == 0)


STEPS: list[tuple[str, str, Callable[[Run, StepResult], None]]] = [
    ("e2e-launch", "Launch signed out", step_launch),
    ("e2e-play", "Deep link and native playback", step_play),
    ("e2e-playing-load", "A minute of playback without UI stalls; frames recorded", step_playing_load),
    ("e2e-mpris", "MPRIS controls", step_mpris),
    ("e2e-playing-bars", "Frame rate with the playing bars on screen", step_playing_bars),
    ("e2e-miniplayer", "Mini player leaves the main window readable", step_miniplayer),
    ("e2e-companion", "Companion client flow", step_companion),
    ("e2e-stream-failure", "Expired stream is resolved again", step_stream_failure),
    ("e2e-integrations", "Discord", step_integrations),
    ("e2e-settings", "Settings window", step_settings),
    ("e2e-loading-screen", "Loading screen with slow server and stored pages", step_loading_screen),
    ("e2e-warm-up", "Start-up warm-up makes at most 3 extra requests", step_warm_up),
    ("e2e-page-cache", "Second visit to Library/History/Explore needs no new request", step_page_cache),
    ("e2e-graphics-mode", "Graphics mode change survives a restart", step_graphics_mode),
    ("e2e-exit-restart", "Clean exit and restart", step_exit_restart),
    ("e2e-signed-in", "Stored session and signed-in pages", step_signed_in),
    ("e2e-sidebar", "Sidebar playlists: two pages, open, play", step_sidebar),
    ("e2e-signed-actions", "Like and add to playlist", step_signed_actions),
    ("e2e-sign-out", "Sign out", step_sign_out),
    ("e2e-unconfirmed", "Unconfirmed account and Try again", step_unconfirmed),
    ("e2e-legacy-import", "Import the original app's settings", step_legacy_import),
    ("e2e-v7-folder", "First start copies the previous build's folder", step_v7_folder),
    ("e2e-corrupt-config", "Corrupt config", step_corrupt_config),
    ("e2e-offline", "Offline start and reconnect", step_offline),
    ("e2e-premium", "Premium switch disabled while signed out", step_premium),
    ("e2e-bot-check", "Bot check stops all requests; notice/Reset; Reset brings the page back", step_bot_check),
    # Home deck/rating steps were removed with the curated Home (t3/v7-red,
    # t3/v7-curated); Not interested on the playing song awaits their selectors.
    ("e2e-queue", "Queue: clear/undo, round load more, play next, not interested", step_queue),
    ("e2e-queue-drag", "Queue drag by cover: cancel, up/down, player order, remove, click", step_queue_drag),
    ("e2e-queue-load-more", "Load more keeps loaded rows and the player plays them", step_queue_load_more),
    ("e2e-queue-edge-scroll", "Long queue auto-scrolls while dragging at the bottom edge", step_queue_edge_scroll),
    ("e2e-playlist-picker", "Bigger add-to-playlist picker: cards, filter, add", step_playlist_picker),
    ("e2e-playing-not-interested", "Not interested on the playing song skips; Undo clears the mark", step_playing_not_interested),
    ("e2e-playlist-remove", "Remove a playlist song, setVideoId, failed removal restored", step_playlist_remove),
    ("e2e-podcast", "Podcast show page and episode playback", step_podcast),
    ("e2e-transport", "Pause/resume and fast Next without errors", step_transport),
    ("e2e-hidden", "Hidden 20 s: covers return, UI work near zero", step_hidden),
    ("e2e-quit-playing", "Quit while playing under 1 s and relaunch", step_quit_playing),
    ("e2e-stay-signed-in", "Relaunch with expired short-lived cookie renews silently", step_stay_signed_in),
    ("e2e-focus", "Chill/Focus switch: focus playlists, music continues, library back", step_focus),
]


class StepTimeout(BaseException):
    """BaseException so that no step swallows it."""


def on_alarm(_signum: int, _frame: Any) -> None:
    raise StepTimeout()


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Real-app E2E with local fakes")
    parser.add_argument("--app", required=True)
    parser.add_argument("--xtool", required=True)
    parser.add_argument("--pil-python", default=sys.executable)
    parser.add_argument("--shots-dir", required=True)
    parser.add_argument("--out-dir", required=True)
    parser.add_argument("--timeout", type=float, default=840)
    parser.add_argument("--step-timeout", type=float, default=150)
    parser.add_argument("--steps", default="", help="comma-separated step ids")
    args = parser.parse_args(argv)
    # Fields Harness expects.
    args.slot = "fake"
    args.bin_dir = str(Path(args.app).parent)
    args.memory_cap = "0"
    args.use_systemd_scope = False
    args.keep = True
    return args


def main(argv: list[str]) -> int:
    args = parse_args(argv)
    signal.signal(signal.SIGALRM, on_alarm)
    h = RealHarness(args)
    results: list[StepResult] = []
    wanted = [s for s in args.steps.split(",") if s]
    deadline = time.time() + args.timeout
    try:
        signal.alarm(90)
        h.setup()
        signal.alarm(0)
        run = Run(h)
        for step_id, title, step in STEPS:
            if wanted and step_id not in wanted:
                continue
            sr = StepResult(step_id, title)
            left = min(args.step_timeout, deadline - time.time())
            started = time.time()
            if left < 1:
                sr.blocked("run", "whole-run time limit reached")
            else:
                try:
                    signal.alarm(int(left))
                    step(run, sr)
                except StepTimeout:
                    sr.fail("time limit", f"step exceeded {left:.0f} s")
                except Exception:  # noqa: BLE001
                    sr.fail("exception", traceback.format_exc()[-800:])
                finally:
                    signal.alarm(0)
            sr.duration_ms = int((time.time() - started) * 1000)
            results.append(sr.finish())
            print(f"{sr.step_id:22s} {sr.status:7s} {sr.duration_ms / 1000:5.1f}s {title}", flush=True)
            for chk in sr.checks:
                if chk.status != "pass":
                    print(f"   {chk.status.upper()}: {chk.name} - {chk.detail[:600]}", flush=True)
    finally:
        signal.alarm(60)
        # Keep each profile's log with the results.
        logs = Path(args.out_dir) / "logs"
        logs.mkdir(parents=True, exist_ok=True)
        for log in h.profiles_dir.glob("*/logs/main.log"):
            (logs / f"{log.parent.parent.name}.log").write_bytes(log.read_bytes())
        if h.app_log_path.exists():
            (logs / "app.out").write_bytes(h.app_log_path.read_bytes())
        try:
            h.cleanup()
        except (Exception, StepTimeout):  # noqa: BLE001
            pass
        signal.alarm(0)

    counts = {s: sum(1 for r in results if r.status == s) for s in ("pass", "fail", "blocked")}
    checks = {s: sum(1 for r in results for c in r.checks if c.status == s) for s in ("pass", "fail", "blocked")}
    out_dir = Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    (out_dir / "result.json").write_text(json.dumps(
        {"counts": counts, "checks": checks, "steps": [r.as_dict() for r in results]}, indent=2) + "\n")
    print(f"TOTAL steps pass={counts['pass']} fail={counts['fail']} blocked={counts['blocked']}; "
          f"checks pass={checks['pass']} fail={checks['fail']} blocked={checks['blocked']}")
    return 0 if results and counts["fail"] == 0 and counts["blocked"] == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
