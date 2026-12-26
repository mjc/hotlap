//! Optional [`tracing_subscriber::Layer`] integration for recording active `tracing` span
//! segments into a [`TaskStitchRecorder`](super::TaskStitchRecorder) stream.
//!
//! Because `tracing` spans can be entered during synchronous code or inside future `Drop`
//! implementations, emitted records represent **active span segments** on an OS thread rather
//! than exact Tokio task polls. Every nested OS-thread interval is split at child enter/exit
//! boundaries so each tick is attributed strictly to the innermost active span.
//!
//! Labels use static metadata only (`[span] <target>::<name>`). Span field values and dynamic
//! user strings are never recorded.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tracing::{Metadata, Subscriber, span};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::{LookupSpan, SpanRef};

struct SpanLabel(Arc<str>);

struct ActiveSpan {
    id: span::Id,
    label: Arc<str>,
    start_raw: u64,
    task_id: u64,
}

#[derive(Debug, PartialEq, Eq)]
struct EmittedSegment {
    label: Arc<str>,
    start_raw: u64,
    end_raw: u64,
    task_id: u64,
}

struct SpanStack {
    active: Vec<ActiveSpan>,
}

impl SpanStack {
    const fn new() -> Self {
        Self { active: Vec::new() }
    }

    fn enter(
        &mut self,
        id: &span::Id,
        label: Arc<str>,
        now: u64,
        task_id: u64,
    ) -> Option<EmittedSegment> {
        let parent_segment = self.active.last().and_then(|parent| {
            (now > parent.start_raw).then(|| EmittedSegment {
                label: Arc::clone(&parent.label),
                start_raw: parent.start_raw,
                end_raw: now,
                task_id: parent.task_id,
            })
        });
        self.active.push(ActiveSpan {
            id: id.clone(),
            label,
            start_raw: now,
            task_id,
        });
        parent_segment
    }

    fn exit(&mut self, id: &span::Id, now: u64) -> Option<EmittedSegment> {
        let pos = self.active.iter().rposition(|entry| entry.id == *id)?;
        let was_top = pos + 1 == self.active.len();
        let popped = self.active.remove(pos);
        if !was_top {
            // The exiting span was paused underneath a nested span; keep the
            // interval attributed to the innermost active span without overlap.
            return None;
        }
        if let Some(parent) = self.active.last_mut() {
            parent.start_raw = now;
        }
        (now > popped.start_raw).then_some(EmittedSegment {
            label: popped.label,
            start_raw: popped.start_raw,
            end_raw: now,
            task_id: popped.task_id,
        })
    }
}

static NEXT_LAYER_ID: AtomicU64 = AtomicU64::new(1);

fn next_layer_id() -> u64 {
    NEXT_LAYER_ID.fetch_add(1, Ordering::Relaxed)
}

thread_local! {
    static ACTIVE_SPANS: RefCell<HashMap<u64, SpanStack>> = RefCell::new(HashMap::new());
}

fn static_span_label(meta: &Metadata<'_>) -> Arc<str> {
    Arc::from(format!("[span] {}::{}", meta.target(), meta.name()))
}

fn resolve_label<S>(span: &SpanRef<'_, S>) -> Arc<str>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    let cached = span
        .extensions()
        .get::<SpanLabel>()
        .map(|entry| Arc::clone(&entry.0));
    if let Some(label) = cached {
        return label;
    }
    let mut extensions = span.extensions_mut();
    if let Some(entry) = extensions.get_mut::<SpanLabel>() {
        return Arc::clone(&entry.0);
    }
    let label = static_span_label(span.metadata());
    extensions.insert(SpanLabel(Arc::clone(&label)));
    label
}

/// A [`tracing_subscriber::Layer`] that emits non-overlapping active `tracing` span segments into
/// a Hot Lap stitch log.
///
/// Because `tracing` spans can also be entered during synchronous code or future `Drop`, emitted
/// records reflect active span segments on the OS thread rather than exact Tokio task polls.
///
/// Labels are formatted once on span creation from static metadata only
/// (`[span] <target>::<name>`) and cached in span extensions so enter and exit hooks perform no
/// string formatting in steady state. Field values are never recorded.
///
/// Layers created via [`layer_from_env`] own the underlying
/// [`TaskStitchRecorder`](super::TaskStitchRecorder) through an [`Arc`] and flush it when the last
/// clone of the layer drops. Layers created via [`layer`] borrow a lightweight sink handle and do
/// not flush on drop.
#[derive(Clone)]
pub struct HotlapTracingLayer {
    layer_id: u64,
    sink: super::SpanSink,
    owner: Option<Arc<super::TaskStitchRecorder>>,
}

