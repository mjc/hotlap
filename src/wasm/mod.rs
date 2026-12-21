//! Pure-Rust inspection and symbolization for WebAssembly binaries.
//!
//! The parser works over an in-memory byte slice and never memory-maps the
//! input. It understands the standard sections needed to locate function
//! bodies, the `name`, `build_id`, `external_debug_info` and
//! `sourceMappingURL` custom sections, and embedded DWARF sections. A
//! [`WasmDebugIndex`] resolves code-section-relative bytecode offsets to
//! function names, inline chains and `file:line:column` locations through
//! `gimli`/`addr2line`, falling back to a Source Map v3 document when DWARF is
//! absent.
//!
//! All bytecode offsets used by this module are relative to the start of the
//! code section payload (the first byte after the section id and size), which
//! is also the address space used by DWARF in WebAssembly.

mod binary;
mod error;
mod index;
mod sourcemap;

pub use binary::{
    WasmBuildId, WasmFunctionInfo, WasmModuleInfo, inspect_wasm_bytes, inspect_wasm_path,
};
pub use error::WasmSymbolizeError;
pub use index::{
    WasmDebugIndex, WasmDebugStatus, WasmInlineFrame, WasmResolvedFrame, WasmSymbolSource,
};
pub use sourcemap::{WasmSourceMap, WasmSourceMapSegment};

#[cfg(test)]
mod tests;

use std::fmt;

use serde::Serialize;

/// A source location attached to a resolved frame.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WasmSourceLocation {
    /// Source file path as recorded by DWARF or the source map.
    pub file: String,
    /// One-based line number, when known.
    pub line: Option<u32>,
    /// One-based column number, when known.
    pub column: Option<u32>,
}

impl WasmSourceLocation {
    /// Creates a location from optional DWARF/source-map parts.
    ///
    /// Missing file names are rendered as `<unknown>` so a line number is not
    /// discarded when a line-program row has no resolvable file entry.
    #[must_use]
    pub fn new(file: Option<String>, line: Option<u32>, column: Option<u32>) -> Option<Self> {
        if file.is_none() && line.is_none() && column.is_none() {
            return None;
        }
        Some(Self {
            file: file.unwrap_or_else(|| "<unknown>".to_owned()),
            line,
            column,
        })
    }
}

impl fmt::Display for WasmSourceLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.line, self.column) {
            (Some(line), Some(column)) => write!(f, "{}:{line}:{column}", self.file),
            (Some(line), None) => write!(f, "{}:{line}", self.file),
            _ => f.write_str(&self.file),
        }
    }
}
