//! Runs the BEAM control matrix (unprofiled, native CPU, optional sidecar,
//! and optional helper) without Python, retaining private machine-readable
//! observations even when a command fails to spawn, times out, or is interrupted.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const EXPECTED_CHECKSUM: i64 = 2_974_731_200_957_136_516;
const PHASES: &[&str] = &[
    "cpu",
    "normal_nif",
    "dirty_cpu",
    "dirty_io",
    "alloc",
    "mailbox",
    "receive",
    "ets",
];
const DEFAULT_TIMEOUT_SECS: f64 = 120.0;
const GRACE_DURATION: Duration = Duration::from_secs(5);
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const VERSION_PROBE_GRACE: Duration = Duration::from_millis(250);

#[derive(Debug, Eq, PartialEq)]
struct CliArgs {
    output: PathBuf,
    with_sidecar: bool,
    timeout_secs: f64_wrapper::PositiveFinite,
    helper: Vec<String>,
}

mod f64_wrapper {
    #[derive(Clone, Copy, Debug)]
    pub struct PositiveFinite(pub f64);

    impl Eq for PositiveFinite {}

    impl PartialEq for PositiveFinite {
        fn eq(&self, other: &Self) -> bool {
            self.0.to_bits() == other.0.to_bits()
        }
    }
}

#[derive(Debug)]
struct RunOutcome {
    name: String,
    workload_status: Option<i32>,
    spawn_error: Option<String>,
    cancelled: bool,
    timed_out: bool,
    elapsed_seconds: f64,
    log: String,
}

impl RunOutcome {
    fn failed(name: &str, log: String, start: Instant, err: String) -> Self {
        Self {
            name: name.to_owned(),
            workload_status: None,
            spawn_error: Some(err),
            cancelled: false,
            timed_out: false,
            elapsed_seconds: start.elapsed().as_secs_f64(),
            log,
        }
    }

    fn finished(
        name: &str,
        log: String,
        start: Instant,
        status: Option<i32>,
        cancelled: bool,
        timed_out: bool,
    ) -> Self {
        Self {
            name: name.to_owned(),
            workload_status: status,
            spawn_error: None,
            cancelled,
            timed_out,
            elapsed_seconds: start.elapsed().as_secs_f64(),
            log,
        }
    }
}

fn parse_args(args: &[String]) -> Result<CliArgs, String> {
    let mut output: Option<PathBuf> = None;
    let mut with_sidecar = false;
    let mut timeout_secs = DEFAULT_TIMEOUT_SECS;
    let mut helper = Vec::new();
    let mut idx = 0_usize;
    while idx < args.len() {
        let arg = &args[idx];
        if arg == "--helper" {
            let rest = &args[idx + 1..];
            if rest.is_empty() {
                return Err("--helper requires a command".to_owned());
            }
            if rest.iter().any(String::is_empty) {
                return Err("helper arguments cannot be empty".to_owned());
            }
            helper = rest.to_vec();
            break;
        } else if arg == "--with-sidecar" {
            with_sidecar = true;
        } else if arg == "--timeout-seconds" {
            let value = args
                .get(idx + 1)
                .ok_or_else(|| "--timeout-seconds requires a value".to_owned())?;
            let parsed = value
                .parse::<f64>()
                .map_err(|_| "--timeout-seconds must be a finite positive number".to_owned())?;
            if !parsed.is_finite() || parsed <= 0.0 {
                return Err("--timeout-seconds must be positive".to_owned());
            }
            timeout_secs = parsed;
            idx += 2;
            continue;
        } else if arg.starts_with('-') {
            return Err(format!("unrecognized argument: {arg}"));
        } else if output.is_none() {
            output = Some(PathBuf::from(arg));
        } else {
            return Err(format!("unexpected positional argument: {arg}"));
        }
        idx += 1;
    }
    let output = output.ok_or_else(|| {
        "usage: beam-control-matrix OUTPUT [--with-sidecar] [--timeout-seconds SECS] [--helper CMD [ARGS...]]"
            .to_owned()
    })?;
    Ok(CliArgs {
        output,
        with_sidecar,
        timeout_secs: f64_wrapper::PositiveFinite(timeout_secs),
        helper,
    })
}

