//! Platform counter collection for scale diagnostics.

#[cfg(any(target_os = "linux", target_os = "macos", test))]
use std::path::Path;

#[cfg(any(target_os = "linux", target_os = "macos", test))]
use crate::process::{CommandRunner, CommandSpec};
#[cfg(any(target_os = "linux", target_os = "macos", test))]
use crate::summary::rayon_hardware::CounterAttribution;
#[cfg(any(target_os = "linux", target_os = "macos", test))]
use crate::summary::rayon_hardware::HardwareCounterMeasurement as Counter;
#[cfg(any(target_os = "linux", test))]
use crate::summary::rayon_hardware::UnavailableHardwareMetric;
use crate::summary::rayon_hardware::{HardwareMetric, RayonHardwareSummary};

#[cfg(any(target_os = "linux", test))]
const PROCESS_CAVEAT: &str =
    "process-wide workload count includes non-Rayon threads; it is not per-worker attribution";

/// Collect Linux process counters and retain perf's stderr CSV output.
#[cfg(any(target_os = "linux", test))]
pub fn collect_linux<R: CommandRunner>(
    runner: &R,
    workload: &[String],
    dir: &Path,
    summary: &mut RayonHardwareSummary,
) {
    let _ = std::fs::create_dir_all(dir);
    let command = CommandSpec::new("perf")
        .args([
            "stat",
            "-x",
            ",",
            "-e",
            "migrations,cache-references,cache-misses,LLC-loads,LLC-load-misses",
            "--",
        ])
        .args(workload.iter().cloned())
        .capture_output();
    match runner.run(&command) {
        Ok(output) => {
            let text = String::from_utf8_lossy(&output.stderr).into_owned();
            let _ = std::fs::write(dir.join("perf-stat.csv"), &text);
            let parsed = parse_perf_stat(&text);
            for counter in parsed.counters {
                summary.attach_counter(counter);
            }
            // Group unavailable per-event notes per metric, without overwriting
            // a metric that already collected real counters.
            let mut metric_notes =
                std::collections::BTreeMap::<u8, (HardwareMetric, Vec<String>)>::new();
            for reason in parsed.unavailable {
                let key = match reason.metric {
                    HardwareMetric::Migrations => 0,
                    HardwareMetric::NumaLocality => 1,
                    HardwareMetric::CacheEffects => 2,
                    HardwareMetric::MemoryBandwidth => 3,
                    HardwareMetric::FalseSharing => 4,
                };
                metric_notes
                    .entry(key)
                    .or_insert_with(|| (reason.metric, Vec::new()))
                    .1
                    .push(reason.reason);
            }
            for (_, (metric, reasons)) in metric_notes {
                if !summary.counters.iter().any(|c| c.metric == metric) {
                    summary.set_unavailable(metric, reasons.join("; "));
                }
            }
            for (metric, name) in [
                (HardwareMetric::Migrations, "migrations"),
                (HardwareMetric::CacheEffects, "cache events"),
            ] {
                if !summary
                    .counters
                    .iter()
                    .any(|counter| counter.metric == metric)
                    && !summary.unavailable.iter().any(|item| item.metric == metric)
                {
                    summary.set_unavailable(
                        metric,
                        format!("perf stat returned no {name} measurement"),
                    );
                }
            }
            let level = std::fs::read_to_string("/proc/sys/kernel/perf_event_paranoid")
                .unwrap_or_else(|_| "unknown".into());
            let uncore = has_uncore_bandwidth_pmu(Path::new("/sys/bus/event_source/devices"));
            let bw_reason = if output.status_code != Some(0) || !uncore {
                if uncore {
                    format!(
                        "perf counter collection failed with status {:?} (perf_event_paranoid={})",
                        output.status_code,
                        level.trim()
                    )
                } else {
                    format!(
                        "no readable uncore IMC/amd_df bandwidth PMU (perf_event_paranoid={})",
                        level.trim()
                    )
                }
            } else {
                "uncore PMU exists, but no validated bandwidth event was collected".into()
            };
            summary.set_unavailable(HardwareMetric::MemoryBandwidth, bw_reason);
            summary.set_unavailable(
                HardwareMetric::FalseSharing,
                "perf stat cache counts do not identify cache-line ownership; perf c2c/HITM evidence was not collected",
            );
        }
        Err(error) => {
            for metric in [
                HardwareMetric::Migrations,
                HardwareMetric::CacheEffects,
                HardwareMetric::MemoryBandwidth,
                HardwareMetric::FalseSharing,
            ] {
                summary.set_unavailable(metric, format!("Linux perf stat unavailable: {error}"));
            }
        }
    }
}

