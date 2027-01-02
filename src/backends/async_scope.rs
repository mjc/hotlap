//! Machine-readable metadata describing the scope and capabilities of an async
//! instrumentation source.
//!
//! The types here are standalone: they do not depend on a collector being
//! compiled in. A backend reports what it observed, and this module turns that
//! into a stable JSON shape plus human-readable warnings about what the capture
//! cannot attribute.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

/// How async work was instrumented.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AsyncInstrumentationKind {
    InstrumentedFutures,
    RayonJobs,
    RayonScheduler,
    TracingSpans,
    RuntimeMetrics,
    RuntimeHooks,
    TokioConsole,
    OsThreads,
    None,
}

impl AsyncInstrumentationKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RayonScheduler => "rayon_scheduler",
            Self::RayonJobs => "rayon_jobs",
            Self::InstrumentedFutures => "instrumented_futures",
            Self::TracingSpans => "tracing_spans",
            Self::RuntimeMetrics => "runtime_metrics",
            Self::RuntimeHooks => "runtime_hooks",
            Self::TokioConsole => "tokio_console",
            Self::OsThreads => "os_threads",
            Self::None => "none",
        }
    }
}

/// Which async work the instrumentation actually covers.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AsyncCoverageKind {
    SelectedFutures,
    SelectedJobs,
    SchedulerEvents,
    EnabledSpans,
    RuntimeWide,
    OsThreadsOnly,
    None,
}

impl AsyncCoverageKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SchedulerEvents => "scheduler_events",
            Self::SelectedJobs => "selected_jobs",
            Self::SelectedFutures => "selected_futures",
            Self::EnabledSpans => "enabled_spans",
            Self::RuntimeWide => "runtime_wide",
            Self::OsThreadsOnly => "os_threads_only",
            Self::None => "none",
        }
    }
}

/// Independent capability switches for an async instrumentation source.
// Capability sets are inherently a bundle of independent booleans.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct AsyncCapabilityFlags {
    pub runtime_metrics: bool,
    pub poll_intervals: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub job_intervals: bool,
    pub os_thread_attribution: bool,
    pub runtime_wide_task_observation: bool,
    pub scheduling_delay: bool,
    pub wake_attribution: bool,
}

/// Evidence available from an `HSTL` capture, used to select its scope.
// One flag per independently detectable evidence source.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct HstlEvidence {
    pub has_runtime_metrics: bool,
    pub has_poll_intervals: bool,
    pub has_os_threads: bool,
    pub has_runtime_hooks: bool,
    pub has_tracing_spans: bool,
}

/// Stable, serializable description of an async instrumentation scope.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AsyncInstrumentationInfo {
    pub runtime: String,
    pub instrumentation: AsyncInstrumentationKind,
    pub coverage: AsyncCoverageKind,
    pub tokio_unstable: bool,
    pub capabilities: AsyncCapabilityFlags,
}

impl AsyncInstrumentationInfo {
    /// Selects the strongest scope supported by the evidence in an `HSTL`
    /// capture.
    ///
    /// Precedence: runtime hooks, poll intervals with tracing spans, poll
    /// intervals, runtime metrics, then OS threads only.
    #[must_use]
    pub fn for_hstl(evidence: HstlEvidence) -> Self {
        let (instrumentation, coverage, tokio_unstable, runtime_wide_task_observation) =
            if evidence.has_runtime_hooks {
                (
                    AsyncInstrumentationKind::RuntimeHooks,
                    AsyncCoverageKind::RuntimeWide,
                    true,
                    true,
                )
            } else if evidence.has_poll_intervals && evidence.has_tracing_spans {
                (
                    AsyncInstrumentationKind::TracingSpans,
                    AsyncCoverageKind::EnabledSpans,
                    false,
                    false,
                )
            } else if evidence.has_poll_intervals {
                (
                    AsyncInstrumentationKind::InstrumentedFutures,
                    AsyncCoverageKind::SelectedFutures,
                    false,
                    false,
                )
            } else if evidence.has_runtime_metrics {
                (
                    AsyncInstrumentationKind::RuntimeMetrics,
                    AsyncCoverageKind::RuntimeWide,
                    false,
                    false,
                )
            } else if evidence.has_os_threads {
                (
                    AsyncInstrumentationKind::OsThreads,
                    AsyncCoverageKind::OsThreadsOnly,
                    false,
                    false,
                )
            } else {
                (
                    AsyncInstrumentationKind::None,
                    AsyncCoverageKind::None,
                    false,
                    false,
                )
            };

        Self {
            runtime: "tokio".to_owned(),
            instrumentation,
            coverage,
            tokio_unstable,
            capabilities: AsyncCapabilityFlags {
                job_intervals: false,
                runtime_metrics: evidence.has_runtime_metrics,
                poll_intervals: evidence.has_poll_intervals,
                os_thread_attribution: evidence.has_os_threads,
                runtime_wide_task_observation,
                scheduling_delay: false,
                wake_attribution: false,
            },
        }
    }

