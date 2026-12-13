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

/// The congestion view of one picoquic file (spec §6.3). The expected numbers
/// were computed independently from the fixture JSON with a script.
struct Expect {
    rel: &'static str,
    sent: usize,
    sent_last: [f64; 2],
    acked: usize,
    lost: Vec<[f64; 2]>,
    loss_triggers: u64,
    cwnd_updates: usize,
    cwnd_last: f64,
    smoothed_rtt_updates: usize,
    end_ms: f64,
    states: Vec<&'static str>,
}

fn check_congestion(e: &Expect) {
    let f = qlog_core::open(&fixture(e.rel), &AtomicU64::new(0)).unwrap();
    let TraceEntry::Trace(t) = &f.traces[0] else {
        panic!("{}: TraceError", e.rel);
    };
    let d = qlog_core::congestion::derive(&f, t, 0);
    let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
    let rel = e.rel;
    assert!(d.y_is_bytes, "{rel}");
    assert_eq!(d.sent.len(), e.sent, "{rel}");
    let last = d.sent.pts[e.sent - 1];
    assert!(
        close(last[0], e.sent_last[0]) && close(last[1], e.sent_last[1]),
        "{rel}: {last:?}"
    );
    assert_eq!(d.acked.len(), e.acked, "{rel}");
    assert_eq!(d.lost.len(), e.lost.len(), "{rel}");
    for (got, want) in d.lost.pts.iter().zip(&e.lost) {
        assert!(
            close(got[0], want[0]) && close(got[1], want[1]),
            "{rel}: {got:?}"
        );
    }
    assert!(d.lost_mtu.is_empty() && d.unplaced_losses == 0, "{rel}");
    // The multipath client's loss has trigger "repeat", not a quic-events-14 §7.4 value.
    assert_eq!(
        d.warnings.count(WarningKind::LossTrigger),
        e.loss_triggers,
        "{rel}"
    );
    assert_eq!(
        d.warnings.total(),
        e.loss_triggers,
        "{rel}: {:?}",
        d.warnings
    );
    // Step lines: two points per update.
    assert_eq!(d.cwnd.len(), 2 * e.cwnd_updates, "{rel}");
    let cwnd_end = d.cwnd.pts[d.cwnd.len() - 1];
    assert!(
        close(cwnd_end[0], e.end_ms) && close(cwnd_end[1], e.cwnd_last),
        "{rel}"
    );
    assert_eq!(d.smoothed_rtt.len(), 2 * e.smoothed_rtt_updates, "{rel}");
    // picoquic does not log ssthresh or rtt_variance.
    assert!(d.ssthresh.is_empty() && d.rtt_variance.is_empty(), "{rel}");
    assert!(close(d.end_ms, e.end_ms), "{rel}: {}", d.end_ms);
    let states: Vec<&str> = d.states.iter().map(|s| s.state.as_str()).collect();
    assert_eq!(states, e.states, "{rel}");
}

#[test]
fn congestion_view_of_the_picoquic_runs() {
    let expect = [
        Expect {
            rel: "single-path/client.qlog",
            sent: 19,
            sent_last: [8.973, 2697.0],
            acked: 14,
            lost: vec![],
            loss_triggers: 0,
            cwnd_updates: 4,
            cwnd_last: 17911.0,
            smoothed_rtt_updates: 4,
            end_ms: 9.202,
            states: vec![],
        },
        Expect {
            rel: "single-path/server.qlog",
            sent: 151,
            sent_last: [7.56, 207211.0],
            acked: 148,
            lost: vec![],
            loss_triggers: 0,
            cwnd_updates: 16,
            cwnd_last: 222556.0,
            smoothed_rtt_updates: 15,
            end_ms: 40.636,
            states: vec![],
        },
        Expect {
            rel: "multipath/client.qlog",
            sent: 19,
            sent_last: [8.966, 3834.0],
            acked: 14,
            // The 0-RTT packet #0, the third packet sent.
            lost: vec![[0.945, 2416.0]],
            loss_triggers: 1,
            cwnd_updates: 4,
            cwnd_last: 18446.0,
            smoothed_rtt_updates: 4,
            end_ms: 9.221,
            states: vec![],
        },
        Expect {
            rel: "multipath/server.qlog",
            sent: 151,
            sent_last: [7.787, 207550.0],
            acked: 148,
            lost: vec![],
            loss_triggers: 0,
            cwnd_updates: 16,
            cwnd_last: 222895.0,
            smoothed_rtt_updates: 15,
            end_ms: 40.861,
            states: vec!["65539", "66307"],
        },
    ];
    for e in &expect {
        check_congestion(e);
    }
}
