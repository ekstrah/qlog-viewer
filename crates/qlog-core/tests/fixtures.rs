//! The fixture files under tests/fixtures (spec §10.1), opened from disk.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;

use qlog_core::trace::{VantagePointFlow, VantagePointType};
use qlog_core::{FileError, Format, LoadedFile, Trace, TraceEntry, WarningKind};

fn fixture(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(rel)
}

fn open(rel: &str) -> LoadedFile {
    qlog_core::open(&fixture(rel), &AtomicU64::new(0)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

fn open_err(rel: &str) -> FileError {
    qlog_core::open(&fixture(rel), &AtomicU64::new(0)).unwrap_err()
}

fn trace(f: &LoadedFile, i: usize) -> &Trace {
    match &f.traces[i] {
        TraceEntry::Trace(t) => t,
        TraceEntry::Error(e) => panic!("trace {i} is a TraceError: {e:?}"),
    }
}

fn names(t: &Trace) -> Vec<&str> {
    (0..t.events.len()).map(|r| t.events.name(r)).collect()
}

fn paths(t: &Trace) -> Vec<Option<u32>> {
    (0..t.events.len()).map(|r| t.events.path_id(r)).collect()
}

fn summary(f: &LoadedFile, t: &Trace, row: usize) -> String {
    qlog_core::detail::summary(t.events.name(row), f.event_bytes(t, row))
}

const CID: &str = "127ecc830d98f9d54a42c4f0842aa87e181a";

// ---- tests/fixtures/draft: the drafts' own examples ----

#[test]
fn every_draft_example_loads_cleanly() {
    let dir = fixture("draft");
    let mut n = 0;
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "qlog" && e != "sqlog") {
            continue;
        }
        let f =
            qlog_core::open(&path, &AtomicU64::new(0)).unwrap_or_else(|e| panic!("{path:?}: {e}"));
        assert!(
            !f.truncated && f.warnings.is_empty(),
            "{path:?}: {:?}",
            f.warnings
        );
        for t in &f.traces {
            if let TraceEntry::Trace(t) = t {
                assert!(
                    !t.truncated && t.warnings.is_empty(),
                    "{path:?}: {:?}",
                    t.warnings
                );
            }
        }
        n += 1;
    }
    assert_eq!(n, 17);
}

/// main-schema-15 §11.4, Figure 42: a hexstring and its length, either or both.
/// The figure names the pair `content_length` and `content`; RawInfo's are
/// `length` and `data`, which the lengths below are derived from.
#[test]
fn main15_truncated_hexstrings_give_their_lengths() {
    use qlog_core::quic::{RawInfo, hex_len};
    let f = open("draft/main15-truncated-hex.qlog");
    let t = trace(&f, 0);
    assert_eq!(t.events.len(), 4);
    let raw: Vec<(RawInfo, Option<String>)> = (0..4)
        .map(|row| {
            let e: serde_json::Value = serde_json::from_slice(f.event_bytes(t, row)).unwrap();
            let d = &e["data"];
            let raw = RawInfo {
                length: d
                    .get("content_length")
                    .map(|v| serde_json::from_value(v.clone()).unwrap()),
                data: d["content"].as_str().map(str::to_owned),
                ..Default::default()
            };
            (raw, d["content"].as_str().map(str::to_owned))
        })
        .collect();
    // Both present (redundant), only the value, only the length, and a
    // value cut to its first three bytes: the length says 5 in all four.
    assert_eq!(
        raw.iter().map(|(r, _)| r.length()).collect::<Vec<_>>(),
        vec![Some(5); 4]
    );
    // The bytes actually present: 5, 5, none, 3.
    assert_eq!(
        raw.iter()
            .map(|(_, c)| c.as_deref().and_then(hex_len))
            .collect::<Vec<_>>(),
        vec![Some(5), Some(5), None, Some(3)]
    );
    // Without a length, the value's own is used (the second object).
    assert_eq!(
        RawInfo {
            data: raw[1].0.data.clone(),
            ..Default::default()
        }
        .length(),
        Some(5)
    );
}

