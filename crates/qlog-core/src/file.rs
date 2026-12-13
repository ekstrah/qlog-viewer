//! Opening a file, format detection and header checks (spec §5.1).

use std::fmt;
use std::fs::File;
use std::io;
use std::ops::Deref;
use std::path::Path;
use std::sync::atomic::AtomicU64;

use serde::Deserialize;
use serde_json::Value;

use crate::head::TimeFormat;
use crate::trace::{Trace, TraceEntry};
use crate::warnings::{WarningKind, Warnings};
use crate::{seq, walker};

pub const FILE_SCHEMA_CONTAINED: &str = "urn:ietf:params:qlog:file:contained";
pub const FILE_SCHEMA_SEQUENTIAL: &str = "urn:ietf:params:qlog:file:sequential";
pub const MEDIA_TYPE_JSON: &str = "application/qlog+json";
pub const MEDIA_TYPE_JSON_SEQ: &str = "application/qlog+json-seq";

/// The serialization, detected from the content, never from the extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// main-schema-15 §11.1, QlogFile.
    Json,
    /// main-schema-15 §11.2, QlogFileSeq.
    JsonSeq,
}

impl Format {
    pub fn file_schema(self) -> &'static str {
        match self {
            Format::Json => FILE_SCHEMA_CONTAINED,
            Format::JsonSeq => FILE_SCHEMA_SEQUENTIAL,
        }
    }

    pub fn media_type(self) -> &'static str {
        match self {
            Format::Json => MEDIA_TYPE_JSON,
            Format::JsonSeq => MEDIA_TYPE_JSON_SEQ,
        }
    }
}

/// A file that cannot be shown at all (spec §9.1, level 1).
#[derive(Debug)]
pub enum FileError {
    Io(io::Error),
    /// The content starts with neither `{` nor RS.
    NotQlog,
    /// `qlog_version` or `qlog_format`: qlog 0.3/0.4 or earlier.
    OldFormat,
    MissingFileSchema,
    UnknownFileSchema {
        found: String,
        expected: &'static str,
    },
    /// The JSON-SEQ header record has no `trace` object.
    MissingTrace,
    /// The JSON-SEQ header record is not a JSON object.
    BadHeader(String),
}

impl fmt::Display for FileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FileError::Io(e) => write!(f, "cannot read file: {e}"),
            FileError::NotQlog => f.write_str("not a qlog file"),
            FileError::OldFormat => f.write_str("old qlog format (0.3/0.4), not supported"),
            FileError::MissingFileSchema => f.write_str("not a qlog file (missing file_schema)"),
            FileError::UnknownFileSchema { found, expected } => {
                write!(f, "unsupported file_schema {found:?} (expected {expected})")
            }
            FileError::MissingTrace => f.write_str("JSON-SEQ header has no trace object"),
            FileError::BadHeader(e) => write!(f, "malformed JSON-SEQ header: {e}"),
        }
    }
}

impl std::error::Error for FileError {}

impl From<io::Error> for FileError {
    fn from(e: io::Error) -> Self {
        FileError::Io(e)
    }
}

/// The file's bytes: memory-mapped, or owned (tests and in-memory input).
pub enum Bytes {
    Mmap(memmap2::Mmap),
    Owned(Vec<u8>),
}

impl Deref for Bytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Bytes::Mmap(m) => m,
            Bytes::Owned(v) => v,
        }
    }
}

/// What the walker or the splitter extracted from the bytes.
#[derive(Debug, Default)]
pub(crate) struct Parsed {
    pub title: Option<String>,
    pub description: Option<String>,
    pub traces: Vec<TraceEntry>,
    pub warnings: Warnings,
    pub truncated: bool,
}

/// An opened, indexed file: QlogFile (main-schema-15 §4) or QlogFileSeq (§5);
/// spec §5.
pub struct LoadedFile {
    pub format: Format,
    pub title: Option<String>,
    pub description: Option<String>,
    pub traces: Vec<TraceEntry>,
    /// File-level warnings; each trace has its own.
    pub warnings: Warnings,
    /// The file ended before its JSON was complete.
    pub truncated: bool,
    bytes: Bytes,
}

impl LoadedFile {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The raw JSON text of one event of one of this file's traces.
    pub fn event_bytes(&self, trace: &Trace, row: usize) -> &[u8] {
        &self.bytes[trace.events.span(row)]
    }
}

impl fmt::Debug for LoadedFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoadedFile")
            .field("format", &self.format)
            .field("traces", &self.traces.len())
            .field("truncated", &self.truncated)
            .finish_non_exhaustive()
    }
}

/// Opens and indexes a file. `progress` receives the byte position reached,
/// for a progress bar (position / file length).
pub fn open(path: &Path, progress: &AtomicU64) -> Result<LoadedFile, FileError> {
    let file = File::open(path)?;
    // SAFETY: memmap2 maps the file shared and read-only. If another process
    // truncates the file while it is mapped, reads can fault (SIGBUS on Unix);
    // if it rewrites bytes in place, the bytes change under a live `&[u8]`,
    // which is undefined behaviour in Rust. Spec §11 accepts both as the usual
    // mmap trade-off. On Windows the mapping blocks truncation, not in-place
    // writes.
    let mmap = unsafe { memmap2::Mmap::map(&file)? };
    load(Bytes::Mmap(mmap), progress)
}

