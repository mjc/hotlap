use std::cell::Cell;
use std::path::Path;

use hotlap::cli::Cli;
use hotlap::process::{CommandOutput, CommandRunner, CommandSpec};

const COOKIE: &str = "beam-lifecycle-cookie-canary";
const PID_FILE: &str = "profile.raw.heaptrack-target.pid";

fn run(
    platform: &str,
    output: &Path,
    argv: &[&str],
    runner: &impl CommandRunner,
) -> Result<hotlap::CliOutput, String> {
    let profile_options = [
        "hotlap",
        "memory",
        "--json",
        "--out",
        output.to_str().unwrap(),
        "--",
    ];
    hotlap::run_parsed_cli_with_runner_on_platform(
        Cli::parse_from(profile_options.into_iter().chain(argv.iter().copied())),
        runner,
        platform,
    )
    .map_err(|error| error.to_string())
}

fn output(status: i32, stdout: &str, stderr: &str) -> CommandOutput {
    CommandOutput {
        status_code: Some(status),
        stdout: stdout.as_bytes().to_vec(),
        stderr: stderr.as_bytes().to_vec(),
    }
}

struct Heaptrack {
    status: i32,
    streams: usize,
    print_status: i32,
    print_stdout: &'static str,
    print_stderr: &'static str,
    prints: Cell<usize>,
    expected_args: &'static [&'static str],
}

impl CommandRunner for Heaptrack {
    fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
        match command.program.as_str() {
            "heaptrack" => {
                assert_eq!(&command.args[..2], ["--record-only", "-o"]);
                assert_eq!(&command.args[3..], self.expected_args);
                for stream in 0..self.streams {
                    std::fs::write(
                        format!("{}.{}.zst", command.args[2], 4100 + stream),
                        format!("opaque command metadata {COOKIE}"),
                    )?;
                }
                Ok(output(
                    self.status,
                    "heaptrack-target.pid=4100
BEAM_PID=4100
",
                    &format!(
                        "launch -setcookie {COOKIE}
permission denied, diagnostic {COOKIE}"
                    ),
                ))
            }
            "heaptrack_print" => {
                self.prints.set(self.prints.get() + 1);
                assert!(Path::new(&command.args[0]).is_file());
                Ok(output(
                    self.print_status,
                    self.print_stdout,
                    self.print_stderr,
                ))
            }
            program => panic!("unexpected tool {program}"),
        }
    }
}

const ERL: &[&str] = &["erl", "+S", "2:2", "-setcookie", COOKIE, "-noshell"];
const DIRECT: &[&str] = &["beam.smp", "--", "-noshell"];

fn heaptrack(status: i32, streams: usize, args: &'static [&'static str]) -> Heaptrack {
    Heaptrack {
        status,
        streams,
        print_status: 0,
        print_stdout: "total allocations: 12
peak heap memory consumption: 640 bytes
total memory leaked: 20B
",
        print_stderr: "report -setcookie beam-lifecycle-cookie-canary",
        prints: Cell::new(0),
        expected_args: args,
    }
}

fn read_json(out: &Path, name: &str) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(out.join(name)).unwrap()).unwrap()
}

fn assert_no_persisted_cookie(out: &Path) {
    for entry in std::fs::read_dir(out).unwrap() {
        let entry = entry.unwrap();
        assert!(
            entry.file_type().unwrap().is_file(),
            "unexpected {}",
            entry.path().display()
        );
        let bytes = std::fs::read(entry.path()).unwrap();
        assert!(
            !String::from_utf8_lossy(&bytes).contains(COOKIE),
            "{}",
            entry.path().display()
        );
    }
}

#[test]
fn sigpipe_preserves_observed_counts_with_partial_coverage_and_redaction() {
    let out = tempfile::tempdir().unwrap();
    let runner = heaptrack(141, 1, ERL);
    run("linux", out.path(), ERL, &runner).unwrap();
    assert_eq!(runner.prints.get(), 1);
    let run = read_json(out.path(), "run.json");
    assert_eq!(run["exit_status"], 141);
    let diagnostics = run["diagnostics"].to_string();
    for text in ["SIGPIPE", "erl -emu_args_exit", "beam.smp"] {
        assert!(diagnostics.contains(text), "{diagnostics}");
    }
    let summary = read_json(out.path(), "summary.json");
    assert_eq!(summary["total_allocations"], 12);
    assert!(summary["peak_heap_bytes"].is_null());
    assert!(summary["leaked_bytes"].is_null());
    let capture = read_json(out.path(), "capture.json");
    assert_eq!(capture["series"][0]["coverage"]["status"], "partial");
    assert!(capture["series"][0]["process"]["pid"].is_null());
    assert!(!out.path().join(PID_FILE).exists());
    assert_no_persisted_cookie(out.path());
    assert_eq!(
        std::fs::read_to_string(out.path().join("command.txt")).unwrap(),
        "erl +S 2:2 -setcookie [REDACTED] -noshell\n"
    );
}

