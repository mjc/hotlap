use std::path::Path;
use std::process::Command;

use hotlap::perfdata::fold::{FoldOptions, fold_perfdata_file_with_options};
use hotlap::perfdata::records::{
    PERF_RECORD_COMM, PERF_RECORD_EXIT, PERF_RECORD_MISC_COMM_EXEC, PERF_RECORD_MISC_CPUMODE_USER,
    PERF_RECORD_MMAP, PERF_RECORD_SAMPLE,
};
use hotlap::perfdata::samples::{
    PERF_SAMPLE_CALLCHAIN, PERF_SAMPLE_IP, PERF_SAMPLE_PERIOD, PERF_SAMPLE_REGS_USER,
    PERF_SAMPLE_STACK_USER, PERF_SAMPLE_TID, PERF_SAMPLE_TIME,
};

const PID: u32 = 41;
const OTHER: u32 = 42;
const JIT_IP: u64 = 0x2008;
const NIF_IP: u64 = 0x3010;
const ERTS_IP: u64 = 0x1010;

fn record(kind: u32, misc: u16, payload: &[u8]) -> Vec<u8> {
    let mut bytes = kind.to_le_bytes().to_vec();
    bytes.extend(misc.to_le_bytes());
    bytes.extend(u16::try_from(8 + payload.len()).unwrap().to_le_bytes());
    bytes.extend(payload);
    bytes
}

fn push_pid(bytes: &mut Vec<u8>, pid: u32) {
    bytes.extend(pid.to_le_bytes());
    bytes.extend(pid.to_le_bytes());
}

fn push_id_time(bytes: &mut Vec<u8>, pid: u32, time: u64) {
    push_pid(bytes, pid);
    bytes.extend(time.to_le_bytes());
}

fn mmap(pid: u32, address: u64, path: &str, time: u64) -> Vec<u8> {
    mmap_with_pgoff(pid, address, 0, path, time)
}

fn mmap_with_pgoff(pid: u32, address: u64, pgoff: u64, path: &str, time: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    push_pid(&mut bytes, pid);
    for word in [address, 0x1000, pgoff] {
        bytes.extend(word.to_le_bytes());
    }
    bytes.extend(path.as_bytes());
    bytes.resize((bytes.len() + 1).next_multiple_of(8), 0);
    push_id_time(&mut bytes, pid, time);
    record(PERF_RECORD_MMAP, PERF_RECORD_MISC_CPUMODE_USER, &bytes)
}

fn comm_exec(pid: u32, time: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    push_pid(&mut bytes, pid);
    bytes.extend(b"beam\0\0\0\0");
    push_id_time(&mut bytes, pid, time);
    record(PERF_RECORD_COMM, PERF_RECORD_MISC_COMM_EXEC, &bytes)
}

fn exit(pid: u32, time: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    for id in [pid, 1, pid, 1] {
        bytes.extend(id.to_le_bytes());
    }
    bytes.extend(time.to_le_bytes());
    push_id_time(&mut bytes, pid, time);
    record(PERF_RECORD_EXIT, 0, &bytes)
}

fn sample_payload(pid: u32, time: Option<u64>, weight: u64, ip: u64, ips: &[u64]) -> Vec<u8> {
    let mut bytes = ip.to_le_bytes().to_vec();
    push_pid(&mut bytes, pid);
    if let Some(time) = time {
        bytes.extend(time.to_le_bytes());
    }
    bytes.extend(weight.to_le_bytes());
    bytes.extend(u64::try_from(ips.len()).unwrap().to_le_bytes());
    for ip in ips {
        bytes.extend(ip.to_le_bytes());
    }
    bytes
}

fn sample(pid: u32, time: Option<u64>, weight: u64, ips: &[u64]) -> Vec<u8> {
    record(
        PERF_RECORD_SAMPLE,
        PERF_RECORD_MISC_CPUMODE_USER,
        &sample_payload(pid, time, weight, ips[0], ips),
    )
}

