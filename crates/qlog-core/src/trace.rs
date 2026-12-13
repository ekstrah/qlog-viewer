//! Traces and their metadata (spec §5.5).

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::head::{CommonDefaults, ReferenceTime};
use crate::index::{EventIndex, TraceBuilder};
use crate::warnings::{WarningKind, Warnings};

/// main-schema-15 §6, Figure 12 (VantagePointType).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VantagePointType {
    Client,
    Server,
    Network,
    Unknown,
    /// A value the draft does not define (§13: tools must not break on it).
    #[serde(other)]
    Unrecognized,
}

/// main-schema-15 §6, Figure 12 (VantagePointFlow).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VantagePointFlow {
    Client,
    Server,
    Unknown,
    #[serde(other)]
    Unrecognized,
}

/// main-schema-15 §6, Figure 12 (VantagePoint).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct VantagePoint {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(rename = "type")]
    pub kind: VantagePointType,
    #[serde(default)]
    pub flow: Option<VantagePointFlow>,
}

/// main-schema-15 §4.2, Figure 5 (Trace) and §5.1, Figure 11 (TraceSeq),
/// without the events.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TraceMeta {
    pub title: Option<String>,
    pub description: Option<String>,
    pub vantage_point: Option<VantagePoint>,
    pub event_schemas: Vec<String>,
    /// From `common_fields`, else from the first event that carries one.
    pub reference_time: Option<ReferenceTime>,
    /// Raw `common_fields`, for display.
    pub common_fields: Option<Value>,
}

/// One indexed trace: main-schema-15 §4.2 (Trace), and §5.1 (TraceSeq) for
/// JSON-SEQ files.
#[derive(Debug, Clone, Default)]
pub struct Trace {
    pub meta: TraceMeta,
    pub events: EventIndex,
    /// Interned `group_id` values. Index 0 is the default group (spec §3.4):
    /// events with no `group_id`. Any other entry may be `""`: an explicit
    /// empty `group_id`, which is a group of its own (main-schema-15 §7.3).
    pub groups: Vec<String>,
    /// The trace was cut off (spec §5.2, §5.3). If `common_fields` is also
    /// `None`, it was never seen and the draft defaults were used.
    pub truncated: bool,
    pub warnings: Warnings,
}

/// main-schema-15 §4.3, Figure 7 (TraceError).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceError {
    pub error_description: String,
    pub uri: Option<String>,
    pub vantage_point: Option<VantagePoint>,
}

/// One entry of `traces`: a Trace or a TraceError (main-schema-15 §4.1).
#[derive(Debug, Clone)]
#[expect(
    clippy::large_enum_variant,
    reason = "a file holds a handful of traces; boxing buys nothing"
)]
pub enum TraceEntry {
    Trace(Trace),
    Error(TraceError),
}

/// Removes `key` and deserializes it; a value of the wrong type is treated as
/// absent, with a warning.
fn take<T: DeserializeOwned>(
    map: &mut Map<String, Value>,
    key: &str,
    w: &mut Warnings,
) -> Option<T> {
    let v = map.remove(key)?;
    match serde_json::from_value(v) {
        Ok(t) => Some(t),
        Err(_) => {
            w.add(WarningKind::MalformedTraceField, None);
            None
        }
    }
}

impl TraceMeta {
    /// Reads the metadata from a trace object's keys other than `events`.
    pub fn from_map(mut map: Map<String, Value>, w: &mut Warnings) -> (TraceMeta, CommonDefaults) {
        let common_fields = match map.remove("common_fields") {
            Some(v @ Value::Object(_)) => Some(v),
            Some(_) => {
                w.add(WarningKind::MalformedTraceField, None);
                None
            }
            None => None,
        };
        let defaults = match &common_fields {
            Some(Value::Object(m)) => CommonDefaults::from_map(m, w),
            _ => CommonDefaults::default(),
        };
        let meta = TraceMeta {
            title: take(&mut map, "title", w),
            description: take(&mut map, "description", w),
            vantage_point: take(&mut map, "vantage_point", w),
            event_schemas: take(&mut map, "event_schemas", w).unwrap_or_default(),
            reference_time: None,
            common_fields,
        };
        (meta, defaults)
    }
}

