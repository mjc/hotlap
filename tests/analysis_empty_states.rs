//! Empty text-mode analysis notices. JSON output stays `[]`; these helpers only
//! explain *why* a text listing is empty.

use hotlap::analysis::{
    empty_diff_notice, empty_search_notice, empty_syscalls_notice, empty_top_notice,
};

fn assert_single_line_notice(notice: &str) {
    assert!(
        notice.ends_with('\n'),
        "notice must end with a newline: {notice:?}"
    );
    assert_eq!(
        notice.matches('\n').count(),
        1,
        "notice must be one line: {notice:?}"
    );
}

#[test]
fn top_notice_distinguishes_no_entries_zero_limit_and_min_percent() {
    let no_entries = empty_top_notice(20, 0.0, 0);
    assert_eq!(no_entries, "No entries recorded in this profile.\n");
    assert_single_line_notice(&no_entries);

    let zero_limit = empty_top_notice(0, 0.0, 42);
    assert!(zero_limit.contains("--limit 0"), "{zero_limit}");
    assert!(zero_limit.contains("42 entries"), "{zero_limit}");
    assert!(zero_limit.contains("--limit N"), "{zero_limit}");
    assert_single_line_notice(&zero_limit);

    let filtered = empty_top_notice(20, 5.5, 42);
    assert!(filtered.contains("--min-percent 5.5"), "{filtered}");
    assert!(filtered.contains("--min-percent 0"), "{filtered}");
    assert!(filtered.contains("42 entries"), "{filtered}");
    assert_single_line_notice(&filtered);

    // No filter, a positive limit, and recorded entries: generic fallback.
    let fallback = empty_top_notice(20, 0.0, 42);
    assert!(fallback.starts_with("No entries shown"), "{fallback}");
    assert_single_line_notice(&fallback);
}

#[test]
fn search_notice_distinguishes_no_match_zero_limit_and_min_percent() {
    let no_match = empty_search_notice("read", 0, 20, 0.0);
    assert_eq!(no_match, "No symbols match 'read'.\n");
    assert_single_line_notice(&no_match);

    let zero_limit = empty_search_notice("read", 3, 0, 0.0);
    assert!(zero_limit.contains("--limit 0"), "{zero_limit}");
    assert!(zero_limit.contains("3 matches"), "{zero_limit}");
    assert_single_line_notice(&zero_limit);

    let filtered = empty_search_notice("read", 3, 20, 2.0);
    assert!(filtered.contains("--min-percent 2"), "{filtered}");
    assert!(filtered.contains("--min-percent 0"), "{filtered}");
    assert!(filtered.contains("3 matching symbols"), "{filtered}");
    assert_single_line_notice(&filtered);

    let fallback = empty_search_notice("read", 3, 20, 0.0);
    assert!(fallback.starts_with("No symbols shown"), "{fallback}");
    assert_single_line_notice(&fallback);
}

#[test]
fn search_notice_sanitizes_control_and_bidi_characters_in_pattern() {
    let pattern = "bad\u{1b}[31m\u{202e}name\u{2066}";
    let notice = empty_search_notice(pattern, 0, 20, 0.0);
    assert!(notice.contains("bad [31m name"), "{notice:?}");
    assert!(!notice.contains('\u{1b}'), "{notice:?}");
    assert!(!notice.contains('\u{202e}'), "{notice:?}");
    assert!(!notice.contains('\u{2066}'), "{notice:?}");
    assert_single_line_notice(&notice);
}

#[test]
fn syscalls_notice_distinguishes_no_frames_zero_limit_and_min_percent() {
    let no_frames = empty_syscalls_notice(0, 20, 0.0);
    assert_eq!(
        no_frames,
        "No recognized syscall frames were found in this profile.\n"
    );
    assert_single_line_notice(&no_frames);

    let zero_limit = empty_syscalls_notice(500, 0, 0.0);
    assert!(zero_limit.contains("--limit 0"), "{zero_limit}");
    assert!(
        zero_limit.contains("500 weighted syscall samples"),
        "{zero_limit}"
    );
    assert_single_line_notice(&zero_limit);

    let filtered = empty_syscalls_notice(500, 20, 1.25);
    assert!(filtered.contains("--min-percent 1.25"), "{filtered}");
    assert!(filtered.contains("--min-percent 0"), "{filtered}");
    assert_single_line_notice(&filtered);

    let fallback = empty_syscalls_notice(500, 20, 0.0);
    assert!(fallback.starts_with("No syscalls shown"), "{fallback}");
    assert_single_line_notice(&fallback);
}

#[test]
fn diff_notice_distinguishes_identical_zero_limit_and_min_percent() {
    let identical = empty_diff_notice(20, 0.0, true);
    assert_eq!(
        identical,
        "No differences: the two profiles are identical.\n"
    );
    assert_single_line_notice(&identical);

    let zero_limit = empty_diff_notice(0, 0.0, false);
    assert!(zero_limit.contains("--limit 0"), "{zero_limit}");
    assert!(zero_limit.contains("--limit N"), "{zero_limit}");
    assert_single_line_notice(&zero_limit);

    let filtered = empty_diff_notice(20, 3.0, false);
    assert!(filtered.contains("--min-percent 3"), "{filtered}");
    assert!(filtered.contains("--min-percent 0"), "{filtered}");
    assert_single_line_notice(&filtered);

    let fallback = empty_diff_notice(20, 0.0, false);
    assert!(fallback.starts_with("No differences shown"), "{fallback}");
    assert_single_line_notice(&fallback);
}