#[test]
fn main15_qlogfile_with_trace_and_trace_error() {
    let f = open("draft/main15-qlogfile.qlog");
    assert_eq!(f.format, Format::Json);
    assert_eq!(
        f.title.as_deref(),
        Some("Name of this particular qlog file (short)")
    );
    let t = trace(&f, 0);
    assert_eq!(names(t), vec!["quic:packet_sent"]);
    assert_eq!(t.events.time_ms, vec![1553986553572.0]);
    assert_eq!(t.groups[t.events.group[0] as usize], CID);
    let vp = t.meta.vantage_point.as_ref().unwrap();
    assert_eq!(
        (vp.name.as_deref(), vp.kind),
        (Some("backend-67"), VantagePointType::Server)
    );
    let TraceEntry::Error(e) = &f.traces[1] else {
        panic!("expected a TraceError")
    };
    assert_eq!(e.error_description, "File could not be found");
}

#[test]
fn main15_qlogfileseq() {
    let f = open("draft/main15-qlogfileseq.sqlog");
    assert_eq!(f.format, Format::JsonSeq);
    let t = trace(&f, 0);
    assert_eq!(names(t), vec!["quic:parameters_set", "quic:packet_sent"]);
    assert_eq!(t.events.time_ms, vec![2.0, 7.0]);
    assert_eq!(t.groups, vec!["".to_string(), CID.into()]);
    assert_eq!(t.meta.event_schemas.len(), 2);
}

#[test]
fn main15_epoch_and_previous_event_times_agree() {
    let epoch = open("draft/main15-time-epoch.qlog");
    let prev = open("draft/main15-time-previous.qlog");
    let expected = vec![
        1553986553572.0,
        1553986553577.0,
        1553986553587.0,
        1553986553597.0,
    ];
    assert_eq!(trace(&epoch, 0).events.time_ms, expected);
    assert_eq!(trace(&prev, 0).events.time_ms, expected);
}

#[test]
fn main15_monotonic_times() {
    let f = open("draft/main15-time-monotonic.qlog");
    let t = trace(&f, 0);
    assert_eq!(t.events.time_ms, vec![0.0, 5.0, 15.0, 25.0]);
    assert_eq!(
        t.meta.reference_time.as_ref().unwrap().clock_type,
        "monotonic"
    );
}

#[test]
fn main15_group_ids() {
    let f = open("draft/main15-group-id.qlog");
    let t = trace(&f, 0);
    assert_eq!(
        t.groups,
        vec!["".to_string(), "qos=premium".into(), CID.into()]
    );
    assert_eq!(t.events.group, vec![1, 2]);
}

#[test]
fn main15_common_fields_both_placements_agree() {
    let rep = open("draft/main15-common-fields-repeated.qlog");
    let ext = open("draft/main15-common-fields-extracted.qlog");
    let (a, b) = (trace(&rep, 0), trace(&ext, 0));
    assert_eq!(a.events.time_ms, vec![2.0, 7.0]);
    assert_eq!(a.events.time_ms, b.events.time_ms);
    assert_eq!(a.groups, b.groups);
    assert_eq!(a.events.group, b.events.group);
    assert_eq!(names(a), vec!["quic:packet_received", "http3:frame_parsed"]);
    assert_eq!(a.meta.reference_time, b.meta.reference_time);
    assert_eq!(
        a.meta.reference_time.as_ref().unwrap().epoch,
        "2019-03-29T22:55:53.572Z"
    );
}

#[test]
fn main15_event_schemas_and_vantage_points() {
    let f = open("draft/main15-event-schemas-vantage-points.qlog");
    let (a, b) = (trace(&f, 0), trace(&f, 1));
    assert_eq!(a.meta.event_schemas.len(), 8);
    assert_eq!(
        a.meta.vantage_point.as_ref().unwrap().kind,
        VantagePointType::Client
    );
    let vp = b.meta.vantage_point.as_ref().unwrap();
    assert_eq!(
        (vp.kind, vp.flow),
        (VantagePointType::Network, Some(VantagePointFlow::Client))
    );
}

#[test]
fn main15_extended_data_summary() {
    let f = open("draft/main15-extended-data.qlog");
    assert_eq!(
        summary(&f, trace(&f, 0), 0),
        "1RTT #123 · 1280 B · stream, padding"
    );
}

#[test]
fn quic14_and_h3_14_examples() {
    let f = open("draft/quic14-frames-parsed.qlog");
    assert_eq!(names(trace(&f, 0)), vec!["quic:frames_parsed"]);
    let f = open("draft/h3-14-headers-frame.qlog");
    assert_eq!(names(trace(&f, 0)), vec!["http3:frame_parsed"]);
}

