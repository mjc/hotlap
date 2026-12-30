//! Cumulative counters for the calling Rayon worker.

use serde_json::{Map, Value};

/// Samples cumulative OS counters for the current worker thread.
///
/// `cpu_ns` comes from the per-thread CPU clock. On Linux, the first two
/// `/proc/thread-self/schedstat` fields are cumulative nanoseconds spent
/// running and waiting runnable, and the third field is the cumulative number
/// of timeslices. Counters are omitted when the platform or kernel does not
/// provide them.
pub(crate) fn sample() -> Value {
    let mut counters = Map::new();

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(cpu_ns) = thread_cpu_ns() {
        counters.insert("cpu_ns".to_owned(), Value::from(cpu_ns));
    }

    #[cfg(target_os = "linux")]
    if let Ok(contents) = std::fs::read_to_string("/proc/thread-self/schedstat")
        && let Some((runnable_delay_ns, timeslices)) = parse_schedstat(&contents)
    {
        counters.insert(
            "runnable_delay_ns".to_owned(),
            Value::from(runnable_delay_ns),
        );
        counters.insert("timeslices".to_owned(), Value::from(timeslices));
    }

    Value::Object(counters)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn thread_cpu_ns() -> Option<u64> {
    let time = rustix::time::clock_gettime(rustix::time::ClockId::ThreadCPUTime);
    u64::try_from(time.tv_sec)
        .ok()?
        .checked_mul(1_000_000_000)?
        .checked_add(u64::try_from(time.tv_nsec).ok()?)
}

#[cfg(target_os = "linux")]
fn parse_schedstat(contents: &str) -> Option<(u64, u64)> {
    let mut fields = contents.split_ascii_whitespace();
    let _running_ns = fields.next()?.parse::<u64>().ok()?;
    let runnable_delay_ns = fields.next()?.parse::<u64>().ok()?;
    let timeslices = fields.next()?.parse::<u64>().ok()?;
    if fields.next().is_some() {
        return None;
    }
    Some((runnable_delay_ns, timeslices))
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use super::parse_schedstat;

    #[cfg(target_os = "linux")]
    #[test]
    fn schedstat_preserves_kernel_nanoseconds_and_timeslices() {
        assert_eq!(
            parse_schedstat("123456789 987654321 42\n"),
            Some((987_654_321, 42))
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn schedstat_rejects_missing_invalid_or_extra_fields() {
        assert_eq!(parse_schedstat("1 2"), None);
        assert_eq!(parse_schedstat("1 nope 3"), None);
        assert_eq!(parse_schedstat("1 2 3 4"), None);
    }

    #[test]
    fn sample_is_an_object_and_only_contains_cumulative_counter_keys() {
        let sample = super::sample();
        let counters = sample.as_object().expect("sample is an object");
        assert!(
            counters
                .keys()
                .all(|key| matches!(key.as_str(), "cpu_ns" | "runnable_delay_ns" | "timeslices"))
        );
    }
}
