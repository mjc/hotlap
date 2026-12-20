#!/usr/bin/env bash
set -euo pipefail
repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
oracle="$repo/scripts/oracle/macos-heap-oracle.py"
checker="$repo/scripts/check-macos-heap-parity"
[ -f "$oracle" ] || { echo 'missing macOS heap oracle' >&2; exit 1; }
[ -x "$checker" ] || { echo 'missing executable check-macos-heap-parity' >&2; exit 1; }
for tool in python3 jq; do
    command -v "$tool" >/dev/null || { echo "$tool is required for macOS heap oracle tests" >&2; exit 1; }
done
mkdir -p "$repo/target"
root=$(mktemp -d "$repo/target/macos-heap-oracle-test.XXXXXX")
trap 'rm -rf "$root"' EXIT

python3 - "$root" <<'PY'
import json, pathlib, sys
root = pathlib.Path(sys.argv[1])

def make_fixture(name, *, include_transient=True, footer=True, separator=True,
                 extra_body=None, dup_live=False, bad_free=False, bad_range=False,
                 stderr_text="leaks(1) MallocStackLogging: stack logging compaction turned off; size of log files on disk can increase rapidly\n",
                 leak_symbol="pyroclast_heap_leaked", leaked_bytes=4096, leaks_exit=1,
                 summary_overrides=None):
    d = root / name
    d.mkdir(parents=True, exist_ok=True)
    lines = ["malloc_history Report Version:  2.0", "Process: workload [100]"]
    if separator:
        lines.append("----")
    # Runtime extra alloc/free pair
    lines.append("VM_ALLOC 0x900000-0x903fff [size=16384]: dyld | vm_allocate")
    lines.append("ALLOC 0x1000-0x101f [size=32]: dyld | runtime_init")
    lines.append("FREE  0x1000: dyld | runtime_init")
    # 8 retained blocks of 65536
    base = 0x200000
    for i in range(8):
        s = base + i * 0x10000
        e = s + 65535
        lines.append(f"ALLOC {hex(s)}-{hex(e)} [size=65536]: main | pyroclast_heap_alloc_retained")
    # 1 reachable block of 2048
    lines.append("ALLOC 0x300000-0x3007ff [size=2048]: main | pyroclast_heap_reachable")
    # 64 transient allocations reusing the same address, with a VM event between one pair
    if include_transient:
        for i in range(64):
            sz = 1024 + i * 16
            lines.append(f"ALLOC 0x400000-{hex(0x400000 + sz - 1)} [size={sz}]: main | pyroclast_heap_transient")
            if i == 3:
                lines.append("VM_DEALLOC  0x900000: dyld | vm_deallocate")
            lines.append("FREE  0x400000: main | pyroclast_heap_transient")
    # Nested: outer, inner, free inner (temp), free outer
    lines.append("ALLOC 0x500000-0x5007ff [size=2048]: main | pyroclast_heap_nested")
    lines.append("ALLOC 0x501000-0x501bff [size=3072]: main | pyroclast_heap_nested")
    lines.append("FREE  0x501000: main | pyroclast_heap_nested")
    lines.append("FREE  0x500000: main | pyroclast_heap_nested")
    # Interleaved: first, second, free first, free second (0 temp)
    lines.append("ALLOC 0x600000-0x600fff [size=4096]: main | pyroclast_heap_interleaved")
    lines.append("ALLOC 0x602000-0x6033ff [size=5120]: main | pyroclast_heap_interleaved")
    lines.append("FREE  0x600000: main | pyroclast_heap_interleaved")
    lines.append("FREE  0x602000: main | pyroclast_heap_interleaved")
    # Reuse: two adjacent pairs reusing 0x700000
    lines.append("ALLOC 0x700000-0x7002ff [size=768]: main | pyroclast_heap_reuse")
    lines.append("FREE  0x700000: main | pyroclast_heap_reuse")
    lines.append("ALLOC 0x700000-0x7002ff [size=768]: main | pyroclast_heap_reuse")
    lines.append("FREE  0x700000: main | pyroclast_heap_reuse")
    if dup_live:
        lines.append("ALLOC 0x300000-0x30000f [size=16]: main | dup")
    if bad_free:
        lines.append("FREE  0xdeadbeef: main | missing")
    if bad_range:
        lines.append("ALLOC 0x800000-0x8000ff [size=16]: main | bad")
    if extra_body:
        lines.append(extra_body)
    # Free 8 retained blocks
    for i in range(8):
        s = base + i * 0x10000
        lines.append(f"FREE  {hex(s)}: main | pyroclast_heap_free_retained")
    # Leaked block
    lines.append("ALLOC 0x880000-0x880fff [size=4096]: main | pyroclast_heap_leaked")
    if footer:
        lines.append("Binary Images:")
        lines.append("0x1000 - 0x2000 workload")

    (d / "history").write_text("\n".join(lines) + "\n")
    (d / "stderr").write_text(stderr_text)
    if leaked_bytes > 0:
        leaks_txt = (
            f"Process 100: 10 nodes malloced for 8 KB\n"
            f"Process 100: 1 leak for {leaked_bytes} total leaked bytes.\n"
            f"STACK OF 1 INSTANCE OF 'ROOT LEAK: <malloc in {leak_symbol}>':\n"
            f"0 workload {leak_symbol}\n"
        )
    else:
        leaks_txt = "Process 100: 10 nodes malloced for 8 KB\nProcess 100: 0 leaks for 0 total leaked bytes.\n"
    (d / "leaks").write_text(leaks_txt)
    summary = {
        "total_allocations": 81 if include_transient else 17,
        "peak_heap_bytes": 535552,
        "temporary_allocations": 68 if include_transient else 4,
        "leaked_bytes": leaked_bytes,
    }
    if summary_overrides:
        summary.update(summary_overrides)
    (d / "summary.json").write_text(json.dumps(summary) + "\n")
    return d, leaks_exit

