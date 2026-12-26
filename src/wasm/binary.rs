//! Bounded parser for the WebAssembly binary format.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Serialize;

use super::WasmSymbolizeError;

const WASM_MAGIC: &[u8; 4] = b"\0asm";
const WASM_VERSION: u32 = 1;
const WASM_COMPONENT_VERSION: u32 = 0x0001_000d;
const COMPONENT_CORE_MODULE_SECTION_ID: u8 = 1;

/// Upper bound on sections in one module.
const MAX_SECTIONS: usize = 4096;
/// Upper bound on functions (defined plus imported) in one module.
const MAX_FUNCTIONS: u32 = 1_000_000;

mod section_id {
    pub const CUSTOM: u8 = 0;
    pub const TYPE: u8 = 1;
    pub const IMPORT: u8 = 2;
    pub const FUNCTION: u8 = 3;
    pub const CODE: u8 = 10;
}

/// A `build_id` custom section value.
///
/// The WebAssembly convention does not fix the payload format, so the raw
/// bytes are kept and normalized to a stable hex string for comparison:
/// ASCII hex payloads are lowercased, everything else is hex-encoded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WasmBuildId {
    /// Raw payload bytes.
    pub raw: Vec<u8>,
    /// Normalized comparison form.
    pub normalized: String,
}

impl WasmBuildId {
    /// Builds an id from the raw custom-section payload.
    #[must_use]
    pub fn from_bytes(raw: &[u8]) -> Self {
        Self {
            raw: raw.to_vec(),
            normalized: normalize_build_id(raw),
        }
    }

    /// Returns the normalized hex form.
    #[must_use]
    pub fn hex(&self) -> &str {
        &self.normalized
    }
}

