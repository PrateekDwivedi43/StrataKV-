#!/usr/bin/env bash
# Fuzz every target for a while, starting from real database files.
#
#   scripts/fuzz.sh [seconds-per-target] [parallel-targets]
#
# Needs a nightly toolchain and cargo-fuzz (`cargo install cargo-fuzz`).
# Corpora and crashing inputs are kept under $FUZZ_DIR (default
# ~/.cache/strata-kv-fuzz); build output follows CARGO_TARGET_DIR.
set -euo pipefail

seconds=${1:-60}
parallel=${2:-2}
root=$(cd "$(dirname "$0")/.." && pwd)
work=${FUZZ_DIR:-$HOME/.cache/strata-kv-fuzz}
targets="wal_record wal_replay bloom manifest sstable database cli_command"
mkdir -p "$work/artifacts" "$work/logs"
cd "$root"

# Seeds: real files, each in both modes (as is, and resealed).
sample=$(mktemp -d)
trap 'rm -r -- "${sample:?}"' EXIT
cargo run --quiet --release --bin stratakv -- --path "$sample/db" \
    -c 'PUT apple red' -c 'PUT banana yellow' -c 'DELETE apple' -c FLUSH \
    -c 'PUT cherry dark' -c 'PUT apple green' >/dev/null
log=$(ls "$sample"/db/*.wal)
table=$(ls "$sample"/db/*.sst)
manifest=$sample/db/MANIFEST
seed() { # target name file...
    local dir=$work/corpus/$1 name=$2
    shift 2
    mkdir -p "$dir"
    { printf '\000'; cat "$@"; } >"$dir/seed-$name-raw"
    { printf '\001'; cat "$@"; } >"$dir/seed-$name-sealed"
}
seed wal_record log "$log"
seed wal_replay log "$log"
seed manifest manifest "$manifest"
seed sstable table "$table"
# The filter block of that table: from its magic number to the meta block.
offset=$(grep -abo STKB "$table" | head -1 | cut -d: -f1)
footer=$(($(stat -c %s "$table") - 48))
length=$(od -An -tu4 -j $((footer + 8)) -N 4 "$table" | tr -d ' ')
dd if="$table" of="$sample/filter" bs=1 skip="$offset" count="$length" status=none
seed bloom filter "$sample/filter"
# A whole directory: the two lengths, then manifest, log and table. The table is
# renumbered by the target to 000002, which is its number here.
word() { printf "\\$(printf %03o $(($1 % 256)))\\$(printf %03o $(($1 / 256)))"; }
{ word "$(stat -c %s "$manifest")"; word "$(stat -c %s "$log")"; cat "$manifest" "$log" "$table"; } >"$sample/directory"
seed database directory "$sample/directory"
mkdir -p "$work/corpus/cli_command"
printf 'PUT name "va\\x00lue"' >"$work/corpus/cli_command/seed-put"
printf 'COMPACT STEP' >"$work/corpus/cli_command/seed-compact"

cargo +nightly fuzz build >"$work/logs/build.log" 2>&1 || {
    tail -n 40 "$work/logs/build.log"
    exit 1
}

run() {
    local target=$1
    if cargo +nightly fuzz run "$target" "$work/corpus/$target" -- \
        -max_total_time="$seconds" -max_len=65536 -rss_limit_mb=2048 -timeout=20 \
        -artifact_prefix="$work/artifacts/$target-" -print_final_stats=1 \
        >"$work/logs/$target.log" 2>&1; then
        echo "ok     $target"
    else
        echo "FAILED $target (see $work/logs/$target.log)"
        return 1
    fi
}
export -f run
export work seconds
status=0
printf '%s\n' $targets | xargs -P "$parallel" -I {} bash -c 'run "$1"' _ {} || status=1

echo
printf '%-12s %14s %10s %10s\n' target executions coverage corpus
for target in $targets; do
    log=$work/logs/$target.log
    executions=$(sed -n 's/^stat::number_of_executed_units: *//p' "$log")
    coverage=$(grep -o 'cov: [0-9]*' "$log" | tail -1 | cut -d' ' -f2)
    corpus=$(grep -o 'corp: [0-9]*' "$log" | tail -1 | cut -d' ' -f2)
    printf '%-12s %14s %10s %10s\n' "$target" "${executions:-?}" "${coverage:-?}" "${corpus:-?}"
done
exit $status
