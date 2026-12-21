//! Bytecode-offset resolution over DWARF and Source Map v3 debug data.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::rc::Rc;

use addr2line::gimli;
use serde::Serialize;

use super::binary::{WasmModuleInfo, inspect_wasm_bytes, inspect_wasm_path};
use super::sourcemap::WasmSourceMap;
use super::{WasmSourceLocation, WasmSymbolizeError};

/// Owning reader over shared section bytes.
///
/// `addr2line` 0.26 is built against gimli 0.33 without the `endian-reader`
/// feature, so `EndianRcSlice` is unavailable. Implementing the small
/// `Reader` surface over an `Rc<[u8]>` keeps the parsed DWARF context owned
/// by the index, with no borrow of the input and no memory mapping.
#[derive(Clone, Debug)]
struct WasmReader {
    data: Rc<[u8]>,
    start: usize,
    end: usize,
}

impl WasmReader {
    fn new(data: Rc<[u8]>) -> Self {
        let end = data.len();
        Self {
            data,
            start: 0,
            end,
        }
    }

    fn remaining(&self) -> usize {
        self.end.saturating_sub(self.start)
    }
}

impl gimli::Reader for WasmReader {
    type Endian = gimli::LittleEndian;
    type Offset = usize;

    fn endian(&self) -> Self::Endian {
        gimli::LittleEndian
    }

    fn len(&self) -> usize {
        self.remaining()
    }

    fn empty(&mut self) {
        self.start = self.end;
    }

    fn truncate(&mut self, len: usize) -> Result<(), gimli::Error> {
        if self.remaining() < len {
            return Err(gimli::Error::UnexpectedEof(self.offset_id()));
        }
        self.end = self.start + len;
        Ok(())
    }

    fn offset_from(&self, base: &Self) -> usize {
        self.start.saturating_sub(base.start)
    }

    fn offset_id(&self) -> gimli::ReaderOffsetId {
        let pointer = self.data.as_ptr() as usize;
        gimli::ReaderOffsetId(u64::try_from(pointer.saturating_add(self.start)).unwrap_or(u64::MAX))
    }

    fn lookup_offset_id(&self, id: gimli::ReaderOffsetId) -> Option<usize> {
        let base = u64::try_from(self.data.as_ptr() as usize).ok()?;
        let start = base.checked_add(u64::try_from(self.start).ok()?)?;
        let end = start.checked_add(u64::try_from(self.remaining()).ok()?)?;
        if id.0 < start || id.0 > end {
            return None;
        }
        usize::try_from(id.0.checked_sub(base)?).ok()
    }

    fn find(&self, byte: u8) -> Result<usize, gimli::Error> {
        self.data[self.start..self.end]
            .iter()
            .position(|candidate| *candidate == byte)
            .ok_or_else(|| gimli::Error::UnexpectedEof(self.offset_id()))
    }

    fn skip(&mut self, len: usize) -> Result<(), gimli::Error> {
        if self.remaining() < len {
            return Err(gimli::Error::UnexpectedEof(self.offset_id()));
        }
        self.start += len;
        Ok(())
    }

    fn split(&mut self, len: usize) -> Result<Self, gimli::Error> {
        if self.remaining() < len {
            return Err(gimli::Error::UnexpectedEof(self.offset_id()));
        }
        let split = Self {
            data: Rc::clone(&self.data),
            start: self.start,
            end: self.start + len,
        };
        self.start += len;
        Ok(split)
    }

