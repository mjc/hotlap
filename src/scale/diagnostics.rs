//! Keep diagnostic launches separate from timing. Each goes through the normal
//! profile backend so retained recordings can be analyzed independently.
use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use clap::Parser;
use serde::Serialize;
use serde_json::Value;

use crate::backends::BackendResult;
use crate::cli::{Cli, ScaleArgs};
use crate::process::{CommandOutput, CommandRunner, CommandSpec};
use crate::tools::{ResolvedTool, ToolSpec};

#[derive(Debug, Default, Serialize)]
pub(super) struct Diagnostics {
    pub pools: BTreeMap<String, usize>,
    pub resources: Option<Resources>,
    pub parallelism: Option<Value>,
    pub heap: Option<Value>,
    pub hardware: Option<Value>,
    pub errors: Vec<String>,
}

#[derive(Debug, Serialize)]
pub(super) struct Resources {
    pub user_cpu_us: u64,
    pub system_cpu_us: u64,
    pub voluntary_switches: u64,
    pub involuntary_switches: u64,
}

impl Resources {
    #[cfg(unix)]
    fn snapshot() -> Option<Self> {
        fn micros(value: libc::timeval) -> Option<u64> {
            u64::try_from(value.tv_sec)
                .ok()?
                .checked_mul(1_000_000)?
                .checked_add(u64::try_from(value.tv_usec).ok()?)
        }
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
        // SAFETY: usage is aligned writable storage for exactly one rusage.
        // The syscall does not retain the pointer and initializes it on success.
        if unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, usage.as_mut_ptr()) } != 0 {
            return None;
        }
        // SAFETY: getrusage succeeded above.
        let usage = unsafe { usage.assume_init() };
        Some(Self {
            user_cpu_us: micros(usage.ru_utime)?,
            system_cpu_us: micros(usage.ru_stime)?,
            voluntary_switches: usage.ru_nvcsw.try_into().ok()?,
            involuntary_switches: usage.ru_nivcsw.try_into().ok()?,
        })
    }
    #[cfg(not(unix))]
    fn snapshot() -> Option<Self> {
        None
    }

    fn since(self, start: &Self) -> Option<Self> {
        Some(Self {
            user_cpu_us: self.user_cpu_us.checked_sub(start.user_cpu_us)?,
            system_cpu_us: self.system_cpu_us.checked_sub(start.system_cpu_us)?,
            voluntary_switches: self
                .voluntary_switches
                .checked_sub(start.voluntary_switches)?,
            involuntary_switches: self
                .involuntary_switches
                .checked_sub(start.involuntary_switches)?,
        })
    }
}

// Apply the override to the recorder's environment without prefixing the
// workload with a shell or changing the command seen by the native profiler.
struct SizedRun<'a, R> {
    runner: &'a R,
    threads: usize,
}
impl<R> SizedRun<'_, R> {
    fn configured(&self, command: &CommandSpec) -> CommandSpec {
        let mut cmd = command
            .clone()
            .env("RAYON_NUM_THREADS", self.threads.to_string());
        if cmd.program == "xctrace"
            && let Some(index) = cmd.args.iter().position(|arg| arg == "--launch")
        {
            cmd.args.splice(
                index..index,
                [
                    "--env".to_owned(),
                    format!("RAYON_NUM_THREADS={}", self.threads),
                ],
            );
        }
        if cmd.interactive {
            cmd = cmd.capture_output();
        }
        cmd
    }
}

impl<R: CommandRunner> CommandRunner for SizedRun<'_, R> {
    fn run(&self, command: &CommandSpec) -> io::Result<CommandOutput> {
        self.runner.run(&self.configured(command))
    }
    fn run_with_stop_hook(
        &self,
        command: &CommandSpec,
        hook: &mut dyn FnMut(u32) -> io::Result<()>,
    ) -> io::Result<CommandOutput> {
        self.runner
            .run_with_stop_hook(&self.configured(command), hook)
    }
    fn cancellation_signal(&self) -> Option<i32> {
        self.runner.cancellation_signal()
    }
    fn resolve_tool(&self, tool: &ToolSpec) -> io::Result<ResolvedTool> {
        self.runner.resolve_tool(tool)
    }
    fn probes_on_resolve(&self) -> bool {
        self.runner.probes_on_resolve()
    }
}

