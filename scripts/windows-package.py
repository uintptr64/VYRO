#!/usr/bin/env python3
"""Build the Windows portable zip and NSIS per-user installer without root or Windows.

Requires a built ytm-app release .exe, WebView2Loader.dll (from the webview2-com-sys
crate; sign-in loads it on demand) and optionally a user-local NSIS 3 (makensis + NSISDIR) to build the installer.
"""
import argparse
import fcntl
import hashlib
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import zipfile
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def _load_windows_inspect():
    spec = importlib.util.spec_from_file_location(
        "windows_inspect", ROOT / "scripts" / "windows-inspect.py"
    )
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module
ASSETS = ROOT / "assets" / "icons"
ASSET_FILES = [
    "vyro.png",
    "vyro_white.png",
    "vyro_black.png",
    "tray.ico",
    "tray-light.ico",
    "trayTemplate.png",
    "trayTemplate@2x.png",
]
CONTROL_FILES = [
    "pause-button.png",
    "play-button.png",
    "play-next-button.png",
    "play-previous-button.png",
]


def sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def stage(
    package_dir: Path,
    exe: Path,
    loader: Path,
    build_info: str | None = None,
    notices: Path | None = None,
    source_root: Path | None = None,
):
    source_root = source_root or ROOT
    assets = source_root / "assets" / "icons"
    if package_dir.exists():
        shutil.rmtree(package_dir)
    (package_dir / "assets" / "controls").mkdir(parents=True)
    shutil.copy2(exe, package_dir / "vyro.exe")
    # Loaded on demand by the sign-in only; the app does not import it.
    shutil.copy2(loader, package_dir / "WebView2Loader.dll")
    for name in ("WEBVIEW2-LICENSE.txt", "WEBVIEW2-NOTICE.txt"):
        shutil.copy2(source_root / "packaging/windows" / name, package_dir / name)
    shutil.copy2(assets / "vyro.ico", package_dir / "vyro.ico")
    for name in ASSET_FILES:
        shutil.copy2(assets / name, package_dir / "assets" / name)
    for name in CONTROL_FILES:
        shutil.copy2(assets / "controls" / name, package_dir / "assets" / "controls" / name)
    shutil.copy2(source_root / "LICENSE", package_dir / "LICENSE")
    shutil.copy2(
        notices if notices is not None else source_root / "packaging/windows/THIRD-PARTY-NOTICES.txt",
        package_dir / "THIRD-PARTY-NOTICES.txt",
    )
    shutil.copy2(source_root / "packaging/README.md", package_dir / "README.md")
    shutil.copy2(source_root / "packaging/windows/WINDOWS-README.txt", package_dir / "WINDOWS-README.txt")
    shutil.copy2(
        source_root / "packaging/windows/PORTABLE-README.txt",
        package_dir / "README-FIRST-TRY.txt",
    )
    shutil.copy2(
        source_root / "packaging/windows/Start Vyro (classic graphics).cmd",
        package_dir / "Start Vyro (classic graphics).cmd",
    )
    if build_info is not None:
        (package_dir / "BUILD-INFO.txt").write_text(build_info)
    issues = _load_windows_inspect().missing_bundled_dependencies(
        package_dir, "vyro.exe"
    )
    if issues:
        raise SystemExit("windows-package: runtime dependency check failed:\n  " + "\n  ".join(issues))


def build_zip(package_dir: Path, out: Path):
    if out.exists():
        out.unlink()
    with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as zf:
        for path in sorted(package_dir.rglob("*")):
            if path.is_file():
                # Files at the root: the 0.8.1 and 0.8.2 updaters copy the archive
                # as it is over the install folder, so a wrapping folder made them
                # install into <folder>\VYRO and restart the old version forever.
                arc = path.relative_to(package_dir)
                info = zipfile.ZipInfo(arc.as_posix(), date_time=(2026, 1, 1, 0, 0, 0))
                info.compress_type = zipfile.ZIP_DEFLATED
                info.external_attr = 0o100644 << 16
                zf.writestr(info, path.read_bytes())