fn recording(records: &[Vec<u8>], timed: bool, mono: bool, dwarf: bool) -> Vec<u8> {
    let mut bytes = vec![0; 104 + 144];
    bytes[..8].copy_from_slice(b"PERFILE2");
    for (offset, word) in [
        (8, 104_u64),
        (16, 144),
        (24, 104),
        (32, 144),
        (40, 248),
        (
            48,
            u64::try_from(records.iter().map(Vec::len).sum::<usize>()).unwrap(),
        ),
    ] {
        bytes[offset..offset + 8].copy_from_slice(&word.to_le_bytes());
    }
    bytes[108..112].copy_from_slice(&128_u32.to_le_bytes());
    let mut sample_type =
        PERF_SAMPLE_IP | PERF_SAMPLE_TID | PERF_SAMPLE_PERIOD | PERF_SAMPLE_CALLCHAIN;
    let mut flags = 0_u64;
    if timed {
        flags |= 1 << 18;
        sample_type |= PERF_SAMPLE_TIME;
    }
    if mono {
        flags |= 1 << 25;
        bytes[196..200].copy_from_slice(&1_u32.to_le_bytes());
    }
    if dwarf {
        sample_type |= PERF_SAMPLE_REGS_USER | PERF_SAMPLE_STACK_USER;
        bytes[184..192].copy_from_slice(&0x1c0_u64.to_le_bytes());
    }
    bytes[128..136].copy_from_slice(&sample_type.to_le_bytes());
    bytes[144..152].copy_from_slice(&flags.to_le_bytes());
    for record in records {
        bytes.extend(record);
    }
    bytes
}

fn dump_header(pid: u32) -> Vec<u8> {
    let mut bytes = b"DTiJ".to_vec();
    for word in [1_u32, 40, 62, 0, pid] {
        bytes.extend(word.to_le_bytes());
    }
    bytes.extend(25_u64.to_le_bytes());
    bytes.extend(0_u64.to_le_bytes());
    bytes
}

fn dump_record(bytes: &mut Vec<u8>, kind: u32, time: u64, payload: &[u8]) {
    bytes.extend(kind.to_le_bytes());
    bytes.extend(u32::try_from(16 + payload.len()).unwrap().to_le_bytes());
    bytes.extend(time.to_le_bytes());
    bytes.extend(payload);
}

fn load(bytes: &mut Vec<u8>, pid: u32, time: u64, address: u64, index: u64, name: &str) {
    let mut payload = Vec::new();
    push_pid(&mut payload, pid);
    for word in [address, address, 32, index] {
        payload.extend(word.to_le_bytes());
    }
    payload.extend(name.as_bytes());
    payload.push(0);
    payload.extend([0x90; 32]);
    dump_record(bytes, 0, time, &payload);
}

fn fold(path: &Path) -> String {
    fold_perfdata_file_with_options(
        path,
        FoldOptions {
            count_periods: true,
            inline: true,
        },
    )
    .expect("fold perf recording")
}

fn weights(folded: &str) -> u64 {
    folded
        .lines()
        .map(|line| line.rsplit_once(' ').unwrap().1.parse::<u64>().unwrap())
        .sum()
}

