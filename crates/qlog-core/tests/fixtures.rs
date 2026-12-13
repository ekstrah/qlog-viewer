//! The fixture files under tests/fixtures (spec §10.1), opened from disk.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;

use qlog_core::trace::{VantagePointFlow, VantagePointType};
use qlog_core::{Format, LoadedFile, Trace, TraceEntry};

fn fixture(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(rel)
}

fn open(rel: &str) -> LoadedFile {
    qlog_core::open(&fixture(rel), &AtomicU64::new(0)).unwrap_or_else(|e| panic!("{rel}: {e}"))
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
    assert_eq!(n, 16);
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