def normalize_mtimes(package_dir: Path, timestamp: float = 1767225600.0) -> None:
    """Fixed mtimes so NSIS embeds identical timestamps in the installer."""
    for path in sorted(package_dir.rglob("*"), reverse=True):
        try:
            path.touch()
            __import__("os").utime(path, (timestamp, timestamp))
        except OSError:
            pass
    try:
        __import__("os").utime(package_dir, (timestamp, timestamp))
    except OSError:
        pass


def build_nsis(package_dir: Path, out: Path, version: str, makensis: Path, nsis_dir: Path, source_root: Path | None = None):
    source_root = source_root or ROOT
    normalize_mtimes(package_dir)
    cmd = [
        str(makensis),
        f"-DPACKAGE_DIR={package_dir}",
        f"-DOUT_FILE={out}",
        f"-DAPP_VERSION={version}",
        str(source_root / "packaging/windows/vyro.nsi"),
    ]
    env = dict(__import__("os").environ)
    env["NSISDIR"] = str(nsis_dir)
    result = subprocess.run(cmd, env=env, capture_output=True, text=True)
    if result.returncode != 0:
        print(result.stdout, file=sys.stderr)
        print(result.stderr, file=sys.stderr)
        raise SystemExit(f"makensis failed with {result.returncode}")


def git_state(source_dir: Path):
    try:
        commit = subprocess.check_output(
            ["git", "rev-parse", "HEAD"], cwd=source_dir, text=True, stderr=subprocess.DEVNULL
        ).strip()
        dirty_lines = subprocess.check_output(
            ["git", "status", "--porcelain"], cwd=source_dir, text=True, stderr=subprocess.DEVNULL
        ).splitlines()
        return commit, dirty_lines
    except Exception as error:  # noqa: BLE001
        return "unknown", [f"git error: {error}"]


BUILD_LABEL = "Standard build"