impl HotlapTracingLayer {
    /// Flushes the owned [`TaskStitchRecorder`](super::TaskStitchRecorder) when this layer was
    /// created by [`layer_from_env`].
    ///
    /// Layers created by [`layer`] do not own the recorder, so this method returns `Ok(())`; call
    /// [`TaskStitchRecorder::flush`](super::TaskStitchRecorder::flush) on the recorder directly.
    ///
    /// # Errors
    ///
    /// Returns an [`io::Error`] if flushing the owned recorder fails.
    pub fn flush(&self) -> io::Result<()> {
        match &self.owner {
            Some(recorder) => recorder.flush(),
            None => Ok(()),
        }
    }
}

/// Builds a [`HotlapTracingLayer`] writing active span segments to `recorder`.
///
/// The returned layer holds a cloned sink handle that does not flush on drop; call
/// [`TaskStitchRecorder::flush`](super::TaskStitchRecorder::flush) during shutdown.
#[must_use]
pub fn layer(recorder: &super::TaskStitchRecorder) -> HotlapTracingLayer {
    HotlapTracingLayer {
        layer_id: next_layer_id(),
        sink: recorder.span_sink(),
        owner: None,
    }
}

/// Builds a [`HotlapTracingLayer`] from `HOTLAP_STITCH_LOG` (and optional `HOTLAP_STITCH_MODE`),
/// returning `Ok(None)` when `HOTLAP_STITCH_LOG` is unset or empty.
///
/// The returned layer owns the created [`TaskStitchRecorder`](super::TaskStitchRecorder) via
/// [`Arc`] and flushes it when the last clone drops. Call [`HotlapTracingLayer::flush`]
/// explicitly during shutdown when installed into a global subscriber that never drops.
///
/// # Errors
///
/// Returns an [`io::Error`] if creating or initializing the stitch log fails.
pub fn layer_from_env() -> io::Result<Option<HotlapTracingLayer>> {
    let Some(recorder) = super::TaskStitchRecorder::from_env()? else {
        return Ok(None);
    };
    let sink = recorder.span_sink();
    Ok(Some(HotlapTracingLayer {
        layer_id: next_layer_id(),
        sink,
        owner: Some(Arc::new(recorder)),
    }))
}

