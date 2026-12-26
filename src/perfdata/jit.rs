//! Streaming ingestion for Linux JIT profiling artifacts.
//!
//! `perf-<pid>.map` files are written by JIT runtimes as plain text symbol maps.
//! `jit-<pid>.dump` files use the Linux `jitdump` format, which carries code
//! loads, moves, debug line info, and optional unwinding metadata. Both are
//! parsed incrementally so a capture can keep the artifacts it needs without
//! requiring an external `perf inject --jit` pass.
#![allow(clippy::module_name_repetitions)]

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, ErrorKind, Read};
use std::path::{Path, PathBuf};

/// The jitdump magic value as stored on a little-endian host (`"DTiJ"`).
pub const JITDUMP_MAGIC: u32 = 0x4A69_5444;
/// The jitdump magic byte-swapped by a big-endian producer.
pub const JITDUMP_MAGIC_BIG_ENDIAN: u32 = 0x4454_694A;
/// Fixed jitdump header size.
pub const JITDUMP_HEADER_SIZE: usize = 40;

const JITDUMP_RECORD_HEADER_SIZE: u32 = 16;
const JIT_CODE_LOAD: u32 = 0;
const JIT_CODE_MOVE: u32 = 1;
const JIT_CODE_DEBUG_INFO: u32 = 2;
const JIT_CODE_CLOSE: u32 = 3;
const JIT_CODE_UNWINDING_INFO: u32 = 4;

const MAX_PERF_MAP_LINE: usize = 64 * 1024;
const MAX_DEBUG_FILENAME: usize = 4096;
const DEFAULT_RETAINED_BYTES: usize = 64 * 1024;

/// Byte order of a jitdump file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JitDumpEndian {
    Little,
    Big,
}

impl JitDumpEndian {
    fn read_u32(self, bytes: &[u8], offset: usize) -> Result<u32, String> {
        match self {
            Self::Little => super::endian::read_u32(bytes, offset),
            Self::Big => {
                let end = offset
                    .checked_add(4)
                    .ok_or_else(|| format!("jitdump u32 range overflows at offset {offset}"))?;
                let data = bytes
                    .get(offset..end)
                    .ok_or_else(|| format!("unexpected end of jitdump at offset {offset}"))?;
                Ok(u32::from_be_bytes(data.try_into().map_err(|_| {
                    "failed to read big-endian u32".to_string()
                })?))
            }
        }
    }

    fn read_u64(self, bytes: &[u8], offset: usize) -> Result<u64, String> {
        match self {
            Self::Little => super::endian::read_u64(bytes, offset),
            Self::Big => {
                let end = offset
                    .checked_add(8)
                    .ok_or_else(|| format!("jitdump u64 range overflows at offset {offset}"))?;
                let data = bytes
                    .get(offset..end)
                    .ok_or_else(|| format!("unexpected end of jitdump at offset {offset}"))?;
                Ok(u64::from_be_bytes(data.try_into().map_err(|_| {
                    "failed to read big-endian u64".to_string()
                })?))
            }
        }
    }
}

/// The 40-byte jitdump file header.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct JitDumpHeader {
    pub magic: u32,
    pub version: u32,
    pub total_size: u32,
    pub elf_mach: u32,
    pub pad1: u32,
    pub pid: u32,
    pub timestamp: u64,
    pub flags: u64,
    pub endian: JitDumpEndian,
}

impl JitDumpHeader {
    /// Reads and validates a jitdump header, then skips any header extension.
    ///
    /// # Errors
    ///
    /// Returns an error when the header is truncated, has an unknown magic, or
    /// declares a smaller size than the fixed header.
    pub fn read<R: Read>(reader: &mut R) -> Result<Self, String> {
        let mut bytes = [0_u8; JITDUMP_HEADER_SIZE];
        if !read_full(reader, &mut bytes)? {
            return Err("jitdump header is truncated".to_string());
        }
        let header = Self::parse(&bytes)?;
        let extension = u64::from(header.total_size)
            .saturating_sub(u64::try_from(JITDUMP_HEADER_SIZE).unwrap_or(u64::MAX));
        if extension > 0 && !skip_exact(reader, extension)? {
            return Err("jitdump header extension is truncated".to_string());
        }
        Ok(header)
    }

