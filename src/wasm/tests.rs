//! Tests for the WebAssembly parser and symbolizer.

#![allow(clippy::cast_possible_truncation)]

use std::collections::BTreeMap;

use gimli::write::{
    Address, AttributeValue, Dwarf, EndianVec, LineProgram, LineString, Sections, Unit,
};
use gimli::{Encoding, Format, LineEncoding, LittleEndian, constants};

use super::binary::{WasmFunctionInfo, inspect_wasm_bytes};
use super::{WasmDebugIndex, WasmDebugStatus, WasmSourceMap, WasmSymbolSource, WasmSymbolizeError};

// ---------------------------------------------------------------------------
// WebAssembly fixture construction
// ---------------------------------------------------------------------------

fn push_leb(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn push_name(out: &mut Vec<u8>, name: &str) {
    push_leb(out, name.len() as u64);
    out.extend_from_slice(name.as_bytes());
}

fn push_section(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
    out.push(id);
    push_leb(out, payload.len() as u64);
    out.extend_from_slice(payload);
}

fn push_custom(out: &mut Vec<u8>, name: &str, payload: &[u8]) {
    let mut body = Vec::new();
    push_name(&mut body, name);
    body.extend_from_slice(payload);
    push_section(out, 0, &body);
}

fn push_subsection(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
    out.push(id);
    push_leb(out, payload.len() as u64);
    out.extend_from_slice(payload);
}

fn name_section_payload(
    module: Option<&str>,
    functions: &[(u32, &str)],
    locals: &[(u32, &[(u32, &str)])],
) -> Vec<u8> {
    let mut payload = Vec::new();
    if let Some(module) = module {
        let mut sub = Vec::new();
        push_name(&mut sub, module);
        push_subsection(&mut payload, 0, &sub);
    }
    if !functions.is_empty() {
        let mut sub = Vec::new();
        push_leb(&mut sub, functions.len() as u64);
        for (index, name) in functions {
            push_leb(&mut sub, u64::from(*index));
            push_name(&mut sub, name);
        }
        push_subsection(&mut payload, 1, &sub);
    }
    if !locals.is_empty() {
        let mut sub = Vec::new();
        push_leb(&mut sub, locals.len() as u64);
        for (function, names) in locals {
            push_leb(&mut sub, u64::from(*function));
            push_leb(&mut sub, names.len() as u64);
            for (index, name) in *names {
                push_leb(&mut sub, u64::from(*index));
                push_name(&mut sub, name);
            }
        }
        push_subsection(&mut payload, 2, &sub);
    }
    payload
}

#[derive(Default)]
struct Fixture {
    import_function: bool,
    module_name: Option<String>,
    function_names: Vec<(u32, String)>,
    local_names: Vec<(u32, Vec<(u32, String)>)>,
    build_id: Option<Vec<u8>>,
    external_debug_info: Option<String>,
    source_mapping_url: Option<String>,
    debug_sections: BTreeMap<String, Vec<u8>>,
    extra_code_functions: u32,
}

impl Fixture {
    fn build(&self) -> Vec<u8> {
        let mut out = b"\0asm".to_vec();
        out.extend_from_slice(&1_u32.to_le_bytes());

        // One function type: () -> ().
        push_section(&mut out, 1, &[1, 0x60, 0, 0]);

        if self.import_function {
            let mut payload = vec![1];
            push_name(&mut payload, "env");
            push_name(&mut payload, "imported");
            payload.push(0);
            payload.push(0);
            push_section(&mut out, 2, &payload);
        }

        let function_count = 2 + self.extra_code_functions;
        let mut functions = vec![function_count as u8];
        functions.extend(std::iter::repeat_n(0_u8, function_count as usize));
        push_section(&mut out, 3, &functions);

        let mut code = vec![function_count as u8];
        for _ in 0..function_count {
            // No locals, eight nops, end.
            let body = [0_u8, 1, 1, 1, 1, 1, 1, 1, 1, 0x0b];
            push_leb(&mut code, body.len() as u64);
            code.extend_from_slice(&body);
        }
        push_section(&mut out, 10, &code);

        let function_names: Vec<(u32, &str)> = self
            .function_names
            .iter()
            .map(|(index, name)| (*index, name.as_str()))
            .collect();
        let local_names: Vec<(u32, Vec<(u32, &str)>)> = self
            .local_names
            .iter()
            .map(|(function, names)| {
                (
                    *function,
                    names
                        .iter()
                        .map(|(index, name)| (*index, name.as_str()))
                        .collect(),
                )
            })
            .collect();
        if self.module_name.is_some() || !function_names.is_empty() || !local_names.is_empty() {
            let payload = name_section_payload(
                self.module_name.as_deref(),
                &function_names,
                &local_names
                    .iter()
                    .map(|(function, names)| (*function, names.as_slice()))
                    .collect::<Vec<_>>(),
            );
            push_custom(&mut out, "name", &payload);
        }
        if let Some(build_id) = &self.build_id {
            push_custom(&mut out, "build_id", build_id);
        }
        if let Some(external) = &self.external_debug_info {
            push_custom(&mut out, "external_debug_info", external.as_bytes());
        }
        if let Some(url) = &self.source_mapping_url {
            push_custom(&mut out, "sourceMappingURL", url.as_bytes());
        }
        for (name, data) in &self.debug_sections {
            push_custom(&mut out, name, data);
        }
        out
    }
}

fn first_defined_function(bytes: &[u8]) -> WasmFunctionInfo {
    let info = inspect_wasm_bytes(bytes).expect("valid wasm");
    info.functions[0].clone()
}

// ---------------------------------------------------------------------------
// DWARF fixture construction
// ---------------------------------------------------------------------------

fn write_dwarf_sections(function: &WasmFunctionInfo) -> BTreeMap<String, Vec<u8>> {
    let encoding = Encoding {
        format: Format::Dwarf32,
        version: 5,
        address_size: 4,
    };
    let function_start = function.instructions_offset;
    let mut line_program = LineProgram::new(
        encoding,
        LineEncoding::default(),
        LineString::String(b"/work".to_vec()),
        None,
        LineString::String(b"src/main.rs".to_vec()),
        None,
    );
    let directory = line_program.default_directory();
    let file = line_program.add_file(LineString::String(b"src/main.rs".to_vec()), directory, None);
    line_program.begin_sequence(Some(Address::Constant(function_start)));
    line_program.row().file = file;
    line_program.row().line = 10;
    line_program.generate_row();
    line_program.row().address_offset = 4;
    line_program.row().line = 11;
    line_program.generate_row();
    line_program.end_sequence(8);

    let mut unit = Unit::new(encoding, line_program);
    let root = unit.root();
    unit.get_mut(root).set(
        constants::DW_AT_name,
        AttributeValue::String(b"main".to_vec()),
    );
    unit.get_mut(root).set(
        constants::DW_AT_comp_dir,
        AttributeValue::String(b"/work".to_vec()),
    );
    unit.get_mut(root)
        .set(constants::DW_AT_stmt_list, AttributeValue::LineProgramRef);

    let outer = unit.add(root, constants::DW_TAG_subprogram);
    unit.get_mut(outer).set(
        constants::DW_AT_name,
        AttributeValue::String(b"demo::outer".to_vec()),
    );
    unit.get_mut(outer).set(
        constants::DW_AT_low_pc,
        AttributeValue::Address(Address::Constant(function_start)),
    );
    unit.get_mut(outer)
        .set(constants::DW_AT_high_pc, AttributeValue::Udata(8));
    unit.get_mut(outer).set(
        constants::DW_AT_decl_file,
        AttributeValue::FileIndex(Some(file)),
    );
    unit.get_mut(outer)
        .set(constants::DW_AT_decl_line, AttributeValue::Udata(1));

    let inner = unit.add(outer, constants::DW_TAG_inlined_subroutine);
    unit.get_mut(inner).set(
        constants::DW_AT_name,
        AttributeValue::String(b"demo::inner".to_vec()),
    );
    unit.get_mut(inner).set(
        constants::DW_AT_low_pc,
        AttributeValue::Address(Address::Constant(function_start + 1)),
    );
    unit.get_mut(inner)
        .set(constants::DW_AT_high_pc, AttributeValue::Udata(2));
    unit.get_mut(inner).set(
        constants::DW_AT_call_file,
        AttributeValue::FileIndex(Some(file)),
    );
    unit.get_mut(inner)
        .set(constants::DW_AT_call_line, AttributeValue::Udata(10));

    let mut dwarf = Dwarf::default();
    dwarf.units.add(unit);
    let mut sections = Sections::new(EndianVec::new(LittleEndian));
    dwarf.write(&mut sections).expect("write DWARF");
    let mut out = BTreeMap::new();
    sections
        .for_each(|id, data| {
            out.insert(id.name().to_owned(), data.slice().to_vec());
            Ok::<(), ()>(())
        })
        .expect("collect DWARF sections");
    out
}

// ---------------------------------------------------------------------------
// Source map fixture construction
// ---------------------------------------------------------------------------

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn encode_vlq(value: i64, out: &mut String) {
    let mut value = if value < 0 {
        ((value.unsigned_abs()) << 1) | 1
    } else {
        value.cast_unsigned() << 1
    };
    loop {
        let mut digit = (value & 0x1f) as u8;
        value >>= 5;
        if value != 0 {
            digit |= 0x20;
        }
        out.push(char::from(BASE64[usize::from(digit)]));
        if value == 0 {
            return;
        }
    }
}

#[derive(Clone, Copy)]
struct MapSegment {
    generated_column: i64,
    source: i64,
    original_line: i64,
    original_column: i64,
    name: Option<i64>,
}

fn encode_mappings(segments: &[MapSegment]) -> String {
    let mut out = String::new();
    let (mut source, mut line, mut column, mut name) = (0_i64, 0_i64, 0_i64, 0_i64);
    let mut generated = 0_i64;
    for (index, segment) in segments.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        encode_vlq(segment.generated_column - generated, &mut out);
        generated = segment.generated_column;
        encode_vlq(segment.source - source, &mut out);
        source = segment.source;
        encode_vlq(segment.original_line - line, &mut out);
        line = segment.original_line;
        encode_vlq(segment.original_column - column, &mut out);
        column = segment.original_column;
        if let Some(segment_name) = segment.name {
            encode_vlq(segment_name - name, &mut out);
            name = segment_name;
        }
    }
    out
}

