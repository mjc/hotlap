//! Reconstruct conservative timing and DAG dependency summaries from Rayon scheduler JSONL.
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

const BOUNDS_NOTE: &str = "observed join/scope/cross-pool dependency edges within one pid (same monotonic clock); excludes uninstrumented external sync and non-wait overlap";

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
    cross_pool_dependencies: u64,
    scope_dependencies: u64,
    unmatched_joins: u64,
    unmatched_scopes: u64,
    dependency_cycles: u64,
    panicked_jobs: u64,
    cancelled_jobs: u64,
    panicked_waits: u64,
    cancelled_waits: u64,
    clock_fallbacks: u64,
    critical_path_ns: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    critical_path_status: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    critical_path_bounds: Option<String>,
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
    child_pool_id: Option<u64>,
    scope_id: Option<u64>,
    status: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct JobKey {
    pid: u64,
    pool: u64,
    job: u64,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct ScopeKey {
    pid: u64,
    pool: u64,
    scope: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Outcome {
    #[default]
    Normal,
    Panicked,
    Cancelled,
}

impl Outcome {
    fn parse(status: Option<&str>) -> Option<Self> {
        match status {
            None | Some("ok" | "normal" | "completed") => Some(Self::Normal),
            Some("panicked" | "unwind") => Some(Self::Panicked),
            Some("cancelled" | "canceled" | "aborted") => Some(Self::Cancelled),
            Some(_) => None,
        }
    }

    fn merge(&mut self, other: Self) {
        *self = match (*self, other) {
            (Self::Cancelled, _) | (_, Self::Cancelled) => Self::Cancelled,
            (Self::Panicked, _) | (_, Self::Panicked) => Self::Panicked,
            (Self::Normal, Self::Normal) => Self::Normal,
        };
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Panicked => "panicked",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WaitKind {
    Join,
    CrossPool,
    Scope,
}

#[derive(Default)]
struct Job {
    queued: Option<u64>,
    started: Option<u64>,
    ended: Option<u64>,
    stolen: bool,
    dequeued: bool,
    outcome: Outcome,
    waits: Vec<Wait>,
}

struct Wait {
    kind: WaitKind,
    children: Vec<JobKey>,
    start: u64,
    end: u64,
    outcome: Outcome,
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

fn has_dependency_cycle(jobs: &BTreeMap<JobKey, Job>) -> bool {
    // 1 = visiting (on active DFS stack), 2 = fully visited.
    let mut color = BTreeMap::<JobKey, u8>::new();
    for &start in jobs.keys() {
        if color.contains_key(&start) {
            continue;
        }
        let mut stack = vec![(start, 0usize, 0usize)];
        color.insert(start, 1);
        while let Some((node, wait_idx, child_idx)) = stack.last_mut() {
            let Some(job) = jobs.get(node) else {
                color.insert(*node, 2);
                stack.pop();
                continue;
            };
            if *wait_idx >= job.waits.len() {
                color.insert(*node, 2);
                stack.pop();
                continue;
            }
            let wait = &job.waits[*wait_idx];
            if *child_idx >= wait.children.len() {
                *wait_idx += 1;
                *child_idx = 0;
                continue;
            }
            let child = wait.children[*child_idx];
            *child_idx += 1;
            match color.get(&child).copied().unwrap_or(0) {
                1 => return true,
                0 => {
                    color.insert(child, 1);
                    stack.push((child, 0, 0));
                }
                _ => {}
            }
        }
    }
    false
}

const MAX_CRITICAL_PATH_SEGMENTS: usize = 65_536;

#[derive(Clone, Copy)]
struct DominantCandidate {
    rank: (u64, Reverse<u64>, Reverse<JobKey>),
    begin: u64,
    stop: u64,
    key: JobKey,
}

fn dominant_child(
    jobs: &BTreeMap<JobKey, Job>,
    children: &[JobKey],
    w_from: u64,
    w_until: u64,
) -> Option<(JobKey, u64, u64)> {
    let mut best: Option<DominantCandidate> = None;
    for &child_key in children {
        let child = jobs.get(&child_key)?;
        let (Some(c_start), Some(c_end)) = (child.started, child.ended) else {
            continue;
        };
        let begin = w_from.max(c_start);
        // A child signals its latch before its end guard runs; never charge
        // post-resume cleanup to the waiting parent.
        let stop = w_until.min(c_end);
        let dur = stop.saturating_sub(begin);
        if dur == 0 {
            continue;
        }
        let rank = (dur, Reverse(begin), Reverse(child_key));
        if best.is_none_or(|cand| rank > cand.rank) {
            best = Some(DominantCandidate {
                rank,
                begin,
                stop,
                key: child_key,
            });
        }
    }
    best.map(|cand| (cand.key, cand.begin, cand.stop))
}

fn decompose_root(
    jobs: &BTreeMap<JobKey, Job>,
    root: JobKey,
    start: u64,
    end: u64,
) -> Option<(String, Outcome)> {
    let mut folded = String::new();
    let mut path_outcome = Outcome::Normal;
    let mut expanded = 0_usize;
    let mut stack = vec![(
        root,
        start,
        end,
        format!("pid-{};pool-{};job-{}", root.pid, root.pool, root.job),
    )];

    while let Some((key, from, until, prefix)) = stack.pop() {
        expanded += 1;
        if expanded > MAX_CRITICAL_PATH_SEGMENTS {
            return None;
        }
        let job = jobs.get(&key)?;
        path_outcome.merge(job.outcome);
        let mut own = until.saturating_sub(from);
        let mut next_children = Vec::new();
        for wait in &job.waits {
            let w_from = from.max(wait.start);
            let w_until = until.min(wait.end);
            if w_until <= w_from {
                continue;
            }
            path_outcome.merge(wait.outcome);
            let Some((child_key, begin, stop)) =
                dominant_child(jobs, &wait.children, w_from, w_until)
            else {
                continue;
            };
            own = own.saturating_sub(stop.saturating_sub(begin));
            let child_prefix = if child_key.pool == key.pool {
                format!("{prefix};job-{}", child_key.job)
            } else {
                format!("{prefix};pool-{};job-{}", child_key.pool, child_key.job)
            };
            next_children.push((child_key, begin, stop, child_prefix));
        }
        if own > 0 {
            let _ = writeln!(folded, "{prefix} {own}");
        }
        // Push in reverse so the earliest wait interval is emitted first.
        for child in next_children.into_iter().rev() {
            stack.push(child);
        }
    }

    Some((folded, path_outcome))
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
    fn record_job_outcome(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Normal => {}
            Outcome::Panicked => self.panicked_jobs += 1,
            Outcome::Cancelled => self.cancelled_jobs += 1,
        }
    }

    fn record_wait_outcome(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Normal => {}
            Outcome::Panicked => self.panicked_waits += 1,
            Outcome::Cancelled => self.cancelled_waits += 1,
        }
    }

    fn parse_event_outcome(&mut self, status: Option<&str>) -> Outcome {
        if let Some(outcome) = Outcome::parse(status) {
            outcome
        } else {
            self.timing_incomplete = true;
            Outcome::Normal
        }
    }

    fn pair(&mut self, events: &[Event]) -> BTreeMap<JobKey, Job> {
        let mut jobs = BTreeMap::<JobKey, Job>::new();
        let mut join_waits = BTreeMap::<(JobKey, JobKey), u64>::new();
        let mut scope_waits = BTreeMap::<(JobKey, ScopeKey), u64>::new();
        let mut paired_scope_waits = Vec::<(JobKey, ScopeKey, u64, u64, Outcome)>::new();
        let mut scope_spawns = BTreeMap::<ScopeKey, BTreeSet<JobKey>>::new();
        let mut parks = BTreeMap::new();
        let mut park_times = Vec::new();
        let mut pid_clocks = BTreeMap::<u64, bool>::new();

        for event in events {
            let (Some(pid), Some(pool), Some(now)) =
                (event.pid, event.pool_id, event.mono_ns.or(event.unix_ns))
            else {
                continue;
            };
            if *pid_clocks.entry(pid).or_insert(event.mono_ns.is_some()) != event.mono_ns.is_some()
            {
                self.timing_incomplete = true;
                continue;
            }
            if matches!(event.kind.as_str(), "park" | "wake") {
                self.pair_park(event, pid, pool, now, &mut parks, &mut park_times);
                continue;
            }
            if event.kind == "scope_spawn" {
                self.pair_scope_spawn(event, pid, pool, &mut scope_spawns);
                continue;
            }
            let Some(id) = event.job_id else {
                self.timing_incomplete = true;
                continue;
            };
            let key = JobKey { pid, pool, job: id };
            match event.kind.as_str() {
                "enqueue" => {
                    self.timing_incomplete |=
                        jobs.entry(key).or_default().queued.replace(now).is_some();
                }
                "dequeue" => {
                    self.timing_incomplete |=
                        std::mem::replace(&mut jobs.entry(key).or_default().dequeued, true);
                }
                "steal" => {
                    self.timing_incomplete |=
                        std::mem::replace(&mut jobs.entry(key).or_default().stolen, true);
                }
                "start" => {
                    self.timing_incomplete |=
                        jobs.entry(key).or_default().started.replace(now).is_some();
                }
                "end" => {
                    let outcome = self.parse_event_outcome(event.status.as_deref());
                    let job = jobs.entry(key).or_default();
                    let duplicate = job.ended.replace(now).is_some();
                    job.outcome.merge(outcome);
                    self.record_job_outcome(outcome);
                    self.timing_incomplete |= duplicate;
                }
                "join_wait" | "join_resume" => {
                    self.pair_join_wait(event, key, pool, now, &mut jobs, &mut join_waits);
                }
                "scope_wait" | "scope_resume" => {
                    self.pair_scope_wait(
                        event,
                        key,
                        pool,
                        now,
                        &mut scope_waits,
                        &mut paired_scope_waits,
                    );
                }
                _ => {}
            }
        }

        self.unmatched_park += parks.len() as u64;
        self.unmatched_joins += join_waits.len() as u64;
        self.unmatched_scopes += scope_waits.len() as u64;
        self.attach_paired_scopes(paired_scope_waits, &scope_spawns, &mut jobs);
        self.park_duration_ns = distribution(park_times);
        jobs
    }

    fn attach_paired_scopes(
        &mut self,
        paired_scope_waits: Vec<(JobKey, ScopeKey, u64, u64, Outcome)>,
        scope_spawns: &BTreeMap<ScopeKey, BTreeSet<JobKey>>,
        jobs: &mut BTreeMap<JobKey, Job>,
    ) {
        let mut matched_scopes = BTreeSet::new();
        for (waiter, scope_key, start, end, outcome) in paired_scope_waits {
            matched_scopes.insert(scope_key);
            if let Some(children) = scope_spawns.get(&scope_key)
                && !children.is_empty()
            {
                jobs.entry(waiter).or_default().waits.push(Wait {
                    kind: WaitKind::Scope,
                    children: children.iter().copied().collect(),
                    start,
                    end,
                    outcome,
                });
            }
        }
        for scope_key in scope_spawns.keys() {
            if !matched_scopes.contains(scope_key) {
                self.unmatched_scopes += 1;
            }
        }
        for job in jobs.values_mut() {
            job.waits.sort_by_key(|w| (w.start, w.end));
        }
    }

    fn pair_park(
        &mut self,
        event: &Event,
        pid: u64,
        pool: u64,
        now: u64,
        parks: &mut BTreeMap<(u64, u64, u64), u64>,
        park_times: &mut Vec<u64>,
    ) {
        // The waking thread emits wake with the target's pool index and its own TID.
        let Some(worker) = event.worker else {
            self.timing_incomplete = true;
            return;
        };
        let key = (pid, pool, worker);
        if event.kind == "park" {
            if parks.insert(key, now).is_some() {
                self.unmatched_park += 1;
            }
        } else if let Some(start) = parks.remove(&key) {
            if let Some(dur) = now.checked_sub(start) {
                park_times.push(dur);
            } else {
                self.unmatched_park += 1;
            }
        } else {
            self.unmatched_park += 1;
        }
    }

    fn pair_scope_spawn(
        &mut self,
        event: &Event,
        pid: u64,
        pool: u64,
        scope_spawns: &mut BTreeMap<ScopeKey, BTreeSet<JobKey>>,
    ) {
        let (Some(scope), Some(child_id)) = (event.scope_id, event.child_id) else {
            self.unmatched_scopes += 1;
            return;
        };
        let scope_pool = event.child_pool_id.unwrap_or(pool);
        let scope_key = ScopeKey {
            pid,
            pool: scope_pool,
            scope,
        };
        let child_key = JobKey {
            pid,
            pool: scope_pool,
            job: child_id,
        };
        if !scope_spawns.entry(scope_key).or_default().insert(child_key) {
            self.timing_incomplete = true;
        }
    }

    fn pair_join_wait(
        &mut self,
        event: &Event,
        waiter: JobKey,
        pool: u64,
        now: u64,
        jobs: &mut BTreeMap<JobKey, Job>,
        join_waits: &mut BTreeMap<(JobKey, JobKey), u64>,
    ) {
        let Some(child_id) = event.child_id else {
            self.unmatched_joins += 1;
            return;
        };
        let child_pool = event.child_pool_id.unwrap_or(pool);
        let child = JobKey {
            pid: waiter.pid,
            pool: child_pool,
            job: child_id,
        };
        if event.kind == "join_wait" {
            self.timing_incomplete |= join_waits.insert((waiter, child), now).is_some();
        } else if let Some(start) = join_waits.remove(&(waiter, child)) {
            let outcome = self.parse_event_outcome(event.status.as_deref());
            self.record_wait_outcome(outcome);
            if now < start {
                self.unmatched_joins += 1;
                return;
            }
            let kind = if child_pool == pool {
                WaitKind::Join
            } else {
                WaitKind::CrossPool
            };
            jobs.entry(waiter).or_default().waits.push(Wait {
                kind,
                children: vec![child],
                start,
                end: now,
                outcome,
            });
        } else {
            self.unmatched_joins += 1;
        }
    }

    fn pair_scope_wait(
        &mut self,
        event: &Event,
        waiter: JobKey,
        pool: u64,
        now: u64,
        scope_waits: &mut BTreeMap<(JobKey, ScopeKey), u64>,
        paired_scope_waits: &mut Vec<(JobKey, ScopeKey, u64, u64, Outcome)>,
    ) {
        let Some(scope) = event.scope_id else {
            self.unmatched_scopes += 1;
            return;
        };
        let scope_pool = event.child_pool_id.unwrap_or(pool);
        let scope_key = ScopeKey {
            pid: waiter.pid,
            pool: scope_pool,
            scope,
        };
        if event.kind == "scope_wait" {
            self.timing_incomplete |= scope_waits.insert((waiter, scope_key), now).is_some();
        } else if let Some(start) = scope_waits.remove(&(waiter, scope_key)) {
            let outcome = self.parse_event_outcome(event.status.as_deref());
            self.record_wait_outcome(outcome);
            if now < start {
                self.unmatched_scopes += 1;
                return;
            }
            paired_scope_waits.push((waiter, scope_key, start, now, outcome));
        } else {
            self.unmatched_scopes += 1;
        }
    }

    fn summarize_jobs(&mut self, jobs: &BTreeMap<JobKey, Job>) {
        let mut delays = Vec::new();
        for (&waiter_key, job) in jobs {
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
                let wait_bounds_ok =
                    wait.start >= last && job.ended.is_some_and(|end| wait.end <= end);
                for &child_key in &wait.children {
                    let child_ok = jobs.get(&child_key).is_some_and(|child| {
                        let (Some(c_start), Some(c_end)) = (child.started, child.ended) else {
                            return false;
                        };
                        c_end >= c_start && c_start <= wait.end
                    });
                    if wait_bounds_ok && child_ok {
                        self.verified_dependencies += 1;
                        if child_key.pool != waiter_key.pool {
                            self.cross_pool_dependencies += 1;
                        }
                        if wait.kind == WaitKind::Scope {
                            self.scope_dependencies += 1;
                        }
                    } else if wait.kind == WaitKind::Scope {
                        self.unmatched_scopes += 1;
                    } else {
                        self.unmatched_joins += 1;
                    }
                }
                last = wait.end;
            }
        }
        self.queue_delay_ns = distribution(delays);
    }

    fn suppression_reason(&self) -> Option<&'static str> {
        if self.lost_events {
            Some("lost events recorded")
        } else if self.truncated_tail {
            Some("truncated JSONL tail")
        } else if self.clock_fallbacks > 0 {
            Some("wall-clock fallback timestamps")
        } else if self.timing_incomplete {
            Some("incomplete, duplicated, or inconsistent timing records")
        } else if self.unmatched_start
            + self.unmatched_end
            + self.unmatched_joins
            + self.unmatched_scopes
            + self.unmatched_enqueue
            > 0
        {
            Some("unmatched job, join, or scope events")
        } else if self.verified_dependencies == 0 {
            Some("no verified explicit dependencies")
        } else {
            None
        }
    }

    // Reconstruct the longest observed acyclic dependency chain bounded by its
    // outer job. For concurrent multi-child waits (scopes), attribute only the
    // single dominant child clipped to the wait window so sibling work is never
    // double-counted.
    fn critical_path(&mut self, jobs: &BTreeMap<JobKey, Job>) {
        if let Some(reason) = self.suppression_reason() {
            self.critical_path_bounds = Some(format!("critical path withheld: {reason}"));
            return;
        }
        if has_dependency_cycle(jobs) {
            self.dependency_cycles += 1;
            self.critical_path_bounds =
                Some("critical path withheld: dependency cycle detected".to_owned());
            return;
        }
        let mut has_incoming = BTreeSet::new();
        for job in jobs.values() {
            for wait in &job.waits {
                for &child in &wait.children {
                    has_incoming.insert(child);
                }
            }
        }

        let mut best: Option<(u64, String, Outcome)> = None;
        for (&id, job) in jobs {
            if has_incoming.contains(&id) || job.waits.is_empty() {
                continue;
            }
            let (Some(start), Some(end)) = (job.started, job.ended) else {
                self.critical_path_bounds =
                    Some("critical path withheld: root job missing timing bounds".to_owned());
                return;
            };
            if end <= start {
                continue;
            }
            let Some((folded, path_outcome)) = decompose_root(jobs, id, start, end) else {
                self.critical_path_bounds =
                    Some("critical path withheld: missing dependency job record".to_owned());
                return;
            };
            let span = end - start;
            if best.as_ref().is_none_or(|(ns, _, _)| span > *ns) {
                best = Some((span, folded, path_outcome));
            }
        }

        if let Some((ns, folded, path_outcome)) = best {
            let mut bounds = BOUNDS_NOTE.to_owned();
            if path_outcome != Outcome::Normal {
                let _ = write!(
                    bounds,
                    "; critical path includes {} wait or job (unwind bound, not normal completion)",
                    path_outcome.as_str()
                );
            }
            self.critical_path_ns = Some(ns);
            self.critical_path_status = Some(path_outcome.as_str());
            self.critical_path_bounds = Some(bounds);
            self.critical_folded = Some(folded);
        } else {
            self.critical_path_bounds =
                Some("critical path withheld: no non-zero-duration dependency root".to_owned());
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
        if self.panicked_jobs > 0
            || self.cancelled_jobs > 0
            || self.panicked_waits > 0
            || self.cancelled_waits > 0
        {
            let _ = writeln!(
                out,
                "  unwinds: {} panicked jobs, {} cancelled jobs, {} panicked waits, {} cancelled waits",
                self.panicked_jobs, self.cancelled_jobs, self.panicked_waits, self.cancelled_waits
            );
        }
        if self.clock_fallbacks > 0 {
            let _ = writeln!(
                out,
                "  {} pool traces used wall-clock timestamps",
                self.clock_fallbacks
            );
        }
        let _ = writeln!(
            out,
            "  unmatched: {} enqueue, {} start, {} end, {} park, {} join waits, {} scope edges; verified dependencies: {} ({} cross-pool, {} scope); cycles: {}",
            self.unmatched_enqueue,
            self.unmatched_start,
            self.unmatched_end,
            self.unmatched_park,
            self.unmatched_joins,
            self.unmatched_scopes,
            self.verified_dependencies,
            self.cross_pool_dependencies,
            self.scope_dependencies,
            self.dependency_cycles
        );
        if self.truncated_tail || self.lost_events || self.timing_incomplete {
            out.push_str(
                "  timing bounds limited by a loss marker, incomplete event, or truncated tail\n",
            );
        }
        if let Some(ns) = self.critical_path_ns {
            let status = self.critical_path_status.unwrap_or("normal");
            let _ = writeln!(
                out,
                "  longest observed dependency chain {ns} ns (includes waiting, status: {status})"
            );
        }
        if let Some(bounds) = &self.critical_path_bounds {
            let _ = writeln!(out, "  bounds: {bounds}");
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
        event_pool(kind, 1, 0, job, time)
    }

    fn event_pool(kind: &str, pool: u64, worker: u64, job: u64, time: u64) -> String {
        format!(
            r#"{{"kind":"{kind}","job_id":{job},"pid":8,"pool_id":{pool},"tid":{},"worker":{worker},"unix_ns":{time},"mono_ns":{time}}}"#,
            20 + worker + pool * 10
        )
    }

    fn job_lifecycle(pool: u64, worker: u64, job: u64, q: u64, s: u64, e: u64) -> Vec<String> {
        vec![
            event_pool("enqueue", pool, worker, job, q),
            event_pool("start", pool, worker, job, s),
            event_pool("end", pool, worker, job, e),
        ]
    }

    fn join_edge(
        pool: u64,
        waiter: u64,
        child_pool: Option<u64>,
        child: u64,
        start: u64,
        end: u64,
        status: Option<&str>,
    ) -> [String; 2] {
        let cp = child_pool.map_or(String::new(), |p| format!(r#","child_pool_id":{p}"#));
        let st = status.map_or(String::new(), |s| format!(r#","status":"{s}""#));
        [
            format!(
                r#"{{"kind":"join_wait","job_id":{waiter},"child_id":{child}{cp},"pid":8,"pool_id":{pool},"tid":20,"worker":0,"unix_ns":{start},"mono_ns":{start}}}"#
            ),
            format!(
                r#"{{"kind":"join_resume","job_id":{waiter},"child_id":{child}{cp}{st},"pid":8,"pool_id":{pool},"tid":20,"worker":0,"unix_ns":{end},"mono_ns":{end}}}"#
            ),
        ]
    }

    fn scope_spawn(pool: u64, spawner: u64, scope: u64, child: u64, time: u64) -> String {
        format!(
            r#"{{"kind":"scope_spawn","job_id":{spawner},"scope_id":{scope},"child_id":{child},"child_pool_id":{pool},"pid":8,"pool_id":{pool},"tid":20,"worker":0,"unix_ns":{time},"mono_ns":{time}}}"#
        )
    }

    fn scope_wait(
        pool: u64,
        waiter: u64,
        scope: u64,
        start: u64,
        end: u64,
        status: Option<&str>,
    ) -> [String; 2] {
        let st = status.map_or(String::new(), |s| format!(r#","status":"{s}""#));
        [
            format!(
                r#"{{"kind":"scope_wait","job_id":{waiter},"scope_id":{scope},"pid":8,"pool_id":{pool},"tid":20,"worker":0,"unix_ns":{start},"mono_ns":{start}}}"#
            ),
            format!(
                r#"{{"kind":"scope_resume","job_id":{waiter},"scope_id":{scope}{st},"pid":8,"pool_id":{pool},"tid":20,"worker":0,"unix_ns":{end},"mono_ns":{end}}}"#
            ),
        ]
    }

    fn folded_sum(folded: &str) -> u64 {
        folded
            .lines()
            .map(|line| line.rsplit_once(' ').unwrap().1.parse::<u64>().unwrap())
            .sum()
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
        assert!(
            summary
                .critical_path_bounds
                .as_deref()
                .unwrap()
                .contains("withheld")
        );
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
        assert_eq!(summary.critical_path_status, Some("normal"));
        assert_eq!(
            summary.folded_critical_path(),
            Some("pid-8;pool-1;job-1 3\npid-8;pool-1;job-1;job-2 6\n")
        );
        assert_eq!(folded_sum(summary.folded_critical_path().unwrap()), 9);
    }

    #[test]
    fn fork_join_diamond_converging_dag_selects_longest_branch_without_double_counting() {
        // Root 1 waits on scope {2, 3}. Both 2 and 3 join shared child 4.
        // Branch 3 runs longer (2..14 vs 2..7), so critical path follows 1 -> 3 -> 4.
        let mut lines = Vec::new();
        lines.extend(job_lifecycle(1, 0, 1, 0, 0, 15));
        lines.extend(job_lifecycle(1, 1, 2, 1, 2, 7));
        lines.extend(job_lifecycle(1, 2, 3, 1, 2, 14));
        lines.extend(job_lifecycle(1, 3, 4, 2, 4, 12));
        lines.push(scope_spawn(1, 1, 99, 2, 1));
        lines.push(scope_spawn(1, 1, 99, 3, 1));
        lines.extend(scope_wait(1, 1, 99, 2, 14, None));
        lines.extend(join_edge(1, 2, None, 4, 4, 7, None));
        lines.extend(join_edge(1, 3, None, 4, 4, 12, None));

        let summary = load_text(&lines.join("\n"));
        assert!(!summary.timing_incomplete);
        assert_eq!(summary.dependency_cycles, 0);
        assert_eq!(summary.verified_dependencies, 4);
        assert_eq!(summary.scope_dependencies, 2);
        assert_eq!(summary.critical_path_ns, Some(15));
        let folded = summary.folded_critical_path().unwrap();
        assert_eq!(folded_sum(folded), 15);
        assert!(folded.contains("pid-8;pool-1;job-1 3\n"), "{folded}");
        assert!(folded.contains("pid-8;pool-1;job-1;job-3 4\n"), "{folded}");
        assert!(
            folded.contains("pid-8;pool-1;job-1;job-3;job-4 8\n"),
            "{folded}"
        );
        assert!(!folded.contains("job-2"), "{folded}");
    }

    #[test]
    fn nested_steals_across_multiple_workers_reconcile() {
        let mut lines = Vec::new();
        lines.extend(job_lifecycle(1, 0, 1, 0, 0, 20));
        lines.extend(job_lifecycle(1, 1, 2, 1, 2, 18));
        lines.extend(job_lifecycle(1, 2, 3, 3, 5, 16));
        lines.push(event_pool("steal", 1, 1, 2, 2));
        lines.push(event_pool("steal", 1, 2, 3, 4));
        lines.extend(join_edge(1, 1, None, 2, 2, 18, None));
        lines.extend(join_edge(1, 2, None, 3, 5, 16, None));

        let summary = load_text(&lines.join("\n"));
        assert_eq!(summary.stolen_starts, 2);
        assert_eq!(summary.critical_path_ns, Some(20));
        let folded = summary.folded_critical_path().unwrap();
        assert_eq!(
            folded,
            "pid-8;pool-1;job-1 4\npid-8;pool-1;job-1;job-2 5\npid-8;pool-1;job-1;job-2;job-3 11\n"
        );
        assert_eq!(folded_sum(folded), 20);
    }

    #[test]
    fn scope_with_concurrent_children_picks_dominant_child_without_sibling_summing() {
        // Wait [2, 12] overlaps child 2 [2, 6] (4 ns), child 3 [2, 11] (9 ns),
        // and child 4 [0, 2] (0 ns overlap, finished before wait started).
        let mut lines = Vec::new();
        lines.extend(job_lifecycle(1, 0, 1, 0, 0, 14));
        lines.extend(job_lifecycle(1, 1, 2, 0, 2, 6));
        lines.extend(job_lifecycle(1, 2, 3, 0, 2, 11));
        lines.extend(job_lifecycle(1, 3, 4, 0, 0, 2));
        lines.push(scope_spawn(1, 1, 7, 2, 0));
        lines.push(scope_spawn(1, 1, 7, 3, 0));
        lines.push(scope_spawn(1, 1, 7, 4, 0));
        lines.extend(scope_wait(1, 1, 7, 2, 12, None));

        let summary = load_text(&lines.join("\n"));
        assert_eq!(summary.verified_dependencies, 3);
        assert_eq!(summary.scope_dependencies, 3);
        assert_eq!(summary.critical_path_ns, Some(14));
        let folded = summary.folded_critical_path().unwrap();
        assert_eq!(folded, "pid-8;pool-1;job-1 5\npid-8;pool-1;job-1;job-3 9\n");
        assert_eq!(folded_sum(folded), 14);
    }

    #[test]
    fn cross_pool_dependency_emits_pool_frame_and_reconciles() {
        let mut lines = Vec::new();
        lines.extend(job_lifecycle(1, 0, 1, 0, 1, 15));
        lines.extend(job_lifecycle(2, 0, 10, 2, 3, 13));
        lines.extend(job_lifecycle(2, 1, 11, 4, 5, 11));
        lines.extend(join_edge(1, 1, Some(2), 10, 2, 13, None));
        lines.extend(join_edge(2, 10, None, 11, 5, 11, None));

        let summary = load_text(&lines.join("\n"));
        assert_eq!(summary.verified_dependencies, 2);
        assert_eq!(summary.cross_pool_dependencies, 1);
        assert_eq!(summary.critical_path_ns, Some(14));
        let folded = summary.folded_critical_path().unwrap();
        assert_eq!(
            folded,
            "pid-8;pool-1;job-1 4\npid-8;pool-1;job-1;pool-2;job-10 4\npid-8;pool-1;job-1;pool-2;job-10;job-11 6\n"
        );
        assert_eq!(folded_sum(folded), 14);
    }

    #[test]
    fn panicked_and_cancelled_waits_mark_critical_path_status_and_bounds() {
        let mut lines = Vec::new();
        lines.extend(job_lifecycle(1, 0, 1, 0, 0, 10));
        lines.push(event_pool("enqueue", 1, 1, 2, 1));
        lines.push(event_pool("start", 1, 1, 2, 2));
        lines.push(
            r#"{"kind":"end","job_id":2,"pid":8,"pool_id":1,"tid":31,"worker":1,"status":"panicked","unix_ns":8,"mono_ns":8}"#
                .to_owned(),
        );
        lines.extend(join_edge(1, 1, None, 2, 2, 8, Some("panicked")));

        let summary = load_text(&lines.join("\n"));
        assert_eq!(summary.panicked_jobs, 1);
        assert_eq!(summary.panicked_waits, 1);
        assert_eq!(summary.critical_path_ns, Some(10));
        assert_eq!(summary.critical_path_status, Some("panicked"));
        assert!(
            summary
                .critical_path_bounds
                .as_deref()
                .unwrap()
                .contains("unwind bound")
        );

        let mut scope_lines = Vec::new();
        scope_lines.extend(job_lifecycle(1, 0, 1, 0, 0, 12));
        scope_lines.extend(job_lifecycle(1, 1, 2, 1, 2, 9));
        scope_lines.push(scope_spawn(1, 1, 5, 2, 1));
        scope_lines.extend(scope_wait(1, 1, 5, 2, 10, Some("cancelled")));
        let s = load_text(&scope_lines.join("\n"));
        assert_eq!(s.cancelled_waits, 1);
        assert_eq!(s.critical_path_status, Some("cancelled"));
        assert!(
            s.critical_path_bounds
                .as_deref()
                .unwrap()
                .contains("cancelled")
        );
        assert_eq!(folded_sum(s.folded_critical_path().unwrap()), 12);
    }

    #[test]
    fn missing_edges_orphan_scope_spawns_and_clock_fallbacks_suppress_critical_path() {
        // Missing scope_wait/scope_resume for registered scope_spawn.
        let mut lines = Vec::new();
        lines.extend(job_lifecycle(1, 0, 1, 0, 0, 10));
        lines.extend(job_lifecycle(1, 1, 2, 1, 2, 8));
        lines.push(scope_spawn(1, 1, 42, 2, 1));
        let orphan = load_text(&lines.join("\n"));
        assert!(orphan.unmatched_scopes > 0);
        assert!(orphan.folded_critical_path().is_none());

        // Wall-clock fallback across pools suppresses critical path.
        let mixed = [
            r#"{"kind":"enqueue","job_id":1,"pid":8,"pool_id":1,"tid":20,"worker":0,"unix_ns":1,"mono_ns":1}"#,
            r#"{"kind":"start","job_id":1,"pid":8,"pool_id":1,"tid":20,"worker":0,"unix_ns":2,"mono_ns":2}"#,
            r#"{"kind":"end","job_id":1,"pid":8,"pool_id":1,"tid":20,"worker":0,"unix_ns":10,"mono_ns":10}"#,
            r#"{"kind":"enqueue","job_id":2,"pid":8,"pool_id":2,"tid":30,"worker":0,"unix_ns":2}"#,
            r#"{"kind":"start","job_id":2,"pid":8,"pool_id":2,"tid":30,"worker":0,"unix_ns":3}"#,
            r#"{"kind":"end","job_id":2,"pid":8,"pool_id":2,"tid":30,"worker":0,"unix_ns":8}"#,
            r#"{"kind":"join_wait","job_id":1,"child_id":2,"child_pool_id":2,"pid":8,"pool_id":1,"tid":20,"worker":0,"unix_ns":3,"mono_ns":3}"#,
            r#"{"kind":"join_resume","job_id":1,"child_id":2,"child_pool_id":2,"pid":8,"pool_id":1,"tid":20,"worker":0,"unix_ns":8,"mono_ns":8}"#,
        ]
        .join("\n");
        let s = load_text(&mixed);
        assert!(s.clock_fallbacks > 0);
        assert!(s.folded_critical_path().is_none());
    }

    #[test]
    fn cyclic_dependency_graph_is_not_reported() {
        let mut summary = SchedulerSummary::default();
        let key = |job| JobKey {
            pid: 1,
            pool: 1,
            job,
        };
        let waiting = |child| Job {
            started: Some(0),
            ended: Some(1),
            waits: vec![Wait {
                kind: WaitKind::Join,
                children: vec![child],
                start: 0,
                end: 1,
                outcome: Outcome::Normal,
            }],
            ..Job::default()
        };
        summary.verified_dependencies = 2;
        summary.critical_path(&BTreeMap::from([
            (key(1), waiting(key(2))),
            (key(2), waiting(key(1))),
        ]));
        assert_eq!(summary.dependency_cycles, 1);
        assert!(summary.folded_critical_path().is_none());

        // 3-node cycle.
        let mut summary3 = SchedulerSummary {
            verified_dependencies: 3,
            ..SchedulerSummary::default()
        };
        summary3.critical_path(&BTreeMap::from([
            (key(1), waiting(key(2))),
            (key(2), waiting(key(3))),
            (key(3), waiting(key(1))),
        ]));
        assert_eq!(summary3.dependency_cycles, 1);
        assert!(summary3.folded_critical_path().is_none());
    }

    #[test]
    fn legacy_counts_and_truncated_tail_survive() {
        let summary = load_text("{\"kind\":\"enqueue\"}\n{\"kind\":");
        assert_eq!(summary.counts["enqueue"], 1);
        assert!(summary.truncated_tail);
        assert!(summary.folded_critical_path().is_none());
        assert!(
            summary
                .critical_path_bounds
                .as_deref()
                .unwrap()
                .contains("truncated")
        );
    }

    #[test]
    fn text_reports_unwind_scope_cross_pool_and_bounds() {
        let mut lines = Vec::new();
        lines.extend(job_lifecycle(1, 0, 1, 0, 0, 12));
        lines.extend(job_lifecycle(2, 0, 2, 1, 2, 10));
        lines.extend(join_edge(1, 1, Some(2), 2, 2, 10, Some("panicked")));
        let summary = load_text(&lines.join("\n"));
        let text = summary.text();
        assert!(text.contains("1 cross-pool"), "{text}");
        assert!(text.contains("1 panicked waits"), "{text}");
        assert!(text.contains("status: panicked"), "{text}");
        assert!(text.contains("bounds:"), "{text}");
    }
}