/// Indexes bytes already in memory.
pub fn load_bytes(bytes: Vec<u8>) -> Result<LoadedFile, FileError> {
    load(Bytes::Owned(bytes), &AtomicU64::new(0))
}

fn load(bytes: Bytes, progress: &AtomicU64) -> Result<LoadedFile, FileError> {
    let (format, start) = detect(&bytes)?;
    let parsed = match format {
        Format::Json => walker::walk(&bytes, start, progress)?,
        Format::JsonSeq => seq::split(&bytes, start, progress)?,
    };
    Ok(LoadedFile {
        format,
        title: parsed.title,
        description: parsed.description,
        traces: parsed.traces,
        warnings: parsed.warnings,
        truncated: parsed.truncated,
        bytes,
    })
}

pub(crate) fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

pub(crate) fn span_len(start: usize, end: usize) -> u32 {
    u32::try_from(end - start).unwrap_or(u32::MAX)
}

/// The `time` and `time_format` of an event that failed to parse as a head.
pub(crate) fn salvage(v: &Value) -> (Option<f64>, Option<TimeFormat>) {
    let time = v.get("time").and_then(Value::as_f64);
    let tf = v
        .get("time_format")
        .and_then(|t| TimeFormat::deserialize(t).ok());
    (time, tf)
}

/// Skips a UTF-8 BOM and whitespace, then detects the format from the first
/// byte: RS for JSON-SEQ, `{` for JSON. Returns the position of that byte.
pub(crate) fn detect(bytes: &[u8]) -> Result<(Format, usize), FileError> {
    let mut i = if bytes.starts_with(b"\xEF\xBB\xBF") {
        3
    } else {
        0
    };
    while bytes.get(i).is_some_and(|&b| is_ws(b)) {
        i += 1;
    }
    match bytes.get(i) {
        Some(0x1E) => Ok((Format::JsonSeq, i)),
        Some(b'{') => Ok((Format::Json, i)),
        _ => Err(FileError::NotQlog),
    }
}

/// main-schema-15 §4, §5: the file_schema must match the serialization.
pub(crate) fn check_file_schema(format: Format, v: &Value) -> Result<(), FileError> {
    let expected = format.file_schema();
    match v.as_str() {
        Some(s) if s == expected => Ok(()),
        _ => Err(FileError::UnknownFileSchema {
            found: v.as_str().map_or_else(|| v.to_string(), str::to_owned),
            expected,
        }),
    }
}

/// main-schema-15 §3: serialization_format is required and case-insensitive.
pub(crate) fn check_serialization_format(format: Format, v: Option<&Value>, w: &mut Warnings) {
    let ok = v
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case(format.media_type()));
    if !ok {
        w.add(WarningKind::SerializationFormat, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_format_after_bom_and_whitespace() {
        assert_eq!(detect(b"{}").unwrap(), (Format::Json, 0));
        assert_eq!(detect(b"\xEF\xBB\xBF \r\n{").unwrap(), (Format::Json, 6));
        assert_eq!(detect(b"\n\x1E{}").unwrap(), (Format::JsonSeq, 1));
        for bad in [&b""[..], b"   ", b"[1]", b"qlog", b"\xEF\xBB\xBF"] {
            assert!(matches!(detect(bad), Err(FileError::NotQlog)));
        }
    }

    #[test]
    fn file_schema_must_match_the_format() {
        let v = |s: &str| Value::String(s.into());
        assert!(check_file_schema(Format::Json, &v(FILE_SCHEMA_CONTAINED)).is_ok());
        assert!(check_file_schema(Format::JsonSeq, &v(FILE_SCHEMA_SEQUENTIAL)).is_ok());
        assert!(check_file_schema(Format::Json, &v(FILE_SCHEMA_SEQUENTIAL)).is_err());
        assert!(check_file_schema(Format::Json, &Value::from(5)).is_err());
    }

    #[test]
    fn serialization_format_is_case_insensitive_and_warned_when_off() {
        let mut w = Warnings::default();
        check_serialization_format(
            Format::Json,
            Some(&Value::from("Application/QLOG+JSON")),
            &mut w,
        );
        assert!(w.is_empty());
        check_serialization_format(
            Format::Json,
            Some(&Value::from(MEDIA_TYPE_JSON_SEQ)),
            &mut w,
        );
        check_serialization_format(Format::JsonSeq, None, &mut w);
        assert_eq!(w.count(WarningKind::SerializationFormat), 2);
    }

    #[test]
    fn salvage_keeps_a_numeric_time_and_a_known_time_format() {
        let v: Value = serde_json::from_str(
            r#"{"time": 2.5, "name": 7, "time_format": "relative_to_previous_event"}"#,
        )
        .unwrap();
        assert_eq!(
            salvage(&v),
            (Some(2.5), Some(TimeFormat::RelativeToPreviousEvent))
        );
        assert_eq!(salvage(&Value::from(5)), (None, None));
        assert_eq!(span_len(10, 25), 15);
    }

    #[test]
    fn messages_match_the_spec() {
        assert_eq!(
            FileError::OldFormat.to_string(),
            "old qlog format (0.3/0.4), not supported"
        );
        assert_eq!(
            FileError::MissingFileSchema.to_string(),
            "not a qlog file (missing file_schema)"
        );
        assert_eq!(FileError::NotQlog.to_string(), "not a qlog file");
    }
}
