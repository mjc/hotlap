use pyroclast::cli::Cli;
use pyroclast::process::{CommandOutput, CommandRunner, CommandSpec};
use std::sync::Mutex;

struct Recorder {
    calls: Mutex<Vec<String>>,
    events: &'static str,
}

impl CommandRunner for Recorder {
    fn run(&self, cmd: &CommandSpec) -> std::io::Result<CommandOutput> {
        self.calls.lock().unwrap().push(cmd.program.clone());
        let stdout = match cmd.program.as_str() {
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
                Vec::new()
            }
            "malloc_history" => {
                assert!(std::path::Path::new(&cmd.args[0]).is_file());
                assert!(cmd.args.iter().any(|a| a == "-allEvents"));
                self.events.as_bytes().to_vec()
            }
            other => panic!("unexpected program {other}"),
        };
        Ok(CommandOutput {
            status_code: Some(0),
            stdout,
            stderr: vec![],
        })
    }
}

fn profile(events: &'static str) -> Result<serde_json::Value, String> {
    let root = tempfile::tempdir().unwrap();
    let runner = Recorder {
        calls: Mutex::default(),
        events,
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
    assert!(calls.starts_with(&["leaks".into(), "malloc_history".into()]));
    let output = result.map_err(|e| e.to_string())?;
    let manifest: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(manifest["actual_backend"], "macos_malloc_history");
    for path in manifest["artifacts"].as_array().unwrap() {
        assert!(std::path::Path::new(path.as_str().unwrap()).exists());
    }
    Ok(serde_json::from_slice(&std::fs::read(root.path().join("summary.json")).unwrap()).unwrap())
}

#[test]
fn tracks_peak_and_reused_addresses_excluding_vm_regions() {
    let result=profile("VM_ALLOC 0x500-0x5ff [size=256]: vm\nALLOC 0x10-0x1f [size=16]: a\nALLOC 0x20-0x3f [size=32]: b\nFREE  0x20: release\nALLOC 0x20-0x23 [size=4]: c\n").unwrap();
    assert_eq!(result["total_allocations"], 3);
    assert_eq!(result["peak_heap_bytes"], 48);
    assert_eq!(result["leaked_bytes"], 16);
}

#[test]
fn rejects_empty_or_inconsistent_heap_history() {
    for events in [
        "VM_ALLOC 0x10-0x1f [size=16]: stack",
        "ALLOC bad",
        "FREE  0x12: unknown",
        "ALLOC 0x20-0x21 [size=2]: a\nALLOC 0x20-0x24 [size=5]: b",
    ] {
        assert!(profile(events).is_err());
    }
}
