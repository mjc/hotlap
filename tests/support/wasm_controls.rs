//! Shared deterministic WebAssembly controls and synthetic fixtures.
//!
//! Nothing here needs an external tool: no wasm runtime, browser or network.
//! Binary fixtures are assembled byte by byte and JSON fixtures are serialized
//! from ordinary values, so every golden digest is reproducible on any host.
//!
//! Include the file from a WASM test crate with:
//!
//! ```text
//! #[path = "support/wasm_controls.rs"]
//! mod wasm_controls;
//! ```
//!
//! Each test uses a subset of the helpers, hence the module-level dead code
//! allowance.
//!
//! Live browser verification, when a developer chooses to run it, belongs in
//! the Ardia browser already installed on the machine (the `ardia` CLI); these
//! fixtures never require Chromium or any browser.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fmt::Write as _;

// ---------------------------------------------------------------------------
// Deterministic Rust control workload
// ---------------------------------------------------------------------------

/// Seed shared with `scripts/wasm-control-workload`.
pub(crate) const CONTROL_CPU_SEED: u64 = 1;
/// CPU loop rounds shared with `scripts/wasm-control-workload`.
pub(crate) const CONTROL_CPU_ROUNDS: usize = 521;
/// xorshift64* multiplier used by Hot Lap benchmark workloads.
pub(crate) const XORSHIFT_MULTIPLIER: u64 = 0x2545_f491_4f6c_dd1d;
/// Native golden for [`xorshift_checksum`] with the control seed and rounds.
pub(crate) const CONTROL_CPU_GOLDEN: u64 = 17_228_267_074_435_865_073;

pub(crate) const RETAINED_CHUNKS: usize = 8;
pub(crate) const RETAINED_CHUNK_BYTES: usize = 4096;
pub(crate) const ALLOC_ROUNDS: u32 = 512;
pub(crate) const WASI_WAIT_MILLIS: u64 = 2;

/// xorshift64* loop matching the Hot Lap benchmark workload convention.
pub(crate) fn xorshift_checksum(mut value: u64, rounds: usize) -> u64 {
    for _ in 0..rounds {
        value ^= value >> 12;
        value ^= value << 25;
        value ^= value >> 27;
        value = value.wrapping_mul(XORSHIFT_MULTIPLIER);
    }
    std::hint::black_box(value)
}

/// Generic callee that is always inlined into its caller.
#[allow(clippy::inline_always)] // Inlining is the property this control models.
#[inline(always)]
pub(crate) fn fold_inline<T: Copy + Into<u64>>(mut accumulator: u64, values: &[T]) -> u64 {
    for &value in values {
        accumulator = accumulator.rotate_left(7) ^ value.into();
        accumulator = accumulator.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
    accumulator
}

/// Runs the inlined generic helper for two monomorphizations.
pub(crate) fn inlined_generic_checksum(seed: u64) -> u64 {
    let bytes: Vec<u8> = (0_u8..=250).collect();
    let words: Vec<u16> = bytes.iter().map(|&byte| u16::from(byte) << 3).collect();
    fold_inline(fold_inline(seed, &bytes), &words)
}

/// `Vec` growth, a retained buffer and the allocator's `memory.grow` path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GrowReport {
    pub(crate) checksum: u64,
    pub(crate) retained_bytes: usize,
    pub(crate) peak_capacity: usize,
    pub(crate) growth_steps: u32,
}

/// Grows a reused `Vec` while a separate buffer stays alive.
///
/// Capacity is reported but never folded into the checksum, because allocators
/// may grow differently. On WebAssembly the guest allocator calls
/// `memory.grow` when linear memory cannot satisfy a request.
pub(crate) fn memory_grow_scenario(rounds: u32) -> GrowReport {
    let retained: Vec<Vec<u8>> = (0..RETAINED_CHUNKS)
        .map(|chunk| {
            let byte = u8::try_from(chunk % 251).expect("chunk index fits in u8");
            vec![byte; RETAINED_CHUNK_BYTES]
        })
        .collect();
    let mut buffer: Vec<u8> = Vec::new();
    let mut checksum = 0_u64;
    let mut peak_capacity = 0;
    let mut growth_steps = 0;
    for round in 0..rounds {
        let len = usize::try_from(round % 1024).expect("u32 fits in usize") + 1;
        let byte = u8::try_from(round % 251).expect("round fits in u8");
        buffer.extend(std::iter::repeat_n(byte, len));
        if buffer.capacity() > peak_capacity {
            peak_capacity = buffer.capacity();
            growth_steps += 1;
        }
        checksum = checksum.rotate_left(5) ^ u64::from(std::hint::black_box(buffer[len - 1]));
        buffer.clear();
    }
    let retained_bytes = retained.iter().map(Vec::len).sum();
    std::hint::black_box(&retained);
    GrowReport {
        checksum,
        retained_bytes,
        peak_capacity,
        growth_steps,
    }
}

/// Timed wait. On WASI targets std lowers this to `poll_oneoff`.
pub(crate) fn timed_wait(millis: u64) {
    std::thread::sleep(std::time::Duration::from_millis(millis));
}

/// Host functions called from guest code.
pub(crate) trait HostCalls {
    fn host_enter(&mut self, depth: u32) -> u64;
    fn host_leave(&mut self, depth: u32, value: u64);
}

/// Records every host and guest transition in call order.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct TransitionLog {
    pub(crate) transitions: Vec<&'static str>,
}

impl HostCalls for TransitionLog {
    fn host_enter(&mut self, depth: u32) -> u64 {
        self.transitions.push("guest->host");
        u64::from(depth).wrapping_mul(0x9e37_79b9_7f4a_7c15)
    }

    fn host_leave(&mut self, _depth: u32, value: u64) {
        self.transitions.push("host->guest");
        std::hint::black_box(value);
    }
}

/// Guest entrypoint that calls back into the host at every depth.
pub(crate) fn guest_entry<H: HostCalls>(host: &mut H, depth: u32) -> u64 {
    let entered = host.host_enter(depth);
    let value = if depth == 0 {
        entered
    } else {
        entered ^ guest_entry(host, depth - 1).rotate_left(11)
    };
    host.host_leave(depth, value);
    value
}

