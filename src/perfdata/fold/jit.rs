//! PID and mapping evidence shared by capture discovery and replay.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::{
    File, FileSource, FoldRecord, PerfHeader, SampleLayouts, parse_fold_record, read_file_range,
    record_time, visit_ordered_records,
};
use crate::beam::jit::{
    BeamPerfMapIndex, MAX_PERF_MAP_ENTRIES, normalize_beam_jit_name, read_beam_perf_map_reader,
};
use crate::perfdata::jit::{JitDump, MAX_JITDUMP_BYTES, valid_time};
use crate::perfdata::records::{PERF_RECORD_MISC_CPUMODE_MASK, PERF_RECORD_MISC_CPUMODE_USER};

#[derive(Default)]
pub(super) struct JitReplay {
    processes: HashMap<u32, Process>,
}

struct Process {
    evidence: ProcessEvidence,
    map: Option<BeamPerfMapIndex>,
    dump: Option<IndexedDump>,
}

#[derive(Default)]
struct ProcessEvidence {
    exec: Option<u64>,
    beam_image: Option<PathBuf>,
    beam_time: Option<u64>,
    marker: Option<(PathBuf, Option<u64>)>,
    ended: bool,
    end_time: Option<u64>,
    reused: bool,
    anonymous: Vec<AnonymousMapping>,
    mapping_limit_reached: bool,
}

struct AnonymousMapping {
    start: u64,
    end: u64,
    time: Option<u64>,
}

struct IndexedDump {
    dump: JitDump,
    by_address: Vec<(usize, u64)>,
}

impl IndexedDump {
    fn new(dump: JitDump) -> Self {
        let mut indices: Vec<_> = (0..dump.entries.len()).collect();
        indices.sort_unstable_by_key(|&i| dump.entries[i].address);
        let mut end = 0;
        let by_address = indices
            .into_iter()
            .map(|i| {
                let entry = &dump.entries[i];
                end = end.max(entry.address + entry.size);
                (i, end)
            })
            .collect();
        Self { dump, by_address }
    }

    fn resolve(&self, time: u64, ip: u64) -> Option<&crate::perfdata::jit::JitCodeEntry> {
        let i = self
            .by_address
            .partition_point(|&(index, _)| self.dump.entries[index].address <= ip);
        self.by_address[..i]
            .iter()
            .rev()
            .take_while(|&&(_, end)| ip < end)
            .map(|&(index, _)| &self.dump.entries[index])
            .filter(|entry| entry.timestamp <= time && entry.contains(ip))
            .max_by_key(|entry| (entry.timestamp, entry.sequence))
            .filter(|entry| entry.is_active_at(time))
    }
}

#[derive(Clone, Copy)]
pub(super) struct JitSample<'a> {
    process: &'a Process,
    time: u64,
}

impl<'a> JitSample<'a> {
    pub(super) fn resolve(self, ip: u64, path: Option<&str>) -> Option<(&'a str, &'static str)> {
        // A real DSO mapping wins over JIT address ranges, including native
        // ERTS and NIF images which may reuse a formerly anonymous range.
        if path.is_some_and(|path| !is_anonymous(path)) {
            return None;
        }
        let evidence = &self.process.evidence;
        let covering = || {
            evidence
                .anonymous
                .iter()
                .filter(|epoch| ip >= epoch.start && ip < epoch.end)
        };
        if let Some(dump) = &self.process.dump {
            let entry = dump.resolve(self.time, ip)?;
            // Later anonymous mappings at the same address invalidate
            // earlier code even when the runtime wrote no close record.
            if covering().any(|epoch| {
                epoch
                    .time
                    .is_some_and(|start| entry.timestamp < start && start <= self.time)
            }) {
                return None;
            }
            let name = normalize_beam_jit_name(entry.name.as_deref()?);
            return (!name.is_empty()).then_some((name, "[jitdump]"));
        }
        // A map snapshot can only describe a unique recorded mapping epoch.
        // Reject address reuse even for samples before the replacement.
        let map = self.process.map.as_ref()?;
        let mut epochs = covering();
        let epoch = epochs.next()?;
        if path.is_none()
            || epochs.next().is_some()
            || epoch.time.is_none_or(|start| self.time < start)
        {
            return None;
        }
        let (entry, _) = map.resolve(ip)?;
        let contained =
            entry.start_addr >= epoch.start && entry.start_addr + entry.size <= epoch.end;
        contained.then_some((entry.symbol.raw.as_str(), "[perf-map]"))
    }
}

