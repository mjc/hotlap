use std::io::Cursor;

use hotlap::beam::jit::{BeamPerfMapIndex, read_beam_perf_map_reader};
use hotlap::perfdata::jit::{JitDump, JitDumpEndian, JitDumpOptions};

fn perf_map(text: &str) -> BeamPerfMapIndex {
    read_beam_perf_map_reader(text.as_bytes(), &[], 64).expect("parse perf map")
}

fn map_symbol(map: &BeamPerfMapIndex, address: u64) -> Option<&str> {
    map.resolve(address)
        .map(|(entry, _)| entry.symbol.display.as_str())
}

#[test]
fn perf_map_parses_hex_prefixes_and_symbols_with_spaces() {
    let map = perf_map("7f0000 10 alpha\n0x7f0010 0X10 beta gamma\n");
    assert_eq!(map.len(), 2);
    assert_eq!(map.skipped_lines, 0);
    assert_eq!(map_symbol(&map, 0x7f_0000), Some("alpha"));
    assert_eq!(map_symbol(&map, 0x7f_000f), Some("alpha"));
    assert_eq!(map_symbol(&map, 0x7f_0010), Some("beta gamma"));
    assert_eq!(map_symbol(&map, 0x7f_001f), Some("beta gamma"));
    assert_eq!(map_symbol(&map, 0x7f_0020), None);
}

#[test]
fn perf_map_overlaps_remain_unresolved() {
    let map = perf_map("1000 20 first\n1010 10 second\n1000 5 third\n");
    assert_eq!(map_symbol(&map, 0x1000), None);
    assert_eq!(map_symbol(&map, 0x1004), None);
    assert_eq!(map_symbol(&map, 0x1005), Some("first"));
    assert_eq!(map_symbol(&map, 0x100f), Some("first"));
    assert_eq!(map_symbol(&map, 0x1010), None);
    assert_eq!(map_symbol(&map, 0x101f), None);
}

#[test]
fn perf_map_skips_malformed_and_truncated_lines() {
    let map = perf_map("zzzz 10 bad\n1000\n1000 10\n1000 10 ok\n2000 10 partial symbol");
    assert_eq!(map.len(), 1);
    assert_eq!(map.skipped_lines, 3);
    assert!(map.truncated_tail_dropped);
    assert_eq!(map_symbol(&map, 0x1000), Some("ok"));
    assert_eq!(map_symbol(&map, 0x2000), None);
}

fn push_u32(out: &mut Vec<u8>, value: u32, endian: JitDumpEndian) {
    match endian {
        JitDumpEndian::Little => out.extend_from_slice(&value.to_le_bytes()),
        JitDumpEndian::Big => out.extend_from_slice(&value.to_be_bytes()),
    }
}

fn push_u64(out: &mut Vec<u8>, value: u64, endian: JitDumpEndian) {
    match endian {
        JitDumpEndian::Little => out.extend_from_slice(&value.to_le_bytes()),
        JitDumpEndian::Big => out.extend_from_slice(&value.to_be_bytes()),
    }
}

fn dump_header(pid: u32, timestamp: u64, endian: JitDumpEndian) -> Vec<u8> {
    let mut out = Vec::new();
    push_u32(&mut out, 0x4A69_5444, endian);
    push_u32(&mut out, 1, endian);
    push_u32(&mut out, 40, endian);
    push_u32(&mut out, 62, endian);
    push_u32(&mut out, 0, endian);
    push_u32(&mut out, pid, endian);
    push_u64(&mut out, timestamp, endian);
    push_u64(&mut out, 0, endian);
    out
}

fn record(endian: JitDumpEndian, id: u32, timestamp: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    push_u32(&mut out, id, endian);
    push_u32(
        &mut out,
        u32::try_from(16 + payload.len()).expect("record size"),
        endian,
    );
    push_u64(&mut out, timestamp, endian);
    out.extend_from_slice(payload);
    out
}

fn load_payload(
    endian: JitDumpEndian,
    pid: u32,
    address: u64,
    code_index: u64,
    name: &str,
    code: &[u8],
) -> Vec<u8> {
    // Real Linux `tools/perf/util/jitdump.h` `struct jr_code_load` layout:
    // pid, tid, vma, code_addr, code_size, code_index, NUL-terminated name, code bytes.
    let mut out = Vec::new();
    push_u32(&mut out, pid, endian);
    push_u32(&mut out, pid, endian);
    push_u64(&mut out, address, endian);
    push_u64(&mut out, address, endian);
    push_u64(
        &mut out,
        u64::try_from(code.len()).expect("code size"),
        endian,
    );
    push_u64(&mut out, code_index, endian);
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    out.extend_from_slice(code);
    out
}

fn move_payload(
    endian: JitDumpEndian,
    pid: u32,
    old_address: u64,
    new_address: u64,
    size: u64,
) -> Vec<u8> {
    let mut out = Vec::new();
    push_u32(&mut out, pid, endian);
    push_u32(&mut out, pid, endian);
    push_u64(&mut out, old_address, endian);
    push_u64(&mut out, old_address, endian);
    push_u64(&mut out, new_address, endian);
    push_u64(&mut out, size, endian);
    push_u64(&mut out, 7, endian);
    out
}

