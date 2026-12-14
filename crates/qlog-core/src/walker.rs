//! The structural walker for JSON `.qlog` files (spec §5.2).
//!
//! It steps through the root object, the `traces` array and each trace object
//! by hand, and lets serde_json parse every value it reaches. Keys may come in
//! any order at both levels.

use std::borrow::Cow;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::file::{self, FileError, Format, Parsed, is_ws, salvage, span_len};
use crate::head::EventHead;
use crate::index::TraceBuilder;
use crate::trace::{Trace, TraceEntry, TraceError, TraceMeta};
use crate::warnings::{WarningKind, Warnings};

/// The walk ended early. Everything complete so far is kept and marked
/// truncated. `eof` says whether the input simply ran out; otherwise the JSON
/// is invalid at the position where the walk stopped.
struct Stop {
    eof: bool,
}

struct Walker<'a, 'p> {
    b: &'a [u8],
    pos: usize,
    progress: &'p AtomicU64,
}

#[derive(Default)]
struct Root {
    parsed: Parsed,
    file_schema_seen: bool,
    serialization_format: Option<Value>,
}

pub(crate) fn walk(b: &[u8], start: usize, progress: &AtomicU64) -> Result<Parsed, FileError> {
    let mut w = Walker {
        b,
        pos: start,
        progress,
    };
    let mut root = Root::default();
    match w.root(&mut root)? {
        Ok(()) => {
            // RFC 8259 §2: a JSON text is one value. Anything but whitespace
            // after the root object is not part of the qlog file.
            if w.peek().is_some() {
                let at = w.pos as u64;
                root.parsed
                    .warnings
                    .add(WarningKind::TrailingData, Some(at));
            }
        }
        Err(stop) => {
            root.parsed.truncated = true;
            if !stop.eof {
                let at = w.pos as u64;
                root.parsed.warnings.add(WarningKind::InvalidJson, Some(at));
            }
        }
    }
    if !root.file_schema_seen {
        return Err(FileError::MissingFileSchema);
    }
    file::check_serialization_format(
        Format::Json,
        root.serialization_format.as_ref(),
        &mut root.parsed.warnings,
    );
    progress.store(b.len() as u64, Ordering::Relaxed);
    Ok(root.parsed)
}