impl<R: CommandRunner> SizedRun<'_, R> {
    fn profile(&self, dir: &Path, options: &[&str], command: &[String]) -> BackendResult<Value> {
        let cli = Cli::try_parse_from(
            std::iter::once("hotlap")
                .chain(options.iter().copied())
                .chain(["--json", "--"])
                .chain(command.iter().map(String::as_str)),
        )?;
        let mut invocation = cli
            .command
            .profile_invocation()
            .ok_or("expected a profile command")?;
        invocation.out = Some(dir.to_owned());
        let output = crate::run_profile_invocation(
            invocation,
            self,
            crate::BuiltinFlamegraphRenderer,
            std::env::consts::OS,
        )?;
        if output.exit_code != 0 {
            return Err(format!("profile exited with status {}", output.exit_code).into());
        }
        Ok(serde_json::from_reader(std::fs::File::open(
            dir.join(crate::artifacts::SUMMARY_JSON),
        )?)?)
    }
}

impl Diagnostics {
    #[allow(clippy::too_many_lines)]
    pub fn capture(
        args: &ScaleArgs,
        runner: &impl CommandRunner,
        threads: usize,
        root: &Path,
    ) -> Self {
        let mut result = Self::default();
        let scaled = SizedRun { runner, threads };
        let dir = root.join(threads.to_string());
        // The CLI runs one child at a time. RUSAGE_CHILDREN is process-wide
        // and includes descendants reaped by the workload.
        let start = Resources::snapshot();
        match scaled.profile(
            &dir.join("runtime"),
            &["async", "--async-backend", "hstl"],
            &args.command,
        ) {
            Ok(summary) => {
                result.resources = Resources::snapshot()
                    .zip(start)
                    .and_then(|(end, start)| end.since(&start));
                result.observe(&summary);
            }
            Err(e) => result.errors.push(format!("runtime profile failed: {e}")),
        }
        if args.heap && runner.cancellation_signal().is_none() {
            match scaled.profile(&dir.join("heap"), &["memory"], &args.command) {
                Ok(heap) => result.heap = Some(heap),
                Err(e) => result.errors.push(format!("heap profile failed: {e}")),
            }
        }
        if args.hardware && runner.cancellation_signal().is_none() {
            let options: &[&str] = if cfg!(target_os = "linux") {
                &["cpu", "--event", "cycles"]
            } else {
                &["cpu"]
            };
            match scaled.profile(&dir.join("hardware"), options, &args.command) {
                Ok(cpu) => {
                    let artifact_dir = dir.join("hardware");
                    let source = if cfg!(target_os = "macos") {
                        crate::summary::rayon_hardware::CpuPlacementSource::MacosXctrace
                    } else if cfg!(target_os = "linux") {
                        crate::summary::rayon_hardware::CpuPlacementSource::LinuxPerf
                    } else {
                        crate::summary::rayon_hardware::CpuPlacementSource::Unsupported
                    };
                    let mut placement = cpu["rayon"]["hardware"]
                        .as_object()
                        .and_then(|_| {
                            serde_json::from_value::<
                                crate::summary::rayon_hardware::RayonHardwareSummary,
                            >(cpu["rayon"]["hardware"].clone())
                            .ok()
                        })
                        .unwrap_or_else(|| {
                            crate::summary::rayon_hardware::RayonCpuPlacementAccumulator::new()
                                .finish(source)
                        });
                    #[cfg(target_os = "linux")]
                    crate::backends::hardware_counters::collect_linux(
                        &scaled,
                        &args.command,
                        &artifact_dir,
                        &mut placement,
                    );
                    #[cfg(target_os = "macos")]
                    crate::backends::hardware_counters::collect_macos(
                        &scaled,
                        &args.command,
                        &artifact_dir,
                        &mut placement,
                    );
                    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                    crate::backends::hardware_counters::unsupported(
                        &mut placement,
                        std::env::consts::OS,
                    );
                    let placement = serde_json::to_value(placement).unwrap_or(Value::Null);
                    let unavailable = placement
                        .get("unavailable")
                        .cloned()
                        .unwrap_or_else(|| Value::Array(Vec::new()));
                    let counters = placement
                        .get("counters")
                        .cloned()
                        .unwrap_or_else(|| Value::Array(Vec::new()));
                    let provenance = if cfg!(target_os = "linux") {
                        "Linux perf record and perf stat"
                    } else if cfg!(target_os = "macos") {
                        "macOS xctrace CPU Profiler and CPU Counters"
                    } else {
                        "no native hardware backend"
                    };
                    result.hardware = Some(serde_json::json!({
                        "sampled_weight":cpu["total_weight"].as_u64().or_else(||cpu["profile"]["weighted_samples"].as_u64()),
                        "unit": if cfg!(target_os="linux") {Value::from("cycles")} else {cpu["weight_unit"].clone()},
                        "rayon_placement":placement,
                        "counters":counters,
                        "unavailable":unavailable,
                        "provenance":provenance,
                        "attribution_limits":["CPU placement counts are samples, not utilization", "process-wide counters include non-Rayon threads", "CPU residency does not prove memory access locality"],
                        "artifact_dir":artifact_dir,
                    }));
                }
                Err(e) if !cfg!(any(target_os = "linux", target_os = "macos")) => {
                    let mut summary =
                        crate::summary::rayon_hardware::RayonCpuPlacementAccumulator::new().finish(
                            crate::summary::rayon_hardware::CpuPlacementSource::Unsupported,
                        );
                    crate::backends::hardware_counters::unsupported(
                        &mut summary,
                        std::env::consts::OS,
                    );
                    let unavailable = summary.unavailable.clone();
                    result.hardware = Some(serde_json::json!({
                        "sampled_weight":Value::Null,
                        "unit":"unavailable",
                        "rayon_placement":summary,
                        "counters":[],
                        "unavailable":unavailable,
                        "provenance":"no native hardware backend",
                        "attribution_limits":["platform has no supported native CPU or hardware counter backend"],
                        "artifact_dir":dir.join("hardware"),
                        "capture_error":e.to_string(),
                    }));
                }
                Err(e) => result.errors.push(format!("hardware profile failed: {e}")),
            }
        }
        result
    }