fn is_anonymous(path: &str) -> bool {
    matches!(path, "" | "//anon" | "[anon]" | "[anonymous]") || path.starts_with("[anon:")
}

fn dump_marker(path: &str, pid: u32) -> Option<&Path> {
    let path = Path::new(path);
    (path.file_name()?.to_str()? == format!("jit-{pid}.dump")).then_some(path)
}

pub(crate) fn sidecar_path(perf_data: &Path, name: &str) -> PathBuf {
    let file = perf_data
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if file.starts_with("profile.raw.") {
        // ArtifactLayout cleans this namespace when the run directory is reused.
        perf_data.with_file_name(format!("{file}.{name}"))
    } else {
        perf_data.with_file_name(name)
    }
}

impl JitReplay {
    pub(super) fn from_file(
        perf_data: &Path,
        file: &File,
        header: PerfHeader,
        layouts: &SampleLayouts,
    ) -> Self {
        if !has_sidecars(perf_data) {
            return Self::default();
        }
        let Ok(evidence) = process_evidence(file, header, layouts, true) else {
            return Self::default();
        };
        let monotonic = recording_uses_monotonic(file, header);
        let processes = evidence
            .into_iter()
            .filter_map(|(pid, evidence)| {
                if evidence.beam_image.is_none()
                    || evidence.reused
                    || evidence.mapping_limit_reached
                {
                    return None;
                }
                let dump_path = sidecar_path(perf_data, &format!("jit-{pid}.dump"));
                let (dump, map) = if evidence.marker.is_some() || dump_path.exists() {
                    let dump = (monotonic
                        && evidence
                            .marker
                            .as_ref()
                            .is_some_and(|(_, time)| time.is_some()))
                    .then(|| open_regular(&dump_path, MAX_JITDUMP_BYTES))
                    .flatten()
                    .and_then(|file| JitDump::parse(file).ok())
                    .filter(|dump| {
                        dump.header.pid == pid
                            && dump.header.flags == 0
                            && valid_time(dump.header.timestamp)
                            && evidence
                                .exec
                                .is_none_or(|exec| exec <= dump.header.timestamp)
                            && evidence
                                .beam_time
                                .is_none_or(|beam| beam <= dump.header.timestamp)
                    })
                    .map(IndexedDump::new);
                    (dump, None)
                } else {
                    let path = sidecar_path(perf_data, &format!("perf-{pid}.map"));
                    let map = open_regular(&path, crate::beam::jit::MAX_PERF_MAP_BYTES).and_then(
                        |file| read_beam_perf_map_reader(file, &[], MAX_PERF_MAP_ENTRIES).ok(),
                    );
                    (None, map)
                };
                (map.is_some() || dump.is_some()).then_some((
                    pid,
                    Process {
                        evidence,
                        map,
                        dump,
                    },
                ))
            })
            .collect();
        Self { processes }
    }

    pub(super) fn enabled(&self) -> bool {
        !self.processes.is_empty()
    }

    pub(super) fn sample(&self, pid: Option<u32>, time: Option<u64>) -> Option<JitSample<'_>> {
        let time = time.filter(|&time| valid_time(time))?;
        let process = self.processes.get(&pid?)?;
        let evidence = &process.evidence;
        if evidence.exec.is_some_and(|exec| time < exec)
            || evidence.beam_time.is_some_and(|beam| time < beam)
            || (evidence.ended && evidence.end_time.is_none_or(|end| time >= end))
        {
            return None;
        }
        if let Some(dump) = &process.dump {
            let marker = evidence.marker.as_ref()?.1?;
            if time < marker || time < dump.dump.header.timestamp {
                return None;
            }
        }
        Some(JitSample { process, time })
    }
}

fn has_sidecars(perf_data: &Path) -> bool {
    let directory = perf_data
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file = perf_data
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let prefix = file.starts_with("profile.raw.").then(|| format!("{file}."));
    std::fs::read_dir(directory).is_ok_and(|mut entries| {
        entries.any(|entry| {
            entry.is_ok_and(|entry| {
                let name = entry.file_name();
                name.to_str()
                    .and_then(|name| {
                        prefix
                            .as_deref()
                            .map_or(Some(name), |prefix| name.strip_prefix(prefix))
                    })
                    .is_some_and(|name| {
                        let pid = name
                            .strip_prefix("jit-")
                            .and_then(|name| name.strip_suffix(".dump"))
                            .or_else(|| {
                                name.strip_prefix("perf-")
                                    .and_then(|name| name.strip_suffix(".map"))
                            });
                        pid.is_some_and(|pid| pid.parse::<u32>().is_ok())
                    })
            })
        })
    })
}