fn cli(args: &[&str], path: &Path) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_hotlap"))
        .args(args)
        .arg(path)
        .output()
        .expect("run hotlap");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn jitdump_epochs_are_pid_scoped_and_replay_after_relocation() {
    let original = tempfile::tempdir().unwrap();
    let copied = tempfile::tempdir().unwrap();
    let data = original.path().join("perf.data");
    let mut first = dump_header(PID);
    load(&mut first, PID, 40, 0x2000, 1, "$demo:before/1");
    load(&mut first, PID, 60, 0x2000, 2, "$demo:after/1");
    dump_record(&mut first, 3, 80, &[]);
    let mut other = dump_header(OTHER);
    load(&mut other, OTHER, 40, 0x2000, 1, "$worker:run/0");
    let mut truncated = Vec::new();
    load(&mut truncated, OTHER, 55, 0x2000, 2, "$worker:partial/0");
    other.extend(&truncated[..truncated.len() - 4]);
    let records = [
        comm_exec(PID, 10),
        comm_exec(OTHER, 10),
        mmap(PID, 0x1000, "/old/erts/bin/beam.smp", 20),
        mmap(OTHER, 0x1000, "/old/erts/bin/beam.smp", 20),
        mmap(PID, 0x3000, "/old/app/native_nif.so", 22),
        mmap(PID, 0x8000, "/old/jit-41.dump", 30),
        mmap(OTHER, 0x8000, "/old/jit-42.dump", 30),
        sample(PID, Some(65), 7, &[NIF_IP, JIT_IP, ERTS_IP]),
        sample(PID, Some(35), 2, &[JIT_IP]),
        sample(PID, Some(45), 3, &[JIT_IP]),
        sample(OTHER, Some(65), 11, &[JIT_IP]),
        sample(PID, Some(85), 13, &[JIT_IP]),
        sample(PID, Some(0), 17, &[JIT_IP]),
        exit(PID, 90),
        sample(PID, Some(95), 19, &[JIT_IP]),
    ];
    std::fs::write(&data, recording(&records, true, true, false)).unwrap();
    let baseline = fold(&data);
    assert_eq!(weights(&baseline), 72);
    assert!(!baseline.contains("demo:"));
    std::fs::write(original.path().join("jit-41.dump"), first).unwrap();
    std::fs::write(original.path().join("jit-42.dump"), other).unwrap();
    std::fs::write(original.path().join("perf-41.map"), "2000 20 stale/0\n").unwrap();

    let folded = fold(&data);
    assert!(
        folded.contains(";[beam.smp];demo:after/1;[native_nif.so] 7"),
        "{folded}"
    );
    assert!(folded.contains(";demo:before/1 3"), "{folded}");
    assert!(folded.contains(";worker:run/0 11"), "{folded}");
    assert!(
        !folded.contains("stale/0") && !folded.contains("partial/0"),
        "{folded}"
    );
    assert_eq!(weights(&folded), weights(&baseline));

    let script_args = ["plumbing", "perf-script"];
    let script = cli(&script_args, &data);
    assert!(
        script.contains("demo:after/1 ([jitdump])") && script.contains("(/old/app/native_nif.so)"),
        "{script}"
    );
    for entry in std::fs::read_dir(original.path()).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), copied.path().join(entry.file_name())).unwrap();
    }
    drop(original);
    let relocated = copied.path().join("perf.data");
    assert_eq!(fold(&relocated), folded);
    assert_eq!(cli(&script_args, &relocated), script);
    assert_eq!(cli(&["plumbing", "fold"], &relocated), folded);

    assert_eq!(
        cli(&["plumbing", "fold", "--no-symbols"], &relocated),
        baseline
    );
    let svg = copied.path().join("flamegraph.svg");
    assert!(
        Command::new(env!("CARGO_BIN_EXE_hotlap"))
            .args(["plumbing", "flamegraph"])
            .arg(&relocated)
            .arg("-o")
            .arg(&svg)
            .status()
            .unwrap()
            .success()
    );
    let output = Command::new(env!("CARGO_BIN_EXE_hotlap"))
        .args(["analyze", "--json"])
        .arg(&svg)
        .args(["search", "demo:after/1"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let analysis = String::from_utf8(output.stdout).unwrap();
    assert!(analysis.contains("demo:after/1"), "{analysis}");
}

#[test]
fn map_only_needs_a_unique_timed_mapping_and_vm_lifetime() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("perf.data");
    let records = [
        mmap(PID, 0x1000, "/old/beam.smp", 20),
        mmap(PID, 0x2000, "//anon", 30),
        mmap(PID, 0x5000, "//anon", 30),
        mmap(OTHER, 0x2000, "//anon", 30),
        sample(PID, Some(25), 17, &[JIT_IP]),
        sample(PID, Some(35), 3, &[JIT_IP]),
        sample(PID, Some(35), 5, &[0x2048]),
        sample(PID, Some(35), 7, &[0x5008]),
        sample(OTHER, Some(40), 11, &[JIT_IP]),
        mmap(PID, 0x5000, "//anon", 41),
        sample(PID, Some(45), 13, &[0x5008]),
    ];
    std::fs::write(&data, recording(&records, true, false, false)).unwrap();
    std::fs::write(root.path().join("perf-41.map"), b"2000 10 demo:stable/1\n2040 20 overlap/1\n2040 20 overlap/2\n5000 10 stale/1\n2100 10 partial/1").unwrap();
    std::fs::write(root.path().join("perf-42.map"), b"2000 20 unverified/1\n").unwrap();
    let folded = fold(&data);
    assert!(folded.contains(";demo:stable/1 3"), "{folded}");
    for forbidden in ["overlap/", "stale/", "partial/", "unverified/"] {
        assert!(!folded.contains(forbidden), "{folded}");
    }
    assert_eq!(weights(&folded), 56);

    let mut reused = records.to_vec();
    reused.extend([
        exit(PID, 50),
        comm_exec(PID, 51),
        mmap(PID, 0x1000, "/old/beam.smp", 52),
    ]);
    std::fs::write(&data, recording(&reused, true, false, false)).unwrap();
    assert!(!fold(&data).contains("demo:stable/1"));

    let untimed = [
        mmap(PID, 0x1000, "/old/beam.smp", 0),
        mmap(PID, 0x2000, "//anon", 0),
        sample(PID, None, 1, &[JIT_IP]),
    ];
    std::fs::write(&data, recording(&untimed, false, false, false)).unwrap();
    let folded = fold(&data);
    assert!(
        !folded.contains("demo:stable/1") && weights(&folded) == 1,
        "{folded}"
    );
}