fn normalize_build_id(raw: &[u8]) -> String {
    let trimmed = raw
        .iter()
        .copied()
        .skip_while(u8::is_ascii_whitespace)
        .collect::<Vec<_>>();
    let trimmed = trimmed
        .iter()
        .rev()
        .copied()
        .skip_while(|byte| byte.is_ascii_whitespace() || *byte == 0)
        .collect::<Vec<_>>();
    let trimmed: Vec<u8> = trimmed.into_iter().rev().collect();
    if !trimmed.is_empty()
        && trimmed.len().is_multiple_of(2)
        && trimmed.iter().all(u8::is_ascii_hexdigit)
    {
        return String::from_utf8_lossy(&trimmed).to_ascii_lowercase();
    }
    let mut hex = String::with_capacity(raw.len() * 2);
    for byte in raw {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// One function body in the code section.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct WasmFunctionInfo {
    /// Index in the WebAssembly function index space (imports first).
    pub index: u32,
    /// Ordinal among defined functions, matching the code section order.
    pub defined_index: u32,
    /// Type index from the function section.
    pub type_index: u32,
    /// Code-section-relative offset of the body contents (after its size).
    pub body_offset: u64,
    /// Size of the body contents in bytes.
    pub body_size: u64,
    /// Code-section-relative offset of the first instruction (after locals).
    pub instructions_offset: u64,
}

impl WasmFunctionInfo {
    /// Returns whether a code-section-relative offset falls inside this body.
    #[must_use]
    pub fn contains(&self, offset: u64) -> bool {
        offset >= self.body_offset && offset < self.body_offset.saturating_add(self.body_size)
    }

    /// Converts a code-section-relative offset to an instruction offset.
    #[must_use]
    pub fn instruction_offset(&self, offset: u64) -> u64 {
        offset.saturating_sub(self.instructions_offset)
    }
}

/// Parsed metadata for one WebAssembly module.
#[derive(Clone, Debug, Default)]
pub struct WasmModuleInfo {
    /// Total input size in bytes.
    pub byte_len: usize,
    /// BLAKE3 hex digest of the whole module.
    pub content_hash: String,
    /// BLAKE3 hex digest of the code section payload.
    pub code_section_hash: String,
    /// Module name from the `name` custom section.
    pub module_name: Option<String>,
    /// `build_id` custom section value.
    pub build_id: Option<WasmBuildId>,
    /// `external_debug_info` custom section value.
    pub external_debug_info: Option<String>,
    /// `sourceMappingURL` custom section value.
    pub source_mapping_url: Option<String>,
    /// Number of imported functions.
    pub imported_functions: u32,
    /// File offset of the code section payload.
    pub code_section_offset: u64,
    /// Size of the code section payload.
    pub code_section_size: u64,
    /// Defined function bodies in code-section order.
    pub functions: Vec<WasmFunctionInfo>,
    /// Function names indexed by function index space.
    pub function_names: Vec<Option<String>>,
    /// Local names: function index -> local index -> name.
    pub local_names: BTreeMap<u32, BTreeMap<u32, String>>,
    /// Embedded DWARF custom sections, keyed by section name (for example
    /// `.debug_info`).
    pub debug_sections: BTreeMap<String, Vec<u8>>,
    /// Whether a `name` custom section was present.
    pub has_name_section: bool,
    /// Whether any embedded DWARF sections were present.
    pub has_dwarf: bool,
    /// Whether DWARF debug information is absent.
    pub stripped: bool,
}

impl WasmModuleInfo {
    /// Finds the defined function containing a code-section-relative offset.
    #[must_use]
    pub fn find_function(&self, offset: u64) -> Option<&WasmFunctionInfo> {
        let next = self
            .functions
            .partition_point(|function| function.body_offset <= offset);
        let function = self.functions.get(next.checked_sub(1)?)?;
        function.contains(offset).then_some(function)
    }

    /// Returns the name recorded in the `name` section for a function index.
    #[must_use]
    pub fn function_name(&self, index: u32) -> Option<&str> {
        self.function_names
            .get(usize::try_from(index).ok()?)?
            .as_deref()
    }

    /// Returns the local name recorded in the `name` section.
    #[must_use]
    pub fn local_name(&self, function: u32, local: u32) -> Option<&str> {
        self.local_names
            .get(&function)?
            .get(&local)
            .map(String::as_str)
    }
}

/// Parses a WebAssembly binary from memory.
///
/// The input is read through a bounded cursor: every length is checked
/// against the remaining bytes before it is used.
///
/// # Errors
///
/// Returns [`WasmSymbolizeError`] when the header, a section, or a name
/// payload is malformed or truncated.
pub fn inspect_wasm_bytes(bytes: &[u8]) -> Result<WasmModuleInfo, WasmSymbolizeError> {
    let mut reader = Reader::new(bytes);
    let magic = reader.read_bytes(4)?;
    if magic != WASM_MAGIC {
        return Err(WasmSymbolizeError::InvalidMagic);
    }
    let version = reader.read_u32_le()?;
    if version == WASM_COMPONENT_VERSION {
        let Some(core_module) = extract_largest_component_core_module(bytes)? else {
            return Err(WasmSymbolizeError::InvalidSection {
                id: COMPONENT_CORE_MODULE_SECTION_ID,
                message: "WebAssembly component contains no embedded core module",
            });
        };
        let mut info = inspect_wasm_bytes(core_module)?;
        info.byte_len = bytes.len();
        info.content_hash = blake3::hash(bytes).to_hex().to_string();
        return Ok(info);
    }
    if version != WASM_VERSION {
        return Err(WasmSymbolizeError::UnsupportedVersion { version });
    }

    let mut info = WasmModuleInfo {
        byte_len: bytes.len(),
        content_hash: blake3::hash(bytes).to_hex().to_string(),
        ..WasmModuleInfo::default()
    };
    let mut names = NameState::default();
    let mut type_indices = Vec::new();
    let mut seen_code = false;
    let mut section_count = 0_usize;

    while reader.remaining() > 0 {
        section_count += 1;
        if section_count > MAX_SECTIONS {
            return Err(WasmSymbolizeError::InvalidSection {
                id: 0,
                message: "too many sections",
            });
        }
        let id = reader.read_u8()?;
        let size = reader.read_var_u32()?;
        let payload_offset = reader.position();
        let payload_len =
            usize::try_from(size).map_err(|_| WasmSymbolizeError::InvalidSection {
                id,
                message: "section size does not fit in memory",
            })?;
        let payload = reader.read_bytes(payload_len)?;
        let mut section = Reader::new(payload);
        match id {
            section_id::CUSTOM => parse_custom_section(&mut info, &mut names, &mut section)?,
            section_id::TYPE => parse_type_section(&mut section)?,
            section_id::IMPORT => {
                info.imported_functions = parse_import_section(&mut section)?;
            }
            section_id::FUNCTION => parse_function_section(&mut section, &mut type_indices)?,
            section_id::CODE => {
                if seen_code {
                    return Err(WasmSymbolizeError::InvalidSection {
                        id,
                        message: "duplicate code section",
                    });
                }
                seen_code = true;
                info.code_section_offset = u64::try_from(payload_offset).unwrap_or(u64::MAX);
                info.code_section_size = u64::try_from(payload_len).unwrap_or(u64::MAX);
                info.code_section_hash = blake3::hash(payload).to_hex().to_string();
                parse_code_section(&mut info, &mut section)?;
            }
            _ => {}
        }
    }

    if !seen_code {
        return Err(WasmSymbolizeError::InvalidSection {
            id: section_id::CODE,
            message: "missing code section",
        });
    }
    if type_indices.len() != info.functions.len() {
        return Err(WasmSymbolizeError::InvalidSection {
            id: section_id::FUNCTION,
            message: "function and code section lengths differ",
        });
    }
    for (function, type_index) in info.functions.iter_mut().zip(type_indices) {
        function.type_index = type_index;
    }

    let name_space = info
        .imported_functions
        .saturating_add(u32::try_from(info.functions.len()).unwrap_or(u32::MAX));
    info.function_names = (0..name_space)
        .map(|index| names.functions.get(&index).cloned())
        .collect();
    info.local_names = names.locals;
    info.module_name = names.module;
    info.has_dwarf = !info.debug_sections.is_empty();
    info.stripped = !info.has_dwarf;
    Ok(info)
}

/// Parses a WebAssembly binary from a file.
///
/// # Errors
///
/// Returns [`WasmSymbolizeError`] when the file cannot be read or the binary
/// is malformed.
pub fn inspect_wasm_path(path: &Path) -> Result<WasmModuleInfo, WasmSymbolizeError> {
    inspect_wasm_bytes(&std::fs::read(path)?)
}

fn extract_largest_component_core_module(
    bytes: &[u8],
) -> Result<Option<&[u8]>, WasmSymbolizeError> {
    let mut reader = Reader::new(bytes);
    let _magic = reader.read_bytes(4)?;
    let _version = reader.read_u32_le()?;
    let mut best: Option<&[u8]> = None;
    let mut section_count = 0_usize;
    while reader.remaining() > 0 {
        section_count += 1;
        if section_count > MAX_SECTIONS {
            return Err(WasmSymbolizeError::InvalidSection {
                id: 0,
                message: "too many component sections",
            });
        }
        let id = reader.read_u8()?;
        let size = reader.read_var_u32()?;
        let len = usize::try_from(size).map_err(|_| WasmSymbolizeError::InvalidSection {
            id,
            message: "component section size does not fit in memory",
        })?;
        let payload = reader.read_bytes(len)?;
        if id == COMPONENT_CORE_MODULE_SECTION_ID
            && payload.len() >= 8
            && &payload[..4] == WASM_MAGIC
            && u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]) == WASM_VERSION
            && best.is_none_or(|prev| payload.len() > prev.len())
        {
            best = Some(payload);
        }
    }
    Ok(best)
}

