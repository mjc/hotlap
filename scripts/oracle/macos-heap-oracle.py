#!/usr/bin/env python3
"""Independent Darwin malloc_history and leaks oracle."""

from __future__ import annotations

import argparse
import hashlib
import json
import pathlib
import re
import sys

ALLOC_RE = re.compile(
    r"^ALLOC\s+(0x[0-9a-fA-F]+)(?:-(0x[0-9a-fA-F]+))?\s+\[size=(\d+)\]:(.*)$"
)
FREE_RE = re.compile(r"^FREE\s+(0x[0-9a-fA-F]+):(.*)$")
LEAKS_RE = re.compile(
    r"^Process\s+\d+:\s+(\d+)\s+leaks?\s+for\s+(\d+)\s+total leaked bytes\.$"
)

WORKLOAD_EXPECTED = {
    "pyroclast_heap_alloc_retained": {"allocs": 8, "frees": 0, "temporary": 0},
    "pyroclast_heap_free_retained": {"allocs": 0, "frees": 8, "temporary": 0},
    "pyroclast_heap_reachable": {"allocs": 1, "frees": 0, "temporary": 0},
    "pyroclast_heap_transient": {"allocs": 64, "frees": 64, "temporary": 64},
    "pyroclast_heap_nested": {"allocs": 2, "frees": 2, "temporary": 1},
    "pyroclast_heap_interleaved": {"allocs": 2, "frees": 2, "temporary": 0},
    "pyroclast_heap_reuse": {"allocs": 2, "frees": 2, "temporary": 2},
    "pyroclast_heap_leaked": {"allocs": 1, "frees": 0, "temporary": 0},
}
# 8*65536 retained + 2048 reachable + 4096 + 5120 interleaved held live together.
WORKLOAD_MIN_PEAK_BYTES = 8 * 65536 + 2048 + 4096 + 5120
WORKLOAD_MIN_LEAKED_BYTES = 4096


def fail(message: str) -> None:
    print(f"macos-heap-oracle error: {message}", file=sys.stderr)
    raise SystemExit(1)


