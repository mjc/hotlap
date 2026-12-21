//! Error type for WebAssembly inspection and symbolization.

use std::fmt;

/// Errors produced while parsing WebAssembly binaries or resolving debug
/// information.
#[derive(Debug)]
#[non_exhaustive]
pub enum WasmSymbolizeError {
    /// Reading a file failed.
    Io(std::io::Error),
    /// The input does not start with the WebAssembly magic `\0asm`.
    InvalidMagic,
    /// The binary uses a WebAssembly version other than 1.
    UnsupportedVersion {
        /// The version found in the header.
        version: u32,
    },
    /// A read ran past the end of the available bytes.
    Truncated {
        /// Byte offset where the read started.
        offset: usize,
        /// Number of bytes requested.
        needed: usize,
        /// Number of bytes left.
        remaining: usize,
    },
    /// A LEB128 integer was malformed or overflowed.
    InvalidLeb128 {
        /// Byte offset of the integer.
        offset: usize,
    },
    /// A section was malformed.
    InvalidSection {
        /// Section id (0 for a custom section).
        id: u8,
        /// Short description of the problem.
        message: &'static str,
    },
    /// A length-prefixed name was not valid UTF-8.
    InvalidUtf8Name {
        /// Byte offset of the name payload.
        offset: usize,
    },
    /// The `name` custom section was malformed.
    InvalidNameSection(&'static str),
    /// A Source Map v3 document was malformed.
    InvalidSourceMap(String),
    /// A Source Map v3 document was not valid JSON.
    SourceMapJson(serde_json::Error),
    /// A debug sidecar does not belong to the module being symbolized.
    SidecarMismatch {
        /// Identity field that differed.
        field: &'static str,
        /// Identity of the module being symbolized.
        expected: String,
        /// Identity of the sidecar.
        actual: String,
    },
    /// DWARF parsing failed.
    Dwarf(addr2line::gimli::Error),
    /// A debug sidecar contained no usable debug information.
    NoDebugData,
}

impl fmt::Display for WasmSymbolizeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "wasm: I/O error: {error}"),
            Self::InvalidMagic => f.write_str("wasm: invalid magic, expected \\0asm"),
            Self::UnsupportedVersion { version } => {
                write!(f, "wasm: unsupported version {version}, expected 1")
            }
            Self::Truncated {
                offset,
                needed,
                remaining,
            } => write!(
                f,
                "wasm: truncated at byte {offset}: needed {needed} bytes, {remaining} remaining"
            ),
            Self::InvalidLeb128 { offset } => {
                write!(f, "wasm: invalid LEB128 integer at byte {offset}")
            }
            Self::InvalidSection { id, message } => {
                write!(f, "wasm: invalid section {id}: {message}")
            }
            Self::InvalidUtf8Name { offset } => {
                write!(f, "wasm: name at byte {offset} is not valid UTF-8")
            }
            Self::InvalidNameSection(message) => {
                write!(f, "wasm: invalid name section: {message}")
            }
            Self::InvalidSourceMap(message) => {
                write!(f, "wasm: invalid source map: {message}")
            }
            Self::SourceMapJson(error) => write!(f, "wasm: invalid source map JSON: {error}"),
            Self::SidecarMismatch {
                field,
                expected,
                actual,
            } => write!(
                f,
                "wasm: debug sidecar does not match this module ({field}: expected {expected}, sidecar has {actual})"
            ),
            Self::Dwarf(error) => write!(f, "wasm: DWARF error: {error}"),
            Self::NoDebugData => f.write_str("wasm: debug sidecar contains no debug information"),
        }
    }
}

impl std::error::Error for WasmSymbolizeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::SourceMapJson(error) => Some(error),
            Self::Dwarf(error) => Some(error),
            _ => None,
        }
    }
}

impl From<std::io::Error> for WasmSymbolizeError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<addr2line::gimli::Error> for WasmSymbolizeError {
    fn from(error: addr2line::gimli::Error) -> Self {
        Self::Dwarf(error)
    }
}

impl From<serde_json::Error> for WasmSymbolizeError {
    fn from(error: serde_json::Error) -> Self {
        Self::SourceMapJson(error)
    }
}
