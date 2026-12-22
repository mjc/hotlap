#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use hotlap::parsers::heaptrack::parse_heaptrack_summary;

const ACTOR_MODE: &str = "HOTLAP_HEAPTRACK_ATTACH_ACTOR_MODE";
const ACTOR_READY: &str = "HOTLAP_HEAPTRACK_ATTACH_ACTOR_READY";
const ACTOR_STOP: &str = "HOTLAP_HEAPTRACK_ATTACH_ACTOR_STOP";
const ACTOR_TICKS: &str = "HOTLAP_HEAPTRACK_ATTACH_ACTOR_TICKS";

#[derive(Clone, Debug)]
struct ProcessIdentity {
    pid: i32,
    start: String,
    group: i32,
    command: Vec<u8>,
}

impl ProcessIdentity {
    fn read(pid: i32) -> Option<Self> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let fields: Vec<_> = stat.rsplit_once(") ")?.1.split_whitespace().collect();
        Some(Self {
            pid,
            start: fields.get(19)?.to_string(),
            group: fields.get(2)?.parse().ok()?,
            command: std::fs::read(format!("/proc/{pid}/cmdline")).ok()?,
        })
    }

    fn same_process(&self) -> bool {
        Self::read(self.pid).is_some_and(|current| {
            current.start == self.start
                && current.group == self.group
                && current.command == self.command
        })
    }

    fn signal(&self, signal: i32) -> bool {
        if self.same_process()
            && let (Some(pid), Some(signal)) = (
                rustix::process::Pid::from_raw(self.pid),
                rustix::process::Signal::from_named_raw(signal),
            )
        {
            rustix::process::kill_process(pid, signal).is_ok()
        } else {
            false
        }
    }
}

struct ChildGuard {
    child: Option<Child>,
    leader: Option<ProcessIdentity>,
}

impl ChildGuard {
    fn spawn(mut command: Command) -> Self {
        let child = command.spawn().expect("spawn child process");
        let pid = i32::try_from(child.id()).expect("child PID fits in i32");
        let leader = ProcessIdentity::read(pid);
        Self {
            child: Some(child),
            leader,
        }
    }

    fn pid(&self) -> u32 {
        self.child.as_ref().expect("owned child").id()
    }

    fn exit_code(&self) -> Option<i32> {
        use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};

        let child = self.child.as_ref()?;
        // WNOWAIT keeps the child's PID pinned for cleanup.
        let status = waitid(
            WaitId::Pid(Pid::from_child(child)),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        )
        .unwrap()?;
        status
            .exit_status()
            .or_else(|| status.terminating_signal().map(|signal| 128 + signal))
    }

    fn wait_exit(&mut self, timeout: Duration, label: &str) -> i32 {
        assert!(
            wait_until(|| self.exit_code().is_some(), timeout),
            "{label} did not exit within {timeout:?}"
        );
        let status = self
            .child
            .as_mut()
            .expect("owned child")
            .wait()
            .expect("reap child");
        self.child = None;
        status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(1))
    }

    fn stop_gracefully(&mut self, stop_file: &Path, timeout: Duration) {
        let _ = std::fs::write(stop_file, b"stop");
        if let Some(identity) = &self.leader {
            let _ = identity.signal(libc::SIGTERM);
        }
        if wait_until(|| self.exit_code().is_some(), timeout)
            && let Some(mut child) = self.child.take()
        {
            let _ = child.wait();
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(leader) = &self.leader
            && leader.group == leader.pid
            && leader.same_process()
            && let Some(group) = rustix::process::Pid::from_raw(leader.group)
        {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn wait_until(mut ready: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while !ready() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|directory| directory.join(name))
        .find(|path| {
            path.metadata().is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        })
        .and_then(|path| path.canonicalize().ok())
}

fn path_on_path(name: &str) -> PathBuf {
    find_on_path(name).unwrap_or_else(|| panic!("{name} is not installed on PATH"))
}

fn require_attach_tools() {
    let heaptrack = path_on_path("heaptrack");
    let heaptrack_print = path_on_path("heaptrack_print");
    assert_eq!(heaptrack.parent(), heaptrack_print.parent());
    let _ = path_on_path("gdb");
    assert!(
        find_on_path("zstd").is_some() || find_on_path("gzip").is_some(),
        "neither zstd nor gzip is installed on PATH"
    );
}

fn read_actor_ready(path: &Path) -> Option<ProcessIdentity> {
    let pid = std::fs::read_to_string(path).ok()?.trim().parse().ok()?;
    ProcessIdentity::read(pid)
}

fn read_actor_ticks(path: &Path) -> u64 {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0)
}

fn process_has_inject_lib(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/maps"))
        .is_ok_and(|maps| maps.contains("libheaptrack_inject.so"))
}

fn open_heaptrack_fifo_fds(pid: i32) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| std::fs::read_link(entry.path()).ok())
        .map(|target| target.to_string_lossy().into_owned())
        .filter(|target| target.contains("hotlap-heaptrack-") || target.contains("heaptrack.fifo"))
        .collect()
}