    /// Decodes a fixed-size jitdump header.
    ///
    /// # Errors
    ///
    /// Returns an error for a short slice, an unknown magic, or an invalid
    /// declared size.
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < JITDUMP_HEADER_SIZE {
            return Err("jitdump header is truncated".to_string());
        }
        let magic = u32::from_le_bytes(
            bytes[0..4]
                .try_into()
                .map_err(|_| "failed to read jitdump magic".to_string())?,
        );
        let endian = if magic == JITDUMP_MAGIC {
            JitDumpEndian::Little
        } else if magic == JITDUMP_MAGIC_BIG_ENDIAN {
            JitDumpEndian::Big
        } else {
            return Err(format!("unrecognized jitdump magic 0x{magic:08x}"));
        };
        let header = Self {
            magic: endian.read_u32(bytes, 0)?,
            version: endian.read_u32(bytes, 4)?,
            total_size: endian.read_u32(bytes, 8)?,
            elf_mach: endian.read_u32(bytes, 12)?,
            pad1: endian.read_u32(bytes, 16)?,
            pid: endian.read_u32(bytes, 20)?,
            timestamp: endian.read_u64(bytes, 24)?,
            flags: endian.read_u64(bytes, 32)?,
            endian,
        };
        if header.total_size < u32::try_from(JITDUMP_HEADER_SIZE).unwrap_or(u32::MAX) {
            return Err(format!(
                "jitdump header total_size {} is smaller than the fixed header",
                header.total_size
            ));
        }
        Ok(header)
    }
}

/// A code range recorded by `JIT_CODE_LOAD` or `JIT_CODE_MOVE`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JitCodeEntry {
    pub pid: u32,
    pub tid: u32,
    /// Record timestamp in nanoseconds.
    pub timestamp: u64,
    /// Timestamp at which a later move or close retired this entry.
    pub end_timestamp: Option<u64>,
    /// Runtime address where the code is mapped.
    pub address: u64,
    /// Mapped size in bytes.
    pub size: u64,
    /// Address of the code payload, as reported by jitdump.
    pub code_address: u64,
    /// Code payload size in bytes.
    pub code_size: u64,
    /// Optional jitdump code index.
    pub code_index: Option<u64>,
    /// Optional symbol name recorded by `JIT_CODE_LOAD` (inherited across `JIT_CODE_MOVE`).
    pub name: Option<String>,
    /// Monotonic order of this entry within its dump.
    pub sequence: u64,
    /// Retained code bytes, only when requested with a bounded option.
    pub code: Option<Vec<u8>>,
}

impl JitCodeEntry {
    /// Whether `address` falls inside this entry's mapped range.
    #[must_use]
    pub fn contains(&self, address: u64) -> bool {
        self.size != 0
            && address >= self.address
            && address < self.address.saturating_add(self.size)
    }

    /// Whether this entry is active at `timestamp`.
    #[must_use]
    pub fn is_active_at(&self, timestamp: u64) -> bool {
        self.timestamp <= timestamp && self.end_timestamp.is_none_or(|end| timestamp < end)
    }
}

/// A `JIT_CODE_DEBUG_INFO` line entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JitDebugEntry {
    pub pid: u32,
    /// Base code address carried by the owning debug-info record.
    pub code_addr: u64,
    /// Address exactly as stored in the debug entry.
    pub addr: u64,
    pub lineno: u32,
    pub discrim: u32,
    pub filename: String,
    pub sequence: u64,
}

impl JitDebugEntry {
    /// The entry address normalized to an absolute runtime address.
    ///
    /// Some producers store an offset from `code_addr` while others store the
    /// absolute address. Values below the code base are treated as offsets.
    #[must_use]
    pub fn effective_address(&self) -> u64 {
        if self.addr >= self.code_addr {
            self.addr
        } else {
            self.code_addr.saturating_add(self.addr)
        }
    }
}

/// A `JIT_CODE_UNWINDING_INFO` record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JitUnwindEntry {
    pub pid: u32,
    pub timestamp: u64,
    pub unmapped_size: u64,
    pub eh_frame_hdr_size: u64,
    pub mapped_size: u64,
    /// Raw unwinding bytes, only when requested with a bounded option.
    pub unwind_data: Option<Vec<u8>>,
    pub sequence: u64,
}

/// Bounded-retention options for jitdump parsing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct JitDumpOptions {
    /// Retain code bytes from `JIT_CODE_LOAD` records.
    pub retain_code_bytes: bool,
    /// Retain raw bytes from `JIT_CODE_UNWINDING_INFO` records.
    pub retain_unwind_bytes: bool,
    /// Upper bound for each retained byte payload.
    pub max_retained_bytes: usize,
}

impl Default for JitDumpOptions {
    fn default() -> Self {
        Self {
            retain_code_bytes: false,
            retain_unwind_bytes: false,
            max_retained_bytes: DEFAULT_RETAINED_BYTES,
        }
    }
}

