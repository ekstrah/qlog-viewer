//! The per-event fields the index needs (spec §5.4), and the `common_fields`
//! defaults for them.

use std::borrow::Cow;
use std::ops::Deref;

use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::{Map, Value};

use crate::num::Uint32;
use crate::warnings::{WarningKind, Warnings};

/// main-schema-15 §7.1, Figure 17 (TimeFormat).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeFormat {
    RelativeToEpoch,
    RelativeToPreviousEvent,
    /// Any other string: treated as `relative_to_epoch`, with a warning (§13).
    #[serde(other)]
    Unknown,
}

/// main-schema-15 §7.1, Figure 16 (ReferenceTime).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReferenceTime {
    /// `"system"`, `"monotonic"` or any other text.
    pub clock_type: String,
    /// An RFC 3339 date-time, or `"unknown"`.
    pub epoch: String,
    #[serde(default)]
    pub wall_clock_time: Option<String>,
}

impl ReferenceTime {
    /// The epoch in nanoseconds since the Unix epoch, when the clock is
    /// `"system"` and the epoch is an RFC 3339 date-time.
    pub fn system_epoch_ns(&self) -> Option<i128> {
        if self.clock_type != "system" {
            return None;
        }
        self.epoch
            .parse::<jiff::Timestamp>()
            .ok()
            .map(|t| t.as_nanosecond())
    }

    /// main-schema-15 §7.1: a monotonic clock's epoch MUST be `"unknown"`.
    pub fn is_monotonic_with_epoch(&self) -> bool {
        self.clock_type == "monotonic" && self.epoch != "unknown"
    }
}

/// A JSON string that borrows from the input when it has no escapes.
/// (`Option<Cow<str>>` alone always allocates: serde only borrows a `Cow`
/// that is a field of its own.)
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct Text<'a>(#[serde(borrow)] pub Cow<'a, str>);

impl Deref for Text<'_> {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

/// main-schema-15 §7, Figure 14 (Event): only the fields the index needs.
/// `data` is skipped without allocating; only its presence is recorded.
/// multipath-00 §4 adds the top-level `path_id`.
#[derive(Debug, Default, Deserialize)]
pub struct EventHead<'a> {
    #[serde(default)]
    pub time: Option<f64>,
    #[serde(default, borrow)]
    pub name: Option<Text<'a>>,
    #[serde(default)]
    pub data: Option<IgnoredAny>,
    #[serde(default)]
    pub time_format: Option<TimeFormat>,
    #[serde(default)]
    pub reference_time: Option<ReferenceTime>,
    #[serde(default, borrow)]
    pub group_id: Option<Text<'a>>,
    #[serde(default)]
    pub path_id: Option<Uint32>,
}

/// The head fields of `common_fields` (main-schema-15 §7.5; multipath-00 §6
/// allows `path_id` there). An event that does not carry a field takes it from
/// here.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CommonDefaults {
    pub time: Option<f64>,
    pub name: Option<String>,
    pub has_data: bool,
    pub time_format: Option<TimeFormat>,
    pub reference_time: Option<ReferenceTime>,
    pub group_id: Option<String>,
    pub path_id: Option<u32>,
}