fn spawn_actor(root: &Path) -> (ChildGuard, ProcessIdentity, PathBuf, PathBuf) {
    let actor_exe = std::env::current_exe().expect("test executable");
    let ready_path = root.join("actor.ready");
    let stop_path = root.join("actor.stop");
    let ticks_path = root.join("actor.ticks");

    let mut command = Command::new(&actor_exe);
    command
        .args(["--exact", "heaptrack_attach_actor", "--nocapture"])
        .env(ACTOR_MODE, "loop")
        .env(ACTOR_READY, &ready_path)
        .env(ACTOR_STOP, &stop_path)
        .env(ACTOR_TICKS, &ticks_path)
        .process_group(0)
        .stdout(Stdio::null())
        .stderr(Stdio::from(
            std::fs::File::create(root.join("actor.stderr")).expect("create actor stderr log"),
        ));

    let guard = ChildGuard::spawn(command);
    assert!(
        wait_until(
            || read_actor_ready(&ready_path).is_some_and(|identity| {
                identity.pid == i32::try_from(guard.pid()).expect("actor PID fits in i32")
            }),
            Duration::from_secs(10)
        ),
        "attach actor did not become ready; stderr={}",
        std::fs::read_to_string(root.join("actor.stderr")).unwrap_or_default()
    );
    let identity = read_actor_ready(&ready_path).expect("actor identity");
    (guard, identity, stop_path, ticks_path)
}

fn spawn_hotlap_attach(root: &Path, pid: i32, duration_secs: u32, out: &Path) -> ChildGuard {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hotlap"));
    command
        .args([
            "memory",
            "--json",
            "--pid",
            &pid.to_string(),
            "--duration-secs",
            &duration_secs.to_string(),
            "--out",
        ])
        .arg(out)
        .process_group(0)
        .stdout(Stdio::from(
            std::fs::File::create(root.join("hotlap.stdout")).expect("create hotlap stdout"),
        ))
        .stderr(Stdio::from(
            std::fs::File::create(root.join("hotlap.stderr")).expect("create hotlap stderr"),
        ));
    ChildGuard::spawn(command)
}

fn wait_until_attached_and_allocating(
    root: &Path,
    hotlap: &ChildGuard,
    actor_pid: i32,
    ticks_path: &Path,
) {
    let attached =
        || process_has_inject_lib(actor_pid) && !open_heaptrack_fifo_fds(actor_pid).is_empty();
    assert!(
        wait_until(
            || attached() || hotlap.exit_code().is_some(),
            Duration::from_secs(15)
        ),
        "timed out waiting for libheaptrack_inject.so and FIFO fd in /proc/{actor_pid}; stderr={}",
        std::fs::read_to_string(root.join("hotlap.stderr")).unwrap_or_default()
    );
    assert!(
        attached(),
        "hotlap exited ({:?}) before completing heaptrack injection; stdout={}; stderr={}",
        hotlap.exit_code(),
        std::fs::read_to_string(root.join("hotlap.stdout")).unwrap_or_default(),
        std::fs::read_to_string(root.join("hotlap.stderr")).unwrap_or_default()
    );
    let baseline_ticks = read_actor_ticks(ticks_path);
    assert!(
        wait_until(
            || read_actor_ticks(ticks_path) >= baseline_ticks + 5,
            Duration::from_secs(10)
        ),
        "actor did not perform allocations after injection"
    );
}