/// A streamed jitdump file with its retained records.
#[derive(Clone, Debug)]
pub struct JitDump {
    pub header: JitDumpHeader,
    pub entries: Vec<JitCodeEntry>,
    pub debug_entries: Vec<JitDebugEntry>,
    pub unwind_entries: Vec<JitUnwindEntry>,
    pub close_timestamp: Option<u64>,
    /// Set when the file ended inside a record instead of at a record boundary.
    pub truncated_tail: bool,
    /// Malformed records and lines that were skipped.
    pub warnings: usize,
    next_sequence: u64,
}

impl JitDump {
    /// Streams a jitdump file with default (metadata-only) retention.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid header or an unreadable stream.
    pub fn parse<R: Read>(reader: R) -> Result<Self, String> {
        Self::parse_with_options(reader, JitDumpOptions::default())
    }

    /// Streams a jitdump file with bounded retention options.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid header or an unreadable stream.
    pub fn parse_with_options<R: Read>(
        mut reader: R,
        options: JitDumpOptions,
    ) -> Result<Self, String> {
        let header = JitDumpHeader::read(&mut reader)?;
        let mut dump = Self {
            header,
            entries: Vec::new(),
            debug_entries: Vec::new(),
            unwind_entries: Vec::new(),
            close_timestamp: None,
            truncated_tail: false,
            warnings: 0,
            next_sequence: 0,
        };
        dump.read_records(&mut reader, options)?;
        Ok(dump)
    }

    /// Streams a jitdump file from disk.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be opened or parsed.
    pub fn from_path(path: &Path) -> Result<Self, String> {
        let file = File::open(path)
            .map_err(|error| format!("failed to open jitdump {}: {error}", path.display()))?;
        Self::parse(file)
    }

    /// Looks up the code entry active at `timestamp` for `address`.
    #[must_use]
    pub fn resolve_entry(&self, pid: u32, timestamp: u64, address: u64) -> Option<&JitCodeEntry> {
        self.entries
            .iter()
            .filter(|entry| {
                entry.pid == pid && entry.contains(address) && entry.is_active_at(timestamp)
            })
            .max_by_key(|entry| (entry.timestamp, entry.sequence))
    }

    /// Looks up the nearest debug line entry at or before `address`.
    #[must_use]
    pub fn debug_info(&self, pid: u32, address: u64) -> Option<&JitDebugEntry> {
        self.debug_entries
            .iter()
            .filter(|entry| entry.pid == pid && entry.effective_address() <= address)
            .max_by_key(|entry| (entry.effective_address(), entry.sequence))
    }

    fn next_sequence(&mut self) -> u64 {
        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.saturating_add(1);
        sequence
    }

    fn read_records<R: Read>(
        &mut self,
        reader: &mut R,
        options: JitDumpOptions,
    ) -> Result<(), String> {
        let endian = self.header.endian;
        loop {
            let mut header_bytes = [0_u8; 16];
            match read_record_header(reader, &mut header_bytes)? {
                HeaderRead::Complete => {}
                HeaderRead::Eof => break,
                HeaderRead::Truncated => {
                    self.truncated_tail = true;
                    break;
                }
            }
            let id = endian.read_u32(&header_bytes, 0)?;
            let total_size = endian.read_u32(&header_bytes, 4)?;
            let timestamp = endian.read_u64(&header_bytes, 8)?;
            if total_size < JITDUMP_RECORD_HEADER_SIZE {
                self.warnings = self.warnings.saturating_add(1);
                break;
            }
            let payload_len = u64::from(total_size - JITDUMP_RECORD_HEADER_SIZE);
            let mut payload = reader.take(payload_len);
            let status = match id {
                JIT_CODE_LOAD => self.parse_load(&mut payload, payload_len, timestamp, options),
                JIT_CODE_MOVE => self.parse_move(&mut payload, payload_len, timestamp),
                JIT_CODE_DEBUG_INFO => self.parse_debug_info(&mut payload, payload_len),
                JIT_CODE_CLOSE => {
                    self.apply_close(timestamp);
                    Ok(RecordStatus::Complete)
                }
                JIT_CODE_UNWINDING_INFO => {
                    self.parse_unwinding_info(&mut payload, payload_len, timestamp, options)
                }
                _ => Ok(RecordStatus::Complete),
            };
            let status = status?;
            let embedded_truncated = match status {
                RecordStatus::Complete => false,
                RecordStatus::Malformed => {
                    self.warnings = self.warnings.saturating_add(1);
                    false
                }
                RecordStatus::Truncated => true,
            };
            let remaining = payload.limit();
            let skipped = io::copy(&mut payload, &mut io::sink())
                .map_err(|error| format!("failed to skip jitdump record payload: {error}"))?;
            if embedded_truncated || skipped < remaining {
                self.truncated_tail = true;
                break;
            }
        }
        Ok(())
    }

