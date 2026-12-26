#!/usr/bin/env bash
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
exec cargo run --quiet --manifest-path "$root/Cargo.toml" --example beam-control-matrix -- "$@"