fn raw_attach_profile(out: &Path) -> PathBuf {
    let raw = std::fs::read_dir(out)
        .expect("profile output directory")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|name| {
                    name == "profile.raw.heaptrack.zst" || name == "profile.raw.heaptrack.gz"
                })
        })
        .expect("compressed raw heaptrack attach artifact");
    let size = std::fs::metadata(&raw)
        .expect("raw artifact metadata")
        .len();
    assert!(size > 0, "raw artifact {} is empty", raw.display());
    raw
}

fn assert_native_heaptrack_print(raw: &Path) {
    let print = path_on_path("heaptrack_print");
    let output = Command::new(&print)
        .arg(raw)
        .output()
        .expect("run heaptrack_print");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "heaptrack_print failed ({:?}): {stderr}",
        output.status
    );
    let report = String::from_utf8(output.stdout).expect("heaptrack_print UTF-8 output");
    let totals = parse_heaptrack_summary(&report);
    assert!(
        totals.total_allocations.unwrap_or_default() > 0,
        "expected total_allocations > 0 from heaptrack_print:\n{report}"
    );
    assert!(
        totals.peak_heap_bytes.unwrap_or_default() > 0,
        "expected peak_heap_bytes > 0 from heaptrack_print:\n{report}"
    );
}

fn assert_attach_artifacts(
    out: &Path,
    actor_pid: i32,
    expected_duration_secs: u64,
    expected_exit_status: i32,
    expected_stop_diagnostic: &str,
) {
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(out.join("run.json")).expect("read run.json"))
            .expect("parse run.json");
    assert_eq!(manifest["actual_backend"], "heaptrack");
    assert_eq!(manifest["record_target"], "process");
    assert_eq!(manifest["duration_secs"], expected_duration_secs);
    assert_eq!(manifest["exit_status"], expected_exit_status);
    let diagnostics: Vec<&str> = manifest["diagnostics"]
        .as_array()
        .expect("diagnostics array")
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    for fragment in [
        "heaptrack attach executed",
        "attach window",
        "libheaptrack_inject.so",
        expected_stop_diagnostic,
    ] {
        assert!(
            diagnostics.iter().any(|line| line.contains(fragment)),
            "expected diagnostic containing `{fragment}` in {diagnostics:?}"
        );
    }

    assert_eq!(
        std::fs::read_to_string(out.join("command.txt")).expect("read command.txt"),
        format!("pid:{actor_pid}\n")
    );

    let capture: serde_json::Value = serde_json::from_slice(
        &std::fs::read(out.join("capture.json")).expect("read capture.json"),
    )
    .expect("parse capture.json");
    assert_eq!(
        capture["series"][0]["process"]["pid"],
        u64::try_from(actor_pid).expect("positive actor PID")
    );

    let summary: serde_json::Value = serde_json::from_slice(
        &std::fs::read(out.join("summary.json")).expect("read summary.json"),
    )
    .expect("parse summary.json");
    assert!(
        summary["total_allocations"].as_u64().unwrap_or_default() > 0,
        "summary={summary}"
    );
    assert!(
        summary["peak_heap_bytes"].as_u64().unwrap_or_default() > 0,
        "summary={summary}"
    );

    let raw = raw_attach_profile(out);
    assert_native_heaptrack_print(&raw);
}