impl TraceError {
    /// Reads a TraceError object (main-schema-15 §4.3).
    pub fn from_map(mut map: Map<String, Value>, w: &mut Warnings) -> TraceError {
        // main-schema-15 §4.3: error_description is text. Another type is
        // kept as its JSON text, with a warning.
        let error_description = match map.remove("error_description") {
            Some(Value::String(s)) => s,
            other => {
                w.add(WarningKind::MalformedTraceField, None);
                other.map(|v| v.to_string()).unwrap_or_default()
            }
        };
        TraceError {
            error_description,
            uri: take(&mut map, "uri", w),
            vantage_point: take(&mut map, "vantage_point", w),
        }
    }
}

impl Trace {
    /// Resolves the collected events against the trace's `common_fields`
    /// defaults (spec §5.4, §5.6) and assembles the trace.
    pub fn build(
        mut meta: TraceMeta,
        defaults: &CommonDefaults,
        builder: TraceBuilder,
        truncated: bool,
        mut warnings: Warnings,
    ) -> Trace {
        let built = builder.finish(defaults, &mut warnings);
        meta.reference_time = built.reference_time;
        Trace {
            meta,
            events: built.index,
            groups: built.groups,
            truncated,
            warnings,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(json: &str) -> Map<String, Value> {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn meta_reads_trace_fields() {
        let mut w = Warnings::default();
        let (meta, defaults) = TraceMeta::from_map(
            map(r#"{"title": "t", "description": "d",
                "vantage_point": {"name": "wireshark trace", "type": "network", "flow": "client"},
                "event_schemas": ["urn:ietf:params:qlog:events:quic"],
                "common_fields": {"group_id": "g"}, "custom": 1}"#),
            &mut w,
        );
        assert!(w.is_empty());
        assert_eq!(meta.title.as_deref(), Some("t"));
        let vp = meta.vantage_point.unwrap();
        assert_eq!(vp.kind, VantagePointType::Network);
        assert_eq!(vp.flow, Some(VantagePointFlow::Client));
        assert_eq!(meta.event_schemas.len(), 1);
        assert_eq!(defaults.group_id.as_deref(), Some("g"));
    }

    #[test]
    fn wrong_types_are_absent_with_a_warning_and_unknown_values_are_kept() {
        let mut w = Warnings::default();
        let (meta, _) = TraceMeta::from_map(
            map(r#"{"title": 5, "vantage_point": {"type": "satellite"}, "common_fields": []}"#),
            &mut w,
        );
        assert_eq!(meta.title, None);
        assert_eq!(meta.common_fields, None);
        assert_eq!(
            meta.vantage_point.unwrap().kind,
            VantagePointType::Unrecognized
        );
        assert_eq!(w.count(WarningKind::MalformedTraceField), 2);
    }

    #[test]
    fn trace_error_from_map() {
        let mut w = Warnings::default();
        let e = TraceError::from_map(
            map(r#"{"error_description": "File could not be found",
                "uri": "/srv/traces/today/latest.qlog", "vantage_point": {"type": "server"}}"#),
            &mut w,
        );
        assert_eq!(e.error_description, "File could not be found");
        assert_eq!(e.uri.as_deref(), Some("/srv/traces/today/latest.qlog"));
        assert_eq!(e.vantage_point.unwrap().kind, VantagePointType::Server);
        assert!(w.is_empty());
        // main-schema-15 §4.3: error_description is text.
        let e = TraceError::from_map(map(r#"{"error_description": 5}"#), &mut w);
        assert_eq!(e.error_description, "5");
        assert_eq!(w.count(WarningKind::MalformedTraceField), 1);
    }

    #[test]
    fn build_resolves_events_with_the_defaults() {
        let mut w = Warnings::default();
        let (meta, defaults) = TraceMeta::from_map(
            map(r#"{"common_fields": {"group_id": "g",
                "reference_time": {"clock_type": "system", "epoch": "1970-01-01T00:00:00Z"}}}"#),
            &mut w,
        );
        let mut b = TraceBuilder::default();
        let head: crate::head::EventHead =
            serde_json::from_str(r#"{"time": 1, "name": "quic:a", "data": {}}"#).unwrap();
        b.push(&head, 0, 10);
        let t = Trace::build(meta, &defaults, b, true, w);
        assert_eq!(t.events.len(), 1);
        assert_eq!(t.groups, vec!["".to_string(), "g".into()]);
        assert_eq!(t.meta.reference_time.unwrap().clock_type, "system");
        assert!(t.truncated && t.warnings.is_empty());
    }
}
