//! JSON-SEQ `.sqlog` files (spec §5.3; main-schema-15 §5, §11.2; RFC 7464).

use std::iter::Peekable;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

use crate::file::{self, FileError, Format, Parsed, is_ws, salvage, span_len};
use crate::head::EventHead;
use crate::index::TraceBuilder;
use crate::trace::{Trace, TraceEntry, TraceMeta};
use crate::warnings::{WarningKind, Warnings};

const RS: u8 = 0x1E;

/// Splits on RS and yields `(offset, record)` for every record that is not
/// empty or whitespace-only, trimmed of JSON whitespace (RFC 7464 §2.1, which
/// also makes a CR before the LF harmless).
struct Records<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> Iterator for Records<'a> {
    type Item = (usize, &'a [u8]);

    fn next(&mut self) -> Option<(usize, &'a [u8])> {
        while self.pos < self.b.len() {
            let body = if self.b[self.pos] == RS {
                self.pos + 1
            } else {
                self.pos
            };
            let end = self.b[body..]
                .iter()
                .position(|&c| c == RS)
                .map_or(self.b.len(), |i| body + i);
            self.pos = end;
            let mut s = body;
            let mut e = end;
            while s < e && is_ws(self.b[s]) {
                s += 1;
            }
            while e > s && is_ws(self.b[e - 1]) {
                e -= 1;
            }
            if s < e {
                return Some((s, &self.b[s..e]));
            }
        }
        None
    }
}

pub(crate) fn split(b: &[u8], start: usize, progress: &AtomicU64) -> Result<Parsed, FileError> {
    let mut records = Records { b, pos: start }.peekable();
    let Some((header_at, header)) = records.next() else {
        return Err(FileError::BadHeader("no records".into()));
    };
    let header: Value =
        serde_json::from_slice(header).map_err(|e| FileError::BadHeader(e.to_string()))?;
    let Value::Object(mut root) = header else {
        return Err(FileError::BadHeader("not an object".into()));
    };
    if root.contains_key("qlog_version") || root.contains_key("qlog_format") {
        return Err(FileError::OldFormat);
    }
    let schema = root
        .get("file_schema")
        .ok_or(FileError::MissingFileSchema)?;
    file::check_file_schema(Format::JsonSeq, schema)?;

    let mut parsed = Parsed::default();
    file::check_serialization_format(
        Format::JsonSeq,
        root.get("serialization_format"),
        &mut parsed.warnings,
    );
    // main-schema-15 §3, Figure 2: `? title: text`, `? description: text`.
    let mut text = |key: &str| {
        let v = root.get(key)?;
        let text = v.as_str().map(str::to_owned);
        if text.is_none() {
            let at = Some(header_at as u64);
            parsed.warnings.add(WarningKind::MalformedRootField, at);
        }
        text
    };
    (parsed.title, parsed.description) = (text("title"), text("description"));
    let Some(Value::Object(trace_map)) = root.remove("trace") else {
        return Err(FileError::MissingTrace);
    };

    let mut warnings = Warnings::default();
    let (meta, defaults) = TraceMeta::from_map(trace_map, &mut warnings);
    if meta.event_schemas.is_empty() {
        warnings.add(WarningKind::EventSchemasMissing, None);
    }
    let mut builder = TraceBuilder::default();
    let truncated = events(&mut records, &mut builder, progress);
    parsed.traces.push(TraceEntry::Trace(Trace::build(
        meta, &defaults, builder, truncated, warnings,
    )));
    parsed.truncated = truncated;
    progress.store(b.len() as u64, Ordering::Relaxed);
    Ok(parsed)
}