/// Runs the mixed host and guest transition control and returns its log.
pub(crate) fn mixed_transition_log(depth: u32) -> TransitionLog {
    let mut log = TransitionLog::default();
    std::hint::black_box(guest_entry(&mut log, depth));
    log
}

/// One described control workload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ControlWorkload {
    pub(crate) name: &'static str,
    pub(crate) detail: &'static str,
    pub(crate) requires_wasi: bool,
}

pub(crate) const CONTROL_WORKLOADS: &[ControlWorkload] = &[
    ControlWorkload {
        name: "cpu-xorshift",
        detail: "xorshift64* loop shared with scripts/wasm-control-workload",
        requires_wasi: false,
    },
    ControlWorkload {
        name: "generic-inlined",
        detail: "generic callee inlined for u8 and u16",
        requires_wasi: false,
    },
    ControlWorkload {
        name: "vec-growth-retained",
        detail: "Vec growth plus a retained buffer, exercising memory.grow",
        requires_wasi: false,
    },
    ControlWorkload {
        name: "wasi-poll-wait",
        detail: "timed wait; std uses poll_oneoff on WASI",
        requires_wasi: true,
    },
    ControlWorkload {
        name: "mixed-host-guest",
        detail: "guest entrypoint calling back into host functions",
        requires_wasi: false,
    },
    ControlWorkload {
        name: "stripped-negative",
        detail: "no name section, no .debug_* sections, no exports",
        requires_wasi: false,
    },
];

/// Renders the control catalog as one line per workload.
pub(crate) fn control_catalog_report() -> String {
    let mut report = String::new();
    for workload in CONTROL_WORKLOADS {
        writeln!(
            report,
            "{}: {} (wasi: {})",
            workload.name, workload.detail, workload.requires_wasi
        )
        .expect("writing to a String cannot fail");
    }
    report
}

/// Describes the stripped module negative control.
pub(crate) const STRIPPED_CONTROL: &str = "stripped .wasm: no name section, no .debug_* sections and no exports; symbolization must fall back to raw function indices";

// ---------------------------------------------------------------------------
// WebAssembly binary encoding
// ---------------------------------------------------------------------------

pub(crate) const WASM_MAGIC: [u8; 4] = [0x00, 0x61, 0x73, 0x6d];
pub(crate) const WASM_VERSION: [u8; 4] = [0x01, 0x00, 0x00, 0x00];
pub(crate) const WASM_HASH: &str = "00a1b2c3";
pub(crate) const WASM_URL: &str = "wasm://wasm/00a1b2c3";

const SECTION_CUSTOM: u8 = 0;
const SECTION_TYPE: u8 = 1;
const SECTION_FUNCTION: u8 = 3;
const SECTION_MEMORY: u8 = 5;
const SECTION_EXPORT: u8 = 7;
const SECTION_CODE: u8 = 10;

const EXPORT_FUNCTION: u8 = 0x00;
const EXPORT_MEMORY: u8 = 0x02;

/// Unsigned LEB128.
pub(crate) fn leb_u32(mut value: u32) -> Vec<u8> {
    let mut encoded = Vec::new();
    loop {
        let mut byte = u8::try_from(value & 0x7f).expect("7 bits fit in u8");
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        encoded.push(byte);
        if value == 0 {
            return encoded;
        }
    }
}

fn wasm_header() -> Vec<u8> {
    let mut header = WASM_MAGIC.to_vec();
    header.extend_from_slice(&WASM_VERSION);
    header
}

fn wasm_section(id: u8, payload: &[u8]) -> Vec<u8> {
    let mut section = vec![id];
    section.extend(leb_u32(
        u32::try_from(payload.len()).expect("section fits in u32"),
    ));
    section.extend_from_slice(payload);
    section
}

fn wasm_custom_section(name: &str, payload: &[u8]) -> Vec<u8> {
    let mut body = leb_u32(u32::try_from(name.len()).expect("name fits in u32"));
    body.extend_from_slice(name.as_bytes());
    body.extend_from_slice(payload);
    wasm_section(SECTION_CUSTOM, &body)
}

fn wasm_module(sections: &[Vec<u8>]) -> Vec<u8> {
    let mut module = wasm_header();
    for section in sections {
        module.extend_from_slice(section);
    }
    module
}

fn wasm_type_section() -> Vec<u8> {
    // One type: () -> i32.
    wasm_section(SECTION_TYPE, &[0x01, 0x60, 0x00, 0x01, 0x7f])
}

fn wasm_function_section() -> Vec<u8> {
    // One function using type 0.
    wasm_section(SECTION_FUNCTION, &[0x01, 0x00])
}

fn wasm_export_section(exports: &[(&str, u8, u32)]) -> Vec<u8> {
    let mut payload = leb_u32(u32::try_from(exports.len()).expect("exports fit in u32"));
    for (name, kind, index) in exports {
        payload.extend(leb_u32(
            u32::try_from(name.len()).expect("name fits in u32"),
        ));
        payload.extend_from_slice(name.as_bytes());
        payload.push(*kind);
        payload.extend(leb_u32(*index));
    }
    wasm_section(SECTION_EXPORT, &payload)
}

fn wasm_code_section(bodies: &[&[u8]]) -> Vec<u8> {
    let mut payload = leb_u32(u32::try_from(bodies.len()).expect("bodies fit in u32"));
    for body in bodies {
        payload.extend(leb_u32(
            u32::try_from(body.len()).expect("body fits in u32"),
        ));
        payload.extend_from_slice(body);
    }
    wasm_section(SECTION_CODE, &payload)
}

fn wasm_memory_section(min: u32, max: u32) -> Vec<u8> {
    // One memory with a maximum.
    let mut payload = vec![0x01, 0x01];
    payload.extend(leb_u32(min));
    payload.extend(leb_u32(max));
    wasm_section(SECTION_MEMORY, &payload)
}

/// Function body: no locals, `i32.const 42`, end.
const CONTROL_BODY: &[u8] = &[0x00, 0x41, 0x2a, 0x0b];

/// Minimal valid module exporting `run`.
pub(crate) fn wasm_control_module() -> Vec<u8> {
    wasm_module(&[
        wasm_type_section(),
        wasm_function_section(),
        wasm_export_section(&[("run", EXPORT_FUNCTION, 0)]),
        wasm_code_section(&[CONTROL_BODY]),
    ])
}