#[test]
fn no_usable_heaptrack_capture_reports_missing_hooks_denial_and_ambiguous_streams() {
    for (status, streams, print_status, expected) in [
        (0, 0, 0, "loads libheaptrack_preload"),
        (141, 0, 0, "SIGPIPE"),
        (1, 0, 0, "permission denied"),
        (0, 2, 0, "multiple heaptrack recordings"),
        (141, 1, 1, "heaptrack_print exited with Some(1)"),
    ] {
        let out = tempfile::tempdir().unwrap();
        let mut runner = heaptrack(status, streams, ERL);
        runner.print_status = print_status;
        let error = run("linux", out.path(), ERL, &runner).unwrap_err();
        assert!(error.contains(expected), "{error}");
        assert!(error.contains("erl -emu_args_exit"), "{error}");
        assert!(!error.contains(COOKIE), "{error}");
        assert_eq!(runner.prints.get(), usize::from(streams == 1));
        assert!(!out.path().join(PID_FILE).exists());
        assert!(!out.path().join("run.json").exists());
        assert_no_persisted_cookie(out.path());
    }
}

#[test]
fn direct_emulator_ignores_pid_claims_in_stdout_and_filenames() {
    let out = tempfile::tempdir().unwrap();
    std::fs::write(out.path().join(PID_FILE), b"4100\n").unwrap();
    let args = &["beam.smp", "--", "-noshell", "-setcookie", COOKIE];
    let runner = heaptrack(0, 1, args);
    run("linux", out.path(), args, &runner).unwrap();
    let capture = read_json(out.path(), "capture.json");
    assert!(capture["series"][0]["process"]["pid"].is_null());
    assert!(!out.path().join(PID_FILE).exists());
    assert_eq!(
        read_json(out.path(), "summary.json")["peak_heap_bytes"],
        640
    );
    assert_no_persisted_cookie(out.path());
}

#[test]
fn printer_without_usable_beam_measurements_does_not_publish_a_capture() {
    for (stdout, stderr, expected) in [
        (
            "reading file for beam.smp\n",
            "",
            "did not report an allocation count",
        ),
        (
            "total allocations: 0\n",
            "",
            "zero allocations for a BEAM launch",
        ),
        (
            "total allocations: 12\n",
            "Duplicated debuggee entry - corrupt data file?\n",
            "multiple debuggee records",
        ),
    ] {
        let out = tempfile::tempdir().unwrap();
        let mut runner = heaptrack(0, 1, DIRECT);
        runner.print_stdout = stdout;
        runner.print_stderr = stderr;
        let error = run("linux", out.path(), DIRECT, &runner).unwrap_err();
        assert!(error.contains(expected), "{error}");
        assert!(!out.path().join("run.json").exists());
        assert!(!out.path().join(PID_FILE).exists());
    }
}

struct Macos {
    stop: bool,
    capture_status: i32,
    expected_args: &'static [&'static str],
}

impl CommandRunner for Macos {
    fn run_with_stop_hook(
        &self,
        command: &CommandSpec,
        on_stop: &mut dyn FnMut(u32) -> std::io::Result<()>,
    ) -> std::io::Result<CommandOutput> {
        assert_eq!(command.program, self.expected_args[0]);
        assert_eq!(command.args, self.expected_args[1..]);
        assert!(
            command
                .env
                .contains(&("MallocStackLoggingNoCompact".into(), "1".into()))
        );
        if self.stop {
            on_stop(u32::MAX)?;
        }
        if self.expected_args == MIX_COMPILER {
            return Ok(output(
                1,
                "",
                &format!("erl_child_setup: failed with error 9 on line 211\n-setcookie {COOKIE}"),
            ));
        }
        Ok(output(
            0,
            "workload completed
",
            &format!("workload -setcookie {COOKIE}"),
        ))
    }

    fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
        match command.program.as_str() {
            "leaks"
                if command
                    .args
                    .iter()
                    .any(|arg| arg.starts_with("--outputGraph=")) =>
            {
                assert_eq!(
                    self.expected_args[0], "beam.smp",
                    "captured an unverified wrapper"
                );
                if self.capture_status == 0 {
                    let graph = command
                        .args
                        .iter()
                        .find_map(|arg| arg.strip_prefix("--outputGraph="))
                        .unwrap();
                    std::fs::write(graph, format!("opaque graph {COOKIE}"))?;
                }
                Ok(output(
                    self.capture_status,
                    "",
                    &format!("task_for_pid denied {COOKIE}"),
                ))
            }
            "malloc_history" => Ok(output(
                0,
                "malloc_history Report Version: 2.0
Process: beam.smp [42]
----
FREE 0x50: orphan
VM_ALLOC 0x100-0x1ff [size=256]: carrier
ALLOC 0x10-0x1f [size=16]: malloc
FREE 0x10: free
Binary Images:
",
                "",
            )),
            "leaks" => Ok(output(
                1,
                "Process 42: 1 leak for 32 total leaked bytes.
",
                "",
            )),
            program => panic!("unexpected tool {program}"),
        }
    }
}

const MIX: &[&str] = &["mix", "test", "--cookie", COOKIE, "--trace"];
const MIX_COMPILER: &[&str] = &["mix", "run", "--cookie", COOKIE, "bench.exs"];
const MAC_DIRECT: &[&str] = &["beam.smp", "--", "-setcookie", COOKIE, "-noshell"];

#[test]
fn macos_early_exit_and_wrapper_stop_report_missing_emulator_hook() {
    for stop in [false, true] {
        let out = tempfile::tempdir().unwrap();
        let runner = Macos {
            stop,
            capture_status: 0,
            expected_args: MIX,
        };
        let error = run("macos", out.path(), MIX, &runner).unwrap_err();
        assert!(error.contains("did not capture a memgraph"), "{error}");
        assert!(error.contains("erl -emu_args_exit"), "{error}");
        assert_eq!(
            error.contains("unverified launcher image was skipped"),
            stop
        );
        assert!(!error.contains(COOKIE));
        assert_no_persisted_cookie(out.path());
    }
}

#[test]
fn macos_mix_child_setup_error_has_runtime_capture_guidance() {
    let out = tempfile::tempdir().unwrap();
    let runner = Macos {
        stop: false,
        capture_status: 0,
        expected_args: MIX_COMPILER,
    };
    let error = run("macos", out.path(), MIX_COMPILER, &runner).unwrap_err();
    assert!(
        error.contains("OTP child setup reported a bad file descriptor"),
        "{error}"
    );
    assert!(error.contains("runtime-only capture"), "{error}");
    assert!(!error.contains(COOKIE));
    assert_no_persisted_cookie(out.path());
}

#[test]
fn macos_denied_capture_is_unavailable_and_redacted() {
    let out = tempfile::tempdir().unwrap();
    let runner = Macos {
        stop: true,
        capture_status: 1,
        expected_args: MAC_DIRECT,
    };
    let error = run("macos", out.path(), MAC_DIRECT, &runner).unwrap_err();
    assert!(error.contains("task_for_pid denied"), "{error}");
    assert!(!error.contains(COOKIE));
    assert!(!out.path().join("run.json").exists());
    assert_no_persisted_cookie(out.path());
}

#[test]
fn macos_direct_orphan_free_keeps_allocations_and_separate_leak_totals() {
    let out = tempfile::tempdir().unwrap();
    let runner = Macos {
        stop: true,
        capture_status: 0,
        expected_args: MAC_DIRECT,
    };
    run("macos", out.path(), MAC_DIRECT, &runner).unwrap();
    let summary = read_json(out.path(), "summary.json");
    assert_eq!(summary["total_allocations"], 1);
    assert!(summary["peak_heap_bytes"].is_null());
    assert_eq!(summary["temporary_allocations"], 1);
    assert_eq!(summary["leaked_bytes"], 32);
    let capture = read_json(out.path(), "capture.json");
    assert_eq!(capture["series"][0]["coverage"]["status"], "partial");
    assert!(!out.path().join("profile.raw.memgraph").exists());
    assert_no_persisted_cookie(out.path());
}

