#!/usr/bin/env python3
"""Exit times of the real debug app against local fakes, and memory while minimised.

Quits with SIGTERM (the same path as the tray's Quit) in four states: idle,
playing, player requests failing (retry waits), and a server that stops
answering. Takes real_app.py's arguments; `--steps` picks states, `memory` being
one more. Prints one line each; `--enforce SECONDS` fails a slower exit.
"""
from __future__ import annotations

import datetime
import os
import re
import signal
import statistics
import sys
import threading
import time
from pathlib import Path

import real_app as ra

VIDEO = ra.SEED_VIDEO
SHOW_HIDE = 3  # the tray menu's Show/Hide Window entry
PLAY = f"ytmd://play/{VIDEO}/RDAMVM{VIDEO}"


class Fake(ra.FakeApiServer):
    """The real_app fake, which can stop answering."""

    def __init__(self) -> None:
        super().__init__()
        self.mode = ""
        self.never = threading.Event()

    def route(self, path, body, cookie=""):
        if self.mode == "hung":
            self.never.wait()
        if self.mode == "retry" and path.endswith("/player"):
            return 503, b"{}"
        return super().route(path, body, cookie)

    def serve_media(self, _handler) -> bool:
        if self.mode in ("hung", "stall"):
            self.never.wait()
        return False


def profile(h, name: str):
    config = {
        "general": {"hideToTrayOnClose": False, "showNotificationOnSongChange": False},
        "playback": {"continueWhereYouLeftOff": False},
        "integrations": {"companionServerEnabled": True, "discordPresenceEnabled": True},
    }
    secrets = ra.seeded_session("account-a")
    return ra.make_profile(h, name, config, secrets)


def memory_kib(pid: int) -> tuple[int, int]:
    """Resident and private (anonymous) KiB."""
    values = {}
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        key, _, rest = line.partition(":")
        if key in ("VmRSS", "RssAnon"):
            values[key] = int(rest.split()[0])
    return values.get("VmRSS", 0), values.get("RssAnon", 0)


def start(h, prof, mode: str) -> None:
    h.api.mode = mode
    ra.launch(h, prof)
    h.wait_until(20, lambda: bool(ra.mapped_windows(h)))


def play(h) -> None:
    proc = h.launch_second([PLAY])
    h.wait_until(10, lambda: proc.poll() is not None)


def threads(pid: int) -> str:
    """Name, state and kernel wait of each thread."""
    found = []
    for task in Path(f"/proc/{pid}/task").glob("*"):
        try:
            name = (task / "comm").read_text().strip()
            state = (task / "stat").read_text().rsplit(")", 1)[1].split()[0]
            found.append(f"{name}:{state}:{(task / 'wchan').read_text()}")
        except OSError:
            pass
    return " ".join(sorted(found))


def logs(h, prof) -> list[str]:
    """The profile's log and the shared app output, which every launch appends to."""
    texts = []
    for path in (prof["main_log"], h.app_log_path):
        try:
            texts.append(path.read_text(encoding="utf-8", errors="replace"))
        except OSError:
            texts.append("")
    return texts


def quit_once(h, prof) -> tuple[float, int | None, str]:
    proc = h.app_proc
    before = [len(text) for text in logs(h, prof)]
    started = time.monotonic()
    sent = datetime.datetime.now()
    early = proc.poll()
    proc.send_signal(signal.SIGTERM)
    try:
        proc.wait(2)
    except Exception:  # noqa: BLE001
        print(f"STUCK after 2 s: {threads(proc.pid)}", flush=True)
    if early is not None:
        print(f"STUCK exited before the signal: {early}", flush=True)
    try:
        code = proc.wait(20)
    except Exception:  # noqa: BLE001
        code = None
    took = time.monotonic() - started
    # Only what this quit added.
    new = "\n".join(text[at:] for text, at in zip(logs(h, prof), before))
    lines = [ln for ln in new.splitlines()
             if "exit total_ms=" in ln or "quit did not finish" in ln]
    if code != 0 or time.monotonic() - started > 1:
        print(f"STUCK code={code} sent={sent:%H:%M:%S.%f} log:", flush=True)
        for ln in new.splitlines()[-25:]:
            print("STUCK   " + ln[:220], flush=True)
    stuck = [ln for ln in lines if "quit did not finish" in ln]
    done = [ln for ln in lines if "exit total_ms=" in ln]
    line = " ".join(ln[ln.find(key):] for found, key in ((stuck, "quit did"), (done, "exit total_ms="))
                    for ln in found[-1:])
    stamps = " ".join(ln[:40] for ln in lines if "exit total_ms=" in ln)
    line += f" | sent={sent:%H:%M:%S.%f} gone={datetime.datetime.now():%H:%M:%S.%f} logged={stamps}"
    return took, code, line