/// Control module plus a `name` custom section with module and function names.
pub(crate) fn wasm_module_with_name_section() -> Vec<u8> {
    let mut module = wasm_control_module();

    let module_name = b"wasm_control";
    let mut module_subsection = leb_u32(u32::try_from(module_name.len()).expect("fits"));
    module_subsection.extend_from_slice(module_name);

    let function_name = b"run";
    let mut function_subsection = leb_u32(1);
    function_subsection.extend(leb_u32(0));
    function_subsection.extend(leb_u32(u32::try_from(function_name.len()).expect("fits")));
    function_subsection.extend_from_slice(function_name);

    let mut payload = Vec::new();
    for (id, subsection) in [(0_u8, &module_subsection), (1, &function_subsection)] {
        payload.push(id);
        payload.extend(leb_u32(u32::try_from(subsection.len()).expect("fits")));
        payload.extend_from_slice(subsection);
    }
    module.extend(wasm_custom_section("name", &payload));
    module
}

/// Control module with no custom sections and no export section.
pub(crate) fn wasm_module_stripped() -> Vec<u8> {
    wasm_module(&[
        wasm_type_section(),
        wasm_function_section(),
        wasm_code_section(&[CONTROL_BODY]),
    ])
}

/// Control module with a memory and a body that executes `memory.grow`.
pub(crate) fn wasm_module_memory_grow() -> Vec<u8> {
    // No locals; i32.const 1; memory.grow 0; drop; memory.size 0; end.
    const BODY: &[u8] = &[0x00, 0x41, 0x01, 0x40, 0x00, 0x1a, 0x3f, 0x00, 0x0b];
    wasm_module(&[
        wasm_type_section(),
        wasm_function_section(),
        wasm_memory_section(1, 4),
        wasm_export_section(&[("memory", EXPORT_MEMORY, 0), ("grow", EXPORT_FUNCTION, 0)]),
        wasm_code_section(&[BODY]),
    ])
}

/// One parsed WebAssembly section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WasmSection {
    pub(crate) id: u8,
    pub(crate) name: Option<String>,
    pub(crate) payload_offset: usize,
    pub(crate) payload_len: usize,
}

fn checked_wasm_body(module: &[u8]) -> &[u8] {
    assert!(module.starts_with(&WASM_MAGIC), "missing wasm magic");
    assert_eq!(
        module.get(4..8),
        Some(WASM_VERSION.as_slice()),
        "unexpected wasm version"
    );
    &module[8..]
}

/// Parses section headers and validates that they exactly cover the module.
pub(crate) fn wasm_sections(module: &[u8]) -> Vec<WasmSection> {
    let body = checked_wasm_body(module);
    let mut reader = Reader::new(body);
    let mut sections = Vec::new();
    while !reader.remaining().is_empty() {
        let id = reader.u8();
        let payload_len = usize::try_from(reader.leb_u32()).expect("u32 fits in usize");
        let payload_offset = 8 + reader.position;
        let payload = reader.take(payload_len);
        let name = if id == SECTION_CUSTOM {
            Some(Reader::new(payload).string())
        } else {
            None
        };
        sections.push(WasmSection {
            id,
            name,
            payload_offset,
            payload_len,
        });
    }
    sections
}

/// Returns `(name, payload)` for every custom section, in file order.
pub(crate) fn wasm_custom_sections(module: &[u8]) -> Vec<(String, Vec<u8>)> {
    wasm_sections(module)
        .into_iter()
        .filter_map(|section| {
            let name = section.name?;
            let payload =
                &module[section.payload_offset..section.payload_offset + section.payload_len];
            let mut reader = Reader::new(payload);
            let _ = reader.string();
            Some((name, reader.remaining().to_vec()))
        })
        .collect()
}

/// Parsed `name` custom section.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WasmNames {
    pub(crate) module: Option<String>,
    pub(crate) functions: Vec<(u32, String)>,
}

/// Parses the `name` custom section when present.
pub(crate) fn wasm_names(module: &[u8]) -> Option<WasmNames> {
    let (_, payload) = wasm_custom_sections(module)
        .into_iter()
        .find(|(name, _)| name == "name")?;
    let mut reader = Reader::new(&payload);
    let mut names = WasmNames::default();
    while !reader.remaining().is_empty() {
        let id = reader.u8();
        let len = usize::try_from(reader.leb_u32()).expect("u32 fits in usize");
        let mut subsection = Reader::new(reader.take(len));
        match id {
            0 => names.module = Some(subsection.string()),
            1 => {
                for _ in 0..subsection.leb_u32() {
                    let index = subsection.leb_u32();
                    names.functions.push((index, subsection.string()));
                }
            }
            _ => {}
        }
        assert!(
            subsection.remaining().is_empty(),
            "name subsection {id} has trailing bytes"
        );
    }
    Some(names)
}

/// Whether a module is the stripped negative control.
pub(crate) fn is_stripped_control(module: &[u8]) -> bool {
    wasm_custom_sections(module).is_empty()
        && wasm_sections(module)
            .iter()
            .all(|section| matches!(section.id, SECTION_TYPE | SECTION_FUNCTION | SECTION_CODE))
}

// ---------------------------------------------------------------------------
// Minimal embedded DWARF
// ---------------------------------------------------------------------------

