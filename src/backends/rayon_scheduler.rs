//! Reconstruct conservative timing and dependency summaries from Rayon scheduler JSONL.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Serialize)]
pub(super) struct SchedulerSummary {
    #[serde(skip)]
    pub(super) counts: BTreeMap<String, u64>,
    pub(super) truncated_tail: bool,
    lost_events: bool,
    dropped: u64,
    io_errors: u64,
    timing_incomplete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    queue_delay_ns: Option<Distribution>,
    #[serde(skip_serializing_if = "Option::is_none")]
    park_duration_ns: Option<Distribution>,
    local_starts: u64,
    stolen_starts: u64,
    unclassified_starts: u64,
    unmatched_enqueue: u64,
    unmatched_start: u64,
    unmatched_end: u64,
    unmatched_park: u64,
    verified_dependencies: u64,
    unmatched_joins: u64,
    dependency_cycles: u64,
    clock_fallbacks: u64,
    critical_path_ns: Option<u64>,
    #[serde(skip)]
    critical_folded: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
struct Distribution {
    count: u64,
    min_ns: u64,
    p50_ns: u64,
    p95_ns: u64,
    max_ns: u64,
}

#[derive(Debug, Deserialize)]
struct Event {
    kind: String,
    worker: Option<u64>,
    job_id: Option<u64>,
    dropped: Option<u64>,
    io_errors: Option<u64>,
    unix_ns: Option<u64>,
    mono_ns: Option<u64>,
    pid: Option<u64>,
    pool_id: Option<u64>,
    child_id: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct JobKey {
    pid: u64,
    pool: u64,
    job: u64,
}

#[derive(Default)]
struct Job {
    queued: Option<u64>,
    started: Option<u64>,
    ended: Option<u64>,
    stolen: bool,
    dequeued: bool,
    waits: Vec<Wait>,
}

struct Wait {
    child: JobKey,
    start: u64,
    end: u64,
}

fn distribution(mut values: Vec<u64>) -> Option<Distribution> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let index = |percent: usize| super::task_stitch::percentile_index(values.len(), percent * 10);
    Some(Distribution {
        count: values.len() as u64,
        min_ns: values[0],
        p50_ns: values[index(50)],
        p95_ns: values[index(95)],
        max_ns: *values.last().expect("nonempty values"),
    })
}

pub(super) fn load(path: &Path) -> io::Result<SchedulerSummary> {
    let mut summary = SchedulerSummary::default();
    let mut events = Vec::new();
    summary.truncated_tail = super::rayon_events::read_lines(path, |e: Event| {
        *summary.counts.entry(e.kind.clone()).or_default() += 1;
        if e.kind == "loss" {
            summary.lost_events = true;
            summary.dropped = summary.dropped.saturating_add(e.dropped.unwrap_or(0));
            summary.io_errors = summary.io_errors.saturating_add(e.io_errors.unwrap_or(0));
        } else if e.pid.is_some()
            && e.pool_id.is_some()
            && (e.mono_ns.is_some() || e.unix_ns.is_some())
        {
            events.push(e);
        } else {
            summary.timing_incomplete = true;
        }
        Ok(())
    })?;
    // Compare only like clocks within a process. Batches need not arrive in order.
    events.sort_by_key(|e| {
        (
            e.pid,
            e.pool_id,
            e.mono_ns.is_none(),
            e.mono_ns.or(e.unix_ns),
        )
    });
    for group in events.chunk_by(|a, b| {
        (a.pid, a.pool_id, a.mono_ns.is_some()) == (b.pid, b.pool_id, b.mono_ns.is_some())
    }) {
        if group[0].mono_ns.is_none() {
            summary.clock_fallbacks += 1;
        }
    }
    let jobs = summary.pair(&events);
    summary.summarize_jobs(&jobs);
    summary.critical_path(&jobs);
    Ok(summary)
}

impl SchedulerSummary {
    fn pair(&mut self, events: &[Event]) -> BTreeMap<JobKey, Job> {
        let mut jobs = BTreeMap::<JobKey, Job>::new();
        let mut waits = BTreeMap::new();
        let mut parks = BTreeMap::new();
        let mut park_times = Vec::new();
        let mut clocks = BTreeMap::new();
        for event in events {
            let (Some(pid), Some(pool), Some(now)) =
                (event.pid, event.pool_id, event.mono_ns.or(event.unix_ns))
            else {
                continue;
            };
            if *clocks.entry((pid, pool)).or_insert(event.mono_ns.is_some())
                != event.mono_ns.is_some()
            {
                self.timing_incomplete = true;
                continue;
            }
            if matches!(event.kind.as_str(), "park" | "wake") {
                // The waking thread emits wake with the target's pool index and its own TID.
                let Some(worker) = event.worker else {
                    self.timing_incomplete = true;
                    continue;
                };
                let key = (pid, pool, worker);
                if event.kind == "park" {
                    if parks.insert(key, now).is_some() {
                        self.unmatched_park += 1;
                    }
                } else if let Some(start) = parks.remove(&key) {
                    park_times.push(now - start);
                } else {
                    self.unmatched_park += 1;
                }
                continue;
            }
            let Some(id) = event.job_id else {
                self.timing_incomplete = true;
                continue;
            };
            let key = JobKey { pid, pool, job: id };
            let job = jobs.entry(key).or_default();
            let duplicate = match event.kind.as_str() {
                "enqueue" => job.queued.replace(now).is_some(),
                "dequeue" => std::mem::replace(&mut job.dequeued, true),
                "steal" => std::mem::replace(&mut job.stolen, true),
                "start" => job.started.replace(now).is_some(),
                "end" => job.ended.replace(now).is_some(),
                "join_wait" | "join_resume" => {
                    let Some(child) = event.child_id else {
                        self.unmatched_joins += 1;
                        continue;
                    };
                    if event.kind == "join_wait" {
                        waits.insert((key, child), now).is_some()
                    } else if let Some(start) = waits.remove(&(key, child)) {
                        job.waits.push(Wait {
                            child: JobKey { job: child, ..key },
                            start,
                            end: now,
                        });
                        false
                    } else {
                        self.unmatched_joins += 1;
                        false
                    }
                }
                _ => continue,
            };
            self.timing_incomplete |= duplicate;
        }
        self.unmatched_park += parks.len() as u64;
        self.unmatched_joins += waits.len() as u64;
        self.park_duration_ns = distribution(park_times);
        jobs
    }

