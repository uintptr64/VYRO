set -e
cargo build -q -p ytm-app
binary=$(python3 -c 'import sys; sys.path.insert(0, "scripts/e2e"); import names; print(names.APP_BINARY)')
target="${CARGO_TARGET_DIR:-target}"
out="$PWD/farm-out/exit"; mkdir -p "$out"
timeout -k 10 1500 python3 scripts/e2e/exit_timing.py --app "$target/debug/$binary" \
  --shots-dir "$out/shots" --out-dir "$out" "$@"