/// Code size attributed to the `run` function in the DWARF fixture.
pub(crate) const DWARF_CODE_SIZE: u32 = 4;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DwarfSections {
    pub(crate) abbrev: Vec<u8>,
    pub(crate) info: Vec<u8>,
    pub(crate) line: Vec<u8>,
    pub(crate) strings: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
struct StringTable {
    bytes: Vec<u8>,
}

impl StringTable {
    fn add(&mut self, value: &str) -> u32 {
        let offset = u32::try_from(self.bytes.len()).expect("string table fits in u32");
        self.bytes.extend_from_slice(value.as_bytes());
        self.bytes.push(0);
        offset
    }
}

/// Builds a minimal but complete DWARF v4 unit and line program.
pub(crate) fn dwarf_sections() -> DwarfSections {
    let mut strings = StringTable::default();
    let producer = strings.add("hotlap wasm control");
    let name = strings.add("wasm_controls.rs");
    let directory = strings.add(".");
    let function = strings.add("run");

    // Compile unit (1) with children, then subprogram (2) without children.
    let abbrev = vec![
        0x01, 0x11, 0x01, // compile_unit, has children
        0x25, 0x0e, // producer, strp
        0x13, 0x05, // language, data2
        0x03, 0x0e, // name, strp
        0x10, 0x17, // stmt_list, sec_offset
        0x1b, 0x0e, // comp_dir, strp
        0x11, 0x01, // low_pc, addr
        0x12, 0x06, // high_pc, data4
        0x00, 0x00, // attributes terminator
        0x02, 0x2e, 0x00, // subprogram, no children
        0x03, 0x0e, // name, strp
        0x11, 0x01, // low_pc, addr
        0x12, 0x06, // high_pc, data4
        0x00, 0x00, // attributes terminator
        0x00, // abbreviation terminator
    ];

    let mut info = vec![0, 0, 0, 0]; // unit length
    info.extend_from_slice(&4_u16.to_le_bytes());
    info.extend_from_slice(&0_u32.to_le_bytes()); // abbrev offset
    info.push(4); // address size
    info.push(1); // compile unit
    info.extend_from_slice(&producer.to_le_bytes());
    info.extend_from_slice(&0x001c_u16.to_le_bytes()); // DW_LANG_Rust
    info.extend_from_slice(&name.to_le_bytes());
    info.extend_from_slice(&0_u32.to_le_bytes()); // stmt_list
    info.extend_from_slice(&directory.to_le_bytes());
    info.extend_from_slice(&0_u32.to_le_bytes()); // low_pc
    info.extend_from_slice(&DWARF_CODE_SIZE.to_le_bytes()); // high_pc
    info.push(2); // subprogram
    info.extend_from_slice(&function.to_le_bytes());
    info.extend_from_slice(&0_u32.to_le_bytes()); // low_pc
    info.extend_from_slice(&DWARF_CODE_SIZE.to_le_bytes()); // high_pc
    info.push(0); // end of compile unit children
    let unit_length = u32::try_from(info.len() - 4).expect("unit fits in u32");
    info[..4].copy_from_slice(&unit_length.to_le_bytes());

    let mut line = vec![0, 0, 0, 0]; // unit length
    line.extend_from_slice(&4_u16.to_le_bytes()); // version
    line.extend_from_slice(&[0, 0, 0, 0]); // header length
    line.push(1); // minimum instruction length
    line.push(1); // maximum operations per instruction
    line.push(1); // default is_stmt
    line.push(0xfb); // line base, -5 as i8
    line.push(14); // line range
    line.push(13); // opcode base
    line.extend_from_slice(&[0, 1, 1, 1, 1, 0, 0, 0, 1, 0, 0, 1]); // standard lengths
    line.push(0); // include directories terminator (DWARF v4)
    line.extend_from_slice(b"wasm_controls.rs\0");
    line.extend(leb_u32(0)); // directory index
    line.extend(leb_u32(0)); // modification time
    line.extend(leb_u32(0)); // file length
    line.push(0); // file names terminator (DWARF v4)
    let header_length = u32::try_from(line.len() - 10).expect("header fits in u32");
    line[6..10].copy_from_slice(&header_length.to_le_bytes());
    // Program: set_address 0; advance line; copy; advance pc; copy; end sequence.
    line.extend_from_slice(&[0x00]);
    line.extend(leb_u32(5)); // extended payload: sub-opcode plus 4-byte address
    line.push(0x02);
    line.extend_from_slice(&0_u32.to_le_bytes());
    line.extend_from_slice(&[0x03, 0x01]);
    line.push(0x01);
    line.push(0x02);
    line.extend(leb_u32(8));
    line.push(0x01);
    line.extend_from_slice(&[0x00]);
    line.extend(leb_u32(1));
    line.push(0x01);
    let unit_length = u32::try_from(line.len() - 4).expect("unit fits in u32");
    line[..4].copy_from_slice(&unit_length.to_le_bytes());

    DwarfSections {
        abbrev,
        info,
        line,
        strings: strings.bytes,
    }
}

/// Control module carrying the DWARF fixture as custom sections.
pub(crate) fn wasm_module_with_dwarf() -> Vec<u8> {
    let mut module = wasm_control_module();
    let dwarf = dwarf_sections();
    for (name, payload) in [
        (".debug_abbrev", &dwarf.abbrev),
        (".debug_info", &dwarf.info),
        (".debug_line", &dwarf.line),
        (".debug_str", &dwarf.strings),
    ] {
        module.extend(wasm_custom_section(name, payload));
    }
    module
}

/// One parsed DWARF debugging information entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DwarfDie {
    pub(crate) code: u32,
    pub(crate) tag: u16,
    pub(crate) children: bool,
    pub(crate) name: Option<String>,
    pub(crate) low_pc: Option<u64>,
}

/// Round-trip summary of the DWARF fixture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DwarfSummary {
    pub(crate) version: u16,
    pub(crate) address_size: u8,
    pub(crate) abbrev_offset: u32,
    pub(crate) unit_length: u32,
    pub(crate) dies: Vec<DwarfDie>,
    pub(crate) line_version: u16,
    pub(crate) line_opcode_base: u8,
    pub(crate) line_ends_sequence: bool,
}

type AbbrevEntry = (u16, bool, Vec<(u32, u32)>);
type AbbrevTable = BTreeMap<u32, AbbrevEntry>;

fn parse_dwarf_abbrevs(bytes: &[u8]) -> AbbrevTable {
    let mut abbrevs = BTreeMap::new();
    let mut reader = Reader::new(bytes);
    loop {
        let code = reader.leb_u32();
        if code == 0 {
            return abbrevs;
        }
        let tag = u16::try_from(reader.leb_u32()).expect("tag fits in u16");
        let children = reader.u8() != 0;
        let mut attributes = Vec::new();
        loop {
            let attribute = reader.leb_u32();
            let form = reader.leb_u32();
            if attribute == 0 && form == 0 {
                break;
            }
            attributes.push((attribute, form));
        }
        abbrevs.insert(code, (tag, children, attributes));
    }
}

struct InfoSummary {
    unit_length: u32,
    version: u16,
    abbrev_offset: u32,
    address_size: u8,
    dies: Vec<DwarfDie>,
}

