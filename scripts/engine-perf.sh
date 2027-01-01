#!/usr/bin/env bash
# Engine benchmarks against the local fake server (crates/ytm-native-audio/tests/perf.rs).
# Needs ffmpeg. Usage: engine-perf.sh [test-binary ...]; without arguments the
# current tree is built. Several binaries are run alternately (REPEAT times).
set -euo pipefail
cd "$(dirname "$0")/.."
export BENCH_DIR=${BENCH_DIR:-$PWD/farm-out/bench-songs}
mkdir -p "$BENCH_DIR"
tone="sine=frequency=330:sample_rate=48000:duration=200,aformat=channel_layouts=stereo"
noise="anoisesrc=d=200:c=pink:r=48000:a=0.3,aformat=channel_layouts=stereo"
make() { # name codec-args...
  local out=$BENCH_DIR/$1; shift
  [ -s "$out" ] || ffmpeg -loglevel error -f lavfi -i "$tone" -f lavfi -i "$noise" \
    -filter_complex amix=inputs=2 "$@" "$out"
}
make opus.webm -c:a libopus -b:a 130k -cues_to_front 1
make opus-hi.webm -c:a libopus -b:a 256k -cues_to_front 1
make aac.m4a -c:a aac -b:a 128k -movflags +dash+global_sidx -frag_duration 10000000
make aac-hi.m4a -c:a aac -b:a 256k -movflags +dash+global_sidx -frag_duration 10000000
if [ $# -eq 0 ]; then
  bin=$(cargo test --release -p ytm-native-audio --test perf --no-run 2>&1 |
    sed -n 's/.*(\([^)]*perf-[0-9a-f]*\)).*/\1/p' | tail -1)
  set -- "$bin"
fi
for round in $(seq "${REPEAT:-1}"); do
  for bin in "$@"; do
    echo "== round $round $bin"
    for t in ${TESTS:-decode_cost clicks_and_skips preloaded_next ten_fast_nexts_and_fifty_songs steady_state}; do
      "$bin" --ignored --exact "$t" --nocapture --test-threads 1 2>&1 | grep -E "METRIC|PCM|panicked|FAILED" || true
    done
  done
done