    fn parse_load<R: Read>(
        &mut self,
        payload: &mut R,
        payload_len: u64,
        timestamp: u64,
        options: JitDumpOptions,
    ) -> Result<RecordStatus, String> {
        // Matches Linux `tools/perf/util/jitdump.h` `struct jr_code_load`
        // after the 16-byte `jr_prefix`:
        // pid (u32), tid (u32), vma (u64), code_addr (u64), code_size (u64),
        // code_index (u64), followed by NUL-terminated symbol name and code bytes.
        const FIXED: u64 = 8 + 4 * 8;
        if payload_len < FIXED {
            return Ok(RecordStatus::Malformed);
        }
        let endian = self.header.endian;
        let mut fixed = [0_u8; 40];
        if !read_full(payload, &mut fixed)? {
            return Ok(RecordStatus::Truncated);
        }
        let pid = endian.read_u32(&fixed, 0)?;
        let tid = endian.read_u32(&fixed, 4)?;
        let vma = endian.read_u64(&fixed, 8)?;
        let code_addr = endian.read_u64(&fixed, 16)?;
        let code_size = endian.read_u64(&fixed, 24)?;
        let code_index = Some(endian.read_u64(&fixed, 32)?);
        let pid = if pid == 0 { self.header.pid } else { pid };
        let remaining = payload_len - FIXED;
        let (raw_name, terminated, name_consumed) = read_c_string(payload, MAX_DEBUG_FILENAME)?;
        if !terminated {
            return Ok(RecordStatus::Truncated);
        }
        let name = (!raw_name.is_empty()).then_some(raw_name);
        let after_name = remaining.saturating_sub(name_consumed);
        let to_read = code_size.min(after_name);
        let code = if options.retain_code_bytes && to_read > 0 {
            let (bytes, complete) = read_bounded(payload, to_read, options.max_retained_bytes)?;
            if !complete {
                return Ok(RecordStatus::Truncated);
            }
            Some(bytes)
        } else {
            if !skip_exact(payload, to_read)? {
                return Ok(RecordStatus::Truncated);
            }
            None
        };
        if after_name > to_read && !skip_exact(payload, after_name - to_read)? {
            return Ok(RecordStatus::Truncated);
        }
        let address = if code_addr == 0 { vma } else { code_addr };
        let size = code_size.min(after_name);
        let sequence = self.next_sequence();
        self.entries.push(JitCodeEntry {
            pid,
            tid,
            timestamp,
            end_timestamp: None,
            address,
            size,
            code_address: code_addr,
            code_size: size,
            code_index,
            name,
            sequence,
            code,
        });
        Ok(RecordStatus::Complete)
    }

    fn parse_move<R: Read>(
        &mut self,
        payload: &mut R,
        payload_len: u64,
        timestamp: u64,
    ) -> Result<RecordStatus, String> {
        const FIXED: u64 = 8 + 4 * 8;
        if payload_len < FIXED {
            return Ok(RecordStatus::Malformed);
        }
        let endian = self.header.endian;
        let mut fixed = [0_u8; 40];
        if !read_full(payload, &mut fixed)? {
            return Ok(RecordStatus::Truncated);
        }
        let pid = endian.read_u32(&fixed, 0)?;
        let tid = endian.read_u32(&fixed, 4)?;
        let vma = endian.read_u64(&fixed, 8)?;
        let old_code_addr = endian.read_u64(&fixed, 16)?;
        let new_code_addr = endian.read_u64(&fixed, 24)?;
        let size = endian.read_u64(&fixed, 32)?;
        let pid = if pid == 0 { self.header.pid } else { pid };
        let mut code_index = None;
        if payload_len - FIXED >= 8 {
            let mut index = [0_u8; 8];
            if !read_full(payload, &mut index)? {
                return Ok(RecordStatus::Truncated);
            }
            code_index = Some(endian.read_u64(&index, 0)?);
        }
        let prior = self
            .entries
            .iter()
            .filter(|entry| {
                entry.pid == pid
                    && entry.contains(old_code_addr)
                    && entry.timestamp <= timestamp
                    && entry.end_timestamp.is_none_or(|end| timestamp < end)
            })
            .max_by_key(|entry| (entry.timestamp, entry.sequence));
        let inherited = prior.and_then(|entry| entry.code_index);
        let inherited_name = prior.and_then(|entry| entry.name.clone());
        for entry in &mut self.entries {
            if entry.pid == pid
                && entry.contains(old_code_addr)
                && entry.timestamp <= timestamp
                && entry.end_timestamp.is_none()
            {
                entry.end_timestamp = Some(timestamp);
            }
        }
        let sequence = self.next_sequence();
        self.entries.push(JitCodeEntry {
            pid,
            tid,
            timestamp,
            end_timestamp: None,
            address: if new_code_addr == 0 {
                vma
            } else {
                new_code_addr
            },
            size,
            code_address: new_code_addr,
            code_size: size,
            code_index: code_index.or(inherited),
            name: inherited_name,
            sequence,
            code: None,
        });
        Ok(RecordStatus::Complete)
    }