    pub(super) fn include_rayon(&mut self, jobs: bool, mixed: bool) {
        if mixed { "mixed" } else { "rayon" }.clone_into(&mut self.runtime);
        self.coverage = AsyncCoverageKind::SelectedJobs;
        self.capabilities.job_intervals = jobs;
        self.capabilities.poll_intervals &= mixed;
        self.capabilities.runtime_wide_task_observation = false;
        if jobs {
            self.instrumentation = AsyncInstrumentationKind::RayonJobs;
        }
    }

    /// Describes a `tokio-console` source.
    #[must_use]
    pub fn for_tokio_console(has_os_threads: bool) -> Self {
        Self {
            runtime: "tokio".to_owned(),
            instrumentation: AsyncInstrumentationKind::TokioConsole,
            coverage: AsyncCoverageKind::RuntimeWide,
            tokio_unstable: true,
            capabilities: AsyncCapabilityFlags {
                job_intervals: false,
                runtime_metrics: false,
                poll_intervals: false,
                os_thread_attribution: has_os_threads,
                runtime_wide_task_observation: true,
                scheduling_delay: true,
                wake_attribution: true,
            },
        }
    }

    /// Describes a source that only attributes work to OS threads.
    #[must_use]
    pub fn for_os_threads(runtime: &str) -> Self {
        Self {
            runtime: runtime.to_owned(),
            instrumentation: AsyncInstrumentationKind::OsThreads,
            coverage: AsyncCoverageKind::OsThreadsOnly,
            tokio_unstable: false,
            capabilities: AsyncCapabilityFlags {
                job_intervals: false,
                runtime_metrics: false,
                poll_intervals: false,
                os_thread_attribution: true,
                runtime_wide_task_observation: false,
                scheduling_delay: false,
                wake_attribution: false,
            },
        }
    }

    /// Renders the scope and capability flags as plain text.
    #[must_use]
    pub fn render_text(&self) -> String {
        let mut out = String::new();
        let runtime = self.runtime.as_str();
        let instrumentation = self.instrumentation.as_str();
        let coverage = self.coverage.as_str();
        let capabilities = self.capabilities;
        let _ = writeln!(out, "runtime: {runtime}");
        let _ = writeln!(out, "instrumentation: {instrumentation}");
        let _ = writeln!(out, "coverage: {coverage}");
        if runtime != "rayon" {
            let _ = writeln!(out, "tokio unstable: {}", yes_no(self.tokio_unstable));
        }
        let _ = writeln!(
            out,
            "runtime metrics: {}",
            yes_no(capabilities.runtime_metrics)
        );
        if runtime != "rayon" {
            let _ = writeln!(
                out,
                "poll intervals: {}",
                yes_no(capabilities.poll_intervals)
            );
        }
        if self.coverage == AsyncCoverageKind::SelectedJobs {
            let _ = writeln!(out, "job intervals: {}", yes_no(capabilities.job_intervals));
        }
        let _ = writeln!(
            out,
            "os thread attribution: {}",
            yes_no(capabilities.os_thread_attribution)
        );
        let _ = writeln!(
            out,
            "runtime-wide task observation: {}",
            yes_no(capabilities.runtime_wide_task_observation)
        );
        let _ = writeln!(
            out,
            "scheduling delay: {}",
            yes_no(capabilities.scheduling_delay)
        );
        let _ = writeln!(
            out,
            "wake attribution: {}",
            yes_no(capabilities.wake_attribution)
        );
        out
    }