def breakdown(line: str, sent: float, gone: float) -> str:
    """Where one quit's wall time went, from the signal to the process being gone."""
    found = re.search(r"exit total_ms=(\d+).*?asked_unix_ms=(\d+)", line)
    if not found:
        return line or "no exit line"
    total, asked = int(found[1]), int(found[2])
    return (f"signal_to_quit={asked - sent * 1000:.0f} quit_to_line={total} "
            f"line_to_gone={gone * 1000 - asked - total:.0f} | {line}")


def many(h, name: str, times: int) -> float:
    """`times` quits in one state: median, worst and what the worst spent."""
    runs = []
    for index in range(times):
        prof = profile(h, f"many-{name}-{index}")
        h.api.never.clear()
        start(h, prof, "retry" if name == "retry" else "")
        time.sleep(1.5)
        play(h)
        if name == "playing":
            h.wait_until(20, lambda: "Playing" in h.mpris_playback())
        time.sleep(1.5)
        sent = time.time()
        took, code, line = quit_once(h, prof)
        runs.append((took, code, breakdown(line, sent, sent + took)))
        h.stop_app(force=True)
    runs.sort(key=lambda run: run[0])
    worst = runs[-1]
    bad = sum(1 for run in runs if run[1] != 0)
    print(f"MANY {name} n={times} median={statistics.median(r[0] for r in runs):.3f} "
          f"worst={worst[0]:.3f} bad_exit={bad} | {worst[2].split(' | sent=')[0]}", flush=True)
    return worst[0] if not bad else float("inf")


def state(h, name: str) -> float:
    prof = profile(h, f"exit-{name}")
    h.api.never.clear()
    start(h, prof, {"retry": "retry", "hung": "hung", "stall": "stall"}.get(name, ""))
    time.sleep(3)
    if name != "idle":
        play(h)
        if name == "playing":
            h.wait_until(20, lambda: "Playing" in h.mpris_playback())
        time.sleep(3)
    took, code, line = quit_once(h, prof)
    # A restart right away must be the primary instance again.
    start(h, prof, "")
    time.sleep(1.5)
    restarted = h.app_proc.poll() is None
    h.api.never.set()
    h.stop_app(force=True)
    print(f"EXIT {name:8s} seconds={took:.3f} code={code} restart_ok={restarted} | {line}", flush=True)
    return took if restarted and code == 0 else float("inf")


def memory(h) -> None:
    prof = profile(h, "memory")
    start(h, prof, "")
    time.sleep(2)
    play(h)
    h.wait_until(20, lambda: "Playing" in h.mpris_playback())
    time.sleep(8)
    pid = h.app_proc.pid
    shown = memory_kib(pid)
    h.tray_click(h.tray_bus_name(), SHOW_HIDE)
    time.sleep(1)
    gone = not ra.main_mapped(h)
    time.sleep(30)
    hidden = memory_kib(pid)
    playing = h.mpris_playback()
    requests = len(h.api.requests)
    h.tray_click(h.tray_bus_name(), SHOW_HIDE)
    restored_at = time.monotonic()
    back = h.wait_until(5, lambda: ra.main_mapped(h))
    shown_after = time.monotonic() - restored_at
    time.sleep(3)
    again = memory_kib(pid)
    new = [path for _m, path, _b in h.api.requests[requests:]]
    released = "hidden: released" in ra.profile_log(h, prof)
    print(f"MEMORY released={released}  kib(rss,anon) shown={shown} hidden_30s={hidden} restored={again} "
          f"hid={gone} playing_while_hidden={playing!r} requests_after_restore={new} "
          f"back={back} in {shown_after:.2f}s", flush=True)
    h.api.mode = ""
    h.stop_app(force=True)


def main(argv: list[str]) -> int:
    enforce = None
    if "--enforce" in argv:
        at = argv.index("--enforce")
        enforce = float(argv[at + 1])
        del argv[at:at + 2]
    repeat = 0
    if "--repeat" in argv:
        at = argv.index("--repeat")
        repeat = int(argv[at + 1])
        del argv[at:at + 2]
    args = ra.parse_args(argv)
    ra.FakeApiServer = Fake
    h = ra.RealHarness(args)
    wanted = [s for s in args.steps.split(",") if s] or ["idle", "playing", "retry", "stall", "hung", "memory"]
    slow = []
    try:
        h.setup()
        for name in wanted:
            if name == "memory":
                memory(h)
                continue
            took = many(h, name, repeat) if repeat else state(h, name)
            if enforce is not None and took > enforce:
                slow.append(name)
    finally:
        h.api.never.set()
        h.cleanup()
    if slow:
        print(f"FAIL over {enforce} s or bad restart: {slow}")
    return 1 if slow else 0


if __name__ == "__main__":
    os.environ.setdefault("PYTHONUNBUFFERED", "1")
    raise SystemExit(main(sys.argv[1:]))
