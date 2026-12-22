#!/usr/bin/env bash
# Build the browser module and copy it next to the web demo.
set -euo pipefail
cd "$(dirname "$0")"
cargo build --release --target wasm32-unknown-unknown --no-default-features --lib
cp target/wasm32-unknown-unknown/release/lidar_engine.wasm web/lidar_engine.wasm
ls -la web/lidar_engine.wasm