#[test]
fn mp00_examples_keep_path_ids() {
    let f = open("draft/mp00-path-events.qlog");
    assert_eq!(paths(trace(&f, 0)), vec![Some(1); 3]);
    let f = open("draft/mp00-parameters.qlog");
    assert_eq!(paths(trace(&f, 0)), vec![None, None]);
    let f = open("draft/mp00-path-ack.qlog");
    let t = trace(&f, 0);
    assert_eq!(paths(t), vec![Some(0)]);
    assert_eq!(summary(&f, t, 0), "1RTT #90 · path_ack, path_cids_blocked");
    let f = open("draft/mp00-correlation.qlog");
    assert_eq!(paths(trace(&f, 0)), vec![Some(0), Some(1), Some(0)]);
    assert_eq!(paths(trace(&f, 1)), vec![Some(1)]);
}

/// multipath-00 §6.1: the server's receive matches the client's send of
/// (path 1, 42); the client's loss is its send of (path 0, 42) (spec §6.4).
#[test]
fn mp00_correlation_matches_on_path_and_number() {
    use qlog_core::sequence::{ArrowKind, Diagram, Method, derive_endpoint, suggested_pair};
    use std::sync::Arc;
    let f = open("draft/mp00-correlation.qlog");
    let (c, s) = (trace(&f, 0), trace(&f, 1));
    // Neither trace has a group_id; the types are client and server.
    assert!(suggested_pair(c, 0, s, 0));
    let d = Diagram::merged(
        Arc::new(derive_endpoint(&f, c, 0)),
        Arc::new(derive_endpoint(&f, s, 0)),
    );
    let client: Vec<_> = d.arrows[0]
        .iter()
        .map(|a| (a.t, a.far.map(|m| m.t), a.kind))
        .collect();
    assert_eq!(
        client,
        vec![
            (10.0, None, ArrowKind::Unreceived { lost: true }),
            (11.0, Some(25.0), ArrowKind::Matched),
        ]
    );
    assert!(d.arrows[1].is_empty());
    // One direction, no reference_time: θ is its one bound, 25 − 11 (spec §6.4, step 3).
    let a = d.alignment.unwrap();
    assert_eq!(
        (a.theta_min, a.theta_max, a.theta_epoch),
        (None, Some(14.0), None)
    );
    assert_eq!((a.method, a.theta), (Method::Bound, 14.0));
    assert!(d.warnings.is_empty(), "{:?}", d.warnings);
}

// ---- tests/fixtures/edge: hand-made edge cases ----

#[test]
fn edge_file_errors() {
    assert!(matches!(
        open_err("edge/not-qlog.json"),
        FileError::MissingFileSchema
    ));
    assert!(matches!(
        open_err("edge/old-0.3.qlog"),
        FileError::OldFormat
    ));
    assert!(matches!(
        open_err("edge/old-0.4.sqlog"),
        FileError::OldFormat
    ));
    assert!(matches!(
        open_err("edge/does-not-exist.qlog"),
        FileError::Io(_)
    ));
}

#[test]
fn edge_truncated_files_keep_complete_events() {
    for rel in ["edge/truncated.qlog", "edge/truncated.sqlog"] {
        let f = open(rel);
        assert!(f.truncated, "{rel}");
        let t = trace(&f, 0);
        assert!(t.truncated, "{rel}");
        assert_eq!(
            names(t),
            vec!["quic:packet_sent", "quic:packet_received"],
            "{rel}"
        );
    }
    let f = open("edge/truncated-before-common-fields.qlog");
    let t = trace(&f, 0);
    assert!(t.truncated && t.meta.common_fields.is_none());
    assert_eq!(t.events.time_ms, vec![3.0]);
}

#[test]
fn edge_structure_variants() {
    let f = open("edge/no-traces.qlog");
    assert!(f.traces.is_empty() && f.warnings.is_empty());
    let f = open("edge/traces-before-file-schema.qlog");
    assert_eq!(trace(&f, 0).events.len(), 1);
    assert!(f.warnings.is_empty());
    let f = open("edge/seq-empty-records-crlf.sqlog");
    let t = trace(&f, 0);
    assert_eq!(names(t), vec!["quic:packet_sent", "quic:packet_received"]);
    assert!(!f.truncated && t.warnings.is_empty());
    let f = open("edge/bom-whitespace.qlog");
    assert_eq!(trace(&f, 0).events.len(), 1);
}