    fn to_slice(&self) -> Result<Cow<'_, [u8]>, gimli::Error> {
        Ok(Cow::Borrowed(&self.data[self.start..self.end]))
    }

    fn to_string(&self) -> Result<Cow<'_, str>, gimli::Error> {
        std::str::from_utf8(&self.data[self.start..self.end])
            .map(Cow::Borrowed)
            .map_err(|_| gimli::Error::BadUtf8)
    }

    fn to_string_lossy(&self) -> Result<Cow<'_, str>, gimli::Error> {
        Ok(String::from_utf8_lossy(&self.data[self.start..self.end]))
    }

    fn read_slice(&mut self, buf: &mut [u8]) -> Result<(), gimli::Error> {
        if self.remaining() < buf.len() {
            return Err(gimli::Error::UnexpectedEof(self.offset_id()));
        }
        buf.copy_from_slice(&self.data[self.start..self.start + buf.len()]);
        self.start += buf.len();
        Ok(())
    }
}

/// Where a resolved frame's information came from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WasmSymbolSource {
    /// Nothing beyond the raw `func[N]+0xOFFSET` frame was available.
    #[default]
    None,
    /// Only the `name` custom section matched.
    NameSection,
    /// DWARF (embedded or from a verified sidecar) matched.
    Dwarf,
    /// A Source Map v3 segment matched.
    SourceMap,
}

/// Diagnostics describing the debug information available to an index.
///
/// This is a flat report of independent capabilities, so several booleans
/// are intentional.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WasmDebugStatus {
    /// No embedded DWARF is available.
    pub stripped: bool,
    /// Embedded or sidecar DWARF is available.
    pub has_dwarf: bool,
    /// A Source Map v3 document is attached.
    pub has_source_map: bool,
    /// A `name` custom section is present.
    pub has_name_section: bool,
    /// A `build_id` custom section is present.
    pub has_build_id: bool,
    /// DWARF is absent, so only name/source-map data can resolve frames.
    pub missing_dwarf: bool,
    /// The `name` custom section is absent.
    pub missing_name_section: bool,
    /// A verified external debug sidecar was loaded.
    pub sidecar_loaded: bool,
    /// Human-readable notes about fallbacks and sidecars.
    pub notes: Vec<String>,
}

impl Default for WasmDebugStatus {
    fn default() -> Self {
        Self {
            stripped: true,
            has_dwarf: false,
            has_source_map: false,
            has_name_section: false,
            has_build_id: false,
            missing_dwarf: true,
            missing_name_section: true,
            sidecar_loaded: false,
            notes: Vec::new(),
        }
    }
}

impl WasmDebugStatus {
    fn from_module(module: &WasmModuleInfo) -> Self {
        Self {
            stripped: !module.has_dwarf,
            has_dwarf: module.has_dwarf,
            has_source_map: false,
            has_name_section: module.has_name_section,
            has_build_id: module.build_id.is_some(),
            missing_dwarf: !module.has_dwarf,
            missing_name_section: !module.has_name_section,
            sidecar_loaded: false,
            notes: Vec::new(),
        }
    }
}

/// One inline frame in a resolved call chain, innermost first.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct WasmInlineFrame {
    /// Raw function name.
    pub function: String,
    /// Demangled Rust/C++ name, when it differs from `function`.
    pub demangled: Option<String>,
    /// Source location of the inline frame.
    pub location: Option<WasmSourceLocation>,
}

/// A resolved WebAssembly bytecode offset.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct WasmResolvedFrame {
    /// Always-present raw frame, such as `func[3]+0x12`.
    pub raw: String,
    /// Function index in the WebAssembly function index space.
    pub function_index: Option<u32>,
    /// Offset from the first instruction of the function.
    pub function_offset: Option<u64>,
    /// Name of the containing (outermost) function.
    pub function: Option<String>,
    /// Demangled Rust/C++ form of [`Self::function`], when different.
    pub demangled: Option<String>,
    /// Inline chain, innermost first, excluding the containing function.
    pub inline_chain: Vec<WasmInlineFrame>,
    /// Best source location, innermost first.
    pub location: Option<WasmSourceLocation>,
    /// Where the resolved fields came from.
    pub source: WasmSymbolSource,
}

