# Hotlap

Hotlap is distributed as one Rust crate with two executables: `hotlap` for direct
profiling and `cargo-hotlap`, which Cargo exposes as `cargo hotlap`. Once the
crate is published, install both with:

```sh
cargo install hotlap --locked
```

This command will install the published crate version from crates.io. The first
crates.io release is not available yet, so use the repository source install
below until publication. Check the [Hotlap release page](https://github.com/mjc/hotlap/releases)
for project releases.

## First profile

Record a CPU profile of a short-lived command and inspect its flamegraph:

```sh
hotlap cpu -- ./your-program --some-argument
hotlap analyze hotlap-runs/latest/flamegraph.svg top --self
```

Hotlap creates `hotlap-runs/latest` in the current directory by default. On
Linux, CPU profiling requires `perf` and kernel permissions for performance
counters (often configured through `perf_event_paranoid`; do not assume `sudo`
will fix a restricted host). On macOS, it requires Xcode's `xctrace` and
permission to record the target. Stack quality depends on debug information and
the target's unwind behavior. Profiles are sampled and may omit short or
inlined work; process-level stacks do not provide managed-runtime method
attribution. See the recorder table below for requirements and coverage of
other profile types. Hotlap does not install or configure those OS tools for
you.

To profile a Rust Cargo target, install the same crate and run from the project
directory. Cargo builds the selected target before profiling it:

```sh
cargo hotlap cpu --bin my-app -- --some-argument
```

Select a binary, example, test, or other supported Cargo target with the usual
Cargo target flags. For useful Rust symbols, build with debug information (for
example, use a profiling Cargo profile with `debug = true`). The Cargo wrapper
is a convenience for Rust workloads; the standalone `hotlap` command works
with programs in any language supported by the host recorder.

Before the first crates.io release, install from the renamed repository with:

```sh
cargo install --git https://github.com/mjc/hotlap --locked
```

This source install requires a Rust toolchain and builds the current default
branch. The public default branch has not yet adopted the Hotlap crate name, so
this command is a temporary pre-publication path and may install the old
`pyroclast` package. For the renamed crate and both executables, use
`cargo install hotlap --locked` after the release is published.

Profile applications in any language with the appropriate tools already available on the OS.
Hotlap chooses the recorder for the requested question, collects its output, and produces
summaries and flamegraphs. Its aim is the fastest correct end-to-end profiling path with as
few additional dependencies as possible.

On Linux, completed `perf.data` recordings are parsed, symbolized, and folded directly,
avoiding the `perf script | inferno-collapse-perf` text pipeline. SVG rendering is built in.
The Cargo wrapper is an optional convenience for Rust projects; ordinary commands can profile
C, C++, Go, Python, services, and other workloads supported by the native recorder. Symbol and
stack quality still depends on the runtime, debug information, and recording configuration.

## Porcelain

```sh
hotlap profile -- <command...>
hotlap profile --kind cpu -- <command...>
hotlap profile --kind heap -- <command...>
hotlap profile --kind memory -- <command...>
hotlap profile --kind offcpu -- <command...>
hotlap profile --kind syscalls -- <command...>
hotlap profile --kind latency -- <command...>

```

Top-level profiler aliases are also available:

```sh
hotlap cpu -- <command...>
hotlap heap -- <command...>
hotlap memory -- <command...>
hotlap offcpu -- <command...>
hotlap syscalls -- <command...>
hotlap latency -- <command...>
hotlap async -- <command...>
```

Hotlap also ships a cargo-subcommand wrapper that mirrors `cargo-flamegraph` target
selection/build behavior and forwards trailing arguments to the built executable:

```sh
cargo hotlap cpu -- --tui
cargo hotlap --profile profiling cpu -- --tui
cargo hotlap memory --example demo -- --serve
```

## Plumbing

```sh
hotlap plumbing fold <perf.data>
hotlap plumbing flamegraph <perf.data>
hotlap plumbing summarize <artifact-dir>

hotlap plumbing parse perf summary <perf.data>
hotlap plumbing parse flamegraph summary <flamegraph.svg>
hotlap plumbing parse flamegraph top <flamegraph.svg>
hotlap plumbing parse flamegraph search <flamegraph.svg> <pattern>
hotlap plumbing parse flamegraph syscalls <flamegraph.svg>
hotlap plumbing parse flamegraph diff <before.svg> <after.svg>
```

To replay saved xctrace CPU XML on any host, pass the original process ID.
Launched profiles save it in `xctrace-target.pid`. For an attachment, use the
PID from `command.txt`. Replay reads the XML directly without Xcode.

```sh
hotlap plumbing fold --xctrace-pid 1234 profile.raw.xctrace.xml
hotlap plumbing flamegraph --xctrace-pid 1234 profile.raw.xctrace.xml -o cpu.svg
```

Perf summaries report `PERF_RECORD_LOST` payloads, non-BPF
`PERF_RECORD_LOST_SAMPLES` payloads, and BPF dropped-sample payloads as three
separate counters. These channels can overlap; do not add or deduplicate them
as an estimate of unique physical losses.

## Flamegraph Analysis

```sh
hotlap analyze flamegraph.svg
hotlap analyze flamegraph.svg --json --limit 10 --min-percent 1
hotlap analyze flamegraph.svg top --self --limit 30
hotlap analyze flamegraph.svg search planner
hotlap analyze flamegraph.svg syscalls
hotlap analyze flamegraph.svg summary
hotlap analyze before.svg diff after.svg --self
```

Reports inclusive hotspots, self samples, heuristic categories and syscall coverage.
Uses Inferno's exact sample ranges, unions recursive/repeated function frames, and
supports normal, inverted and differential SVGs. Inclusive rows overlap; category
rows partition all samples. Self samples refer to the deepest visible frame, not
children hidden by rendering thresholds. Counts are raw SVG sample weights, even
when titles use scaled units. SVGs without exact Inferno ranges are rejected.
`--json`, `--limit` and `--min-percent` work before or after the analysis mode.
Search is a case-insensitive substring match, including small functions by
default. Diff defaults to a 0.01 percentage-point threshold; compare equivalent
workloads, since coverage changes are not elapsed-time speedups.

Use `--categories categories.json` to adapt the full report or `summary` to a
project without forking the analyzer. Rules are ordered, case-insensitive
substring matches; the first match wins, then built-in categories are the fallback:

```json
[
  {"name": "Writer", "contains": ["build::writer", "copy_from_archive"]},
  {"name": "Archive", "contains": ["r7z", "zstd", "libarchive"]},
  {"name": "SQLite", "contains": ["sqlite", "diesel"]}
]
```

Category rows cover all samples regardless of `--limit` or `--min-percent`.
Each category also lists its top inclusive functions, with those controls
applied per category. Their coverage overlaps and must not be added together.

## Outputs

Profile runs write a Hotlap artifact directory containing the command, stdout/stderr logs,
raw profiler output, summaries, tool diagnostics, and a `run.json` manifest.
The manifest separates `requested_controls` from native `measurement` metadata.
On macOS, xctrace records the template and native unit. CPU profiles include
`stacks.folded` and `flamegraph.svg`. The graph uses cycles for CPU Profiler and
nanoseconds for Time Profiler. Legacy fractional weights use sample counts in the
graph. Compare profiles with matching units.

To profile a running process on Linux or macOS, give its PID and recording duration.
Linux also accepts individual thread IDs. The other profiles launch a command.

```sh
hotlap cpu --pid 1234 --duration-secs 30 --out run
hotlap analyze run/flamegraph.svg top --self
```

On macOS, `latency` reports elapsed time in system calls and Mach traps for the target
PID. `offcpu` and `async` report per-thread nanoseconds in each scheduler state.
Blocked time excludes the initial suspension at trace time zero. Runnable and
preempted time appear separately. Waits on different threads can overlap.
`async` measures worker threads and cannot attribute waits to individual futures.

On Linux, blocked-time profiling checks `perf sched` access first, then tries
`bpftrace`. Use `--offcpu-method perf-sched|bpftrace` to select one. Both track the
launched process and its threads. Bpftrace captures kernel stacks at switch-out
and charges them when the thread resumes.

macOS heap profiling records allocation and free stacks with
`MallocStackLoggingNoCompact`, saves a memory graph at normal exit and computes
the peak live heap from `malloc_history`. It excludes VM regions. A separate
`leaks` scan of the graph reports leaked bytes using Apple's block sizes, which
can exceed the requested allocation sizes. Leave
`MallocStackLogging` unset so adjacent allocations and frees are retained.
Full histories can take substantial disk space and memory. The graph omits
allocation contents, but the artifacts can still contain symbols and paths.

`--name` labels the saved run. `--json` returns the run manifest with artifact paths on stdout;
failed CLI profiles return a JSON error and a nonzero exit status. A rerun clears prior generated
artifacts before recording so failed runs cannot expose an older successful result.

`plumbing parse perf summary --json` includes recorded process/thread IDs, CPU IDs, first and
last sample timestamps, and sparse one-second activity buckets under `profile`. The sample span
is distinct from process wall time; captures without timestamps report missing timing explicitly.
Heap summaries include allocation counts and available heap, leak, RSS, and runtime totals.
Syscall summaries include call counts, total time, and per-call averages.

Supported recorder selection:

| Question | Host | Target | Automatic recorder | Requirements |
| --- | --- | --- | --- | --- |
| CPU hotspots | Linux | Command, PID, or thread IDs | perf; direct folding and built-in SVG | perf access, usable stacks/symbols |
| CPU hotspots | macOS | Command or PID | xctrace CPU Profiler | Xcode, recording permission |
| Allocation growth | macOS | Command | leaks and malloc_history | Target permits stack logging and exits normally |
| Syscall latency | macOS | Command | xctrace System Trace | Xcode, syscall intervals |
| Blocked or async worker threads | macOS | Command | xctrace System Trace | Xcode, thread-state intervals |
| Allocation growth | Linux | Command | heaptrack | heaptrack and heaptrack_print |
| Syscall latency | Linux | Command | strace | ptrace permission |
| Blocked or async worker threads | Linux | Command | perf sched, then bpftrace if perf is unavailable or unusable | scheduler trace access; bpftrace for stack attribution |

Other host/question/target combinations report an unsupported case before launching. Tool
availability is checked before recording. On Linux, automatic blocked-time selection probes recorder access
using a disposable recording or a brief tracepoint/stack-helper check before launching the workload.
Permission or recording failures after launch are reported rather
than retrying a workload that may already have run. Missing tools identify the package to install;
generic profiling does not require Cargo or a Rust toolchain. `perf sched` provides scheduler
wait totals, while the bpftrace alternative additionally attributes waiting to captured kernel stacks.

Default Linux CPU profile summaries aggregate file metadata with bounded read windows. Their storage
grows with distinct threads, CPUs, and sparse timeline buckets, rather than sample count. The
explicit detailed perf analysis and retained-summary APIs still retain samples and callchains.
Folding uses bounded read windows. Performance claims must compare equivalent
completed output and include recording, analysis, rendering, and peak memory on the tested workload.

## Development

### Nix Package

Add Hotlap as an input in `devenv.yaml` and include its flake package:

```yaml
# devenv.yaml
inputs:
  hotlap:
    url: github:mjc/hotlap
```

```nix
# devenv.nix
{ pkgs, inputs, ... }:
{
  packages = [ inputs.hotlap.packages.${pkgs.system}.default ];
}
```

For source-only consumption, set `flake: false` on the `hotlap` input and
provide Crane separately, then call the reusable derivation:

```yaml
# devenv.yaml
inputs:
  hotlap:
    url: github:mjc/hotlap
    flake: false
  crane:
    url: github:ipetkov/crane/edb38893982a3338972bb4a2ec7ce7c29ba10fd9
```

```nix
# devenv.nix
{ pkgs, inputs, ... }:
{
  packages = [
    (pkgs.callPackage "${inputs.hotlap}/nix/hotlap.nix" {
      crane = inputs.crane;
      src = inputs.hotlap;
    })
  ];
}
```

The derivation builds the Rust CLI and includes vendored rendering assets and
license notices. Runtime symbolization remains in-process Rust and does not
depend on GNU `addr2line`.

Build or run the CLI from the Nix flake:

```sh
nix build .#
nix run .# -- --help
```

Enter the development environment and run the full test suite:

```sh
devenv shell
cargo nextest run
scripts/hotlap-bench [<perf.data>] [--perf-script <perf.script>] [--export-perf-script <out>] [--symbols]
```

The pre-commit hook uses the current project environment, entering `devenv shell`
when necessary, and runs rustfmt, Clippy pedantic,
`cargo nextest run`, `scripts/check-native-parity`, and `nix flake check`.
On Linux, the parity check builds the oracle workload and captures fresh DWARF
and frame-pointer recordings under `target`, without changing host permissions.
Native perf capture must be permitted; set `PERF_PARITY_DATA` to check an existing
recording instead. Capture failures and parity mismatches fail the gate.
Linux checks remain exact comparisons of native `perf script`, Inferno folded
stacks, and rendered SVGs for both symbolizers and inline modes.
The devenv Linux oracle uses perf 7.2.9. Its
[`unwind-libdw.c` thread callbacks](https://github.com/gregkh/linux/blob/v7.2.9/tools/perf/util/unwind-libdw.c#L166-L189)
read the current sample's TID while retaining the shared DWFL architecture and
modules. Older perf 7.2.5 instead enumerates the initially attached TID and can
drop later threads' DWARF samples; Hotlap does not reproduce that bug or waive
the resulting parity differences.
Its [`libdw.c` inline callback](https://github.com/gregkh/linux/blob/v7.2.9/tools/perf/util/libdw.c#L85-L108)
also retains the outer ELF symbol and prefers linkage names for inline DIEs.
Both Hotlap symbolizers follow those semantics; an unqualified outer DIE name
does not turn the real function into a fake inline frame.

On Darwin, the gate records a fresh CPU Profiler trace through Hotlap, then
independently exports that trace with Apple's `xctrace`. An XSLT oracle run by
`xsltproc`, not Hotlap's XML parser, resolves native cell references and filters
by the independently verified workload PID. Structured JSON comparison checks
every leaf symbol and raw sample weight in order, total weight, and units; numeric
encodings such as `189279` and `189279.0` compare equally without rounding.
Xcode, recording permission, a C compiler, `xsltproc`, and `jq` are required.
Set `XCTRACE_PARITY_OUT` to retain capture evidence. Existing traces cannot replace
the Darwin recording. Missing tools, failed recordings/exports, empty target
samples, and mismatches fail the gate; unsupported platforms fail rather than skip.

Check a successful heaptrack artifact directory against a fresh native report:

```sh
bash scripts/check-heaptrack-parity <artifact-dir> [<evidence-dir>]
```

The checker compares all six heap summary fields with `heaptrack_print` on the
manifest's raw recording and verifies that its SHA-256 stays unchanged. Evidence
defaults to `target/heaptrack-parity`. Byte totals reflect heaptrack's rounded
decimal display units, not exact raw allocation sizes.

The Linux test suite requires `cc`, `objcopy`, `addr2line`,
`hotlap-addr2line`, and `perf` in `PATH`.
The development shell supplies them. Native-oracle tests compile ELF fixtures
and compare against `perf script` and GNU addr2line; missing tools fail the tests
rather than silently skipping parity checks. When running outside the development
shell, install a C toolchain, binutils, perf, and the repository's optional
`.#hotlap-addr2line` package first. The private helper tests the explicit GNU
backend; ordinary Rust-default analysis does not require either GNU executable.
Darwin also exercises compiled ELF selected-input tests through the repository
devenv shell. Its private helper and separate GNU oracle include x86-64 and
aarch64 ELF targets in addition to native Mach-O. `PYRO_GNU_ORACLE` identifies
that test oracle, avoiding the compiler's LLVM addr2line shim.

Some older symbol tests optionally inspect `target/profiling/hotlap` or
historical store binaries. A passing test count does not prove those optional
fixtures were exercised. The required native parity gate rejects missing inputs,
tool failures and empty oracle output. Linux rejects script, folded-stack, or SVG
differences; Darwin rejects target-PID leaf-row, weight, or unit differences.
Mandatory compiled C fixtures cover inline frames and non-PIE PLT addresses;
the checked-in Xcode fixture covers native referenced CPU rows and cycle units.

### ELF Unwinding

The x86-64 ELF path uses Gimli to decode CFI and a shared evaluator matching
perf's libdw register and fallback rules. This path follows the recording's
architecture and object format, not the analysis host's OS. Mach-O platform
unwind formats still use Framehop. Normal symbolization stays in-process with
`rust-addr2line`; GNU `addr2line` is an explicit alternative, not an automatic
fallback.

External GNU symbol-only batches on Linux and Darwin use the separately named
`hotlap-addr2line` helper. The resolver passes its selected primary bytes in
a sealed memfd on Linux or unlinked read-only backing on Darwin, retaining the
original logical filename for
GNU debuglink discovery. A missing helper reports how to install it or keep
the Rust default; there is no fallback to stock GNU.
See [the provider contract](vendor/binutils-provider/README.md)
for remaining platform, lifetime, and time-bound limitations.

The reference contract is perf `util/unwind-libdw.c` and elfutils 0.195:

- `set_initial_registers` zero-fills unrecorded x86 registers through RIP;
  `backends/x86_64_cfi.c:x86_64_abi_cfi` supplies initial CFI register rules.
- `libdwfl/frame_unwind.c:handle_cfi` builds a fresh caller register file.
  Failed register recovery does not retain a stale value from the callee.
- `__libdwfl_frame_unwind` tries EH CFI, then debug CFI, then the architecture
  fallback only if no CFI successor was created. A covering row's recovery
  failure is not permission to try an unrelated RBP walk.
- `libdwfl/dwfl_frame_pc.c:dwfl_frame_pc` and perf `frame_callback` determine
  activation addresses and the caller PC-minus-one adjustment. Nops-only CFI
  can recover unchanged RIP through ABI defaults; it need not mean leaf-only.
- perf `__report_module` tries a regular live ELF before the build-ID cache.
  Symbol identity rejection does not reject its CFI, and a valid live ELF
  without CFI does not authorize substitution of cached CFI.

`tests/perfdata_unwind_fallback.rs` covers recorded and recovered registers,
undefined CFA, EH/debug selection and native expression policy with generated
ELF fixtures. `tests/perfdata_fold.rs` covers public byte/file/text routes and
the portable nops-only regression. The corrected regression was observed
failing on both Linux and macOS before the shared evaluator fixed it.

Fresh exact native comparisons have covered perf 7.2.5 with libdw unwinding
and perf 7.2.9 with elfutils 0.195, the 373 MiB recording, generated C
DWARF/frame-pointer recordings and paired ELF identity/source-selection
fixtures. These are workload/version-specific proofs, not universal guarantees
for malformed DWARF, indexed ranges, other recordings, architectures or perf
backends.

For the covered perf 7.2.9/libdw 0.195 path, defining-function discovery
[substitutes referenced non-compile-unit children](https://sourceware.org/git/?p=elfutils.git;a=blob;f=libdw/libdw_visit_scopes.c;hb=elfutils-0.195#l117)
at the import position, before the next local sibling; imported compile-unit
targets are skipped. CU and source-line admission remain tied to the host CU.
The selected function's separate
[physical inline walk](https://github.com/gregkh/linux/blob/v7.2.9/tools/perf/util/dwarf-aux.c#L560-L584)
does not expand import references.

Valid low/high PC takes priority over a present direct range attribute. In the
covered DWARF 3/5 direct-pointer cases, invalid forms and missing or
out-of-section range pointers produce
[native range-read faults](https://sourceware.org/git/?p=elfutils.git;a=blob;f=libdw/dwarf_ranges.c;hb=elfutils-0.195#l504).
The selector preserves their nonzero predicate result under the existing
CU, source-line and defining-function gates. Absent range attributes are not
faults; unrelated initialization failures and indexed forms retain their
separate handling.

Kernel parity validates bracketed and absolute module mappings against host
kcore by perf's canonical DSO name, including `.ko.gz` and `.ko.xz` paths.
Borrowed mapping views retain the original kernel IP separately from the
object-relative offset. Native perf 7.2.5 rejects `.ko.zst` in these fixtures.
Missing or rejected kcore falls back to ordinary kallsyms in the covered
core-first fixtures, with regular module ELF sources retaining precedence.
The event IP is preserved independently of its callchain and preprocesses the
kernel DSO load state first (`builtin-script.c:process_sample_event`,
`event.c:machine__resolve`). Failed and successful module loads both mark
that DSO loaded (`symbol.c:dso__load`). When a later ordinary kallsyms split
switches to an already-loaded module namespace, native discards the first
row but retains the current destination; subsequent rows in that namespace
can be inserted (`maps__split_kallsyms`). Core and module views share one
source snapshot;
module short display names remain separate from their long ELF source paths.
Initially loaded ET_DYN module behavior is covered by native perf 7.2.9
fixtures. Broader kernel/version source-selection parity remains tracked work.

Process completed recordings: keep the input file unchanged until analysis
finishes. Timestamp-ordered records retain read windows until delivery, avoiding
per-record payload copies and backward rereads. Metadata preparation can make
separate passes. Input is not protected against concurrent writes or truncation.

Folded per-stack counts wrap modulo 2^64 on overflow in both direct and
Inferno-backed folding, matching Inferno's unsigned count arithmetic. Profile
summary totals retain their separate saturating policy.

## License

Hotlap's original code is licensed under either [Apache-2.0](LICENSE-APACHE)
or [MIT](LICENSE-MIT), at your option. Third-party code retains its own licenses
and notices; see the vendored components' license files and
[GNU provider notices](vendor/binutils-provider/licenses/upstream-notices.txt).
Redistributions must preserve the applicable third-party license and attribution
notices rather than apply Hotlap's license to dependencies. The Nix application
package installs project and vendored Rust license files under
`share/doc/hotlap`; the optional GNU helper carries its own upstream notices
under `share/doc/hotlap-addr2line`.