fn parse_dwarf_info(sections: &DwarfSections, abbrevs: &AbbrevTable) -> InfoSummary {
    let mut reader = Reader::new(&sections.info);
    let unit_length = reader.u32();
    let version = reader.u16();
    let abbrev_offset = reader.u32();
    let address_size = reader.u8();
    let unit_end = 4 + usize::try_from(unit_length).expect("unit fits in usize");
    let mut dies = Vec::new();
    while reader.position < unit_end {
        let code = reader.leb_u32();
        if code == 0 {
            continue;
        }
        let Some((tag, children, attributes)) = abbrevs.get(&code) else {
            panic!("unknown abbrev code {code}");
        };
        let mut die = DwarfDie {
            code,
            tag: *tag,
            children: *children,
            name: None,
            low_pc: None,
        };
        for (attribute, form) in attributes {
            match form {
                0x01 => {
                    // DW_FORM_addr, 4-byte addresses in wasm32 DWARF.
                    let value = u64::from(reader.u32());
                    if *attribute == 0x11 {
                        die.low_pc = Some(value);
                    }
                }
                0x05 => {
                    let _ = reader.u16();
                }
                0x06 | 0x17 => {
                    let _ = reader.u32();
                }
                0x0e => {
                    // DW_FORM_strp.
                    let offset = usize::try_from(reader.u32()).expect("offset fits");
                    let mut strings = Reader::new(&sections.strings);
                    let _ = strings.take(offset);
                    if *attribute == 0x03 {
                        die.name = Some(strings.cstr());
                    }
                }
                other => panic!("unsupported DWARF form {other:#x}"),
            }
        }
        dies.push(die);
    }
    assert_eq!(reader.position, unit_end, "unit length covers its DIEs");
    InfoSummary {
        unit_length,
        version,
        abbrev_offset,
        address_size,
        dies,
    }
}

struct LineSummary {
    version: u16,
    opcode_base: u8,
    ends_sequence: bool,
}

fn parse_dwarf_line(bytes: &[u8]) -> LineSummary {
    let mut line = Reader::new(bytes);
    let _ = line.u32();
    let version = line.u16();
    let header_length = line.u32();
    let header_start = line.position;
    let _ = line.u8(); // minimum instruction length
    let _ = line.u8(); // maximum operations per instruction
    let _ = line.u8(); // default is_stmt
    let _ = line.u8(); // line base
    let _ = line.u8(); // line range
    let opcode_base = line.u8();
    for _ in 0..opcode_base - 1 {
        let _ = line.u8();
    }
    while !line.cstr().is_empty() {
        // Include directory entries, terminated by an empty string.
    }
    loop {
        if line.cstr().is_empty() {
            break;
        }
        let _ = line.leb_u32();
        let _ = line.leb_u32();
        let _ = line.leb_u32();
    }
    assert_eq!(
        line.position,
        header_start + usize::try_from(header_length).expect("header fits"),
        "line header length covers its tables"
    );
    let program = line.remaining();
    LineSummary {
        version,
        opcode_base,
        ends_sequence: program.ends_with(&[0x00, 0x01, 0x01]),
    }
}

/// Walks the abbreviation table, the compile unit and the line program.
pub(crate) fn parse_dwarf(sections: &DwarfSections) -> DwarfSummary {
    let abbrevs = parse_dwarf_abbrevs(&sections.abbrev);
    let info = parse_dwarf_info(sections, &abbrevs);
    let line = parse_dwarf_line(&sections.line);
    DwarfSummary {
        version: info.version,
        address_size: info.address_size,
        abbrev_offset: info.abbrev_offset,
        unit_length: info.unit_length,
        dies: info.dies,
        line_version: line.version,
        line_opcode_base: line.opcode_base,
        line_ends_sequence: line.ends_sequence,
    }
}

// ---------------------------------------------------------------------------
// Build id sidecars
// ---------------------------------------------------------------------------

pub(crate) const BUILD_ID_BYTES: usize = 20;

/// First 20 bytes of the module's BLAKE3 digest, as perf build ids are 20 bytes.
pub(crate) fn wasm_build_id(module: &[u8]) -> [u8; BUILD_ID_BYTES] {
    let digest = blake3::hash(module);
    let mut id = [0_u8; BUILD_ID_BYTES];
    id.copy_from_slice(&digest.as_bytes()[..BUILD_ID_BYTES]);
    id
}

/// Lowercase hexadecimal.
pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(text, "{byte:02x}").expect("writing to a String cannot fail");
    }
    text
}

/// Hex decoding, returning `None` for malformed input.
pub(crate) fn unhex(text: &str) -> Option<Vec<u8>> {
    let text = text.trim();
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let high = char::from(pair[0]).to_digit(16)?;
        let low = char::from(pair[1]).to_digit(16)?;
        decoded.push(u8::try_from(high * 16 + low).ok()?);
    }
    Some(decoded)
}

/// Sidecar text matching the module's build id.
pub(crate) fn build_id_sidecar(module: &[u8]) -> String {
    format!("{}\n", hex(&wasm_build_id(module)))
}

/// Sidecar text with one flipped byte: the mismatch negative control.
pub(crate) fn mismatched_build_id_sidecar(module: &[u8]) -> String {
    let mut id = wasm_build_id(module);
    id[0] ^= 0xff;
    format!("{}\n", hex(&id))
}

// ---------------------------------------------------------------------------
// perf map and jit dump fixtures
// ---------------------------------------------------------------------------

/// One executable mapping as written to a `perf-<pid>.map` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WasmMapping {
    pub(crate) start: u64,
    pub(crate) end: u64,
    pub(crate) perms: &'static str,
    pub(crate) offset: u64,
    pub(crate) path: &'static str,
}

pub(crate) const WASM_MAPPINGS: &[WasmMapping] = &[
    WasmMapping {
        start: 0x0040_0000,
        end: 0x0041_0000,
        perms: "r-xp",
        offset: 0,
        path: "/tmp/hotlap/wasm/control.wasm",
    },
    WasmMapping {
        start: 0x0041_0000,
        end: 0x0042_0000,
        perms: "rw-p",
        offset: 0x0001_0000,
        path: "/tmp/hotlap/wasm/control.wasm",
    },
    WasmMapping {
        start: 0x0100_0000,
        end: 0x0101_0000,
        perms: "r-xp",
        offset: 0,
        path: "/memfd:wasm-jit (deleted)",
    },
];