def build_exe(source_dir: Path, target: str, out: Path) -> tuple[Path, dict]:
    """Builds the app from one clean commit under /tmp/ytm-local.lock.

    All workspace sources are touched once while holding the lock; the executable is
    copied out of the shared target directory before the lock is released.
    """
    commit, dirty = git_state(source_dir)
    try:
        branch = subprocess.check_output(
            ["git", "rev-parse", "--abbrev-ref", "HEAD"], cwd=source_dir, text=True,
            stderr=subprocess.DEVNULL,
        ).strip()
    except Exception:  # noqa: BLE001
        branch = "unknown"
    stamp = datetime.now(timezone.utc).isoformat()
    base_env = dict(os.environ)
    base_env.setdefault("CARGO_BUILD_JOBS", "1")
    target_dir = Path(base_env.get("CARGO_TARGET_DIR") or (Path.home() / ".cache/ytm-target"))
    base_env["CARGO_TARGET_DIR"] = str(target_dir)
    base_env.setdefault("TMPDIR", str(Path(tempfile.gettempdir())))
    remap_flags = [
        f"--remap-path-prefix={source_dir}=vyro",
        f"--remap-path-prefix={Path.home()}=build",
        "--remap-path-prefix=/tmp=tmp",
    ]
    existing_rustflags = base_env.get("RUSTFLAGS", "")
    remap_extra = " ".join(flag for flag in remap_flags if flag not in existing_rustflags)
    if remap_extra:
        base_env["RUSTFLAGS"] = (existing_rustflags + " " + remap_extra).strip()
    if target == "x86_64-pc-windows-gnu":
        tool = Path.home() / ".local/opt/ytm-toolchains/llvm-mingw-20261215-ucrt-ubuntu-22.04-aarch64"
        compat = Path.home() / ".local/opt/ytm-toolchains/mingw-compat-aarch64"
        if tool.is_dir():
            base_env["PATH"] = f"{tool / 'bin'}:{base_env.get('PATH', '')}"
            base_env.setdefault("CC_x86_64_pc_windows_gnu", "x86_64-w64-mingw32-clang")
            base_env.setdefault("CXX_x86_64_pc_windows_gnu", "x86_64-w64-mingw32-clang++")
            base_env.setdefault("AR_x86_64_pc_windows_gnu", "x86_64-w64-mingw32-ar")
            base_env.setdefault("CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER", "x86_64-w64-mingw32-clang")
            if compat.is_dir() and "-L native=" not in base_env.get("RUSTFLAGS", ""):
                base_env["RUSTFLAGS"] = (base_env.get("RUSTFLAGS", "") + f" -L native={compat}").strip()
        timestamp_flag = "-C link-arg=-Wl,--no-insert-timestamp"
        if timestamp_flag not in base_env.get("RUSTFLAGS", ""):
            base_env["RUSTFLAGS"] = (base_env.get("RUSTFLAGS", "") + " " + timestamp_flag).strip()
        c_map = (
            f"-ffile-prefix-map={source_dir}=vyro "
            f"-ffile-prefix-map={Path.home()}=build -fmacro-prefix-map={Path.home()}=build"
        )
        for key in ("CFLAGS_x86_64_pc_windows_gnu", "CXXFLAGS_x86_64_pc_windows_gnu"):
            if c_map not in base_env.get(key, ""):
                base_env[key] = (base_env.get(key, "") + " " + c_map).strip()
    lock_path = Path(base_env.get("YTMD_BUILD_LOCK", "/tmp/ytm-local.lock"))
    out.mkdir(parents=True, exist_ok=True)
    with lock_path.open("a+") as lock:
        fcntl.flock(lock.fileno(), fcntl.LOCK_EX)
        try:
            subprocess.run(
                [
                    "find", "crates", "-type", "f", "(", "-name", "*.rs", "-o", "-name", "*.toml",
                    "-o", "-name", "*.js", "-o", "-name", "*.css", ")", "-exec", "touch", "{}", "+",
                ],
                cwd=source_dir,
                check=True,
            )
            for extra in ("Cargo.toml", "Cargo.lock", "crates/ytm-app/build.rs"):
                path = source_dir / extra
                if path.exists():
                    path.touch()
            env = dict(base_env)
            env["YTMD_BUILD_VARIANT"] = BUILD_LABEL
            env["YTMD_GIT_BRANCH"] = f"{branch} [{BUILD_LABEL}]"
            print(
                f"windows-package: locked rebuild at {commit} ({'dirty' if dirty else 'clean'})",
                flush=True,
            )
            result = subprocess.run(
                ["cargo", "build", "--release", "--target", target, "-p", "ytm-app"],
                cwd=source_dir, env=env, text=True, capture_output=True,
            )
            if result.returncode != 0:
                print(result.stdout, file=sys.stderr)
                print(result.stderr, file=sys.stderr)
                raise SystemExit(f"cargo build failed with {result.returncode}")
            built = (
                target_dir / target / "release" / "vyro.exe"
                if target.endswith("windows-gnu")
                else target_dir / target / "release" / "vyro"
            )
            if not built.is_file():
                raise SystemExit(f"built exe not found at {built}")
            local_exe = out / "vyro.exe"
            shutil.copy2(built, local_exe)
        finally:
            fcntl.flock(lock.fileno(), fcntl.LOCK_UN)
    record = {
        "built_at": stamp,
        "commit": commit,
        "dirty": bool(dirty),
        "dirty_files": dirty,
        "clean": not dirty,
        "target": target,
        "source": source_dir.name,
        "rebuilt": True,
        "exe_sha256": sha256(local_exe),
        "exe_bytes": local_exe.stat().st_size,
    }
    return local_exe, record


