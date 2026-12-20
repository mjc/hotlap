#!/usr/bin/env bash
# Stubbed control suite for scripts/verify-release-package.
# Does not establish real crates-io dry-run or native binary install readiness.
set -euo pipefail

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd -P)
script="$repo/scripts/verify-release-package"
root=$(mktemp -d "${TMPDIR:-/tmp}/release-check-test.XXXXXX")
root=$(cd -- "$root" && pwd -P)
trap 'rm -rf -- "$root"' EXIT

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum < "$1" | awk '{print $1}'
    else
        shasum -a 256 < "$1" | awk '{print $1}'
    fi
}

make_crate() {
    local dest=$1 dir=$2 name=$3 version=$4 vcs=${5:-} extra=${6:-}
    local stage
    stage=$(mktemp -d "$root/stage.XXXXXX")
    mkdir -p "$stage/$dir"
    cat > "$stage/$dir/Cargo.toml" <<EOF
[package]
name = "$name"
version = "$version"
edition = "2024"
EOF
    if [ -n "$vcs" ]; then
        printf '%s\n' "$vcs" > "$stage/$dir/.cargo_vcs_info.json"
    fi
    if [ -n "$extra" ]; then
        mkdir -p "$stage/$dir/$(dirname -- "$extra")"
        printf 'sample\n' > "$stage/$dir/$extra"
    fi
    mkdir -p "$(dirname -- "$dest")"
    tar -czf "$dest" -C "$stage" "$dir"
}

assert_fails() {
    local label=$1 errfile=$2 pattern=$3
    shift 3
    if "$@" > /dev/null 2> "$errfile"; then
        echo "expected failure for $label, but command succeeded" >&2
        exit 1
    fi
    if [ -n "$pattern" ] && ! grep -Fq -- "$pattern" "$errfile"; then
        echo "failure for $label did not match '$pattern':" >&2
        cat "$errfile" >&2
        exit 1
    fi
}

head_sha="0123456789abcdef0123456789abcdef01234567"
bin="$root/bin"
fixture_repo="$root/repo"
custom_target="$root/custom target dir"
mkdir -p "$bin" "$fixture_repo/sub" "$fixture_repo/target/package" "$custom_target/package"

# Decoy archives in both default target dir and custom target dir, sorting before AND after 0.1.0.
make_crate "$custom_target/package/hotlap-0.1.0.crate" hotlap-0.1.0 hotlap 0.1.0 \
    "{\"git\":{\"sha1\":\"$head_sha\"}}" "skills/hotlap/SKILL.md"
make_crate "$custom_target/package/hotlap-0.0.9.crate" hotlap-0.0.9 hotlap 0.0.9
make_crate "$custom_target/package/hotlap-0.2.0.crate" hotlap-0.2.0 hotlap 0.2.0
make_crate "$custom_target/package/zz-other-9.9.9.crate" zz-other-9.9.9 zz-other 9.9.9
make_crate "$fixture_repo/target/package/hotlap-0.1.0.crate" hotlap-0.1.0 hotlap 0.1.0 \
    '{"git":{"sha1":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}'
make_crate "$fixture_repo/target/package/hotlap-9.9.9.crate" hotlap-9.9.9 hotlap 9.9.9

valid_crate="$custom_target/package/hotlap-0.1.0.crate"
valid_sha=$(sha256_of "$valid_crate")
upper_sha=$(printf '%s' "$valid_sha" | tr '[:lower:]' '[:upper:]')

# Decoy older cargo-hotlap earlier on PATH to confirm isolated PATH shadows it.
printf '#!/bin/sh\necho hotlap 0.0.1\n' > "$bin/cargo-hotlap"
cat > "$bin/git" <<'MOCK'
#!/bin/sh
case "$1" in
    rev-parse)
        case "${2:-}" in
            --show-toplevel) printf '%s\n' "$FIXTURE_REPO" ;;
            HEAD) printf '%s\n' "$FIXTURE_HEAD" ;;
            *) exit 90 ;;
        esac
        ;;
    diff-index) [ "${DIRTY_REPO:-no}" != yes ] ;;
    verify-commit) [ "${UNSIGNED_HEAD:-no}" != yes ] ;;
    *) exit 90 ;;