#[test]
#[allow(clippy::exit)]
fn heaptrack_attach_actor() {
    let Ok(mode) = std::env::var(ACTOR_MODE) else {
        return;
    };
    assert_eq!(mode, "loop", "unknown actor mode {mode}");

    let zero: libc::c_ulong = 0;
    // SAFETY: PR_SET_PTRACER accepts an unsigned long tracer PID (or
    // PR_SET_PTRACER_ANY) followed by unused zero arguments on Linux.
    let rc = unsafe {
        libc::prctl(
            libc::PR_SET_PTRACER,
            libc::PR_SET_PTRACER_ANY,
            zero,
            zero,
            zero,
        )
    };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        assert_eq!(
            err.raw_os_error(),
            Some(libc::EINVAL),
            "prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY) failed: {err}"
        );
    }

    let mut signals =
        signal_hook::iterator::Signals::new([libc::SIGTERM]).expect("install SIGTERM handler");
    let stop_path = PathBuf::from(std::env::var_os(ACTOR_STOP).expect("actor stop path"));
    let ticks_path = PathBuf::from(std::env::var_os(ACTOR_TICKS).expect("actor ticks path"));
    let ready_path = PathBuf::from(std::env::var_os(ACTOR_READY).expect("actor ready path"));
    std::fs::write(ready_path, format!("{}\n", std::process::id())).expect("publish actor PID");

    let mut ticks: u64 = 0;
    loop {
        if stop_path.is_file() || signals.pending().next().is_some() {
            break;
        }
        let mut buf = vec![u8::try_from(ticks % 251).unwrap_or(0); 64 * 1024];
        std::hint::black_box(&mut buf);
        drop(buf);
        ticks += 1;
        let _ = std::fs::write(&ticks_path, format!("{ticks}\n"));
        std::thread::sleep(Duration::from_millis(10));
    }
    std::process::exit(0);
}

#[test]
fn native_heaptrack_attach_timed_stop_keeps_target_alive_and_writes_artifacts() {
    require_attach_tools();
    let root = tempfile::tempdir().expect("tempdir");
    let out = root.path().join("run");
    let (mut actor, actor_id, stop_path, _ticks_path) = spawn_actor(root.path());

    let mut hotlap = spawn_hotlap_attach(root.path(), actor_id.pid, 1, &out);
    let cli_status = hotlap.wait_exit(Duration::from_secs(20), "hotlap attach timed stop");
    assert_eq!(
        cli_status,
        0,
        "hotlap failed; stdout={}; stderr={}",
        std::fs::read_to_string(root.path().join("hotlap.stdout")).unwrap_or_default(),
        std::fs::read_to_string(root.path().join("hotlap.stderr")).unwrap_or_default()
    );
    let stdout = std::fs::read_to_string(root.path().join("hotlap.stdout")).expect("read stdout");
    let _: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON stdout");

    assert!(
        actor_id.same_process(),
        "target actor {} did not remain alive with matching start ticks after timed attach",
        actor_id.pid
    );
    let leaked_fds = open_heaptrack_fifo_fds(actor_id.pid);
    assert!(
        leaked_fds.is_empty(),
        "target still has open heaptrack FIFO fds: {leaked_fds:?}"
    );

    assert_attach_artifacts(&out, actor_id.pid, 1, 0, "duration limit reached");
    actor.stop_gracefully(&stop_path, Duration::from_secs(5));
}

