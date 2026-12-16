#!/bin/bash
# Q3V#1D launcher (Rust binary). Builds it on first use if needed.
cd "$(dirname "$0")"

BIN="../target/release/q3v1d-launcher"
if [ ! -x "$BIN" ]; then
    BIN="../target/debug/q3v1d-launcher"
fi
if [ ! -x "$BIN" ]; then
    echo "Собираю лаунчер (cargo build --release)..."
    cargo build --release --manifest-path ../Cargo.toml || exit 1
    BIN="../target/release/q3v1d-launcher"
fi

exec "$BIN" "$@"