esac
MOCK
cat > "$bin/cargo" <<'MOCK'
#!/bin/sh
printf 'cargo %s\n' "$*" >> "$CARGO_LOG"
case "$1" in
    metadata)
        if [ "${BAD_METADATA:-no}" = multi ]; then
            printf '{"packages":[{"name":"hotlap","version":"0.1.0"},{"name":"hotlap","version":"0.2.0"}],"target_directory":"%s"}\n' "$FIXTURE_TARGET"
        elif [ "${BAD_METADATA:-no}" = missing ]; then
            printf '{"packages":[{"name":"other","version":"0.1.0"}],"target_directory":"%s"}\n' "$FIXTURE_TARGET"
        else
            printf '{"packages":[{"name":"other","version":"9.9.9"},{"name":"hotlap","version":"0.1.0"}],"target_directory":"%s"}\n' "$FIXTURE_TARGET"
        fi
        ;;
    package)
        [ "$2" = --locked ] || exit 92
        [ "${FAIL_PACKAGE:-no}" != yes ]
        ;;
    publish)
        [ "$2" = --dry-run ] && [ "$3" = --locked ] && [ "$4" = --registry ] && [ "$5" = crates-io ] && [ "$#" = 5 ] || exit 93
        [ "${FAIL_PUBLISH:-no}" != yes ]
        ;;
    install)
        printf 'install-cwd %s\n' "$PWD" >> "$CARGO_LOG"
        root=''
        target=''
        while [ "$#" -gt 0 ]; do
            case "$1" in
                --root) shift; root=$1 ;;
                --target-dir) shift; target=$1 ;;
            esac
            shift
        done
        printf 'install-target %s\n' "$target" >> "$CARGO_LOG"
        [ -n "$root" ] && [ -n "$target" ] || exit 94
        mkdir -p "$root/bin"
        printf '#!/bin/sh\necho "%s"\n' "${STUB_HOTLAP_VER:-hotlap 0.1.0}" > "$root/bin/hotlap"
        chmod +x "$root/bin/hotlap"
        if [ "${OMIT_CARGO_HOTLAP:-no}" != yes ]; then
            printf '#!/bin/sh\necho "%s"\n' "${STUB_CARGO_HOTLAP_VER:-cargo-hotlap 0.1.0}" > "$root/bin/cargo-hotlap"
            chmod +x "$root/bin/cargo-hotlap"
        fi
        ;;
    hotlap)
        if [ -n "${STUB_SUBCMD_VER:-}" ]; then
            printf '%s\n' "$STUB_SUBCMD_VER"
        else
            command -v cargo-hotlap >/dev/null && cargo-hotlap --version
        fi
        ;;
    *) exit 91 ;;
esac
MOCK
chmod +x "$bin/git" "$bin/cargo" "$bin/cargo-hotlap"

export FIXTURE_REPO="$fixture_repo" FIXTURE_HEAD="$head_sha" FIXTURE_TARGET="$custom_target"
export CARGO_LOG="$root/cargo.log" PATH="$bin:$PATH"

# Copy script into a symlinked path and relative location inside fixture repo.
mkdir -p "$fixture_repo/scripts"
cp "$script" "$fixture_repo/scripts/verify-release-package"
chmod +x "$fixture_repo/scripts/verify-release-package"
ln -s "$fixture_repo/scripts/verify-release-package" "$bin/verify-release-package"