fn checksum_from(path: &Path) -> (Option<i64>, usize) {
    let Ok(text) = fs::read_to_string(path) else {
        return (None, 0);
    };
    let mut checksum: Option<i64> = None;
    let mut phases: Vec<String> = Vec::new();
    for line in text.lines() {
        let Ok(Value::Object(row)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match row.get("type").and_then(Value::as_str) {
            Some("phase") => {
                if let Some(phase) = row.get("phase").and_then(Value::as_str) {
                    phases.push(phase.to_owned());
                } else {
                    phases.push(String::new());
                }
            }
            Some("run_end") => {
                if let Some(val) = row.get("total_checksum").and_then(Value::as_i64) {
                    let expected = phases.iter().map(String::as_str).collect::<Vec<_>>();
                    if checksum.is_some() || expected != PHASES {
                        return (None, phases.len());
                    }
                    checksum = Some(val);
                }
            }
            _ => {}
        }
    }
    (checksum, phases.len())
}

#[cfg(unix)]
fn configure_group(cmd: &mut Command) {
    use std::os::unix::process::CommandExt as _;
    cmd.process_group(0);
}

#[cfg(not(unix))]
fn configure_group(_cmd: &mut Command) {}

#[cfg(unix)]
fn group_alive(pid: u32) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    let Some(group) = rustix::process::Pid::from_raw(raw) else {
        return false;
    };
    rustix::process::test_kill_process_group(group).is_ok()
}

#[cfg(not(unix))]
fn group_alive(_pid: u32) -> bool {
    false
}

#[cfg(unix)]
fn signal_group(pid: u32, kill: bool) {
    let Ok(raw) = i32::try_from(pid) else {
        return;
    };
    let Some(group) = rustix::process::Pid::from_raw(raw) else {
        return;
    };
    let sig = if kill {
        rustix::process::Signal::KILL
    } else {
        rustix::process::Signal::TERM
    };
    let _ = rustix::process::kill_process_group(group, sig);
}

#[cfg(not(unix))]
fn signal_group(_pid: u32, _kill: bool) {}

fn stop_group(child: &mut Child, grace: Duration) {
    let pid = child.id();
    signal_group(pid, false);
    let deadline = Instant::now() + grace;
    loop {
        let leader_done = child.try_wait().ok().flatten().is_some();
        if leader_done && !group_alive(pid) {
            return;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    signal_group(pid, true);
    let _ = child.wait();
}

fn run_one(
    name: &str,
    cmd_args: &[String],
    cwd: &Path,
    log_path: &Path,
    timeout: Duration,
    cancel_flag: &AtomicBool,
    grace: Duration,
) -> RunOutcome {
    let start = Instant::now();
    let log_name = log_path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let log_file = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(log_path)
    {
        Ok(file) => file,
        Err(err) => {
            return RunOutcome::failed(
                name,
                log_name,
                start,
                format!("failed to create log: {err}"),
            );
        }
    };
    let stderr_file = match log_file.try_clone() {
        Ok(file) => file,
        Err(err) => {
            return RunOutcome::failed(
                name,
                log_name,
                start,
                format!("failed to clone log handle: {err}"),
            );
        }
    };
    let Some((program, rest)) = cmd_args.split_first() else {
        return RunOutcome::failed(name, log_name, start, "empty command".to_owned());
    };
    let mut cmd = Command::new(program);
    cmd.args(rest)
        .current_dir(cwd)
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(stderr_file));
    configure_group(&mut cmd);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => return RunOutcome::failed(name, log_name, start, err.to_string()),
    };
    let deadline = start + timeout;
    loop {
        if cancel_flag.load(Ordering::Relaxed) {
            stop_group(&mut child, grace);
            return RunOutcome::finished(name, log_name, start, Some(130), true, false);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                return RunOutcome::finished(name, log_name, start, status.code(), false, false);
            }
            Ok(None) => {}
            Err(err) => {
                stop_group(&mut child, grace);
                return RunOutcome::failed(name, log_name, start, err.to_string());
            }
        }
        if Instant::now() >= deadline {
            stop_group(&mut child, grace);
            return RunOutcome::finished(name, log_name, start, Some(124), false, true);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn prepare_private_dir(output: &Path) -> io::Result<PathBuf> {
    #[cfg(unix)]
    {
        use rustix::fs::Mode;
        let _ = rustix::process::umask(Mode::from_bits_truncate(0o077));
    }
    let resolved = if output.is_absolute() {
        output.to_path_buf()
    } else {
        std::env::current_dir()?.join(output)
    };
    if resolved.exists() {
        if !resolved.is_dir() || fs::read_dir(&resolved)?.next().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "output must be a new or empty directory",
            ));
        }
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&resolved)?;
        }
        #[cfg(not(unix))]
        fs::create_dir_all(&resolved)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let meta = fs::metadata(&resolved)?;
        if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "output must be private to the current user",
            ));
        }
    }
    Ok(resolved)
}

