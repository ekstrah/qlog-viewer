//! One event, decoded on demand from its byte span (spec §5.7, §6.2).

use std::fmt::Write;

use serde::Deserialize;
use serde_json::Value;

use crate::num::Uint64;

/// The most text the detail panel shows for one event. An event can be
/// megabytes long (a large `raw.data`), and the panel lays out all of its
/// text every frame.
pub const DETAIL_CAP: usize = 64 * 1024;

/// The event's JSON, pretty-printed, keys in logged order, cut to
/// [`DETAIL_CAP`] bytes with a note saying so.
pub fn pretty(event: &[u8]) -> String {
    let text = match serde_json::from_slice::<Value>(event) {
        Ok(v) => serde_json::to_string_pretty(&v).unwrap_or_else(|e| e.to_string()),
        Err(e) => format!("(not valid JSON: {e})\n{}", String::from_utf8_lossy(event)),
    };
    cap(text, event.len())
}

/// Cuts `text` to [`DETAIL_CAP`] bytes on a character boundary. `event_len`
/// is the event's size in the file, for the note.
fn cap(mut text: String, event_len: usize) -> String {
    if text.len() <= DETAIL_CAP {
        return text;
    }
    text.truncate(text.floor_char_boundary(DETAIL_CAP));
    let _ = write!(
        text,
        "\n… (cut: only the first {} KiB are shown; the event is {event_len} bytes in the file)",
        DETAIL_CAP / 1024
    );
    text
}

/// A one-line summary for the event list, e.g. `1RTT #1234 · 1252 B · stream×2, ack`.
/// `name` is the resolved name from the index: it may come from `common_fields`
/// (main-schema-15 §7.5), so the event's own bytes need not contain it.
pub fn summary(name: &str, event: &[u8]) -> String {
    let Ok(v) = serde_json::from_slice::<Value>(event) else {
        return String::new();
    };
    let Some(data) = v.get("data") else {
        return String::new();
    };
    match name {
        "quic:packet_sent" | "quic:packet_received" => packet_summary(data),
        _ => generic_summary(data),
    }
}

fn uint(v: Option<&Value>) -> Option<u64> {
    v.and_then(|v| Uint64::deserialize(v).ok()).map(|n| n.0)
}

/// RawInfo length (main-schema-15 §10): `length`, else derived from `data` as
/// hex digits / 2 (§11.4). `data` that is not a hexstring (`([0-9a-f]{2})*`,
/// Figure 1) gives no length.
fn raw_length(raw: &Value) -> Option<u64> {
    if let Some(len) = uint(raw.get("length")) {
        return Some(len);
    }
    let hex = raw.get("data")?.as_str()?;
    let valid = hex.len().is_multiple_of(2)
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    valid.then_some(hex.len() as u64 / 2)
}

/// quic-events-14 §5.5, Figure 14 (QUICPacketSent) and §5.6 (QUICPacketReceived):
/// `header.packet_type`, `header.packet_number`, the RawInfo length, `frames[].frame_type`.
fn packet_summary(data: &Value) -> String {
    let mut parts = Vec::new();
    let header = data.get("header");
    let mut head = header
        .and_then(|h| h.get("packet_type"))
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_owned();
    if let Some(pn) = uint(header.and_then(|h| h.get("packet_number"))) {
        let _ = write!(head, " #{pn}");
    }
    parts.push(head);
    if let Some(len) = data.get("raw").and_then(raw_length) {
        parts.push(format!("{len} B"));
    }
    if let Some(frames) = data.get("frames").and_then(Value::as_array) {
        let mut counts: Vec<(&str, usize)> = Vec::new();
        for f in frames {
            let t = f.get("frame_type").and_then(Value::as_str).unwrap_or("?");
            match counts.iter_mut().find(|(n, _)| *n == t) {
                Some((_, c)) => *c += 1,
                None => counts.push((t, 1)),
            }
        }
        let list: Vec<String> = counts
            .iter()
            .map(|(t, c)| {
                if *c > 1 {
                    format!("{t}×{c}")
                } else {
                    (*t).to_owned()
                }
            })
            .collect();
        if !list.is_empty() {
            parts.push(list.join(", "));
        }
    }
    parts.join(" · ")
}

/// The first few `data` entries: scalars as `key=value`, containers abbreviated.
fn generic_summary(data: &Value) -> String {
    const MAX_ENTRIES: usize = 4;
    let Some(obj) = data.as_object() else {
        return String::new();
    };
    let mut out = Vec::new();
    for (k, v) in obj.iter().take(MAX_ENTRIES) {
        let shown = match v {
            Value::String(s) => shorten(s),
            Value::Array(a) => format!("[{}]", a.len()),
            Value::Object(_) => "{…}".to_owned(),
            other => other.to_string(),
        };
        out.push(format!("{k}={shown}"));
    }
    if obj.len() > MAX_ENTRIES {
        out.push("…".to_owned());
    }
    out.join(", ")
}

