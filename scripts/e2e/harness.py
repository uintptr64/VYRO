#!/usr/bin/env python3
"""Environment, process, input and result helpers for the YTM E2E driver.

One run gets: a private Xvfb display (plus a user-local window manager when one
exists), a private D-Bus session bus, a temporary HOME/XDG profile, fake
StatusNotifierWatcher and notification daemons, a memory-capped app process,
hard timeouts and guaranteed cleanup. Every child is spawned with close_fds=True
so an inherited lock descriptor can never keep the benchmark lock held.
"""
from __future__ import annotations

import base64
import ctypes
import json
import os
import re
import resource
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

import names
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable, Optional

SCREEN_W = 1600
SCREEN_H = 900


@dataclass
class Check:
    name: str
    status: str  # pass | fail | blocked
    detail: str = ""
    screenshot: Optional[str] = None

    def as_dict(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "status": self.status,
            "detail": self.detail,
            "screenshot": self.screenshot,
        }


@dataclass
class StepResult:
    step_id: str
    title: str
    status: str = "blocked"  # pass | fail | blocked
    checks: list[Check] = field(default_factory=list)
    screenshots: list[str] = field(default_factory=list)
    reason: str = ""
    input_methods: list[str] = field(default_factory=list)
    duration_ms: int = 0

    def check(self, name: str, ok: bool, detail: str = "", screenshot: Optional[str] = None) -> bool:
        self.checks.append(Check(name, "pass" if ok else "fail", detail, screenshot))
        return ok

    def blocked(self, name: str, detail: str = "") -> None:
        self.checks.append(Check(name, "blocked", detail))

    def fail(self, name: str, detail: str = "", screenshot: Optional[str] = None) -> None:
        self.checks.append(Check(name, "fail", detail, screenshot))

    def finish(self) -> "StepResult":
        if any(c.status == "fail" for c in self.checks):
            self.status = "fail"
        elif any(c.status == "blocked" for c in self.checks):
            self.status = "blocked"
        elif self.checks and all(c.status == "pass" for c in self.checks):
            self.status = "pass"
        else:
            self.status = "blocked"
            if not self.reason:
                self.reason = "no checks ran"
        return self

    def as_dict(self) -> dict[str, Any]:
        return {
            "step": self.step_id,
            "title": self.title,
            "status": self.status,
            "reason": self.reason,
            "duration_ms": self.duration_ms,
            "input_methods": sorted(set(self.input_methods)),
            "screenshots": self.screenshots,
            "checks": [c.as_dict() for c in self.checks],
        }