    /// Lists the attribution limits of this source.
    ///
    /// `truncated_tail` reports whether buffered events may have been lost at
    /// the end of the capture.
    #[must_use]
    pub fn coverage_warnings(&self, truncated_tail: bool) -> Vec<String> {
        let mut warnings = Vec::new();
        if truncated_tail {
            warnings.push(
                "capture tail was truncated; call flush() on shutdown to drain buffered events"
                    .to_owned(),
            );
        }
        match self.coverage {
            AsyncCoverageKind::SchedulerEvents => {
                warnings.push("Experimental scheduler counts cover observed rayon-core events. Worker indices are local to their pool.".to_owned());
            }
            AsyncCoverageKind::SelectedJobs => {
                warnings.push("Rayon covers only instrumented jobs. Busy time includes waits inside those jobs. Queue depth counts pending external submissions through the wrapper. Only the optional scheduler trace observes parks and steals.".to_owned());
                if self.runtime == "mixed" {
                    warnings.push(
                        "Tokio polls and Rayon jobs share one timeline. See the parallelism report for measured overlap when available."
                            .to_owned(),
                    );
                }
            }
            AsyncCoverageKind::SelectedFutures => warnings.push(
                "only instrumented futures are recorded; third-party spawns are unattributed"
                    .to_owned(),
            ),
            AsyncCoverageKind::EnabledSpans => warnings.push(
                "tracing spans may include synchronous or drop-time enters, not exact task polls"
                    .to_owned(),
            ),
            AsyncCoverageKind::RuntimeWide
            | AsyncCoverageKind::OsThreadsOnly
            | AsyncCoverageKind::None => {}
        }
        if !self.capabilities.runtime_metrics {
            warnings.push("runtime-wide worker and queue metrics are unavailable".to_owned());
        }
        if !self.capabilities.runtime_wide_task_observation {
            warnings.push("third-party spawned tasks are not automatically observed".to_owned());
        }
        warnings
    }
}

const fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_exact_schema_field_names() {
        let info = AsyncInstrumentationInfo::for_hstl(HstlEvidence {
            has_runtime_metrics: true,
            has_poll_intervals: true,
            has_os_threads: true,
            has_runtime_hooks: false,
            has_tracing_spans: false,
        });

        let value = serde_json::to_value(info).expect("serialize info");
        let expected = serde_json::json!({
            "runtime": "tokio",
            "instrumentation": "instrumented_futures",
            "coverage": "selected_futures",
            "tokio_unstable": false,
            "capabilities": {
                "runtime_metrics": true,
                "poll_intervals": true,
                "os_thread_attribution": true,
                "runtime_wide_task_observation": false,
                "scheduling_delay": false,
                "wake_attribution": false
            }
        });

        assert_eq!(value, expected);
    }

    #[test]
    fn deserializes_exact_schema() {
        let raw = r#"{
            "runtime": "tokio",
            "instrumentation": "instrumented_futures",
            "coverage": "selected_futures",
            "tokio_unstable": false,
            "capabilities": {
                "runtime_metrics": true,
                "poll_intervals": true,
                "os_thread_attribution": true,
                "runtime_wide_task_observation": false,
                "scheduling_delay": false,
                "wake_attribution": false
            }
        }"#;

        let info: AsyncInstrumentationInfo = serde_json::from_str(raw).expect("deserialize info");
        assert_eq!(info.runtime, "tokio");
        assert_eq!(
            info.instrumentation,
            AsyncInstrumentationKind::InstrumentedFutures
        );
        assert_eq!(info.coverage, AsyncCoverageKind::SelectedFutures);
        assert!(!info.tokio_unstable);
        assert_eq!(
            info.capabilities,
            AsyncCapabilityFlags {
                job_intervals: false,
                runtime_metrics: true,
                poll_intervals: true,
                os_thread_attribution: true,
                runtime_wide_task_observation: false,
                scheduling_delay: false,
                wake_attribution: false,
            }
        );
    }

    #[test]
    fn json_roundtrips() {
        let info = AsyncInstrumentationInfo::for_tokio_console(true);
        let encoded = serde_json::to_string(&info).expect("serialize info");
        let decoded: AsyncInstrumentationInfo =
            serde_json::from_str(&encoded).expect("deserialize info");
        assert_eq!(decoded, info);
    }

    #[test]
    fn enum_as_str_matches_serde_names() {
        let instrumentation = [
            (
                AsyncInstrumentationKind::InstrumentedFutures,
                "instrumented_futures",
            ),
            (AsyncInstrumentationKind::TracingSpans, "tracing_spans"),
            (AsyncInstrumentationKind::RuntimeMetrics, "runtime_metrics"),
            (AsyncInstrumentationKind::RuntimeHooks, "runtime_hooks"),
            (AsyncInstrumentationKind::TokioConsole, "tokio_console"),
            (AsyncInstrumentationKind::OsThreads, "os_threads"),
            (AsyncInstrumentationKind::None, "none"),
        ];
        for (kind, name) in instrumentation {
            assert_eq!(kind.as_str(), name);
            assert_eq!(
                serde_json::to_value(kind).expect("serialize kind"),
                serde_json::Value::String(name.to_owned())
            );
        }

        let coverage = [
            (AsyncCoverageKind::SelectedFutures, "selected_futures"),
            (AsyncCoverageKind::EnabledSpans, "enabled_spans"),
            (AsyncCoverageKind::RuntimeWide, "runtime_wide"),
            (AsyncCoverageKind::OsThreadsOnly, "os_threads_only"),
            (AsyncCoverageKind::None, "none"),
        ];
        for (kind, name) in coverage {
            assert_eq!(kind.as_str(), name);
            assert_eq!(
                serde_json::to_value(kind).expect("serialize kind"),
                serde_json::Value::String(name.to_owned())
            );
        }
    }

    #[test]
    fn for_hstl_prefers_runtime_hooks() {
        let info = AsyncInstrumentationInfo::for_hstl(HstlEvidence {
            has_runtime_metrics: true,
            has_poll_intervals: true,
            has_os_threads: true,
            has_runtime_hooks: true,
            has_tracing_spans: true,
        });

        assert_eq!(info.runtime, "tokio");
        assert_eq!(info.instrumentation, AsyncInstrumentationKind::RuntimeHooks);
        assert_eq!(info.coverage, AsyncCoverageKind::RuntimeWide);
        assert!(info.tokio_unstable);
        assert!(info.capabilities.runtime_metrics);
        assert!(info.capabilities.poll_intervals);
        assert!(info.capabilities.os_thread_attribution);
        assert!(info.capabilities.runtime_wide_task_observation);
        assert!(!info.capabilities.scheduling_delay);
        assert!(!info.capabilities.wake_attribution);
    }

    #[test]
    fn for_hstl_prefers_poll_intervals_with_tracing_spans() {
        let info = AsyncInstrumentationInfo::for_hstl(HstlEvidence {
            has_runtime_metrics: true,
            has_poll_intervals: true,
            has_os_threads: false,
            has_runtime_hooks: false,
            has_tracing_spans: true,
        });

        assert_eq!(info.instrumentation, AsyncInstrumentationKind::TracingSpans);
        assert_eq!(info.coverage, AsyncCoverageKind::EnabledSpans);
        assert!(!info.tokio_unstable);
        assert!(info.capabilities.runtime_metrics);
        assert!(info.capabilities.poll_intervals);
        assert!(!info.capabilities.os_thread_attribution);
        assert!(!info.capabilities.runtime_wide_task_observation);
    }

    #[test]
    fn for_hstl_prefers_poll_intervals_without_tracing_spans() {
        let info = AsyncInstrumentationInfo::for_hstl(HstlEvidence {
            has_runtime_metrics: true,
            has_poll_intervals: true,
            has_os_threads: false,
            has_runtime_hooks: false,
            has_tracing_spans: false,
        });

        assert_eq!(
            info.instrumentation,
            AsyncInstrumentationKind::InstrumentedFutures
        );
        assert_eq!(info.coverage, AsyncCoverageKind::SelectedFutures);
        assert!(!info.tokio_unstable);
        assert!(!info.capabilities.runtime_wide_task_observation);
    }

    #[test]
    fn for_hstl_falls_back_to_runtime_metrics() {
        let info = AsyncInstrumentationInfo::for_hstl(HstlEvidence {
            has_runtime_metrics: true,
            has_poll_intervals: false,
            has_os_threads: false,
            has_runtime_hooks: false,
            has_tracing_spans: false,
        });

        assert_eq!(
            info.instrumentation,
            AsyncInstrumentationKind::RuntimeMetrics
        );
        assert_eq!(info.coverage, AsyncCoverageKind::RuntimeWide);
        assert!(!info.tokio_unstable);
        assert!(info.capabilities.runtime_metrics);
        assert!(!info.capabilities.poll_intervals);
        assert!(!info.capabilities.runtime_wide_task_observation);
    }

    #[test]
    fn for_hstl_falls_back_to_os_threads() {
        let info = AsyncInstrumentationInfo::for_hstl(HstlEvidence {
            has_runtime_metrics: false,
            has_poll_intervals: false,
            has_os_threads: true,
            has_runtime_hooks: false,
            has_tracing_spans: false,
        });

        assert_eq!(info.instrumentation, AsyncInstrumentationKind::OsThreads);
        assert_eq!(info.coverage, AsyncCoverageKind::OsThreadsOnly);
        assert!(!info.tokio_unstable);
        assert!(info.capabilities.os_thread_attribution);
        assert!(!info.capabilities.runtime_metrics);
        assert!(!info.capabilities.poll_intervals);
        assert!(!info.capabilities.runtime_wide_task_observation);
        assert!(!info.capabilities.scheduling_delay);
        assert!(!info.capabilities.wake_attribution);
    }

    #[test]
    fn for_hstl_with_no_evidence_reports_none() {
        let info = AsyncInstrumentationInfo::for_hstl(HstlEvidence {
            has_runtime_metrics: false,
            has_poll_intervals: false,
            has_os_threads: false,
            has_runtime_hooks: false,
            has_tracing_spans: false,
        });

        assert_eq!(info.instrumentation, AsyncInstrumentationKind::None);
        assert_eq!(info.coverage, AsyncCoverageKind::None);
        assert!(!info.tokio_unstable);
        assert!(!info.capabilities.os_thread_attribution);
        assert!(!info.capabilities.runtime_metrics);
        assert!(!info.capabilities.poll_intervals);
        assert!(!info.capabilities.runtime_wide_task_observation);
    }

    #[test]
    fn for_tokio_console_sets_console_capabilities() {
        let info = AsyncInstrumentationInfo::for_tokio_console(true);

        assert_eq!(info.runtime, "tokio");
        assert_eq!(info.instrumentation, AsyncInstrumentationKind::TokioConsole);
        assert_eq!(info.coverage, AsyncCoverageKind::RuntimeWide);
        assert!(info.tokio_unstable);
        assert!(!info.capabilities.runtime_metrics);
        assert!(!info.capabilities.poll_intervals);
        assert!(info.capabilities.os_thread_attribution);
        assert!(info.capabilities.runtime_wide_task_observation);
        assert!(info.capabilities.scheduling_delay);
        assert!(info.capabilities.wake_attribution);

        let without_threads = AsyncInstrumentationInfo::for_tokio_console(false);
        assert!(!without_threads.capabilities.os_thread_attribution);
    }

    #[test]
    fn for_os_threads_only_attributes_os_threads() {
        let info = AsyncInstrumentationInfo::for_os_threads("tokio");

        assert_eq!(info.runtime, "tokio");
        assert_eq!(info.instrumentation, AsyncInstrumentationKind::OsThreads);
        assert_eq!(info.coverage, AsyncCoverageKind::OsThreadsOnly);
        assert!(!info.tokio_unstable);
        assert!(info.capabilities.os_thread_attribution);
        assert!(!info.capabilities.runtime_metrics);
        assert!(!info.capabilities.poll_intervals);
        assert!(!info.capabilities.runtime_wide_task_observation);
        assert!(!info.capabilities.scheduling_delay);
        assert!(!info.capabilities.wake_attribution);

        let custom = AsyncInstrumentationInfo::for_os_threads("custom");
        assert_eq!(custom.runtime, "custom");
    }

    #[test]
    fn render_text_lists_scope_and_capabilities() {
        let text = AsyncInstrumentationInfo::for_tokio_console(false).render_text();

        assert!(text.contains("runtime: tokio\n"));
        assert!(text.contains("instrumentation: tokio_console\n"));
        assert!(text.contains("coverage: runtime_wide\n"));
        assert!(text.contains("tokio unstable: yes\n"));
        assert!(text.contains("runtime metrics: no\n"));
        assert!(text.contains("poll intervals: no\n"));
        assert!(text.contains("os thread attribution: no\n"));
        assert!(text.contains("runtime-wide task observation: yes\n"));
        assert!(text.contains("scheduling delay: yes\n"));
        assert!(text.contains("wake attribution: yes\n"));
    }

    #[test]
    fn coverage_warnings_report_selected_futures_limits() {
        let info = AsyncInstrumentationInfo::for_hstl(HstlEvidence {
            has_runtime_metrics: false,
            has_poll_intervals: true,
            has_os_threads: false,
            has_runtime_hooks: false,
            has_tracing_spans: false,
        });

        let warnings = info.coverage_warnings(false);
        assert_eq!(warnings.len(), 3);
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("only instrumented futures"))
        );
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("runtime-wide worker"))
        );
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("third-party spawned tasks"))
        );
    }

    #[test]
    fn coverage_warnings_report_truncated_tail_first() {
        let info = AsyncInstrumentationInfo::for_tokio_console(true);

        let warnings = info.coverage_warnings(true);
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].contains("flush()"));
        assert!(warnings[1].contains("runtime-wide worker"));
    }

    #[test]
    fn coverage_warnings_report_enabled_spans() {
        let info = AsyncInstrumentationInfo::for_hstl(HstlEvidence {
            has_runtime_metrics: true,
            has_poll_intervals: true,
            has_os_threads: false,
            has_runtime_hooks: false,
            has_tracing_spans: true,
        });

        let warnings = info.coverage_warnings(false);
        assert_eq!(warnings.len(), 2);
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("tracing spans may include"))
        );
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("third-party spawned tasks"))
        );
    }

    #[test]
    fn coverage_warnings_are_empty_for_full_runtime_hooks() {
        let info = AsyncInstrumentationInfo::for_hstl(HstlEvidence {
            has_runtime_metrics: true,
            has_poll_intervals: true,
            has_os_threads: true,
            has_runtime_hooks: true,
            has_tracing_spans: false,
        });

        assert_eq!(info.coverage_warnings(false), [] as [String; 0]);
    }

    #[test]
    fn coverage_warnings_report_os_threads_only_limits() {
        let info = AsyncInstrumentationInfo::for_os_threads("tokio");

        let warnings = info.coverage_warnings(false);
        assert_eq!(warnings.len(), 2);
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("runtime-wide worker"))
        );
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("third-party spawned tasks"))
        );
    }
}