fn probe_version(
    program: &str,
    args: &[&str],
    cwd: &Path,
    out_dir: &Path,
    label: &str,
    timeout: Duration,
    cancel_flag: &AtomicBool,
) -> String {
    if cancel_flag.load(Ordering::Relaxed) {
        return "unavailable: cancelled".to_owned();
    }
    let log_path = out_dir.join(format!(".version-probe-{label}.log"));
    let _ = fs::remove_file(&log_path);
    let mut cmd_args = Vec::with_capacity(args.len() + 1);
    cmd_args.push(program.to_owned());
    cmd_args.extend(args.iter().map(|s| (*s).to_owned()));
    let outcome = run_one(
        label,
        &cmd_args,
        cwd,
        &log_path,
        timeout,
        cancel_flag,
        VERSION_PROBE_GRACE,
    );
    let output = fs::read_to_string(&log_path).unwrap_or_default();
    let _ = fs::remove_file(&log_path);
    if outcome.cancelled {
        return "unavailable: cancelled".to_owned();
    }
    if outcome.timed_out {
        return "unavailable: timed out".to_owned();
    }
    if let Some(err) = outcome.spawn_error {
        return format!("unavailable: {err}");
    }
    output.trim().to_owned()
}

fn resolve_hotlap_bin() -> String {
    let raw = std::env::var("HOTLAP_BIN").unwrap_or_else(|_| "hotlap".to_owned());
    if raw.contains('/') {
        let path = PathBuf::from(&raw);
        fs::canonicalize(&path)
            .unwrap_or(path)
            .display()
            .to_string()
    } else {
        raw
    }
}

fn sidecar_evidence(run_dir: &Path, export: &Path) -> serde_json::Map<String, Value> {
    let mut evidence = serde_json::Map::new();
    evidence.insert("joined".to_owned(), Value::Bool(false));
    if !export.is_file() {
        return evidence;
    }
    let digest = (|| -> io::Result<String> {
        let mut reader = File::open(export)?;
        let mut hasher = blake3::Hasher::new();
        io::copy(&mut reader, &mut hasher)?;
        Ok(hasher.finalize().to_hex().to_string())
    })();
    match digest {
        Ok(hex) => {
            evidence.insert("export_blake3".to_owned(), Value::String(hex));
        }
        Err(err) => {
            evidence.insert("read_error".to_owned(), Value::String(err.to_string()));
            return evidence;
        }
    }
    let read_result = (|| -> Result<(u64, u64, bool), String> {
        let summary_raw =
            fs::read_to_string(run_dir.join("beam/summary.json")).map_err(|e| e.to_string())?;
        let capture_raw =
            fs::read_to_string(run_dir.join("beam/capture.json")).map_err(|e| e.to_string())?;
        let summary: Value = serde_json::from_str(&summary_raw).map_err(|e| e.to_string())?;
        let capture: Value = serde_json::from_str(&capture_raw).map_err(|e| e.to_string())?;
        if capture.get("record_target").and_then(Value::as_str) != Some("beam_sidecar") {
            return Err("unexpected record_target".to_owned());
        }
        let process_records = summary
            .get("process_records")
            .and_then(Value::as_u64)
            .ok_or_else(|| "missing process_records".to_owned())?;
        let dropped_procs = summary
            .get("dropped_procs")
            .and_then(Value::as_u64)
            .ok_or_else(|| "missing dropped_procs".to_owned())?;
        let has_footer = summary.get("has_footer").and_then(Value::as_bool) == Some(true);
        Ok((process_records, dropped_procs, has_footer))
    })();
    match read_result {
        Ok((process_records, dropped_procs, has_footer)) => {
            evidence.insert("process_records".to_owned(), json!(process_records));
            evidence.insert("dropped_procs".to_owned(), json!(dropped_procs));
            evidence.insert(
                "joined".to_owned(),
                Value::Bool(process_records > 0 && has_footer),
            );
        }
        Err(err) => {
            if err != "unexpected record_target" {
                evidence.insert("read_error".to_owned(), Value::String(err));
            }
        }
    }
    evidence
}