#[derive(Default)]
#[cfg(any(target_os = "linux", test))]
pub struct PerfStatReport {
    pub counters: Vec<Counter>,
    pub unavailable: Vec<UnavailableHardwareMetric>,
}

#[cfg(any(target_os = "linux", test))]
fn has_uncore_bandwidth_pmu(root: &Path) -> bool {
    std::fs::read_dir(root).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            let name = entry.file_name();
            name.to_string_lossy().starts_with("uncore_imc")
                || name.to_string_lossy().starts_with("amd_df")
        })
    })
}

/// Parse `perf stat -x ,` rows. perf writes these rows to stderr by default.
#[cfg(any(target_os = "linux", test))]
pub fn parse_perf_stat(csv: &str) -> PerfStatReport {
    let mut report = PerfStatReport::default();
    for line in csv.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let fields: Vec<_> = line.split(',').collect();
        if fields.len() < 3 {
            continue;
        }
        let event = fields.get(2).copied().unwrap_or("").trim();
        let canonical = canonical_perf_event(event);
        let (metric, unit) = match canonical {
            "migrations" => (HardwareMetric::Migrations, "events"),
            "cache-references" | "cache-misses" | "LLC-loads" | "LLC-load-misses" => {
                (HardwareMetric::CacheEffects, "events")
            }
            _ => continue,
        };
        let value = fields[0].trim().replace(' ', "");
        let integer = value.split_once('.').map_or_else(
            || Some(value.as_str()),
            |(whole, fractional)| {
                fractional
                    .chars()
                    .all(|digit| digit == '0')
                    .then_some(whole)
            },
        );
        if let Some(value) = integer.and_then(|value| value.parse::<u64>().ok()) {
            report.counters.push(Counter {
                metric,
                event: event.into(),
                value,
                unit: unit.into(),
                provenance: "Linux perf stat -x ,".into(),
                attribution: CounterAttribution::ProcessWide,
                caveat: Some(PROCESS_CAVEAT.into()),
            });
        } else {
            let reason = if value.contains("not supported") {
                "event not supported by this PMU"
            } else if value.contains("not counted") {
                "event was not counted"
            } else {
                "event unavailable or permission denied"
            };
            report.unavailable.push(UnavailableHardwareMetric {
                metric,
                reason: format!("{event}: {reason}"),
            });
        }
    }
    if csv.contains("Permission denied")
        || csv.contains("No permission to enable")
        || csv.contains("Access to performance monitoring")
        || csv.contains("perf_event_paranoid")
    {
        for metric in [HardwareMetric::Migrations, HardwareMetric::CacheEffects] {
            if !report.unavailable.iter().any(|item| item.metric == metric) {
                report.unavailable.push(UnavailableHardwareMetric {
                    metric,
                    reason: "perf permission denied; check perf_event_paranoid".into(),
                });
            }
        }
    }
    report
}

