#!/usr/bin/env python3
"""Signed-in Premium playback against local fakes: the "song stops after a
minute" bug must not happen.

The fake behaves as the service did: the ordinary (signed-out) route's media is
refused past the first MiB, also on fresh addresses, and the signed-in Premium
reply (itags 774 and 141) serves every range. Every step asserts that not one
ordinary player or media request was made. Loopback only, synthetic audio and a
synthetic stored session; run it without a network (see README.md).
"""
from __future__ import annotations

import json
import re
import subprocess
import sys
import tempfile
import time
import urllib.parse
from pathlib import Path
from typing import Any, Optional

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import real_app  # noqa: E402
from harness import StepResult  # noqa: E402
from real_app import RealHarness, Run  # noqa: E402

SECONDS = 60
MIB_LAST = 1024 * 1024 - 1
PLAYER_ID = "0f1e2d3c"
SCRIPT = (real_app.REPO / "crates" / "ytm-native-audio" / "tests" / "fixtures" / "player_iife.js")


def noise(suffix: str, codec: list[str]) -> bytes:
    """A constant-rate noise file, so that its size is well past one MiB."""
    with tempfile.TemporaryDirectory() as folder:
        out = Path(folder) / f"noise.{suffix}"
        subprocess.run(
            ["ffmpeg", "-loglevel", "error", "-f", "lavfi", "-i",
             f"anoisesrc=sample_rate=48000:duration={SECONDS}:amplitude=0.1:seed=7",
             "-ac", "2", *codec, str(out)],
            check=True, timeout=60)
        return out.read_bytes()


class PremiumFake(real_app.FakeApiServer):
    def __init__(self) -> None:
        super().__init__()
        self.opus = b""
        self.aac = b""
        self.account_fail = False
        self.refuse_premium_after: Optional[int] = None
        self.premium_players: list[str] = []
        self.ordinary_players: list[str] = []
        # (client, video, first byte, last byte, status)
        self.ranges: list[tuple[str, str, int, int, int]] = []

    def start(self, port: int = 0) -> None:
        self.opus = noise("webm", ["-c:a", "libopus", "-b:a", "192k", "-vbr", "off"])
        self.aac = noise("m4a", ["-c:a", "aac", "-b:a", "192k", "-movflags", "+faststart"])
        for data in (self.opus, self.aac):
            if len(data) <= MIB_LAST + 1:
                raise RuntimeError(f"test audio is only {len(data)} bytes")
        super().start(port)

    def route_get(self, path: str) -> Optional[tuple[bytes, str]]:
        if path == "/iframe_api":
            text = f'var u="https://www.youtube.com/s/player/{PLAYER_ID}/www-widgetapi.js";'
            return text.encode(), "text/javascript"
        if path.startswith(f"/s/player/{PLAYER_ID}/"):
            return SCRIPT.read_bytes(), "text/javascript"
        return None

    def route(self, path: str, body: Any, cookie: str = "") -> tuple[int, bytes]:
        endpoint = path.removeprefix("/youtubei/v1/")
        if endpoint == "account/account_menu" and self.account_fail:
            return 500, b"{}"
        if endpoint != "player" or not isinstance(body, dict):
            return super().route(path, body, cookie)
        video = str(body.get("videoId") or "")
        client = str(((body.get("context") or {}).get("client") or {}).get("clientName") or "")
        premium = client == "WEB_REMIX" and "SAPISID=" in cookie
        with self.lock:
            (self.premium_players if premium else self.ordinary_players).append(video)

        def audio(itag: int, mime: str, ext: str, data: bytes) -> dict[str, Any]:
            source = "premium" if premium else "ordinary"
            return {
                "itag": itag, "mimeType": mime,
                "url": f"{self.base_url()}/media.{ext}?video={video}&from={source}&itag={itag}",
                "contentLength": str(len(data)), "approxDurationMs": str(SECONDS * 1000),
                "bitrate": 192000, "averageBitrate": 192000,
                "audioSampleRate": "48000", "audioChannels": 2,
            }

        opus = 'audio/webm; codecs="opus"'
        formats = [audio(774, opus, "webm", self.opus),
                   audio(141, 'audio/mp4; codecs="mp4a.40.2"', "m4a", self.aac)
                   ] if premium else [audio(251, opus, "webm", self.opus)]
        return 200, json.dumps({
            "responseContext": {"visitorData": "test-visitor"},
            "playabilityStatus": {"status": "OK"},
            "videoDetails": {"videoId": video, "lengthSeconds": str(SECONDS)},
            "streamingData": {"adaptiveFormats": formats},
        }).encode()

    def serve_media(self, handler: Any) -> bool:
        parts = urllib.parse.urlsplit(handler.path)
        query = urllib.parse.parse_qs(parts.query)
        source = query.get("from", ["ordinary"])[0]
        video = query.get("video", [""])[0]
        data = self.aac if parts.path.endswith(".m4a") else self.opus
        match = re.match(r"bytes=(\d+)-(\d*)", handler.headers.get("Range", ""))
        first = int(match[1]) if match else 0
        last = min(int(match[2]) if match and match[2] else len(data) - 1, len(data) - 1)
        serve_last = last
        with self.lock:
            if source == "premium":
                after = self.refuse_premium_after
                # The container reader asks for the last few bytes to learn the
                # stream length; keep that probe, and serve no real byte past
                # the fixed offset. A range that crosses the offset is cut at
                # it; a range that starts past it is refused.
                tail_probe = last >= len(data) - 4096 and last - first + 1 <= 4096
                if after is not None and not tail_probe:
                    if first > after:
                        status = 403
                    elif last > after:
                        serve_last = after
                        status = 206
                    else:
                        status = 206
                else:
                    status = 206
            else:
                status = 403 if last > MIB_LAST else (416 if first > last else 206)
            self.ranges.append((source, video, first, last, status))
        if status != 206:
            handler._send(status, b"refused", "text/plain")
            return True
        body = data[first:serve_last + 1]
        try:
            handler.send_response(206)
            handler.send_header("Content-Type", "audio/webm" if data is self.opus else "audio/mp4")
            handler.send_header("Accept-Ranges", "bytes")
            handler.send_header("Content-Range", f"bytes {first}-{serve_last}/{len(data)}")
            handler.send_header("Content-Length", str(len(body)))
            handler.end_headers()
            handler.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            pass  # a skipped song's request was dropped
        return True

    def ranges_for(self, source: str) -> list[tuple[str, str, int, int, int]]:
        with self.lock:
            return [entry for entry in self.ranges if entry[0] == source]