# 1. prepare: relative invocation from subdirectory, configured target-dir with spaces, stale siblings before & after 0.1.0.
: > "$CARGO_LOG"
(cd "$fixture_repo/sub" && ../scripts/verify-release-package prepare > "$root/prepare.out")
grep -Fq "commit $head_sha" "$root/prepare.out"
grep -Fq "package hotlap" "$root/prepare.out"
grep -Fq "version 0.1.0" "$root/prepare.out"
grep -Fq "sha256 $valid_sha" "$root/prepare.out"
grep -Fq "archive $custom_target/package/hotlap-0.1.0.crate" "$root/prepare.out"
grep -Fq "vcs-sha1 $head_sha" "$root/prepare.out"
grep -Fq "hotlap-0.1.0/skills/hotlap/SKILL.md" "$root/prepare.out"
for stale in hotlap-0.0.9.crate hotlap-0.2.0.crate zz-other-9.9.9.crate hotlap-9.9.9.crate "$fixture_repo/target/package/"; do
    if grep -Fq "$stale" "$root/prepare.out"; then
        echo "prepare selected or leaked stale archive: $stale" >&2
        exit 1
    fi
done
grep -Fqx 'cargo publish --dry-run --locked --registry crates-io' "$CARGO_LOG"

# 2. prepare: symlink invocation via PATH.
verify-release-package prepare > "$root/prepare-path.out"
grep -Fq "archive $custom_target/package/hotlap-0.1.0.crate" "$root/prepare-path.out"

# 3. prepare negative controls: dirty tree, unsigned HEAD, bad metadata, dry-run failure, missing target archive, stale VCS sha1, dirty VCS info.
assert_fails "dirty worktree" "$root/err" "tracked worktree changes" \
    env DIRTY_REPO=yes "$script" prepare
assert_fails "unsigned HEAD" "$root/err" "" \
    env UNSIGNED_HEAD=yes "$script" prepare
assert_fails "missing hotlap in metadata" "$root/err" "failed to read hotlap package metadata" \
    env BAD_METADATA=missing "$script" prepare
assert_fails "multiple hotlap in metadata" "$root/err" "failed to read hotlap package metadata" \
    env BAD_METADATA=multi "$script" prepare
assert_fails "package failure" "$root/err" "" \
    env FAIL_PACKAGE=yes "$script" prepare
assert_fails "publish dry-run failure" "$root/err" "" \
    env FAIL_PUBLISH=yes "$script" prepare

empty_target="$root/empty target"
mkdir -p "$empty_target/package"
make_crate "$empty_target/package/hotlap-0.2.0.crate" hotlap-0.2.0 hotlap 0.2.0
assert_fails "missing exact version archive with stale sibling" "$root/err" "expected package archive missing" \
    env FIXTURE_TARGET="$empty_target" "$script" prepare

wrong_vcs_target="$root/wrong-vcs"
make_crate "$wrong_vcs_target/package/hotlap-0.1.0.crate" hotlap-0.1.0 hotlap 0.1.0 \
    '{"git":{"sha1":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}'
assert_fails "stale VCS sha1 in prepare" "$root/err" "archive VCS commit mismatch" \
    env FIXTURE_TARGET="$wrong_vcs_target" "$script" prepare

dirty_vcs_target="$root/dirty-vcs"
make_crate "$dirty_vcs_target/package/hotlap-0.1.0.crate" hotlap-0.1.0 hotlap 0.1.0 \
    "{\"git\":{\"sha1\":\"$head_sha\"},\"dirty\":true}"
assert_fails "dirty VCS info in prepare" "$root/err" "marks package dirty" \
    env FIXTURE_TARGET="$dirty_vcs_target" "$script" prepare

# 4. inspect positive and negative identity controls.
"$script" inspect "$valid_crate" > "$root/inspect.out"
grep -Fq "sha256 $valid_sha" "$root/inspect.out"
grep -Fq "hotlap-0.1.0/skills/hotlap/SKILL.md" "$root/inspect.out"

bad_dir_crate="$root/bad/hotlap-0.1.0.crate"
make_crate "$bad_dir_crate" hotlap-0.0.9 hotlap 0.0.9
assert_fails "filename/dir version mismatch" "$root/err" "escapes expected package directory" \
    "$script" inspect "$bad_dir_crate"