pub(crate) fn perf_map_file_name(pid: u32) -> String {
    format!("perf-{pid}.map")
}

pub(crate) fn jit_dump_file_name(pid: u32) -> String {
    format!("jit-{pid}.dump")
}

/// Renders mappings in the perf map text format.
pub(crate) fn perf_map_text(mappings: &[WasmMapping]) -> String {
    let mut text = String::new();
    for mapping in mappings {
        writeln!(
            text,
            "{:08x}-{:08x} {} {:08x} 00:00 0 {}",
            mapping.start, mapping.end, mapping.perms, mapping.offset, mapping.path
        )
        .expect("writing to a String cannot fail");
    }
    text
}

/// One parsed perf map line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PerfMapEntry {
    pub(crate) start: u64,
    pub(crate) end: u64,
    pub(crate) perms: String,
    pub(crate) offset: u64,
    pub(crate) path: String,
}

/// Parses perf map text, validating every field.
pub(crate) fn parse_perf_map(text: &str) -> Vec<PerfMapEntry> {
    text.lines()
        .map(|line| {
            let mut fields = line.splitn(6, ' ');
            let range = fields.next().expect("address range");
            let (start, end) = range.split_once('-').expect("start-end");
            let perms = fields.next().expect("permissions");
            let offset = fields.next().expect("offset");
            let _dev = fields.next().expect("device");
            let _inode = fields.next().expect("inode");
            let path = fields.next().expect("path");
            PerfMapEntry {
                start: u64::from_str_radix(start, 16).expect("hex start"),
                end: u64::from_str_radix(end, 16).expect("hex end"),
                perms: perms.to_owned(),
                offset: u64::from_str_radix(offset, 16).expect("hex offset"),
                path: path.to_owned(),
            }
        })
        .collect()
}

pub(crate) const JIT_MAGIC: u32 = 0x4a69_5444;
pub(crate) const JIT_VERSION: u32 = 1;
pub(crate) const JIT_HEADER_SIZE: u32 = 40;
pub(crate) const JIT_TIMESTAMP: u64 = 1_700_000_000_000_000;
pub(crate) const JIT_PID: u32 = 4242;
pub(crate) const JIT_TID: u32 = 4243;
pub(crate) const JIT_ELF_MACHINE: u32 = 62; // EM_X86_64, recorded by the synthetic fixture.
pub(crate) const JIT_VMA: u64 = 0x0000_0100_0000;
pub(crate) const JIT_CODE_ADDR: u64 = 0x0000_0100_1000;
pub(crate) const JIT_CODE_SIZE: u64 = 64;

const JIT_CODE_LOAD: u32 = 0;
const JIT_CODE_MOVE: u32 = 1;
const JIT_CODE_DEBUG_INFO: u32 = 2;

fn jit_record(id: u32, payload: &[u8]) -> Vec<u8> {
    let total_size = u32::try_from(16 + payload.len()).expect("record fits in u32");
    let mut record = Vec::with_capacity(usize::try_from(total_size).expect("fits"));
    record.extend_from_slice(&id.to_le_bytes());
    record.extend_from_slice(&total_size.to_le_bytes());
    record.extend_from_slice(&JIT_TIMESTAMP.to_le_bytes());
    record.extend_from_slice(payload);
    record
}

fn jit_code() -> Vec<u8> {
    (0..JIT_CODE_SIZE)
        .map(|index| u8::try_from(index % 251).expect("byte fits"))
        .collect()
}

fn jit_load_payload(name: &str, vma: u64, code_addr: u64, code_index: u64) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&JIT_PID.to_le_bytes());
    payload.extend_from_slice(&JIT_TID.to_le_bytes());
    payload.extend_from_slice(&vma.to_le_bytes());
    payload.extend_from_slice(&code_addr.to_le_bytes());
    payload.extend_from_slice(&JIT_CODE_SIZE.to_le_bytes());
    payload.extend_from_slice(&code_index.to_le_bytes());
    payload.extend_from_slice(name.as_bytes());
    payload.push(0);
    payload.extend(jit_code());
    payload
}

fn jit_move_payload(vma: u64, old_code_addr: u64, code_addr: u64, code_index: u64) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&JIT_PID.to_le_bytes());
    payload.extend_from_slice(&JIT_TID.to_le_bytes());
    payload.extend_from_slice(&vma.to_le_bytes());
    payload.extend_from_slice(&old_code_addr.to_le_bytes());
    payload.extend_from_slice(&code_addr.to_le_bytes());
    payload.extend_from_slice(&JIT_CODE_SIZE.to_le_bytes());
    payload.extend_from_slice(&code_index.to_le_bytes());
    payload
}

fn jit_debug_info_payload(code_addr: u64) -> Vec<u8> {
    let entries = [
        (JIT_CODE_ADDR, 1_u32, 0_u32, "wasm_controls.rs"),
        (JIT_CODE_ADDR + 8, 2, 0, "wasm_controls.rs"),
    ];
    let mut payload = Vec::new();
    payload.extend_from_slice(&JIT_PID.to_le_bytes());
    payload.extend_from_slice(&JIT_TID.to_le_bytes());
    payload.extend_from_slice(&code_addr.to_le_bytes());
    payload.extend_from_slice(
        &u64::try_from(entries.len())
            .expect("entries fit")
            .to_le_bytes(),
    );
    for (address, line, discriminator, name) in entries {
        payload.extend_from_slice(&address.to_le_bytes());
        payload.extend_from_slice(&line.to_le_bytes());
        payload.extend_from_slice(&discriminator.to_le_bytes());
        payload.extend_from_slice(name.as_bytes());
        payload.push(0);
    }
    payload
}

