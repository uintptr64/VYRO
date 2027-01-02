#!/usr/bin/env python3
"""Inspect a built vyro Windows .exe without Windows or the Windows SDK.

Checks PE32+ x86-64, GUI subsystem (no console), imported DLLs, embedded icon and
group icon, VERSIONINFO strings/numbers, and the application manifest
(PerMonitorV2, longPathAware, asInvoker/no admin).
"""
import argparse
import struct
import sys
from pathlib import Path


class PE:
    def __init__(self, data):
        self.data = data
        if data[:2] != b"MZ":
            raise ValueError("not a PE file (missing MZ)")
        pe = struct.unpack_from("<I", data, 0x3C)[0]
        if data[pe : pe + 4] != b"PE\0\0":
            raise ValueError("missing PE signature")
        self.pe = pe
        coff = pe + 4
        machine, nsections, _, _, _, opt_size, _ = struct.unpack_from("<HHIIIHH", data, coff)
        self.machine = machine
        self.nsections = nsections
        self.opt = coff + 20
        self.opt_size = opt_size
        self.magic = struct.unpack_from("<H", data, self.opt)[0]
        if self.magic != 0x20B:
            raise ValueError(f"not PE32+ (magic {self.magic:#x})")
        self.subsystem = struct.unpack_from("<H", data, self.opt + 68)[0]
        self.dll_characteristics = struct.unpack_from("<H", data, self.opt + 70)[0]
        num_dirs = struct.unpack_from("<I", data, self.opt + 108)[0]
        self.dirs = []
        for i in range(min(num_dirs, 16)):
            rva, size = struct.unpack_from("<II", data, self.opt + 112 + i * 8)
            self.dirs.append((rva, size))
        sec = self.opt + opt_size
        self.sections = []
        for i in range(nsections):
            off = sec + i * 40
            name = data[off : off + 8].rstrip(b"\0").decode("ascii", "replace")
            vsize, va, raw_size, raw_ptr = struct.unpack_from("<IIII", data, off + 8)
            self.sections.append((name, va, max(vsize, raw_size), raw_ptr))

    def offset(self, rva):
        for _name, va, size, raw_ptr in self.sections:
            if va <= rva < va + size:
                return raw_ptr + (rva - va)
        raise ValueError(f"RVA {rva:#x} not in any section")

    def cstr(self, rva):
        off = self.offset(rva)
        end = self.data.index(b"\0", off)
        return self.data[off:end].decode("ascii", "replace")

    def imports(self):
        if len(self.dirs) <= 1 or self.dirs[1][0] == 0:
            return []
        off = self.offset(self.dirs[1][0])
        result = []
        while True:
            fields = struct.unpack_from("<IIIII", self.data, off)
            if not any(fields):
                break
            result.append(self.cstr(fields[3]))
            off += 20
        return result

    def delay_imports(self):
        if len(self.dirs) <= 13 or self.dirs[13][0] == 0:
            return []
        off = self.offset(self.dirs[13][0])
        result = []
        while True:
            fields = struct.unpack_from("<IIIIIIII", self.data, off)
            if not any(fields):
                break
            result.append(self.cstr(fields[1]))
            off += 32
        return result

    def resources(self):
        if len(self.dirs) <= 2 or self.dirs[2][0] == 0:
            return []
        base = self.dirs[2][0]
        out = []

        def walk(dir_rva, path):
            off = self.offset(dir_rva)
            named, ids = struct.unpack_from("<HH", self.data, off + 12)
            count = named + ids
            for i in range(count):
                name_id, child = struct.unpack_from("<II", self.data, off + 16 + i * 8)
                if name_id & 0x80000000:
                    name_off = self.offset(base + (name_id & 0x7FFFFFFF))
                    length = struct.unpack_from("<H", self.data, name_off)[0]
                    name = self.data[name_off + 2 : name_off + 2 + length * 2].decode("utf-16le")
                else:
                    name = name_id
                next_path = path + [name]
                if child & 0x80000000:
                    walk(base + (child & 0x7FFFFFFF), next_path)
                else:
                    data_off = self.offset(base + child)
                    rva, size, _cp, _res = struct.unpack_from("<IIII", self.data, data_off)
                    out.append((next_path, rva, size))

        walk(base, [])
        return out


