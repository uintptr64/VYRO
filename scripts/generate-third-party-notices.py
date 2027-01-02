#!/usr/bin/env python3
"""Generate packaging/windows/THIRD-PARTY-NOTICES.txt from cargo metadata plus license files.

Lists every external crate in the Windows x86_64 dependency graph, its version/license,
and includes the unique license texts shipped in the crate sources plus standard texts for
crates that declare a license in Cargo.toml without shipping the file. Patched third-party
crates vendored under third_party/ are listed as modified, with their upstream URL and
the license text read from their directory; our own workspace crates are left out.
"""
import argparse
import hashlib
import json
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source-dir", default=str(ROOT))
    parser.add_argument("--out", default=str(ROOT / "packaging/windows/THIRD-PARTY-NOTICES.txt"))
    parser.add_argument("--target", default="x86_64-pc-windows-gnu")
    args = parser.parse_args()
    source_dir = Path(args.source_dir).resolve()
    out = Path(args.out)
    meta = json.loads(
        subprocess.check_output(
            ["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", args.target],
            cwd=source_dir,
            text=True,
        )
    )
    def third_party_path(package):
        if package.get("source") is not None:
            return None
        try:
            rel = Path(package["manifest_path"]).resolve().parent.relative_to(source_dir)
        except ValueError:
            return None
        return rel if len(rel.parts) >= 2 and rel.parts[0] == "third_party" else None

    packages = [
        p for p in meta["packages"] if p.get("source") is not None or third_party_path(p)
    ]
    packages.sort(key=lambda p: (p["name"].lower(), p["version"]))
    texts = {}
    lines = [
        "Vyro — Third-party notices",
        "",
        "This file accompanies the Windows package. The application itself is licensed under",
        "GNU GPL-3.0-only (see LICENSE in the package root). Corresponding source code:",
        "the source archive supplied with this build, or ask whoever gave you the build.",
        "Based on YTMDesktop, GPL-3.0.",
        "",
        "Bundled Microsoft WebView2 Loader: see WEBVIEW2-LICENSE.txt and WEBVIEW2-NOTICE.txt.",
        "",
        "Bundled application fonts (in addition to the egui default font crate listed below):",
        "- Inter (Inter-Regular/Medium/SemiBold/Bold.ttf), Copyright 2016 The Inter Project Authors,",
        "  SIL Open Font License 1.1.",
        "- Open Sans (OpenSans-VariableFont_wdth,wght.ttf), Copyright 2020 The Open Sans Project Authors,",
        "  SIL Open Font License 1.1.",
        "- Material Symbols Rounded (MaterialSymbolsRounded-Outlined.ttf and MaterialSymbolsRounded-Filled.ttf),",
        "  Copyright 2026 Google LLC, Apache License 2.0. Subsets of the official variable font",
        "  (https://github.com/google/material-design-icons) instantiated at wght=400, opsz=24, GRAD=0",
        "  and FILL=0/1, limited to the interface icon glyphs; modified from the original only by",
        "  instancing and subsetting. The Apache License 2.0 text is included at the end of this file.",
        "The SIL Open Font License 1.1 text is included at the end of this file.",
        "",
        "External Rust crates in the Windows dependency graph (including build-time crates):",
        "",
    ]
    import re as _re
    for p in packages:
        authors = "; ".join(p.get("authors") or [])
        # Author-list emails are not part of a licence text; leave licence files verbatim.
        authors = _re.sub(r"\s*<?[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}>?", "", authors).strip()
        authors = authors or "not stated"
        repo = p.get("repository") or "not stated"
        patched = third_party_path(p)
        suffix = f" — modified, see {patched.as_posix()}" if patched else ""
        lines.append(
            f"- {p['name']} {p['version']} — {p.get('license') or 'not declared'} — "
            f"{repo} — {authors}{suffix}"
        )
        root = Path(p["manifest_path"]).parent
        if not root.is_dir():
            continue
        candidates = []
        for path in root.rglob("*"):
            try:
                rel = path.relative_to(root)
            except ValueError:
                continue
            if len(rel.parts) > 2 or not path.is_file():
                continue
            name = path.name.upper()
            if any(k in name for k in ("LICENSE", "LICENCE", "COPYING", "NOTICE")):
                candidates.append(path)
        for path in sorted(candidates):
            try:
                data = path.read_bytes()
            except OSError:
                continue
            if not data.strip():
                continue
            digest = hashlib.sha256(data).hexdigest()
            # A patched path crate keeps its own labelled copy even when the same
            # licence text is shipped by another crate.
            key = (digest, p["name"]) if patched else digest
            texts.setdefault(key, (f"{p['name']} {p['version']} — {path.name}", data))

    lines += ["", "=" * 78, "Standard license texts for declared licenses and bundled fonts", "=" * 78, ""]
    license_dir = source_dir / "packaging/licenses"
    if not license_dir.is_dir():
        license_dir = ROOT / "packaging/licenses"
    for path in sorted(license_dir.glob("*.txt")):
        lines += [f"----- {path.name} -----", path.read_text(encoding="utf-8", errors="replace"), ""]
    lines += ["", "=" * 78, "License texts shipped with external crates", "=" * 78, ""]
    for label, data in sorted(texts.values(), key=lambda item: item[0].lower()):
        text = data.decode("utf-8", errors="replace")
        lines += [f"----- {label} -----", text.rstrip(), ""]
    # Code vendored into a crate is not in cargo metadata.
    lines += ["", "=" * 78, "Vendored code compiled into the application", "=" * 78, ""]
    for name in ("NOTICE.md", "LICENSE"):
        path = source_dir / "crates/ytm-native-audio/vendor/yt-dlp-ejs" / name
        lines += [f"----- yt-dlp-ejs — {name} -----", path.read_text(encoding="utf-8").rstrip(), ""]

    # Some crates ship CRLF licence files. .gitattributes stores this file with LF, so
    # emit LF only (the wording is untouched) or a fresh checkout never matches.
    text = ("\n".join(lines) + "\n").replace("\r\n", "\n")
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(text, encoding="utf-8", newline="\n")
    print(f"wrote {out} ({out.stat().st_size} bytes, {len(packages)} crates, {len(texts)} license files)")


if __name__ == "__main__":
    main()
