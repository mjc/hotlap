#!/usr/bin/env bash
set -euo pipefail

repo_root="$(git rev-parse --show-toplevel)"
work="$repo_root/target/rayon-scheduler"
example="$repo_root/scripts/rayon-scheduler/smoke"
log="$work/events.jsonl"

"$repo_root/scripts/rayon-scheduler/prepare.sh"
rm -rf "$work/smoke"
mkdir -p "$work/smoke"
cp "$example/Cargo.toml" "$work/smoke/Cargo.toml"
cp -R "$example/src" "$work/smoke/src"
rm -f "$log"

CARGO_BUILD_JOBS=2 HOTLAP_RAYON_SCHEDULER_LOG="$log" \
    cargo --offline --config "paths=[\"$work/rayon-core-1.13.0\"]" \
    run --manifest-path "$work/smoke/Cargo.toml" \
    --target-dir "$work/build"

python3 - "$log" <<'PY'
import json
import pathlib
import sys

path = pathlib.Path(sys.argv[1])
events = [json.loads(line) for line in path.read_text().splitlines()]
required = {"enqueue", "start", "end", "dequeue", "steal"}
seen = {event["kind"] for event in events}
assert required <= seen, f"missing event kinds: {sorted(required - seen)}"
children = {event["job_id"] for event in events if event["kind"] == "enqueue" and "parent_id" in event}
assert len(children) == 2, children
paths = sorted([[e["kind"] for e in events if e.get("job_id") == job] for job in children])
assert paths == [["enqueue", "dequeue", "start", "end"], ["enqueue", "steal", "start", "end"]], paths
for event in events:
    assert isinstance(event["unix_ns"], int)
    assert event["worker"] is None or isinstance(event["worker"], int)
    assert event["kind"] in required | {"park", "wake"}
    if "job_id" in event:
        assert isinstance(event["job_id"], int) and event["job_id"] > 0
    if "parent_id" in event:
        assert isinstance(event["parent_id"], int) and event["parent_id"] > 0
print(f"validated {len(events)} scheduler events in {path}")
PY

trace_size_before="$(wc -c < "$log")"
env -u HOTLAP_RAYON_SCHEDULER_LOG "$work/build/debug/rayon-scheduler-smoke"
trace_size_after="$(wc -c < "$log")"
test "$trace_size_before" = "$trace_size_after"