impl<'a> Walker<'a, '_> {
    fn peek(&mut self) -> Option<u8> {
        while self.b.get(self.pos).is_some_and(|&c| is_ws(c)) {
            self.pos += 1;
        }
        self.b.get(self.pos).copied()
    }

    fn eat(&mut self, c: u8) -> Result<(), Stop> {
        match self.peek() {
            Some(b) if b == c => {
                self.pos += 1;
                Ok(())
            }
            other => Err(Stop {
                eof: other.is_none(),
            }),
        }
    }

    /// Parses the JSON value at the next token. On success the position moves
    /// past it; on failure it stays at the start of the token, after any
    /// whitespace.
    fn value<T: Deserialize<'a>>(&mut self) -> Result<T, Stop> {
        self.peek();
        let mut it = serde_json::Deserializer::from_slice(&self.b[self.pos..]).into_iter::<T>();
        match it.next() {
            Some(Ok(v)) => {
                self.pos += it.byte_offset();
                Ok(v)
            }
            Some(Err(e)) => Err(Stop { eof: e.is_eof() }),
            None => Err(Stop { eof: true }),
        }
    }

    fn key(&mut self) -> Result<Cow<'a, str>, Stop> {
        let k = self.value::<Cow<'a, str>>()?;
        self.eat(b':')?;
        Ok(k)
    }

    /// After a member or element: `,` continues, `close` ends.
    fn next_or_close(&mut self, close: u8) -> Result<bool, Stop> {
        match self.peek() {
            Some(b',') => {
                self.pos += 1;
                Ok(true)
            }
            Some(c) if c == close => {
                self.pos += 1;
                Ok(false)
            }
            other => Err(Stop {
                eof: other.is_none(),
            }),
        }
    }

    /// Walks the root object. The outer `Result` carries header errors; the
    /// inner one says whether the walk stopped early.
    fn root(&mut self, root: &mut Root) -> Result<Result<(), Stop>, FileError> {
        if let Err(stop) = self.eat(b'{') {
            return Ok(Err(stop));
        }
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Ok(()));
        }
        loop {
            let key = match self.key() {
                Ok(key) => key,
                Err(stop) => return Ok(Err(stop)),
            };
            match key.as_ref() {
                "qlog_version" | "qlog_format" => return Err(FileError::OldFormat),
                "traces" => {
                    if let Err(stop) = self.traces(root) {
                        return Ok(Err(stop));
                    }
                }
                _ => {
                    self.peek();
                    let at = self.pos as u64;
                    let v = match self.value::<Value>() {
                        Ok(v) => v,
                        Err(stop) => return Ok(Err(stop)),
                    };
                    match key.as_ref() {
                        "file_schema" => {
                            file::check_file_schema(Format::Json, &v)?;
                            root.file_schema_seen = true;
                        }
                        "serialization_format" => root.serialization_format = Some(v),
                        // main-schema-15 §3, Figure 2: `? title: text`.
                        "title" | "description" => {
                            let text = v.as_str().map(str::to_owned);
                            if text.is_none() {
                                let w = &mut root.parsed.warnings;
                                w.add(WarningKind::MalformedRootField, Some(at));
                            }
                            if key == "title" {
                                root.parsed.title = text;
                            } else {
                                root.parsed.description = text;
                            }
                        }
                        _ => {}
                    }
                }
            }
            match self.next_or_close(b'}') {
                Ok(true) => {}
                Ok(false) => return Ok(Ok(())),
                Err(stop) => return Ok(Err(stop)),
            }
        }
    }

    fn traces(&mut self, root: &mut Root) -> Result<(), Stop> {
        if self.peek() != Some(b'[') {
            let at = self.pos as u64;
            self.value::<Value>()?;
            root.parsed
                .warnings
                .add(WarningKind::MalformedTraces, Some(at));
            return Ok(());
        }
        let at = self.pos as u64;
        self.pos += 1;
        if self.peek() == Some(b']') {
            // main-schema-15 §4, Figure 3: `? traces: [+ Trace / TraceError]`.
            // The field may be absent, but when present it has an entry.
            self.pos += 1;
            root.parsed.warnings.add(WarningKind::TracesEmpty, Some(at));
            return Ok(());
        }
        loop {
            self.trace(root)?;
            if !self.next_or_close(b']')? {
                return Ok(());
            }
        }
    }

    /// One element of `traces`: a Trace or a TraceError (main-schema-15 §4).
    fn trace(&mut self, root: &mut Root) -> Result<(), Stop> {
        if self.peek() != Some(b'{') {
            let at = self.pos as u64;
            self.value::<Value>()?;
            root.parsed
                .warnings
                .add(WarningKind::MalformedTraces, Some(at));
            return Ok(());
        }
        self.pos += 1;
        let mut map = Map::new();
        let mut builder = TraceBuilder::default();
        let mut has_events = false;
        let mut warnings = Warnings::default();
        let body = self.trace_body(&mut map, &mut builder, &mut has_events, &mut warnings);
        let truncated = body.is_err();
        let entry = finish_entry(
            map,
            builder,
            has_events,
            truncated,
            warnings,
            &mut root.parsed.warnings,
        );
        root.parsed.traces.push(entry);
        body
    }

    fn trace_body(
        &mut self,
        map: &mut Map<String, Value>,
        builder: &mut TraceBuilder,
        has_events: &mut bool,
        warnings: &mut Warnings,
    ) -> Result<(), Stop> {
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(());
        }
        loop {
            let key = self.key()?;
            if key == "events" {
                *has_events = true;
                self.events(builder, warnings)?;
            } else {
                let v = self.value::<Value>()?;
                map.insert(key.into_owned(), v);
            }
            if !self.next_or_close(b'}')? {
                return Ok(());
            }
        }
    }

    fn events(&mut self, builder: &mut TraceBuilder, warnings: &mut Warnings) -> Result<(), Stop> {
        if self.peek() != Some(b'[') {
            let at = self.pos as u64;
            self.value::<Value>()?;
            warnings.add(WarningKind::MalformedTraceField, Some(at));
            return Ok(());
        }
        self.pos += 1;
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(());
        }
        loop {
            self.event(builder)?;
            if builder.len().is_multiple_of(4096) {
                self.progress.store(self.pos as u64, Ordering::Relaxed);
            }
            if !self.next_or_close(b']')? {
                return Ok(());
            }
        }
    }

    fn event(&mut self, builder: &mut TraceBuilder) -> Result<(), Stop> {
        let first = self.peek();
        let start = self.pos;
        if first == Some(b'{')
            && let Ok(head) = self.value::<EventHead<'a>>()
        {
            builder.push(&head, start as u64, span_len(start, self.pos));
            return Ok(());
        }
        // Not an event head, but maybe valid JSON: skip it, keeping a valid
        // time (spec §5.4). Invalid JSON stops the walk.
        let v = self.value::<Value>()?;
        let (time, time_format) = salvage(&v);
        builder.push_malformed(time, time_format, start as u64, span_len(start, self.pos));
        Ok(())
    }
}

