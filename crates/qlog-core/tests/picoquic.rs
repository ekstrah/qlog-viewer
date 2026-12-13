//! Fixtures from a real implementation: picoquicdemo client/server runs on
//! localhost (spec §10.1). tests/fixtures/picoquic/README.md says how they were
//! made.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;

use qlog_core::trace::VantagePointType;
use qlog_core::{Format, Trace, TraceEntry, WarningKind};

fn fixture(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/picoquic")
        .join(rel)
}

/// Whether any event of the trace, in any group, has a `path_id`.
fn has_path_ids(t: &Trace) -> bool {
    (0..t.events.len()).any(|r| t.events.path_id(r).is_some())
}

/// Opens one picoquic file and checks what every picoquic qlog must give us.
/// `unordered` is set for the server files, which log a few events out of time
/// order (see README.md).
fn check(rel: &str, side: VantagePointType, unordered: bool) -> Trace {
    let f =
        qlog_core::open(&fixture(rel), &AtomicU64::new(0)).unwrap_or_else(|e| panic!("{rel}: {e}"));
    assert_eq!(f.format, Format::Json, "{rel}");
    assert!(!f.truncated, "{rel}: truncated");
    assert!(f.warnings.is_empty(), "{rel}: {:?}", f.warnings);
    assert_eq!(f.traces.len(), 1, "{rel}");
    let TraceEntry::Trace(t) = f.traces.into_iter().next().unwrap() else {
        panic!("{rel}: TraceError");
    };
    if unordered {
        // main-schema-15 §7.1: events SHOULD be in time order; picoquic's
        // server logs a few events late (see the README).
        assert_eq!(t.warnings.count(WarningKind::NotTimeOrdered), 1, "{rel}");
        assert_eq!(t.warnings.total(), 1, "{rel}: {:?}", t.warnings);
    } else {
        assert!(t.warnings.is_empty(), "{rel}: {:?}", t.warnings);
    }
    assert_eq!(
        t.meta.vantage_point.as_ref().map(|v| v.kind),
        Some(side),
        "{rel}"
    );
    for name in ["quic:packet_sent", "quic:packet_received"] {
        assert!(
            (0..t.events.len()).any(|r| t.events.name(r) == name),
            "{rel}: no {name}"
        );
    }
    t
}

#[test]
fn single_path_pair_loads_cleanly() {
    for (rel, side, unordered) in [
        ("single-path/client.qlog", VantagePointType::Client, false),
        ("single-path/server.qlog", VantagePointType::Server, true),
    ] {
        let t = check(rel, side, unordered);
        // picoquic writes path_id only when multipath is negotiated.
        assert!(!has_path_ids(&t), "{rel}");
    }
}

#[test]
fn multipath_pair_loads_cleanly_with_path_ids() {
    for (rel, side, unordered) in [
        ("multipath/client.qlog", VantagePointType::Client, false),
        ("multipath/server.qlog", VantagePointType::Server, true),
    ] {
        let t = check(rel, side, unordered);
        assert!(has_path_ids(&t), "{rel}");
    }
}
