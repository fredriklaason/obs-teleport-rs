#!/usr/bin/env bash
# Instrument the engine as well as the driver. An explicit target keeps
# host build scripts and proc macros out of the instrumented binary.
set -euo pipefail
cd "$(dirname "$0")/.."
host=$(rustc -vV | sed -n 's/^host: //p')
export CARGO_TARGET_DIR="$PWD/target/fuzz"
export RUSTFLAGS="-Cpasses=sancov-module \
-Cllvm-args=-sanitizer-coverage-level=3 \
-Cllvm-args=-sanitizer-coverage-inline-8bit-counters \
-Cllvm-args=-sanitizer-coverage-pc-table \
-Cllvm-args=-sanitizer-coverage-trace-compares"
export CARGO_PROFILE_RELEASE_LTO=false
cargo build --locked --release --target "$host" -p harness --features libfuzzer-sys --bin fuzz-timing

out=harness-report/fuzz
mkdir -p "$out/corpus"
# 48 kHz at 60 Hz. Buffer 85 ms, stall 180 ms, reconnect, change mixer
# lag and drain the buffer. See simulate::decode for the five-byte steps.
{
    printf '\x00\x24\xf4\x01\x00\x80'
    printf '\x00\x55\x00\x00\x00'
    printf '\x01\xb4\x00\x64\x00'
    printf '\x08\x00\x00\x0a\x00'
    printf '\x06\x15\x00\x14\x00'
    printf '\x00\x00\x00\x64\x00'
} > "$out/corpus/start"
exec "$CARGO_TARGET_DIR/$host/release/fuzz-timing" "$out/corpus" \
    -artifact_prefix="$out/" -max_len=326 -len_control=0 -runs=20000 "$@"