fn source_map_json(segments: &[MapSegment]) -> String {
    serde_json::json!({
        "version": 3,
        "sources": ["src/lib.rs"],
        "names": ["demo::mapped"],
        "mappings": encode_mappings(segments),
    })
    .to_string()
}

// ---------------------------------------------------------------------------
// Parser tests
// ---------------------------------------------------------------------------

#[test]
fn parses_sections_names_and_function_ranges() {
    let fixture = Fixture {
        import_function: true,
        module_name: Some("demo".to_owned()),
        function_names: vec![
            (0, "env::imported".to_owned()),
            (1, "demo::alpha".to_owned()),
            (2, "demo::beta".to_owned()),
        ],
        local_names: vec![(2, vec![(0, "counter".to_owned())])],
        build_id: Some(b"abc123".to_vec()),
        external_debug_info: Some("demo.debug.wasm".to_owned()),
        source_mapping_url: Some("demo.wasm.map".to_owned()),
        ..Fixture::default()
    };
    let bytes = fixture.build();
    let info = inspect_wasm_bytes(&bytes).expect("parse");

    assert_eq!(info.byte_len, bytes.len());
    assert_eq!(info.module_name.as_deref(), Some("demo"));
    assert_eq!(info.imported_functions, 1);
    assert_eq!(info.functions.len(), 2);
    assert_eq!(info.functions[0].index, 1);
    assert_eq!(info.functions[1].index, 2);
    assert_eq!(info.function_name(0), Some("env::imported"));
    assert_eq!(info.function_name(1), Some("demo::alpha"));
    assert_eq!(info.local_name(2, 0), Some("counter"));
    assert_eq!(
        info.build_id.as_ref().map(super::binary::WasmBuildId::hex),
        Some("abc123")
    );
    assert_eq!(info.external_debug_info.as_deref(), Some("demo.debug.wasm"));
    assert_eq!(info.source_mapping_url.as_deref(), Some("demo.wasm.map"));
    assert!(info.has_name_section);
    assert!(!info.has_dwarf);
    assert!(info.stripped);
    assert_ne!(info.content_hash, "");
    assert_eq!(
        info.code_section_hash,
        blake3::hash(&bytes[code_range(&bytes)])
            .to_hex()
            .to_string()
    );

    let function = &info.functions[0];
    assert!(function.contains(function.instructions_offset));
    assert!(!function.contains(function.body_offset.saturating_sub(1)));
    assert_eq!(
        function.instruction_offset(function.instructions_offset + 2),
        2
    );
    assert_eq!(
        info.find_function(function.instructions_offset + 1)
            .map(|found| found.index),
        Some(1)
    );
    assert!(info.find_function(0).is_none());
}

