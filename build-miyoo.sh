#!/usr/bin/env bash
# Builds the handheld client for the Miyoo Mini+ on macOS, Linux, or Windows (Git Bash).
set -euo pipefail

target=armv7-unknown-linux-musleabihf
cd "$(dirname "${BASH_SOURCE[0]}")"

if ! command -v rustup >/dev/null; then
    echo "rustup is required. Install Rust from https://rustup.rs" >&2
    exit 1
fi

rustup target add "$target"
cargo build --release --bin client --target "$target"

echo
echo "Built: $PWD/target/$target/release/client"
echo "Copy it over the client program in App/Syncer on the SD card."