fn debug_payload(
    endian: JitDumpEndian,
    code_addr: u64,
    entries: &[(u64, u32, u32, &str)],
) -> Vec<u8> {
    let mut out = Vec::new();
    push_u64(&mut out, code_addr, endian);
    push_u64(
        &mut out,
        u64::try_from(entries.len()).expect("entry count"),
        endian,
    );
    for (addr, lineno, discrim, filename) in entries {
        push_u64(&mut out, *addr, endian);
        push_u32(&mut out, *lineno, endian);
        push_u32(&mut out, *discrim, endian);
        out.extend_from_slice(filename.as_bytes());
        out.push(0);
    }
    out
}

fn unwind_payload(
    endian: JitDumpEndian,
    unmapped_size: u64,
    eh_frame_hdr_size: u64,
    mapped_size: u64,
    data: &[u8],
) -> Vec<u8> {
    let mut out = Vec::new();
    push_u64(&mut out, unmapped_size, endian);
    push_u64(&mut out, eh_frame_hdr_size, endian);
    push_u64(&mut out, mapped_size, endian);
    out.extend_from_slice(data);
    out
}

#[test]
fn jitdump_header_validates_magic_and_detects_endianness() {
    let little = JitDump::parse(Cursor::new(dump_header(7, 0, JitDumpEndian::Little)))
        .expect("little-endian header");
    assert_eq!(little.header.endian, JitDumpEndian::Little);
    assert_eq!(little.header.magic, 0x4A69_5444);
    assert_eq!(little.header.pid, 7);

    let big = JitDump::parse(Cursor::new(dump_header(9, 0, JitDumpEndian::Big)))
        .expect("big-endian header");
    assert_eq!(big.header.endian, JitDumpEndian::Big);
    assert_eq!(big.header.magic, 0x4A69_5444);
    assert_eq!(big.header.pid, 9);

    let mut bad = dump_header(7, 0, JitDumpEndian::Little);
    bad[0..4].copy_from_slice(&0xDEAD_BEEF_u32.to_le_bytes());
    assert!(JitDump::parse(Cursor::new(bad)).is_err());
}

#[test]
fn jitdump_big_endian_records_stream_in_their_declared_order() {
    let endian = JitDumpEndian::Big;
    let mut bytes = dump_header(11, 5, endian);
    bytes.extend(record(
        endian,
        0,
        100,
        &load_payload(endian, 11, 0x4000, 3, "big_fn", &[0x90; 0x20]),
    ));
    let dump = JitDump::parse(Cursor::new(bytes)).expect("big-endian dump");
    assert_eq!(dump.entries.len(), 1);
    assert_eq!(dump.entries[0].address, 0x4000);
    assert_eq!(dump.entries[0].code_index, Some(3));
    assert_eq!(dump.entries[0].name.as_deref(), Some("big_fn"));
}

#[test]
fn jitdump_load_move_and_address_reuse_are_timestamp_sensitive() {
    let endian = JitDumpEndian::Little;
    let mut bytes = dump_header(42, 0, endian);
    bytes.extend(record(
        endian,
        0,
        100,
        &load_payload(endian, 42, 0x1000, 7, "hot_code", &[0xAA; 0x100]),
    ));
    bytes.extend(record(
        endian,
        1,
        200,
        &move_payload(endian, 42, 0x1000, 0x2000, 0x100),
    ));
    bytes.extend(record(
        endian,
        0,
        300,
        &load_payload(endian, 42, 0x1000, 9, "reused_code", &[0xBB; 0x100]),
    ));
    bytes.extend(record(endian, 3, 400, &[]));

    let dump = JitDump::parse(Cursor::new(bytes)).expect("jitdump");
    assert_eq!(dump.close_timestamp, Some(400));

    let at = |timestamp, address| {
        dump.resolve_entry(42, timestamp, address)
            .and_then(|entry| entry.code_index)
    };
    assert_eq!(at(150, 0x1000), Some(7));
    assert_eq!(at(250, 0x1000), None, "a moved range is retired");
    assert_eq!(at(250, 0x2000), Some(7), "move inherits the code index");
    assert_eq!(
        at(350, 0x1000),
        Some(9),
        "address reuse picks the newer load"
    );
    assert_eq!(at(450, 0x2000), None, "close retires active entries");

    assert_eq!(
        dump.resolve_entry(42, 250, 0x2000)
            .and_then(|entry| entry.name.as_deref()),
        Some("hot_code"),
    );
    assert!(dump.resolve_entry(17, 250, 0x2000).is_none());
}