impl WasmResolvedFrame {
    /// Renders the frame as `function at file:line:col`, falling back to the
    /// raw frame when nothing resolved.
    #[must_use]
    pub fn render(&self) -> String {
        let name = self
            .demangled
            .as_deref()
            .or(self.function.as_deref())
            .unwrap_or(&self.raw);
        match &self.location {
            Some(location) => format!("{name} at {location}"),
            None => name.to_owned(),
        }
    }

    /// Number of inline frames between the probe and the containing function.
    #[must_use]
    pub fn inline_depth(&self) -> usize {
        self.inline_chain.len()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct OwnedFrame {
    function: Option<String>,
    demangled: Option<String>,
    location: Option<WasmSourceLocation>,
}

/// A reusable index that resolves code-section-relative offsets for one
/// WebAssembly module.
pub struct WasmDebugIndex {
    module: WasmModuleInfo,
    dwarf: Option<addr2line::Context<WasmReader>>,
    source_map: Option<WasmSourceMap>,
    status: WasmDebugStatus,
}

impl fmt::Debug for WasmDebugIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WasmDebugIndex")
            .field("module", &self.module)
            .field("status", &self.status)
            .field("has_source_map", &self.source_map.is_some())
            .finish_non_exhaustive()
    }
}

impl WasmDebugIndex {
    /// Builds an index from a parsed module, loading embedded DWARF if present.
    ///
    /// # Errors
    ///
    /// Returns [`WasmSymbolizeError`] when embedded DWARF sections are
    /// malformed.
    pub fn from_module(module: WasmModuleInfo) -> Result<Self, WasmSymbolizeError> {
        let dwarf = build_dwarf_context(&module.debug_sections)?;
        let status = WasmDebugStatus::from_module(&module);
        Ok(Self {
            module,
            dwarf,
            source_map: None,
            status,
        })
    }