#[cfg(target_os = "linux")]
mod linux_pid_evidence {
    use super::{CommandOutput, CommandRunner, CommandSpec, PID_FILE, output, read_json, run};
    use std::os::unix::fs::PermissionsExt as _;
    use std::process::Command;

    struct LiveRecorder {
        script: std::path::PathBuf,
        multiple_writers: bool,
    }

    impl CommandRunner for LiveRecorder {
        fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
            match command.program.as_str() {
                "heaptrack" => {
                    let recorded = Command::new(&self.script)
                        .args(&command.args)
                        .env(
                            "SECOND_WRITER",
                            if self.multiple_writers { "1" } else { "0" },
                        )
                        .output()?;
                    Ok(CommandOutput {
                        status_code: recorded.status.code(),
                        stdout: recorded.stdout,
                        stderr: recorded.stderr,
                    })
                }
                "heaptrack_print" => Ok(output(0, "total allocations: 7\n", "")),
                program => panic!("unexpected tool {program}"),
            }
        }
    }

    fn build_fixture(directory: &std::path::Path) {
        let file = |name: &str| directory.join(name);
        std::fs::write(
            file("emulator.c"),
            r#"#include <stdio.h>
#include <unistd.h>
int main(void) {
    puts("erts_internal erl_init");
    usleep(300000);
    return 0;
}
"#,
        )
        .unwrap();
        std::fs::write(
            file("preload.c"),
            r#"#include <fcntl.h>
#include <stdlib.h>
__attribute__((constructor))
static void start(void) {
    const char *fifo = getenv("DUMP_HEAPTRACK_OUTPUT");
    if (!fifo || open(fifo, O_WRONLY) == -1)
        _Exit(3);
    unsetenv("DUMP_HEAPTRACK_OUTPUT");
    unsetenv("LD_PRELOAD");
}
"#,
        )
        .unwrap();
        let beam = file("beam.smp");
        for (source, args, binary) in [
            ("emulator.c", &[] as &[&str], &beam),
            (
                "preload.c",
                &["-shared", "-fPIC"],
                &file("libheaptrack_preload.so"),
            ),
        ] {
            assert!(
                Command::new("cc")
                    .args(args)
                    .arg(file(source))
                    .arg("-o")
                    .arg(binary)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let script = file("heaptrack");
        std::fs::write(
            &script,
            r#"#!/bin/sh
set -eu
fifo="/tmp/heaptrack_fifo$$"
mkfifo "$fifo"
trap 'rm -f "$fifo"' EXIT
exec 3<>"$fifo"
LD_PRELOAD="${0%/*}/libheaptrack_preload.so" DUMP_HEAPTRACK_OUTPUT="$fifo" "$4" &
pid=$!
printf '%s\n' "$pid" > "${0%/*}/expected.pid"
printf 'BEAM_PID=%s\n' "$$"
if [ "$SECOND_WRITER" = 1 ]; then
    LD_PRELOAD="${0%/*}/libheaptrack_preload.so" DUMP_HEAPTRACK_OUTPUT="$fifo" "$4" &
    wait "$!"
fi
wait "$pid"
printf 'profile data\n' > "$3"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn pid_evidence_requires_a_unique_native_fifo_writer() {
        let fixture = tempfile::tempdir().unwrap();
        build_fixture(fixture.path());
        let file = |name: &str| fixture.path().join(name);
        let beam = file("beam.smp");
        for multiple_writers in [false, true] {
            let out = tempfile::tempdir().unwrap();
            let runner = LiveRecorder {
                script: file("heaptrack"),
                multiple_writers,
            };
            run("linux", out.path(), &[beam.to_str().unwrap()], &runner).unwrap();
            let capture = read_json(out.path(), "capture.json");
            let run = read_json(out.path(), "run.json");
            let pid_path = out.path().join(PID_FILE);
            if multiple_writers {
                assert!(!pid_path.exists());
                assert!(capture["series"][0]["process"]["pid"].is_null());
            } else {
                let pid = std::fs::read_to_string(pid_path).unwrap();
                assert_eq!(pid, std::fs::read_to_string(file("expected.pid")).unwrap());
                assert_eq!(
                    capture["series"][0]["process"]["pid"],
                    pid.trim().parse::<u32>().unwrap()
                );
                assert!(
                    run["artifacts"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|entry| entry.as_str().unwrap().ends_with(PID_FILE))
                );
            }
        }
    }
}
