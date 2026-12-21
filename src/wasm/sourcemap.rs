//! Source Map v3 decoding for WebAssembly fallback symbolization.

use serde::Deserialize;

use super::WasmSymbolizeError;

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// One decoded segment of a Source Map v3 `mappings` field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WasmSourceMapSegment {
    /// Zero-based generated column (a bytecode offset for wasm maps).
    pub generated_column: u32,
    /// Index into [`WasmSourceMap::sources`].
    pub source: Option<u32>,
    /// Zero-based original line.
    pub original_line: u32,
    /// Zero-based original column.
    pub original_column: u32,
    /// Index into [`WasmSourceMap::names`].
    pub name: Option<u32>,
}

/// A decoded Source Map v3 document.
#[derive(Clone, Debug, Default)]
pub struct WasmSourceMap {
    /// Source map version; must be 3.
    pub version: u32,
    /// Optional root prepended to relative source paths.
    pub source_root: Option<String>,
    /// Original source files.
    pub sources: Vec<String>,
    /// Original symbol names.
    pub names: Vec<String>,
    /// Optional inline source contents, parallel to `sources`.
    pub sources_content: Vec<Option<String>>,
    /// Raw mappings string.
    pub mappings: String,
    lines: Vec<Vec<WasmSourceMapSegment>>,
}

#[derive(Deserialize)]
struct RawSourceMap {
    version: u32,
    #[serde(default, rename = "sourceRoot")]
    source_root: Option<String>,
    #[serde(default)]
    sources: Vec<String>,
    #[serde(default)]
    names: Vec<String>,
    #[serde(default, rename = "sourcesContent")]
    sources_content: Option<Vec<Option<String>>>,
    mappings: String,
}

impl WasmSourceMap {
    /// Parses a Source Map v3 JSON document.
    ///
    /// # Errors
    ///
    /// Returns [`WasmSymbolizeError`] for invalid JSON, a version other than
    /// 3, or malformed VLQ mappings.
    pub fn from_json(json: &str) -> Result<Self, WasmSymbolizeError> {
        let raw: RawSourceMap = serde_json::from_str(json)?;
        if raw.version != 3 {
            return Err(WasmSymbolizeError::InvalidSourceMap(format!(
                "unsupported version {}, expected 3",
                raw.version
            )));
        }
        let lines = decode_mappings(&raw.mappings)?;
        Ok(Self {
            version: raw.version,
            source_root: raw.source_root,
            sources: raw.sources,
            names: raw.names,
            sources_content: raw.sources_content.unwrap_or_default(),
            mappings: raw.mappings,
            lines,
        })
    }

    /// Parses a Source Map v3 document from bytes.
    ///
    /// # Errors
    ///
    /// Returns [`WasmSymbolizeError`] when the document is not valid UTF-8
    /// JSON or the mappings are malformed.
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, WasmSymbolizeError> {
        let text = std::str::from_utf8(bytes)
            .map_err(|error| WasmSymbolizeError::InvalidSourceMap(error.to_string()))?;
        Self::from_json(text)
    }

    /// Looks up the segment covering a generated position.
    ///
    /// Returns the greatest segment at or before `generated_column` on the
    /// requested line.
    #[must_use]
    pub fn lookup(
        &self,
        generated_line: u32,
        generated_column: u32,
    ) -> Option<WasmSourceMapSegment> {
        let segments = self.lines.get(usize::try_from(generated_line).ok()?)?;
        let next = segments.partition_point(|segment| segment.generated_column <= generated_column);
        segments.get(next.checked_sub(1)?).copied()
    }

    /// Looks up a code-section-relative bytecode offset on generated line 0.
    #[must_use]
    pub fn lookup_offset(&self, offset: u64) -> Option<WasmSourceMapSegment> {
        self.lookup(0, u32::try_from(offset).ok()?)
    }

    /// Resolves a source index to a path, honoring `sourceRoot`.
    #[must_use]
    pub fn source(&self, index: u32) -> Option<String> {
        let source = self.sources.get(usize::try_from(index).ok()?)?;
        match &self.source_root {
            Some(root) if !root.is_empty() => {
                if source.starts_with('/') || source.contains("://") {
                    Some(source.clone())
                } else if root.ends_with('/') {
                    Some(format!("{root}{source}"))
                } else {
                    Some(format!("{root}/{source}"))
                }
            }
            _ => Some(source.clone()),
        }
    }