#[test]
fn jitdump_code_bytes_are_retained_only_within_the_bound() {
    let endian = JitDumpEndian::Little;
    let mut bytes = dump_header(42, 0, endian);
    bytes.extend(record(
        endian,
        0,
        100,
        &load_payload(endian, 42, 0x1000, 0, "bounded", &[1, 2, 3, 4, 5, 6]),
    ));
    let dump = JitDump::parse_with_options(
        Cursor::new(bytes),
        JitDumpOptions {
            retain_code_bytes: true,
            retain_unwind_bytes: false,
            max_retained_bytes: 4,
        },
    )
    .expect("jitdump");
    assert_eq!(dump.entries[0].code.as_deref(), Some(&[1, 2, 3, 4][..]));
    assert_eq!(dump.entries[0].code_size, 6);
}

#[test]
fn jitdump_debug_info_is_retained_and_resolved() {
    let endian = JitDumpEndian::Little;
    let mut bytes = dump_header(42, 0, endian);
    bytes.extend(record(
        endian,
        0,
        100,
        &load_payload(endian, 42, 0x1000, 1, "", &[0x90; 0x100]),
    ));
    bytes.extend(record(
        endian,
        2,
        110,
        &debug_payload(
            endian,
            0x1000,
            &[(0x1000, 10, 0, "a.c"), (0x10, 20, 1, "b.c")],
        ),
    ));
    let dump = JitDump::parse(Cursor::new(bytes)).expect("jitdump");
    assert_eq!(dump.debug_entries.len(), 2);
    assert_eq!(
        dump.debug_info(42, 0x1008)
            .map(|entry| entry.filename.as_str()),
        Some("a.c")
    );
    assert_eq!(
        dump.debug_info(42, 0x1018)
            .map(|entry| entry.filename.as_str()),
        Some("b.c"),
        "a relative debug address is normalized against the code base"
    );
}

#[test]
fn jitdump_unwinding_info_keeps_metadata_and_bounded_bytes() {
    let endian = JitDumpEndian::Little;
    let mut bytes = dump_header(42, 0, endian);
    bytes.extend(record(
        endian,
        4,
        120,
        &unwind_payload(endian, 16, 8, 32, &[0xAA; 16]),
    ));
    let dump = JitDump::parse(Cursor::new(bytes.clone())).expect("jitdump");
    assert_eq!(dump.unwind_entries.len(), 1);
    let entry = &dump.unwind_entries[0];
    assert_eq!(entry.unmapped_size, 16);
    assert_eq!(entry.eh_frame_hdr_size, 8);
    assert_eq!(entry.mapped_size, 32);
    assert_eq!(entry.unwind_data, None);

    let dump = JitDump::parse_with_options(
        Cursor::new(bytes),
        JitDumpOptions {
            retain_code_bytes: false,
            retain_unwind_bytes: true,
            max_retained_bytes: 4,
        },
    )
    .expect("jitdump");
    assert_eq!(
        dump.unwind_entries[0].unwind_data.as_deref(),
        Some(&[0xAA; 4][..])
    );
}

#[test]
fn jitdump_tolerates_eof_truncated_trailing_records() {
    let endian = JitDumpEndian::Little;
    let mut bytes = dump_header(42, 0, endian);
    bytes.extend(record(
        endian,
        0,
        100,
        &load_payload(endian, 42, 0x1000, 1, "first", &[0x90; 0x100]),
    ));
    bytes.extend(record(
        endian,
        0,
        200,
        &load_payload(endian, 42, 0x2000, 2, "second", &[0x90; 0x100]),
    ));
    bytes.truncate(bytes.len() - 20);
    let dump = JitDump::parse(Cursor::new(bytes)).expect("truncated tail is tolerated");
    assert!(dump.truncated_tail);
    assert_eq!(dump.entries.len(), 1);

    let mut bytes = dump_header(42, 0, endian);
    bytes.extend_from_slice(&[1, 0, 0, 0, 32, 0]);
    let dump = JitDump::parse(Cursor::new(bytes)).expect("truncated header is tolerated");
    assert!(dump.truncated_tail);
    assert_eq!(dump.entries, []);
}

#[test]
fn jitdump_rejects_foreign_pid_and_does_not_resurrect_replaced_code() {
    let endian = JitDumpEndian::Little;
    let mut bytes = dump_header(42, 50, endian);
    for (pid, timestamp, address, index, name) in [
        (43, 90, 0x3000, 7, "foreign"),
        (42, 0, 0x3000, 8, "untimed"),
        (42, 100, 0x1000, 1, "old"),
        (42, 200, 0x1000, 7, "replacement"),
    ] {
        bytes.extend(record(
            endian,
            0,
            timestamp,
            &load_payload(endian, pid, address, index, name, &[0xaa; 0x20]),
        ));
    }
    bytes.extend(record(
        endian,
        1,
        300,
        &move_payload(endian, 42, 0x1000, 0x2000, 0x20),
    ));
    let dump = JitDump::parse(bytes.as_slice()).expect("valid dump");
    assert_eq!(dump.warnings, 2);
    assert!(dump.resolve_entry(43, 250, 0x3000).is_none());
    assert!(dump.resolve_entry(42, 250, 0x3000).is_none());
    assert!(dump.resolve_entry(42, 350, 0x1000).is_none());
    assert_eq!(
        dump.resolve_entry(42, 350, 0x2000)
            .and_then(|entry| entry.name.as_deref()),
        Some("replacement")
    );
}