    /// Parses and indexes a WebAssembly binary from memory.
    ///
    /// # Errors
    ///
    /// Returns [`WasmSymbolizeError`] when the binary or its DWARF is
    /// malformed.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, WasmSymbolizeError> {
        Self::from_module(inspect_wasm_bytes(bytes)?)
    }

    /// Parses and indexes a WebAssembly binary from a file.
    ///
    /// # Errors
    ///
    /// Returns [`WasmSymbolizeError`] when the file cannot be read or the
    /// binary or its DWARF is malformed.
    pub fn from_path(path: &Path) -> Result<Self, WasmSymbolizeError> {
        Self::from_module(inspect_wasm_path(path)?)
    }

    /// Attaches a Source Map v3 document used when DWARF cannot resolve a
    /// location.
    #[must_use]
    pub fn with_source_map(mut self, source_map: WasmSourceMap) -> Self {
        self.status.has_source_map = true;
        self.source_map = Some(source_map);
        self
    }

    /// Loads an unstripped debug sidecar and rebuilds DWARF from it.
    ///
    /// The sidecar must carry the same `build_id`, or, when either side has no
    /// build id, the same code-section BLAKE3 hash.
    ///
    /// # Errors
    ///
    /// Returns [`WasmSymbolizeError`] when the sidecar is malformed, does not
    /// match this module, or carries no debug information.
    pub fn with_sidecar_bytes(mut self, bytes: &[u8]) -> Result<Self, WasmSymbolizeError> {
        let sidecar = inspect_wasm_bytes(bytes)?;
        let verified_by = verify_sidecar(&self.module, &sidecar)?;
        let dwarf =
            build_dwarf_context(&sidecar.debug_sections)?.ok_or(WasmSymbolizeError::NoDebugData)?;
        for (index, name) in sidecar.function_names.iter().enumerate() {
            if let Some(slot) = self.module.function_names.get_mut(index)
                && slot.is_none()
            {
                slot.clone_from(name);
            }
        }
        if self.module.module_name.is_none() {
            self.module.module_name = sidecar.module_name;
        }
        self.module.has_name_section |= sidecar.has_name_section;
        self.dwarf = Some(dwarf);
        self.status.has_dwarf = true;
        self.status.stripped = false;
        self.status.missing_dwarf = false;
        self.status.has_name_section = self.module.has_name_section;
        self.status.missing_name_section = !self.module.has_name_section;
        self.status.sidecar_loaded = true;
        self.status
            .notes
            .push(format!("loaded debug sidecar verified by {verified_by}"));
        Ok(self)
    }

    /// Loads an unstripped debug sidecar from a file.
    ///
    /// # Errors
    ///
    /// Returns [`WasmSymbolizeError`] when the file cannot be read or
    /// [`Self::with_sidecar_bytes`] rejects it.
    pub fn with_sidecar_path(self, path: &Path) -> Result<Self, WasmSymbolizeError> {
        self.with_sidecar_bytes(&std::fs::read(path)?)
    }

    /// Returns the parsed module metadata.
    #[must_use]
    pub fn module(&self) -> &WasmModuleInfo {
        &self.module
    }

    /// Returns the current diagnostics.
    #[must_use]
    pub fn status(&self) -> &WasmDebugStatus {
        &self.status
    }

    /// Returns the attached source map, if any.
    #[must_use]
    pub fn source_map(&self) -> Option<&WasmSourceMap> {
        self.source_map.as_ref()
    }

    /// Resolves a code-section-relative bytecode offset.
    ///
    /// The returned frame always carries the raw `func[N]+0xOFFSET` form; name,
    /// inline chain, and location fields are filled in as available. DWARF
    /// lookup errors degrade to the raw frame instead of failing the call.
    #[must_use]
    pub fn symbolize(&self, offset: u64) -> WasmResolvedFrame {
        let function = self.module.find_function(offset);
        let function_index = function.map(|function| function.index);
        let function_offset = function.map(|function| function.instruction_offset(offset));
        let raw = match (function_index, function_offset) {
            (Some(index), Some(function_offset)) => {
                format!("func[{index}]+0x{function_offset:x}")
            }
            _ => format!("wasm+0x{offset:x}"),
        };
        let name_section_name = function_index
            .and_then(|index| self.module.function_name(index))
            .map(ToOwned::to_owned);
        let mut frame = WasmResolvedFrame {
            raw,
            function_index,
            function_offset,
            demangled: name_section_name.as_deref().and_then(demangle_name),
            function: name_section_name,
            source: if self.module.function_names.iter().any(Option::is_some) {
                WasmSymbolSource::NameSection
            } else {
                WasmSymbolSource::None
            },
            ..WasmResolvedFrame::default()
        };

        if let Some(dwarf) = &self.dwarf
            && let Ok(frames) = load_dwarf_frames(dwarf, offset)
        {
            apply_dwarf_frames(&mut frame, &frames);
        }
        if frame.location.is_none() {
            self.apply_source_map(&mut frame, offset);
        }
        frame
    }

    /// Resolves many offsets in order.
    #[must_use]
    pub fn symbolize_all(&self, offsets: &[u64]) -> Vec<WasmResolvedFrame> {
        offsets
            .iter()
            .map(|offset| self.symbolize(*offset))
            .collect()
    }

    fn apply_source_map(&self, frame: &mut WasmResolvedFrame, offset: u64) {
        let Some(source_map) = &self.source_map else {
            return;
        };
        let Some(segment) = source_map.lookup_offset(offset) else {
            return;
        };
        if frame.function.is_none()
            && let Some(name) = segment.name.and_then(|index| source_map.name(index))
        {
            frame.function = Some(name.to_owned());
            frame.demangled = demangle_name(name);
        }
        if let Some(source) = segment.source {
            frame.location = WasmSourceLocation::new(
                source_map.source(source),
                Some(segment.original_line.saturating_add(1)),
                Some(segment.original_column.saturating_add(1)),
            );
            if frame.location.is_some() {
                frame.source = WasmSymbolSource::SourceMap;
            }
        }
    }
}