fn code_range(bytes: &[u8]) -> std::ops::Range<usize> {
    let info = inspect_wasm_bytes(bytes).expect("parse");
    let start = usize::try_from(info.code_section_offset).expect("offset");
    start..start + usize::try_from(info.code_section_size).expect("size")
}

#[test]
fn rejects_bad_magic_version_and_truncation() {
    assert!(matches!(
        inspect_wasm_bytes(b"nope"),
        Err(WasmSymbolizeError::InvalidMagic)
    ));
    let mut version_two = b"\0asm".to_vec();
    version_two.extend_from_slice(&2_u32.to_le_bytes());
    assert!(matches!(
        inspect_wasm_bytes(&version_two),
        Err(WasmSymbolizeError::UnsupportedVersion { version: 2 })
    ));

    let valid = Fixture::default().build();
    for len in [10, valid.len() - 1] {
        assert!(
            matches!(
                inspect_wasm_bytes(&valid[..len]),
                Err(WasmSymbolizeError::Truncated { .. })
            ),
            "truncation at {len} should fail"
        );
    }
}

#[test]
fn rejects_invalid_leb128() {
    let mut bytes = b"\0asm".to_vec();
    bytes.extend_from_slice(&1_u32.to_le_bytes());
    bytes.extend_from_slice(&[1, 0x80, 0x80, 0x80, 0x80, 0x80]);
    assert!(matches!(
        inspect_wasm_bytes(&bytes),
        Err(WasmSymbolizeError::InvalidLeb128 { .. })
    ));
}

