//! Only the OS capture made during this dual run can supply worker waits.
//! Linux records switched-out waits. Darwin charges post-launch blocked time.
use crate::artifacts::ArtifactLayout;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Deserialize, Serialize, PartialEq)]
pub(super) struct Wait {
    pub(super) tid: u64,
    pub(super) blocked_ns: u64,
    pub(super) wake_delay_runnable_ns: Option<u64>,
    pub(super) running_ns: Option<u64>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Source {
    Darwin {
        total_blocked_ns: u64,
        threads: Vec<Wait>,
    },
    Linux {
        method: String,
        total_offcpu_ns: u64,
        thread_offcpu_ns: BTreeMap<String, u64>,
    },
}

#[derive(Deserialize)]
struct Summary {
    weight_unit: String,
    #[serde(flatten)]
    source: Source,
}

fn parse(data: &[u8]) -> Option<BTreeMap<u64, Wait>> {
    let summary: Summary = serde_json::from_slice(data).ok()?;
    if summary.weight_unit != "nanoseconds" {
        return None;
    }
    let (total, rows) = match summary.source {
        Source::Darwin {
            total_blocked_ns,
            threads,
        } => (total_blocked_ns, threads),
        Source::Linux {
            method,
            total_offcpu_ns,
            thread_offcpu_ns,
        } if method == "bpftrace" => (
            total_offcpu_ns,
            thread_offcpu_ns
                .into_iter()
                .map(|(tid, blocked_ns)| {
                    Some(Wait {
                        tid: tid.parse().ok()?,
                        blocked_ns,
                        wake_delay_runnable_ns: None,
                        running_ns: None,
                    })
                })
                .collect::<Option<_>>()?,
        ),
        Source::Linux { .. } => return None,
    };
    let mut result = BTreeMap::new();
    let mut sum = 0_u64;
    for row in rows {
        sum = sum.checked_add(row.blocked_ns)?;
        if result.insert(row.tid, row).is_some() {
            return None;
        }
    }
    (sum == total).then_some(result)
}

pub(super) fn by_tid(layout: &ArtifactLayout) -> BTreeMap<u64, Wait> {
    std::fs::read(layout.summary_json())
        .ok()
        .and_then(|b| parse(&b))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn darwin_charges_only_blocked_intervals() {
        let rows = parse(br#"{"weight_unit":"nanoseconds","total_blocked_ns":9,"threads":[{"tid":7,"raw_blocked_ns":99,"blocked_ns":9,"wake_delay_runnable_ns":2,"running_ns":5}]}"#).unwrap();
        assert_eq!(rows[&7].blocked_ns, 9);
        assert_eq!(rows[&7].wake_delay_runnable_ns, Some(2));
    }

    #[test]
    fn linux_requires_reconciled_per_thread_totals() {
        let json = r#"{"method":"bpftrace","weight_unit":"nanoseconds","total_offcpu_ns":8,"thread_offcpu_ns":{"7":3,"9":5}}"#;
        assert_eq!(parse(json.as_bytes()).unwrap()[&7].blocked_ns, 3);
        assert!(parse(json.replace(":8,", ":7,").as_bytes()).is_none());
        assert!(parse(json.replace("nanoseconds", "samples").as_bytes()).is_none());
    }
}