#[test]
fn edge_trace_errors_sit_beside_traces() {
    // main-schema-15 §4.3: TraceError entries live in `traces` next to traces.
    let f = open("edge/trace-error.qlog");
    assert_eq!(f.traces.len(), 3);
    let TraceEntry::Error(e) = &f.traces[0] else {
        panic!("entry 0 is not a TraceError")
    };
    assert_eq!(e.error_description, "File could not be found");
    assert_eq!(e.uri.as_deref(), Some("/srv/traces/today/latest.qlog"));
    assert_eq!(
        e.vantage_point.as_ref().map(|v| v.kind),
        Some(VantagePointType::Server)
    );
    let TraceEntry::Error(e) = &f.traces[1] else {
        panic!("entry 1 is not a TraceError")
    };
    assert_eq!(e.error_description, r#"["not","text"]"#);
    assert_eq!(f.warnings.count(WarningKind::MalformedTraceField), 1);
    assert_eq!(trace(&f, 2).events.len(), 1);
}

#[test]
fn edge_unknown_events_and_fields_are_not_warnings() {
    let f = open("edge/unknown-events-fields.qlog");
    let t = trace(&f, 0);
    assert!(
        f.warnings.is_empty() && t.warnings.is_empty(),
        "{:?}",
        t.warnings
    );
    assert_eq!(
        names(t),
        vec![
            "pickle:lilly",
            "quic:packet_sent",
            "no_namespace",
            "quic:packet_sent"
        ]
    );
    assert_eq!(summary(&f, t, 3), "1RTT #2 · future_frame");
}

#[test]
fn edge_time_rules() {
    let f = open("edge/out-of-order.qlog");
    let t = trace(&f, 0);
    assert_eq!(names(t), vec!["quic:b", "quic:d", "quic:a", "quic:c"]);
    assert_eq!(t.warnings.count(WarningKind::NotTimeOrdered), 1);

    let f = open("edge/relative-time.qlog");
    let t = trace(&f, 0);
    assert_eq!(t.events.time_ms, vec![100.0, 105.0, 200.0, 201.0, 300.0]);
    assert_eq!(t.warnings.count(WarningKind::UnknownTimeFormat), 1);

    let f = open("edge/reference-time.qlog");
    let t = trace(&f, 0);
    assert_eq!(t.events.time_ms, vec![2.0, 102.0]);
    // The second event's reference_time differs from common_fields' (§7.5).
    assert_eq!(t.warnings.count(WarningKind::CommonFieldOverride), 1);
    assert_eq!(t.warnings.total(), 1);
    assert_eq!(trace(&f, 1).warnings.count(WarningKind::MonotonicEpoch), 1);
}

#[test]
fn edge_key_order() {
    let f = open("edge/key-order.qlog");
    let t = trace(&f, 0);
    assert!(f.warnings.is_empty());
    // The second event's path_id 0 differs from common_fields' 2.
    assert_eq!(t.warnings.count(WarningKind::CommonFieldOverride), 1);
    assert_eq!(t.warnings.total(), 1);
    assert_eq!(t.events.time_ms, vec![10.0, 15.0]);
    assert_eq!(t.groups, vec!["".to_string(), "conn-1".into()]);
    assert_eq!(paths(t), vec![Some(2), Some(0)]);
    assert_eq!(
        t.meta.vantage_point.as_ref().unwrap().kind,
        VantagePointType::Server
    );
}

#[test]
fn edge_integers_as_strings() {
    let f = open("edge/ijson-strings.qlog");
    let t = trace(&f, 0);
    assert_eq!(paths(t), vec![Some(3), Some(3)]);
    assert_eq!(summary(&f, t, 0), "1RTT #18446744073709551615 · 1252 B");
}

#[test]
fn edge_groups_and_paths() {
    let f = open("edge/groups-paths.qlog");
    let t = trace(&f, 0);
    assert_eq!(
        t.groups,
        vec!["".to_string(), "conn-a".into(), "conn-b".into()]
    );
    assert_eq!(t.events.group, vec![1, 2, 1, 0]);
    assert_eq!(paths(t), vec![None, Some(0), Some(1), None]);
    assert_eq!(paths(trace(&f, 1)), vec![Some(5), Some(0)]);
    assert_eq!(t.warnings.count(WarningKind::CommonFieldOverride), 0);
    // Trace 1: an event's path_id 0 differs from common_fields' 5.
    assert_eq!(
        trace(&f, 1)
            .warnings
            .count(WarningKind::CommonFieldOverride),
        1
    );
}

#[test]
fn edge_vantage_points() {
    let f = open("edge/vantage.qlog");
    assert!(trace(&f, 0).meta.vantage_point.is_none());
    let vp = trace(&f, 1).meta.vantage_point.clone().unwrap();
    assert_eq!(
        (vp.kind, vp.flow),
        (VantagePointType::Network, Some(VantagePointFlow::Unknown))
    );
}

/// Spec §3.5, §10.2: non-UTF-8 paths open exactly.
#[cfg(unix)]
#[test]
fn non_utf8_path_opens() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let dir = std::env::temp_dir().join(format!("qlog-core-nonutf8-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let bytes = std::fs::read(fixture("draft/main15-qlogfile.qlog")).unwrap();
    let path = dir.join(OsStr::from_bytes(b"trace-\xff.qlog"));
    if let Err(e) = std::fs::write(&path, &bytes) {
        std::fs::remove_dir_all(&dir).unwrap();
        // APFS rejects names that are not valid UTF-8 (EILSEQ, errno 92); there
        // is nothing to test there. Anywhere else this is a real failure.
        if cfg!(target_os = "macos") && e.raw_os_error() == Some(92) {
            return;
        }
        panic!("cannot create {}: {e}", path.display());
    }
    let f = qlog_core::open(&path, &AtomicU64::new(0)).unwrap();
    assert_eq!(f.traces.len(), 2);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// spec §6.3 and §10.1 (ACK ranges, uint64 strings, losses, MTU probes) on one
/// hand-made trace.
#[test]
fn edge_congestion_view() {
    let f = open("edge/congestion.qlog");
    let t = trace(&f, 0);
    assert!(t.warnings.is_empty(), "{:?}", t.warnings);
    let d = qlog_core::congestion::derive(&f, t, 0);
    assert!(d.y_is_bytes);
    // The last packet's size comes from raw.data (main-schema-15 §11.4).
    assert_eq!(
        d.sent.pts,
        vec![
            [0.0, 1200.0],
            [1.0, 2200.0],
            [2.0, 3200.0],
            [3.0, 4200.0],
            [12.0, 4204.0]
        ]
    );
    // [[0]] in the Initial space; then [2, 2], ["0"], an inverted range and a
    // huge one in the application data space. #3 was sent after the ack.
    assert_eq!(
        d.acked.pts,
        vec![
            [10.0, 1200.0],
            [11.0, 4200.0],
            [11.0, 2200.0],
            [11.0, 3200.0]
        ]
    );
    assert_eq!(d.acked.rows, vec![6, 7, 7, 7]);
    assert_eq!(d.warnings.count(WarningKind::InvertedAckRange), 1);
    assert_eq!(d.warnings.total(), 1);
    assert!(d.lost.is_empty());
    assert_eq!(d.lost_mtu.pts, vec![[12.0, 4204.0]]);
    assert_eq!(d.unplaced_losses, 1);
    // The view ends at 12, the last packet; the update at 14 and the state
    // change at 14 come after it and are not drawn (spec §6.3).
    assert_eq!(d.cwnd.pts, vec![[5.0, 12000.0], [12.0, 12000.0]]);
    assert_eq!(d.bytes_in_flight.pts, vec![[5.0, 4200.0], [12.0, 4200.0]]);
    assert_eq!(
        d.ssthresh.pts,
        vec![[5.0, u64::MAX as f64], [12.0, u64::MAX as f64]]
    );
    assert_eq!(d.rtt_variance.pts, vec![[5.0, 2.5], [12.0, 2.5]]);
    let states: Vec<(f64, f64, &str)> = d
        .states
        .iter()
        .map(|s| (s.start_ms, s.end_ms, s.state.as_str()))
        .collect();
    assert_eq!(states, vec![(6.0, 12.0, "slow_start")]);
}

/// spec §10.1 "missing raw lengths": one packet has no `raw`, one only a
/// `payload_length`, one an odd-length hexstring; so the data plot counts
/// packets, not bytes, and a warning says so for each of the three.
#[test]
fn edge_missing_raw_lengths_fall_back_to_packet_counts() {
    let f = open("edge/no-raw-length.qlog");
    let t = trace(&f, 0);
    assert!(t.warnings.is_empty(), "{:?}", t.warnings);
    let d = qlog_core::congestion::derive(&f, t, 0);
    // One packet has a length (1000), but not all do: no bytes.
    assert!(!d.y_is_bytes);
    assert_eq!(
        d.sent.pts,
        vec![[0.0, 1.0], [1.0, 2.0], [2.0, 3.0], [3.0, 4.0]]
    );
    assert_eq!(d.acked.pts, vec![[8.0, 1.0], [8.0, 2.0], [8.0, 4.0]]);
    assert_eq!(d.warnings.count(WarningKind::NoRawLength), 3);
    assert_eq!(d.warnings.total(), 3);
}