bad_name_crate="$root/bad-name/hotlap-0.1.0.crate"
make_crate "$bad_name_crate" hotlap-0.1.0 pyroclast 0.1.0
assert_fails "manifest name mismatch" "$root/err" "manifest name mismatch" \
    "$script" inspect "$bad_name_crate"

bad_ver_crate="$root/bad-ver/hotlap-0.1.0.crate"
make_crate "$bad_ver_crate" hotlap-0.1.0 hotlap 0.0.9
assert_fails "manifest version mismatch" "$root/err" "manifest version mismatch" \
    "$script" inspect "$bad_ver_crate"

# Archive with wrong filename prefix.
make_crate "$root/other-0.1.0.crate" other-0.1.0 other 0.1.0
assert_fails "wrong package filename" "$root/err" "unexpected archive filename" \
    "$script" inspect "$root/other-0.1.0.crate"

# Archive with two top-level directories.
multi_stage="$root/multi-stage"
mkdir -p "$multi_stage/hotlap-0.1.0" "$multi_stage/extra-dir"
printf '[package]\nname = "hotlap"\nversion = "0.1.0"\n' > "$multi_stage/hotlap-0.1.0/Cargo.toml"
mkdir -p "$root/multi"
tar -czf "$root/multi/hotlap-0.1.0.crate" -C "$multi_stage" hotlap-0.1.0 extra-dir
assert_fails "multiple top-level dirs" "$root/err" "escapes expected package directory" \
    "$script" inspect "$root/multi/hotlap-0.1.0.crate"

# Archive with symlink entry.
sym_stage="$root/sym-stage"
mkdir -p "$sym_stage/hotlap-0.1.0"
printf '[package]\nname = "hotlap"\nversion = "0.1.0"\n' > "$sym_stage/hotlap-0.1.0/Cargo.toml"
ln -s /etc/passwd "$sym_stage/hotlap-0.1.0/leak"
mkdir -p "$root/sym"
tar -czf "$root/sym/hotlap-0.1.0.crate" -C "$sym_stage" hotlap-0.1.0
assert_fails "symlink entry" "$root/err" "disallowed entry type" \
    "$script" inspect "$root/sym/hotlap-0.1.0.crate"

# Archive with path traversal entry.
trav_stage="$root/trav-stage"
mkdir -p "$trav_stage/hotlap-0.1.0"
printf '[package]\nname = "hotlap"\nversion = "0.1.0"\n' > "$trav_stage/hotlap-0.1.0/Cargo.toml"
mkdir -p "$root/trav"
python_free_trav=no
if command -v tar >/dev/null 2>&1; then
    tar -czf "$root/trav/hotlap-0.1.0.crate" -C "$trav_stage" hotlap-0.1.0 --transform 's/Cargo.toml/..\/escape/' 2>/dev/null && python_free_trav=yes || true
fi
if [ "$python_free_trav" = yes ]; then
    assert_fails "path traversal entry" "$root/err" "path traversal entry" \
        "$script" inspect "$root/trav/hotlap-0.1.0.crate"
fi

# 5. install positive controls (including uppercase checksum, install root with spaces, temp prefix, cwd outside repo).
install_root="$root/install dir"
: > "$CARGO_LOG"
"$script" install "$valid_crate" "$upper_sha" "$install_root" > "$root/install.out"
grep -Fq "installed-root $install_root" "$root/install.out"
grep -Fq "hotlap-version hotlap 0.1.0" "$root/install.out"
grep -Fq "cargo-hotlap-version cargo-hotlap 0.1.0" "$root/install.out"
grep -Fq "cargo-hotlap-subcommand-version cargo-hotlap 0.1.0" "$root/install.out"
grep -Fq 'install-target ' "$CARGO_LOG"
grep -Fq '/hotlap-release.' "$CARGO_LOG"
if grep -Fq 'pyroclast-release.' "$CARGO_LOG"; then
    echo "install used obsolete pyroclast-release temp prefix" >&2
    exit 1