fn outcome_to_json(out: &Path, outcome: &RunOutcome) -> (Value, bool) {
    let mut row = serde_json::Map::new();
    row.insert("name".to_owned(), json!(outcome.name));
    row.insert("cancelled".to_owned(), json!(outcome.cancelled));
    row.insert("timed_out".to_owned(), json!(outcome.timed_out));
    row.insert("elapsed_seconds".to_owned(), json!(outcome.elapsed_seconds));
    row.insert("log".to_owned(), json!(outcome.log));
    if let Some(err) = &outcome.spawn_error {
        row.insert("spawn_error".to_owned(), json!(err));
    }
    let ok = if outcome.name == "native" || outcome.name == "sidecar" {
        let run_dir = out.join(if outcome.name == "sidecar" {
            "joined"
        } else {
            "hotlap-cpu"
        });
        row.insert("profiler_status".to_owned(), json!(outcome.workload_status));
        let recorded_status = fs::read_to_string(run_dir.join("run.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v.get("exit_status").and_then(Value::as_i64));
        row.insert("workload_status".to_owned(), json!(recorded_status));
        let (checksum, phases) = checksum_from(&run_dir.join("stdout.log"));
        let checksum_ok = checksum == Some(EXPECTED_CHECKSUM) && phases == PHASES.len();
        row.insert("checksum".to_owned(), json!(checksum));
        row.insert("completed_phases".to_owned(), json!(phases));
        row.insert("checksum_ok".to_owned(), json!(checksum_ok));
        let joined_ok = if outcome.name == "sidecar" {
            let evidence = sidecar_evidence(&run_dir, &out.join("runtime.jsonl"));
            let joined = evidence.get("joined").and_then(Value::as_bool) == Some(true);
            for (key, value) in evidence {
                row.insert(key, value);
            }
            joined
        } else {
            true
        };
        outcome.spawn_error.is_none()
            && !outcome.timed_out
            && !outcome.cancelled
            && outcome.workload_status == Some(0)
            && recorded_status == Some(0)
            && checksum_ok
            && joined_ok
    } else if outcome.name == "unprofiled" {
        row.insert("profiler_status".to_owned(), Value::Null);
        row.insert("workload_status".to_owned(), json!(outcome.workload_status));
        let (checksum, phases) = checksum_from(&out.join("unprofiled.log"));
        let checksum_ok = checksum == Some(EXPECTED_CHECKSUM) && phases == PHASES.len();
        row.insert("checksum".to_owned(), json!(checksum));
        row.insert("completed_phases".to_owned(), json!(phases));
        row.insert("checksum_ok".to_owned(), json!(checksum_ok));
        outcome.spawn_error.is_none()
            && !outcome.timed_out
            && !outcome.cancelled
            && outcome.workload_status == Some(0)
            && checksum_ok
    } else {
        row.insert("profiler_status".to_owned(), Value::Null);
        row.insert("workload_status".to_owned(), json!(outcome.workload_status));
        outcome.spawn_error.is_none()
            && !outcome.timed_out
            && !outcome.cancelled
            && outcome.workload_status == Some(0)
    };
    (Value::Object(row), ok)
}

fn matrix_commands(
    out: &Path,
    hotlap: &str,
    with_sidecar: bool,
    helper: &[String],
) -> Vec<(&'static str, Vec<String>)> {
    let mut commands: Vec<(&'static str, Vec<String>)> = vec![
        (
            "unprofiled",
            ["mix", "run", "--no-compile", "bench.exs"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        ),
        (
            "native",
            vec![
                hotlap.to_owned(),
                "cpu".to_owned(),
                "--json".to_owned(),
                "--out".to_owned(),
                out.join("hotlap-cpu").display().to_string(),
                "--".to_owned(),
                "mix".to_owned(),
                "run".to_owned(),
                "--no-compile".to_owned(),
                "bench.exs".to_owned(),
            ],
        ),
    ];
    if with_sidecar {
        let ebin = out.join("ebin");
        let export = out.join("runtime.jsonl");
        commands.push((
            "sidecar",
            vec![
                hotlap.to_owned(),
                "cpu".to_owned(),
                "--json".to_owned(),
                "--out".to_owned(),
                out.join("joined").display().to_string(),
                "--beam-sidecar".to_owned(),
                export.display().to_string(),
                "--".to_owned(),
                "mix".to_owned(),
                "run".to_owned(),
                "--no-compile".to_owned(),
                "sidecar.exs".to_owned(),
                ebin.display().to_string(),
                export.display().to_string(),
            ],
        ));
    }
    if !helper.is_empty() {
        commands.push(("authorized_helper", helper.to_vec()));
    }
    commands
}

fn compile_sidecar_exporter(
    workload_dir: &Path,
    out: &Path,
    timeout: Duration,
    cancel_flag: &AtomicBool,
) -> io::Result<Option<RunOutcome>> {
    let ebin = out.join("ebin");
    fs::create_dir(&ebin)?;
    let source =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("crates/hotlap-beam/src/hotlap_beam.erl");
    let erlc_outcome = run_one(
        "erlc",
        &[
            "erlc".to_owned(),
            "-Werror".to_owned(),
            "-o".to_owned(),
            ebin.display().to_string(),
            source.display().to_string(),
        ],
        workload_dir,
        &out.join("erlc.log"),
        timeout,
        cancel_flag,
        GRACE_DURATION,
    );
    let erlc_ok = erlc_outcome.spawn_error.is_none()
        && !erlc_outcome.timed_out
        && !erlc_outcome.cancelled
        && erlc_outcome.workload_status == Some(0);
    if erlc_ok {
        Ok(None)
    } else {
        Ok(Some(erlc_outcome))
    }
}

fn collect_versions(
    workload_dir: &Path,
    out: &Path,
    hotlap: &str,
    cancel_flag: &AtomicBool,
) -> Value {
    json!({
        "erl": probe_version(
            "erl",
            &[
                "-noshell",
                "-eval",
                "io:format(\"OTP ~s ERTS ~s~n\", [erlang:system_info(otp_release), erlang:system_info(version)]), halt().",
            ],
            workload_dir,
            out,
            "erl",
            VERSION_PROBE_TIMEOUT,
            cancel_flag,
        ),
        "elixir": probe_version(
            "elixir",
            &["--version"],
            workload_dir,
            out,
            "elixir",
            VERSION_PROBE_TIMEOUT,
            cancel_flag,
        ),
        "hotlap": probe_version(
            hotlap,
            &["--version"],
            workload_dir,
            out,
            "hotlap",
            VERSION_PROBE_TIMEOUT,
            cancel_flag,
        ),
    })
}

fn execute_matrix(
    workload_dir: &Path,
    out: &Path,
    hotlap: &str,
    with_sidecar: bool,
    timeout: Duration,
    helper: &[String],
    cancel_flag: &AtomicBool,
) -> io::Result<i32> {
    let mut runs = Vec::new();
    let mut all_ok = true;
    let mut cancelled = false;

    let compile_outcome = run_one(
        "compile",
        &["mix".to_owned(), "compile".to_owned()],
        workload_dir,
        &out.join("compile.log"),
        timeout,
        cancel_flag,
        GRACE_DURATION,
    );
    let mut ready = compile_outcome.spawn_error.is_none()
        && !compile_outcome.timed_out
        && !compile_outcome.cancelled
        && compile_outcome.workload_status == Some(0);
    if !ready {
        all_ok = false;
        cancelled = compile_outcome.cancelled;
        let (row, _) = outcome_to_json(out, &compile_outcome);
        runs.push(row);
    }
    if ready
        && with_sidecar
        && let Some(erlc_outcome) =
            compile_sidecar_exporter(workload_dir, out, timeout, cancel_flag)?
    {
        ready = false;
        all_ok = false;
        cancelled = erlc_outcome.cancelled;
        let (row, _) = outcome_to_json(out, &erlc_outcome);
        runs.push(row);
    }
    if ready {
        for (name, cmd) in matrix_commands(out, hotlap, with_sidecar, helper) {
            let log_path = out.join(format!("{name}.log"));
            let outcome = run_one(
                name,
                &cmd,
                workload_dir,
                &log_path,
                timeout,
                cancel_flag,
                GRACE_DURATION,
            );
            let is_cancelled = outcome.cancelled;
            let (row, ok) = outcome_to_json(out, &outcome);
            runs.push(row);
            if !ok {
                all_ok = false;
            }
            if is_cancelled {
                cancelled = true;
                break;
            }
        }
    }

    let versions = collect_versions(workload_dir, out, hotlap, cancel_flag);
    if cancel_flag.load(Ordering::Relaxed) {
        cancelled = true;
    }
    let observations = json!({
        "platform": std::env::consts::OS,
        "machine": std::env::consts::ARCH,
        "hotlap_binary": hotlap,
        "cancelled": cancelled,
        "runs": runs,
        "versions": versions,
    });
    let obs_path = out.join("observations.json");
    let mut file = File::create(&obs_path)?;
    writeln!(file, "{}", serde_json::to_string_pretty(&observations)?)?;
    println!("{}", obs_path.display());
    if cancelled {
        Ok(130)
    } else if all_ok {
        Ok(0)
    } else {
        Ok(1)
    }
}

fn main() {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let parsed = match parse_args(&raw) {
        Ok(parsed) => parsed,
        Err(msg) => {
            eprintln!("error: {msg}");
            std::process::exit(2);
        }
    };
    let out = match prepare_private_dir(&parsed.output) {
        Ok(out) => out,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    };
    let cancel_flag = Arc::new(AtomicBool::new(false));
    #[cfg(unix)]
    {
        let _ = signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&cancel_flag));
        let _ = signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&cancel_flag));
    }
    let workload_dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/beam-control-workload");
    let hotlap = resolve_hotlap_bin();
    let timeout = Duration::from_secs_f64(parsed.timeout_secs.0);
    match execute_matrix(
        &workload_dir,
        &out,
        &hotlap,
        parsed.with_sidecar,
        timeout,
        &parsed.helper,
        &cancel_flag,
    ) {
        Ok(code) => std::process::exit(code),
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_requires_exact_integer_and_ordered_phases() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stdout.log");
        let mut lines: Vec<String> = PHASES
            .iter()
            .map(|phase| json!({"type": "phase", "phase": phase}).to_string())
            .collect();
        lines.push(json!({"type": "run_end", "total_checksum": EXPECTED_CHECKSUM}).to_string());
        fs::write(&path, lines.join("\n")).unwrap();
        assert_eq!(
            checksum_from(&path),
            (Some(EXPECTED_CHECKSUM), PHASES.len())
        );

        lines[2] = lines[1].clone();
        fs::write(&path, lines.join("\n")).unwrap();
        assert_eq!(checksum_from(&path).0, None);

        fs::write(
            &path,
            json!({"type": "run_end", "total_checksum": EXPECTED_CHECKSUM.to_string()}).to_string(),
        )
        .unwrap();
        assert_eq!(checksum_from(&path).0, None);
    }

    #[test]
    fn helper_captures_option_arguments_verbatim() {
        let args = [
            "out-dir",
            "--with-sidecar",
            "--timeout-seconds",
            "30",
            "--helper",
            "./wrapper.sh",
            "erl",
            "-noshell",
            "-eval",
            "halt().",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
        let parsed = parse_args(&args).unwrap();
        assert_eq!(parsed.output, PathBuf::from("out-dir"));
        assert!(parsed.with_sidecar);
        assert_eq!(parsed.timeout_secs.0, 30.0);
        assert_eq!(
            parsed.helper,
            vec!["./wrapper.sh", "erl", "-noshell", "-eval", "halt()."]
        );
        assert!(
            parse_args(&[
                "out".to_owned(),
                "--timeout-seconds".to_owned(),
                "nan".to_owned()
            ])
            .is_err()
        );
        assert!(
            parse_args(&[
                "out".to_owned(),
                "--timeout-seconds".to_owned(),
                "inf".to_owned()
            ])
            .is_err()
        );
        assert!(parse_args(&["out".to_owned(), "--helper".to_owned()]).is_err());
    }

    #[test]
    fn join_requires_capture_and_completed_export() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let export = root.join("runtime.jsonl");
        fs::write(&export, "{}\n").unwrap();
        let beam = root.join("beam");
        fs::create_dir(&beam).unwrap();
        assert_eq!(
            sidecar_evidence(root, &export).get("joined"),
            Some(&Value::Bool(false))
        );
        let capture = beam.join("capture.json");
        fs::write(
            &capture,
            json!({"record_target": "beam_sidecar"}).to_string(),
        )
        .unwrap();
        for (count, footer, expected) in [
            (1, Value::Null, false),
            (0, Value::Bool(true), false),
            (1, Value::Bool(true), true),
        ] {
            fs::write(
                beam.join("summary.json"),
                json!({"process_records": count, "dropped_procs": 0, "has_footer": footer})
                    .to_string(),
            )
            .unwrap();
            let ev = sidecar_evidence(root, &export);
            assert_eq!(ev.get("joined"), Some(&Value::Bool(expected)));
            assert!(ev.get("export_blake3").and_then(Value::as_str).is_some());
        }
        fs::write(&capture, json!({"record_target": "native"}).to_string()).unwrap();
        assert_eq!(
            sidecar_evidence(root, &export).get("joined"),
            Some(&Value::Bool(false))
        );
    }

    #[test]
    fn missing_hotlap_binary_still_writes_observations() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("run");
        fs::create_dir(&out).unwrap();
        let cancel = AtomicBool::new(false);
        let outcome = run_one(
            "native",
            &["/nonexistent/hotlap-missing".to_owned()],
            dir.path(),
            &out.join("native.log"),
            Duration::from_secs(5),
            &cancel,
            Duration::from_millis(50),
        );
        assert!(outcome.spawn_error.is_some());
        assert_eq!(outcome.workload_status, None);
        let (row, ok) = outcome_to_json(&out, &outcome);
        assert!(!ok);
        assert!(row.get("spawn_error").is_some());
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_surviving_descendants_after_leader_exits() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("descendant.alive");
        let cmd = vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            format!(
                "(trap '' TERM; while :; do sleep 0.05; done) & echo alive > '{}'; sleep 10",
                marker.display()
            ),
        ];
        let cancel = AtomicBool::new(false);
        let outcome = run_one(
            "timeout",
            &cmd,
            dir.path(),
            &dir.path().join("timeout.log"),
            Duration::from_millis(150),
            &cancel,
            Duration::from_millis(100),
        );
        assert!(outcome.timed_out);
        assert_eq!(outcome.workload_status, Some(124));
    }

    #[cfg(unix)]
    #[test]
    fn probe_version_times_out_and_respects_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = AtomicBool::new(false);
        let timed_out = probe_version(
            "/bin/sh",
            &["-c", "sleep 10"],
            dir.path(),
            dir.path(),
            "hung",
            Duration::from_millis(120),
            &cancel,
        );
        assert_eq!(timed_out, "unavailable: timed out");

        cancel.store(true, Ordering::Relaxed);
        let cancelled = probe_version(
            "/bin/sh",
            &["-c", "echo ok"],
            dir.path(),
            dir.path(),
            "cancelled",
            Duration::from_secs(5),
            &cancel,
        );
        assert_eq!(cancelled, "unavailable: cancelled");
    }
}
