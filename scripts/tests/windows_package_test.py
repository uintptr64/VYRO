#!/usr/bin/env python3
"""Static + artifact checks for the Windows-only packaging path."""
import argparse
import importlib.util
import shutil
import subprocess
import sys
import tempfile
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent.parent


def _load_windows_inspect():
    spec = importlib.util.spec_from_file_location(
        "windows_inspect", ROOT / "scripts" / "windows-inspect.py"
    )
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def _wrapped_zip_failures(failures):
    """The portable zip never gets a wrapping folder: the 0.8.1 and 0.8.2
    updaters copy it as it is over the install folder (they would loop)."""
    spec = importlib.util.spec_from_file_location(
        "windows_package", ROOT / "scripts" / "windows-package.py"
    )
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    with tempfile.TemporaryDirectory() as tmp:
        package = Path(tmp) / "VYRO"
        (package / "assets").mkdir(parents=True)
        (package / "vyro.exe").write_bytes(b"x")
        (package / "assets" / "tray.ico").write_bytes(b"x")
        out = Path(tmp) / "portable.zip"
        module.build_zip(package, out)
        with zipfile.ZipFile(out) as zf:
            names = sorted(zf.namelist())
    if names != ["assets/tray.ico", "vyro.exe"]:
        failures.append(f"portable zip layout is not flat: {names}")