/// Indexes the event records. Returns whether the last record was cut off.
fn events(
    records: &mut Peekable<Records<'_>>,
    builder: &mut TraceBuilder,
    progress: &AtomicU64,
) -> bool {
    while let Some((offset, rec)) = records.next() {
        let len = span_len(0, rec.len());
        if rec[0] == b'{'
            && let Ok(head) = serde_json::from_slice::<EventHead>(rec)
        {
            builder.push(&head, offset as u64, len);
        } else {
            match serde_json::from_slice::<Value>(rec) {
                Ok(v) => {
                    let (time, tf) = salvage(&v);
                    builder.push_malformed(time, tf, offset as u64, len);
                }
                // Invalid JSON in the final record: the writer was cut off.
                Err(_) if records.peek().is_none() => return true,
                // Invalid JSON elsewhere: RS lets us skip just this record.
                Err(_) => builder.push_malformed(None, None, offset as u64, len),
            }
        }
        if builder.len().is_multiple_of(4096) {
            progress.store(offset as u64, Ordering::Relaxed);
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file::detect;

    const SEQ_HEADER: &str = r#""file_schema": "urn:ietf:params:qlog:file:sequential", "serialization_format": "application/qlog+json-seq""#;
    const SCHEMAS: &str = r#""event_schemas": ["urn:ietf:params:qlog:events:quic"]"#;

    fn records(b: &[u8]) -> Vec<(usize, &[u8])> {
        Records { b, pos: 0 }.collect()
    }

    fn seq(records: &[&str]) -> String {
        records.iter().map(|r| format!("\x1E{r}\n")).collect()
    }

    fn split_str(s: &str) -> Result<Parsed, FileError> {
        let (format, start) = detect(s.as_bytes())?;
        assert_eq!(format, Format::JsonSeq);
        split(s.as_bytes(), start, &AtomicU64::new(0))
    }

    fn trace(p: &Parsed) -> &Trace {
        match &p.traces[0] {
            TraceEntry::Trace(t) => t,
            TraceEntry::Error(e) => panic!("unexpected TraceError: {e:?}"),
        }
    }

    #[test]
    fn wrong_typed_root_title_and_description_are_warned() {
        // main-schema-15 §3, Figure 2: `? title: text`, `? description: text`.
        let s = seq(&[&format!(
            r#"{{{SEQ_HEADER}, "title": 123, "description": [], "trace": {{{SCHEMAS}}}}}"#
        )]);
        let p = split_str(&s).unwrap();
        assert_eq!(p.warnings.count(WarningKind::MalformedRootField), 2);
        assert_eq!((p.title, p.description), (None, None));
    }

    #[test]
    fn records_skip_empty_ones_and_trim_whitespace() {
        let b = b"\x1E\x1E \n\x1E{\"a\":1}\r\n\x1E\x1E  {}\n";
        assert_eq!(records(b), vec![(5, &b"{\"a\":1}"[..]), (18, &b"{}"[..])]);
        assert!(records(b"\x1E\x1E\n").is_empty());
    }

    #[test]
    fn header_then_events() {
        let s = seq(&[
            &format!(
                r#"{{{SEQ_HEADER}, "title": "s", "trace": {{{SCHEMAS}, "common_fields": {{"group_id": "g"}}}}}}"#
            ),
            r#"{"time": 2, "name": "quic:parameters_set", "data": {}}"#,
            r#"{"time": 7, "name": "quic:packet_sent", "data": {}}"#,
        ]);
        let p = split_str(&s).unwrap();
        assert_eq!(p.title.as_deref(), Some("s"));
        assert!(p.warnings.is_empty() && !p.truncated);
        let t = trace(&p);
        assert!(t.warnings.is_empty(), "{:?}", t.warnings);
        assert_eq!(t.events.time_ms, vec![2.0, 7.0]);
        assert_eq!(t.groups, vec!["".to_string(), "g".into()]);
        assert_eq!(
            &s.as_bytes()[t.events.span(1)],
            br#"{"time": 7, "name": "quic:packet_sent", "data": {}}"#
        );
    }

    #[test]
    fn empty_records_and_crlf() {
        let s = format!(
            "\x1E\x1E\n\x1E{{{SEQ_HEADER}, \"trace\": {{{SCHEMAS}}}}}\r\n\x1E\x1E{}\r\n\x1E  \n",
            r#"{"time": 1, "name": "quic:a", "data": {}}"#
        );
        let p = split_str(&s).unwrap();
        assert_eq!(trace(&p).events.len(), 1);
        assert!(!p.truncated);
    }

    #[test]
    fn truncated_last_record() {
        let mut s = seq(&[
            &format!(r#"{{{SEQ_HEADER}, "trace": {{{SCHEMAS}}}}}"#),
            r#"{"time": 1, "name": "quic:a", "data": {}}"#,
        ]);
        s.push_str("\x1E{\"time\": 2, \"name\": \"qu");
        let p = split_str(&s).unwrap();
        assert!(p.truncated);
        let t = trace(&p);
        assert!(t.truncated);
        assert_eq!(t.events.len(), 1);
    }

    #[test]
    fn bad_record_in_the_middle_is_skipped() {
        let p = split_str(&seq(&[
            &format!(r#"{{{SEQ_HEADER}, "trace": {{{SCHEMAS}}}}}"#),
            r#"{"time": 1, "na"#,
            r#"{"time": 2, "name": "quic:a", "data": {}}"#,
        ]))
        .unwrap();
        let t = trace(&p);
        assert!(!t.truncated);
        assert_eq!(t.events.len(), 1);
        assert_eq!(t.warnings.count(WarningKind::MalformedEvent), 1);
    }

    #[test]
    fn missing_event_schemas_and_serialization_format_are_warned() {
        let p = split_str(&seq(&[
            r#"{"file_schema": "urn:ietf:params:qlog:file:sequential", "trace": {}}"#,
        ]))
        .unwrap();
        assert_eq!(p.warnings.count(WarningKind::SerializationFormat), 1);
        assert_eq!(
            trace(&p).warnings.count(WarningKind::EventSchemasMissing),
            1
        );
    }

    #[test]
    fn header_errors() {
        let err = |s: &str| split_str(s).unwrap_err();
        assert!(matches!(
            err(&seq(&[
                r#"{"file_schema": "urn:ietf:params:qlog:file:sequential"}"#
            ])),
            FileError::MissingTrace
        ));
        assert!(matches!(
            err(&seq(&[r#"{"qlog_version": "0.3"}"#])),
            FileError::OldFormat
        ));
        assert!(matches!(
            err(&seq(&[r#"{"trace": {}}"#])),
            FileError::MissingFileSchema
        ));
        assert!(matches!(
            err(&seq(&[
                r#"{"file_schema": "urn:ietf:params:qlog:file:contained", "trace": {}}"#
            ])),
            FileError::UnknownFileSchema { .. }
        ));
        assert!(matches!(
            err("\x1E{\"file_schema\": "),
            FileError::BadHeader(_)
        ));
        assert!(matches!(err("\x1E\x1E\n"), FileError::BadHeader(_)));
    }
}