#[derive(Default)]
struct EvidenceCollector {
    processes: HashMap<u32, ProcessEvidence>,
    track_mappings: bool,
}

impl EvidenceCollector {
    fn observe(&mut self, record: &FoldRecord<'_>, time: Option<u64>) {
        let time = time.filter(|&t| valid_time(t));
        match record {
            FoldRecord::Comm(row) if row.is_exec => {
                let process = self.processes.entry(row.pid).or_default();
                // Linux can report exec from a non-leader thread. The PID
                // address space changes regardless of the emitting TID.
                process.new_epoch(time);
            }
            FoldRecord::Exit(row) if row.pid == row.tid => {
                let process = self.processes.entry(row.pid).or_default();
                process.ended = true;
                process.end_time = Some(row.time).filter(|&t| valid_time(t)).or(time);
            }
            FoldRecord::Fork(row) if row.pid != row.ppid && row.pid == row.tid => {
                self.processes
                    .entry(row.pid)
                    .or_default()
                    .new_epoch(Some(row.time).filter(|&t| valid_time(t)));
            }
            FoldRecord::Mmap { misc, record } => self.observe_mapping(
                record.pid,
                *misc,
                &record.path,
                record.start,
                record.len,
                *misc & (1 << 13) == 0, // PERF_RECORD_MISC_MMAP_DATA
                time,
            ),
            FoldRecord::Mmap2 { misc, record } => self.observe_mapping(
                record.pid,
                *misc,
                &record.path,
                record.start,
                record.len,
                record.prot & 4 != 0,
                time,
            ),
            FoldRecord::Mmap2BuildId { misc, record } => self.observe_mapping(
                record.pid,
                *misc,
                &record.path,
                record.start,
                record.len,
                record.prot & 4 != 0,
                time,
            ),
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn observe_mapping(
        &mut self,
        pid: u32,
        misc: u16,
        path: &str,
        start: u64,
        len: u64,
        executable: bool,
        time: Option<u64>,
    ) {
        if misc & PERF_RECORD_MISC_CPUMODE_MASK != PERF_RECORD_MISC_CPUMODE_USER
            || !executable
            || pid == 0
            || pid == u32::MAX
        {
            return;
        }
        let beam = crate::beam::detect::is_beam_image(path);
        let marker = dump_marker(path, pid);
        if !beam && marker.is_none() && !(self.track_mappings && is_anonymous(path)) {
            return;
        }
        let process = self.processes.entry(pid).or_default();
        if process.ended {
            process.reused |= process.beam_image.is_some() || process.marker.is_some();
            return;
        }
        if let Some(marker) = marker {
            process.reused |= process.marker.is_some();
            process.marker = Some((marker.to_owned(), time));
        }
        if beam && process.beam_image.is_none() {
            process.beam_image = Some(PathBuf::from(path));
            process.beam_time = time;
        }
        if self.track_mappings
            && is_anonymous(path)
            && let Some(end) = start.checked_add(len)
        {
            if process.anonymous.len() == MAX_PERF_MAP_ENTRIES {
                process.mapping_limit_reached = true;
            } else {
                process
                    .anonymous
                    .push(AnonymousMapping { start, end, time });
            }
        }
    }
}

impl ProcessEvidence {
    fn new_epoch(&mut self, time: Option<u64>) {
        // The same sidecar basename cannot be assigned to two lifetimes.
        self.reused |= self.beam_image.is_some() || self.marker.is_some();
        self.exec = time;
        self.ended = false;
        self.end_time = None;
        self.anonymous.clear();
    }
}

// perf_event_attr.use_clockid is bit 25. clockid is the signed word at
// offset 92. Linux CLOCK_MONOTONIC is 1, including when replay runs on macOS.
fn recording_uses_monotonic(file: &File, header: PerfHeader) -> bool {
    let Ok(size) = usize::try_from(header.attr_size) else {
        return false;
    };
    let Ok(attrs) = read_file_range(file, header.attr_offset, size, "perf attr clocks") else {
        return false;
    };
    let mut records = attrs.as_slice();
    while !records.is_empty() {
        let Ok(size) = super::read_u32(records, 4) else {
            return false;
        };
        let Ok(size) = usize::try_from(size) else {
            return false;
        };
        if size < 96
            || !super::read_u64(records, 40).is_ok_and(|flags| flags & (1 << 25) != 0)
            || super::read_u32(records, 92) != Ok(1)
        {
            return false;
        }
        let Some(rest) = records.get(size.saturating_add(16)..) else {
            return false;
        };
        records = rest;
    }
    !attrs.is_empty()
}

pub(crate) fn open_regular(path: &Path, max_bytes: u64) -> Option<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).ok()?;
    let metadata = file.metadata().ok()?;
    (metadata.is_file() && metadata.len() != 0 && metadata.len() <= max_bytes).then_some(file)
}