fn verify_sidecar(
    module: &WasmModuleInfo,
    sidecar: &WasmModuleInfo,
) -> Result<&'static str, WasmSymbolizeError> {
    if let (Some(expected), Some(actual)) = (&module.build_id, &sidecar.build_id) {
        if expected.normalized != actual.normalized {
            return Err(WasmSymbolizeError::SidecarMismatch {
                field: "build_id",
                expected: expected.normalized.clone(),
                actual: actual.normalized.clone(),
            });
        }
        return Ok("build_id");
    }
    if module.code_section_hash != sidecar.code_section_hash {
        return Err(WasmSymbolizeError::SidecarMismatch {
            field: "code section BLAKE3",
            expected: module.code_section_hash.clone(),
            actual: sidecar.code_section_hash.clone(),
        });
    }
    Ok("code section BLAKE3")
}

fn build_dwarf_context(
    sections: &BTreeMap<String, Vec<u8>>,
) -> Result<Option<addr2line::Context<WasmReader>>, WasmSymbolizeError> {
    if sections.is_empty() {
        return Ok(None);
    }
    let owned: BTreeMap<String, Rc<[u8]>> = sections
        .iter()
        .map(|(name, data)| (name.clone(), Rc::from(data.as_slice())))
        .collect();
    let mut dwarf = gimli::Dwarf::load(|id| -> Result<WasmReader, WasmSymbolizeError> {
        let key = id.name();
        let data = owned.get(key).cloned().unwrap_or_else(|| Rc::from(&[][..]));
        Ok(WasmReader::new(data))
    })?;
    dwarf.populate_abbreviations_cache(gimli::AbbreviationsCacheStrategy::Duplicates);
    let context = addr2line::Context::from_dwarf(dwarf)?;
    Ok(Some(context))
}

fn load_dwarf_frames(
    dwarf: &addr2line::Context<WasmReader>,
    probe: u64,
) -> Result<Vec<OwnedFrame>, gimli::Error> {
    let mut iter = dwarf.find_frames(probe).skip_all_loads()?;
    let mut frames = Vec::new();
    while let Some(frame) = iter.next()? {
        let (function, demangled) = match &frame.function {
            Some(name) => {
                let raw = name.raw_name().ok().map(Cow::into_owned);
                let demangled = name
                    .demangle()
                    .ok()
                    .map(Cow::into_owned)
                    .filter(|demangled| Some(demangled.as_str()) != raw.as_deref());
                (raw, demangled)
            }
            None => (None, None),
        };
        let location = frame.location.and_then(|location| {
            WasmSourceLocation::new(
                location.file.map(ToOwned::to_owned),
                location.line,
                location.column,
            )
        });
        frames.push(OwnedFrame {
            function,
            demangled,
            location,
        });
    }
    Ok(frames)
}

fn apply_dwarf_frames(frame: &mut WasmResolvedFrame, frames: &[OwnedFrame]) {
    if frames.is_empty() {
        return;
    }
    if let Some(outer) = frames.iter().rev().find(|frame| frame.function.is_some()) {
        frame.function.clone_from(&outer.function);
        frame.demangled.clone_from(&outer.demangled);
    }
    if let Some(location) = frames.iter().find_map(|frame| frame.location.clone()) {
        frame.location = Some(location);
    }
    frame.source = WasmSymbolSource::Dwarf;
    let inline = frames.len().saturating_sub(1);
    frame.inline_chain = frames[..inline]
        .iter()
        .filter_map(|frame| {
            Some(WasmInlineFrame {
                function: frame.function.clone()?,
                demangled: frame.demangled.clone(),
                location: frame.location.clone(),
            })
        })
        .collect();
}

fn demangle_name(name: &str) -> Option<String> {
    let demangled = addr2line::demangle_auto(Cow::Borrowed(name), None);
    (demangled != name).then(|| demangled.into_owned())
}