fi
install_cwd=$(awk '/^install-cwd / {print substr($0, 13)}' "$CARGO_LOG")
case "$install_cwd" in
    "$fixture_repo"|"$fixture_repo"/*)
        echo "install ran cargo install inside checkout: $install_cwd" >&2
        exit 1
        ;;
esac

# Accept 'hotlap 0.1.0' and 'cargo hotlap 0.1.0' for cargo-hotlap too.
env STUB_CARGO_HOTLAP_VER="hotlap 0.1.0" "$script" install "$valid_crate" "$valid_sha" "$root/install-alt1" > /dev/null
env STUB_CARGO_HOTLAP_VER="cargo hotlap 0.1.0" "$script" install "$valid_crate" "$valid_sha" "$root/install-alt2" > /dev/null

# 6. install negative controls.
assert_fails "checksum mismatch" "$root/err" "checksum mismatch" \
    "$script" install "$valid_crate" "$(printf '0%.0s' {1..64})" "$root/never-created/install"
[ ! -e "$root/never-created" ] || { echo "checksum mismatch created install parent directory" >&2; exit 1; }

assert_fails "malformed checksum" "$root/err" "64 hexadecimal" \
    "$script" install "$valid_crate" "bad" "$root/rejected-bad"

assert_fails "existing install root" "$root/err" "already exists" \
    "$script" install "$valid_crate" "$valid_sha" "$install_root"

assert_fails "colon in install root" "$root/err" "must not contain ':'" \
    "$script" install "$valid_crate" "$valid_sha" "$root/bad:root"

bad_name_sha=$(sha256_of "$bad_name_crate")
assert_fails "install rejects wrong archive identity even with matching sha256" "$root/err" "manifest name mismatch" \
    "$script" install "$bad_name_crate" "$bad_name_sha" "$root/rejected-identity"

assert_fails "install rejects missing cargo-hotlap" "$root/err" "missing installed command: cargo-hotlap" \
    env OMIT_CARGO_HOTLAP=yes "$script" install "$valid_crate" "$valid_sha" "$root/rejected-missing-bin"

assert_fails "install rejects hotlap-hotlap label" "$root/err" "unexpected cargo-hotlap version output" \
    env STUB_CARGO_HOTLAP_VER="hotlap-hotlap 0.1.0" "$script" install "$valid_crate" "$valid_sha" "$root/rejected-label"

assert_fails "install rejects wrong hotlap version" "$root/err" "unexpected hotlap version output" \
    env STUB_HOTLAP_VER="hotlap 0.0.9" "$script" install "$valid_crate" "$valid_sha" "$root/rejected-ver"

assert_fails "install rejects mismatched cargo hotlap subcommand output" "$root/err" "does not match cargo-hotlap" \
    env STUB_SUBCMD_VER="hotlap 0.1.0" "$script" install "$valid_crate" "$valid_sha" "$root/rejected-subcmd"

# 7. Verify shasum fallback when sha256sum is unavailable.
fallback_bin="$root/fallback-bin"
mkdir -p "$fallback_bin"
for tool in awk basename bash cat dirname grep gzip jq mktemp rm shasum tar tr; do
    tool_path=$(command -v "$tool")
    ln -s "$tool_path" "$fallback_bin/$tool"
done
env -i PATH="$fallback_bin" "$fallback_bin/bash" "$script" inspect "$valid_crate" > "$root/fallback.out"
grep -Fq "sha256 $valid_sha" "$root/fallback.out"

# 8. Confirm old temporary prefix is absent from the script.
if grep -Fq 'pyroclast-release' "$script"; then
    echo "script still contains pyroclast-release prefix" >&2
    exit 1
fi

echo "verify-release-package stubbed checks passed"
