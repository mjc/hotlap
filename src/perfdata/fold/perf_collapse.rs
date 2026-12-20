use std::io::{self, Write};

use crate::folded::{
    fix_partially_demangled_rust_symbol, raw_function_without_offset,
    tidy_inferno_perf_generic_into,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StackFilter {
    Keep,
    Skip,
}

/// Streaming `perf script` collapser matching `inferno-collapse-perf` line and
/// event-boundary semantics with explicit wrapping `u64` accumulation.
pub(super) struct PerfScriptCollapser<F> {
    emit: F,
    event_filter: Option<String>,
    in_event: bool,
    stack_filter: StackFilter,
    pname: String,
    period: Option<u64>,
    stack: Vec<String>,
    line_segments: Vec<String>,
    line_buf: Vec<u8>,
    scratch_func: String,
    scratch_module: String,
    scratch_stack: String,
}

impl<F> PerfScriptCollapser<F>
where
    F: FnMut(&str, u64),
{
    pub(super) fn new(event_filter: Option<&str>, emit: F) -> Self {
        Self {
            emit,
            event_filter: event_filter.map(str::to_owned),
            in_event: false,
            stack_filter: StackFilter::Keep,
            pname: String::new(),
            period: None,
            stack: Vec::new(),
            line_segments: Vec::new(),
            line_buf: Vec::new(),
            scratch_func: String::new(),
            scratch_module: String::new(),
            scratch_stack: String::new(),
        }
    }

    pub(super) fn finish(mut self) {
        if !self.line_buf.is_empty() {
            let line = std::mem::take(&mut self.line_buf);
            self.process_line_bytes(&line);
        }
        if !self.stack.is_empty() {
            self.after_event();
        }
    }

    fn process_line_bytes(&mut self, bytes: &[u8]) {
        let line = String::from_utf8_lossy(bytes);
        if line.starts_with('#') {
            return;
        }
        let line = line.trim_end();
        if line.is_empty() {
            self.after_event();
        } else if self.in_event {
            self.on_stack_line(line);
        } else {
            self.on_event_line(line);
            if !self.stack.is_empty() {
                self.after_event();
            }
        }
    }

    fn on_event_line(&mut self, line: &str) {
        self.in_event = true;
        let Some((comm, end)) = event_line_parts(line) else {
            self.in_event = false;
            return;
        };

        let mut by_colons = line[end..].splitn(3, ':').skip(1);
        if let Some(period_and_event) = by_colons.next() {
            let mut parts = period_and_event.rsplit(' ');
            let event = parts.next().expect("rsplit yields at least one element");
            let period = parts.next().and_then(|value| value.parse::<u64>().ok());

            if let Some(filter) = self.event_filter.as_deref() {
                if event != filter {
                    self.stack_filter = StackFilter::Skip;
                    return;
                }
            } else {
                self.event_filter = Some(event.to_owned());
            }
            self.period = period;
        }

        self.pname.clear();
        self.pname.reserve(comm.len());
        for ch in comm.chars() {
            self.pname.push(if ch == ' ' { '_' } else { ch });
        }

        if let Some(post_event) = by_colons.next() {
            let offset = post_event.find([':', ' ']).map_or(0, |index| index + 1);
            let post_event = post_event[offset..].trim();
            if !post_event.is_empty() {
                self.on_stack_line(post_event);
                self.in_event = false;
            }
        }
    }

    fn on_stack_line(&mut self, line: &str) {
        if self.stack_filter != StackFilter::Keep {
            return;
        }
        let Some((rawfunc, module)) = stack_line_parts(line) else {
            return;
        };

        let rawfunc = raw_function_without_offset(rawfunc);
        if rawfunc.starts_with('(') {
            return;
        }
        let fixed = fix_partially_demangled_rust_symbol(rawfunc);
        let is_java = self.pname.starts_with("java");

        self.line_segments.clear();
        for (index, segment) in fixed.split("->").enumerate() {
            let candidate = if segment == "[unknown]" {
                if module == "[unknown]" {
                    "[unknown]"
                } else {
                    let basename = module.rsplit('/').next().unwrap_or(module);
                    self.scratch_module.clear();
                    self.scratch_module.push('[');
                    self.scratch_module.push_str(basename);
                    self.scratch_module.push(']');
                    self.scratch_module.as_str()
                }
            } else {
                segment
            };

            tidy_inferno_perf_generic_into(&mut self.scratch_func, candidate);
            if is_java && self.scratch_func.starts_with('L') && self.scratch_func.contains('/') {
                self.scratch_func.remove(0);
            }
            if index > 0 && !self.scratch_func.contains("_[i]") {
                self.scratch_func.push_str("_[i]");
            }
            self.line_segments.push(self.scratch_func.clone());
        }

        for segment in self.line_segments.drain(..).rev() {
            self.stack.push(segment);
        }
    }

    fn after_event(&mut self) {
        self.in_event = false;
        self.stack_filter = StackFilter::Keep;
        let count = self.period.take().unwrap_or(1);
        if self.stack.is_empty() {
            return;
        }
        self.scratch_stack.clear();
        self.scratch_stack.push_str(&self.pname);
        for frame in self.stack.drain(..).rev() {
            self.scratch_stack.push(';');
            self.scratch_stack.push_str(&frame);
        }
        (self.emit)(&self.scratch_stack, count);
    }
}

impl<F> Write for PerfScriptCollapser<F>
where
    F: FnMut(&str, u64),
{
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut rest = buf;
        while let Some(newline) = memchr::memchr(b'\n', rest) {
            if self.line_buf.is_empty() {
                self.process_line_bytes(&rest[..=newline]);
            } else {
                self.line_buf.extend_from_slice(&rest[..=newline]);
                let line = std::mem::take(&mut self.line_buf);
                self.process_line_bytes(&line);
                self.line_buf = line;
                self.line_buf.clear();
            }
            rest = &rest[newline + 1..];
        }
        if !rest.is_empty() {
            self.line_buf.extend_from_slice(rest);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn event_line_parts(line: &str) -> Option<(&str, usize)> {
    // Match the first space-preceded word consisting solely of ASCII digits or '/'.
    let mut start = 0;
    for end in memchr::memchr_iter(b' ', line.as_bytes()) {
        if start != 0
            && end != start
            && line.as_bytes()[start..end]
                .iter()
                .all(|byte| byte.is_ascii_digit() || *byte == b'/')
        {
            return Some((line[..start - 1].trim(), end + 1));
        }
        start = end + 1;
    }
    None
}

fn stack_line_parts(line: &str) -> Option<(&str, &str)> {
    let mut parts = line.trim_start().splitn(2, ' ');
    let _pc = parts.next()?.trim_end();
    let mut rest = parts.next()?.rsplitn(2, ' ');
    let module = rest.next()?.strip_prefix('(')?.strip_suffix(')')?;
    let rawfunc = match rest.next()?.trim() {
        "" => " ",
        func => func,
    };
    Some((rawfunc, module))
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::PerfScriptCollapser;
    use crate::perfdata::fold::{FoldCounts, write_fold_counts};

    fn collapse_native(input: &[u8], event_filter: Option<&str>) -> String {
        let mut counts = FoldCounts::default();
        let mut collapser = PerfScriptCollapser::new(event_filter, |stack, count| {
            counts.add_stack(stack, count);
        });
        collapser.write_all(input).expect("write");
        collapser.finish();
        let mut out = Vec::new();
        write_fold_counts(counts, &mut out).expect("write counts");
        String::from_utf8(out).expect("utf-8")
    }

    fn collapse_inferno(input: &[u8], event_filter: Option<&str>) -> String {
        use inferno::collapse::Collapse as _;
        let mut options = inferno::collapse::perf::Options::default();
        options.nthreads = 1;
        options.event_filter = event_filter.map(str::to_owned);
        let mut out = Vec::new();
        inferno::collapse::perf::Folder::from(options)
            .collapse(std::io::Cursor::new(input), &mut out)
            .expect("inferno collapse");
        String::from_utf8(out).expect("utf-8")
    }

    #[test]
    fn matches_inferno_across_event_and_stack_grammar_edge_cases() {
        let cases: &[(&str, &[u8], Option<&str>)] = &[
            ("empty", b"", None),
            (
                "basic_callchain_with_inline_and_offsets",
                b"worker 12 1.000000: 7 cycles:\n\t1020 outer(int)->inner+0x1a (/bin/app)\n\t1010 main+0x4 (/bin/app)\n\n",
                None,
            ),
            (
                "comments_and_eof_without_trailing_newline",
                b"# header comment\nworker 12 1.000000: 3 cycles:\n# mid-event comment\n\t1010 leaf (/bin/app)",
                None,
            ),
            (
                "event_filter_locking_and_skipping",
                b"worker 12 1.0: 2 cycles:\n\t1010 a (/bin/app)\n\nworker 12 2.0: 5 instructions:\n\t1010 b (/bin/app)\n\nworker 12 3.0: 4 cycles:\n\t1010 a (/bin/app)\n\n",
                None,
            ),
            (
                "preset_event_filter",
                b"worker 12 1.0: 2 cycles:\n\t1010 a (/bin/app)\n\nworker 12 2.0: 5 instructions:\n\t1010 b (/bin/app)\n\n",
                Some("instructions"),
            ),
            (
                "java_tidy_and_prefix_variants",
                b"java 12 1.0: 1 cycles:\n\t1010 Ljava/lang/String;foo() (/jvm)\n\njava_app 12 1.0: 1 cycles:\n\t1010 Ljava/util/List (/jvm)\n\nmyjava 12 1.0: 1 cycles:\n\t1010 Ljava/util/List (/jvm)\n\n",
                None,
            ),
            (
                "numeric_comm_words_and_slash_and_combined_frame",
                b"work 123 task 12 1.0: 5 cycles:\n\t1010 a (/bin/app)\n\nwork / task 12 1.0: 5 cycles:\n\t1010 b (/bin/app)\n\nwork 123 tag: 12 1.0: 5 cycles:\n\t1010 c (/bin/app)\n\nwork 123\n\t1010 d (/bin/app)\n\n",
                None,
            ),
            (
                "combined_single_frame_event_line",
                b"worker 12 1.0: 3 cycles: 1010 leaf+0x8 (/bin/app)\nworker 12 2.0: 4 cycles: bad_post_event\n\t1010 orphan (/bin/app)\n\n",
                None,
            ),
            (
                "module_fallback_and_cookie_and_blank_func",
                b"worker 12 1.0: 1 cycles:\n\t1040 (cookie) (/bin/app)\n\t1030 [unknown] (/tmp/demo;other->inner(args).so)\n\t1020 [unknown] ([unknown])\n\t1010  (/bin/app)\n\n",
                None,
            ),
            (
                "non_utf8_and_interior_cr_and_missing_period",
                b"work\xff 12 1.0: cycles:\n\t1010 plain\rname (/bin/app)\n\n",
                None,
            ),
            (
                "pname_retained_after_event_and_zero_period",
                b"before 12 1.0: 0 cycles:\n\t1010 first (/bin/app)\n\n#skipped 12 2.0: 5 cycles:\n\t1010 second (/bin/app)\n\n",
                None,
            ),
            (
                "post_event_malformed_and_next_line_without_colon",
                b"worker 12 1.0: 9 cycles: malformed\nother 99\n\t1010 leaf (/bin/app)\n\n",
                None,
            ),
        ];

        for &(name, input, filter) in cases {
            let expected = collapse_inferno(input, filter);
            let actual = collapse_native(input, filter);
            assert_eq!(actual, expected, "case {name}");

            // Verify arbitrary streaming chunk boundaries produce identical output.
            let mut counts = FoldCounts::default();
            let mut collapser = PerfScriptCollapser::new(filter, |stack, count| {
                counts.add_stack(stack, count);
            });
            for chunk in input.chunks(3) {
                collapser.write_all(chunk).expect("chunk write");
            }
            collapser.finish();
            let mut streamed = Vec::new();
            write_fold_counts(counts, &mut streamed).expect("write streamed");
            assert_eq!(
                String::from_utf8(streamed).expect("utf-8"),
                expected,
                "streamed case {name}"
            );
        }
    }

    #[test]
    fn wraps_u64_period_accumulation_explicitly_in_all_profiles() {
        let input = format!(
            "worker 12 1.0: {} cycles:\n\t1010 leaf (/bin/app)\n\nworker 12 2.0: 1 cycles:\n\t1010 leaf (/bin/app)\n\n",
            u64::MAX
        );
        assert_eq!(collapse_native(input.as_bytes(), None), "worker;leaf 0\n");
    }
}