#[derive(Default)]
struct NameState {
    module: Option<String>,
    functions: BTreeMap<u32, String>,
    locals: BTreeMap<u32, BTreeMap<u32, String>>,
}

fn parse_type_section(section: &mut Reader<'_>) -> Result<(), WasmSymbolizeError> {
    let count = section.read_var_u32()?;
    for _ in 0..count {
        let form = section.read_u8()?;
        if form != 0x60 {
            return Err(WasmSymbolizeError::InvalidSection {
                id: section_id::TYPE,
                message: "expected function type",
            });
        }
        let params = section.read_var_u32()?;
        for _ in 0..params {
            section.read_val_type()?;
        }
        let results = section.read_var_u32()?;
        for _ in 0..results {
            section.read_val_type()?;
        }
    }
    Ok(())
}

fn parse_import_section(section: &mut Reader<'_>) -> Result<u32, WasmSymbolizeError> {
    let count = section.read_var_u32()?;
    if count > MAX_FUNCTIONS {
        return Err(WasmSymbolizeError::InvalidSection {
            id: section_id::IMPORT,
            message: "too many imports",
        });
    }
    let mut functions = 0_u32;
    for _ in 0..count {
        section.read_name()?;
        section.read_name()?;
        match section.read_u8()? {
            0 => {
                section.read_var_u32()?;
                functions = functions.saturating_add(1);
            }
            1 => {
                section.read_val_type()?;
                read_limits(section)?;
            }
            2 => read_limits(section)?,
            3 => {
                section.read_val_type()?;
                section.read_u8()?;
            }
            4 => {
                section.read_u8()?;
                section.read_var_u32()?;
            }
            _ => {
                return Err(WasmSymbolizeError::InvalidSection {
                    id: section_id::IMPORT,
                    message: "unknown import kind",
                });
            }
        }
    }
    Ok(functions)
}