    /// Resolves a name index.
    #[must_use]
    pub fn name(&self, index: u32) -> Option<&str> {
        self.names
            .get(usize::try_from(index).ok()?)
            .map(String::as_str)
    }

    /// Returns the inline source content for a source index, when present.
    #[must_use]
    pub fn source_content(&self, index: u32) -> Option<&str> {
        self.sources_content
            .get(usize::try_from(index).ok()?)?
            .as_deref()
    }

    /// Returns the number of decoded generated lines.
    #[must_use]
    pub fn line_count(&self) -> usize {
        self.lines.len()
    }
}

fn decode_mappings(mappings: &str) -> Result<Vec<Vec<WasmSourceMapSegment>>, WasmSymbolizeError> {
    let mut lines = Vec::new();
    let mut source = 0_i64;
    let mut original_line = 0_i64;
    let mut original_column = 0_i64;
    let mut name = 0_i64;

    for line in mappings.split(';') {
        let mut generated_column = 0_i64;
        let mut segments = Vec::new();
        for encoded in line.split(',') {
            if encoded.is_empty() {
                continue;
            }
            let values = decode_vlq(encoded)?;
            if values.is_empty() {
                continue;
            }
            if values.len() > 5 {
                return Err(WasmSymbolizeError::InvalidSourceMap(
                    "segment has more than five fields".to_owned(),
                ));
            }
            generated_column = generated_column.checked_add(values[0]).ok_or_else(|| {
                WasmSymbolizeError::InvalidSourceMap("generated column overflow".to_owned())
            })?;
            let mut segment = WasmSourceMapSegment {
                generated_column: to_u32(generated_column, "generated column")?,
                ..WasmSourceMapSegment::default()
            };
            if values.len() >= 4 {
                source = source.checked_add(values[1]).ok_or_else(|| {
                    WasmSymbolizeError::InvalidSourceMap("source index overflow".to_owned())
                })?;
                original_line = original_line.checked_add(values[2]).ok_or_else(|| {
                    WasmSymbolizeError::InvalidSourceMap("original line overflow".to_owned())
                })?;
                original_column = original_column.checked_add(values[3]).ok_or_else(|| {
                    WasmSymbolizeError::InvalidSourceMap("original column overflow".to_owned())
                })?;
                segment.source = Some(to_u32(source, "source index")?);
                segment.original_line = to_u32(original_line, "original line")?;
                segment.original_column = to_u32(original_column, "original column")?;
            }
            if values.len() == 5 {
                name = name.checked_add(values[4]).ok_or_else(|| {
                    WasmSymbolizeError::InvalidSourceMap("name index overflow".to_owned())
                })?;
                segment.name = Some(to_u32(name, "name index")?);
            }
            segments.push(segment);
        }
        segments.sort_unstable_by_key(|segment| segment.generated_column);
        lines.push(segments);
    }
    Ok(lines)
}

fn to_u32(value: i64, field: &str) -> Result<u32, WasmSymbolizeError> {
    u32::try_from(value).map_err(|_| {
        WasmSymbolizeError::InvalidSourceMap(format!("{field} is negative or too large: {value}"))
    })
}

fn decode_vlq(encoded: &str) -> Result<Vec<i64>, WasmSymbolizeError> {
    let mut values = Vec::new();
    let mut value = 0_i64;
    let mut shift = 0_u32;
    for byte in encoded.bytes() {
        let digit = base64_value(byte).ok_or_else(|| {
            WasmSymbolizeError::InvalidSourceMap(format!(
                "invalid base64 VLQ character {:?}",
                char::from(byte)
            ))
        })?;
        let continuation = digit & 0x20 != 0;
        value |= i64::from(digit & 0x1f) << shift;
        shift += 5;
        if continuation {
            if shift > 60 {
                return Err(WasmSymbolizeError::InvalidSourceMap(
                    "VLQ value overflow".to_owned(),
                ));
            }
            continue;
        }
        let negative = value & 1 != 0;
        let magnitude = value >> 1;
        values.push(if negative { -magnitude } else { magnitude });
        value = 0;
        shift = 0;
    }
    if shift != 0 {
        return Err(WasmSymbolizeError::InvalidSourceMap(
            "truncated VLQ value".to_owned(),
        ));
    }
    Ok(values)
}

fn base64_value(byte: u8) -> Option<u8> {
    BASE64_ALPHABET
        .iter()
        .position(|candidate| *candidate == byte)
        .and_then(|index| u8::try_from(index).ok())
}