/// Builds a trace entry once its object has closed or the file was cut off.
/// `has_events` says whether an `events` key was seen (spec §5.2).
fn finish_entry(
    map: Map<String, Value>,
    builder: TraceBuilder,
    has_events: bool,
    truncated: bool,
    mut warnings: Warnings,
    file_warnings: &mut Warnings,
) -> TraceEntry {
    // main-schema-15 §4.3: a TraceError has error_description and no events.
    // It has no warnings of its own, so its warnings go to the file.
    if !has_events && map.contains_key("error_description") {
        return TraceEntry::Error(TraceError::from_map(map, file_warnings));
    }
    let (meta, defaults) = TraceMeta::from_map(map, &mut warnings);
    // A truncated trace may simply not have reached these keys.
    if !truncated {
        if !has_events {
            warnings.add(WarningKind::EventsMissing, None);
        }
        if meta.event_schemas.is_empty() {
            warnings.add(WarningKind::EventSchemasMissing, None);
        }
    }
    TraceEntry::Trace(Trace::build(meta, &defaults, builder, truncated, warnings))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file::detect;
    use crate::trace::VantagePointType;

    const HEADER: &str = r#""file_schema": "urn:ietf:params:qlog:file:contained", "serialization_format": "application/qlog+json""#;
    const SCHEMAS: &str = r#""event_schemas": ["urn:ietf:params:qlog:events:quic"]"#;

    fn walk_str(s: &str) -> Result<Parsed, FileError> {
        let (format, start) = detect(s.as_bytes())?;
        assert_eq!(format, Format::Json);
        walk(s.as_bytes(), start, &AtomicU64::new(0))
    }

    fn parsed(s: &str) -> Parsed {
        walk_str(s).unwrap_or_else(|e| panic!("{e}"))
    }

    fn trace(p: &Parsed, i: usize) -> &Trace {
        match &p.traces[i] {
            TraceEntry::Trace(t) => t,
            TraceEntry::Error(e) => panic!("trace {i} is a TraceError: {e:?}"),
        }
    }

    fn names(t: &Trace) -> Vec<&str> {
        (0..t.events.len()).map(|r| t.events.name(r)).collect()
    }

    #[test]
    fn one_trace_with_spans() {
        let s = format!(
            r#"{{{HEADER}, "title": "f", "traces": [{{"title": "t", {SCHEMAS},
                "vantage_point": {{"type": "client"}},
                "events": [{{"time": 1, "name": "quic:a", "data": {{}}}},
                           {{"time": 2, "name": "quic:b", "data": {{}}}}]}}]}}"#
        );
        let p = parsed(&s);
        assert_eq!(p.title.as_deref(), Some("f"));
        assert!(!p.truncated && p.warnings.is_empty());
        let t = trace(&p, 0);
        assert!(t.warnings.is_empty(), "{:?}", t.warnings);
        assert_eq!(names(t), vec!["quic:a", "quic:b"]);
        assert_eq!(
            t.meta.vantage_point.as_ref().unwrap().kind,
            VantagePointType::Client
        );
        assert_eq!(
            &s.as_bytes()[t.events.span(1)],
            br#"{"time": 2, "name": "quic:b", "data": {}}"#
        );
    }

    #[test]
    fn key_order_is_free_at_both_levels() {
        // traces before file_schema; events before common_fields and vantage_point.
        let p = parsed(&format!(
            r#"{{"traces": [{{"events": [{{"time": 10, "name": "quic:a", "data": {{}}}},
                                         {{"time": 5, "name": "quic:b", "data": {{}}, "path_id": 0}}],
                "common_fields": {{"time_format": "relative_to_previous_event", "group_id": "g", "path_id": 2}},
                "vantage_point": {{"type": "server"}}, {SCHEMAS}}}], {HEADER}}}"#
        ));
        let t = trace(&p, 0);
        // The second event's path_id 0 differs from common_fields' 2.
        assert_eq!(t.warnings.count(WarningKind::CommonFieldOverride), 1);
        assert_eq!(t.warnings.total(), 1);
        assert_eq!(t.events.time_ms, vec![10.0, 15.0]);
        assert_eq!(t.groups, vec!["".to_string(), "g".into()]);
        assert_eq!(t.events.group, vec![1, 1]);
        assert_eq!(t.events.path_id(0), Some(2));
        assert_eq!(t.events.path_id(1), Some(0));
        assert_eq!(
            t.meta.vantage_point.as_ref().unwrap().kind,
            VantagePointType::Server
        );
    }

    #[test]
    fn traces_is_optional_but_not_empty() {
        let p = parsed(&format!("{{{HEADER}}}"));
        assert!(p.traces.is_empty() && p.warnings.is_empty());
        // main-schema-15 §4, Figure 3: `? traces: [+ Trace / TraceError]`.
        let s = format!(r#"{{{HEADER}, "traces": []}}"#);
        let p = parsed(&s);
        assert!(p.traces.is_empty() && !p.truncated);
        assert_eq!(p.warnings.count(WarningKind::TracesEmpty), 1);
        assert_eq!(p.warnings.total(), 1);
        let (_, e) = p.warnings.iter().next().unwrap();
        assert_eq!(e.offsets, vec![s.find('[').unwrap() as u64]);
    }

    #[test]
    fn bytes_after_the_root_object_are_warned() {
        let s = format!("{{{HEADER}}}\n  {{\"x\": 1}}\n");
        let p = parsed(&s);
        assert!(!p.truncated);
        assert_eq!(p.warnings.count(WarningKind::TrailingData), 1);
        let (_, e) = p.warnings.iter().next().unwrap();
        assert_eq!(e.offsets, vec![s.rfind('{').unwrap() as u64]);
        // Whitespace after the root is fine (RFC 8259 §2).
        assert!(parsed(&format!("{{{HEADER}}}\r\n\t ")).warnings.is_empty());
    }

    #[test]
    fn invalid_json_is_reported_where_reading_stopped() {
        let full = format!(
            r#"{{{HEADER}, "traces": [{{{SCHEMAS}, "events": [{{"time": 1, "name": "quic:a", "data": {{}}}}, {{"time": 2, oops}}]}}]}}"#
        );
        let p = parsed(&full);
        assert!(p.truncated);
        assert_eq!(trace(&p, 0).events.len(), 1);
        assert_eq!(p.warnings.count(WarningKind::InvalidJson), 1);
        let (_, e) = p
            .warnings
            .iter()
            .find(|(k, _)| *k == WarningKind::InvalidJson)
            .unwrap();
        // The event that does not parse starts here.
        assert_eq!(e.offsets, vec![full.find(r#"{"time": 2"#).unwrap() as u64]);
        // A missing separator stops the walk too, at the unexpected byte.
        let s = format!(r#"{{{HEADER} "traces": []}}"#);
        let p = parsed(&s);
        assert!(p.truncated);
        assert_eq!(p.warnings.count(WarningKind::InvalidJson), 1);
        let (_, e) = p
            .warnings
            .iter()
            .find(|(k, _)| *k == WarningKind::InvalidJson)
            .unwrap();
        assert_eq!(e.offsets, vec![s.find(r#""traces""#).unwrap() as u64]);
    }

    #[test]
    fn invalid_json_offset_skips_whitespace_before_the_bad_token() {
        let s = format!("{{{HEADER},\n   \"title\":\n  oops}}");
        let p = parsed(&s);
        assert_eq!(p.warnings.count(WarningKind::InvalidJson), 1);
        let (_, e) = p.warnings.iter().next().unwrap();
        assert_eq!(e.offsets, vec![s.find("oops").unwrap() as u64]);
        let s = format!("{{{HEADER}, \"traces\": [{{{SCHEMAS},\n \"title\": \n\t oops}}]}}");
        let p = parsed(&s);
        assert_eq!(p.warnings.count(WarningKind::InvalidJson), 1);
        let (_, e) = p.warnings.iter().next().unwrap();
        assert_eq!(e.offsets, vec![s.find("oops").unwrap() as u64]);
    }

    #[test]
    fn a_file_cut_off_is_truncated_without_invalid_json() {
        let full = format!(
            r#"{{{HEADER}, "traces": [{{{SCHEMAS}, "events": [{{"time": 1, "name": "quic:a", "data": {{}}}}]}}]}}"#
        );
        let cuts = [
            full.len() - 1,
            full.len() - 3,
            full.find("[{").unwrap() + 1,
            full.find(r#""time""#).unwrap() + 3,
            full.find(r#"1, "name""#).unwrap(),
        ];
        for cut in cuts {
            let p = parsed(&full[..cut]);
            assert!(p.truncated, "cut {cut}");
            assert_eq!(p.warnings.count(WarningKind::InvalidJson), 0, "cut {cut}");
        }
    }

    #[test]
    fn a_file_cut_off_inside_a_skipped_number_is_truncated_not_invalid() {
        for tail in [
            r#""traces": -"#.to_string(),
            r#""traces": [1."#.to_string(),
            format!(r#""traces": [{{{SCHEMAS}, "events": 1e"#),
        ] {
            let p = parsed(&format!("{{{HEADER}, {tail}"));
            assert!(p.truncated, "{tail}");
            assert_eq!(p.warnings.count(WarningKind::InvalidJson), 0, "{tail}");
        }
        // A real syntax error on the same path is still invalid JSON.
        let p = parsed(&format!(r#"{{{HEADER}, "traces": -x}}"#));
        assert!(p.truncated);
        assert_eq!(p.warnings.count(WarningKind::InvalidJson), 1);
    }

    #[test]
    fn trace_error_entries_are_kept() {
        let p = parsed(&format!(
            r#"{{{HEADER}, "traces": [{{"error_description": "File could not be found",
                "uri": "/srv/traces/today/latest.qlog", "vantage_point": {{"type": "server"}}}},
                {{{SCHEMAS}, "events": []}}]}}"#
        ));
        let TraceEntry::Error(e) = &p.traces[0] else {
            panic!("expected TraceError")
        };
        assert_eq!(e.error_description, "File could not be found");
        assert!(matches!(p.traces[1], TraceEntry::Trace(_)));
        assert!(p.warnings.is_empty());
    }

    #[test]
    fn trace_error_warnings_are_file_warnings() {
        // A TraceError has no warnings of its own, so its malformed fields
        // are reported at file level instead of being lost.
        let p = parsed(&format!(
            r#"{{{HEADER}, "traces": [{{"error_description": 5, "uri": 7}}]}}"#
        ));
        assert!(matches!(p.traces[0], TraceEntry::Error(_)));
        assert_eq!(p.warnings.count(WarningKind::MalformedTraceField), 2);
    }

    #[test]
    fn header_errors() {
        assert!(matches!(walk_str("{}"), Err(FileError::MissingFileSchema)));
        assert!(matches!(
            walk_str(r#"{"qlog_version": "0.3", "traces": []}"#),
            Err(FileError::OldFormat)
        ));
        assert!(matches!(
            walk_str(r#"{"qlog_format": "NDJSON", "qlog_version": "0.4"}"#),
            Err(FileError::OldFormat)
        ));
        assert!(matches!(
            walk_str(r#"{"file_schema": "urn:ietf:params:qlog:file:sequential"}"#),
            Err(FileError::UnknownFileSchema { .. })
        ));
    }

    #[test]
    fn serialization_format_problems_are_warnings() {
        let p = parsed(r#"{"file_schema": "urn:ietf:params:qlog:file:contained"}"#);
        assert_eq!(p.warnings.count(WarningKind::SerializationFormat), 1);
        let p = parsed(
            r#"{"file_schema": "urn:ietf:params:qlog:file:contained", "serialization_format": "APPLICATION/QLOG+JSON"}"#,
        );
        assert!(p.warnings.is_empty());
    }

    #[test]
    fn wrong_typed_root_title_and_description_are_warned() {
        // main-schema-15 §3, Figure 2: `? title: text`, `? description: text`.
        let p = parsed(&format!(
            r#"{{{HEADER}, "title": 123, "description": [], "traces": []}}"#
        ));
        assert_eq!(p.warnings.count(WarningKind::MalformedRootField), 2);
        assert_eq!((p.title, p.description), (None, None));
        let p = parsed(&format!(
            r#"{{{HEADER}, "title": "t", "description": "d", "traces": []}}"#
        ));
        assert_eq!(p.warnings.count(WarningKind::MalformedRootField), 0);
    }

    #[test]
    fn bom_whitespace_and_crlf_are_accepted() {
        let p = parsed(&format!(
            "\u{feff} \r\n{{{HEADER},\r\n \"title\": \"t\"}}\r\n"
        ));
        assert!(p.warnings.is_empty() && !p.truncated);
    }

    #[test]
    fn truncated_inside_events_keeps_complete_events() {
        let full = format!(
            r#"{{{HEADER}, "traces": [{{{SCHEMAS}, "events": [{{"time": 1, "name": "quic:a", "data": {{}}}}, {{"time": 2, "name": "quic:b", "data": {{}}}}]}}]}}"#
        );
        let cut = full.find(r#"{"time": 2"#).unwrap() + 12;
        let p = parsed(&full[..cut]);
        assert!(p.truncated);
        let t = trace(&p, 0);
        assert!(t.truncated);
        assert_eq!(names(t), vec!["quic:a"]);
        assert!(t.warnings.is_empty(), "{:?}", t.warnings);
    }

    #[test]
    fn truncated_before_common_fields_uses_draft_defaults() {
        // common_fields would have come after events: relative_to_epoch, default group.
        let p = parsed(&format!(
            r#"{{{HEADER}, "traces": [{{"events": [{{"time": 3, "name": "quic:a", "data": {{}}}}, {{"time": 4, "na"#
        ));
        let t = trace(&p, 0);
        assert!(t.truncated && t.meta.common_fields.is_none());
        assert_eq!(t.events.time_ms, vec![3.0]);
        assert_eq!(t.events.group, vec![0]);
        // event_schemas may have come later: not warned for a truncated trace.
        assert!(t.warnings.is_empty(), "{:?}", t.warnings);
    }

    #[test]
    fn missing_closing_brackets_after_the_last_event() {
        let p = parsed(&format!(
            r#"{{{HEADER}, "traces": [{{{SCHEMAS}, "events": [{{"time": 1, "name": "quic:a", "data": {{}}}}"#
        ));
        assert!(p.truncated);
        assert_eq!(trace(&p, 0).events.len(), 1);
    }

    #[test]
    fn malformed_events_are_skipped_and_counted() {
        let p = parsed(&format!(
            r#"{{{HEADER}, "traces": [{{{SCHEMAS}, "common_fields": {{"time_format": "relative_to_previous_event"}},
                "events": [{{"time": 10, "name": "quic:a", "data": {{}}}},
                           5,
                           {{"time": 2, "name": 7, "data": {{}}}},
                           {{"time": 1, "name": "quic:b", "data": {{}}}}]}}]}}"#
        ));
        let t = trace(&p, 0);
        // The malformed event with time 2 still advances the running time.
        assert_eq!(t.events.time_ms, vec![10.0, 13.0]);
        assert_eq!(t.warnings.count(WarningKind::MalformedEvent), 2);
        assert!(!t.truncated);
    }

    #[test]
    fn missing_events_and_schemas_are_warned() {
        let p = parsed(&format!(
            r#"{{{HEADER}, "traces": [{{"title": "x"}}, {{"event_schemas": [], "events": []}}]}}"#
        ));
        let t = trace(&p, 0);
        assert_eq!(t.warnings.count(WarningKind::EventsMissing), 1);
        assert_eq!(t.warnings.count(WarningKind::EventSchemasMissing), 1);
        let t = trace(&p, 1);
        assert_eq!(t.warnings.count(WarningKind::EventsMissing), 0);
        assert_eq!(t.warnings.count(WarningKind::EventSchemasMissing), 1);
    }

    #[test]
    fn non_array_traces_and_non_object_entries_are_skipped() {
        let p = parsed(&format!(
            r#"{{{HEADER}, "traces": [5, {{{SCHEMAS}, "events": []}}]}}"#
        ));
        assert_eq!(p.traces.len(), 1);
        assert_eq!(p.warnings.count(WarningKind::MalformedTraces), 1);
        let p = parsed(&format!(r#"{{{HEADER}, "traces": {{}}}}"#));
        assert!(p.traces.is_empty());
        assert_eq!(p.warnings.count(WarningKind::MalformedTraces), 1);
    }

    #[test]
    fn non_array_events_are_skipped_with_a_warning() {
        // main-schema-15 §4.2: events is an array. Another type is skipped, but
        // the key was there, so this is not EventsMissing.
        let p = parsed(&format!(
            r#"{{{HEADER}, "traces": [{{{SCHEMAS}, "events": {{}}}}]}}"#
        ));
        let t = trace(&p, 0);
        assert!(t.events.is_empty());
        assert!(!t.truncated);
        assert_eq!(t.warnings.count(WarningKind::MalformedTraceField), 1);
        assert_eq!(t.warnings.count(WarningKind::EventsMissing), 0);
    }

    #[test]
    fn integers_as_strings_are_accepted_in_heads() {
        let p = parsed(&format!(
            r#"{{{HEADER}, "traces": [{{{SCHEMAS}, "events": [{{"time": 1, "name": "quic:a", "data": {{}}, "path_id": "4294967295"}}]}}]}}"#
        ));
        assert_eq!(trace(&p, 0).events.path_id(0), Some(u32::MAX));
    }

    #[test]
    fn progress_reaches_the_end() {
        let s = format!(r#"{{{HEADER}, "traces": [{{{SCHEMAS}, "events": []}}]}}"#);
        let progress = AtomicU64::new(0);
        walk(s.as_bytes(), 0, &progress).unwrap();
        assert_eq!(progress.load(Ordering::Relaxed), s.len() as u64);
    }
}
