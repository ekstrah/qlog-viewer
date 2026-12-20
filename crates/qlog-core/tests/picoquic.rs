//! Fixtures from a real implementation: picoquicdemo client/server runs on
//! localhost (spec §10.1). tests/fixtures/picoquic/README.md says how they were
//! made.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;

use qlog_core::trace::VantagePointType;
use qlog_core::wire::Direction;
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
            end_ms: 9.16,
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
            end_ms: 7.56,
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
            end_ms: 9.174,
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
            end_ms: 7.787,
            states: vec!["65539", "66307"],
        },
    ];
    for e in &expect {
        check_congestion(e);
    }
}

/// The sequence diagram of one picoquic client/server pair (spec §6.4). The
/// expected numbers were computed independently from the fixture JSON with a
/// script.
struct SeqExpect {
    dir: &'static str,
    /// (sent, received, dropped, ticks) of the client and the server.
    client: (usize, usize, usize, usize),
    server: (usize, usize, usize, usize),
    /// matched, unreceived, of those lost: client → server, server → client.
    c2s: (u64, u64, u64),
    s2c: (u64, u64, u64),
    theta_min: f64,
    theta_max: f64,
    theta_epoch: f64,
    /// The trigger of the server's one `packet_dropped`, which
    /// quic-events-14 §5.7 does not define.
    drop_trigger: &'static str,
}

fn check_sequence(e: &SeqExpect) {
    use qlog_core::sequence::{Diagram, Method, derive_endpoint, suggested_pair};
    use std::sync::Arc;
    let open = |side: &str| {
        let rel = format!("{}/{side}.qlog", e.dir);
        qlog_core::open(&fixture(&rel), &AtomicU64::new(0)).unwrap()
    };
    let (cf, sf) = (open("client"), open("server"));
    let (TraceEntry::Trace(ct), TraceEntry::Trace(st)) = (&cf.traces[0], &sf.traces[0]) else {
        panic!("{}: TraceError", e.dir);
    };
    let dir = e.dir;
    // picoquic logs no group_id: both traces are in the default group.
    assert_eq!((ct.groups.len(), st.groups.len()), (1, 1), "{dir}");
    assert!(suggested_pair(ct, 0, st, 0), "{dir}");
    let (c, s) = (derive_endpoint(&cf, ct, 0), derive_endpoint(&sf, st, 0));
    let counts = |p: &qlog_core::sequence::Endpoint| {
        (
            p.sent.len(),
            p.received.len(),
            p.dropped.len(),
            p.ticks.len(),
        )
    };
    assert_eq!(counts(&c), e.client, "{dir}");
    assert_eq!(counts(&s), e.server, "{dir}");
    assert!(c.warnings.is_empty(), "{dir}: {:?}", c.warnings);
    // The server's packet_dropped has a trigger quic-events-14 §5.7 does not
    // define.
    let mark = s.dropped[0];
    let trigger = qlog_core::sequence::trigger(sf.event_bytes(st, mark.row as usize));
    assert_eq!(trigger.as_deref(), Some(e.drop_trigger), "{dir}");
    assert_eq!(s.warnings.count(WarningKind::DropTrigger), 1, "{dir}");
    assert_eq!(s.warnings.total(), 1, "{dir}: {:?}", s.warnings);
    let d = Diagram::merged(Arc::new(c), Arc::new(s));
    let got = |i: usize| (d.stats[i].matched, d.stats[i].unreceived, d.stats[i].lost);
    assert_eq!((got(0), got(1)), (e.c2s, e.s2c), "{dir}");
    for st in d.stats {
        assert_eq!((st.duplicates, st.unsent, st.unkeyed), (0, 0, 0), "{dir}");
    }
    assert!(d.warnings.is_empty(), "{dir}: {:?}", d.warnings);
    let a = d.alignment.unwrap();
    let close = |x: Option<f64>, want: f64| x.is_some_and(|x| (x - want).abs() < 1e-9);
    assert!(close(a.theta_min, e.theta_min), "{dir}: {a:?}");
    assert!(close(a.theta_max, e.theta_max), "{dir}: {a:?}");
    assert!(close(a.theta_epoch, e.theta_epoch), "{dir}: {a:?}");
    // Both clocks are "system" with dates, and θ_epoch lies in the range:
    // step 1 of spec §6.4.
    assert_eq!(a.method, Method::Epoch, "{dir}");
    assert_eq!(Some(a.theta), a.theta_epoch, "{dir}");
    // Forward in time: every matched arrow ends no earlier than it starts.
    for (lane, arrows) in d.arrows.iter().enumerate() {
        for x in arrows {
            if let Some(far) = x.far {
                let from = d.display(lane, x.t, a.theta);
                let to = d.display(1 - lane, far.t, a.theta);
                assert!(to >= from, "{dir}: row {} at {from} ends at {to}", x.row);
            }
        }
    }
}