    fn observe(&mut self, summary: &Value) {
        if summary["rayon"]["truncated_tail"] == true
            || summary["runtime_metrics"]["truncated_tail_dropped"] == true
        {
            self.errors
                .push("Incomplete runtime records prevent pool verification".into());
            return;
        }
        self.parallelism = summary
            .get("parallelism")
            .filter(|p| p.is_object())
            .cloned();
        if let Some(pools) = summary["rayon"]["pools"].as_object() {
            for (id, pool) in pools {
                self.pool(id, &pool["num_workers"]);
            }
        }
        if let Some(runtimes) = summary["runtime_metrics"]["runtimes"].as_array() {
            for runtime in runtimes {
                if let Some(id) = runtime["runtime_id"].as_str()
                    && crate::backends::runtime_metrics::rayon_id(Some(id))
                {
                    self.pool(id, &runtime["num_workers"]);
                }
            }
        }
    }

    fn pool(&mut self, id: &str, size: &Value) {
        if let Some(n) = size
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n > 0)
            && let Some(old) = self.pools.insert(id.to_owned(), n)
            && old != n
        {
            self.errors
                .push(format!("Conflicting sizes for {id}: {old} and {n}"));
        }
    }

    #[allow(clippy::too_many_lines)]
    pub fn write_text(&self, out: &mut String) {
        use std::fmt::Write as _;
        if let Some(r) = &self.resources {
            let _ = writeln!(
                out,
                "  CPU {} us user, {} us system. Context switches {} voluntary, {} involuntary",
                r.user_cpu_us, r.system_cpu_us, r.voluntary_switches, r.involuntary_switches
            );
        }
        if let Some(p) = &self.parallelism {
            let counter = |v: &Value| {
                v.as_u64()
                    .map_or_else(|| "unavailable".to_owned(), |n| n.to_string())
            };
            let _ = writeln!(
                out,
                "  scheduling pressure {}, runnable delay {} ns, peak Tokio queue {}, peak external Rayon queue {}",
                p["scheduling_pressure"].as_str().unwrap_or("unknown"),
                counter(&p["runnable_delay_ns"]),
                counter(&p["peak_queue_depth"]),
                counter(&p["rayon_pending_external_peak"])
            );
            if let Some(a) = p.get("mixed_activity").filter(|a| !a.is_null()) {
                let _ = writeln!(
                    out,
                    "  concurrent {} ns, peak {} workers, exceeded available CPUs {}",
                    a["concurrent_ns"],
                    a["peak_concurrent_workers"],
                    p["mixed_workers_exceeded_cpus"]
                );
            }
        }
        if let Some(h) = &self.heap {
            let _ = writeln!(
                out,
                "  allocations {}, peak heap {} bytes",
                h["total_allocations"], h["peak_heap_bytes"]
            );
        }
        if let Some(h) = &self.hardware {
            let _ = writeln!(
                out,
                "  sampled CPU weight {} {}",
                h["sampled_weight"],
                h["unit"].as_str().unwrap_or("unknown unit")
            );
            let placement = &h["rayon_placement"];
            if !placement.is_null() {
                let _ = writeln!(
                    out,
                    "  Rayon placement: {} workers, {} CPU samples across {} CPU/core IDs",
                    placement["sampled_workers"],
                    placement["samples_with_cpu"],
                    placement["cpus"].as_array().map_or(0, Vec::len),
                );
            }
            if let Some(locality) = h
                .pointer("/rayon_placement/numa_locality")
                .filter(|v| !v.is_null())
            {
                let _ = writeln!(
                    out,
                    "  NUMA/UMA: {} node(s), {} workers observed across nodes",
                    locality["available_nodes"], locality["workers_observed_on_multiple_nodes"]
                );
            }
            if let Some(counters) = h["counters"].as_array() {
                for counter in counters {
                    let scope = match counter["attribution"].as_str().unwrap_or("unknown") {
                        "per_rayon_worker" => "per-Rayon-worker",
                        "process_wide" => "process-wide",
                        "system_wide" => "system-wide",
                        other => other,
                    };
                    let _ = writeln!(
                        out,
                        "  hardware {} {} {} [{}] via {}",
                        counter["value"],
                        counter["unit"].as_str().unwrap_or("units"),
                        counter["event"].as_str().unwrap_or("unknown"),
                        scope,
                        counter["provenance"].as_str().unwrap_or("unknown")
                    );
                    if let Some(caveat) = counter["caveat"].as_str() {
                        let _ = writeln!(out, "    caveat: {caveat}");
                    }
                }
            }
            if let Some(unavailable) = h["unavailable"].as_array() {
                for item in unavailable {
                    let _ = writeln!(
                        out,
                        "  unavailable {}: {}",
                        item["metric"].as_str().unwrap_or("unknown"),
                        item["reason"].as_str().unwrap_or("unavailable")
                    );
                }
            }
        }
        for message in &self.errors {
            let _ = writeln!(out, "  {}", crate::folded::printable_field(message));
        }
    }

    pub fn observed(&self) -> Option<usize> {
        if self.pools.len() == 1 {
            self.pools.values().next().copied()
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Diagnostics;

    #[test]
    fn hardware_text_renders_units_scope_and_unavailable_without_json_quotes() {
        let diagnostics = Diagnostics {
            hardware: Some(serde_json::json!({
                "sampled_weight": 4200,
                "unit": "cycles",
                "rayon_placement": {
                    "sampled_workers": 2,
                    "samples_with_cpu": 40,
                    "cpus": [{"cpu": 0, "samples": 20}, {"cpu": 1, "samples": 20}],
                    "numa_locality": {
                        "available_nodes": 1,
                        "workers_observed_on_multiple_nodes": 0
                    }
                },
                "counters": [{
                    "metric": "cache_effects",
                    "event": "cache-misses",
                    "value": 71520,
                    "unit": "events",
                    "provenance": "Linux perf stat -x ,",
                    "attribution": "process_wide",
                    "caveat": "process-wide workload count includes non-Rayon threads"
                }],
                "unavailable": [{
                    "metric": "false_sharing",
                    "reason": "perf c2c/HITM evidence was not collected"
                }]
            })),
            ..Diagnostics::default()
        };
        let mut text = String::new();
        diagnostics.write_text(&mut text);
        assert!(
            text.contains(
                "hardware 71520 events cache-misses [process-wide] via Linux perf stat -x ,"
            ),
            "{text}"
        );
        assert!(
            text.contains("unavailable false_sharing: perf c2c/HITM evidence was not collected"),
            "{text}"
        );
        assert!(!text.contains("String("), "{text}");
        assert!(!text.contains("\"events\""), "{text}");
    }
}