// ---------------------------------------------------------------------------
// DWARF tests
// ---------------------------------------------------------------------------

#[test]
fn resolves_inline_chain_and_source_location_from_dwarf() {
    let base = Fixture {
        import_function: true,
        ..Fixture::default()
    }
    .build();
    let function = first_defined_function(&base);
    let debug_sections = write_dwarf_sections(&function);
    assert!(
        debug_sections.values().any(|data| !data.is_empty()),
        "DWARF fixture should contain data: {:?}",
        debug_sections.keys().collect::<Vec<_>>()
    );
    let bytes = Fixture {
        import_function: true,
        debug_sections,
        ..Fixture::default()
    }
    .build();
    let info = inspect_wasm_bytes(&bytes).expect("parse");
    assert!(info.has_dwarf);
    assert!(!info.stripped);
    assert!(info.debug_sections.contains_key(".debug_info"));
    assert!(info.debug_sections.contains_key(".debug_line"));

    let index = WasmDebugIndex::from_module(info).expect("index");
    let probe = function.instructions_offset + 1;
    let frame = index.symbolize(probe);
    assert_eq!(frame.function_index, Some(1));
    assert_eq!(frame.raw, "func[1]+0x1");
    assert_eq!(frame.function.as_deref(), Some("demo::outer"));
    assert_eq!(frame.inline_chain.len(), 1);
    assert_eq!(frame.inline_chain[0].function, "demo::inner");
    let location = frame.location.as_ref().expect("location");
    assert!(location.file.ends_with("main.rs"), "{location}");
    assert_eq!(location.line, Some(10));
    assert_eq!(frame.source, WasmSymbolSource::Dwarf);
    assert_eq!(frame.inline_depth(), 1);

    // A probe outside the inlined range still resolves the containing function.
    let outer = index.symbolize(function.instructions_offset + 5);
    assert_eq!(outer.function.as_deref(), Some("demo::outer"));
    assert_eq!(outer.inline_chain, []);
    assert_eq!(outer.location.as_ref().and_then(|loc| loc.line), Some(11));
}