class Harness:
    def __init__(self, args: Any) -> None:
        self.args = args
        self.run_id = f"ytm-e2e-{os.getpid()}-{int(time.time())}"
        self.host_env = dict(os.environ)
        self.real_home = Path.home()
        self.slot = args.slot
        self.bin_dir = Path(
            args.bin_dir
            or Path(os.environ.get("CARGO_TARGET_DIR", "target")) / "debug"
        )
        self.app = Path(args.app or self.bin_dir / names.APP_BINARY)
        self.xtool = Path(args.xtool or shutil.which("xtool") or "xtool")
        self.pil_python = Path(args.pil_python or sys.executable)
        self.shots_dir = Path(args.shots_dir or Path("shots") / "e2e")
        self.out_dir = Path(args.out_dir) if args.out_dir else None
        self.keep = bool(args.keep)
        self.workdir = Path(tempfile.mkdtemp(prefix="ytm-e2e-"))
        self.home = self.workdir / "home"
        self.xdg_config = self.workdir / "config"
        self.xdg_data = self.workdir / "data"
        self.xdg_cache = self.workdir / "cache"
        self.xdg_state = self.workdir / "state"
        self.xdg_run = self.workdir / "run"
        self.logs_dir = self.workdir / "logs"
        self.user_data = self.xdg_config / names.CONFIG_DIR
        self.config_path = self.user_data / "config.json"
        self.main_log = self.logs_dir / "main.log"
        self.display = ""
        self.bus_address = ""
        self.env: dict[str, str] = {}
        self.xvfb: Optional[subprocess.Popen] = None
        self.x_display: Optional[int] = None
        self.x11: Any = None
        self.wm: Optional[subprocess.Popen] = None
        self.wm_name = ""
        self.dbus_pid: Optional[int] = None
        self.fake_procs: dict[str, subprocess.Popen] = {}
        self.sni_state = self.workdir / "sni-state.json"
        self.notif_events = self.workdir / "notifications.jsonl"
        self.app_proc: Optional[subprocess.Popen] = None
        self.app_log_handle = None
        self.app_log_path = self.workdir / "app.out"
        self.memory_cap_method = "none"
        self.atspi_available = False
        self.atspi_reason = ""
        self.input_methods: list[str] = []
        self.token = ""
        self.main_window_id = ""
        self.cleaned = False
        self._lock_fd_checks = True

    # ------------------------------------------------------------------ setup
    def setup(self) -> None:
        for path in (
            self.home,
            self.xdg_config,
            self.xdg_data,
            self.xdg_cache,
            self.xdg_state,
            self.xdg_run,
            self.logs_dir,
            self.user_data,
            self.shots_dir,
        ):
            path.mkdir(parents=True, exist_ok=True)
        os.chmod(self.xdg_run, 0o700)
        self._start_display()
        self._start_dbus()
        self._build_env()
        self._probe_atspi()
        self._start_fakes()

    def _free_display(self) -> str:
        for number in range(97, 197):
            if not Path(f"/tmp/.X11-unix/X{number}").exists() and not Path(
                f"/tmp/.X{number}-lock"
            ).exists():
                return f":{number}"
        raise RuntimeError("no free Xvfb display number")

    def _find_wm(self) -> Optional[str]:
        candidates = ["openbox", "fluxbox", "icewm", "jwm", "matchbox-window-manager", "twm",
                      "metacity", "xfwm4", "blackbox"]
        extra_dirs = [
            self.real_home / ".local" / "bin",
            self.real_home / "bin",
            self.real_home / ".local" / "bin",
            self.real_home / "bin",
        ]
        search_path = os.pathsep.join([str(p) for p in extra_dirs] + [os.environ.get("PATH", "")])
        for candidate in candidates:
            found = shutil.which(candidate, path=search_path)
            if found:
                return found
        return None

    def _start_display(self) -> None:
        self.display = self._free_display()
        xvfb_log = open(self.logs_dir / "xvfb.log", "wb")
        self.xvfb = subprocess.Popen(
            ["Xvfb", self.display, "-screen", "0", f"{SCREEN_W}x{SCREEN_H}x24", "-nolisten", "tcp"],
            stdout=xvfb_log,
            stderr=subprocess.STDOUT,
            start_new_session=True,
            close_fds=True,
        )
        deadline = time.time() + 8
        sock = Path(f"/tmp/.X11-unix/X{self.display.lstrip(':')}")
        # The socket file appears before the server answers the X handshake; a
        # first app launched in between fails with "Failed to open connection
        # to X server". Open one connection here and KEEP it open for the whole
        # run: a short probe that exits would be the last X client, making
        # Xvfb reset while the first app connects. Closed in cleanup().
        self.x11 = ctypes.CDLL("libX11.so.6")
        self.x11.XOpenDisplay.restype = ctypes.c_void_p
        self.x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
        self.x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
        while time.time() < deadline:
            if self.xvfb.poll() is not None:
                raise RuntimeError(f"Xvfb exited early with {self.xvfb.returncode}")
            if sock.exists():
                ptr = self.x11.XOpenDisplay(self.display.encode())
                if ptr:
                    self.x_display = int(ptr)
                    break
            time.sleep(0.1)
        if self.x_display is None:
            raise RuntimeError("Xvfb did not accept connections")
        wm_path = self._find_wm()
        if wm_path:
            self.wm_name = Path(wm_path).name
            wm_log = open(self.logs_dir / "wm.log", "wb")
            wm_env = dict(os.environ, DISPLAY=self.display)
            try:
                self.wm = subprocess.Popen(
                    [wm_path],
                    env=wm_env,
                    stdout=wm_log,
                    stderr=subprocess.STDOUT,
                    start_new_session=True,
                    close_fds=True,
                )
                time.sleep(0.5)
            except OSError:
                self.wm = None
                self.wm_name = ""
        else:
            self.wm_name = ""

    def _start_dbus(self) -> None:
        bus_sock = self.workdir / "bus"
        result = subprocess.run(
            [
                "dbus-daemon",
                "--session",
                f"--address=unix:path={bus_sock}",
                "--fork",
                "--print-address=1",
                "--print-pid=1",
            ],
            text=True,
            capture_output=True,
            timeout=10,
            close_fds=True,
        )
        if result.returncode != 0:
            raise RuntimeError(f"dbus-daemon failed: {result.stderr.strip()}")
        lines = [line.strip() for line in result.stdout.splitlines() if line.strip()]
        if len(lines) < 2:
            raise RuntimeError(f"dbus-daemon output unexpected: {result.stdout!r}")
        self.bus_address = lines[0]
        self.dbus_pid = int(lines[1])

    def _build_env(self) -> None:
        env = dict(os.environ)
        env.update(
            {
                "HOME": str(self.home),
                "XDG_CONFIG_HOME": str(self.xdg_config),
                "XDG_DATA_HOME": str(self.xdg_data),
                "XDG_CACHE_HOME": str(self.xdg_cache),
                "XDG_STATE_HOME": str(self.xdg_state),
                "XDG_RUNTIME_DIR": str(self.xdg_run),
                "YTMD_USER_DATA": str(self.user_data),
                "YTMD_LOG_DIR": str(self.logs_dir),
                "DISPLAY": self.display,
                "DBUS_SESSION_BUS_ADDRESS": self.bus_address,
                "NO_AT_BRIDGE": "1",
                "LIBGL_ALWAYS_SOFTWARE": "1",
                "GDK_BACKEND": "x11",
                "YTM_E2E_RUN": self.run_id,
            }
        )
        self.env = env

    def _probe_atspi(self) -> None:
        helper = Path(__file__).with_name("atspi_lookup.py")
        try:
            result = subprocess.run(
                ["python3", str(helper), "--probe"],
                env=self.env,
                text=True,
                capture_output=True,
                timeout=5,
                close_fds=True,
            )
            data = json.loads(result.stdout.strip().splitlines()[-1]) if result.stdout.strip() else {}
            self.atspi_available = bool(data.get("available"))
            self.atspi_reason = str(data.get("reason", ""))
        except Exception as error:  # noqa: BLE001
            self.atspi_available = False
            self.atspi_reason = str(error)

    def _start_fakes(self) -> None:
        python = shutil.which("python3") or "python3"
        for name, script, arg in (
            ("sni", Path(__file__).with_name("fakes") / "sni_watcher.py", self.sni_state),
            ("notif", Path(__file__).with_name("fakes") / "notif_daemon.py", self.notif_events),
        ):
            log = open(self.logs_dir / f"fake-{name}.log", "wb")
            fake_env = dict(self.env)
            fake_env.pop("YTM_E2E_RUN", None)
            proc = subprocess.Popen(
                [python, str(script), str(arg)],
                env=fake_env,
                stdout=log,
                stderr=subprocess.STDOUT,
                start_new_session=True,
                close_fds=True,
            )
            self.fake_procs[name] = proc
        # Wait briefly for both bus names.
        deadline = time.time() + 5
        while time.time() < deadline:
            names = self.dbus_names()
            if (
                "org.kde.StatusNotifierWatcher" in names
                and "org.freedesktop.Notifications" in names
            ):
                return
            time.sleep(0.1)

    # ------------------------------------------------------------------ cleanup
    def cleanup(self) -> None:
        if self.cleaned:
            return
        self.cleaned = True
        self.stop_app(force=True)
        for proc in self.fake_procs.values():
            self._terminate_popen(proc)
        if self.wm:
            self._terminate_popen(self.wm)
        if self.dbus_pid:
            try:
                os.kill(self.dbus_pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
        if self.x_display is not None and self.x11 is not None:
            try:
                self.x11.XCloseDisplay(self.x_display)
            except Exception:  # noqa: BLE001
                pass
            self.x_display = None
        if self.xvfb:
            self._terminate_popen(self.xvfb)
        if self.app_log_handle:
            try:
                self.app_log_handle.close()
            except Exception:  # noqa: BLE001
                pass
        # Kill anything still carrying our run marker.
        for pid in self.marked_pids():
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        if not self.keep:
            shutil.rmtree(self.workdir, ignore_errors=True)

    @staticmethod
    def _terminate_popen(proc: subprocess.Popen, timeout: float = 3.0) -> None:
        if proc.poll() is not None:
            return
        try:
            os.killpg(os.getpgid(proc.pid), signal.SIGTERM)
        except (ProcessLookupError, PermissionError):
            try:
                proc.terminate()
            except ProcessLookupError:
                return
        try:
            proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(os.getpgid(proc.pid), signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                try:
                    proc.kill()
                except ProcessLookupError:
                    pass
            try:
                proc.wait(timeout=2)
            except subprocess.TimeoutExpired:
                pass

    def stop_app(self, force: bool = False) -> None:
        if self.app_proc is not None:
            if self.app_proc.poll() is None:
                if force:
                    try:
                        os.killpg(os.getpgid(self.app_proc.pid), signal.SIGKILL)
                    except (ProcessLookupError, PermissionError):
                        self.app_proc.kill()
                else:
                    try:
                        os.killpg(os.getpgid(self.app_proc.pid), signal.SIGTERM)
                    except (ProcessLookupError, PermissionError):
                        self.app_proc.terminate()
                    try:
                        self.app_proc.wait(timeout=4)
                    except subprocess.TimeoutExpired:
                        try:
                            os.killpg(os.getpgid(self.app_proc.pid), signal.SIGKILL)
                        except (ProcessLookupError, PermissionError):
                            self.app_proc.kill()
                        try:
                            self.app_proc.wait(timeout=2)
                        except subprocess.TimeoutExpired:
                            pass
            self.app_proc = None
        # Kill marked children (app) left by this run.
        for pid in self.marked_pids():
            try:
                os.kill(pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
        deadline = time.time() + 2
        while time.time() < deadline and self.marked_pids():
            time.sleep(0.1)
        for pid in self.marked_pids():
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        # A process stopped in disk I/O does not take SIGKILL at once; launching
        # again while it still owns the single-instance socket makes the new
        # process forward to the dying one and exit. Wait until it is gone.
        deadline = time.time() + 30
        while time.time() < deadline and self.marked_pids():
            time.sleep(0.1)
        if self.app_log_handle:
            try:
                self.app_log_handle.close()
            except Exception:  # noqa: BLE001
                pass
            self.app_log_handle = None

    # ------------------------------------------------------------------ processes
    def proc_cmdline(self, pid: int) -> list[str]:
        try:
            raw = Path(f"/proc/{pid}/cmdline").read_bytes()
        except OSError:
            return []
        return [part.decode(errors="replace") for part in raw.split(b"\0") if part]

    def proc_environ(self, pid: int) -> dict[str, str]:
        try:
            raw = Path(f"/proc/{pid}/environ").read_bytes()
        except OSError:
            return {}
        out = {}
        for part in raw.split(b"\0"):
            if b"=" in part:
                key, value = part.split(b"=", 1)
                out[key.decode(errors="replace")] = value.decode(errors="replace")
        return out

    def all_pids(self) -> list[int]:
        pids = []
        for entry in Path("/proc").iterdir():
            if entry.name.isdigit():
                pids.append(int(entry.name))
        return pids

    def marked_pids(self) -> list[int]:
        pids = []
        own = os.getpid()
        for pid in self.all_pids():
            if pid == own:
                continue
            env = self.proc_environ(pid)
            if env.get("YTM_E2E_RUN") == self.run_id:
                pids.append(pid)
        return pids

    def processes_matching(self, token: str, exclude_self: bool = True) -> list[int]:
        own = os.getpid()
        pids = []
        for pid in self.all_pids():
            if exclude_self and pid == own:
                continue
            cmd = self.proc_cmdline(pid)
            if not cmd:
                continue
            joined = " ".join(cmd)
            if token in joined or any(part == token or os.path.basename(part) == token for part in cmd):
                pids.append(pid)
        return pids

    def marked_processes_matching(self, token: str) -> list[int]:
        pids = []
        for pid in self.marked_pids():
            cmd = self.proc_cmdline(pid)
            joined = " ".join(cmd)
            if token in joined or any(os.path.basename(part) == token for part in cmd):
                pids.append(pid)
        return pids

    def app_running(self) -> bool:
        return self.app_proc is not None and self.app_proc.poll() is None

    # ------------------------------------------------------------------ app launch
    def _probe_memory_cap(self) -> bool:
        try:
            result = subprocess.run(
                ["systemd-run", "--user", "--scope", "--quiet", "true"],
                env=self.host_env,
                text=True,
                capture_output=True,
                timeout=5,
                close_fds=True,
            )
            return result.returncode == 0
        except Exception:  # noqa: BLE001
            return False

    def _cap_bytes(self) -> Optional[int]:
        raw = str(self.args.memory_cap or "").strip()
        if not raw or raw == "0":
            return None
        match = re.fullmatch(r"(\d+)([MmGg]?)", raw)
        if not match:
            return None
        value = int(match.group(1))
        unit = match.group(2).lower()
        if unit == "g":
            value *= 1024**3
        elif unit == "m":
            value *= 1024**2
        return value

    def _app_spawn(
        self, args: list[str], env: dict[str, str]
    ) -> tuple[list[str], dict[str, str], Optional[int]]:
        """Returns (command, spawn_env, rlimit_cap_bytes)."""
        inner = [str(self.app), *args]
        cap = self._cap_bytes()
        if cap is not None and self.args.use_systemd_scope and self._probe_memory_cap():
            self.memory_cap_method = f"systemd-run --user --scope MemoryMax={self.args.memory_cap}"
            env_cmd = ["env", "-i", *[f"{key}={value}" for key, value in env.items()], *inner]
            cmd = [
                "systemd-run",
                "--user",
                "--scope",
                "--quiet",
                "-p",
                f"MemoryMax={self.args.memory_cap}",
                "-p",
                "MemorySwapMax=0",
                "--",
                *env_cmd,
            ]
            # systemd-run must reach the real user manager, not our private bus dir.
            return cmd, self.host_env, None
        if cap is not None:
            self.memory_cap_method = f"RLIMIT_AS={self.args.memory_cap}"
        return inner, env, cap

    def run_app_oneshot(self, args: list[str], timeout: float = 15) -> subprocess.CompletedProcess:
        cmd, spawn_env, cap = self._app_spawn(args, self.env)

        def preexec() -> None:
            if cap:
                resource.setrlimit(resource.RLIMIT_AS, (cap, cap))

        return subprocess.run(
            cmd,
            env=spawn_env,
            text=True,
            capture_output=True,
            timeout=timeout,
            close_fds=True,
            preexec_fn=preexec if cap else None,
        )

    def launch_app(
        self,
        args: Optional[list[str]] = None,
        offline: bool = False,
        extra_env: Optional[dict[str, Optional[str]]] = None,
    ) -> subprocess.Popen:
        self.stop_app()
        args = list(args or [])
        env = dict(self.env)
        if extra_env:
            for key, value in extra_env.items():
                if value is None:
                    env.pop(key, None)
                else:
                    env[key] = value
        spawn_env = env
        if offline:
            if not shutil.which("bwrap"):
                raise RuntimeError("bwrap is unavailable for the offline launch")
            cap = self._cap_bytes()
            if cap is not None:
                self.memory_cap_method = f"RLIMIT_AS={self.args.memory_cap}"
            cmd = [
                "bwrap",
                "--unshare-user",
                "--unshare-net",
                "--dev-bind",
                "/",
                "/",
                "env",
                f"HOME={env['HOME']}",
                f"XDG_CONFIG_HOME={env['XDG_CONFIG_HOME']}",
                f"XDG_DATA_HOME={env['XDG_DATA_HOME']}",
                f"XDG_CACHE_HOME={env['XDG_CACHE_HOME']}",
                f"XDG_STATE_HOME={env['XDG_STATE_HOME']}",
                f"XDG_RUNTIME_DIR={env['XDG_RUNTIME_DIR']}",
                f"YTMD_USER_DATA={env['YTMD_USER_DATA']}",
                f"YTMD_LOG_DIR={env['YTMD_LOG_DIR']}",
                f"DISPLAY={env['DISPLAY']}",
                f"DBUS_SESSION_BUS_ADDRESS={env['DBUS_SESSION_BUS_ADDRESS']}",
                f"YTM_E2E_RUN={env['YTM_E2E_RUN']}",
                str(self.app),
                *args,
            ]
        else:
            cmd, spawn_env, cap = self._app_spawn(args, env)

        def preexec() -> None:
            if cap:
                resource.setrlimit(resource.RLIMIT_AS, (cap, cap))

        self.app_log_handle = open(self.app_log_path, "ab")
        self.app_log_handle.write(f"\n=== launch {args!r} offline={offline} ===\n".encode())
        self.app_log_handle.flush()
        self.app_proc = subprocess.Popen(
            cmd,
            env=spawn_env,
            stdout=self.app_log_handle,
            stderr=subprocess.STDOUT,
            start_new_session=True,
            close_fds=True,
            preexec_fn=preexec if cap else None,
        )
        return self.app_proc

    def launch_second(self, args: Optional[list[str]] = None) -> subprocess.Popen:
        """Launches another copy of the app without stopping the running one."""
        args = list(args or [])
        cmd, spawn_env, cap = self._app_spawn(args, self.env)

        def preexec() -> None:
            if cap:
                resource.setrlimit(resource.RLIMIT_AS, (cap, cap))

        return subprocess.Popen(
            cmd,
            env=spawn_env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
            close_fds=True,
            preexec_fn=preexec if cap else None,
        )

    # ------------------------------------------------------------------ X11 / input
    def xtool_run(self, args: list[str], timeout: float = 5) -> subprocess.CompletedProcess:
        return subprocess.run(
            [str(self.xtool), *args],
            env=self.env,
            text=True,
            capture_output=True,
            timeout=timeout,
            close_fds=True,
        )

    def windows(self) -> list[dict[str, Any]]:
        try:
            result = self.xtool_run(["windows"], timeout=5)
        except Exception:  # noqa: BLE001
            return []
        if result.returncode != 0:
            return []
        out = []
        for line in result.stdout.splitlines():
            parts = line.split("\t")
            if len(parts) < 4:
                continue
            try:
                wid = parts[0].strip()
                mapstate = int(parts[1].strip())
                geom = parts[2].strip()
                title = "\t".join(parts[3:]).strip()
                match = re.match(r"(\d+)x(\d+)\+(-?\d+)\+(-?\d+)", geom)
                if not match:
                    continue
                w, h, x, y = (int(match.group(i)) for i in range(1, 5))
                out.append({
                    "id": wid,
                    "mapstate": mapstate,
                    "geom": geom,
                    "w": w,
                    "h": h,
                    "x": x,
                    "y": y,
                    "title": title,
                })
            except ValueError:
                continue
        return out

    def window_line(self, title_substring: str) -> Optional[dict[str, Any]]:
        for win in self.windows():
            if win["mapstate"] == 2 and title_substring in win["title"]:
                return win
        return None

    def window_id(self, title_substring: str) -> str:
        win = self.window_line(title_substring)
        return win["id"] if win else ""

    def window_geom(self, title_substring: str) -> Optional[tuple[int, int, int, int]]:
        win = self.window_line(title_substring)
        if not win:
            return None
        return win["w"], win["h"], win["x"], win["y"]

    def mapped_window_count(self) -> int:
        return sum(1 for w in self.windows() if w["mapstate"] == 2 and w["w"] > 0 and w["h"] > 0)

    def click_abs(self, x: int, y: int, button: int = 1, settle: float = 0.7) -> None:
        self.xtool_run(["click", str(x), str(y), str(button)])
        time.sleep(settle)

    def click_rel(self, title_substring: str, fx: int, fy: int, settle: float = 0.7) -> bool:
        geom = self.window_geom(title_substring)
        if not geom:
            return False
        w, h, x, y = geom
        self.click_abs(x + w * fx // 1000, y + h * fy // 1000, settle=settle)
        return True

    def atspi_lookup(self, name: str, role: Optional[str] = None) -> Optional[dict[str, Any]]:
        if not self.atspi_available:
            return None
        helper = Path(__file__).with_name("atspi_lookup.py")
        cmd = ["python3", str(helper), "--name", name]
        if role:
            cmd += ["--role", role]
        try:
            result = subprocess.run(
                cmd, env=self.env, text=True, capture_output=True, timeout=5, close_fds=True
            )
            data = json.loads(result.stdout.strip().splitlines()[-1])
            return data.get("match") if data.get("found") else None
        except Exception:  # noqa: BLE001
            return None

    def click_named_or_rel(
        self,
        name: str,
        title_substring: str,
        fx: int,
        fy: int,
        settle: float = 0.7,
        role: Optional[str] = None,
    ) -> tuple[bool, str]:
        match = self.atspi_lookup(name, role)
        if match:
            self.click_abs(
                int(match["x"] + match["width"] // 2),
                int(match["y"] + match["height"] // 2),
                settle=settle,
            )
            self.input_methods.append("atspi")
            return True, "atspi"
        ok = self.click_rel(title_substring, fx, fy, settle=settle)
        self.input_methods.append("coordinates")
        return ok, "coordinates"

    def type_text(self, text: str) -> None:
        keys = {
            " ": "space",
            "-": "minus",
            "_": "underscore",
            ".": "period",
            "/": "slash",
            ":": "colon",
            "@": "at",
        }
        for char in text:
            keysym = keys.get(char, char)
            try:
                self.xtool_run(["key", keysym], timeout=3)
            except Exception:  # noqa: BLE001
                pass
            time.sleep(0.05)

    def key(self, keysym: str) -> None:
        try:
            self.xtool_run(["key", keysym], timeout=3)
        except Exception:  # noqa: BLE001
            pass

    def wait_until(self, seconds: float, predicate: Callable[[], bool], interval: float = 0.25) -> bool:
        deadline = time.time() + seconds
        while time.time() < deadline:
            try:
                if predicate():
                    return True
            except Exception:  # noqa: BLE001
                pass
            time.sleep(interval)
        return False

    # ------------------------------------------------------------------ screenshots
    def screenshot(self, name: str) -> Optional[str]:
        self.shots_dir.mkdir(parents=True, exist_ok=True)
        path = self.shots_dir / f"{name}.png"
        try:
            result = subprocess.run(
                [
                    "ffmpeg",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "x11grab",
                    "-video_size",
                    f"{SCREEN_W}x{SCREEN_H}",
                    "-i",
                    self.display,
                    "-frames:v",
                    "1",
                    str(path),
                ],
                env=self.env,
                text=True,
                capture_output=True,
                timeout=10,
                close_fds=True,
            )
            if result.returncode == 0 and path.exists() and path.stat().st_size > 0:
                return str(path)
            print(f"screenshot {name} failed: {result.stderr.strip()[:300]}", flush=True)
        except Exception as error:  # noqa: BLE001
            print(f"screenshot {name} failed: {error}", flush=True)
        return None

    def metric(self, kind: str, path: Optional[str]) -> float:
        if not path or not Path(path).exists():
            return -1.0
        helper = Path(__file__).with_name("image_metrics.py")
        try:
            result = subprocess.run(
                [str(self.pil_python), str(helper), kind, str(path)],
                text=True,
                capture_output=True,
                timeout=15,
                close_fds=True,
            )
            if result.returncode == 0:
                return float(result.stdout.strip())
        except Exception:  # noqa: BLE001
            pass
        return -1.0

    # ------------------------------------------------------------------ D-Bus helpers
    def gdbus(self, args: list[str], timeout: float = 5) -> subprocess.CompletedProcess:
        return subprocess.run(
            ["gdbus", "call", "--session", *args],
            env=self.env,
            text=True,
            capture_output=True,
            timeout=timeout,
            close_fds=True,
        )

    def dbus_names(self) -> list[str]:
        try:
            result = self.gdbus(
                [
                    "--dest",
                    "org.freedesktop.DBus",
                    "--object-path",
                    "/org/freedesktop/DBus",
                    "--method",
                    "org.freedesktop.DBus.ListNames",
                ]
            )
        except Exception:  # noqa: BLE001
            return []
        return re.findall(r"'([^']+)'", result.stdout)

    def mpris_available(self) -> bool:
        return names.MPRIS_BUS in self.dbus_names()

    def mpris_call(self, method: str, *args: str) -> str:
        result = self.gdbus(
            [
                "--dest",
                names.MPRIS_BUS,
                "--object-path",
                "/org/mpris/MediaPlayer2",
                "--method",
                f"org.mpris.MediaPlayer2.Player.{method}",
                *args,
            ]
        )
        return result.stdout.strip()

    def mpris_get(self, interface: str, prop: str) -> str:
        result = self.gdbus(
            [
                "--dest",
                names.MPRIS_BUS,
                "--object-path",
                "/org/mpris/MediaPlayer2",
                "--method",
                "org.freedesktop.DBus.Properties.Get",
                interface,
                prop,
            ]
        )
        return result.stdout.strip()

    def mpris_int(self, prop: str) -> int:
        text = self.mpris_get("org.mpris.MediaPlayer2.Player", prop)
        match = re.search(r"<(?:int64 |uint64 )?(-?\d+)>", text)
        return int(match[1]) if match else -1

    def mpris_playback(self) -> str:
        return self.mpris_get("org.mpris.MediaPlayer2.Player", "PlaybackStatus")

    def mpris_metadata(self) -> str:
        return self.mpris_get("org.mpris.MediaPlayer2.Player", "Metadata")

    def tray_bus_name(self) -> str:
        names = self.dbus_names()
        for name in names:
            if re.fullmatch(r"org\.kde\.StatusNotifierItem-\d+-1", name):
                return name
        return ""

    def tray_property(self, sni: str, prop: str) -> str:
        result = self.gdbus(
            [
                "--dest",
                sni,
                "--object-path",
                "/StatusNotifierItem",
                "--method",
                "org.freedesktop.DBus.Properties.Get",
                "org.kde.StatusNotifierItem",
                prop,
            ]
        )
        return result.stdout.strip()

    def tray_menu_layout(self, sni: str) -> str:
        result = self.gdbus(
            [
                "--dest",
                sni,
                "--object-path",
                "/MenuBar",
                "--method",
                "com.canonical.dbusmenu.GetLayout",
                "0",
                "-1",
                "[]",
            ]
        )
        return result.stdout.strip()

    def tray_click(self, sni: str, item_id: int) -> None:
        self.gdbus(
            [
                "--dest",
                sni,
                "--object-path",
                "/MenuBar",
                "--method",
                "com.canonical.dbusmenu.Event",
                str(item_id),
                "clicked",
                "<int32 0>",
                "0",
            ]
        )

    def read_notifications(self) -> list[dict[str, Any]]:
        if not self.notif_events.exists():
            return []
        events = []
        for line in self.notif_events.read_text(encoding="utf-8").splitlines():
            try:
                events.append(json.loads(line))
            except json.JSONDecodeError:
                pass
        return events

    # ------------------------------------------------------------------ HTTP / sockets
    def http_request(
        self,
        method: str,
        path: str,
        token: Optional[str] = None,
        body: Optional[dict[str, Any]] = None,
        timeout: float = 5,
    ) -> tuple[int, str]:
        url = f"http://127.0.0.1:9863{path}"
        data = None
        headers = {}
        if token is not None:
            headers["authorization"] = token
        if body is not None:
            data = json.dumps(body).encode()
            headers["Content-Type"] = "application/json"
        request = urllib.request.Request(url, data=data, headers=headers, method=method)
        try:
            with urllib.request.urlopen(request, timeout=timeout) as response:
                return response.status, response.read().decode(errors="replace")
        except urllib.error.HTTPError as error:
            return error.code, error.read().decode(errors="replace")
        except Exception as error:  # noqa: BLE001
            return 0, str(error)

    def framed_ipc_check(self, timeout: float = 5) -> dict[str, Any]:
        path = self.xdg_run / "ytmdesktop-ipc"
        out = {"pong": False, "state_event": False, "error": ""}
        try:
            sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            sock.settimeout(timeout)
            sock.connect(str(path))
            sock.sendall(struct.pack("<ii", 0, 0))
            sock.sendall(struct.pack("<ii", 1, 2) + b"v1")
            sock.sendall(struct.pack("<i", 3))
            buf = b""
            deadline = time.time() + timeout
            while time.time() < deadline and not (out["pong"] and out["state_event"]):
                try:
                    chunk = sock.recv(65536)
                except socket.timeout:
                    break
                if not chunk:
                    break
                buf += chunk
                while len(buf) >= 4:
                    op = struct.unpack_from("<i", buf, 0)[0]
                    if op == 4:
                        out["pong"] = True
                        buf = buf[4:]
                    elif op == 2 and len(buf) >= 12:
                        nl, pl = struct.unpack_from("<ii", buf, 4)
                        if len(buf) < 12 + nl + pl:
                            break
                        name = buf[12 : 12 + nl].decode(errors="replace")
                        payload = buf[12 + nl : 12 + nl + pl]
                        if name == "state-update" and b"player" in payload:
                            out["state_event"] = True
                        buf = buf[12 + nl + pl :]
                    else:
                        break
            sock.close()
        except Exception as error:  # noqa: BLE001
            out["error"] = str(error)
        return out

    def socketio_state_update(self, token: str, timeout: float = 6, on_connected: Optional[Callable[[], None]] = None) -> dict[str, Any]:
        """Minimal Engine.IO v4 / Socket.IO v5 websocket client (no dependencies)."""
        out = {"handshake": False, "state_update": False, "error": ""}
        try:
            sock = socket.create_connection(("127.0.0.1", 9863), timeout=timeout)
            sock.settimeout(timeout)
            key = base64.b64encode(os.urandom(16)).decode()
            request = (
                "GET /socket.io/?EIO=4&transport=websocket HTTP/1.1\r\n"
                "Host: 127.0.0.1:9863\r\n"
                "Upgrade: websocket\r\n"
                "Connection: Upgrade\r\n"
                f"Sec-WebSocket-Key: {key}\r\n"
                "Sec-WebSocket-Version: 13\r\n\r\n"
            )
            sock.sendall(request.encode())
            header = b""
            while b"\r\n\r\n" not in header:
                chunk = sock.recv(4096)
                if not chunk:
                    raise RuntimeError("websocket handshake closed")
                header += chunk
            head, rest = header.split(b"\r\n\r\n", 1)
            if b"101" not in head.split(b"\r\n", 1)[0]:
                raise RuntimeError(f"websocket upgrade failed: {head[:120]!r}")

            def send_text(text: str) -> None:
                payload = text.encode()
                mask = os.urandom(4)
                length = len(payload)
                frame = bytearray([0x81])
                if length < 126:
                    frame.append(0x80 | length)
                elif length < 65536:
                    frame.append(0x80 | 126)
                    frame.extend(struct.pack(">H", length))
                else:
                    frame.append(0x80 | 127)
                    frame.extend(struct.pack(">Q", length))
                frame.extend(mask)
                frame.extend(bytes(b ^ mask[i % 4] for i, b in enumerate(payload)))
                sock.sendall(frame)

            buffer = rest

            def read_exact(n: int) -> bytes:
                nonlocal buffer
                while len(buffer) < n:
                    chunk = sock.recv(4096)
                    if not chunk:
                        raise RuntimeError("websocket closed")
                    buffer += chunk
                data = buffer[:n]
                buffer = buffer[n:]
                return data

            def recv_text() -> Optional[str]:
                b1, b2 = read_exact(2)
                opcode = b1 & 0x0F
                masked = bool(b2 & 0x80)
                length = b2 & 0x7F
                if length == 126:
                    length = struct.unpack(">H", read_exact(2))[0]
                elif length == 127:
                    length = struct.unpack(">Q", read_exact(8))[0]
                mask = read_exact(4) if masked else b""
                payload = read_exact(length)
                if masked:
                    payload = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
                if opcode == 8:
                    return None
                if opcode == 9:
                    # pong
                    frame = bytearray([0x8A, 0x80 | len(payload)]) + os.urandom(4)
                    sock.sendall(frame)
                    return ""
                if opcode in (1, 2):
                    return payload.decode(errors="replace")
                return ""

            deadline = time.time() + timeout
            connected = False
            while time.time() < deadline:
                text = recv_text()
                if text is None:
                    break
                if not text:
                    continue
                if text.startswith("0"):
                    out["handshake"] = True
                    send_text("40/api/v1/realtime," + json.dumps({"token": token}))
                elif text == "2":
                    send_text("3")
                elif text.startswith("40/api/v1/realtime"):
                    connected = True
                    if on_connected is not None:
                        try:
                            on_connected()
                        except Exception as error:  # noqa: BLE001
                            out["error"] = f"on_connected: {error}"
                elif text.startswith("42/api/v1/realtime") and "state-update" in text:
                    out["state_update"] = True
                    break
                elif text.startswith("44"):
                    out["error"] = f"socket.io error: {text}"
                    break
                elif text.startswith("2"):
                    send_text("3")
            if not connected and not out["state_update"]:
                out["error"] = out["error"] or "namespace connect not observed"
            sock.close()
        except Exception as error:  # noqa: BLE001
            out["error"] = str(error)
        return out

    # ------------------------------------------------------------------ misc
    def read_config(self) -> dict[str, Any]:
        try:
            return json.loads(self.config_path.read_text(encoding="utf-8"))
        except Exception:  # noqa: BLE001
            return {}

    def write_config(self, config: dict[str, Any]) -> None:
        self.user_data.mkdir(parents=True, exist_ok=True)
        tmp = self.config_path.with_suffix(".json.tmp")
        tmp.write_text(json.dumps(config, indent=2), encoding="utf-8")
        os.replace(tmp, self.config_path)

    def log_text(self) -> str:
        text = ""
        if self.main_log.exists():
            text += self.main_log.read_text(encoding="utf-8", errors="replace")
        if self.app_log_path.exists():
            text += "\n" + self.app_log_path.read_text(encoding="utf-8", errors="replace")
        return text

    def run_app_text(self, args: list[str], timeout: float = 15) -> tuple[int, str, str]:
        try:
            result = self.run_app_oneshot(args, timeout=timeout)
            return result.returncode, result.stdout, result.stderr
        except subprocess.TimeoutExpired:
            return 124, "", f"timed out after {timeout}s"
        except Exception as error:  # noqa: BLE001
            return 127, "", str(error)