    fn parse_debug_info<R: Read>(
        &mut self,
        payload: &mut R,
        payload_len: u64,
    ) -> Result<RecordStatus, String> {
        const FIXED: u64 = 16;
        if payload_len < FIXED {
            return Ok(RecordStatus::Malformed);
        }
        let endian = self.header.endian;
        let mut fixed = [0_u8; 16];
        if !read_full(payload, &mut fixed)? {
            return Ok(RecordStatus::Truncated);
        }
        let code_addr = endian.read_u64(&fixed, 0)?;
        let nr_entry = endian.read_u64(&fixed, 8)?;
        let mut remaining = payload_len - FIXED;
        let mut status = RecordStatus::Complete;
        for _ in 0..nr_entry {
            if remaining < 16 {
                status = RecordStatus::Malformed;
                break;
            }
            let mut entry = [0_u8; 16];
            if !read_full(payload, &mut entry)? {
                return Ok(RecordStatus::Truncated);
            }
            remaining -= 16;
            let addr = endian.read_u64(&entry, 0)?;
            let lineno = endian.read_u32(&entry, 8)?;
            let discrim = endian.read_u32(&entry, 12)?;
            let (filename, terminated, consumed) = read_c_string(payload, MAX_DEBUG_FILENAME)?;
            remaining = remaining.saturating_sub(consumed);
            if !terminated {
                status = RecordStatus::Malformed;
            }
            let sequence = self.next_sequence();
            self.debug_entries.push(JitDebugEntry {
                pid: self.header.pid,
                code_addr,
                addr,
                lineno,
                discrim,
                filename,
                sequence,
            });
            if !terminated {
                break;
            }
        }
        Ok(status)
    }

    fn parse_unwinding_info<R: Read>(
        &mut self,
        payload: &mut R,
        payload_len: u64,
        timestamp: u64,
        options: JitDumpOptions,
    ) -> Result<RecordStatus, String> {
        const FIXED: u64 = 3 * 8;
        if payload_len < FIXED {
            return Ok(RecordStatus::Malformed);
        }
        let endian = self.header.endian;
        let mut fixed = [0_u8; 24];
        if !read_full(payload, &mut fixed)? {
            return Ok(RecordStatus::Truncated);
        }
        let unmapped_size = endian.read_u64(&fixed, 0)?;
        let eh_frame_hdr_size = endian.read_u64(&fixed, 8)?;
        let mapped_size = endian.read_u64(&fixed, 16)?;
        let available = payload_len - FIXED;
        let to_read = available.min(unmapped_size);
        let unwind_data = if options.retain_unwind_bytes && to_read > 0 {
            let (bytes, complete) = read_bounded(payload, to_read, options.max_retained_bytes)?;
            if !complete {
                return Ok(RecordStatus::Truncated);
            }
            Some(bytes)
        } else {
            if !skip_exact(payload, to_read)? {
                return Ok(RecordStatus::Truncated);
            }
            None
        };
        if available > to_read && !skip_exact(payload, available - to_read)? {
            return Ok(RecordStatus::Truncated);
        }
        let sequence = self.next_sequence();
        self.unwind_entries.push(JitUnwindEntry {
            pid: self.header.pid,
            timestamp,
            unmapped_size,
            eh_frame_hdr_size,
            mapped_size,
            unwind_data,
            sequence,
        });
        Ok(RecordStatus::Complete)
    }

    fn apply_close(&mut self, timestamp: u64) {
        self.close_timestamp = Some(timestamp);
        for entry in &mut self.entries {
            if entry.timestamp <= timestamp && entry.end_timestamp.is_none() {
                entry.end_timestamp = Some(timestamp);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RecordStatus {
    Complete,
    Malformed,
    Truncated,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HeaderRead {
    Complete,
    Eof,
    Truncated,
}

fn read_record_header<R: Read>(reader: &mut R, buffer: &mut [u8]) -> Result<HeaderRead, String> {
    let mut filled = 0;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) if filled == 0 => return Ok(HeaderRead::Eof),
            Ok(0) => return Ok(HeaderRead::Truncated),
            Ok(read) => filled += read,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(format!("failed to read jitdump: {error}")),
        }
    }
    Ok(HeaderRead::Complete)
}

fn read_full<R: Read>(reader: &mut R, buffer: &mut [u8]) -> Result<bool, String> {
    let mut filled = 0;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) => return Ok(false),
            Ok(read) => filled += read,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(format!("failed to read jitdump: {error}")),
        }
    }
    Ok(true)
}