    fn summarize_jobs(&mut self, jobs: &BTreeMap<JobKey, Job>) {
        let mut delays = Vec::new();
        for job in jobs.values() {
            let Some(start) = job.started else {
                self.unmatched_enqueue += u64::from(job.queued.is_some());
                self.timing_incomplete = true;
                continue;
            };
            if let Some(delay) = job.queued.and_then(|q| start.checked_sub(q)) {
                delays.push(delay);
            } else {
                self.unmatched_start += 1;
            }
            if job.ended.is_none_or(|end| end < start) {
                self.unmatched_end += 1;
            }
            if job.stolen {
                self.stolen_starts += 1;
            } else if job.dequeued {
                self.local_starts += 1;
            } else {
                self.unclassified_starts += 1;
            }
            let mut last = start;
            for wait in &job.waits {
                if wait.start < last
                    || job.ended.is_none_or(|end| wait.end > end)
                    || jobs
                        .get(&wait.child)
                        .and_then(|child| child.started)
                        .is_none_or(|start| start > wait.end)
                {
                    self.unmatched_joins += 1;
                } else {
                    self.verified_dependencies += 1;
                }
                last = wait.end;
            }
        }
        self.queue_delay_ns = distribution(delays);
    }

    // An observed join chain is bounded by its outer job. Count a child's work
    // only during the wait, since it may have started while its parent ran.
    fn critical_path(&mut self, jobs: &BTreeMap<JobKey, Job>) {
        if self.lost_events
            || self.timing_incomplete
            || self.truncated_tail
            || self.clock_fallbacks > 0
            || self.unmatched_start
                + self.unmatched_end
                + self.unmatched_joins
                + self.unmatched_enqueue
                > 0
            || self.verified_dependencies == 0
        {
            return;
        }
        let mut children = BTreeSet::new();
        for job in jobs.values() {
            for wait in &job.waits {
                if !children.insert(wait.child) {
                    self.timing_incomplete = true;
                    return;
                }
            }
        }
        let mut visited = 0;
        let mut best = None;
        for (&id, job) in jobs {
            if children.contains(&id) || job.waits.is_empty() {
                continue;
            }
            let (Some(start), Some(end)) = (job.started, job.ended) else {
                return;
            };
            let mut pending = vec![(
                id,
                start,
                end,
                format!("pid-{};pool-{};job-{}", id.pid, id.pool, id.job),
                0,
            )];
            let mut folded = String::new();
            while let Some((key, from, until, stack, depth)) = pending.pop() {
                if depth > 128 {
                    self.timing_incomplete = true;
                    return;
                }
                let job = &jobs[&key];
                let mut own = until.saturating_sub(from);
                for wait in &job.waits {
                    visited += 1;
                    let child = &jobs[&wait.child];
                    let begin = from.max(wait.start).max(child.started.unwrap_or(wait.end));
                    // The child signals the latch before its end guard runs.
                    // Never charge post-resume cleanup to the waiting parent.
                    let stop = until.min(wait.end).min(child.ended.unwrap_or(begin));
                    let duration = stop.saturating_sub(begin);
                    own = own.saturating_sub(duration);
                    pending.push((
                        wait.child,
                        begin,
                        stop,
                        format!("{stack};job-{}", wait.child.job),
                        depth + 1,
                    ));
                }
                if own > 0 {
                    let _ = writeln!(folded, "{stack} {own}");
                }
            }
            if end > start && best.as_ref().is_none_or(|(ns, _)| end - start > *ns) {
                best = Some((end - start, folded));
            }
        }
        if visited != children.len() {
            self.dependency_cycles += 1;
            return;
        }
        if let Some((ns, folded)) = best {
            self.critical_path_ns = Some(ns);
            self.critical_folded = Some(folded);
        }
    }
    pub(super) fn folded_critical_path(&self) -> Option<&str> {
        self.critical_folded.as_deref()
    }