# Windows system DLLs that ship with Windows 10/11 (or are API-set/virtual contracts).
# Anything outside this set and outside the bundle must be shipped next to the exe.
SYSTEM_DLLS = {
    "advapi32.dll", "bcrypt.dll", "bcryptprimitives.dll", "cabinet.dll", "cfgmgr32.dll",
    "combase.dll", "comctl32.dll", "comdlg32.dll", "credui.dll", "crypt32.dll",
    # In System32 on Windows 10 and 11; the Direct3D 11 renderer compiles its shaders.
    "d3dcompiler_47.dll",
    "d3d11.dll", "d3d12.dll", "dcomp.dll", "dnsapi.dll", "dwmapi.dll", "dxgi.dll", "gdi32.dll",
    "gdiplus.dll", "imm32.dll", "iphlpapi.dll", "kernel32.dll", "ksuser.dll",
    "avrt.dll", "mmdevapi.dll", "mpr.dll", "msimg32.dll", "mswsock.dll", "ncrypt.dll", "netapi32.dll", "ntdll.dll",
    "ole32.dll", "oleacc.dll", "oleaut32.dll", "opengl32.dll", "powrprof.dll",
    "propsys.dll", "psapi.dll", "rpcrt4.dll", "secur32.dll", "setupapi.dll",
    "shcore.dll", "shell32.dll", "shlwapi.dll", "ucrtbase.dll", "uiautomationcore.dll",
    "user32.dll", "userenv.dll", "uxtheme.dll", "version.dll", "winhttp.dll",
    "wininet.dll", "winmm.dll", "winspool.drv", "wintrust.dll", "ws2_32.dll",
    "wsock32.dll", "wtsapi32.dll", "microsoft.windows.cswinrt.dll",
}

FORBIDDEN_RUNTIME_PREFIXES = (
    "vcruntime", "msvcp", "ucrtbase", "libgcc", "libstdc++", "libwinpthread",
    "libunwind", "libc++", "concrt",
)


def workspace_version() -> tuple[int, int, int, int]:
    """The product version from the workspace manifest, as the exe's resource has it."""
    import tomllib

    manifest = Path(__file__).resolve().parent.parent / "Cargo.toml"
    with manifest.open("rb") as handle:
        text = tomllib.load(handle)["workspace"]["package"]["version"]
    major, minor, patch = (int(part) for part in text.split("."))
    return (major, minor, patch, 0)


def is_system_dll(name):
    lowered = name.lower()
    return (
        lowered in SYSTEM_DLLS
        or lowered.startswith("api-ms-win-")
        or lowered.startswith("ext-ms-win-")
    )


def missing_bundled_dependencies(root, entry):
    """Returns missing/forbidden/machine issues for the PE import closure under `root`."""
    root = Path(root)
    issues = []
    seen = set()
    pending = [root / entry]
    files_by_name = {}
    for path in root.iterdir():
        if path.is_file():
            files_by_name[path.name.lower()] = path
    while pending:
        path = pending.pop()
        key = path.name.lower()
        if key in seen:
            continue
        seen.add(key)
        try:
            pe = PE(path.read_bytes())
        except Exception as error:  # noqa: BLE001
            issues.append(f"{path.name}: not a valid PE32+ file ({error})")
            continue
        if pe.machine != 0x8664:
            issues.append(f"{path.name}: machine {pe.machine:#x}, expected x86-64 (0x8664)")
        imports = sorted(set(pe.imports()) | set(pe.delay_imports()))
        for dll in imports:
            lowered = dll.lower()
            if any(lowered.startswith(prefix) for prefix in FORBIDDEN_RUNTIME_PREFIXES):
                issues.append(f"{path.name} imports unsupported runtime DLL {dll}")
                continue
            if lowered in files_by_name:
                pending.append(files_by_name[lowered])
                continue
            if is_system_dll(dll):
                continue
            issues.append(f"{path.name} imports {dll}, which is not a Windows system DLL and is absent from {root}")
    return issues