def workspace_version(source_dir: Path) -> str:
    import tomllib

    with (source_dir / "Cargo.toml").open("rb") as manifest:
        return tomllib.load(manifest)["workspace"]["package"]["version"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--exe",
        help="prebuilt exe (only with --no-rebuild; normal packaging rebuilds from source)",
    )
    parser.add_argument(
        "--no-rebuild",
        action="store_true",
        help="use --exe without a locked workspace rebuild (tests only; not for release)",
    )
    parser.add_argument("--target", default="x86_64-pc-windows-gnu")
    parser.add_argument("--source-dir", default=str(ROOT))
    parser.add_argument("--loader", required=True, help="x64 WebView2Loader.dll (used by sign-in)")
    parser.add_argument("--out", required=True)
    parser.add_argument("--version", help="default: the workspace Cargo version")
    parser.add_argument("--makensis", help="path to makensis (skip installer if absent)")
    parser.add_argument("--nsis-root", help="extracted NSIS root containing usr/bin and usr/share/nsis")
    parser.add_argument("--no-installer", action="store_true")
    args = parser.parse_args()

    loader = Path(args.loader)
    if not loader.is_file():
        raise SystemExit(f"WebView2Loader.dll not found: {loader}")
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    source_dir = Path(args.source_dir).resolve()
    args.version = args.version or workspace_version(source_dir)
    if args.no_rebuild:
        if not args.exe:
            raise SystemExit("--no-rebuild requires --exe")
        given = Path(args.exe)
        if not given.is_file():
            raise SystemExit(f"exe not found: {given}")
        commit, dirty = git_state(source_dir)
        exe = out / "vyro.exe"
        shutil.copy2(given, exe)
        record = {
            "built_at": datetime.now(timezone.utc).isoformat(),
            "commit": commit,
            "dirty": bool(dirty),
            "dirty_files": dirty,
            "clean": not dirty,
            "target": args.target,
            "source": source_dir.name,
            "rebuilt": False,
            "exe_sha256": sha256(exe),
            "exe_bytes": exe.stat().st_size,
        }
    else:
        exe, record = build_exe(source_dir, args.target, out)
    record["clean"] = not record["dirty"]
    record_json = out / "BUILD-RECORD.json"
    record_json.write_text(json.dumps(record, indent=2) + "\n")
    notices = out / "THIRD-PARTY-NOTICES.txt"
    notices_result = subprocess.run(
        [
            sys.executable,
            str(source_dir / "scripts/generate-third-party-notices.py") if (source_dir / "scripts/generate-third-party-notices.py").is_file() else str(ROOT / "scripts/generate-third-party-notices.py"),
            "--source-dir",
            str(source_dir),
            "--out",
            str(notices),
        ],
        text=True,
        capture_output=True,
    )
    if notices_result.returncode != 0:
        print(notices_result.stdout, file=sys.stderr)
        print(notices_result.stderr, file=sys.stderr)
        raise SystemExit("third-party notices generation failed")
    build_info = (
        f"Vyro Windows build\n"
        f"commit: {record['commit']}\n"
        f"clean: {str(record['clean']).lower()}\n"
        f"dirty: {str(record['dirty']).lower()}\n"
        f"rebuilt: {str(record.get('rebuilt', False)).lower()}\n"
        f"target: {record['target']}\n"
        f"exe_sha256: {record['exe_sha256']}\n"
    )
    package_dir = out / "VYRO"
    stage(package_dir, exe, loader, build_info=build_info, notices=notices, source_root=source_dir)
    portable = out / f"VYRO-{args.version}-windows-x64-portable.zip"
    build_zip(package_dir, portable)
    print(f"windows-package: {portable} ({portable.stat().st_size} bytes, sha256 {sha256(portable)})")
    if not args.no_installer:
        if not args.makensis:
            print("windows-package: no --makensis; skipped NSIS installer")
        else:
            makensis = Path(args.makensis)
            nsis_root = Path(args.nsis_root) if args.nsis_root else Path("/usr")
            nsis_dir = (
                nsis_root / "usr/share/nsis" if (nsis_root / "usr/share/nsis").is_dir() else nsis_root
            )
            installer = out / f"VYRO-{args.version}-windows-x64-setup.exe"
            build_nsis(package_dir, installer, args.version, makensis, nsis_dir, source_dir)
            print(
                f"windows-package: {installer} ({installer.stat().st_size} bytes,"
                f" sha256 {sha256(installer)})"
            )
    return 0


if __name__ == "__main__":
    sys.exit(main())