    pub(super) fn has_delay(&self) -> bool {
        self.queue_delay_ns.is_some()
    }

    pub(super) fn text(&self) -> String {
        let mut out = String::from("Rayon scheduler observations\n");
        if self.lost_events {
            let _ = writeln!(
                out,
                "  {} dropped events, {} write errors",
                self.dropped, self.io_errors
            );
        }
        if let Some(d) = &self.queue_delay_ns {
            let _ = writeln!(
                out,
                "  queue delay: n={} min={} ns p50={} ns p95={} ns max={} ns",
                d.count, d.min_ns, d.p50_ns, d.p95_ns, d.max_ns
            );
        }
        if let Some(d) = &self.park_duration_ns {
            let _ = writeln!(
                out,
                "  worker park: n={} min={} ns p50={} ns p95={} ns max={} ns",
                d.count, d.min_ns, d.p50_ns, d.p95_ns, d.max_ns
            );
        }
        let _ = writeln!(
            out,
            "  starts: {} local, {} stolen, {} unclassified",
            self.local_starts, self.stolen_starts, self.unclassified_starts
        );
        if self.clock_fallbacks > 0 {
            let _ = writeln!(
                out,
                "  {} pool traces used wall-clock timestamps",
                self.clock_fallbacks
            );
        }
        let _ = writeln!(
            out,
            "  unmatched: {} enqueue, {} start, {} end, {} park, {} join waits; verified dependencies: {}; cycles: {}",
            self.unmatched_enqueue,
            self.unmatched_start,
            self.unmatched_end,
            self.unmatched_park,
            self.unmatched_joins,
            self.verified_dependencies,
            self.dependency_cycles
        );
        if self.truncated_tail || self.lost_events || self.timing_incomplete {
            out.push_str(
                "  timing bounds limited by a loss marker, incomplete event, or truncated tail\n",
            );
        }
        if let Some(ns) = self.critical_path_ns {
            let _ = writeln!(
                out,
                "  longest observed join chain {ns} ns (includes waiting)"
            );
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_text(jsonl: &str) -> SchedulerSummary {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scheduler.jsonl");
        std::fs::write(&path, jsonl).unwrap();
        load(&path).unwrap()
    }

    fn event(kind: &str, job: u64, time: u64) -> String {
        format!(
            r#"{{"kind":"{kind}","job_id":{job},"pid":8,"pool_id":1,"tid":20,"worker":0,"unix_ns":{time},"mono_ns":{time}}}"#
        )
    }

    #[test]
    fn pairs_out_of_order_events_and_separates_steals() {
        let trace = [
            event("start", 2, 40),
            event("steal", 2, 30),
            event("enqueue", 2, 10),
            event("end", 2, 80),
        ]
        .join("\n");
        let summary = load_text(&trace);
        assert_eq!(summary.queue_delay_ns.unwrap().min_ns, 30);
        assert_eq!(summary.stolen_starts, 1);
        assert_eq!(summary.local_starts, 0);
    }

    #[test]
    fn wake_uses_the_target_worker_index_and_pool_not_the_wakers_tid() {
        let trace = [
            r#"{"kind":"park","pid":1,"pool_id":2,"tid":10,"worker":0,"unix_ns":1}"#,
            r#"{"kind":"park","pid":1,"pool_id":3,"tid":11,"worker":0,"unix_ns":3}"#,
            r#"{"kind":"wake","pid":1,"pool_id":3,"tid":11,"worker":0,"unix_ns":8}"#,
            r#"{"kind":"wake","pid":1,"pool_id":2,"tid":99,"worker":0,"unix_ns":10}"#,
        ]
        .join("\n");
        let summary = load_text(&trace);
        let d = summary.park_duration_ns.unwrap();
        assert_eq!(d.count, 2);
        assert_eq!(d.min_ns, 5);
        assert_eq!(d.max_ns, 9);
    }

    #[test]
    fn parent_ids_do_not_create_dependencies_and_partial_trace_has_no_critical_path() {
        let trace = format!(
            "{}\n{}\n{}\n{}\n{}",
            event("start", 1, 1),
            event("end", 1, 10),
            event("start", 2, 2),
            event("end", 2, 9),
            r#"{"kind":"join_wait","job_id":1,"child_id":2,"parent_id":2,"pid":8,"pool_id":1,"tid":20,"unix_ns":3}"#
        );
        let summary = load_text(&trace);
        assert_eq!(summary.verified_dependencies, 0);
        assert!(summary.folded_critical_path().is_none());
    }

    #[test]
    fn explicit_join_edges_produce_a_non_overcounted_folded_path() {
        let trace = [
            event("enqueue", 1, 0),
            event("enqueue", 2, 1),
            event("start", 1, 1),
            event("start", 2, 2),
            r#"{"kind":"join_wait","job_id":1,"child_id":2,"pid":8,"pool_id":1,"tid":20,"unix_ns":2,"mono_ns":2}"#.to_owned(),
            event("end", 2, 8),
            r#"{"kind":"join_resume","job_id":1,"child_id":2,"pid":8,"pool_id":1,"tid":20,"unix_ns":8,"mono_ns":8}"#.to_owned(),
            event("end", 1, 10),
        ]
        .join("\n");
        let late_end = trace.replace(&event("end", 2, 8), &event("end", 2, 11));
        let summary = load_text(&trace);
        assert_eq!(
            load_text(&late_end).folded_critical_path(),
            summary.folded_critical_path()
        );
        let lost = load_text(&format!(
            "{trace}\n{}",
            r#"{"kind":"loss","dropped":42,"io_errors":1}"#
        ));
        assert_eq!((lost.dropped, lost.io_errors), (42, 1));
        assert!(lost.folded_critical_path().is_none());
        assert_eq!(summary.verified_dependencies, 1);
        assert_eq!(summary.critical_path_ns, Some(9));
        assert_eq!(
            summary.folded_critical_path(),
            Some("pid-8;pool-1;job-1 3\npid-8;pool-1;job-1;job-2 6\n")
        );
    }

    #[test]
    fn cyclic_dependency_graph_is_not_reported() {
        let mut summary = SchedulerSummary::default();
        let a = JobKey {
            pid: 1,
            pool: 1,
            job: 1,
        };
        let b = JobKey {
            pid: 1,
            pool: 1,
            job: 2,
        };
        let waiting = |child| Job {
            started: Some(0),
            ended: Some(1),
            waits: vec![Wait {
                child,
                start: 0,
                end: 1,
            }],
            ..Job::default()
        };
        summary.verified_dependencies = 2;
        summary.critical_path(&BTreeMap::from([(a, waiting(b)), (b, waiting(a))]));
        assert_eq!(summary.dependency_cycles, 1);
        assert!(summary.folded_critical_path().is_none());
    }

    #[test]
    fn legacy_counts_and_truncated_tail_survive() {
        let summary = load_text("{\"kind\":\"enqueue\"}\n{\"kind\":");
        assert_eq!(summary.counts["enqueue"], 1);
        assert!(summary.truncated_tail);
    }
}