fn read_limits(section: &mut Reader<'_>) -> Result<(), WasmSymbolizeError> {
    let flags = section.read_u8()?;
    let has_max = flags & 0x01 != 0;
    let is_64 = flags & 0x04 != 0;
    if is_64 {
        section.read_var_u64()?;
        if has_max {
            section.read_var_u64()?;
        }
    } else {
        section.read_var_u32()?;
        if has_max {
            section.read_var_u32()?;
        }
    }
    Ok(())
}

fn parse_function_section(
    section: &mut Reader<'_>,
    type_indices: &mut Vec<u32>,
) -> Result<(), WasmSymbolizeError> {
    let count = section.read_var_u32()?;
    if count > MAX_FUNCTIONS {
        return Err(WasmSymbolizeError::InvalidSection {
            id: section_id::FUNCTION,
            message: "too many functions",
        });
    }
    type_indices.reserve(usize::try_from(count).unwrap_or(0));
    for _ in 0..count {
        type_indices.push(section.read_var_u32()?);
    }
    Ok(())
}

fn parse_code_section(
    info: &mut WasmModuleInfo,
    section: &mut Reader<'_>,
) -> Result<(), WasmSymbolizeError> {
    let count = section.read_var_u32()?;
    if count > MAX_FUNCTIONS {
        return Err(WasmSymbolizeError::InvalidSection {
            id: section_id::CODE,
            message: "too many function bodies",
        });
    }
    info.functions.reserve(usize::try_from(count).unwrap_or(0));
    for defined_index in 0..count {
        let body_size = section.read_var_u32()?;
        let body_offset = section.position();
        let body = section.read_bytes(usize::try_from(body_size).map_err(|_| {
            WasmSymbolizeError::InvalidSection {
                id: section_id::CODE,
                message: "function body size does not fit in memory",
            }
        })?)?;
        let mut body_reader = Reader::new(body);
        let local_groups = body_reader.read_var_u32()?;
        // Each group needs at least a count and a value type.
        if usize::try_from(local_groups).unwrap_or(usize::MAX) > body.len() {
            return Err(WasmSymbolizeError::InvalidSection {
                id: section_id::CODE,
                message: "too many local groups",
            });
        }
        for _ in 0..local_groups {
            body_reader.read_var_u32()?;
            body_reader.read_val_type()?;
        }
        let instructions_in_body = body_reader.position();
        info.functions.push(WasmFunctionInfo {
            index: info.imported_functions.saturating_add(defined_index),
            defined_index,
            type_index: 0,
            body_offset: u64::try_from(body_offset).unwrap_or(u64::MAX),
            body_size: u64::from(body_size),
            instructions_offset: u64::try_from(body_offset.saturating_add(instructions_in_body))
                .unwrap_or(u64::MAX),
        });
    }
    if section.remaining() != 0 {
        return Err(WasmSymbolizeError::InvalidSection {
            id: section_id::CODE,
            message: "trailing bytes after function bodies",
        });
    }
    Ok(())
}