#[test]
fn dump_requires_monotonic_clock_and_a_timed_marker() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("perf.data");
    let mut records = [
        mmap(PID, 0x1000, "/old/beam.smp", 20),
        mmap(PID, 0x8000, "/old/jit-41.dump", 30),
        sample(PID, Some(45), 3, &[JIT_IP]),
    ];
    let mut dump = dump_header(PID);
    load(&mut dump, PID, 40, 0x2000, 1, "$demo:hot/1");
    std::fs::write(&data, recording(&records, true, false, false)).unwrap();
    std::fs::write(root.path().join("jit-41.dump"), dump).unwrap();
    let folded = fold(&data);
    assert!(
        !folded.contains("demo:hot/1") && weights(&folded) == 3,
        "{folded}"
    );

    let marker = &mut records[1];
    marker.truncate(marker.len() - 16);
    let size = u16::try_from(marker.len()).unwrap();
    marker[6..8].copy_from_slice(&size.to_le_bytes());
    std::fs::write(&data, recording(&records, true, true, false)).unwrap();
    let folded = fold(&data);
    assert!(
        !folded.contains("demo:hot/1") && weights(&folded) == 3,
        "{folded}"
    );
}

#[test]
fn dwarf_stack_capture_preserves_jit_leaf_and_frame_pointer_callers() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("perf.data");
    let sp = 0x70_0000_u64;
    let mut payload = sample_payload(PID, Some(50), 5, JIT_IP, &[]);
    // x86_64 perf mask gives RBP, RSP, RIP. The recorded frame pointer
    // leads to a caller in a different generated function.
    for word in [2_u64, sp, sp, JIT_IP, 16, 0, 0x2110, 16] {
        payload.extend(word.to_le_bytes());
    }
    let records = [
        mmap(PID, 0x1000, "/old/beam.smp", 20),
        mmap(PID, 0x2000, "//anon", 23),
        mmap(PID, 0x8000, "/old/jit-41.dump", 30),
        record(PERF_RECORD_SAMPLE, PERF_RECORD_MISC_CPUMODE_USER, &payload),
    ];
    let mut dump = dump_header(PID);
    load(&mut dump, PID, 35, 0x2000, 1, "$demo:leaf/1");
    load(&mut dump, PID, 35, 0x2100, 2, "$demo:caller/1");
    std::fs::write(&data, recording(&records, true, true, true)).unwrap();
    let baseline = fold(&data);
    assert_eq!(weights(&baseline), 5, "{baseline}");
    assert!(
        baseline.contains("[unknown]") || baseline.contains("[anon]"),
        "{baseline}"
    );

    std::fs::write(root.path().join("jit-41.dump"), dump).unwrap();
    let folded = fold(&data);
    assert!(folded.contains(";demo:caller/1;demo:leaf/1 5"), "{folded}");
}