fn skip_exact<R: Read>(reader: &mut R, mut len: u64) -> Result<bool, String> {
    let mut buffer = [0_u8; 8192];
    let capacity = u64::try_from(buffer.len()).unwrap_or(u64::MAX);
    while len > 0 {
        let want = usize::try_from(len.min(capacity)).unwrap_or(buffer.len());
        match reader.read(&mut buffer[..want]) {
            Ok(0) => return Ok(false),
            Ok(read) => len -= u64::try_from(read).unwrap_or(len),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(format!("failed to read jitdump: {error}")),
        }
    }
    Ok(true)
}

fn read_bounded<R: Read>(reader: &mut R, len: u64, cap: usize) -> Result<(Vec<u8>, bool), String> {
    let keep = usize::try_from(len.min(u64::try_from(cap).unwrap_or(u64::MAX))).unwrap_or(cap);
    let mut bytes = vec![0_u8; keep];
    if !read_full(reader, &mut bytes)? {
        return Ok((bytes, false));
    }
    let rest = len - u64::try_from(keep).unwrap_or(len);
    if rest > 0 && !skip_exact(reader, rest)? {
        return Ok((bytes, false));
    }
    Ok((bytes, true))
}

fn read_c_string<R: Read>(reader: &mut R, cap: usize) -> Result<(String, bool, u64), String> {
    let mut bytes = Vec::new();
    let mut consumed = 0_u64;
    let mut byte = [0_u8; 1];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => {
                return Ok((
                    String::from_utf8_lossy(&bytes).into_owned(),
                    false,
                    consumed,
                ));
            }
            Ok(_) => {
                consumed = consumed.saturating_add(1);
                if byte[0] == 0 {
                    return Ok((String::from_utf8_lossy(&bytes).into_owned(), true, consumed));
                }
                if bytes.len() < cap {
                    bytes.push(byte[0]);
                }
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(format!("failed to read jitdump string: {error}")),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PerfMapSegment {
    start: u64,
    end: u64,
    symbol: String,
}

/// A parsed `perf-<pid>.map` symbol map.
///
/// Later entries overwrite earlier entries for the address subranges they
/// cover, matching the runtime's chronological append-and-reload behavior.
#[derive(Clone, Debug, Default)]
pub struct PerfMap {
    segments: Vec<PerfMapSegment>,
    entries: usize,
    warnings: usize,
}

impl PerfMap {
    /// The conventional runtime path for a process.
    #[must_use]
    pub fn path_for_pid(pid: u32) -> PathBuf {
        PathBuf::from(format!("/tmp/perf-{pid}.map"))
    }

    /// Reads `/tmp/perf-<pid>.map`.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be opened or read.
    pub fn for_pid(pid: u32) -> Result<Self, String> {
        Self::from_path(&Self::path_for_pid(pid))
    }

    /// Reads a perf map file.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be opened or read.
    pub fn from_path(path: &Path) -> Result<Self, String> {
        let file = File::open(path)
            .map_err(|error| format!("failed to open perf map {}: {error}", path.display()))?;
        Self::from_reader(io::BufReader::new(file))
    }

    /// Streams a perf map from any buffered reader.
    ///
    /// # Errors
    ///
    /// Returns an error when the reader fails. Malformed lines are counted in
    /// [`PerfMap::warnings`] and skipped.
    pub fn from_reader<R: BufRead>(mut reader: R) -> Result<Self, String> {
        let mut map = Self::default();
        let mut line = Vec::new();
        loop {
            let read = read_bounded_line(&mut reader, &mut line)
                .map_err(|error| format!("failed to read perf map: {error}"))?;
            if read == 0 {
                break;
            }
            map.parse_line(&line);
        }
        Ok(map)
    }

    fn parse_line(&mut self, line: &[u8]) {
        let text = String::from_utf8_lossy(line);
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        let Some((address, rest)) = take_token(text) else {
            self.warnings = self.warnings.saturating_add(1);
            return;
        };
        let Some((size, symbol)) = take_token(rest) else {
            self.warnings = self.warnings.saturating_add(1);
            return;
        };
        let (Ok(address), Ok(size)) = (parse_hex(address), parse_hex(size)) else {
            self.warnings = self.warnings.saturating_add(1);
            return;
        };
        let symbol = symbol.trim();
        if symbol.is_empty() || size == 0 {
            self.warnings = self.warnings.saturating_add(1);
            return;
        }
        self.insert(address, size, symbol.to_string());
    }

    fn insert(&mut self, start: u64, size: u64, symbol: String) {
        let Some(end) = start.checked_add(size) else {
            self.warnings = self.warnings.saturating_add(1);
            return;
        };
        self.entries = self.entries.saturating_add(1);
        let first = self
            .segments
            .partition_point(|segment| segment.end <= start);
        let mut last = first;
        let mut prefix = None;
        let mut suffix = None;
        while last < self.segments.len() && self.segments[last].start < end {
            let segment = &self.segments[last];
            if segment.start < start && prefix.is_none() {
                prefix = Some(PerfMapSegment {
                    start: segment.start,
                    end: start,
                    symbol: segment.symbol.clone(),
                });
            }
            if segment.end > end {
                suffix = Some(PerfMapSegment {
                    start: end,
                    end: segment.end,
                    symbol: segment.symbol.clone(),
                });
            }
            last += 1;
        }
        let mut replacement = Vec::new();
        if let Some(prefix) = prefix {
            replacement.push(prefix);
        }
        replacement.push(PerfMapSegment { start, end, symbol });
        if let Some(suffix) = suffix {
            replacement.push(suffix);
        }
        self.segments.splice(first..last, replacement);
    }

    /// Resolves a runtime address to the newest symbol covering it.
    #[must_use]
    pub fn resolve(&self, address: u64) -> Option<&str> {
        let index = self
            .segments
            .partition_point(|segment| segment.end <= address);
        let segment = self.segments.get(index)?;
        (segment.start <= address && address < segment.end).then_some(segment.symbol.as_str())
    }

    /// Number of well-formed entries applied.
    #[must_use]
    pub fn entries(&self) -> usize {
        self.entries
    }

    /// Number of malformed or truncated lines skipped.
    #[must_use]
    pub fn warnings(&self) -> usize {
        self.warnings
    }

    /// Number of non-overlapping address segments after overwrite handling.
    #[must_use]
    pub fn segment_count(&self) -> usize {
        self.segments.len()
    }
}

fn take_token(input: &str) -> Option<(&str, &str)> {
    let input = input.trim_start();
    if input.is_empty() {
        return None;
    }
    match input.find(char::is_whitespace) {
        Some(index) => Some((&input[..index], &input[index..])),
        None => Some((input, "")),
    }
}

fn parse_hex(token: &str) -> Result<u64, std::num::ParseIntError> {
    let token = token
        .strip_prefix("0x")
        .or_else(|| token.strip_prefix("0X"))
        .unwrap_or(token);
    u64::from_str_radix(token, 16)
}

fn read_bounded_line<R: BufRead>(reader: &mut R, line: &mut Vec<u8>) -> io::Result<usize> {
    line.clear();
    let mut total = 0;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(total);
        }
        let (chunk, consumed) = match available.iter().position(|&byte| byte == b'\n') {
            Some(index) => (&available[..=index], index + 1),
            None => (available, available.len()),
        };
        if line.len() < MAX_PERF_MAP_LINE {
            let keep = (MAX_PERF_MAP_LINE - line.len()).min(chunk.len());
            line.extend_from_slice(&chunk[..keep]);
        }
        total += chunk.len();
        let newline = chunk.last() == Some(&b'\n');
        reader.consume(consumed);
        if newline {
            return Ok(total);
        }
    }
}