fn parse_custom_section(
    info: &mut WasmModuleInfo,
    names: &mut NameState,
    section: &mut Reader<'_>,
) -> Result<(), WasmSymbolizeError> {
    let name = section.read_name()?;
    let payload = section.read_remaining();
    match name.as_str() {
        "name" => {
            info.has_name_section = true;
            parse_name_section(names, payload)?;
        }
        "build_id" => info.build_id = Some(WasmBuildId::from_bytes(payload)),
        "external_debug_info" => info.external_debug_info = Some(parse_debug_name(payload)?),
        "sourceMappingURL" => info.source_mapping_url = Some(parse_debug_name(payload)?),
        _ if name.starts_with(".debug_") => {
            info.debug_sections.insert(name, payload.to_vec());
        }
        _ => {}
    }
    Ok(())
}

fn parse_debug_name(payload: &[u8]) -> Result<String, WasmSymbolizeError> {
    let end = payload
        .iter()
        .rposition(|byte| *byte != 0)
        .map_or(0, |index| index + 1);
    String::from_utf8(payload[..end].to_vec())
        .map_err(|_| WasmSymbolizeError::InvalidUtf8Name { offset: 0 })
}

fn parse_name_section(names: &mut NameState, payload: &[u8]) -> Result<(), WasmSymbolizeError> {
    let mut reader = Reader::new(payload);
    while reader.remaining() > 0 {
        let id = reader.read_u8()?;
        let size = reader.read_var_u32()?;
        let mut sub = reader.read_sub_reader(size)?;
        match id {
            0 => names.module = Some(sub.read_name()?),
            1 => read_name_map(&mut sub, &mut names.functions)?,
            2 => read_indirect_name_map(&mut sub, &mut names.locals)?,
            _ => {}
        }
    }
    Ok(())
}

fn read_name_map(
    reader: &mut Reader<'_>,
    out: &mut BTreeMap<u32, String>,
) -> Result<(), WasmSymbolizeError> {
    let count = reader.read_var_u32()?;
    if usize::try_from(count).unwrap_or(usize::MAX) > reader.remaining() {
        return Err(WasmSymbolizeError::InvalidNameSection(
            "name map count exceeds payload",
        ));
    }
    for _ in 0..count {
        let index = reader.read_var_u32()?;
        let name = reader.read_name()?;
        out.insert(index, name);
    }
    Ok(())
}

