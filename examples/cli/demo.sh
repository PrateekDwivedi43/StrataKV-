#!/usr/bin/env bash
# Build stratakv, create a database in a temporary directory, close it, reopen it
# and show its statistics. Run from anywhere: examples/cli/demo.sh
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
cargo build --release --quiet --bin stratakv
stratakv=${CARGO_TARGET_DIR:-$root/target}/release/stratakv

work=$(mktemp -d)
trap 'rm -r -- "${work:?}"' EXIT

echo "== create, write, flush, compact"
"$stratakv" --path "$work/data" <examples/cli/quickstart.stratakv

echo "== reopen"
"$stratakv" --path "$work/data" <examples/cli/reopen.stratakv

echo "== single commands and statistics"
"$stratakv" --path "$work/data" -c 'PUT visits 1' -c 'GET visits' -c STATS
