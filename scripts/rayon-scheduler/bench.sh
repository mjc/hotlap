#!/usr/bin/env bash
set -euo pipefail

repo_root="$(git rev-parse --show-toplevel)"
work="$repo_root/target/rayon-scheduler"
bench="$work/bench"
mkdir -p "$bench/src"

cat > "$bench/Cargo.toml" <<'EOF'
[package]
name = "rayon-scheduler-bench"
version = "0.1.0"
edition = "2021"

[dependencies]
rayon-core = "=1.13.0"
EOF

cat > "$bench/src/main.rs" <<'EOF'
use rayon_core::{join, ThreadPoolBuilder};
use std::hint::black_box;
use std::time::Instant;

const DEPTH: u32 = 13; // 2^13 - 1 = 8191 joins per iteration
const ITERS: usize = 5;

fn tree(depth: u32) -> u64 {
    if depth == 0 {
        return black_box(1);
    }
    let (a, b) = join(|| tree(depth - 1), || tree(depth - 1));
    a + b
}

fn main() {
    let pool = ThreadPoolBuilder::new().num_threads(4).build().unwrap();
    let expected = 1u64 << DEPTH;
    // Warm up workers and lazy initialization.
    assert_eq!(pool.install(|| tree(DEPTH)), expected);

    let start = Instant::now();
    for _ in 0..ITERS {
        assert_eq!(pool.install(|| tree(DEPTH)), expected);
    }
    let elapsed_ns = start.elapsed().as_nanos();
    let joins = ((1u64 << DEPTH) - 1) * ITERS as u64;
    let ms = elapsed_ns as f64 / 1_000_000.0;
    let ns_per_join = elapsed_ns as f64 / joins as f64;
    println!("{ms:.3} {ns_per_join:.1}");
}
EOF

cargo_home="${CARGO_HOME:-$HOME/.cargo}"
shopt -s nullglob
sources=("$cargo_home"/registry/src/*/rayon-core-1.13.0)
if ((${#sources[@]} != 1)); then
    echo "expected one cached rayon-core-1.13.0" >&2
    exit 1
fi

repeats="${REPEATS:-7}"
"$repo_root/scripts/rayon-scheduler/prepare.sh"

# Build baseline (unpatched).
CARGO_BUILD_JOBS=2 cargo --offline build --release \
    --manifest-path "$bench/Cargo.toml" \
    --target-dir "$work/bench-target-baseline"

# Build new patch.
CARGO_BUILD_JOBS=2 cargo --offline --config "paths=[\"$work/rayon-core-1.13.0\"]" \
    build --release \
    --manifest-path "$bench/Cargo.toml" \
    --target-dir "$work/bench-target-new"

# Optional old patch comparison if $work/old.patch exists.
has_old=0
if [[ -f "$work/old.patch" ]]; then
    rm -rf "$work/rayon-core-old"
    cp -R "${sources[0]}" "$work/rayon-core-old"
    patch --directory="$work/rayon-core-old" --strip=1 < "$work/old.patch"
    CARGO_BUILD_JOBS=2 cargo --offline --config "paths=[\"$work/rayon-core-old\"]" \
        build --release \
        --manifest-path "$bench/Cargo.toml" \
        --target-dir "$work/bench-target-old"
    has_old=1
fi

run_mode() {
    local label="$1"
    local bin="$2"
    local log_path="${3:-}"
    local samples=()
    for _ in $(seq 1 "$repeats"); do
        if [[ -n "$log_path" ]]; then
            rm -f "$log_path"
            samples+=("$(HOTLAP_RAYON_SCHEDULER_LOG="$log_path" "$bin")")
        else
            samples+=("$(env -u HOTLAP_RAYON_SCHEDULER_LOG "$bin")")
        fi
    done
    python3 - "$label" "$log_path" "${samples[@]}" <<'PY'
import pathlib, statistics, sys
label = sys.argv[1]
log_path = sys.argv[2]
rows = [tuple(map(float, s.split())) for s in sys.argv[3:]]
ms = [r[0] for r in rows]
nspj = [r[1] for r in rows]
extra = ""
if log_path and pathlib.Path(log_path).is_file():
    p = pathlib.Path(log_path)
    lines = sum(1 for _ in p.open())
    size_mb = p.stat().st_size / (1024 * 1024)
    extra = f" | last_trace={lines} lines ({size_mb:.2f} MiB)"
print(
    f"{label:14s} median={statistics.median(ms):7.3f} ms "
    f"(min={min(ms):7.3f}, max={max(ms):7.3f}) | "
    f"{statistics.median(nspj):7.1f} ns/join{extra}"
)
PY
}

echo "Workload: 4 workers, depth=13 (8191 joins/iter), 5 iters/run, $repeats repeats"
run_mode "baseline" "$work/bench-target-baseline/release/rayon-scheduler-bench"
if ((has_old == 1)); then
    run_mode "old-disabled" "$work/bench-target-old/release/rayon-scheduler-bench"
    run_mode "old-enabled" "$work/bench-target-old/release/rayon-scheduler-bench" "$work/bench-old.jsonl"
fi
run_mode "new-disabled" "$work/bench-target-new/release/rayon-scheduler-bench"
run_mode "new-enabled" "$work/bench-target-new/release/rayon-scheduler-bench" "$work/bench-new.jsonl"
