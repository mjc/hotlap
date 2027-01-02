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
    "scope_spawn",
    "scope_wait",
    "scope_resume",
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
# Pools observed strictly before the first loss event must have exact wait/resume pairing.
join_waits = {}
paired_joins = 0
cross_pool_joins = 0
scope_waits = {}
paired_scopes = 0
scope_spawns = {}
panicked_ends = 0
panicked_waits = 0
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
    if "child_pool_id" in event:
        assert isinstance(event["child_pool_id"], int) and event["child_pool_id"] > 0
    if "scope_id" in event:
        assert isinstance(event["scope_id"], int) and event["scope_id"] > 0
    if "status" in event:
        assert event["status"] in {"panicked", "cancelled"}, event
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
    if kind == "end" and event.get("status") == "panicked":
        panicked_ends += 1
    if kind in {"join_wait", "join_resume"}:
        assert "job_id" in event and "child_id" in event, event
        assert isinstance(event["child_id"], int) and event["child_id"] > 0
        pool_id = event.get("pool_id")
        child_pool_id = event.get("child_pool_id", pool_id)
        if child_pool_id != pool_id:
            cross_pool_joins += 1
        if kind == "join_resume" and event.get("status") == "panicked":
            panicked_waits += 1
        if total_dropped == 0 or pool_id not in saturated_pools:
            key = (pool_id, child_pool_id, event["job_id"], event["child_id"])
            if kind == "join_wait":
                join_waits[key] = join_waits.get(key, 0) + 1
            else:
                assert join_waits.get(key, 0) > 0, f"unmatched join_resume: {event}"
                join_waits[key] -= 1
                paired_joins += 1
    if kind == "scope_spawn":
        assert "scope_id" in event and "child_id" in event, event
        pool_id = event.get("child_pool_id", event.get("pool_id"))
        if total_dropped == 0 or pool_id not in saturated_pools:
            skey = (pool_id, event["scope_id"])
            scope_spawns[skey] = scope_spawns.get(skey, 0) + 1
    if kind in {"scope_wait", "scope_resume"}:
        assert "job_id" in event and "scope_id" in event, event
        pool_id = event.get("pool_id")
        scope_pool_id = event.get("child_pool_id", pool_id)
        if kind == "scope_resume" and event.get("status") == "panicked":
            panicked_waits += 1
        if total_dropped == 0 or pool_id not in saturated_pools:
            key = (pool_id, scope_pool_id, event["job_id"], event["scope_id"])
            if kind == "scope_wait":
                scope_waits[key] = scope_waits.get(key, 0) + 1
            else:
                assert scope_waits.get(key, 0) > 0, f"unmatched scope_resume: {event}"
                scope_waits[key] -= 1
                paired_scopes += 1

assert not any(join_waits.values()), f"unmatched join_wait: {join_waits}"
assert not any(scope_waits.values()), f"unmatched scope_wait: {scope_waits}"
assert paired_joins >= 2, f"expected >=2 paired join_wait/join_resume (normal + panic), got {paired_joins}"
assert cross_pool_joins >= 2, f"expected cross-pool join_wait/join_resume, got {cross_pool_joins}"
assert paired_scopes >= 5, f"expected >=5 paired scope_wait/scope_resume (scope + scope_fifo + diamond + panics), got {paired_scopes}"
assert len(scope_spawns) >= 5, f"expected >=5 scope spawn groups, got {len(scope_spawns)}"
assert panicked_ends >= 1, f"expected >=1 panicked end event, got {panicked_ends}"
assert panicked_waits >= 3, f"expected >=3 panicked wait resumes (join + scope child + scope body), got {panicked_waits}"
assert len(pool_ids) >= 6, f"expected distinct monotonic pool_ids, got {sorted(pool_ids)}"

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
    f"(kinds={sorted(seen)}, pools={len(pool_ids)}, paired_joins={paired_joins}, "
    f"cross_pool={cross_pool_joins}, paired_scopes={paired_scopes}, "
    f"panicked_ends={panicked_ends}, panicked_waits={panicked_waits}, "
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
