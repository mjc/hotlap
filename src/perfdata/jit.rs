//! Streaming ingestion for Linux JIT profiling artifacts.
//!
//! `perf-<pid>.map` files are written by JIT runtimes as plain text symbol maps.
//! `jit-<pid>.dump` files use the Linux `jitdump` format, which carries code
//! loads, moves, debug line info, and optional unwinding metadata. Both are
//! parsed incrementally so a capture can keep the artifacts it needs without
//! requiring an external `perf inject --jit` pass.
#![allow(clippy::module_name_repetitions)]

use std::fs::File;
use std::io::{self, ErrorKind, Read};
use std::path::Path;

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

pub(crate) const MAX_JITDUMP_BYTES: u64 = 256 * 1024 * 1024;
const MAX_RECORDS: usize = 500_000;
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
        if header.version != 1 || header.pid == 0 || header.pid == u32::MAX {
            return Err("unsupported jitdump version or invalid process ID".into());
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
    active_by_index: std::collections::HashMap<u64, usize>,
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
    pub fn parse_with_options<R: Read>(reader: R, options: JitDumpOptions) -> Result<Self, String> {
        let mut reader = io::BufReader::new(reader.take(MAX_JITDUMP_BYTES + 1));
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
            active_by_index: std::collections::HashMap::new(),
        };
        dump.read_records(&mut reader, options)?;
        dump.active_by_index = std::collections::HashMap::new();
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
                entry.pid == pid && entry.contains(address) && entry.timestamp <= timestamp
            })
            .max_by_key(|entry| (entry.timestamp, entry.sequence))
            .filter(|entry| entry.is_active_at(timestamp))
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
            if self.next_sequence >= MAX_RECORDS as u64 {
                return Err("jitdump exceeds retained record limit".into());
            }
            let payload_len = u64::from(total_size - JITDUMP_RECORD_HEADER_SIZE);
            let mut payload = reader.take(payload_len);
            let status = match id {
                JIT_CODE_LOAD => self.parse_load(&mut payload, payload_len, timestamp, options),
                JIT_CODE_MOVE => self.parse_move(&mut payload, payload_len, timestamp),
                JIT_CODE_DEBUG_INFO => self.parse_debug_info(&mut payload, payload_len),
                // The format has no per-code unload record. MOVE retires the
                // old location and CLOSE retires the remaining code in this dump.
                JIT_CODE_CLOSE if payload_len == 0 && valid_time(timestamp) => {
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
            if self.close_timestamp.is_some() {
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
        let code_index = endian.read_u64(&fixed, 32)?;
        if pid != self.header.pid || !valid_time(timestamp) || timestamp < self.header.timestamp {
            return Ok(RecordStatus::Malformed);
        }
        let remaining = payload_len - FIXED;
        let (raw_name, terminated, name_consumed) = read_c_string(payload, MAX_DEBUG_FILENAME)?;
        if !terminated {
            return Ok(RecordStatus::Truncated);
        }
        let name = (!raw_name.is_empty()
            && name_consumed <= MAX_DEBUG_FILENAME as u64 + 1
            && !raw_name.chars().any(char::is_control))
        .then_some(raw_name);
        let after_name = remaining.saturating_sub(name_consumed);
        let address = if code_addr == 0 { vma } else { code_addr };
        if code_size == 0 || code_size > after_name || address.checked_add(code_size).is_none() {
            return Ok(RecordStatus::Malformed);
        }
        let to_read = code_size;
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
        let sequence = self.next_sequence();
        if let Some(previous) = self.active_by_index.insert(code_index, self.entries.len()) {
            let prior = &mut self.entries[previous];
            if prior.timestamp <= timestamp && prior.is_active_at(timestamp) {
                prior.end_timestamp = Some(timestamp);
            }
        }
        self.entries.push(JitCodeEntry {
            pid,
            tid,
            timestamp,
            end_timestamp: None,
            address,
            size: code_size,
            code_address: code_addr,
            code_size,
            code_index: Some(code_index),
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
        // pid, tid, vma, old address, new address, size, code index.
        if payload_len != 48 || !valid_time(timestamp) {
            return Ok(RecordStatus::Malformed);
        }
        let endian = self.header.endian;
        let mut fixed = [0_u8; 48];
        if !read_full(payload, &mut fixed)? {
            return Ok(RecordStatus::Truncated);
        }
        let pid = endian.read_u32(&fixed, 0)?;
        let tid = endian.read_u32(&fixed, 4)?;
        let old_address = endian.read_u64(&fixed, 16)?;
        let address = endian.read_u64(&fixed, 24)?;
        let size = endian.read_u64(&fixed, 32)?;
        let code_index = endian.read_u64(&fixed, 40)?;
        let Some(&previous) = self.active_by_index.get(&code_index) else {
            return Ok(RecordStatus::Malformed);
        };
        let prior = &mut self.entries[previous];
        if pid != self.header.pid
            || prior.address != old_address
            || prior.size != size
            || !prior.is_active_at(timestamp)
            || address.checked_add(size).is_none()
        {
            return Ok(RecordStatus::Malformed);
        }
        let name = prior.name.clone();
        prior.end_timestamp = Some(timestamp);
        self.active_by_index.insert(code_index, self.entries.len());
        let sequence = self.next_sequence();
        self.entries.push(JitCodeEntry {
            pid,
            tid,
            timestamp,
            end_timestamp: None,
            address,
            size,
            code_address: address,
            code_size: size,
            code_index: Some(code_index),
            name,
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
            if self.next_sequence >= MAX_RECORDS as u64 {
                return Err("jitdump exceeds retained record limit".into());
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
                    String::from_utf8(bytes).unwrap_or_default(),
                    false,
                    consumed,
                ));
            }
            Ok(_) => {
                consumed = consumed.saturating_add(1);
                if byte[0] == 0 {
                    return Ok((String::from_utf8(bytes).unwrap_or_default(), true, consumed));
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

/// Splits a complete perf map line into a validated address range and symbol.
pub(crate) fn perf_map_fields(line: &str) -> Option<(u64, u64, &str)> {
    let (address, rest) = line.trim().split_once(char::is_whitespace)?;
    let (size, symbol) = rest.trim_start().split_once(char::is_whitespace)?;
    let start = parse_hex(address)?;
    let size = parse_hex(size)?;
    let symbol = symbol.trim();
    start.checked_add(size)?;
    (size != 0 && !symbol.is_empty() && !symbol.chars().any(char::is_control))
        .then_some((start, size, symbol))
}

fn parse_hex(token: &str) -> Option<u64> {
    let digits = token
        .strip_prefix("0x")
        .or_else(|| token.strip_prefix("0X"))
        .unwrap_or(token);
    u64::from_str_radix(digits, 16).ok()
}

pub(crate) fn valid_time(time: u64) -> bool {
    time != 0 && time != u64::MAX
}