/// At most `MAX_VALUE_CHARS` characters of `s`, followed by `…` if it was cut.
fn shorten(s: &str) -> String {
    const MAX_VALUE_CHARS: usize = 64;
    if s.chars().nth(MAX_VALUE_CHARS).is_none() {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(MAX_VALUE_CHARS).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_summary_lists_type_number_length_and_frames() {
        let e = br#"{"time": 1, "name": "quic:packet_sent", "data": {
            "header": {"packet_type": "1RTT", "packet_number": "1234"},
            "raw": {"length": 1252},
            "frames": [{"frame_type": "stream"}, {"frame_type": "ack"}, {"frame_type": "stream"}]}}"#;
        assert_eq!(
            summary("quic:packet_sent", e),
            "1RTT #1234 · 1252 B · stream×2, ack"
        );
    }

    #[test]
    fn packet_summary_uses_the_resolved_name() {
        // The name came from common_fields (main-schema-15 §7.5), so the
        // event's own bytes have none.
        let e = br#"{"time": 1, "data": {"header": {"packet_type": "1RTT", "packet_number": 7}}}"#;
        assert_eq!(summary("quic:packet_received", e), "1RTT #7");
    }

    #[test]
    fn packet_length_is_derived_from_raw_data_only_when_length_is_absent() {
        // main-schema-15 §11.4, Figure 42; hexstring is ([0-9a-f]{2})* (Figure 1).
        let e = |raw: &str| {
            format!(r#"{{"data": {{"header": {{"packet_type": "1RTT"}}, "raw": {raw}}}}}"#)
        };
        let s = |raw: &str| summary("quic:packet_sent", e(raw).as_bytes());
        assert_eq!(s(r#"{"data": "051428abff"}"#), "1RTT · 5 B");
        assert_eq!(s(r#"{"length": 1252, "data": "0514"}"#), "1RTT · 1252 B");
        assert_eq!(s(r#"{"data": "05142"}"#), "1RTT");
        assert_eq!(s(r#"{"data": "05AB"}"#), "1RTT");
        assert_eq!(s(r#"{"data": 5}"#), "1RTT");
    }

    #[test]
    fn packet_summary_without_optional_parts() {
        let e = br#"{"time": 1, "name": "quic:packet_received", "data": {"header": {"packet_type": "retry"}}}"#;
        assert_eq!(summary("quic:packet_received", e), "retry");
    }

    #[test]
    fn generic_summary_keeps_logged_key_order() {
        let e = br#"{"time": 1, "name": "x:y", "data": {"z": 1, "a": "s", "l": [1, 2], "o": {}, "more": true}}"#;
        assert_eq!(summary("x:y", e), "z=1, a=s, l=[2], o={…}, …");
    }

    #[test]
    fn long_string_values_are_shortened() {
        let long = "ab".repeat(100);
        let e = format!(r#"{{"data": {{"blob": "{long}", "short": "ok"}}}}"#);
        assert_eq!(
            summary("quic:other", e.as_bytes()),
            format!("blob={}…, short=ok", &long[..64])
        );
        // Characters are counted, not bytes: 64 is kept whole, 65 is cut.
        let edge = "é".repeat(64);
        let e = format!(r#"{{"data": {{"v": "{edge}"}}}}"#);
        assert_eq!(summary("quic:other", e.as_bytes()), format!("v={edge}"));
        let over = "é".repeat(65);
        let e = format!(r#"{{"data": {{"v": "{over}"}}}}"#);
        assert_eq!(summary("quic:other", e.as_bytes()), format!("v={edge}…"));
    }

    #[test]
    fn pretty_is_cut_at_the_cap_on_a_char_boundary() {
        // 'é' is two bytes, so an odd cap position falls inside one.
        let blob = "é".repeat(DETAIL_CAP);
        let e = format!(r#"{{"time":1,"name":"a","data":{{"blob":"{blob}"}}}}"#);
        let p = pretty(e.as_bytes());
        let (shown, note) = p.split_once("\n… (cut").unwrap();
        assert!(shown.len() <= DETAIL_CAP && shown.len() > DETAIL_CAP - 4);
        assert!(note.contains(&format!("the event is {} bytes", e.len())));
        // Under the cap nothing changes.
        assert!(!pretty(br#"{"time":1}"#).contains("cut"));
        // Invalid JSON is capped too.
        let bad = format!("{{oops{}", "x".repeat(2 * DETAIL_CAP));
        assert!(pretty(bad.as_bytes()).len() < DETAIL_CAP + 200);
    }

    #[test]
    fn pretty_keeps_key_order_and_reports_bad_json() {
        let p = pretty(br#"{"time":1,"name":"a","data":{}}"#);
        assert!(p.find("time").unwrap() < p.find("name").unwrap());
        assert!(pretty(b"{oops").starts_with("(not valid JSON"));
    }
}