#[test]
fn dwarf_missing_is_reported_but_name_section_still_resolves() {
    let bytes = Fixture {
        function_names: vec![(0, "demo::named".to_owned())],
        ..Fixture::default()
    }
    .build();
    let index = WasmDebugIndex::from_bytes(&bytes).expect("index");
    let status = index.status();
    assert!(status.stripped);
    assert!(status.missing_dwarf);
    assert!(!status.missing_name_section);
    let function = index.module().functions[0].clone();
    let frame = index.symbolize(function.instructions_offset);
    assert_eq!(frame.function.as_deref(), Some("demo::named"));
    assert_eq!(frame.source, WasmSymbolSource::NameSection);
    assert!(frame.location.is_none());
}

// ---------------------------------------------------------------------------
// Source map tests
// ---------------------------------------------------------------------------

#[test]
fn source_map_vlq_decoding_and_lookup() {
    let json = serde_json::json!({
        "version": 3,
        "sourceRoot": "/root",
        "sources": ["src/lib.rs"],
        "names": ["mapped"],
        "mappings": encode_mappings(&[
            MapSegment { generated_column: 4, source: 0, original_line: 2, original_column: 1, name: Some(0) },
            MapSegment { generated_column: 10, source: 0, original_line: 3, original_column: 3, name: None },
        ]),
    })
    .to_string();
    let map = WasmSourceMap::from_json(&json).expect("parse map");
    assert_eq!(map.version, 3);
    assert_eq!(map.source(0).as_deref(), Some("/root/src/lib.rs"));
    assert_eq!(map.name(0), Some("mapped"));
    let segment = map.lookup_offset(6).expect("segment");
    assert_eq!(segment.generated_column, 4);
    assert_eq!(segment.original_line, 2);
    assert_eq!(segment.name, Some(0));
    assert_eq!(map.lookup_offset(12).expect("segment").generated_column, 10);
    assert!(map.lookup_offset(2).is_none());
}

#[test]
fn source_map_is_used_when_dwarf_is_absent() {
    let bytes = Fixture::default().build();
    let function = first_defined_function(&bytes);
    let offset = function.instructions_offset + 1;
    let json = source_map_json(&[MapSegment {
        generated_column: i64::try_from(offset).expect("offset"),
        source: 0,
        original_line: 5,
        original_column: 2,
        name: Some(0),
    }]);
    let map = WasmSourceMap::from_json(&json).expect("parse map");
    let index = WasmDebugIndex::from_bytes(&bytes)
        .expect("index")
        .with_source_map(map);
    assert!(index.status().has_source_map);
    let frame = index.symbolize(offset);
    assert_eq!(frame.function.as_deref(), Some("demo::mapped"));
    let location = frame.location.as_ref().expect("location");
    assert_eq!(location.file, "src/lib.rs");
    assert_eq!(location.line, Some(6));
    assert_eq!(location.column, Some(3));
    assert_eq!(frame.source, WasmSymbolSource::SourceMap);
}

#[test]
fn source_map_rejects_bad_version_and_truncated_vlq() {
    let bad_version = serde_json::json!({"version": 2, "mappings": ""}).to_string();
    assert!(matches!(
        WasmSourceMap::from_json(&bad_version),
        Err(WasmSymbolizeError::InvalidSourceMap(_))
    ));
    let truncated = serde_json::json!({"version": 3, "mappings": "g"}).to_string();
    assert!(matches!(
        WasmSourceMap::from_json(&truncated),
        Err(WasmSymbolizeError::InvalidSourceMap(_))
    ));
    assert!(matches!(
        WasmSourceMap::from_json("not json"),
        Err(WasmSymbolizeError::SourceMapJson(_))
    ));
}

// ---------------------------------------------------------------------------
// Sidecar tests
// ---------------------------------------------------------------------------

#[test]
fn sidecar_with_matching_build_id_is_loaded() {
    let main = Fixture {
        build_id: Some(b"deadbeef".to_vec()),
        ..Fixture::default()
    }
    .build();
    let function = first_defined_function(&main);
    let sidecar = Fixture {
        build_id: Some(b"deadbeef".to_vec()),
        debug_sections: write_dwarf_sections(&function),
        ..Fixture::default()
    }
    .build();
    let index = WasmDebugIndex::from_bytes(&main)
        .expect("index")
        .with_sidecar_bytes(&sidecar)
        .expect("matching sidecar");
    assert!(index.status().sidecar_loaded);
    assert!(!index.status().stripped);
    assert!(!index.status().missing_dwarf);
    let frame = index.symbolize(function.instructions_offset + 1);
    assert_eq!(frame.function.as_deref(), Some("demo::outer"));
    assert_eq!(frame.source, WasmSymbolSource::Dwarf);
}