/// A symbol resolved from a JIT code entry or `perf-<pid>.map`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JitResolvedSymbol<'a> {
    pub entry: Option<&'a JitCodeEntry>,
    pub name: Cow<'a, str>,
    pub debug: Option<&'a JitDebugEntry>,
}

/// Timestamp-aware index over jitdump files and perf maps.
#[derive(Clone, Debug, Default)]
pub struct JitSymbolIndex {
    dumps: Vec<JitDump>,
    perf_maps: HashMap<u32, PerfMap>,
}

impl JitSymbolIndex {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns whether the index holds any jitdump or perf-map data.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.dumps.is_empty() && self.perf_maps.is_empty()
    }

    /// Adds a parsed jitdump.
    pub fn add_dump(&mut self, dump: JitDump) {
        self.dumps.push(dump);
    }

    /// Adds a perf map for a process, replacing any earlier map for that pid.
    pub fn add_perf_map(&mut self, pid: u32, map: PerfMap) {
        self.perf_maps.insert(pid, map);
    }

    /// Resolves `address` at `timestamp` for `pid`.
    ///
    /// The newest code entry active at the timestamp wins, so address reuse and
    /// `JIT_CODE_MOVE` are both handled chronologically. When no jitdump covers
    /// the address, `perf-<pid>.map` is still consulted directly.
    #[must_use]
    pub fn resolve(&self, pid: u32, timestamp: u64, address: u64) -> Option<JitResolvedSymbol<'_>> {
        let entry = self
            .dumps
            .iter()
            .filter_map(|dump| dump.resolve_entry(pid, timestamp, address))
            .max_by_key(|entry| (entry.timestamp, entry.sequence));
        let map_name = self
            .perf_maps
            .get(&pid)
            .and_then(|map| map.resolve(address));
        let Some(entry) = entry else {
            return map_name.map(|symbol| JitResolvedSymbol {
                entry: None,
                name: Cow::Borrowed(symbol),
                debug: None,
            });
        };
        let debug = self
            .dumps
            .iter()
            .filter_map(|dump| dump.debug_info(pid, address))
            .max_by_key(|entry| (entry.effective_address(), entry.sequence));
        let name = if let Some(symbol) = map_name {
            Cow::Borrowed(symbol)
        } else if let Some(symbol) = entry.name.as_deref() {
            Cow::Borrowed(symbol)
        } else if let Some(debug) = debug {
            Cow::Owned(format!("{}:{}", debug.filename, debug.lineno))
        } else if let Some(index) = entry.code_index {
            Cow::Owned(format!("jit_{index}"))
        } else {
            Cow::Owned(format!("jit_{:x}", entry.address))
        };
        Some(JitResolvedSymbol {
            entry: Some(entry),
            name,
            debug,
        })
    }

    /// Debug line entries retained for `pid`.
    pub fn debug_entries(&self, pid: u32) -> impl Iterator<Item = &JitDebugEntry> {
        self.dumps
            .iter()
            .flat_map(|dump| dump.debug_entries.iter())
            .filter(move |entry| entry.pid == pid)
    }

    /// Unwinding-info entries retained for `pid`.
    pub fn unwind_entries(&self, pid: u32) -> impl Iterator<Item = &JitUnwindEntry> {
        self.dumps
            .iter()
            .flat_map(|dump| dump.unwind_entries.iter())
            .filter(move |entry| entry.pid == pid)
    }

    /// Whether any retained dump for `pid` ended mid-record.
    #[must_use]
    pub fn truncated_tail(&self, pid: u32) -> bool {
        self.dumps.iter().any(|dump| {
            dump.truncated_tail
                && (dump.header.pid == pid || dump.entries.iter().any(|entry| entry.pid == pid))
        })
    }
}

