#!/usr/bin/env bash
set -euo pipefail

repo_root="$(git rev-parse --show-toplevel)"
version="1.13.0"
dest="$repo_root/target/rayon-scheduler/rayon-core-$version"
mkdir -p "$repo_root/target/rayon-scheduler"

cargo_home="${CARGO_HOME:-$HOME/.cargo}"
shopt -s nullglob
sources=("$cargo_home"/registry/src/*/rayon-core-"$version")
if ((${#sources[@]} != 1)); then
    printf 'expected one cached rayon-core-%s source under %s/registry/src, found %s\n' \
        "$version" "$cargo_home" "${#sources[@]}" >&2
    exit 1
fi

rm -rf "$dest"
cp -R "${sources[0]}" "$dest"
patch --directory="$dest" --strip=1 < "$repo_root/scripts/rayon-scheduler/rayon-core-1.13.0.patch"

actual_version="$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$dest/Cargo.toml" | head -n 1)"
if [[ "$actual_version" != "$version" ]]; then
    printf 'prepared rayon-core version mismatch: %s\n' "$actual_version" >&2
    exit 1
fi
printf 'prepared %s from %s\n' "$dest" "${sources[0]}"