make_fixture("valid")
make_fixture("compacted_history", include_transient=False)
make_fixture("compacted_stderr", stderr_text="leaks(1) MallocStackLogging: recording malloc and VM allocation stacks to disk using standard recorder\n")
make_fixture("lite_stderr", stderr_text="leaks(1) MallocStackLogging: recording malloc (and VM allocation) stacks using lite mode\n")
make_fixture("missing_footer", footer=False)
make_fixture("missing_separator", separator=False)
make_fixture("unexpected_body", extra_body="truncated partial line")
make_fixture("dup_live", dup_live=True)
make_fixture("bad_free", bad_free=True)
make_fixture("bad_range", bad_range=True)
make_fixture("leaks_exit_mismatch", leaks_exit=0)
make_fixture("wrong_leak_symbol", leak_symbol="other_func")
make_fixture("reachable_flagged", leak_symbol="pyroclast_heap_reachable")
make_fixture("zero_leaks", leaked_bytes=0, leaks_exit=0)
make_fixture("null_temp", summary_overrides={"temporary_allocations": None})
for k in ("total_allocations", "peak_heap_bytes", "temporary_allocations", "leaked_bytes"):
    base = {"total_allocations": 81, "peak_heap_bytes": 535552, "temporary_allocations": 68, "leaked_bytes": 4096}
    base[k] += 1
    make_fixture(f"mismatch_{k}", summary_overrides=base)
PY

run_oracle() {
    local name=$1 expected=$2 exit_code=$3
    if python3 "$oracle" \
        --history "$root/$name/history" \
        --leaks "$root/$name/leaks" \
        --leaks-exit "$exit_code" \
        --stderr "$root/$name/stderr" \
        --summary "$root/$name/summary.json" \
        --expect-workload \
        --json-out "$root/$name/out.json" > "$root/$name.out" 2> "$root/$name.err"; then
        [ "$expected" = pass ] || { echo "UNEXPECTED PASS: $name" >&2; exit 1; }
    else
        [ "$expected" = fail ] || { echo "UNEXPECTED FAIL: $name" >&2; cat "$root/$name.err" >&2; exit 1; }
    fi
    echo "PASS $name ($expected)"
}

run_oracle valid pass 1
jq -e '
    .total_allocations == 81 and
    .temporary_allocations == 68 and
    .workload_allocations == 80 and
    .workload_temporary_allocations == 67 and
    .runtime_extra_allocations == 1 and
    .runtime_extra_temporary_allocations == 1 and
    .peak_heap_bytes == 535552 and
    .leaked_bytes == 4096 and
    .live_at_exit_bytes == 6144 and
    .address_reuses == 64
' "$root/valid/out.json" >/dev/null

for name in compacted_history compacted_stderr lite_stderr missing_footer missing_separator \
    unexpected_body dup_live bad_free bad_range wrong_leak_symbol reachable_flagged \
    null_temp mismatch_total_allocations mismatch_peak_heap_bytes \
    mismatch_temporary_allocations mismatch_leaked_bytes; do
    run_oracle "$name" fail 1
done
run_oracle leaks_exit_mismatch fail 0
run_oracle zero_leaks fail 0

# Checker must fail visibly on existing-artifact arg and missing tool.
if bash "$checker" "$root/valid" > "$root/arg.out" 2> "$root/arg.err"; then
    echo "checker accepted existing artifact arg" >&2
    exit 1
fi
mkdir -p "$root/fakebin"
printf '#!/usr/bin/env bash\nexit 0\n' > "$root/fakebin/pyroclast"
chmod +x "$root/fakebin/pyroclast"
if PATH="/usr/bin" PYROCLAST_BIN="$root/fakebin/pyroclast" bash "$checker" > "$root/tool.out" 2> "$root/tool.err"; then
    echo "checker succeeded without required tools" >&2
    exit 1
fi
echo "macOS heap oracle checks passed"