pub(super) fn capture_candidates(
    file: &File,
    header: PerfHeader,
    layouts: &SampleLayouts,
) -> Result<Vec<(u32, Option<PathBuf>)>, String> {
    let evidence = process_evidence(file, header, layouts, false)?;
    let mut candidates: Vec<_> = evidence
        .into_iter()
        .filter_map(|(pid, process)| {
            (!process.reused
                && process
                    .beam_image
                    .as_deref()
                    .is_some_and(crate::beam::detect::is_verified_beam_executable))
            .then(|| {
                (
                    pid,
                    process.marker.and_then(|(path, time)| time.map(|_| path)),
                )
            })
        })
        .collect();
    candidates.sort_unstable_by_key(|(pid, _)| *pid);
    Ok(candidates)
}

fn process_evidence(
    file: &File,
    header: PerfHeader,
    layouts: &SampleLayouts,
    track_mappings: bool,
) -> Result<HashMap<u32, ProcessEvidence>, String> {
    let mut collector = EvidenceCollector {
        track_mappings,
        ..EvidenceCollector::default()
    };
    visit_ordered_records(
        &mut FileSource::new(file)?,
        header,
        layouts,
        |_| {},
        |record, _| {
            use crate::perfdata::records::{
                PERF_RECORD_COMM, PERF_RECORD_EXIT, PERF_RECORD_FORK, PERF_RECORD_MMAP,
                PERF_RECORD_MMAP2,
            };
            if matches!(
                record.header.record_type,
                PERF_RECORD_MMAP
                    | PERF_RECORD_MMAP2
                    | PERF_RECORD_COMM
                    | PERF_RECORD_FORK
                    | PERF_RECORD_EXIT
            ) {
                let parsed = parse_fold_record(record)?;
                collector.observe(&parsed, metadata_time(record, &parsed, layouts)?);
            }
            Ok(())
        },
    )?;
    Ok(collector.processes)
}

fn metadata_time(
    record: super::PerfRecord<'_>,
    parsed: &FoldRecord<'_>,
    layouts: &SampleLayouts,
) -> Result<Option<u64>, String> {
    let Some(layout) = layouts
        .fallback
        .as_ref()
        .map(|event| event.layout)
        .filter(|layout| layout.sample_id_all)
    else {
        return Ok(None);
    };
    let (prefix, pid, tid) = match parsed {
        FoldRecord::Comm(row) => (8, row.pid, row.tid),
        FoldRecord::Mmap { record, .. } => (32, record.pid, record.tid),
        FoldRecord::Mmap2 { record, .. } => (64, record.pid, record.tid),
        FoldRecord::Mmap2BuildId { record, .. } => (64, record.pid, record.tid),
        // FORK and EXIT carry a timestamp in their fixed record body.
        _ => return Ok(None),
    };
    let trailer_size = super::sample_id_size(layout);
    let Some(trailer) = record
        .payload
        .len()
        .checked_sub(trailer_size)
        .filter(|&trailer| trailer > prefix)
    else {
        return Ok(None);
    };
    // A truncated trailer can otherwise look like a timestamp read out of
    // the filename or comm. First prove that the string precedes the trailer.
    if !record.payload[prefix..trailer].contains(&0) {
        return Ok(None);
    }
    if layout.sample_type & super::PERF_SAMPLE_TID != 0
        && (super::read_u32(record.payload, trailer)? != pid
            || super::read_u32(record.payload, trailer + 4)? != tid)
    {
        return Ok(None);
    }
    record_time(record, layouts)
}