fn read_indirect_name_map(
    reader: &mut Reader<'_>,
    out: &mut BTreeMap<u32, BTreeMap<u32, String>>,
) -> Result<(), WasmSymbolizeError> {
    let count = reader.read_var_u32()?;
    if usize::try_from(count).unwrap_or(usize::MAX) > reader.remaining() {
        return Err(WasmSymbolizeError::InvalidNameSection(
            "indirect name map count exceeds payload",
        ));
    }
    for _ in 0..count {
        let index = reader.read_var_u32()?;
        let mut locals = BTreeMap::new();
        read_name_map(reader, &mut locals)?;
        out.insert(index, locals);
    }
    Ok(())
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn position(&self) -> usize {
        self.pos
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn read_u8(&mut self) -> Result<u8, WasmSymbolizeError> {
        let byte = *self
            .data
            .get(self.pos)
            .ok_or(WasmSymbolizeError::Truncated {
                offset: self.pos,
                needed: 1,
                remaining: 0,
            })?;
        self.pos += 1;
        Ok(byte)
    }

    fn read_u32_le(&mut self) -> Result<u32, WasmSymbolizeError> {
        let bytes = self.read_bytes(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], WasmSymbolizeError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or(WasmSymbolizeError::Truncated {
                offset: self.pos,
                needed: len,
                remaining: self.remaining(),
            })?;
        if end > self.data.len() {
            return Err(WasmSymbolizeError::Truncated {
                offset: self.pos,
                needed: len,
                remaining: self.remaining(),
            });
        }
        let bytes = &self.data[self.pos..end];
        self.pos = end;
        Ok(bytes)
    }

    fn read_remaining(&mut self) -> &'a [u8] {
        let bytes = &self.data[self.pos..];
        self.pos = self.data.len();
        bytes
    }

    fn read_sub_reader(&mut self, len: u32) -> Result<Reader<'a>, WasmSymbolizeError> {
        let len = usize::try_from(len).map_err(|_| WasmSymbolizeError::InvalidSection {
            id: 0,
            message: "subsection size does not fit in memory",
        })?;
        Ok(Reader::new(self.read_bytes(len)?))
    }

    fn read_name(&mut self) -> Result<String, WasmSymbolizeError> {
        let offset = self.pos;
        let len = self.read_var_u32()?;
        let bytes = self.read_bytes(usize::try_from(len).unwrap_or(usize::MAX))?;
        String::from_utf8(bytes.to_vec())
            .map_err(|_| WasmSymbolizeError::InvalidUtf8Name { offset })
    }

    fn read_var_u32(&mut self) -> Result<u32, WasmSymbolizeError> {
        let start = self.pos;
        let mut result = 0_u32;
        let mut shift = 0_u32;
        loop {
            let byte = self.read_u8()?;
            if shift == 28 && byte & 0xf0 != 0 {
                return Err(WasmSymbolizeError::InvalidLeb128 { offset: start });
            }
            result |= u32::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(result);
            }
            shift += 7;
            if shift >= 35 {
                return Err(WasmSymbolizeError::InvalidLeb128 { offset: start });
            }
        }
    }

    fn read_val_type(&mut self) -> Result<(), WasmSymbolizeError> {
        let byte = self.read_u8()?;
        // `ref null ht` / `ref ht` carry an s33 heap type; every other value
        // type in a wasm binary is a single byte.
        if byte == 0x63 || byte == 0x64 {
            self.skip_leb_s33()?;
        }
        Ok(())
    }

    fn skip_leb_s33(&mut self) -> Result<(), WasmSymbolizeError> {
        for _ in 0..5 {
            if self.read_u8()? & 0x80 == 0 {
                return Ok(());
            }
        }
        Err(WasmSymbolizeError::InvalidLeb128 { offset: self.pos })
    }

    fn read_var_u64(&mut self) -> Result<u64, WasmSymbolizeError> {
        let start = self.pos;
        let mut result = 0_u64;
        let mut shift = 0_u32;
        loop {
            let byte = self.read_u8()?;
            if shift == 63 && byte & 0xfe != 0 {
                return Err(WasmSymbolizeError::InvalidLeb128 { offset: start });
            }
            result |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(result);
            }
            shift += 7;
            if shift >= 70 {
                return Err(WasmSymbolizeError::InvalidLeb128 { offset: start });
            }
        }
    }
}
