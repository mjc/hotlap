use pyroclast::cli::Cli;
use pyroclast::process::{CommandOutput, CommandRunner, CommandSpec};
use std::sync::Mutex;

struct Recorder {
    calls: Mutex<Vec<String>>,
    events: &'static str,
    record_stderr: &'static str,
}

impl CommandRunner for Recorder {
    fn run(&self, cmd: &CommandSpec) -> std::io::Result<CommandOutput> {
        self.calls.lock().unwrap().push(cmd.program.clone());
        let (stdout, stderr) = match cmd.program.as_str() {
            "leaks" if !cmd.interactive => {
                assert_eq!(&cmd.args[..2], ["--noContent", "-q"]);
                assert!(std::path::Path::new(&cmd.args[2]).is_file());
                return Ok(CommandOutput {
                    status_code: Some(1),
                    stdout: b"Process 8: 1 leak for 16 total leaked bytes.\n".to_vec(),
                    stderr: vec![],
                });
            }
            "leaks" => {
                assert!(cmd.interactive && cmd.capture_output);
                assert!(
                    cmd.env
                        .contains(&("MallocStackLoggingNoCompact".into(), "1".into()))
                );
                assert!(cmd.args.ends_with(&[
                    "--atExit".into(),
                    "--".into(),
                    "work load".into(),
                    "--flag".into()
                ]));
                let graph = cmd
                    .args
                    .iter()
                    .find_map(|a| a.strip_prefix("--outputGraph="))
                    .unwrap();
                std::fs::write(graph, b"example graph")?;
                (Vec::new(), self.record_stderr.as_bytes().to_vec())
            }
            "malloc_history" => {
                assert!(std::path::Path::new(&cmd.args[0]).is_file());
                assert!(cmd.args.iter().any(|a| a == "-allEvents"));
                (self.events.as_bytes().to_vec(), Vec::new())
            }
            other => panic!("unexpected program {other}"),
        };
        Ok(CommandOutput {
            status_code: Some(0),
            stdout,
            stderr,
        })
    }
}

fn profile_with_stderr(
    events: &'static str,
    record_stderr: &'static str,
) -> Result<(serde_json::Value, String, serde_json::Value), String> {
    let root = tempfile::tempdir().unwrap();
    let runner = Recorder {
        calls: Mutex::default(),
        events,
        record_stderr,
    };
    let cli = Cli::parse_from([
        "pyroclast",
        "heap",
        "--json",
        "--out",
        root.path().to_str().unwrap(),
        "--",
        "work load",
        "--flag",
    ]);
    let result = pyroclast::run_parsed_cli_with_runner_on_platform(cli, &runner, "macos");
    let calls = runner.calls.into_inner().unwrap();
    assert!(calls.starts_with(&["leaks".into()]));
    let output = result.map_err(|e| e.to_string())?;
    let manifest: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(manifest["actual_backend"], "macos_malloc_history");
    for path in manifest["artifacts"].as_array().unwrap() {
        assert!(std::path::Path::new(path.as_str().unwrap()).exists());
    }
    let summary_json =
        serde_json::from_slice(&std::fs::read(root.path().join("summary.json")).unwrap()).unwrap();
    let summary_txt = std::fs::read_to_string(root.path().join("summary.txt")).unwrap();
    Ok((summary_json, summary_txt, manifest))
}

fn profile(events: &'static str) -> Result<serde_json::Value, String> {
    profile_with_stderr(events, "").map(|(summary, _, _)| summary)
}

