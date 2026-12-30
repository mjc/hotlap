#!/usr/bin/env bash
set -euo pipefail

repo_root="$(git rev-parse --show-toplevel)"
work="$repo_root/target/rayon-scheduler"
example="$repo_root/scripts/rayon-scheduler/smoke"
log="$work/events.jsonl"

"$repo_root/scripts/rayon-scheduler/prepare.sh"
rm -rf "$work/smoke" "$work/unit"
mkdir -p "$work/smoke" "$work/unit"
cp "$example/Cargo.toml" "$work/smoke/Cargo.toml"
cp -R "$example/src" "$work/smoke/src"
rm -f "$log"

# Run pure-std unit tests for observer + bounded JSONL writer (no rayon dev-deps needed).
cat > "$work/unit/lib.rs" <<EOF
#![allow(dead_code)]
#[path = "$work/rayon-core-1.13.0/src/observer.rs"]
pub mod observer;
#[path = "$work/rayon-core-1.13.0/src/hotlap_sink.rs"]
mod hotlap_sink;
EOF
rustc --edition 2021 --test "$work/unit/lib.rs" -o "$work/unit/observer-unit-tests"
"$work/unit/observer-unit-tests"

CARGO_BUILD_JOBS=2 HOTLAP_RAYON_SCHEDULER_LOG="$log" \
    cargo --offline --config "paths=[\"$work/rayon-core-1.13.0\"]" \
    run --manifest-path "$work/smoke/Cargo.toml" \
    --target-dir "$work/build" -- trace

python3 - "$log" <<'PY'
import json
import pathlib
import sys

path = pathlib.Path(sys.argv[1])
events = [json.loads(line) for line in path.read_text().splitlines()]
required = {
    "enqueue",
    "dequeue",
    "steal",
    "start",
    "end",
    "join_wait",
    "join_resume",
}
allowed = required | {"park", "wake", "loss"}
seen = {event["kind"] for event in events}
assert required <= seen, f"missing event kinds: {sorted(required - seen)}"

pool_ids = set()
last_mono_by_tid = {}
loss_events = [e for e in events if e["kind"] == "loss"]
total_dropped = sum(e.get("dropped", 0) for e in loss_events)
total_io_errors = sum(e.get("io_errors", 0) for e in loss_events)
first_loss_idx = next((i for i, e in enumerate(events) if e["kind"] == "loss"), len(events))
# Pools observed strictly before the first loss event must have exact join_wait/join_resume pairing.
waits = {}
paired_waits = 0
saturated_pools = set()
if loss_events:
    saturated_pools = {e["pool_id"] for e in events[first_loss_idx:] if "pool_id" in e}

for event in events:
    kind = event["kind"]
    assert kind in allowed, f"unexpected kind: {kind}"
    assert event["worker"] is None or isinstance(event["worker"], int)
    assert isinstance(event["unix_ns"], int) and event["unix_ns"] > 0
    assert isinstance(event["mono_ns"], int) and event["mono_ns"] >= 0
    assert isinstance(event["pid"], int) and event["pid"] > 0
    if "pool_id" in event:
        assert isinstance(event["pool_id"], int) and event["pool_id"] > 0
        pool_ids.add(event["pool_id"])
    if "tid" in event:
        tid = event["tid"]
        assert isinstance(tid, int) and tid > 0
        prev = last_mono_by_tid.get(tid)
        if prev is not None:
            assert event["mono_ns"] >= prev, (tid, prev, event["mono_ns"])
        last_mono_by_tid[tid] = event["mono_ns"]
    if "job_id" in event:
        assert isinstance(event["job_id"], int) and event["job_id"] > 0
    if "parent_id" in event:
        assert isinstance(event["parent_id"], int) and event["parent_id"] > 0
    if kind in {"join_wait", "join_resume"}:
        assert "job_id" in event and "child_id" in event, event
        assert isinstance(event["child_id"], int) and event["child_id"] > 0
        pool_id = event.get("pool_id")
        if total_dropped == 0 or pool_id not in saturated_pools:
            key = (pool_id, event["job_id"], event["child_id"])
            if kind == "join_wait":
                waits[key] = waits.get(key, 0) + 1
            else:
                assert waits.get(key, 0) > 0, f"unmatched join_resume: {event}"
                waits[key] -= 1
                paired_waits += 1

assert not any(waits.values()), f"unmatched join_wait: {waits}"
assert paired_waits >= 2, f"expected >=2 paired join_wait/join_resume (normal + panic), got {paired_waits}"
assert len(pool_ids) >= 4, f"expected distinct monotonic pool_ids, got {sorted(pool_ids)}"

# Verify both inline and stolen child paths appeared.
children = {e["job_id"] for e in events if e["kind"] == "enqueue" and "parent_id" in e}
assert len(children) >= 2
child_kinds = [
    [e["kind"] for e in events if e.get("job_id") == job and e["kind"] in {"enqueue", "dequeue", "steal", "start", "end"}]
    for job in children
]
assert any("dequeue" in seq for seq in child_kinds), "missing inline/local dequeue child path"
assert any("steal" in seq for seq in child_kinds), "missing stolen child path"

print(
    f"validated {len(events)} scheduler events in {path} "
    f"(kinds={sorted(seen)}, pools={len(pool_ids)}, paired_waits={paired_waits}, "
    f"tids={len(last_mono_by_tid)}, dropped={total_dropped}, io_errors={total_io_errors})"
)
PY

trace_size_before="$(wc -c < "$log")"
env -u HOTLAP_RAYON_SCHEDULER_LOG "$work/build/debug/rayon-scheduler-smoke" disabled
trace_size_after="$(wc -c < "$log")"
test "$trace_size_before" = "$trace_size_after"

HOTLAP_RAYON_SCHEDULER_LOG="/nonexistent/hotlap-rayon-smoke/trace.jsonl" \
    "$work/build/debug/rayon-scheduler-smoke" io-fail

env -u HOTLAP_RAYON_SCHEDULER_LOG "$work/build/debug/rayon-scheduler-smoke" observer
env -u HOTLAP_RAYON_SCHEDULER_LOG "$work/build/debug/rayon-scheduler-smoke" observer-panic