/// A complete jitdump stream with load, move and debug info records.
pub(crate) fn jit_dump_bytes() -> Vec<u8> {
    let mut dump = Vec::new();
    dump.extend_from_slice(&JIT_MAGIC.to_le_bytes());
    dump.extend_from_slice(&JIT_VERSION.to_le_bytes());
    dump.extend_from_slice(&JIT_HEADER_SIZE.to_le_bytes());
    dump.extend_from_slice(&JIT_ELF_MACHINE.to_le_bytes());
    dump.extend_from_slice(&0_u32.to_le_bytes()); // padding
    dump.extend_from_slice(&JIT_PID.to_le_bytes());
    dump.extend_from_slice(&JIT_TIMESTAMP.to_le_bytes());
    dump.extend_from_slice(&0_u64.to_le_bytes()); // flags
    dump.extend(jit_record(
        JIT_CODE_LOAD,
        &jit_load_payload("wasm-function[7]", JIT_VMA, JIT_CODE_ADDR, 0),
    ));
    dump.extend(jit_record(
        JIT_CODE_LOAD,
        &jit_load_payload(
            "wasm-function[3]",
            JIT_VMA + 0x100,
            JIT_CODE_ADDR + 0x100,
            1,
        ),
    ));
    dump.extend(jit_record(
        JIT_CODE_MOVE,
        &jit_move_payload(JIT_VMA, JIT_CODE_ADDR, JIT_CODE_ADDR + 0x200, 0),
    ));
    dump.extend(jit_record(
        JIT_CODE_DEBUG_INFO,
        &jit_debug_info_payload(JIT_CODE_ADDR),
    ));
    dump
}

/// One parsed jitdump record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum JitRecord {
    Load {
        name: String,
        code_addr: u64,
        code_size: u64,
        code_index: u64,
        code_len: usize,
    },
    Move {
        old_code_addr: u64,
        code_addr: u64,
        code_size: u64,
    },
    DebugInfo {
        code_addr: u64,
        entries: Vec<(u64, u32, u32, String)>,
    },
}

/// Parsed jitdump header and records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JitDump {
    pub(crate) version: u32,
    pub(crate) pid: u32,
    pub(crate) elf_machine: u32,
    pub(crate) records: Vec<JitRecord>,
}

/// Parses and validates a jitdump stream, record sizes included.
pub(crate) fn parse_jit_dump(bytes: &[u8]) -> JitDump {
    let mut reader = Reader::new(bytes);
    assert_eq!(reader.u32(), JIT_MAGIC, "jitdump magic");
    let version = reader.u32();
    assert_eq!(reader.u32(), JIT_HEADER_SIZE, "jitdump header size");
    let elf_machine = reader.u32();
    let _padding = reader.u32();
    let pid = reader.u32();
    let _timestamp = reader.u64();
    let _flags = reader.u64();
    let mut records = Vec::new();
    while !reader.remaining().is_empty() {
        let id = reader.u32();
        let record_size = usize::try_from(reader.u32()).expect("record fits in usize");
        let record_start = reader.position - 8;
        let _timestamp = reader.u64();
        let mut payload = Reader::new(reader.take(record_size - 16));
        let record = match id {
            JIT_CODE_LOAD => {
                let _pid = payload.u32();
                let _tid = payload.u32();
                let _vma = payload.u64();
                let code_addr = payload.u64();
                let code_size = payload.u64();
                let code_index = payload.u64();
                let name = payload.cstr();
                JitRecord::Load {
                    name,
                    code_addr,
                    code_size,
                    code_index,
                    code_len: payload.remaining().len(),
                }
            }
            JIT_CODE_MOVE => {
                let _pid = payload.u32();
                let _tid = payload.u32();
                let _vma = payload.u64();
                let old_code_addr = payload.u64();
                let code_addr = payload.u64();
                let code_size = payload.u64();
                let _code_index = payload.u64();
                JitRecord::Move {
                    old_code_addr,
                    code_addr,
                    code_size,
                }
            }
            JIT_CODE_DEBUG_INFO => {
                let _pid = payload.u32();
                let _tid = payload.u32();
                let code_addr = payload.u64();
                let count = payload.u64();
                let mut entries = Vec::new();
                for _ in 0..count {
                    let address = payload.u64();
                    let line = payload.u32();
                    let discriminator = payload.u32();
                    let name = payload.cstr();
                    entries.push((address, line, discriminator, name));
                }
                JitRecord::DebugInfo { code_addr, entries }
            }
            other => panic!("unknown jitdump record id {other}"),
        };
        assert_eq!(
            reader.position,
            record_start + record_size,
            "jitdump record size covers its payload"
        );
        records.push(record);
    }
    JitDump {
        version,
        pid,
        elf_machine,
        records,
    }
}

// ---------------------------------------------------------------------------
// Chrome DevTools cpuprofile, Chrome Trace and Firefox Profiler JSON
// ---------------------------------------------------------------------------

fn json_pretty(value: &serde_json::Value) -> String {
    serde_json::to_string_pretty(value).expect("fixture JSON serializes")
}

/// `DevTools` `.cpuprofile` with a wasm frame and per-sample time deltas.
pub(crate) fn chrome_cpu_profile_json() -> String {
    json_pretty(&serde_json::json!({
        "nodes": [
            {
                "id": 1,
                "callFrame": {
                    "functionName": "(root)",
                    "scriptId": "0",
                    "url": "",
                    "lineNumber": -1,
                    "columnNumber": -1
                },
                "hitCount": 0,
                "children": [2]
            },
            {
                "id": 2,
                "callFrame": {
                    "functionName": "main",
                    "scriptId": "1",
                    "url": "file:///tmp/hotlap/wasm/host.js",
                    "lineNumber": 10,
                    "columnNumber": 0
                },
                "hitCount": 1,
                "children": [3]
            },
            {
                "id": 3,
                "callFrame": {
                    "functionName": "wasm-function[7]",
                    "scriptId": "2",
                    "url": WASM_URL,
                    "lineNumber": 0,
                    "columnNumber": 0
                },
                "hitCount": 3,
                "children": []
            }
        ],
        "startTime": 1_000_000,
        "endTime": 1_003_000,
        "samples": [2, 3, 3, 3, 2],
        "timeDeltas": [0, 100, 200, 300, 400]
    }))
}