#[test]
fn tracks_peak_temporary_and_reused_addresses_excluding_vm_regions() {
    let (result, summary_txt, manifest) = profile_with_stderr(
        "VM_ALLOC 0x500-0x5ff [size=256]: vm\n\
ALLOC 0x10-0x1f [size=16]: a\n\
ALLOC 0x20-0x3f [size=32]: b\n\
FREE  0x20: release\n\
ALLOC 0x20-0x23 [size=4]: c\n",
        "leaks(1) MallocStackLogging: stack logging compaction turned off; size of log files on disk can increase rapidly\n",
    )
    .unwrap();
    assert_eq!(result["total_allocations"], 3);
    assert_eq!(result["peak_heap_bytes"], 48);
    assert_eq!(result["temporary_allocations"], 1);
    assert_eq!(result["leaked_bytes"], 16);
    assert!(
        summary_txt
            .contains("temporary memory allocations: 1 (process-wide adjacent ALLOC/FREE pairs)")
    );
    assert!(
        manifest["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d.as_str().is_some_and(|s| s.contains("process-wide")))
    );
}

#[test]
fn counts_temporary_allocations_matching_heaptrack_semantics() {
    // Nested: ALLOC A, ALLOC B, FREE B, FREE A -> only B is temporary.
    let nested = profile(
        "ALLOC 0x10-0x1f [size=16]: a\n\
ALLOC 0x20-0x3f [size=32]: b\n\
FREE  0x20: free b\n\
FREE  0x10: free a\n",
    )
    .unwrap();
    assert_eq!(nested["temporary_allocations"], 1);
    assert_eq!(nested["peak_heap_bytes"], 48);

    // Interleaved: ALLOC A, ALLOC B, FREE A, FREE B -> neither is temporary.
    let interleaved = profile(
        "ALLOC 0x10-0x1f [size=16]: a\n\
ALLOC 0x20-0x3f [size=32]: b\n\
FREE  0x10: free a\n\
FREE  0x20: free b\n",
    )
    .unwrap();
    assert_eq!(interleaved["temporary_allocations"], 0);
    assert_eq!(interleaved["peak_heap_bytes"], 48);

    // Reused addresses: two adjacent pairs reusing 0x20 plus one non-adjacent reuse.
    let reused = profile(
        "ALLOC 0x20-0x2f [size=16]: first\n\
FREE  0x20: free first\n\
ALLOC 0x20-0x3f [size=32]: second\n\
ALLOC 0x40-0x4f [size=16]: other\n\
FREE  0x20: free second\n\
ALLOC 0x20-0x27 [size=8]: third\n\
FREE  0x20: free third\n\
FREE  0x40: free other\n",
    )
    .unwrap();
    assert_eq!(reused["total_allocations"], 4);
    assert_eq!(reused["temporary_allocations"], 2);
    assert_eq!(reused["peak_heap_bytes"], 48);

    // VM events interleaved between ALLOC and FREE do not break temporary pairing.
    let vm_between = profile(
        "ALLOC 0x10-0x1f [size=16]: a\n\
VM_ALLOC 0x500-0x5ff [size=256]: vm\n\
VM_DEALLOC  0x500: vm\n\
FREE  0x10: free a\n",
    )
    .unwrap();
    assert_eq!(vm_between["total_allocations"], 1);
    assert_eq!(vm_between["temporary_allocations"], 1);
    assert_eq!(vm_between["peak_heap_bytes"], 16);
}

#[test]
fn rejects_compacted_stderr_and_inconsistent_or_truncated_history() {
    assert!(
        profile_with_stderr(
            "ALLOC 0x10-0x1f [size=16]: a\nFREE  0x10: a\n",
            "leaks(1) MallocStackLogging: recording malloc and VM allocation stacks to disk using standard recorder\n",
        )
        .is_err()
    );
    assert!(
        profile_with_stderr(
            "ALLOC 0x10-0x1f [size=16]: a\nFREE  0x10: a\n",
            "leaks(1) MallocStackLogging: recording malloc (and VM allocation) stacks using lite mode\n",
        )
        .is_err()
    );
    for events in [
        "VM_ALLOC 0x10-0x1f [size=16]: stack",
        "ALLOC bad",
        "ALLOC 0x10-0x1f [size=16]",
        "ALLOC 0x10-0x2f [size=16]: mismatch",
        "ALLOC 0x20-0x10 [size=16]: inverted",
        "FREE  0x12: unknown",
        "ALLOC 0x20-0x21 [size=2]: a\nALLOC 0x20-0x24 [size=5]: b",
        "malloc_history Report Version:  2.0\nProcess: work [1]\n----\nALLOC 0x10-0x1f [size=16]: a\n",
        "malloc_history Report Version:  2.0\nProcess: work [1]\n----\nALLOC 0x10-0x1f [size=16]: a\npartial\nBinary Images:\n",
        "malloc_history Report Version:  2.0\nProcess: work [1]\n",
    ] {
        assert!(profile(events).is_err(), "expected error for: {events:?}");
    }
}