def sha256_file(path: pathlib.Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def check_uncompacted_stderr(stderr_path: pathlib.Path) -> None:
    text = stderr_path.read_text(errors="replace")
    if "lite mode" in text:
        fail("leaks stderr reported MallocStackLogging lite mode")
    if "MallocStackLogging:" in text and "stack logging compaction turned off" not in text:
        fail("leaks stderr did not confirm stack logging compaction was turned off")


def parse_leaks(leaks_text: str, exit_status: int) -> tuple[int, int]:
    matches = []
    for line in leaks_text.splitlines():
        m = LEAKS_RE.match(line.strip())
        if m:
            matches.append((int(m.group(1)), int(m.group(2))))
    if len(matches) != 1:
        fail(f"expected exactly one leaks summary line, found {len(matches)}")
    count, total_bytes = matches[0]
    expected_status = 1 if count > 0 else 0
    if exit_status != expected_status:
        fail(f"leaks exit status {exit_status} disagrees with leak count {count}")
    return count, total_bytes


def match_workload_marker(stack: str) -> str | None:
    for marker in WORKLOAD_EXPECTED:
        if marker in stack:
            return marker
    return None


def parse_history(text: str) -> dict:
    live: dict[int, int] = {}
    seen_addrs: set[int] = set()
    address_reuses = 0
    current = 0
    peak = 0
    total_allocs = 0
    total_frees = 0
    temporary = 0
    vm_allocs = 0
    vm_deallocs = 0
    last_alloc: int | None = None
    markers = {
        name: {"allocs": 0, "frees": 0, "temporary": 0}
        for name in WORKLOAD_EXPECTED
    }

    has_header = False
    in_body = False
    has_footer = False

    for lineno, line in enumerate(text.splitlines(), start=1):
        if not has_header and line.startswith("malloc_history Report Version:"):
            has_header = True
            continue
        if has_header and not in_body:
            if line == "----":
                in_body = True
            continue
        if has_header and line.startswith("Binary Images:"):
            has_footer = True
            break

        if line.startswith("ALLOC "):
            m = ALLOC_RE.match(line)
            if not m:
                fail(f"malformed ALLOC at line {lineno}")
            addr = int(m.group(1), 16)
            size = int(m.group(3))
            stack = m.group(4)
            if m.group(2) is not None:
                end = int(m.group(2), 16)
                if end < addr or (end - addr + 1) != size:
                    fail(f"ALLOC range does not match size at line {lineno}")
            if addr in live:
                fail(f"duplicate live ALLOC address {hex(addr)} at line {lineno}")
            if addr in seen_addrs:
                address_reuses += 1
            seen_addrs.add(addr)
            live[addr] = size
            current += size
            if current > peak:
                peak = current
            total_allocs += 1
            last_alloc = addr
            marker = match_workload_marker(stack)
            if marker is not None:
                markers[marker]["allocs"] += 1
        elif line.startswith("FREE "):
            m = FREE_RE.match(line)
            if not m:
                fail(f"malformed FREE at line {lineno}")
            addr = int(m.group(1), 16)
            stack = m.group(2)
            if addr not in live:
                fail(f"FREE without matching live ALLOC {hex(addr)} at line {lineno}")
            size = live.pop(addr)
            current -= size
            total_frees += 1
            is_temp = last_alloc == addr
            if is_temp:
                temporary += 1
            last_alloc = None
            marker = match_workload_marker(stack)
            if marker is not None:
                markers[marker]["frees"] += 1
                if is_temp:
                    markers[marker]["temporary"] += 1
        elif line.startswith("VM_ALLOC "):
            vm_allocs += 1
        elif line.startswith("VM_DEALLOC "):
            vm_deallocs += 1
        elif not line.strip():
            continue
        else:
            fail(f"unexpected or truncated line {lineno}: {line[:80]!r}")

    if not has_header:
        fail("truncated or non-native malloc_history: missing Report Version header")
    if not in_body:
        fail("truncated malloc_history: missing '----' event separator")
    if not has_footer:
        fail("truncated malloc_history: missing 'Binary Images:' footer")
    if total_allocs == 0:
        fail("no heap allocations in malloc_history export")

    workload_allocs = sum(v["allocs"] for v in markers.values())
    workload_temp = sum(v["temporary"] for v in markers.values())
    return {
        "total_allocations": total_allocs,
        "total_frees": total_frees,
        "live_at_exit_count": len(live),
        "live_at_exit_bytes": current,
        "peak_heap_bytes": peak,
        "temporary_allocations": temporary,
        "address_reuses": address_reuses,
        "vm_allocs": vm_allocs,
        "vm_deallocs": vm_deallocs,
        "workload_allocations": workload_allocs,
        "workload_temporary_allocations": workload_temp,
        "runtime_extra_allocations": total_allocs - workload_allocs,
        "runtime_extra_temporary_allocations": temporary - workload_temp,
        "workload_markers": markers,
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--history", required=True, type=pathlib.Path)
    parser.add_argument("--leaks", required=True, type=pathlib.Path)
    parser.add_argument("--leaks-exit", required=True, type=int)
    parser.add_argument("--stderr", type=pathlib.Path)
    parser.add_argument("--summary", type=pathlib.Path)
    parser.add_argument("--expect-workload", action="store_true")
    parser.add_argument("--json-out", type=pathlib.Path)
    args = parser.parse_args()

    for path in (args.history, args.leaks):
        if not path.is_file() or path.stat().st_size == 0:
            fail(f"missing or empty input: {path}")

    history_hash_before = sha256_file(args.history)
    leaks_hash_before = sha256_file(args.leaks)

    if args.stderr is not None:
        if not args.stderr.is_file():
            fail(f"missing stderr file: {args.stderr}")
        check_uncompacted_stderr(args.stderr)

    history_text = args.history.read_text(errors="replace")
    leaks_text = args.leaks.read_text(errors="replace")

    result = parse_history(history_text)
    leak_count, leaked_bytes = parse_leaks(leaks_text, args.leaks_exit)
    result["leak_count"] = leak_count
    result["leaked_bytes"] = leaked_bytes
    result["history_sha256"] = history_hash_before
    result["leaks_sha256"] = leaks_hash_before

    if sha256_file(args.history) != history_hash_before:
        fail("history input changed during oracle analysis")
    if sha256_file(args.leaks) != leaks_hash_before:
        fail("leaks input changed during oracle analysis")

    if args.expect_workload:
        for marker, expected in WORKLOAD_EXPECTED.items():
            actual = result["workload_markers"][marker]
            if actual != expected:
                fail(
                    f"workload marker {marker} mismatch: expected {expected}, got {actual}"
                )
        if result["peak_heap_bytes"] < WORKLOAD_MIN_PEAK_BYTES:
            fail(
                f"peak_heap_bytes {result['peak_heap_bytes']} below known workload floor {WORKLOAD_MIN_PEAK_BYTES}"
            )
        if leaked_bytes < WORKLOAD_MIN_LEAKED_BYTES:
            fail(
                f"leaked_bytes {leaked_bytes} below known leak floor {WORKLOAD_MIN_LEAKED_BYTES}"
            )
        if "pyroclast_heap_leaked" not in leaks_text:
            fail("leaks report did not attribute intentional leak to pyroclast_heap_leaked")
        if "pyroclast_heap_reachable" in leaks_text:
            fail("leaks report falsely flagged reachable block pyroclast_heap_reachable")

    if args.summary is not None:
        if not args.summary.is_file():
            fail(f"missing summary file: {args.summary}")
        try:
            summary = json.loads(args.summary.read_text())
        except json.JSONDecodeError as exc:
            fail(f"invalid summary JSON: {exc}")
        if not isinstance(summary, dict):
            fail("summary JSON must be an object")
        for key in (
            "total_allocations",
            "peak_heap_bytes",
            "temporary_allocations",
            "leaked_bytes",
        ):
            actual = summary.get(key)
            expected = result[key]
            if isinstance(actual, bool) or not isinstance(actual, int) or actual != expected:
                fail(
                    f"summary mismatch for {key}: oracle={expected}, summary={actual!r}"
                )

    encoded = json.dumps(result, indent=2, sort_keys=True) + "\n"
    if args.json_out is not None:
        args.json_out.write_text(encoded)
    else:
        sys.stdout.write(encoded)


if __name__ == "__main__":
    main()