/// Chrome Trace with main thread, Web Worker and wasm compilation events.
pub(crate) fn chrome_trace_json() -> String {
    let events = serde_json::json!([
        {
            "args": {"name": "CrBrowserMain"},
            "cat": "__metadata",
            "name": "thread_name",
            "ph": "M",
            "pid": 4242,
            "tid": 1,
            "ts": 0
        },
        {
            "args": {"name": "ThreadPoolForegroundWorker"},
            "cat": "__metadata",
            "name": "thread_name",
            "ph": "M",
            "pid": 4242,
            "tid": 7,
            "ts": 0
        },
        {
            "cat": "toplevel",
            "name": "Profile",
            "ph": "X",
            "pid": 4242,
            "tid": 1,
            "ts": 1000,
            "dur": 500,
            "args": {"data": {}}
        },
        {
            "cat": "v8",
            "name": "v8.wasm.compiledModule",
            "ph": "X",
            "pid": 4242,
            "tid": 1,
            "ts": 1200,
            "dur": 80,
            "args": {"url": WASM_URL, "byteSize": 1024}
        },
        {
            "cat": "v8",
            "name": "v8.wasm.compiledModule",
            "ph": "X",
            "pid": 4242,
            "tid": 7,
            "ts": 1300,
            "dur": 60,
            "args": {"url": WASM_URL}
        },
        {
            "cat": "devtools.timeline",
            "name": "FunctionCall",
            "ph": "X",
            "pid": 4242,
            "tid": 7,
            "ts": 1400,
            "dur": 30,
            "args": {"data": {"functionName": "wasm-function[7]"}}
        }
    ]);
    json_pretty(&serde_json::json!({
        "traceEvents": events,
        "displayTimeUnit": "ms",
        "metadata": {"source": "hotlap-wasm-control"}
    }))
}

/// Firefox Profiler profile with coherent string, func, frame and stack tables.
pub(crate) fn firefox_profile_json() -> String {
    json_pretty(&serde_json::json!({
        "meta": {
            "abi": "aarch64-apple-darwin",
            "interval": 1.0,
            "misc": "hotlap wasm control",
            "platform": "Macintosh",
            "processType": 0,
            "product": "Firefox",
            "stackwalk": 1,
            "version": 24
        },
        "libs": [],
        "pages": [],
        "threads": [{
            "name": "GeckoMain",
            "processType": "tab",
            "pid": "4242",
            "tid": 1,
            "registerTime": 0,
            "unregisterTime": 0,
            "samples": {
                "schema": {"stack": 0, "time": 1, "responsiveness": 2},
                "data": [[1, 0, 0], [2, 1, 0], [3, 2, 0], [4, 3, 0], [2, 4, 0]]
            },
            "stackTable": {
                "schema": {"prefix": 0, "frame": 1},
                "data": [[null, 0], [0, 1], [1, 2], [2, 3], [1, 3]]
            },
            "frameTable": {
                "schema": {
                    "location": 0,
                    "implementation": 1,
                    "line": 2,
                    "column": 3,
                    "category": 4,
                    "subcategory": 5,
                    "innerWindowID": 6
                },
                "data": [
                    [0, null, 0, 0, 0, 0, 0],
                    [1, null, 10, 0, 1, 0, 0],
                    [2, "wasm", 0, 0, 1, 0, 0],
                    [3, "wasm", 0, 0, 1, 0, 0]
                ]
            },
            "funcTable": {
                "schema": {
                    "name": 0,
                    "isJS": 1,
                    "relevantForJS": 2,
                    "resource": 3,
                    "fileName": 4,
                    "lineNumber": 5,
                    "columnNumber": 6
                },
                "data": [
                    [0, false, false, -1, 4, 0, 0],
                    [1, true, true, -1, 4, 10, 0],
                    [2, false, false, -1, 5, 0, 0],
                    [3, false, false, -1, 5, 0, 0]
                ]
            },
            "resourceTable": {
                "schema": {"lib": 0, "name": 1, "host": 2, "type": 3},
                "data": []
            },
            "markers": {
                "schema": {
                    "name": 0,
                    "startTime": 1,
                    "endTime": 2,
                    "phase": 3,
                    "category": 4,
                    "data": 5
                },
                "data": []
            },
            "stringArray": [
                "(root)",
                "main",
                "wasm-function[7]",
                "wasm-function[3]",
                "file:///tmp/hotlap/wasm/host.js",
                WASM_URL
            ]
        }]
    }))
}

/// Folded stacks that alternate host and guest frames.
pub(crate) fn mixed_folded_lines() -> String {
    let lines = [
        "host::main;wasm-function[7];host::callback;wasm-function[3] 42",
        "host::main;wasm-function[7] 7",
        "host::main;host::poll;wasm-function[3] 3",
        "host::main;host::poll;wasm-function[3] 1",
    ];
    let mut folded = lines.join("\n");
    folded.push('\n');
    folded
}

// ---------------------------------------------------------------------------
// Byte reader
// ---------------------------------------------------------------------------

struct Reader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn remaining(&self) -> &'a [u8] {
        &self.bytes[self.position..]
    }

    fn take(&mut self, len: usize) -> &'a [u8] {
        let end = self
            .position
            .checked_add(len)
            .expect("reader offset overflow");
        let slice = self
            .bytes
            .get(self.position..end)
            .expect("unexpected end of fixture");
        self.position = end;
        slice
    }

    fn u8(&mut self) -> u8 {
        self.take(1)[0]
    }

    fn u16(&mut self) -> u16 {
        u16::from_le_bytes(self.take(2).try_into().expect("two bytes"))
    }

    fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.take(4).try_into().expect("four bytes"))
    }

    fn u64(&mut self) -> u64 {
        u64::from_le_bytes(self.take(8).try_into().expect("eight bytes"))
    }

    fn leb_u32(&mut self) -> u32 {
        let mut value = 0_u32;
        let mut shift = 0_u32;
        loop {
            let byte = self.u8();
            value |= u32::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return value;
            }
            shift += 7;
            assert!(shift < 32, "malformed LEB128");
        }
    }

    fn string(&mut self) -> String {
        let len = usize::try_from(self.leb_u32()).expect("string length fits in usize");
        String::from_utf8(self.take(len).to_vec()).expect("string is UTF-8")
    }

    fn cstr(&mut self) -> String {
        let rest = self.remaining();
        let len = rest
            .iter()
            .position(|&byte| byte == 0)
            .expect("unterminated string");
        let text = String::from_utf8(rest[..len].to_vec()).expect("string is UTF-8");
        self.position += len + 1;
        text
    }
}