impl CommonDefaults {
    /// Reads the head fields from a `common_fields` object. An entry of the
    /// wrong type is ignored, with a warning; other keys are not looked at
    /// (main-schema-15 §7.5: unknown entries MUST be disregarded).
    pub fn from_map(map: &Map<String, Value>, warnings: &mut Warnings) -> Self {
        fn field<'v, T: Deserialize<'v>>(
            map: &'v Map<String, Value>,
            key: &str,
            warnings: &mut Warnings,
        ) -> Option<T> {
            let v = map.get(key)?;
            match T::deserialize(v) {
                Ok(t) => Some(t),
                Err(_) => {
                    warnings.add(WarningKind::MalformedCommonField, None);
                    None
                }
            }
        }
        CommonDefaults {
            time: field::<f64>(map, "time", warnings),
            name: field::<String>(map, "name", warnings),
            // As in an event head, `"data": null` counts as absent.
            has_data: map.get("data").is_some_and(|v| !v.is_null()),
            time_format: field::<TimeFormat>(map, "time_format", warnings),
            reference_time: field::<ReferenceTime>(map, "reference_time", warnings),
            group_id: field::<String>(map, "group_id", warnings),
            path_id: field::<Uint32>(map, "path_id", warnings).map(|p| p.0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_reads_all_fields_and_borrows_name() {
        let src = r#"{"time": 1.5, "name": "quic:packet_sent", "data": {"x": [1, 2]},
            "time_format": "relative_to_previous_event",
            "reference_time": {"clock_type": "system", "epoch": "2019-03-29T22:55:53.572Z"},
            "group_id": "g1", "path_id": "7", "tuple": "t", "custom": {"a": 1}}"#;
        let h: EventHead = serde_json::from_str(src).unwrap();
        assert_eq!(h.time, Some(1.5));
        assert!(matches!(
            h.name,
            Some(Text(Cow::Borrowed("quic:packet_sent")))
        ));
        assert!(h.data.is_some());
        assert_eq!(h.time_format, Some(TimeFormat::RelativeToPreviousEvent));
        assert_eq!(h.reference_time.unwrap().epoch, "2019-03-29T22:55:53.572Z");
        assert_eq!(h.group_id.as_deref(), Some("g1"));
        assert_eq!(h.path_id, Some(Uint32(7)));
    }

    #[test]
    fn head_fields_are_optional_and_unknown_time_format_is_kept() {
        let h: EventHead = serde_json::from_str(r#"{"time_format": "relative_to_moon"}"#).unwrap();
        assert_eq!(h.time, None);
        assert!(h.name.is_none() && h.data.is_none());
        assert_eq!(h.time_format, Some(TimeFormat::Unknown));
    }

    #[test]
    fn wrong_types_fail_the_head() {
        for bad in [
            r#"{"time": "5"}"#,
            r#"{"name": 5}"#,
            r#"{"path_id": -1}"#,
            r#"{"reference_time": {"epoch": "unknown"}}"#,
            r#"{"time_format": 1}"#,
        ] {
            assert!(serde_json::from_str::<EventHead>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn reference_time_epochs() {
        let rt = |c: &str, e: &str| ReferenceTime {
            clock_type: c.into(),
            epoch: e.into(),
            wall_clock_time: None,
        };
        assert_eq!(
            rt("system", "1970-01-01T00:00:00.000Z").system_epoch_ns(),
            Some(0)
        );
        assert_eq!(
            rt("system", "1970-01-01T00:00:01+00:00").system_epoch_ns(),
            Some(1_000_000_000)
        );
        assert_eq!(rt("system", "unknown").system_epoch_ns(), None);
        assert_eq!(rt("monotonic", "unknown").system_epoch_ns(), None);
        assert!(rt("monotonic", "1970-01-01T00:00:00Z").is_monotonic_with_epoch());
        assert!(!rt("monotonic", "unknown").is_monotonic_with_epoch());
        assert!(!rt("system", "1970-01-01T00:00:00Z").is_monotonic_with_epoch());
    }

    #[test]
    fn common_defaults_read_known_keys_and_warn_on_wrong_types() {
        let v: Value = serde_json::from_str(
            r#"{"group_id": "g", "time_format": "relative_to_previous_event", "path_id": 3,
                "odcid": "abc", "reference_time": 5, "data": null}"#,
        )
        .unwrap();
        let mut w = Warnings::default();
        let c = CommonDefaults::from_map(v.as_object().unwrap(), &mut w);
        assert_eq!(c.group_id.as_deref(), Some("g"));
        assert_eq!(c.time_format, Some(TimeFormat::RelativeToPreviousEvent));
        assert_eq!(c.path_id, Some(3));
        assert_eq!(c.reference_time, None);
        assert!(!c.has_data);
        assert_eq!(w.count(WarningKind::MalformedCommonField), 1);
    }
}
