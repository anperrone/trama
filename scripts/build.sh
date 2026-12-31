#!/usr/bin/env bash
set -euo pipefail

cargo build --release --locked
out="${CARGO_TARGET_DIR:-target}/release"
host=$(rustc -vV | awk '/^host:/ { print $2 }')
archive="trama-$host.tar.gz"

cd "$out"
./trama --version
./trama --help >/dev/null
# GitHub artifact uploads alone do not preserve the executable bit.
tar -czf "$archive" trama
shasum -a 256 "$archive" > "$archive.sha256"
shasum -a 256 -c "$archive.sha256"