#[test]
fn sidecar_with_mismatched_build_id_is_rejected() {
    let main = Fixture {
        build_id: Some(b"deadbeef".to_vec()),
        ..Fixture::default()
    }
    .build();
    let sidecar = Fixture {
        build_id: Some(b"feedface".to_vec()),
        debug_sections: write_dwarf_sections(&first_defined_function(&main)),
        ..Fixture::default()
    }
    .build();
    let error = WasmDebugIndex::from_bytes(&main)
        .expect("index")
        .with_sidecar_bytes(&sidecar)
        .expect_err("mismatched sidecar");
    assert!(matches!(
        error,
        WasmSymbolizeError::SidecarMismatch {
            field: "build_id",
            ..
        }
    ));
}

#[test]
fn sidecar_without_build_ids_uses_code_section_hash() {
    let main = Fixture::default().build();
    let function = first_defined_function(&main);
    let matching = Fixture {
        debug_sections: write_dwarf_sections(&function),
        ..Fixture::default()
    }
    .build();
    WasmDebugIndex::from_bytes(&main)
        .expect("index")
        .with_sidecar_bytes(&matching)
        .expect("matching code section");

    let different = Fixture {
        extra_code_functions: 1,
        debug_sections: write_dwarf_sections(&function),
        ..Fixture::default()
    }
    .build();
    let error = WasmDebugIndex::from_bytes(&main)
        .expect("index")
        .with_sidecar_bytes(&different)
        .expect_err("different code section");
    assert!(matches!(
        error,
        WasmSymbolizeError::SidecarMismatch {
            field: "code section BLAKE3",
            ..
        }
    ));
}

#[test]
fn sidecar_without_debug_data_is_rejected() {
    let main = Fixture {
        build_id: Some(b"abc".to_vec()),
        ..Fixture::default()
    }
    .build();
    let sidecar = Fixture {
        build_id: Some(b"abc".to_vec()),
        ..Fixture::default()
    }
    .build();
    let error = WasmDebugIndex::from_bytes(&main)
        .expect("index")
        .with_sidecar_bytes(&sidecar)
        .expect_err("no debug data");
    assert!(matches!(error, WasmSymbolizeError::NoDebugData));
}

// ---------------------------------------------------------------------------
// Stripped negative control
// ---------------------------------------------------------------------------

#[test]
fn stripped_module_keeps_raw_frames() {
    let bytes = Fixture::default().build();
    let index = WasmDebugIndex::from_bytes(&bytes).expect("index");
    let status: &WasmDebugStatus = index.status();
    assert!(status.stripped);
    assert!(status.missing_dwarf);
    assert!(status.missing_name_section);
    assert!(!status.has_dwarf);
    assert!(!status.has_name_section);
    let function = index.module().functions[0].clone();
    let frame = index.symbolize(function.instructions_offset + 2);
    assert_eq!(frame.raw, "func[0]+0x2");
    assert_eq!(frame.function_index, Some(0));
    assert!(frame.function.is_none());
    assert!(frame.demangled.is_none());
    assert_eq!(frame.inline_chain, []);
    assert!(frame.location.is_none());
    assert_eq!(frame.source, WasmSymbolSource::None);
    assert_eq!(frame.render(), "func[0]+0x2");
}

#[test]
fn component_model_unwraps_largest_embedded_core_module() {
    let small_core = Fixture::default().build();
    let large_core = Fixture {
        module_name: Some("component_core".to_owned()),
        function_names: vec![(0, "comp::hot".to_owned())],
        ..Fixture::default()
    }
    .build();
    assert!(large_core.len() > small_core.len());

    let mut component = b"\0asm\x0d\x00\x01\x00".to_vec();
    for core in [&small_core, &large_core] {
        component.push(1); // core:module section
        push_leb(&mut component, core.len() as u64);
        component.extend_from_slice(core);
    }

    let info = inspect_wasm_bytes(&component).expect("component inspects");
    assert_eq!(info.byte_len, component.len());
    assert_eq!(info.module_name.as_deref(), Some("component_core"));
    assert_eq!(info.function_name(0), Some("comp::hot"));
}