def inspect(path):
    data = Path(path).read_bytes()
    pe = PE(data)
    issues = []
    if pe.machine != 0x8664:
        issues.append(f"machine is {pe.machine:#x}, expected x86-64 (0x8664)")
    if pe.subsystem != 2:
        issues.append(f"subsystem is {pe.subsystem}, expected Windows GUI (2)")

    imports = sorted(set(pe.imports()) | set(pe.delay_imports()))
    for dll in imports:
        lowered = dll.lower()
        if any(lowered.startswith(prefix) for prefix in FORBIDDEN_RUNTIME_PREFIXES):
            issues.append(f"unexpected runtime DLL import: {dll}")
        elif lowered == "webview2loader.dll":
            issues.append("WebView2Loader.dll is imported at startup; only sign-in may load it, on demand")
        elif not is_system_dll(dll):
            issues.append(f"unexpected non-system DLL import: {dll}")

    resources = pe.resources()
    types = {}
    for path_parts, rva, size in resources:
        kind = path_parts[0]
        types.setdefault(kind, []).append((path_parts, rva, size))
    if 3 not in types:
        issues.append("missing RT_ICON resource")
    if 14 not in types:
        issues.append("missing RT_GROUP_ICON resource")
    if 16 not in types:
        issues.append("missing RT_VERSION resource")
    if 24 not in types:
        issues.append("missing RT_MANIFEST resource")

    manifest = b""
    if 24 in types:
        _p, rva, size = types[24][0]
        off = pe.offset(rva)
        manifest = data[off : off + size]
    manifest_text = manifest.decode("utf-8", "replace")
    for needle in ("PerMonitorV2", "longPathAware", "asInvoker", "uiAccess=\"false\""):
        if needle not in manifest_text:
            issues.append(f"manifest is missing {needle}")
    if "requireAdministrator" in manifest_text:
        issues.append("manifest requests administrator privileges")

    version_strings = {}
    version_numbers = None
    if 16 in types:
        _p, rva, size = types[16][0]
        off = pe.offset(rva)
        raw = data[off : off + size]
        # Fixed file info signature 0xFEEF04BD.
        sig = raw.find(struct.pack("<I", 0xFEEF04BD))
        if sig >= 0 and len(raw) >= sig + 16:
            ms, ls, pms, pls = struct.unpack_from("<IIII", raw, sig + 8)
            version_numbers = (
                ms >> 16, ms & 0xFFFF, ls >> 16, ls & 0xFFFF,
                pms >> 16, pms & 0xFFFF, pls >> 16, pls & 0xFFFF,
            )
        # UTF-16LE key\0value\0 strings.
        text = raw.decode("utf-16le", "ignore")
        for key in ("CompanyName", "FileDescription", "FileVersion", "InternalName",
                    "OriginalFilename", "ProductName", "ProductVersion"):
            idx = text.find(key + "\0")
            if idx >= 0:
                rest = text[idx + len(key) + 1 :].lstrip("\0")
                version_strings[key] = rest.split("\0", 1)[0]
    for key in ("CompanyName", "FileDescription", "FileVersion", "ProductName", "ProductVersion"):
        if key not in version_strings:
            issues.append(f"version resource is missing {key}")
    if version_numbers is None:
        issues.append("version resource has no VS_FIXEDFILEINFO")
    else:
        if version_numbers[:4] != workspace_version():
            issues.append(f"file version is {version_numbers[:4]}, expected {workspace_version()}")

    return {
        "path": str(path),
        "bytes": len(data),
        "machine": pe.machine,
        "subsystem": pe.subsystem,
        "dll_characteristics": pe.dll_characteristics,
        "imports": imports,
        "delay_imports": sorted(set(pe.delay_imports())),
        "resource_types": sorted(types),
        "icon_entries": len(types.get(3, [])),
        "version_strings": version_strings,
        "version_numbers": version_numbers,
        "manifest_bytes": len(manifest),
        "issues": issues,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe")
    args = parser.parse_args()
    try:
        info = inspect(args.exe)
    except Exception as error:  # noqa: BLE001
        print(f"windows-inspect: {error}", file=sys.stderr)
        return 1
    print(f"file: {info['path']} ({info['bytes']} bytes)")
    print(f"machine: {info['machine']:#x} subsystem: {info['subsystem']} (2 = GUI/no console)")
    print(f"resources: {info['resource_types']} icons={info['icon_entries']}")
    print(f"version: {info['version_strings']} fixed={info['version_numbers']}")
    print(f"manifest: {info['manifest_bytes']} bytes")
    print("imports: " + ", ".join(info["imports"]))
    if info["issues"]:
        for issue in info["issues"]:
            print(f"FAIL: {issue}", file=sys.stderr)
        return 1
    print("windows-inspect: OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