impl<S> Layer<S> for HotlapTracingLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, _attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id) {
            let mut extensions = span.extensions_mut();
            if extensions.get_mut::<SpanLabel>().is_none() {
                let label = static_span_label(span.metadata());
                extensions.insert(SpanLabel(label));
            }
        }
    }

    fn on_enter(&self, id: &span::Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else {
            return;
        };
        let label = resolve_label(&span);
        let task_id = super::current_task_id();
        let now = self.sink.now_raw_ticks();
        let parent_segment = ACTIVE_SPANS.with(|cell| {
            cell.borrow_mut()
                .entry(self.layer_id)
                .or_insert_with(SpanStack::new)
                .enter(id, label, now, task_id)
        });
        if let Some(seg) = parent_segment {
            self.sink
                .record_raw_interval(&seg.label, seg.start_raw, seg.end_raw, seg.task_id);
        }
    }

    fn on_exit(&self, id: &span::Id, _ctx: Context<'_, S>) {
        let now = self.sink.now_raw_ticks();
        let emitted =
            ACTIVE_SPANS.with(|cell| cell.borrow_mut().get_mut(&self.layer_id)?.exit(id, now));
        if let Some(seg) = emitted {
            self.sink
                .record_raw_interval(&seg.label, seg.start_raw, seg.end_raw, seg.task_id);
        }
    }

    fn on_close(&self, id: span::Id, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(&id) {
            let _ = span.extensions_mut().remove::<SpanLabel>();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tracing_subscriber::layer::SubscriberExt as _;

    fn bytes_contain(haystack: &[u8], needle: &str) -> bool {
        haystack
            .windows(needle.len())
            .any(|w| w == needle.as_bytes())
    }

    fn unique_temp_dir(label: &str) -> PathBuf {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "hotlap-tracing-{label}-{}-{seq}",
            std::process::id()
        ))
    }

    fn span_id(raw: u64) -> span::Id {
        span::Id::from_u64(raw)
    }

    fn seg(label: &str, start_raw: u64, end_raw: u64, task_id: u64) -> EmittedSegment {
        EmittedSegment {
            label: Arc::from(label),
            start_raw,
            end_raw,
            task_id,
        }
    }

    #[test]
    fn single_span_emits_interval_and_skips_zero_duration() {
        let mut stack = SpanStack::new();
        let s1 = span_id(1);
        assert_eq!(stack.enter(&s1, Arc::from("work"), 10, 7), None);
        assert_eq!(stack.exit(&s1, 40), Some(seg("work", 10, 40, 7)));

        let s2 = span_id(2);
        assert_eq!(stack.enter(&s2, Arc::from("zero"), 50, 7), None);
        assert_eq!(stack.exit(&s2, 50), None);
        assert_eq!(stack.active.len(), 0);
    }

    #[test]
    fn nested_spans_emit_non_overlapping_split_segments() {
        let mut stack = SpanStack::new();
        let parent = span_id(1);
        let child = span_id(2);
        let mut emitted = Vec::new();

        if let Some(s) = stack.enter(&parent, Arc::from("parent"), 10, 1) {
            emitted.push(s);
        }
        if let Some(s) = stack.enter(&child, Arc::from("child"), 25, 2) {
            emitted.push(s);
        }
        if let Some(s) = stack.exit(&child, 40) {
            emitted.push(s);
        }
        if let Some(s) = stack.exit(&parent, 70) {
            emitted.push(s);
        }

        assert_eq!(
            emitted.as_slice(),
            &[
                seg("parent", 10, 25, 1),
                seg("child", 25, 40, 2),
                seg("parent", 40, 70, 1),
            ]
        );
        for pair in emitted.windows(2) {
            assert!(pair[0].end_raw <= pair[1].start_raw);
        }
    }

    #[test]
    fn out_of_order_exit_and_unknown_id_never_panic_or_overlap() {
        let mut stack = SpanStack::new();
        let a = span_id(1);
        let b = span_id(2);
        let c = span_id(3);
        let unknown = span_id(99);
        let mut emitted = Vec::new();

        assert_eq!(stack.exit(&unknown, 5), None);
        if let Some(s) = stack.enter(&a, Arc::from("a"), 10, 0) {
            emitted.push(s);
        }
        if let Some(s) = stack.enter(&b, Arc::from("b"), 20, 0) {
            emitted.push(s);
        }
        if let Some(s) = stack.enter(&c, Arc::from("c"), 30, 0) {
            emitted.push(s);
        }
        assert_eq!(stack.exit(&unknown, 35), None);
        // Exiting `b` underneath `c` removes it without overlapping `c`.
        assert_eq!(stack.exit(&b, 40), None);
        if let Some(s) = stack.exit(&c, 55) {
            emitted.push(s);
        }
        if let Some(s) = stack.exit(&a, 80) {
            emitted.push(s);
        }

        assert_eq!(
            emitted.as_slice(),
            &[
                seg("a", 10, 20, 0),
                seg("b", 20, 30, 0),
                seg("c", 30, 55, 0),
                seg("a", 55, 80, 0),
            ]
        );
        assert_eq!(stack.active.len(), 0);
    }

    #[test]
    fn layer_uses_static_metadata_only_and_never_leaks_field_values() {
        let dir = unique_temp_dir("static-label");
        let log_path = dir.join("stitch.hstl");
        let recorder = super::super::TaskStitchRecorder::to_path(&log_path).expect("recorder");
        let tracing_layer = layer(&recorder);
        tracing_layer.flush().expect("borrowed layer flush");

        let subscriber = tracing_subscriber::registry().with(tracing_layer);
        let expected_label = format!("[span] {}::secret_check_span", module_path!());
        let mut observed_label = None;

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!(
                "secret_check_span",
                user_id = "do_not_leak_user",
                token = "do_not_leak_token"
            );
            observed_label = span.metadata().map(static_span_label);
            let _entered = span.enter();
            std::thread::sleep(std::time::Duration::from_millis(1));
        });

        recorder.flush().expect("flush recorder");
        assert_eq!(
            observed_label.as_deref(),
            Some(expected_label.as_str()),
            "expected static target::name label"
        );

        let bytes = std::fs::read(&log_path).expect("read stitch log");
        for secret in ["do_not_leak_user", "do_not_leak_token"] {
            assert!(
                !bytes_contain(&bytes, secret),
                "dynamic field value leaked into stitch log: {secret}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nested_with_default_subscribers_isolate_span_stacks() {
        let dir = unique_temp_dir("nested-subscribers");
        let outer_log = dir.join("outer.hstl");
        let inner_log = dir.join("inner.hstl");
        let outer_recorder =
            super::super::TaskStitchRecorder::to_path(&outer_log).expect("outer recorder");
        let inner_recorder =
            super::super::TaskStitchRecorder::to_path(&inner_log).expect("inner recorder");
        let outer_layer = layer(&outer_recorder);
        let inner_layer = layer(&inner_recorder);
        let outer_cloned = outer_layer.clone();
        assert_eq!(outer_cloned.layer_id, outer_layer.layer_id);
        assert_ne!(outer_layer.layer_id, inner_layer.layer_id);

        let outer_subscriber = tracing_subscriber::registry().with(outer_layer);
        let inner_subscriber = tracing_subscriber::registry().with(inner_layer);
        let outer_label = format!("[span] {}::outer_span_only", module_path!());
        let inner_label = format!("[span] {}::inner_span_only", module_path!());
        let mut outer_id = None;
        let mut inner_id = None;

        tracing::subscriber::with_default(outer_subscriber, || {
            let outer_span = tracing::info_span!("outer_span_only");
            outer_id = outer_span.id();
            let _outer_entered = outer_span.enter();
            std::thread::sleep(std::time::Duration::from_millis(1));

            tracing::subscriber::with_default(inner_subscriber, || {
                let inner_span = tracing::info_span!("inner_span_only");
                inner_id = inner_span.id();
                let _inner_entered = inner_span.enter();
                std::thread::sleep(std::time::Duration::from_millis(1));
            });

            std::thread::sleep(std::time::Duration::from_millis(1));
        });

        assert!(outer_id.is_some());
        assert_eq!(
            outer_id, inner_id,
            "expected both registries to assign colliding span IDs"
        );

        outer_recorder.flush().expect("flush outer recorder");
        inner_recorder.flush().expect("flush inner recorder");

        let outer_bytes = std::fs::read(&outer_log).expect("read outer log");
        let inner_bytes = std::fs::read(&inner_log).expect("read inner log");
        assert!(
            bytes_contain(&outer_bytes, &outer_label),
            "outer recorder missing outer span"
        );
        assert!(
            !bytes_contain(&outer_bytes, &inner_label),
            "inner span leaked into outer recorder"
        );
        assert!(
            bytes_contain(&inner_bytes, &inner_label),
            "inner recorder missing inner span"
        );
        assert!(
            !bytes_contain(&inner_bytes, &outer_label),
            "outer span leaked into inner recorder"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_layers_on_same_registry_do_not_panic_and_record_to_both() {
        let dir = unique_temp_dir("dual-layer");
        let log_a = dir.join("a.hstl");
        let log_b = dir.join("b.hstl");
        let recorder_a = super::super::TaskStitchRecorder::to_path(&log_a).expect("recorder a");
        let recorder_b = super::super::TaskStitchRecorder::to_path(&log_b).expect("recorder b");
        let layer_a = layer(&recorder_a);
        let layer_b = layer(&recorder_b);
        assert_ne!(layer_a.layer_id, layer_b.layer_id);

        let subscriber = tracing_subscriber::registry().with(layer_a).with(layer_b);
        let label = format!("[span] {}::dual_layer_span", module_path!());

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("dual_layer_span");
            let _entered = span.enter();
            std::thread::sleep(std::time::Duration::from_millis(1));
        });

        recorder_a.flush().expect("flush recorder a");
        recorder_b.flush().expect("flush recorder b");

        let bytes_a = std::fs::read(&log_a).expect("read log a");
        let bytes_b = std::fs::read(&log_b).expect("read log b");
        assert!(
            bytes_contain(&bytes_a, &label),
            "first layer did not record dual_layer_span"
        );
        assert!(
            bytes_contain(&bytes_b, &label),
            "second layer did not record dual_layer_span"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
