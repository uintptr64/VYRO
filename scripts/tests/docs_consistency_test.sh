#!/usr/bin/env bash
# Checks documentation/code consistency: MPRIS identity, READMEs, removed upstream
# files, current doc links and no private build-host details.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
PASS=0
FAIL=0
ok() { PASS=$((PASS + 1)); printf '  PASS  %s\n' "$*"; }
bad() { FAIL=$((FAIL + 1)); printf '  FAIL  %s\n' "$*" >&2; }
check() { local d="$1"; shift; if "$@" >/dev/null 2>&1; then ok "$d"; else bad "$d"; fi; }

# MPRIS bus name must be the D-041 identity everywhere.
if grep -rnE 'org\.mpris\.MediaPlayer2\.ytmdesktop([^-a-z]|$)' \
        "$ROOT/docs" "$ROOT/scripts/e2e" >/dev/null 2>&1; then
    bad "stale org.mpris.MediaPlayer2.ytmdesktop bus name remains"
else
    ok "no stale MPRIS bus name in docs or scripts/e2e"
fi
check "E2E names use org.mpris.MediaPlayer2.vyro" \
    grep -q '^MPRIS_BUS = "org.mpris.MediaPlayer2.vyro"' "$ROOT/scripts/e2e/names.py"
check "E2E steps use the shared bus name" \
    bash -c "grep -q 'names.MPRIS_BUS' '$ROOT/scripts/e2e/harness.py' && grep -q 'mpris_available()' '$ROOT/scripts/e2e/real_app.py'"
check "E2E steps identity check matches DISPLAY_NAME" \
    bash -c "grep -q 'names.MPRIS_IDENTITY' '$ROOT/scripts/e2e/real_app.py' && grep -q '^MPRIS_IDENTITY = \"VYRO\"' '$ROOT/scripts/e2e/names.py'"

# Current docs exist and stale/removed docs are gone.
for doc in USER-GUIDE KNOWN-ISSUES BUILDING ARCHITECTURE RELEASING PARITY DECISIONS; do
    check "docs/$doc.md exists" test -f "$ROOT/docs/$doc.md"
done
for gone in PARITY-AUDIT.md PARITY-AUDIT-2.md PARITY-EVIDENCE.md WINDOWS-SESSION.md \
            WINDOWS-SESSION-COVERAGE.md WINDOWS-SESSION-PLAN.md WINDOWS-RENDERER.md \
            NVIDIA-OVERLAY.md PLAYBACK-DIAGNOSTIC-SPEC.md BENCHMARKS.md E2E.md \
            UI-MEMORY.md FIRST-15-MINUTES.md WINDOWS-TEST.md WINDOWS-FIRST-START.md \
            MERGE-NOTES.md WINDOWS-TEST-KIT-REPORT.md README-RUST.md README-rust.md; do
    check "docs/$gone removed" test ! -e "$ROOT/docs/$gone"
done
if grep -rnE 'docs/(E2E|BENCHMARKS|UI-MEMORY|WINDOWS-SESSION|WINDOWS-RENDERER|WINDOWS-TEST|WINDOWS-FIRST|NVIDIA-OVERLAY|PLAYBACK-DIAGNOSTIC-SPEC|PARITY-AUDIT|PARITY-EVIDENCE|FIRST-15)|scripts/(bench|dev|hpc)|START-HERE\.txt|MEASUREMENTS\.md' \
        "$ROOT/docs" "$ROOT/README.md" "$ROOT/README-RUST.md" "$ROOT/packaging" "$ROOT/scripts/tests" "$ROOT/crates" --exclude-dir=target >/dev/null 2>&1; then
    bad "references to removed docs/scripts remain"
else
    ok "no references to removed docs/scripts"
fi

# PARITY.md keeps 424 valid rows.
check "PARITY.md recounts 424 rows" python3 "$ROOT/scripts/parity_recount.py" "$ROOT/docs/PARITY.md"

# READMEs: short app description only; release notes live in GitHub Releases.
check "README.md links to GitHub Releases" grep -q 'github.com/uintptr64/VYRO/releases' "$ROOT/README.md"
check "README.md states the licence" grep -q 'GPL-3.0-only' "$ROOT/README.md"
check "README-RUST.md states the licence" grep -q 'GPL-3.0-only' "$ROOT/README-RUST.md"
if grep -inE "^#+ *(what's new|whats new|release notes|changelog|version history|upgrading from)" \
        "$ROOT/README.md" "$ROOT/README-RUST.md" >/dev/null 2>&1; then
    bad "READMEs must not contain release notes or changelog sections"
else
    ok "READMEs contain no release notes or changelog sections"
fi
if grep -nE 'forge\.config|pnpm-lock|package\.json|tsconfig|src/main' \
        "$ROOT/README.md" "$ROOT/README-RUST.md" >/dev/null 2>&1; then
    bad "READMEs still mention removed upstream files"
else
    ok "READMEs do not mention removed upstream files"
fi

# Upstream Electron files and private build-host details are gone.
for gone in src config patches forge.config.mts package.json pnpm-lock.yaml \
            pnpm-workspace.yaml tsconfig.json .oxfmtrc.json .oxlintrc.json .vscode \
            third_party/winit/YTMDESKTOP-PATCH.md scripts/windows/YtmdRedaction.psm1; do
    check "upstream file $gone removed" test ! -e "$ROOT/$gone"
done
if grep -rnIE '/home/ubuntu|hermes-pc|\.hermes|ytm-rust' \
        "$ROOT/docs" "$ROOT/scripts" "$ROOT/packaging" "$ROOT/crates" "$ROOT/tools" \
        "$ROOT/README.md" "$ROOT/README-RUST.md" "$ROOT/THIRD_PARTY.md" \
        --exclude-dir=target --exclude=docs_consistency_test.sh >/dev/null 2>&1; then
    bad "private build-host details remain in the tree"
else
    ok "no private build-host details in the tree"
fi

# KNOWN-ISSUES must reflect the current packaging honestly.
if grep -q 'macOS has no application/edit menu\|no RPM maker' "$ROOT/docs/KNOWN-ISSUES.md"; then
    bad "KNOWN-ISSUES still says macOS menus or RPM are missing"
else
    ok "KNOWN-ISSUES reflects macOS menus and RPM work"
fi

# User-guide screenshots: every referenced image exists and the removed
# synthetic account/lyrics captures stay gone.
missing_images=""
while IFS= read -r ref; do
    case "$ref" in
        docs/*) path="$ROOT/$ref" ;;
        *) path="$ROOT/docs/$ref" ;;
    esac
    [ -f "$path" ] || missing_images="$missing_images $ref"
done < <(grep -rhoE '!\[[^]]*\]\([^)]*\.png\)' "$ROOT/docs/USER-GUIDE.md" "$ROOT/README.md" | sed -E 's/.*\(([^)]*)\)/\1/')
if [ -z "$missing_images" ]; then
    ok "all user-guide screenshot references exist"
else
    bad "missing user-guide screenshots:$missing_images"
fi
for gone_img in account-menu.png sign-out-confirm.png lyrics.png; do
    check "removed synthetic screenshot $gone_img absent" test ! -e "$ROOT/docs/images/user-guide/$gone_img"
done
for live_img in home.png explore.png search.png album.png playlist.png library.png; do
    check "live screenshot $live_img present" test -f "$ROOT/docs/images/user-guide/$live_img"
done

printf '\ndocs consistency tests: %d passed, %d failed\n' "$PASS" "$FAIL"
[ "$FAIL" = 0 ]