#[test]
fn sequence_diagram_of_the_picoquic_pairs() {
    for e in [
        SeqExpect {
            dir: "single-path",
            client: (19, 151, 0, 207),
            server: (151, 19, 1, 347),
            c2s: (19, 0, 0),
            s2c: (151, 0, 0),
            theta_min: -5.542,
            theta_max: -5.452,
            theta_epoch: -5.505,
            drop_trigger: "padding_packet",
        },
        SeqExpect {
            dir: "multipath",
            client: (19, 151, 0, 206),
            server: (151, 18, 1, 349),
            // The 0-RTT packet #0 on path 0 was never received, and the
            // client declared it lost.
            c2s: (18, 1, 1),
            s2c: (151, 0, 0),
            theta_min: -5.778,
            theta_max: -5.687,
            theta_epoch: -5.74,
            drop_trigger: "aead not ready",
        },
    ] {
        check_sequence(&e);
    }
}

/// The Streams and Packets views of one direction of one picoquic file
/// (spec §6.5, §6.6). The expected numbers were computed independently from
/// the fixture JSON with a script.
struct WireExpect {
    rel: &'static str,
    direction: Direction,
    packets: usize,
    /// The bytes of every packet: the Packets view's extent.
    total: u64,
    /// Long-header packets whose lengths leave a packet number outside 1..=4
    /// bytes (see README.md).
    packet_number_size: u64,
    /// Bars of the frames row: sized frames, then the unaccounted bytes and
    /// their bars.
    frame_bars: usize,
    unaccounted: u64,
    unaccounted_bars: usize,
    /// Per stream, in the order of its first frame: (id, frames, bytes,
    /// retransmitted bytes).
    streams: Vec<(u64, u64, u64, u64)>,
}

fn check_wire(e: &WireExpect) {
    use qlog_core::packetization::{FrameKind, packetize};
    use qlog_core::streams::multiplex;
    use qlog_core::wire::{FrameType, derive};
    let rel = e.rel;
    let f = qlog_core::open(&fixture(rel), &AtomicU64::new(0)).unwrap();
    let TraceEntry::Trace(t) = &f.traces[0] else {
        panic!("{rel}: TraceError");
    };
    let w = derive(&f, t, 0, e.direction);
    assert_eq!(w.packets.len(), e.packets, "{rel}");
    // picoquic gives every packet raw.length, and no packet a split: its
    // long-header lengths fail the packet number rule, and its 1-RTT packets
    // log no payload_length.
    assert!(
        w.packets
            .iter()
            .all(|p| p.length.is_some() && p.split.is_none())
    );
    assert_eq!(
        w.warnings.count(WarningKind::PacketNumberSize),
        e.packet_number_size,
        "{rel}"
    );
    assert_eq!(
        w.warnings.total(),
        e.packet_number_size,
        "{rel}: {:?}",
        w.warnings
    );
    // PADDING is logged without raw (loglib/qlog_frames.c), so it has no size.
    for x in w
        .frames
        .iter()
        .filter(|x| x.frame_type == FrameType::Padding)
    {
        assert_eq!(x.size, None, "{rel}");
    }
    // picoquic logs no http3 events, though its streams carry HTTP/3.
    assert!(!w.has_h3 && w.h3.is_empty(), "{rel}");

    // Every STREAM frame has raw.length: the strip is in bytes.
    let m = multiplex(&w, &t.events);
    assert!(
        !m.by_index && m.warnings.is_empty(),
        "{rel}: {:?}",
        m.warnings
    );
    let rows: Vec<(u64, u64, u64, u64)> = m
        .rows
        .iter()
        .map(|r| (r.stream_id, r.frames, r.bytes, r.retransmitted))
        .collect();
    assert_eq!(rows, e.streams, "{rel}");
    let bytes: u64 = e.streams.iter().map(|s| s.2).sum();
    assert_eq!(m.total, bytes as f64, "{rel}");
    let retransmissions = m.items.iter().filter(|i| i.retransmission).count();
    let retransmitted_frames = e.streams.iter().filter(|s| s.3 > 0).count();
    assert_eq!(retransmissions, retransmitted_frames, "{rel}");

    let p = packetize(&w, &t.events);
    assert_eq!(p.packets.len(), e.packets, "{rel}");
    assert_eq!(p.total, e.total as f64, "{rel}");
    let unaccounted: Vec<u64> = p
        .frames
        .iter()
        .filter(|b| b.kind == FrameKind::Unaccounted)
        .map(|b| b.width)
        .collect();
    assert_eq!(p.frames.len() - unaccounted.len(), e.frame_bars, "{rel}");
    assert_eq!(unaccounted.len(), e.unaccounted_bars, "{rel}");
    assert_eq!(unaccounted.iter().sum::<u64>(), e.unaccounted, "{rel}");
    let drawn: u64 = p.frames.iter().map(|b| b.width).sum();
    assert_eq!(
        drawn, e.total,
        "{rel}: every byte of a packet is in one bar"
    );
    assert!(
        p.warnings.is_empty() && !p.has_h3,
        "{rel}: {:?}",
        p.warnings
    );
}