struct CaptureRunner {
    data: Vec<u8>,
    dump_path: std::path::PathBuf,
    dump: Vec<u8>,
    recording: std::cell::RefCell<Vec<String>>,
}

impl hotlap::process::CommandRunner for CaptureRunner {
    fn run(
        &self,
        command: &hotlap::process::CommandSpec,
    ) -> std::io::Result<hotlap::process::CommandOutput> {
        if let Some([_, path]) = command.args.windows(2).find(|args| args[0] == "-o") {
            self.recording.replace(command.args.clone());
            std::fs::write(path, &self.data)?;
            std::fs::write(&self.dump_path, &self.dump)?;
            std::fs::write(
                self.dump_path.with_file_name("perf-41.map"),
                b"2000 20 wrong:map/0\n",
            )?;
            std::fs::write(
                self.dump_path.with_file_name("perf-42.map"),
                b"2000 20 wrong:pid/0\n",
            )?;
        }
        Ok(hotlap::process::CommandOutput {
            status_code: Some(0),
            stdout: b"perf version fixture\n".to_vec(),
            stderr: Vec::new(),
        })
    }
}

#[test]
fn live_capture_copies_only_opted_in_vm_artifacts_and_preserves_argv() {
    use hotlap::backends::{ProfileRequest, ProfilerBackend, linux_perf::LinuxPerfBackend};
    use hotlap::cli::{PerfCallGraph, PerfEvent, ProfileKind};
    use hotlap::symbols::SymbolizerKind;

    let root = tempfile::tempdir().unwrap();
    let image = root.path().join("beam.smp");
    std::fs::write(&image, b"\x7fELF\0erts_internal\0erl_init\0").unwrap();
    let dump_path = root.path().join("jit-41.dump");
    let mut dump = dump_header(PID);
    load(&mut dump, PID, 40, 0x2000, 1, "$demo:captured/1");
    let records = [
        mmap(PID, 0x1000, image.to_str().unwrap(), 20),
        mmap(PID, 0x8000, dump_path.to_str().unwrap(), 30),
        mmap(OTHER, 0x1000, "/unverified/beam.smp", 20),
        sample(PID, Some(45), 3, &[JIT_IP]),
        sample(OTHER, Some(45), 5, &[JIT_IP]),
    ];
    let runner = CaptureRunner {
        data: recording(&records, true, true, false),
        dump_path,
        dump,
        recording: std::cell::RefCell::default(),
    };
    let backend = LinuxPerfBackend::new(&runner);
    let out_dir = root.path().join("capture");
    let mut request = ProfileRequest {
        kind: ProfileKind::Cpu,
        command: ["erl", "+JPperf", "true", "-setcookie", "fixture_cookie"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        out_dir: out_dir.clone(),
        name: None,
        json: false,
        symbols: true,
        symbolizer: SymbolizerKind::RustAddr2line,
        frequency: 99,
        event: PerfEvent::CpuClock,
        call_graph: PerfCallGraph::Fp,
        pid: None,
        tids: Vec::new(),
        threads_of_pid: None,
        duration_secs: hotlap::cli::DEFAULT_PROFILE_DURATION_SECS,
        offcpu_method: None,
        async_backend: None,
        tokio_console_addr: None,
    };
    let result = backend.profile(&request).unwrap();
    let command = runner.recording.borrow();
    let separator = command.iter().position(|arg| arg == "--").unwrap();
    assert_eq!(&command[separator + 1..], request.command.as_slice());
    assert_eq!(&command[1..3], ["--clockid", "mono"]);
    drop(command);
    let data = out_dir.join("profile.raw.perf.data");
    let dump = out_dir.join("profile.raw.perf.data.jit-41.dump");
    let map = out_dir.join("profile.raw.perf.data.perf-41.map");
    assert!(result.manifest.artifacts.contains(&dump) && result.manifest.artifacts.contains(&map));
    assert!(!out_dir.join("profile.raw.perf.data.perf-42.map").exists());
    assert!(
        result
            .manifest
            .diagnostics
            .iter()
            .any(|line| line.contains("+JPperf"))
    );
    assert!(fold(&data).contains("demo:captured/1"));
    for path in [result.layout.command_txt(), result.layout.run_json()] {
        assert!(
            !std::fs::read_to_string(path)
                .unwrap()
                .contains("fixture_cookie")
        );
    }

    request.command[2] = "false".into();
    let result = backend.profile(&request).unwrap();
    assert!(
        !runner
            .recording
            .borrow()
            .iter()
            .any(|arg| arg == "--clockid")
    );
    assert!(!dump.exists() && !map.exists());
    assert!(
        !std::fs::read_to_string(result.layout.stacks_folded())
            .unwrap()
            .contains("demo:captured/1")
    );

    request.command.clear();
    request.pid = Some(PID);
    backend.profile(&request).unwrap();
    assert!(
        !runner
            .recording
            .borrow()
            .iter()
            .any(|arg| arg == "--clockid" || arg == "+JPperf")
    );
    assert!(!dump.exists() && !map.exists());
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn dwarf_nif_cfi_bridges_two_beam_frame_pointer_frames() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("perf.data");
    let source = root.path().join("native_nif.S");
    let nif = root.path().join("native_nif.so");
    std::fs::write(
        &source,
        "\
.text
.globl nif_entry
.type nif_entry,@function
nif_entry:
.cfi_startproc
.cfi_def_cfa %rsp,8
.cfi_offset %rip,-8
.fill 16,1,0x90
ret
.cfi_endproc
.size nif_entry,.-nif_entry
.section .note.GNU-stack,\"\",@progbits
",
    )
    .unwrap();
    let status = Command::new("cc")
        .args([
            "-nostdlib",
            "-no-pie",
            "-Wl,-e,nif_entry",
            "-Wl,-Ttext=0x401000",
            "-Wl,--eh-frame-hdr",
        ])
        .arg(&source)
        .arg("-o")
        .arg(&nif)
        .status()
        .unwrap();
    assert!(status.success());
    let sp = 0x70_0000_u64;
    let mut payload = sample_payload(PID, Some(50), 5, JIT_IP, &[]);
    // JIT FP return -> native RIP. Native CFA then reads its return address
    // from SP, which reaches the second JIT range with no further saved FP.
    for word in [2_u64, sp, sp, JIT_IP, 24, 0, 0x40_1008, 0x2110, 24] {
        payload.extend(word.to_le_bytes());
    }
    let records = [
        mmap(PID, 0x1000, "/old/beam.smp", 20),
        mmap(PID, 0x2000, "//anon", 23),
        mmap_with_pgoff(PID, 0x40_1000, 0x1000, nif.to_str().unwrap(), 28),
        mmap(PID, 0x8000, "/old/jit-41.dump", 30),
        record(PERF_RECORD_SAMPLE, PERF_RECORD_MISC_CPUMODE_USER, &payload),
    ];
    let mut dump = dump_header(PID);
    load(&mut dump, PID, 35, 0x2000, 1, "$demo:leaf/1");
    load(&mut dump, PID, 35, 0x2100, 2, "$demo:caller/1");
    std::fs::write(&data, recording(&records, true, true, true)).unwrap();
    std::fs::write(root.path().join("jit-41.dump"), dump).unwrap();
    let folded = fold(&data);
    assert!(
        folded.contains(";demo:caller/1;[native_nif.so];demo:leaf/1 5"),
        "{folded}"
    );
}