/// Paths of the JIT artifacts copied for a capture.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct JitArtifacts {
    pub perf_map: Option<PathBuf>,
    pub jit_dump: Option<PathBuf>,
}

impl JitArtifacts {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.perf_map.is_none() && self.jit_dump.is_none()
    }
}

impl fmt::Display for JitArtifacts {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for path in [self.perf_map.as_ref(), self.jit_dump.as_ref()]
            .into_iter()
            .flatten()
        {
            if !first {
                formatter.write_str(", ")?;
            }
            first = false;
            write!(formatter, "{}", path.display())?;
        }
        Ok(())
    }
}

/// Copies active `/tmp/perf-<pid>.map` and `/tmp/jit-<pid>.dump` files into a
/// capture directory so saved recordings stay self-contained.
///
/// # Errors
///
/// Returns an error when the capture directory cannot be created or an
/// existing artifact cannot be copied.
pub fn copy_jit_artifacts_for_pid(pid: u32, capture_dir: &Path) -> Result<JitArtifacts, String> {
    copy_jit_artifacts_for_pid_from(pid, Path::new("/tmp"), capture_dir)
}

/// Copies JIT artifacts for `pid` from `source_dir` into `capture_dir`.
///
/// Missing source artifacts are skipped. This is the testable form of
/// [`copy_jit_artifacts_for_pid`].
///
/// # Errors
///
/// Returns an error when the capture directory cannot be created or an
/// existing artifact cannot be copied.
pub fn copy_jit_artifacts_for_pid_from(
    pid: u32,
    source_dir: &Path,
    capture_dir: &Path,
) -> Result<JitArtifacts, String> {
    std::fs::create_dir_all(capture_dir).map_err(|error| {
        format!(
            "failed to create capture directory {}: {error}",
            capture_dir.display()
        )
    })?;
    let mut artifacts = JitArtifacts::default();
    let perf_map = source_dir.join(format!("perf-{pid}.map"));
    if perf_map.is_file() {
        let destination = capture_dir.join(format!("perf-{pid}.map"));
        std::fs::copy(&perf_map, &destination).map_err(|error| {
            format!(
                "failed to copy {} to {}: {error}",
                perf_map.display(),
                destination.display()
            )
        })?;
        artifacts.perf_map = Some(destination);
    }
    let jit_dump = source_dir.join(format!("jit-{pid}.dump"));
    if jit_dump.is_file() {
        let destination = capture_dir.join(format!("jit-{pid}.dump"));
        std::fs::copy(&jit_dump, &destination).map_err(|error| {
            format!(
                "failed to copy {} to {}: {error}",
                jit_dump.display(),
                destination.display()
            )
        })?;
        artifacts.jit_dump = Some(destination);
    }
    Ok(artifacts)
}
