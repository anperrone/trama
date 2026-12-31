#!/usr/bin/env bash
set -euo pipefail

cargo build --release --locked
root=$PWD
out="${CARGO_TARGET_DIR:-target}/release"
host=$(rustc -vV | awk '/^host:/ { print $2 }')
python3 scripts/notices.py "$host" > "$out/THIRD-PARTY-NOTICES.txt"

cd "$out"
version=$(./trama --version)
echo "$version"
archive="trama-${version#trama }-$host.tar.gz"
./trama --help >/dev/null
# GitHub artifact uploads alone do not preserve the executable bit.
COPYFILE_DISABLE=1 tar -czf "$archive" trama THIRD-PARTY-NOTICES.txt -C "$root" README.md LICENSE
shasum -a 256 "$archive" > "$archive.sha256"
shasum -a 256 -c "$archive.sha256"