#[test]
fn streams_and_packets_of_the_picoquic_runs() {
    use qlog_core::wire::Direction::{Received, Sent};
    // Streams 2, 6, 10 (client) and 3, 7, 11 (server) are the HTTP/3
    // control and QPACK streams: 40, 1 and 1 bytes. Stream 0 carries the
    // request and the response to `0:/200000`.
    let client_streams = vec![(2, 1, 40, 0), (6, 1, 1, 0), (10, 1, 1, 0), (0, 1, 39, 0)];
    let server_streams = vec![
        (3, 1, 40, 0),
        (7, 1, 1, 0),
        (11, 1, 1, 0),
        (0, 145, 200025, 0),
    ];
    let expect = [
        WireExpect {
            rel: "single-path/client.qlog",
            direction: Sent,
            packets: 19,
            total: 2697,
            packet_number_size: 3,
            frame_bars: 7,
            unaccounted: 1027,
            unaccounted_bars: 19,
            streams: client_streams.clone(),
        },
        WireExpect {
            rel: "single-path/client.qlog",
            direction: Received,
            packets: 151,
            total: 209627,
            packet_number_size: 4,
            frame_bars: 153,
            unaccounted: 6986,
            unaccounted_bars: 151,
            streams: server_streams.clone(),
        },
        WireExpect {
            rel: "single-path/server.qlog",
            direction: Sent,
            packets: 151,
            total: 207211,
            packet_number_size: 4,
            frame_bars: 153,
            unaccounted: 4570,
            unaccounted_bars: 151,
            streams: server_streams.clone(),
        },
        WireExpect {
            rel: "single-path/server.qlog",
            direction: Received,
            packets: 19,
            total: 3001,
            packet_number_size: 3,
            frame_bars: 7,
            unaccounted: 1331,
            unaccounted_bars: 19,
            streams: client_streams.clone(),
        },
        // The client sent its four STREAM frames in 0-RTT #0 and again in
        // 1-RTT #1: the second copies are retransmissions.
        WireExpect {
            rel: "multipath/client.qlog",
            direction: Sent,
            packets: 19,
            total: 3834,
            packet_number_size: 4,
            frame_bars: 11,
            unaccounted: 2032,
            unaccounted_bars: 19,
            streams: vec![(2, 2, 80, 40), (6, 2, 2, 1), (10, 2, 2, 1), (0, 2, 78, 39)],
        },
        WireExpect {
            rel: "multipath/client.qlog",
            direction: Received,
            packets: 151,
            total: 209966,
            packet_number_size: 4,
            frame_bars: 153,
            unaccounted: 7322,
            unaccounted_bars: 151,
            streams: server_streams.clone(),
        },
        WireExpect {
            rel: "multipath/server.qlog",
            direction: Sent,
            packets: 151,
            total: 207550,
            packet_number_size: 4,
            frame_bars: 153,
            unaccounted: 4906,
            unaccounted_bars: 151,
            streams: server_streams,
        },
        // The server never received the 0-RTT packet.
        WireExpect {
            rel: "multipath/server.qlog",
            direction: Received,
            packets: 18,
            total: 3480,
            packet_number_size: 3,
            frame_bars: 7,
            unaccounted: 1759,
            unaccounted_bars: 18,
            streams: client_streams,
        },
    ];
    for e in &expect {
        check_wire(e);
    }
}