#[test]
fn native_heaptrack_attach_early_target_exit_finalizes_cleanly() {
    require_attach_tools();
    let root = tempfile::tempdir().expect("tempdir");
    let out = root.path().join("run");
    let (mut actor, actor_id, stop_path, ticks_path) = spawn_actor(root.path());

    let started = Instant::now();
    let mut hotlap = spawn_hotlap_attach(root.path(), actor_id.pid, 30, &out);
    wait_until_attached_and_allocating(root.path(), &hotlap, actor_id.pid, &ticks_path);

    std::fs::write(&stop_path, b"stop").expect("signal actor to exit cleanly");
    assert_eq!(
        actor.wait_exit(Duration::from_secs(5), "attach actor"),
        0,
        "actor should exit cleanly with status 0"
    );

    let cli_status = hotlap.wait_exit(Duration::from_secs(15), "hotlap attach early exit");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(20),
        "hotlap waited too long after early target exit: {elapsed:?}"
    );
    assert_eq!(
        cli_status,
        0,
        "hotlap failed; stdout={}; stderr={}",
        std::fs::read_to_string(root.path().join("hotlap.stdout")).unwrap_or_default(),
        std::fs::read_to_string(root.path().join("hotlap.stderr")).unwrap_or_default()
    );

    assert_attach_artifacts(&out, actor_id.pid, 30, 0, "exited before --duration-secs");
}

#[test]
fn native_heaptrack_attach_sigint_detaches_gracefully_and_finalizes() {
    require_attach_tools();
    let root = tempfile::tempdir().expect("tempdir");
    let out = root.path().join("run");
    let (mut actor, actor_id, stop_path, ticks_path) = spawn_actor(root.path());

    let started = Instant::now();
    let mut hotlap = spawn_hotlap_attach(root.path(), actor_id.pid, 30, &out);
    wait_until_attached_and_allocating(root.path(), &hotlap, actor_id.pid, &ticks_path);

    let pid = i32::try_from(hotlap.pid()).expect("hotlap PID fits in i32");
    let hotlap_identity = ProcessIdentity::read(pid).expect("live hotlap process identity");
    assert!(
        hotlap_identity.signal(libc::SIGINT),
        "failed to send SIGINT to hotlap PID {}",
        hotlap_identity.pid
    );

    let cli_status = hotlap.wait_exit(Duration::from_secs(15), "hotlap attach SIGINT");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(20),
        "hotlap waited too long after SIGINT: {elapsed:?}"
    );
    assert_eq!(
        cli_status,
        130,
        "expected exit 130 on SIGINT; stdout={}; stderr={}",
        std::fs::read_to_string(root.path().join("hotlap.stdout")).unwrap_or_default(),
        std::fs::read_to_string(root.path().join("hotlap.stderr")).unwrap_or_default()
    );

    assert!(
        actor_id.same_process(),
        "target actor {} did not remain alive with matching start ticks after SIGINT detach",
        actor_id.pid
    );
    let leaked_fds = open_heaptrack_fifo_fds(actor_id.pid);
    assert!(
        leaked_fds.is_empty(),
        "target still has open heaptrack FIFO fds after SIGINT: {leaked_fds:?}"
    );

    assert_attach_artifacts(&out, actor_id.pid, 30, 130, "interrupted by signal 2");
    actor.stop_gracefully(&stop_path, Duration::from_secs(5));
}

#[test]
fn heaptrack_attach_missing_pid_fails_without_clobbering_out() {
    require_attach_tools();
    let root = tempfile::tempdir().expect("tempdir");
    let out = root.path().join("run");
    std::fs::create_dir_all(&out).expect("create output dir");
    let keep = out.join("keep.txt");
    std::fs::write(&keep, "untouched sentinel\n").expect("write sentinel");

    let output = Command::new(env!("CARGO_BIN_EXE_hotlap"))
        .args([
            "memory",
            "--json",
            "--pid",
            "2147483647",
            "--duration-secs",
            "1",
            "--out",
        ])
        .arg(&out)
        .output()
        .expect("run hotlap with missing PID");
    assert!(
        !output.status.success(),
        "expected nonzero exit for missing PID, got {:?}",
        output.status
    );
    let envelope: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("JSON error envelope on stdout");
    assert!(
        envelope["error"]
            .as_str()
            .is_some_and(|message| !message.is_empty()),
        "expected non-empty error field in {envelope}"
    );
    assert_eq!(
        std::fs::read_to_string(&keep).expect("read sentinel"),
        "untouched sentinel\n"
    );
}