/// Collect macOS CPU Counters trace and preserve trace plus TOC XML.
#[cfg(any(target_os = "macos", test))]
#[allow(clippy::too_many_lines)]
pub fn collect_macos<R: CommandRunner>(
    runner: &R,
    workload: &[String],
    dir: &Path,
    summary: &mut RayonHardwareSummary,
) {
    let _ = std::fs::create_dir_all(dir);
    let trace = dir.join("cpu-counters.trace");
    let record = CommandSpec::new("xctrace")
        .recording()
        .args(["record", "--template", "CPU Counters", "--output"])
        .arg(trace.display().to_string())
        .args(["--launch", "--"])
        .args(workload.iter().cloned())
        .capture_output();
    match runner.run(&record) {
        Ok(output) if output.status_code == Some(0) => {
            let toc = runner.run(
                &CommandSpec::new("xctrace")
                    .args(["export", "--input"])
                    .arg(trace.display().to_string())
                    .args(["--toc"])
                    .capture_output(),
            );
            match toc {
                Ok(toc) if toc.status_code == Some(0) => {
                    let xml = String::from_utf8_lossy(&toc.stdout).into_owned();
                    let _ = std::fs::write(dir.join("cpu-counters-toc.xml"), &xml);
                    if let Ok(Some(topology)) = parse_xctrace_toc(&xml) {
                        if let Some(existing) = summary.numa_locality.as_mut() {
                            existing.core_topology = topology.core_topology;
                        } else {
                            summary.numa_locality = Some(topology);
                        }
                        summary.set_unavailable(
                            HardwareMetric::NumaLocality,
                            "UMA core topology observed via xctrace; memory-access node locality counters are not available",
                        );
                    }
                    let mut measured = Vec::new();
                    for schema in counter_table_schemas(&xml) {
                        let safe_schema: String =
                            schema.chars().filter(char::is_ascii_alphanumeric).collect();
                        let table_path = dir.join(format!("cpu-counters-{safe_schema}.xml"));
                        let xpath = format!("//table[@schema=\"{schema}\"]");
                        let exported = runner.run(
                            &CommandSpec::new("xctrace")
                                .args(["export", "--input"])
                                .arg(trace.display().to_string())
                                .arg("--xpath")
                                .arg(xpath)
                                .capture_output(),
                        );
                        if let Ok(exported) = exported
                            && exported.status_code == Some(0)
                        {
                            let _ = std::fs::write(&table_path, &exported.stdout);
                            for counter in parse_counter_table(
                                &String::from_utf8_lossy(&exported.stdout),
                                &summary.workers,
                            ) {
                                if !measured.contains(&counter.metric) {
                                    measured.push(counter.metric);
                                }
                                summary.attach_counter(counter);
                            }
                        }
                    }
                    for (metric, reason) in [
                        (
                            HardwareMetric::Migrations,
                            "CPU Counters trace did not expose scheduler migration counts",
                        ),
                        (
                            HardwareMetric::CacheEffects,
                            "CPU Counters trace yielded no decoded, attributable cache counter values",
                        ),
                        (
                            HardwareMetric::MemoryBandwidth,
                            "xctrace did not expose memory-controller bandwidth values; Apple Silicon UMA has no uncore bandwidth PMU",
                        ),
                        (
                            HardwareMetric::FalseSharing,
                            "xctrace CPU Counters does not expose cache-line HITM/coherence ownership evidence",
                        ),
                    ] {
                        if !measured.contains(&metric) {
                            summary.set_unavailable(metric, reason);
                        }
                    }
                }
                Ok(out) => summary.set_unavailable(
                    HardwareMetric::CacheEffects,
                    format!(
                        "xctrace TOC export failed with status {:?}",
                        out.status_code
                    ),
                ),
                Err(error) => summary.set_unavailable(
                    HardwareMetric::CacheEffects,
                    format!("xctrace TOC export unavailable: {error}"),
                ),
            }
        }
        Ok(output) => {
            let reason = format!(
                "xctrace CPU Counters failed with status {:?}: {}",
                output.status_code,
                String::from_utf8_lossy(&output.stderr)
            );
            for metric in [
                HardwareMetric::Migrations,
                HardwareMetric::CacheEffects,
                HardwareMetric::MemoryBandwidth,
                HardwareMetric::FalseSharing,
            ] {
                summary.set_unavailable(metric, reason.clone());
            }
        }
        Err(error) => {
            for metric in [
                HardwareMetric::Migrations,
                HardwareMetric::CacheEffects,
                HardwareMetric::MemoryBandwidth,
                HardwareMetric::FalseSharing,
            ] {
                summary.set_unavailable(metric, format!("xctrace unavailable: {error}"));
            }
        }
    }
}