def _load_privacy():
    spec = importlib.util.spec_from_file_location("privacy_check", ROOT / "scripts" / "privacy_check.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def _validate_bundle(package_dir, failures, label, exe_name="vyro.exe"):
    wi = _load_windows_inspect()
    issues = wi.missing_bundled_dependencies(package_dir, exe_name)
    for issue in issues:
        failures.append(f"{label}: {issue}")
    if not (package_dir / "WebView2Loader.dll").is_file():
        failures.append(f"{label}: WebView2Loader.dll (for sign-in) is missing")
    for notice in ("WEBVIEW2-LICENSE.txt", "WEBVIEW2-NOTICE.txt", "THIRD-PARTY-NOTICES.txt"):
        path = package_dir / notice
        if not path.is_file():
            failures.append(f"{label}: missing {notice}")

    notices = package_dir / "THIRD-PARTY-NOTICES.txt"
    if notices.is_file():
        text = notices.read_text(encoding="utf-8", errors="replace")
        for needle in (
            "Inter",
            "Open Sans",
            "Material Symbols Rounded",
            "Apache License 2.0",
            "SIL Open Font License",
            "serde",
            "egui",
        ):
            if needle not in text:
                failures.append(f"{label}: THIRD-PARTY-NOTICES.txt missing {needle!r}")
    # The checker must never treat llvm-mingw/MSVC runtime DLLs as Windows system files.
    for system_dll in ("avrt.dll", "mmdevapi.dll", "propsys.dll", "dcomp.dll", "api-ms-win-shcore-scaling-l1-1-1.dll"):
        if not wi.is_system_dll(system_dll):
            failures.append(f"{label}: checker wrongly rejects Windows system DLL {system_dll}")
    if wi.is_system_dll("unknown-third-party.dll"):
        failures.append(f"{label}: checker wrongly treats unknown DLL unknown-third-party.dll as a system DLL")
    for runtime_dll in (
        "libunwind.dll", "libc++.dll", "libgcc_s_seh-1.dll", "libstdc++-6.dll",
        "libwinpthread-1.dll", "VCRUNTIME140.dll",
    ):
        if wi.is_system_dll(runtime_dll):
            failures.append(f"{label}: checker wrongly treats {runtime_dll} as a system DLL")
    rescue = package_dir / "Start Vyro (classic graphics).cmd"
    if not rescue.is_file():
        failures.append(f"{label}: missing Start Vyro (classic graphics).cmd")
    else:
        text = rescue.read_text(encoding="ascii", errors="replace")
        for needle in ("%~dp0vyro.exe", "--present=window", 'cd /d "%~dp0"', "exit /b"):
            if needle not in text:
                failures.append(f"{label}: rescue starter missing {needle!r}")
        if "runas" in text.lower() or "elevate" in text.lower():
            failures.append(f"{label}: rescue starter must not request admin rights")


def _find_sevenzip(explicit):
    if explicit:
        return explicit
    for name in ("7z", "7zz", "7za"):
        path = shutil.which(name)
        if path:
            return path
    return None


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--exe")
    parser.add_argument("--zip")
    parser.add_argument("--installer")
    parser.add_argument("--sevenzip", help="path to 7z/7zz for installer content extraction")
    args = parser.parse_args()
    failures = []
    privacy_targets = [p for p in (args.exe, args.zip, args.installer) if p]

    # Only the sign-in crate may use WebView2 (it loads the loader on demand;
    # --exe additionally checks that the exe does not import it).
    for manifest in sorted((ROOT / "crates").glob("*/Cargo.toml")):
        text = manifest.read_text()
        if manifest.parent.name != "ytm-signin" and any(
            name in text for name in ("webview2", "wry", "webkit2gtk")
        ):
            failures.append(f"{manifest.parent.name} must not depend on a web view")
    nsi = (ROOT / "packaging/windows/vyro.nsi").read_text()
    for needle in [
        "RequestExecutionLevel user",
        r'InstallDir "$LOCALAPPDATA\Programs\VYRO"',
        'Section /o "Register ytmd:// protocol handler (optional)" SecProtocol',
        "Uninstall",
        "DeleteRegKey HKCU \"Software\\Classes\\ytmd\"",
        "PreviousProtocolCommand",
        "restore_protocol:",
        "MessageBox MB_YESNO",
        "keep_user_data:",
        "protocol_ours:",
        "vyro.exe",
    ]:
        if needle not in nsi:
            failures.append(f"NSIS script missing: {needle}")
    if "requireAdministrator" in nsi:
        failures.append("NSIS script requests admin")
    for required in [
        "--ytm-installer-install-shortcut",
        "InstallStartMenuShortcut",
        "RemoveStartMenuShortcut",
        "--ytm-installer-remove-shortcut",
        "--ytm-installer-check-running",
        "--ytm-installer-close-running",
        "VYRO.Desktop",
        "PKEY_APP_USER_MODEL_ID",
    ]:
        helper = "\n".join([
            (ROOT / "crates/ytm-os/src/windows_impl/installer_helper.rs").read_text(),
            (ROOT / "crates/ytm-app/src/main.rs").read_text(),
            (ROOT / "crates/ytm-ui/src/windows/settings.rs").read_text(),
            (ROOT / "crates/ytm-app/src/driver.rs").read_text(),
            (ROOT / "crates/ytm-core/src/identity.rs").read_text(),
        ])
        if required not in helper:
            failures.append(f"installer helper missing {required}")
    # Installer safety and lifecycle checks (independent installer review).
    for needle in [
        "!define MUI_DIRECTORYPAGE_VERIFYONLEAVE",
        "!define MUI_PAGE_CUSTOMFUNCTION_LEAVE DirectoryLeave",
        "Function CheckInstallDir",
        "GetInstDirError",
        "FindFirst",
        "Goto reject_nonempty_dir",
        "File /oname=$PLUGINSDIR\\vyro.exe",
        '"$HelperExe" --ytm-installer-check-running "$TargetExe"',
        '"$HelperExe" --ytm-installer-close-running "$TargetExe"',
        "nsExec::ExecToStack /TIMEOUT=15000",
        "!macro DeleteInstalledFiles",
        '!insertmacro DeleteInstalledFiles "$INSTDIR"',
        '!insertmacro RemoveInstalledDirs "$INSTDIR"',
        "MB_DEFBUTTON2",
        "/SD IDNO IDNO keep_user_data",
        'DeleteRegValue HKCU "Software\\Microsoft\\Windows\\CurrentVersion\\Run" "vyro"',
    ]:
        if needle not in nsi:
            failures.append(f"NSIS installer safety check missing: {needle}")
    if 'RMDir /r "$INSTDIR"' in nsi:
        failures.append("NSIS uninstaller still recursively deletes $INSTDIR")
    if 'StrCpy $R0 "${PACKAGE_DIR}\\vyro.exe"' in nsi:
        failures.append("NSIS still invokes the build-time package path as the running-app helper")
    # Deleting files an older install left behind is fine; checking is not.
    for gone in ("CheckWebView2", "EdgeUpdate", "/silent /install"):
        if gone in nsi:
            failures.append(f"NSIS must not check or install the WebView2 runtime ({gone})")
    readme = (ROOT / "packaging/windows/WINDOWS-README.txt").read_text()
    if "not code-signed" not in readme or "More info" not in readme or "Run anyway" not in readme:
        failures.append("WINDOWS-README.txt must explain the unsigned SmartScreen warning")
    helper_source = (ROOT / "crates/ytm-os/src/windows_impl/installer_helper.rs").read_text()
    for needle in [
        "ProcessIdToSessionId",
        "CreateToolhelp32Snapshot",
        "Process32FirstW",
        "Process32NextW",
        "QueryFullProcessImageNameW",
        "canonical_or_normalized",
        "paths_match",
        "SHGetKnownFolderPath",
        "FOLDERID_Programs",
        "wide_os",
        "CoInitializeEx",
        "CoUninitialize",
        "hr.is_err()",
        "installer_quit_message",
        "WM_CLOSE",
        "IsWindowVisible",
        "GetClassNameW",
    ]:
        if needle not in helper_source:
            failures.append(f"installer helper safety check missing: {needle}")
    if ".file_name()" in helper_source:
        failures.append("installer helper must match running processes by full path, not file name")
    main_source = (ROOT / "crates/ytm-app/src/main.rs").read_text()
    for needle in [
        "running_instances_at",
        "close_running_instances_at",
        "args_os",
        "installer_target",
    ]:
        if needle not in main_source:
            failures.append(f"installer helper CLI missing: {needle}")
    if "Call un.CheckRunningApp" not in nsi:
        failures.append("NSIS uninstaller must check/close running app")
    if any(line.strip().startswith("File /r") for line in nsi.splitlines()):
        failures.append("NSIS must copy an explicit file list, not File /r")
    exe_copy = 'File /oname=vyro.exe.new "${PACKAGE_DIR}/vyro.exe"'
    if exe_copy not in nsi:
        failures.append("NSIS must stage the executable beside the old one before swapping")
    elif "Call CheckRunningApp" not in nsi or nsi.index("Call CheckRunningApp") > nsi.index(exe_copy):
        failures.append("NSIS must check/close running app before replacing files")
    for staged in [
        "vyro.ico",
        "LICENSE",
        "WebView2Loader.dll",
        "WEBVIEW2-NOTICE.txt",
        "WEBVIEW2-LICENSE.txt",
        "THIRD-PARTY-NOTICES.txt",
        "README.md",
        "WINDOWS-README.txt",
        "Start Vyro (classic graphics).cmd",
        "assets/vyro.png",
        "assets/tray.ico",
        "assets/tray-light.ico",
        "assets/controls/play-button.png",
    ]:
        if f'File "${{PACKAGE_DIR}}/{staged}"' not in nsi:
            failures.append(f"NSIS explicit copy list missing {staged}")
    if 'Delete "${BASE}\\Start Vyro (classic graphics).cmd"' not in nsi:
        failures.append("uninstaller must remove Start Vyro (classic graphics).cmd")
    for staged in ["vyro.exe.new", "vyro.exe.old"]:
        if f'Delete "${{BASE}}\\{staged}"' not in nsi:
            failures.append(f"uninstaller must remove leftover {staged}")
    if "youtube-music-desktop-app" in nsi:
        failures.append("NSIS must never target the old Electron app executable")
    for line in nsi.splitlines():
        text = line.strip()
        if text.startswith('WriteRegStr HKCU "Software\\Classes\\ytmd\\shell\\open\\command"') and "vyro.cmd" in text:
            failures.append("NSIS still registers the console cmd launcher for ytmd://")
        if text.startswith("CreateShortCut") and "vyro.cmd" in text:
            failures.append("NSIS still creates a shortcut to the cmd launcher")
    plain = 'CreateShortCut "$SMPROGRAMS\\${APP_NAME}\\${APP_NAME}.lnk" "$INSTDIR\\vyro.exe"'
    if plain not in nsi:
        failures.append("NSIS must create a plain Start-menu shortcut when the helper fails")
    if "--ytm-installer-remove-shortcut" not in nsi:
        failures.append("uninstaller must remove the Start-menu shortcut via helper")
    for doc in ("docs/USER-GUIDE.md", "packaging/windows/PORTABLE-README.txt", "packaging/windows/WINDOWS-README.txt"):
        text = (ROOT / doc).read_text()
        if "vyro.cmd" in text:
            failures.append(f"{doc} still mentions the removed vyro.cmd launcher")
    notices = ROOT / "packaging/windows/THIRD-PARTY-NOTICES.txt"
    notices_text = notices.read_text(encoding="utf-8", errors="replace") if notices.is_file() else ""
    if "[email omitted]" in notices_text:
        failures.append("THIRD-PARTY-NOTICES.txt must keep licence texts verbatim (found [email omitted])")
    if notices_text:
        apache = (ROOT / "packaging/licenses/Apache-2.0.txt").read_text(encoding="utf-8", errors="replace").strip()
        if apache not in notices_text:
            failures.append("THIRD-PARTY-NOTICES.txt did not copy Apache-2.0.txt verbatim")
        import glob
        candidate = None
        for lic in sorted(glob.glob(str(Path.home() / ".cargo/registry/src" / "*" / "*" / "LICENSE*"))):
            try:
                text = Path(lic).read_text(encoding="utf-8", errors="replace").strip()
            except OSError:
                continue
            if "@" in text and text in notices_text:
                candidate = text
                break
        if candidate is None:
            failures.append("THIRD-PARTY-NOTICES.txt does not contain any verbatim crate licence text with an upstream email")
        with tempfile.TemporaryDirectory() as tmp:
            fresh = Path(tmp) / "THIRD-PARTY-NOTICES.txt"
            result = subprocess.run(
                [sys.executable, str(ROOT / "scripts/generate-third-party-notices.py"), "--source-dir", str(ROOT), "--out", str(fresh)],
                capture_output=True, text=True,
            )
            if result.returncode != 0:
                failures.append("third-party notices generation failed: " + result.stderr.strip()[:200])
            elif not fresh.is_file() or fresh.read_bytes() != notices.read_bytes():
                failures.append("THIRD-PARTY-NOTICES.txt is out of date with Cargo.lock; run: python3 scripts/generate-third-party-notices.py --source-dir . --out packaging/windows/THIRD-PARTY-NOTICES.txt")
            else:
                # A patched third-party crate under third_party/ stays listed with its
                # upstream URL, the modified note and its full licence text; our own
                # workspace crates stay out.
                generated = fresh.read_text(encoding="utf-8", errors="replace")
                winit_line = next(
                    (line for line in generated.splitlines() if line.startswith("- winit ")),
                    "",
                )
                for needle in (
                    "https://github.com/rust-windowing/winit",
                    "modified, see third_party/winit",
                    "Apache-2.0",
                ):
                    if needle not in winit_line:
                        failures.append(
                            f"third-party notices winit entry missing {needle!r}: {winit_line!r}"
                        )
                if "----- winit 0.30.13 — LICENSE -----" not in generated:
                    failures.append("third-party notices missing winit licence text")
                else:
                    licence = (ROOT / "third_party/winit/LICENSE").read_text(
                        encoding="utf-8", errors="replace"
                    ).strip()
                    if licence not in generated:
                        failures.append("third-party notices did not copy third_party/winit/LICENSE verbatim")
                for own in ("ytm-app", "ytm-core", "ytm-ui", "ytm-os", "ytm-store"):
                    if any(line.startswith(f"- {own} ") for line in generated.splitlines()):
                        failures.append(f"third-party notices wrongly lists own crate {own}")
    # Protocol registry entries must live inside the optional section (after it starts,
    # before the uninstall section).
    package_script = (ROOT / "scripts/windows-package.py").read_text()
    for needle in [
        "fcntl.flock", "find", "--porcelain", "BUILD-RECORD.json", "BUILD-INFO.txt",
        "--no-insert-timestamp", "THIRD-PARTY-NOTICES",
        "normalize_mtimes", "-ffile-prefix-map",
    ]:
        if needle not in package_script:
            failures.append(f"windows-package.py missing rebuild record check: {needle}")
    proto_start = nsi.index('Section /o "Register ytmd:// protocol handler')
    proto_end = nsi.index("SectionEnd", proto_start)
    if "Software\\Classes\\ytmd" not in nsi[proto_start:proto_end]:
        failures.append("protocol registry write is not in the optional section")

    if args.exe:
        result = subprocess.run(
            [sys.executable, str(ROOT / "scripts/windows-inspect.py"), args.exe],
            capture_output=True,
            text=True,
        )
        print(result.stdout, end="")
        if result.returncode != 0:
            print(result.stderr, end="", file=sys.stderr)
            failures.append("windows-inspect failed")
    _wrapped_zip_failures(failures)
    required = {
        "vyro.exe",
        "vyro.ico",
        "assets/tray.ico",
        "assets/tray-light.ico",
        "assets/controls/play-button.png",
        "WINDOWS-README.txt",
        "LICENSE",
        "THIRD-PARTY-NOTICES.txt",
        "BUILD-INFO.txt",
        "Start Vyro (classic graphics).cmd",
    }
    if args.zip:
        with zipfile.ZipFile(args.zip) as zf:
            names = set(zf.namelist())
            if any(name.split("/")[0] == "VYRO" for name in names):
                failures.append("portable zip has a wrapping Vyro/ folder")
            missing = sorted(name for name in required if name not in names)
            if missing:
                failures.append(f"portable zip missing {missing}")
            with tempfile.TemporaryDirectory() as tmp:
                zf.extractall(tmp)
                # No wrapping folder: old updaters depend on it (see build_zip).
                package_dir = Path(tmp)
                if package_dir.is_dir():
                    privacy_targets.append(str(package_dir))
                    _validate_bundle(package_dir, failures, "portable zip")
    if args.installer:
        installer_path = Path(args.installer)
        if not installer_path.is_file():
            failures.append(f"installer not found: {installer_path}")
            data = b""
        else:
            data = installer_path.read_bytes()
        if data[:2] != b"MZ":
            failures.append("installer is not a PE executable")
        if len(data) < 1_000_000:
            failures.append("installer suspiciously small")
        sevenzip = _find_sevenzip(args.sevenzip)
        if not data:
            pass
        elif sevenzip is None:
            print("windows_package_test: 7z not available; skipped installer content extraction")
        else:
            with tempfile.TemporaryDirectory() as tmp:
                result = subprocess.run(
                    [sevenzip, "x", "-y", f"-o{tmp}", args.installer],
                    capture_output=True,
                    text=True,
                )
                if result.returncode != 0:
                    failures.append(f"7z extraction of installer failed: {result.stderr.strip()}")
                else:
                    # The installer embeds the helper executable under $PLUGINSDIR and
                    # stages the app executable as vyro.exe.new (renamed
                    # after a successful copy); validate the actual installed package
                    # folder (identified by WINDOWS-README.txt).
                    package_dirs = [
                        path.parent
                        for path in Path(tmp).rglob("WINDOWS-README.txt")
                        if (path.parent / "LICENSE").is_file()
                    ]
                    if not package_dirs:
                        failures.append("installer 7z extraction has no package folder")
                    else:
                        package_dir = package_dirs[0]
                        privacy_targets.append(str(package_dir))
                        exe_name = (
                            "vyro.exe"
                            if (package_dir / "vyro.exe").is_file()
                            else "vyro.exe.new"
                        )
                        if not (package_dir / exe_name).is_file():
                            failures.append("installer 7z extraction has no app executable")
                        missing = sorted(
                            name
                            for name in required
                            if name != "vyro.exe"
                            and not (package_dir / name).is_file()
                        )
                        if missing:
                            failures.append(f"installer missing {missing}")
                        _validate_bundle(package_dir, failures, "installer", exe_name=exe_name)

    privacy = _load_privacy()
    failures.extend(privacy.scan_paths(privacy_targets, privacy.machine_identifiers(ROOT)))
    if failures:
        for failure in failures:
            print(f"FAIL: {failure}", file=sys.stderr)
        return 1
    print("windows_package_test: OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
