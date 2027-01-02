use super::threads::{FoldedStackSummary, summarize_folded_stacks};
use super::timeline::{TimelineBucket, TimelineSummary};
use crate::parsers::xctrace::{SampleLocation, XctraceCpuProfile};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fmt::Write as _;

#[derive(Serialize)]
pub(crate) struct CpuSummary<'a> {
    #[serde(flatten)]
    native: &'a XctraceCpuProfile,
    #[serde(flatten)]
    folded: FoldedStackSummary,
    profile: Activity,
    #[serde(skip_serializing_if = "Option::is_none")]
    rayon: Option<super::rayon::RayonProfileSummary>,
}

#[derive(Serialize)]
struct Activity {
    total_samples: usize,
    weighted_samples: u64,
    weight_unit: &'static str,
    samples_without_stack: usize,
    unassigned_samples: usize,
    threads: Vec<Thread>,
    timeline: TimelineSummary,
}

#[derive(Serialize)]
struct Thread {
    pid: u32,
    tid: u64,
    comm: String,
    samples: usize,
    weighted_samples: u64,
    first_sample_ns: Option<u64>,
    last_sample_ns: Option<u64>,
    cpus: Vec<u64>,
}

impl<'a> CpuSummary<'a> {
    pub(crate) fn new(
        native: &'a XctraceCpuProfile,
        folded: &str,
        pid: u32,
        samples: &[SampleLocation],
        missing: usize,
        unit: &'static str,
    ) -> Self {
        let folded = summarize_folded_stacks(folded);
        let first = samples.iter().filter_map(|s| s.time).min();
        let last = samples.iter().filter_map(|s| s.time).max();
        let mut threads = BTreeMap::new();
        let mut buckets = BTreeMap::new();
        let width = 1_000_000_000;
        let mut untimed = 0;
        let mut unassigned = 0;
        for s in samples {
            let weight = if unit == "samples" { 1 } else { s.weight };
            if let Some(time) = s.time {
                let offset = time.saturating_sub(first.unwrap_or(time)) / width * width;
                let bucket = buckets.entry(offset).or_insert(TimelineBucket {
                    start_offset_ns: offset,
                    samples: 0,
                    weighted_samples: 0,
                });
                bucket.samples = bucket.samples.saturating_add(1);
                bucket.weighted_samples = bucket.weighted_samples.saturating_add(weight);
            } else {
                untimed += 1;
            }
            let Some(tid) = s.tid else {
                unassigned += 1;
                continue;
            };
            let t = threads.entry(tid).or_insert_with(|| Thread {
                pid,
                tid,
                comm: s.name.clone().unwrap_or_else(|| format!("tid {tid}")),
                samples: 0,
                weighted_samples: 0,
                first_sample_ns: None,
                last_sample_ns: None,
                cpus: Vec::new(),
            });
            t.samples = t.samples.saturating_add(1);
            t.weighted_samples = t.weighted_samples.saturating_add(weight);
            if let Some(time) = s.time {
                t.first_sample_ns = Some(t.first_sample_ns.map_or(time, |v| v.min(time)));
                t.last_sample_ns = Some(t.last_sample_ns.map_or(time, |v| v.max(time)));
            }
            if let Some(cpu) = s.core
                && !t.cpus.contains(&cpu)
            {
                t.cpus.push(cpu);
            }
        }
        let mut threads: Vec<_> = threads.into_values().collect();
        for t in &mut threads {
            t.cpus.sort_unstable();
        }
        threads.sort_by_key(|t| (std::cmp::Reverse(t.weighted_samples), t.tid));
        let timeline = TimelineSummary {
            bucket_width_ns: width,
            first_sample_ns: first,
            last_sample_ns: last,
            duration_ns: first.zip(last).map(|(a, b)| b.saturating_sub(a)),
            untimed_samples: untimed,
            buckets: buckets.into_values().collect(),
        };
        let profile = Activity {
            total_samples: samples.len(),
            weighted_samples: folded.total_count,
            weight_unit: unit,
            samples_without_stack: missing,
            unassigned_samples: unassigned,
            threads,
            timeline,
        };
        Self {
            native,
            folded,
            profile,
            rayon: None,
        }
    }

    pub(crate) fn with_rayon(mut self, rayon: Option<super::rayon::RayonProfileSummary>) -> Self {
        self.rayon = rayon;
        self
    }

    pub(crate) fn text(&self) -> String {
        let p = &self.profile;
        let mut text = super::threads::render_folded_stack_summary_text(&self.folded);
        let _ = writeln!(
            text,
            "xctrace rows: {}\nxctrace weight unit: {}\nsamples without a stack: {}",
            p.total_samples, p.weight_unit, p.samples_without_stack
        );
        if let Some(span) = p.timeline.duration_ns {
            let _ = writeln!(text, "recorded sample span: {span} ns");
        } else {
            text.push_str("recorded sample span: unavailable\n");
        }
        for t in &p.threads {
            let _ = writeln!(
                text,
                "thread {} ({}): {} samples, {} {}, cores {:?}",
                t.tid, t.comm, t.samples, t.weighted_samples, p.weight_unit, t.cpus
            );
        }
        if let Some(rayon) = &self.rayon {
            text.push('\n');
            text.push_str(&super::rayon::render_rayon_summary_text(
                rayon,
                p.weight_unit,
            ));
        }
        text.push_str("Top stacks by weight\n");
        for s in self.folded.top_stacks.iter().take(20) {
            let _ = writeln!(text, "{} {}  {}", s.count, p.weight_unit, s.stack);
        }
        text
    }
}