class Premium:
    """One signed-in profile shared by the steps; its config sets no Premium
    key, so the default is what is tested."""

    def __init__(self, run: Run) -> None:
        self.h: RealHarness = run.h
        self.run = run
        self.api: PremiumFake = run.h.api  # type: ignore[assignment]
        config = {"general": {"showNotificationOnSongChange": False},
                  "playback": {"continueWhereYouLeftOff": False}}
        self.profile = real_app.make_profile(
            self.h, "premium", config, real_app.seeded_session("account-a"))

    def position(self) -> float:
        return self.h.mpris_int("Position") / 1_000_000

    def title(self) -> str:
        found = re.search(r"'xesam:title': <'([^']*)'>", self.h.mpris_metadata())
        return found[1] if found else ""

    def log(self) -> str:
        return real_app.profile_log(self.h, self.profile)

    def failures(self) -> list[str]:
        return re.findall(r"playback failed: (\w+)", self.profile_text())

    def profile_text(self) -> str:
        try:
            return self.profile["main_log"].read_text(encoding="utf-8", errors="replace")
        except OSError:
            return ""

    def error_toasts(self) -> list[str]:
        return [name for name in real_app.probe_entries(self.profile)
                if name.startswith("toast.Error.")]

    def toast(self, part: str, seconds: float) -> bool:
        return self.h.wait_until(seconds, lambda: any(part in name for name in self.error_toasts()))

    def card(self) -> Optional[str]:
        entries = real_app.probe_entries(self.profile)
        return next((n for n in ("result.Song", "result.Video") if n in entries), None)

    def card_in_view(self) -> Optional[str]:
        for name in ("result.Song", "result.Video"):
            if real_app.probe_in_window(self.h, self.profile, name):
                return name
        return None

    def scroll_to_song(self) -> bool:
        """Scroll Home over its page header until a song card is in view.

        The curated Home puts playlist and album cards above the song shelves,
        so scroll down from the top instead of waiting for a deck probe."""
        if not self.h.wait_until(20, lambda: bool(real_app.probe_entries(self.profile))):
            return False
        geom = real_app.main_window_geom(self.h)
        if geom is None:
            return False
        width, height, gx, gy = geom
        entries = real_app.probe_entries(self.profile)
        top = entries.get("topbar.Home")
        y = int(top[1] + top[3] + 30) if top is not None else 120
        banner = entries.get("account.try_again")
        if banner is not None:
            y = max(y, int(banner[1] + banner[3] + 20))
        # Wheel in the middle of the page content: below any banner and above
        # the player bar, so the Home ScrollArea receives the wheel.
        y = min(max(y, int(height * 0.55)), height - 160)
        for _ in range(40):
            if self.card_in_view() is not None:
                return True
            self.h.xtool_run(["click", str(gx + width // 2), str(gy + y), "5"], timeout=3)
            time.sleep(0.35)
        return self.card_in_view() is not None

    def click_song(self, sr: StepResult) -> bool:
        in_view = self.scroll_to_song()
        name = self.card_in_view() if in_view else None
        ok = bool(name) and real_app.click_probe(self.h, self.profile, name or "", settle=0.2)
        if not ok:
            real_app.shot(self.h, sr, "premium-click-fail")
        return sr.check("clicked a song card outside the queue", ok,
                        " ".join(sorted(real_app.probe_entries(self.profile)))[:600])

    def click_sidebar_song(self, sr: StepResult) -> bool:
        """Start a song from a sidebar playlist while Home cannot be relied on."""
        self.h.wait_until(15, lambda: "sidebar.playlist.PLe2e_c" in real_app.probe_entries(self.profile))
        clicked = real_app.click_probe(
            self.h, self.profile, "sidebar.playlist.PLe2e_c", settle=1.0)
        opened = clicked and self.h.wait_until(12, lambda: (
            'Playlist { id: "PLe2e_c" }' in real_app.profile_log(self.h, self.profile)))
        row = real_app.probe_entries(self.profile).get("track.menu.lp-EO5I60KA")
        geom = real_app.main_window_geom(self.h)
        played = False
        if opened and row is not None and geom is not None:
            _x, y, _w, height = row
            self.h.click_abs(int(geom[2] + 500), int(geom[3] + y + height / 2), settle=0.8)
            played = True
        if not played:
            real_app.shot(self.h, sr, "premium-click-fail")
        return sr.check("clicked a song card outside the queue", played,
                        " ".join(sorted(real_app.probe_entries(self.profile)))[:600])

    def cached_home(self, sr: StepResult) -> None:
        """A start-up click needs the Home page of an earlier run."""
        if not (self.profile["user_data"] / "home-cache.json").exists():
            self.fresh(sr)
            sr.check("home cached", self.h.wait_until(
                10, lambda: (self.profile["user_data"] / "home-cache.json").exists()))
        self.h.stop_app()

    def fresh(self, sr: StepResult) -> None:
        """A new run of the app with its account verified."""
        self.h.stop_app()
        seen = len(self.api.captures_for("/account/account_menu"))
        real_app.start_app(self.h, sr, self.profile)
        sr.check("the stored session was checked", self.h.wait_until(
            15, lambda: len(self.api.captures_for("/account/account_menu")) > seen))

    def playing_premium(self, sr: StepResult, asked_before: int, seconds: float = 20) -> None:
        sr.check("the Premium player was asked",
                 self.h.wait_until(seconds, lambda: len(self.api.premium_players) > asked_before),
                 "the fake was never asked")
        sr.check("playing", self.h.wait_until(seconds, self.run.playing), self.h.mpris_playback())

    def no_ordinary(self, sr: StepResult) -> None:
        sr.check("ZERO ordinary player requests", not self.api.ordinary_players,
                 str(self.api.ordinary_players[:5]))
        sr.check("ZERO ordinary media requests", not self.api.ranges_for("ordinary"),
                 str(self.api.ranges_for("ordinary")[:5]))
        sr.check("the fake was really used",
                 bool(self.api.premium_players) and bool(self.api.ranges_for("premium")),
                 f"players={len(self.api.premium_players)} media={len(self.api.ranges_for('premium'))}")


STATE: dict[int, Premium] = {}


def state(run: Run) -> Premium:
    return STATE.setdefault(id(run), Premium(run))


def step_past_one_mib(run: Run, sr: StepResult) -> None:
    p = state(run)
    p.fresh(sr)
    asked = len(p.api.premium_players)
    if not p.click_song(sr):
        return
    p.playing_premium(sr, asked)
    title = p.title()
    sr.check("a range past the first MiB was served", p.h.wait_until(60, lambda: any(
        last > MIB_LAST and status == 206 for _s, _v, _f, last, status in p.api.ranges_for("premium"))),
        str(p.api.ranges_for("premium")[-4:]))
    reached = [0.0]

    def ended() -> bool:
        if p.title() != title or not p.run.playing():
            return True
        reached[0] = max(reached[0], p.position())
        return False

    sr.check("the song reached its end", p.h.wait_until(SECONDS + 15, ended), f"at {reached[0]:.1f} s")
    sr.check("it was heard to the end", reached[0] >= SECONDS - 6, f"last position {reached[0]:.1f} s")
    sr.check("no playback failure", not p.failures(), str(p.failures()))
    sr.check("no error toast", not p.error_toasts(), str(p.error_toasts()))
    p.no_ordinary(sr)


def step_seek(run: Run, sr: StepResult) -> None:
    p = state(run)
    p.fresh(sr)
    asked = len(p.api.premium_players)
    if not p.click_song(sr):
        return
    p.playing_premium(sr, asked)
    title = p.title()
    time.sleep(2)
    p.h.mpris_call("Seek", "18000000")
    time.sleep(1)
    requests = len(p.api.ranges_for("premium"))
    start = p.position()
    began = time.monotonic()
    for _ in range(30):
        p.h.mpris_call("Seek", "1000000")
    time.sleep(2)
    expected = start + 30 + (time.monotonic() - began)
    at = p.position()
    sr.check("held seek ends at the right place", abs(at - expected) <= 5,
             f"expected about {expected:.1f} s, at {at:.1f} s")
    sr.check("past the first MiB", at > 46, f"{at:.1f} s")
    sr.check("held seek made few media requests", len(p.api.ranges_for("premium")) - requests <= 6,
             str(p.api.ranges_for("premium")[requests:]))
    sr.check("same song, still playing", p.title() == title and p.run.playing(), p.title())
    sr.check("no playback failure", not p.failures(), str(p.failures()))
    sr.check("no error toast", not p.error_toasts(), str(p.error_toasts()))
    p.no_ordinary(sr)


def step_fast_next(run: Run, sr: StepResult) -> None:
    p = state(run)
    p.fresh(sr)
    asked = len(p.api.premium_players)
    link = "ytmd://play/vid_radio_01/RDAMVMvid_radio_01"
    p.h.launch_second([link])
    p.playing_premium(sr, asked)
    sr.check("the radio queue started", p.h.wait_until(10, lambda: p.title() == "Fake Radio 01"),
             p.title())
    time.sleep(3)
    requests = len(p.api.ranges_for("premium"))
    for _ in range(20):
        p.h.mpris_call("Next")
    sr.check("the last song of the burst plays",
             p.h.wait_until(20, lambda: p.title() == "Fake Radio 21" and p.run.playing()), p.title())
    first = p.position()
    sr.check("and its position advances", p.h.wait_until(10, lambda: p.position() > first + 1))
    loaded = {video for _s, video, _f, _l, _st in p.api.ranges_for("premium")[requests:]}
    # The one playing, the one made ready after it, and at most one in flight.
    sr.check("the skipped songs were not loaded",
             "vid_radio_21" in loaded and len(loaded) <= 3, str(sorted(loaded)))
    sr.check("no playback failure", not p.failures(), str(p.failures()))
    sr.check("no error toast", not p.error_toasts(), str(p.error_toasts()))
    p.no_ordinary(sr)


def step_click_at_once(run: Run, sr: StepResult) -> None:
    p = state(run)
    p.cached_home(sr)
    asked = len(p.api.premium_players)
    p.api.hold_account_menu("SAPISID=account-a")
    try:
        real_app.launch(p.h, p.profile)
        sr.check("main window mapped", p.h.wait_until(30, lambda: bool(real_app.main_window(p.h))))
        real_app.focus_window(p.h, real_app.names.WINDOW_TITLE)
        sr.check("the account check is still running",
                 p.api.account_menu_waiting.wait(15), "the fake was never asked")
        if not p.click_song(sr):
            return
        time.sleep(2)
        sr.check("nothing was asked before the account was known",
                 len(p.api.premium_players) == asked and not p.api.ordinary_players)
    finally:
        p.api.release_account_menu()
    p.playing_premium(sr, asked)
    sr.check("no playback failure", not p.failures(), str(p.failures()))
    p.no_ordinary(sr)


def step_check_fails(run: Run, sr: StepResult) -> None:
    p = state(run)
    p.cached_home(sr)
    asked = len(p.api.premium_players)
    p.api.account_fail = True
    pid = None
    try:
        real_app.launch(p.h, p.profile)
        sr.check("main window mapped", p.h.wait_until(30, lambda: bool(real_app.main_window(p.h))))
        real_app.focus_window(p.h, real_app.names.WINDOW_TITLE)
        pid = p.h.app_proc.pid if p.h.app_proc is not None else None
        if not p.click_sidebar_song(sr):
            return
        sr.check("says the account is still being checked",
                 p.toast("Still checking your account", 25), str(p.error_toasts()))
        sr.check("the failed check was really asked for",
                 bool(p.api.captures_for("/account/account_menu")))
    finally:
        p.api.account_fail = False
    time.sleep(11)  # the least time between checks asked for by Play
    p.h.mpris_call("Play")
    p.playing_premium(sr, asked, 30)
    sr.check("only the expected session_missing failure while checking",
             p.failures() == ["session_missing"], str(p.failures()))
    # The same app process must load the full Home sections once the account
    # check succeeds again: no restart.
    sr.check("app stayed running through recovery",
             p.h.app_proc is not None and p.h.app_proc.pid == pid and p.h.app_proc.poll() is None,
             f"pid={pid}")
    sr.check("Home opens after the account check recovers",
             real_app.click_probe(p.h, p.profile, "topbar.Home", settle=1.0))
    sr.check("full Home sections load after recovery", p.scroll_to_song(),
             " ".join(sorted(real_app.probe_entries(p.profile)))[:600])
    p.no_ordinary(sr)


def step_refused(run: Run, sr: StepResult) -> None:
    p = state(run)
    p.fresh(sr)
    served = len(p.api.ranges_for("premium"))
    asked = len(p.api.premium_players)
    # Refuse every media range past the first MiB from the start, independent
    # of when the app asks for it.
    p.api.refuse_premium_after = MIB_LAST
    try:
        if not p.click_song(sr):
            return
        sr.check("the first part was served",
                 p.h.wait_until(20, lambda: len(p.api.ranges_for("premium")) > served))
        p.playing_premium(sr, asked)
        sr.check("says the rest could not be loaded",
                 p.toast("couldn't be loaded", 60), str(p.error_toasts()))
        sr.check("the media was really refused",
                 any(status == 403 for *_rest, status in p.api.ranges_for("premium")[served:]))
        sr.check("the failure is media_refused", p.failures()[-1:] == ["media_refused"],
                 str(p.failures()))
        sr.check("paused", p.h.wait_until(5, p.run.paused), p.h.mpris_playback())
        paused_at = p.position()
        sr.check("paused where it had got to", paused_at >= 10, f"{paused_at:.1f} s")
        sr.check("no stop marker",
                 not (p.profile["user_data"] / "native-audio-STOP").exists())
        sr.check("no stop recorded", "bot-check-or-sign-in-required" not in p.profile_text())
    finally:
        p.api.refuse_premium_after = None
    p.h.mpris_call("Play")
    sr.check("Play resumes", p.h.wait_until(20, p.run.playing), p.h.mpris_playback())
    at = p.position()
    sr.check("from the same place", at >= paused_at - 2, f"paused {paused_at:.1f} s, now {at:.1f} s")
    sr.check("and goes on", p.h.wait_until(10, lambda: p.position() > at + 2))
    p.no_ordinary(sr)


STEPS = [
    ("premium-long", "A clicked song plays past 1 MiB to its end", step_past_one_mib),
    ("premium-seek", "Seek and held seek past 1 MiB", step_seek),
    ("premium-next", "Twenty fast Next", step_fast_next),
    ("premium-at-once", "A click while the stored session is being checked", step_click_at_once),
    ("premium-check-500", "The first account check fails", step_check_fails),
    ("premium-refused", "Refused Premium media pauses and resumes", step_refused),
]


def main(argv: list[str]) -> int:
    real_app.FakeApiServer = PremiumFake
    real_app.STEPS = STEPS
    return real_app.main(argv)


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
