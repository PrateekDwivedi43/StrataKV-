#!/usr/bin/env bash
# Run the real disk-full test on a small temporary filesystem.
#
# Uses an unprivileged user namespace to mount a tmpfs of limited size (Linux
# only; no root needed). The mount exists only inside the namespace and vanishes
# when the script ends.
#
#   scripts/disk-full.sh [size]        default size: 3m
set -euo pipefail

size=${1:-3m}
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

# Build outside the namespace; find the test program that was built.
log=$(mktemp)
mount_point=$(mktemp -d)
trap 'rm -f -- "$log"; rmdir -- "$mount_point"' EXIT
cargo test --release --test stress --no-run 2>"$log" || {
    cat "$log"
    exit 1
}
program=$(sed -n 's/.*Executable tests\/stress\.rs (\(.*\))$/\1/p' "$log")
[ -n "$program" ] || {
    echo "could not find the test program in cargo's output" >&2
    exit 1
}
program=$(realpath "$program")

unshare --user --map-root-user --mount sh -c '
    mount -t tmpfs -o "size=$1" tmpfs "$2"
    STRATA_FULL_DIR="$2" "$3" a_really_full_disk --ignored --exact \
        a_really_full_disk_loses_no_acknowledged_write --nocapture
' sh "$size" "$mount_point" "$program"