/// Read the core-count portion of an xctrace TOC without inventing counters.
///
/// # Errors
/// Returns a message when the TOC is malformed XML.
#[cfg(any(target_os = "macos", test))]
pub fn parse_xctrace_toc(
    xml: &str,
) -> Result<Option<crate::summary::rayon_hardware::NumaLocalitySummary>, String> {
    let document = roxmltree::Document::parse(xml).map_err(|error| error.to_string())?;
    let Some(cpu) = document.descendants().find(|node| node.has_tag_name("cpu")) else {
        return Ok(None);
    };
    let count = cpu.attribute("core-count").unwrap_or("0");
    let core_topology = cpu
        .children()
        .filter(|node| node.has_tag_name("core-type"))
        .map(|node| {
            format!(
                "{} {}",
                node.attribute("count").unwrap_or("?"),
                node.attribute("name").unwrap_or("unknown")
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    Ok(Some(crate::summary::rayon_hardware::NumaLocalitySummary { topology_source: "xctrace CPU Counters TOC (UMA)".into(), available_nodes: 1, is_uma: true, core_topology: Some(format!("{count} logical CPUs; {core_topology}")), nodes: Vec::new(), workers_observed_on_multiple_nodes: 0, observed_node_change_lower_bound: 0, attribution_limit: "CPU core class is not memory-access locality; UMA memory-access node counters were not collected".into() }))
}

#[cfg(any(target_os = "macos", test))]
fn counter_table_schemas(xml: &str) -> Vec<String> {
    let Ok(document) = roxmltree::Document::parse(xml) else {
        return Vec::new();
    };
    let mut schemas = Vec::new();
    for node in document.descendants() {
        let Some(schema) = node.attribute("schema") else {
            continue;
        };
        let lower = schema.to_ascii_lowercase();
        // Skip raw kdebug sample tables and Swift bottleneck-ratio tables that
        // do not expose named cache/bandwidth/coherence counter rows.
        if !node.has_tag_name("table")
            || !lower.contains("counter")
            || lower.starts_with("kdebug-")
            || node.attribute("swift-table").is_some()
            || !schema
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
        {
            continue;
        }
        if !schemas.iter().any(|existing| existing == schema) {
            schemas.push(schema.to_owned());
        }
    }
    schemas
}

#[cfg(any(target_os = "macos", test))]
fn parse_counter_table(
    xml: &str,
    rayon_workers: &[crate::summary::rayon_hardware::WorkerCpuPlacement],
) -> Vec<Counter> {
    let Ok(document) = roxmltree::Document::parse(xml) else {
        return Vec::new();
    };
    document
        .descendants()
        .filter(|node| node.has_tag_name("row") || node.has_tag_name("counter"))
        .filter_map(|node| {
            let event = node.attribute("event").or_else(|| node.attribute("name"))?;
            let value = node.attribute("value")?.parse::<u64>().ok()?;
            let unit = node.attribute("unit")?;
            let lower = event.to_ascii_lowercase();
            let metric = if lower.contains("hitm") || lower.contains("coherence") {
                HardwareMetric::FalseSharing
            } else if lower.contains("bandwidth") {
                HardwareMetric::MemoryBandwidth
            } else if lower.contains("migration") {
                HardwareMetric::Migrations
            } else if lower.contains("cache") {
                HardwareMetric::CacheEffects
            } else {
                return None;
            };
            let tid = node
                .attribute("tid")
                .or_else(|| node.attribute("thread-id"))
                .and_then(|value| value.parse::<u64>().ok());
            let attribution =
                if tid.is_some_and(|tid| rayon_workers.iter().any(|worker| worker.tid == tid)) {
                    CounterAttribution::PerRayonWorker
                } else {
                    CounterAttribution::SystemWide
                };
            Some(Counter {
                metric,
                event: event.into(),
                value,
                unit: unit.into(),
                provenance: "xctrace CPU Counters exported XML table".into(),
                attribution,
                caveat: (attribution == CounterAttribution::SystemWide)
                    .then(|| "counter was not attributed to a captured Rayon worker".into()),
            })
        })
        .collect()
}

#[cfg_attr(any(target_os = "linux", target_os = "macos"), allow(dead_code))]
pub fn unsupported(summary: &mut RayonHardwareSummary, platform: &str) {
    for metric in [
        HardwareMetric::Migrations,
        HardwareMetric::NumaLocality,
        HardwareMetric::CacheEffects,
        HardwareMetric::MemoryBandwidth,
        HardwareMetric::FalseSharing,
    ] {
        summary.set_unavailable(
            metric,
            format!("native hardware counters are unsupported on {platform}"),
        );
    }
}

#[cfg(any(target_os = "linux", test))]
fn canonical_perf_event(raw: &str) -> &str {
    let without_mod = raw.split(':').next().unwrap_or(raw);
    if let Some((_, inner)) = without_mod.split_once('/') {
        inner.trim_end_matches('/')
    } else {
        without_mod
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_perf_stat, parse_xctrace_toc, unsupported};
    use crate::process::{CommandOutput, CommandRunner, CommandSpec};
    use crate::summary::rayon_hardware::{
        CounterAttribution, CpuPlacementSource, HardwareMetric, RayonCpuPlacementAccumulator,
    };
    use std::sync::Mutex;

    struct FixtureRunner {
        outputs: Mutex<Vec<CommandOutput>>,
    }
    impl CommandRunner for FixtureRunner {
        fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
            if command.program == "perf" || command.args.iter().any(|arg| arg == "--toc") {
                return Ok(self.outputs.lock().unwrap().remove(0));
            }
            Ok(self.outputs.lock().unwrap().remove(0))
        }
    }

    fn output(status_code: Option<i32>, stdout: &str, stderr: &str) -> CommandOutput {
        CommandOutput {
            status_code,
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[test]
    fn parses_perf_counters_and_unavailable_events() {
        let report = parse_perf_stat(
            "12.00,,migrations,100.00,\n42,,cache-misses,100.00,\n<not supported>,,LLC-load-misses,100.00,\n<not counted>,,LLC-loads,100.00,\n",
        );
        assert_eq!(report.counters.len(), 2);
        assert_eq!(report.counters[0].value, 12);
        assert_eq!(report.counters[0].unit, "events");
        assert_eq!(
            report.counters[0].attribution,
            CounterAttribution::ProcessWide
        );
        assert_eq!(report.unavailable.len(), 2);
    }

    #[test]
    fn permission_denial_is_an_unavailable_reason() {
        let report = parse_perf_stat(
            "Error: Access to performance monitoring and observability operations is limited\n",
        );
        assert!(
            report
                .unavailable
                .iter()
                .any(|item| item.reason.contains("perf_event_paranoid"))
        );
    }

    #[test]
    fn detects_uncore_pmu_presence_without_assuming_bandwidth_values() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!super::has_uncore_bandwidth_pmu(dir.path()));
        std::fs::create_dir(dir.path().join("amd_df")).unwrap();
        assert!(super::has_uncore_bandwidth_pmu(dir.path()));
    }

    #[test]
    fn collector_keeps_csv_and_does_not_claim_false_sharing_or_bandwidth() {
        let runner = FixtureRunner {
            outputs: Mutex::new(vec![output(
                Some(0),
                "",
                "7,,migrations,100,\n3,,cache-misses,100,\n",
            )]),
        };
        let dir = tempfile::tempdir().unwrap();
        let mut summary = RayonCpuPlacementAccumulator::new().finish(CpuPlacementSource::LinuxPerf);
        super::collect_linux(&runner, &["work".into()], dir.path(), &mut summary);
        assert!(dir.path().join("perf-stat.csv").is_file());
        assert_eq!(summary.counters.len(), 2);
        assert!(
            summary
                .unavailable
                .iter()
                .any(|item| item.metric == HardwareMetric::FalseSharing)
        );
        assert!(
            summary
                .unavailable
                .iter()
                .any(|item| item.metric == HardwareMetric::MemoryBandwidth)
        );
    }

    #[test]
    fn cache_and_cycle_counts_cannot_satisfy_other_metrics() {
        let mut summary = RayonCpuPlacementAccumulator::new().finish(CpuPlacementSource::LinuxPerf);
        for counter in parse_perf_stat("1,,cache-misses,100,\n22,,cycles,100,\n").counters {
            summary.attach_counter(counter);
        }
        assert!(
            summary
                .unavailable
                .iter()
                .any(|item| item.metric == HardwareMetric::FalseSharing)
        );
        assert!(
            summary
                .unavailable
                .iter()
                .any(|item| item.metric == HardwareMetric::MemoryBandwidth)
        );
    }

    #[test]
    fn parses_macos_uma_core_topology_and_unsupported_backend() {
        let report = parse_xctrace_toc("<trace><cpu core-count=\"8\"><core-type name=\"Performance\" count=\"4\"/><core-type name=\"Efficiency\" count=\"4\"/></cpu></trace>").unwrap().unwrap();
        assert!(report.is_uma);
        assert_eq!(report.available_nodes, 1);
        assert!(report.core_topology.unwrap().contains("Performance"));
        let mut summary = RayonCpuPlacementAccumulator::new().finish(CpuPlacementSource::LinuxPerf);
        unsupported(&mut summary, "freebsd");
        assert!(
            summary
                .unavailable
                .iter()
                .any(|item| item.reason.contains("freebsd"))
        );
    }

    #[test]
    fn parses_only_explicit_macos_counter_rows_with_units_and_scope() {
        let workers = vec![crate::summary::rayon_hardware::WorkerCpuPlacement {
            pid: 1,
            tid: 7,
            samples: 2,
            distinct_cpus: vec![0],
            observed_cpu_change_lower_bound: Some(0),
        }];
        let counters = super::parse_counter_table(
            "<table><row event=\"L1 cache misses\" value=\"23\" unit=\"events\" tid=\"7\"/><row event=\"memory bandwidth\" value=\"4096\" unit=\"bytes/s\"/></table>",
            &workers,
        );
        assert_eq!(counters.len(), 2);
        assert_eq!(counters[0].attribution, CounterAttribution::PerRayonWorker);
        assert_eq!(counters[0].unit, "events");
        assert_eq!(counters[1].metric, HardwareMetric::MemoryBandwidth);
        assert_eq!(counters[1].attribution, CounterAttribution::SystemWide);
    }

    #[test]
    fn macos_collector_preserves_toc_and_uma_evidence() {
        let runner = FixtureRunner {
            outputs: Mutex::new(vec![
                output(Some(0), "", ""),
                output(
                    Some(0),
                    "<trace><cpu core-count=\"8\"><core-type name=\"Performance\" count=\"4\"/></cpu></trace>",
                    "",
                ),
            ]),
        };
        let dir = tempfile::tempdir().unwrap();
        let mut summary =
            RayonCpuPlacementAccumulator::new().finish(CpuPlacementSource::MacosXctrace);
        super::collect_macos(&runner, &["work".into()], dir.path(), &mut summary);
        assert!(dir.path().join("cpu-counters-toc.xml").is_file());
        assert!(
            summary
                .numa_locality
                .is_some_and(|locality| locality.is_uma)
        );
        assert!(
            summary
                .unavailable
                .iter()
                .any(|item| item.metric == HardwareMetric::FalseSharing)
        );
        // Unavailable metrics must never be duplicated after collector attachment.
        let mut seen = std::collections::BTreeSet::new();
        for item in &summary.unavailable {
            assert!(
                seen.insert(format!("{:?}", item.metric)),
                "duplicate unavailable metric {:?}",
                item.metric
            );
        }
    }

    #[test]
    fn normalizes_pmu_prefixes_and_modifiers_and_skips_kdebug_swift_tables() {
        let report = parse_perf_stat("5,,migrations:u,100,\n19,,cpu/cache-misses/:u,100,\n");
        assert_eq!(report.counters.len(), 2);
        assert_eq!(report.counters[0].metric, HardwareMetric::Migrations);
        assert_eq!(report.counters[1].metric, HardwareMetric::CacheEffects);
        assert_eq!(report.counters[1].event, "cpu/cache-misses/:u");

        let toc = r#"<trace-toc><data>
            <table schema="kdebug-counters-with-time-sample"/>
            <table swift-table="CounterMetricByThread" schema="CounterMetricByThread"/>
            <table schema="custom-counter-table"/>
        </data></trace-toc>"#;
        assert_eq!(
            super::counter_table_schemas(toc),
            vec!["custom-counter-table".to_owned()]
        );
    }
}
