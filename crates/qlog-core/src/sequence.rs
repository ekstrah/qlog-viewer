//! Sequence diagram data (spec §6.4): the client and server lanes, packets
//! matched across two traces, and the clock alignment between them.

use serde::Deserialize;

use crate::LoadedFile;
use crate::congestion::{Decoded, Header, Parsed, each};
use crate::filter;
use crate::head::ReferenceTime;
use crate::index::DEFAULT_GROUP;
use crate::quic::{PacketNumberSpace, present};
use crate::trace::{Trace, VantagePoint, VantagePointFlow, VantagePointType};
use crate::warnings::{WarningKind, Warnings};

/// A lane of the diagram: the client on the left, the server on the right
/// (spec §6.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Side {
    Client,
    Server,
}

impl Side {
    /// The lane's index, left to right: 0 for the client, 1 for the server.
    pub fn lane(self) -> usize {
        match self {
            Side::Client => 0,
            Side::Server => 1,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Side::Client => "client",
            Side::Server => "server",
        }
    }
}

/// The lane a trace belongs on, from its vantage point (main-schema-15 §6,
/// Figure 12). A `network` trace follows its `flow`: with flow `client` a
/// "packet sent" goes towards the server, so it sits on the client lane.
/// `None` when the user has to pick (spec §6.4): no `vantage_point` (it is
/// optional), type `unknown` or a value the draft does not define, or type
/// `network` with `flow` absent, `unknown` or undefined.
pub fn side_of(vp: Option<&VantagePoint>) -> Option<Side> {
    let vp = vp?;
    match (vp.kind, vp.flow) {
        (VantagePointType::Client, _) => Some(Side::Client),
        (VantagePointType::Server, _) => Some(Side::Server),
        (VantagePointType::Network, Some(VantagePointFlow::Client)) => Some(Side::Client),
        (VantagePointType::Network, Some(VantagePointFlow::Server)) => Some(Side::Server),
        _ => None,
    }
}

/// Whether the viewer suggests merging group `ga` of trace `a` with group
/// `gb` of trace `b` (spec §6.4): equal `group_id` and opposite vantage point
/// types, one `client` and one `server`. Two default groups (events without
/// a `group_id`) count as equal; a default group never equals a named one,
/// and an explicit empty `group_id` is a name (main-schema-15 §7.3).
pub fn suggested_pair(a: &Trace, ga: u32, b: &Trace, gb: u32) -> bool {
    let same_group = match (ga == DEFAULT_GROUP, gb == DEFAULT_GROUP) {
        (true, true) => true,
        (false, false) => {
            let name = |t: &Trace, g: u32| t.groups.get(g as usize).cloned();
            matches!((name(a, ga), name(b, gb)), (Some(x), Some(y)) if x == y)
        }
        _ => false,
    };
    let kind = |t: &Trace| t.meta.vantage_point.as_ref().map(|v| v.kind);
    let opposite = matches!(
        (kind(a), kind(b)),
        (
            Some(VantagePointType::Client),
            Some(VantagePointType::Server)
        ) | (
            Some(VantagePointType::Server),
            Some(VantagePointType::Client)
        )
    );
    same_group && opposite
}

/// A packet's matching key without its direction (spec §6.4): packet number
/// space, `path_id` or absent, `packet_number`. An absent `path_id` is its own
/// value, never path 0 (multipath-00 §6); with it, 1-RTT packets match on
/// (`path_id`, `packet_number`) as multipath-00 §6.1 requires.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PacketKey {
    pub space: PacketNumberSpace,
    pub path_id: Option<u32>,
    pub number: u64,
}

impl PacketKey {
    /// The key of the packet a PacketHeader (quic-events-14 §8.8) describes,
    /// carried on `path_id`. None for packet types without a packet number
    /// space (§8.6, §8.7) and for headers without `packet_number`.
    fn of(h: &Header, path_id: Option<u32>) -> Option<PacketKey> {
        Some(PacketKey {
            space: PacketNumberSpace::of_packet_type(&h.packet_type)?,
            path_id,
            number: h.packet_number?.0,
        })
    }
}

/// One `quic:packet_sent` or `quic:packet_received` of an endpoint.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Packet {
    /// Resolved time in ms (spec §5.6), on the trace's own clock.
    pub t: f64,
    /// The event's index row in its trace.
    pub row: u32,
    /// None when the packet cannot be matched (see [`PacketKey::of`]).
    pub key: Option<PacketKey>,
}

/// An event drawn at its time on its lane: a tick or a marker.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mark {
    /// Resolved time in ms (spec §5.6), on the trace's own clock.
    pub t: f64,
    pub row: u32,
}

/// What one (trace, group) puts on its lane (spec §6.4). Every list is in
/// time order.
#[derive(Debug, Default)]
pub struct Endpoint {
    /// The resolved time of the group's first event.
    pub start: f64,
    /// The resolved time of the group's last `packet_sent`,
    /// `packet_received`, `packet_dropped` or `packet_buffered`, or of its
    /// last event if it has none of these.
    pub end: f64,
    pub sent: Vec<Packet>,
    pub received: Vec<Packet>,
    /// The keys of the packets this endpoint declared lost (quic-events-14
    /// §7.4), sorted, each once.
    pub lost: Vec<PacketKey>,
    /// `quic:packet_dropped` (quic-events-14 §5.7).
    pub dropped: Vec<Mark>,
    /// `quic:packet_buffered` (quic-events-14 §5.8).
    pub buffered: Vec<Mark>,
    /// Every other event of the group, `packet_lost` included: ticks on the
    /// lane (spec §6.4).
    pub ticks: Vec<Mark>,
    /// The name of each tick, as an index into `names`.
    pub tick_names: Vec<u16>,
    /// The trace's event names (`EventIndex::names`).
    pub names: Vec<String>,
    /// The trace's reference time (spec §5.5), for θ_epoch.
    pub reference_time: Option<ReferenceTime>,
    /// Warnings found while deriving (spec §9.2). Their offsets are in this
    /// endpoint's file.
    pub warnings: Warnings,
}

/// The event names the sequence diagram reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Sent,
    Received,
    Lost,
    Dropped,
    Buffered,
}

fn kind_of(name: &str) -> Option<Kind> {
    match name {
        "quic:packet_sent" => Some(Kind::Sent),
        "quic:packet_received" => Some(Kind::Received),
        "quic:packet_lost" => Some(Kind::Lost),
        "quic:packet_dropped" => Some(Kind::Dropped),
        "quic:packet_buffered" => Some(Kind::Buffered),
        _ => None,
    }
}

/// QUICPacketSent, QUICPacketReceived (quic-events-14 §5.5, Figure 14;
/// §5.6, Figure 15) and QUICPacketLost (§7.4, Figure 38): only the header.
/// It is required in the first two; a missing one is warned.
#[derive(Deserialize)]
struct WithHeader {
    #[serde(default, deserialize_with = "present")]
    header: Option<Header>,
}

impl Decoded for WithHeader {}

/// QUICPacketDropped (quic-events-14 §5.7, Figure 16) and QUICPacketBuffered
/// (§5.8, Figure 17): only the trigger, which must be one the draft lists.
#[derive(Deserialize)]
struct WithTrigger {
    #[serde(default, deserialize_with = "present")]
    trigger: Option<String>,
}

impl Decoded for WithTrigger {}

/// The packet_dropped triggers of quic-events-14 §5.7, Figure 16.
const DROP_TRIGGERS: [&str; 9] = [
    "internal_error",
    "rejected",
    "unsupported",
    "invalid",
    "duplicate",
    "connection_unknown",
    "decryption_failure",
    "keys_unavailable",
    "general",
];

/// The packet_buffered triggers of quic-events-14 §5.8, Figure 17.
const BUFFER_TRIGGERS: [&str; 2] = ["backpressure", "keys_unavailable"];

/// Derives what group `group` of `trace` puts on its lane. Events are parsed
/// in parallel, a chunk at a time (spec §5.8).
pub fn derive_endpoint(file: &LoadedFile, trace: &Trace, group: u32) -> Endpoint {
    let ix = &trace.events;
    let start = filter::group_start(ix, Some(group)).unwrap_or(0.0);
    let kinds: Vec<Option<Kind>> = ix.names.iter().map(|n| kind_of(n)).collect();
    let mut rows: [Vec<u32>; 5] = Default::default();
    let mut e = Endpoint {
        start,
        names: ix.names.clone(),
        reference_time: trace.meta.reference_time.clone(),
        ..Default::default()
    };
    let (mut last, mut last_packet) = (None, None);
    for row in 0..ix.len() {
        if ix.group[row] != group {
            continue;
        }
        let t = ix.time_ms[row];
        // Two finite times far apart (-1e308, 1e308) differ by infinity; such
        // an event cannot be placed on the time axis.
        if !(t - start).is_finite() {
            e.warnings
                .add(WarningKind::RelativeTimeOverflow, Some(ix.offset[row]));
            continue;
        }
        last = Some(t);
        let kind = kinds.get(ix.name[row] as usize).copied().flatten();
        if let Some(k) = kind {
            rows[k as usize].push(row as u32);
            if k != Kind::Lost {
                last_packet = Some(t);
            }
        }
        if matches!(kind, None | Some(Kind::Lost)) {
            e.ticks.push(Mark { t, row: row as u32 });
            e.tick_names.push(ix.name[row]);
        }
    }
    e.end = last_packet.or(last).unwrap_or(start);
    let w = &mut e.warnings;
    let offset_of = |row: u32| Some(ix.offset[row as usize]);
    let mark = |row: u32| Mark {
        t: ix.time_ms[row as usize],
        row,
    };

    for (kind, out) in [(Kind::Sent, &mut e.sent), (Kind::Received, &mut e.received)] {
        each::<WithHeader>(file, trace, &rows[kind as usize], false, |row, p| match p {
            Parsed::Ok(WithHeader { header: Some(h) }) => out.push(Packet {
                t: ix.time_ms[row as usize],
                row,
                key: PacketKey::of(&h, ix.path_id(row as usize)),
            }),
            Parsed::Ok(WithHeader { header: None }) => {
                w.add(WarningKind::PacketHeaderMissing, offset_of(row));
            }
            Parsed::NoData => {}
            Parsed::Malformed => w.add(WarningKind::MalformedEventData, offset_of(row)),
        });
    }
    // multipath-00 §6: a packet_lost's path_id is the path that carried the
    // lost packet, so it keys like that packet's packet_sent.
    let lost = &rows[Kind::Lost as usize];
    each::<WithHeader>(file, trace, lost, false, |row, p| match p {
        Parsed::Ok(WithHeader { header }) => {
            if let Some(key) = header.and_then(|h| PacketKey::of(&h, ix.path_id(row as usize))) {
                e.lost.push(key);
            }
        }
        Parsed::NoData => {}
        Parsed::Malformed => w.add(WarningKind::MalformedEventData, offset_of(row)),
    });
    e.lost.sort_unstable();
    e.lost.dedup();
    for (kind, out, allowed, warning) in [
        (
            Kind::Dropped,
            &mut e.dropped,
            &DROP_TRIGGERS[..],
            WarningKind::DropTrigger,
        ),
        (
            Kind::Buffered,
            &mut e.buffered,
            &BUFFER_TRIGGERS[..],
            WarningKind::BufferTrigger,
        ),
    ] {
        each::<WithTrigger>(file, trace, &rows[kind as usize], false, |row, p| match p {
            Parsed::Ok(d) => {
                if d.trigger.as_deref().is_some_and(|t| !allowed.contains(&t)) {
                    w.add(warning, offset_of(row));
                }
                out.push(mark(row));
            }
            Parsed::NoData => {}
            Parsed::Malformed => w.add(WarningKind::MalformedEventData, offset_of(row)),
        });
    }
    e
}

/// How θ was chosen (spec §6.4, "Choosing θ", steps 1 to 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// Step 1: θ_epoch, which lies in [θ_min, θ_max].
    Epoch,
    /// Step 2: the midpoint of [θ_min, θ_max].
    Midpoint,
    /// Step 3: only one direction has matches; θ_epoch.
    EpochOneDirection,
    /// Step 3: only one direction has matches and there is no θ_epoch; the
    /// one bound there is.
    Bound,
    /// Step 4: no matches; θ_epoch.
    EpochNoMatches,
    /// Step 4: no matches and no θ_epoch; 0.
    NoMatches,
    /// Step 5: θ_min > θ_max (clock drift); the midpoint.
    Drift,
}

impl Method {
    /// What the view shows next to θ.
    pub fn describe(self) -> &'static str {
        match self {
            Method::Epoch => "reference_time epochs, inside the range the matched packets allow",
            Method::Midpoint => "midpoint of the range the matched packets allow",
            Method::EpochOneDirection => {
                "reference_time epochs; packets matched in one direction only"
            }
            Method::Bound => "the one bound the matched packets give (one direction only)",
            Method::EpochNoMatches => "reference_time epochs; no packets matched",
            Method::NoMatches => "none: no packets matched and no epochs, so 0",
            Method::Drift => "midpoint of an empty range: the clocks drift",
        }
    }
}

/// The clock alignment of a merged pair (spec §6.4). θ converts server time
/// to client time: `t_client = t_server − θ`. All values are in ms, on the
/// resolved times of spec §5.6 (each trace's own reference time), never the
/// display times.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Alignment {
    pub theta: f64,
    /// The largest `send_server − recv_client` over server→client matches.
    pub theta_min: Option<f64>,
    /// The smallest `recv_server − send_client` over client→server matches.
    pub theta_max: Option<f64>,
    /// `epoch_client − epoch_server`, when both are system clocks with
    /// RFC 3339 epochs.
    pub theta_epoch: Option<f64>,
    pub method: Method,
}

/// `epoch_client − epoch_server` in ms (spec §6.4, step 1), when both
/// reference times have `clock_type` `"system"` and an RFC 3339 epoch
/// (main-schema-15 §7.1, Figure 16).
pub fn theta_epoch(client: Option<&ReferenceTime>, server: Option<&ReferenceTime>) -> Option<f64> {
    let c = client?.system_epoch_ns()?;
    let s = server?.system_epoch_ns()?;
    Some((c - s) as f64 / 1e6)
}

/// Chooses θ (spec §6.4). `c2s` holds (client send, server receive) of
/// each matched client→server packet, `s2c` (server send, client receive) of
/// each matched server→client packet. Each client→server match gives
/// θ ≤ `recv_server − send_client`, each server→client match gives
/// θ ≥ `send_server − recv_client`. A pair whose difference overflows is left
/// out, with a warning.
pub fn align(
    c2s: &[(f64, f64)],
    s2c: &[(f64, f64)],
    theta_epoch: Option<f64>,
    warnings: &mut Warnings,
) -> Alignment {
    let mut bound =
        |pairs: &[(f64, f64)], diff: fn(f64, f64) -> f64, tighter: fn(f64, f64) -> f64| {
            let mut out: Option<f64> = None;
            for &(send, recv) in pairs {
                let d = diff(send, recv);
                if d.is_finite() {
                    out = Some(out.map_or(d, |o| tighter(o, d)));
                } else {
                    warnings.add(WarningKind::ClockPairOverflow, None);
                }
            }
            out
        };
    let theta_max = bound(c2s, |send, recv| recv - send, f64::min);
    let theta_min = bound(s2c, |send, recv| send - recv, f64::max);
    // Halves first: the sum of two large finite bounds can overflow.
    let mid = |lo: f64, hi: f64| lo / 2.0 + hi / 2.0;
    let (theta, method) = match (theta_min, theta_max, theta_epoch) {
        (Some(lo), Some(hi), _) if lo > hi => {
            warnings.add(WarningKind::ClockDrift, None);
            (mid(lo, hi), Method::Drift)
        }
        (Some(lo), Some(hi), Some(e)) if lo <= e && e <= hi => (e, Method::Epoch),
        (Some(lo), Some(hi), _) => (mid(lo, hi), Method::Midpoint),
        (Some(_), None, Some(e)) | (None, Some(_), Some(e)) => (e, Method::EpochOneDirection),
        (Some(b), None, None) | (None, Some(b), None) => (b, Method::Bound),
        (None, None, Some(e)) => {
            warnings.add(WarningKind::ClockNoMatches, None);
            (e, Method::EpochNoMatches)
        }
        (None, None, None) => {
            warnings.add(WarningKind::ClockNoMatches, None);
            (0.0, Method::NoMatches)
        }
    };
    Alignment {
        theta,
        theta_min,
        theta_max,
        theta_epoch,
        method,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LoadedFile, TraceEntry, load_bytes};

    const HEADER: &str = r#""file_schema": "urn:ietf:params:qlog:file:contained", "serialization_format": "application/qlog+json""#;

    /// A file with one trace per entry of `traces`: (vantage_point JSON or
    /// "", group_id of its one event: None writes no key, Some("") an explicit
    /// empty one).
    fn file(traces: &[(&str, Option<&str>)]) -> LoadedFile {
        let traces: Vec<String> = traces
            .iter()
            .map(|(vp, group)| {
                let vp = if vp.is_empty() {
                    String::new()
                } else {
                    format!(r#""vantage_point": {vp}, "#)
                };
                let group = match group {
                    None => String::new(),
                    Some(g) => format!(r#""group_id": "{g}", "#),
                };
                format!(
                    r#"{{{vp}"event_schemas": ["urn:ietf:params:qlog:events:quic"], "events": [{{"time": 1, {group}"name": "quic:a", "data": {{}}}}]}}"#
                )
            })
            .collect();
        let s = format!(r#"{{{HEADER}, "traces": [{}]}}"#, traces.join(","));
        load_bytes(s.into_bytes()).unwrap()
    }

    fn trace(f: &LoadedFile, i: usize) -> &Trace {
        match &f.traces[i] {
            TraceEntry::Trace(t) => t,
            TraceEntry::Error(_) => panic!("TraceError"),
        }
    }

    fn vp(json: &str) -> VantagePoint {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn sides_come_from_the_vantage_point_type_and_flow() {
        // main-schema-15 §6, Figure 12.
        let side = |json: &str| side_of(Some(&vp(json)));
        assert_eq!(side(r#"{"type": "client"}"#), Some(Side::Client));
        assert_eq!(side(r#"{"type": "server"}"#), Some(Side::Server));
        // flow is only needed for network traces.
        assert_eq!(
            side(r#"{"type": "server", "flow": "client"}"#),
            Some(Side::Server)
        );
        assert_eq!(
            side(r#"{"type": "network", "flow": "client"}"#),
            Some(Side::Client)
        );
        assert_eq!(
            side(r#"{"type": "network", "flow": "server"}"#),
            Some(Side::Server)
        );
        // The user picks the side for these (spec §6.4).
        assert_eq!(side(r#"{"type": "network"}"#), None);
        assert_eq!(side(r#"{"type": "network", "flow": "unknown"}"#), None);
        assert_eq!(side(r#"{"type": "network", "flow": "sideways"}"#), None);
        assert_eq!(side(r#"{"type": "unknown"}"#), None);
        assert_eq!(side(r#"{"type": "satellite"}"#), None);
        assert_eq!(side_of(None), None);
        assert_eq!((Side::Client.lane(), Side::Server.lane()), (0, 1));
    }

    #[test]
    fn pairs_are_suggested_for_equal_groups_and_opposite_types() {
        let f = file(&[
            (r#"{"type": "client"}"#, None),                    // 0
            (r#"{"type": "server"}"#, None),                    // 1
            (r#"{"type": "server"}"#, Some("abc")),             // 2
            (r#"{"type": "client"}"#, Some("abc")),             // 3
            (r#"{"type": "client"}"#, None),                    // 4
            (r#"{"type": "network", "flow": "server"}"#, None), // 5
            ("", None),                                         // 6
            (r#"{"type": "server"}"#, Some("abd")),             // 7
            (r#"{"type": "server"}"#, Some("")),                // 8
            (r#"{"type": "client"}"#, Some("")),                // 9
        ]);
        let t = |i| trace(&f, i);
        // The group of trace i's one event.
        let g = |i: usize| t(i).events.group[0];
        let pair = |a: usize, b: usize| suggested_pair(t(a), g(a), t(b), g(b));
        // Both without group_id: the default group on both sides.
        assert!(pair(0, 1) && pair(1, 0));
        assert!(pair(3, 2));
        // Same type.
        assert!(!pair(0, 4));
        // Default group and a named one.
        assert!(!pair(0, 2));
        // Different names.
        assert!(!pair(3, 7));
        // A network trace is not of an opposite type, whatever its flow.
        assert!(!pair(0, 5));
        // No vantage point.
        assert!(!pair(6, 1));
        // An explicit empty group_id is a name: it pairs with another one...
        assert!(pair(8, 9) && pair(9, 8));
        // ...and never with the default group.
        assert!(!pair(0, 8) && !pair(8, 0));
        assert!(!pair(9, 1) && !pair(1, 9));
    }

    /// (send, receive) times of matched packets.
    type Pairs = Vec<(f64, f64)>;

    /// Matched pairs for a server clock θ ahead of the client's
    /// (`t_server = t_client + θ`): client→server packets with one-way
    /// delays `up`, server→client packets with one-way delays `down`.
    fn pairs(theta: f64, up: &[f64], down: &[f64]) -> (Pairs, Pairs) {
        let c2s = up
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let send = 10.0 * i as f64;
                (send, send + d + theta)
            })
            .collect();
        let s2c = down
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let send = 5.0 + 10.0 * i as f64 + theta;
                (send, send - theta + d)
            })
            .collect();
        (c2s, s2c)
    }

    #[test]
    fn a_known_theta_is_recovered_within_the_feasible_range() {
        // Equal smallest delays each way: the midpoint is θ itself (spec §6.4, step 2).
        let (up, down) = pairs(1234.5, &[0.8, 0.5, 1.2], &[0.6, 0.5, 0.9]);
        let mut w = Warnings::default();
        let a = align(&up, &down, None, &mut w);
        assert_eq!(a.method, Method::Midpoint);
        assert_eq!((a.theta_min, a.theta_max), (Some(1234.0), Some(1235.0)));
        assert_eq!(a.theta, 1234.5);
        assert!(w.is_empty(), "{w:?}");
        // Unequal delays: the estimate is off by half the difference, and
        // both it and the true θ stay inside [θ_min, θ_max].
        let (up, down) = pairs(-40.25, &[0.2, 3.0], &[1.0, 2.0]);
        let a = align(&up, &down, None, &mut w);
        let (lo, hi) = (a.theta_min.unwrap(), a.theta_max.unwrap());
        assert!(lo <= -40.25 && -40.25 <= hi, "{a:?}");
        assert!(lo <= a.theta && a.theta <= hi, "{a:?}");
        assert!((a.theta - (-40.25 - 0.4)).abs() < 1e-9, "{a:?}");
    }

    #[test]
    fn the_epoch_difference_is_used_when_it_is_feasible() {
        let (up, down) = pairs(1234.5, &[0.2, 3.0], &[1.0, 2.0]);
        let mut w = Warnings::default();
        // Step 1: θ_epoch inside [θ_min, θ_max] is exact for one host.
        let a = align(&up, &down, Some(1234.5), &mut w);
        assert_eq!((a.method, a.theta), (Method::Epoch, 1234.5));
        assert_eq!(a.theta_epoch, Some(1234.5));
        // Outside the range: step 2, the midpoint.
        let a = align(&up, &down, Some(1240.0), &mut w);
        assert_eq!(a.method, Method::Midpoint);
        assert!((a.theta - (1234.5 - 0.4)).abs() < 1e-9, "{a:?}");
        assert!(w.is_empty(), "{w:?}");
    }

    #[test]
    fn one_direction_uses_the_epoch_or_its_one_bound() {
        let (up, down) = pairs(7.0, &[0.5, 0.25], &[0.75]);
        let mut w = Warnings::default();
        // Step 3.
        let a = align(&up, &[], None, &mut w);
        assert_eq!((a.method, a.theta), (Method::Bound, 7.25));
        assert_eq!((a.theta_min, a.theta_max), (None, Some(7.25)));
        let a = align(&[], &down, None, &mut w);
        assert_eq!((a.method, a.theta), (Method::Bound, 6.25));
        assert_eq!((a.theta_min, a.theta_max), (Some(6.25), None));
        let a = align(&up, &[], Some(7.0), &mut w);
        assert_eq!((a.method, a.theta), (Method::EpochOneDirection, 7.0));
        let a = align(&[], &down, Some(7.0), &mut w);
        assert_eq!((a.method, a.theta), (Method::EpochOneDirection, 7.0));
        assert!(w.is_empty(), "{w:?}");
    }

    #[test]
    fn no_matches_use_the_epoch_or_zero_with_a_warning() {
        // Step 4.
        let mut w = Warnings::default();
        let a = align(&[], &[], Some(-5.505), &mut w);
        assert_eq!((a.method, a.theta), (Method::EpochNoMatches, -5.505));
        assert_eq!(w.count(WarningKind::ClockNoMatches), 1);
        let mut w = Warnings::default();
        let a = align(&[], &[], None, &mut w);
        assert_eq!((a.method, a.theta), (Method::NoMatches, 0.0));
        assert_eq!(
            (a.theta_min, a.theta_max, a.theta_epoch),
            (None, None, None)
        );
        assert_eq!(w.count(WarningKind::ClockNoMatches), 1);
        assert_eq!(w.total(), 1);
    }

    #[test]
    fn drift_still_uses_the_midpoint_with_a_warning() {
        // Step 5: θ ≤ 1 from the first pair, θ ≥ 5 from the second.
        let mut w = Warnings::default();
        let a = align(&[(0.0, 1.0)], &[(10.0, 5.0)], Some(3.0), &mut w);
        assert_eq!((a.theta_min, a.theta_max), (Some(5.0), Some(1.0)));
        assert_eq!((a.method, a.theta), (Method::Drift, 3.0));
        assert_eq!(w.count(WarningKind::ClockDrift), 1);
        assert_eq!(w.total(), 1);
    }

    #[test]
    fn overflowing_pairs_are_left_out_with_a_warning() {
        let mut w = Warnings::default();
        let a = align(
            &[(-1e308, 1e308), (0.0, 2.0)],
            &[(1e308, -1e308)],
            None,
            &mut w,
        );
        assert_eq!((a.theta_min, a.theta_max), (None, Some(2.0)));
        assert_eq!((a.method, a.theta), (Method::Bound, 2.0));
        assert_eq!(w.count(WarningKind::ClockPairOverflow), 2);
        // Large finite bounds: the midpoint does not overflow.
        let a = align(&[(0.0, 1.5e308)], &[(1.4e308, 0.0)], None, &mut w);
        assert_eq!(a.method, Method::Midpoint);
        assert!(a.theta.is_finite() && a.theta > 1.4e308, "{a:?}");
    }

    #[test]
    fn theta_epoch_needs_two_system_clocks_with_dates() {
        let rt = |clock: &str, epoch: &str| ReferenceTime {
            clock_type: clock.into(),
            epoch: epoch.into(),
            wall_clock_time: None,
        };
        // The picoquic single-path pair (tests/fixtures/picoquic).
        let client = rt("system", "1970-01-27T14:36:06.888052Z");
        let server = rt("system", "1970-01-27T14:36:06.893557Z");
        assert_eq!(theta_epoch(Some(&client), Some(&server)), Some(-5.505));
        assert_eq!(theta_epoch(Some(&server), Some(&client)), Some(5.505));
        assert_eq!(theta_epoch(Some(&client), None), None);
        let unknown = rt("system", "unknown");
        assert_eq!(theta_epoch(Some(&client), Some(&unknown)), None);
        let monotonic = rt("monotonic", "unknown");
        assert_eq!(theta_epoch(Some(&monotonic), Some(&client)), None);
    }

    /// A one-trace file whose events are the given JSON objects.
    fn events(list: &[&str]) -> LoadedFile {
        let s = format!(
            r#"{{{HEADER}, "traces": [{{"event_schemas": ["urn:ietf:params:qlog:events:quic"], "events": [{}]}}]}}"#,
            list.join(",")
        );
        load_bytes(s.into_bytes()).unwrap()
    }

    /// A packet event: `name` is `sent` or `received`, `path` is "" or a
    /// `"path_id": n, ` field.
    fn packet(t: f64, name: &str, ty: &str, pn: u64, path: &str) -> String {
        format!(
            r#"{{"time": {t}, "name": "quic:packet_{name}", {path}"data": {{"header": {{"packet_type": "{ty}", "packet_number": {pn}}}}}}}"#
        )
    }

    fn key(space: PacketNumberSpace, path_id: Option<u32>, number: u64) -> PacketKey {
        PacketKey {
            space,
            path_id,
            number,
        }
    }

    #[test]
    fn an_endpoint_collects_packets_marks_and_ticks_in_time_order() {
        use PacketNumberSpace::*;
        let f = events(&[
            r#"{"time": 2, "name": "quic:parameters_set", "data": {}}"#,
            &packet(3.0, "sent", "initial", 0, ""),
            &packet(4.0, "received", "1RTT", 0, r#""path_id": 0, "#),
            &packet(5.0, "sent", "1RTT", 0, ""),
            // No packet number space, or no packet number: kept, unmatched.
            r#"{"time": 6, "name": "quic:packet_received", "data": {"header": {"packet_type": "retry"}}}"#,
            r#"{"time": 6.5, "name": "quic:packet_sent", "data": {"header": {"packet_type": "1RTT"}}}"#,
            r#"{"time": 7, "name": "quic:packet_dropped", "data": {"trigger": "duplicate"}}"#,
            r#"{"time": 8, "name": "quic:packet_buffered", "data": {"header": {"packet_type": "1RTT"}}}"#,
            r#"{"time": 9, "name": "quic:packet_lost", "data": {"header": {"packet_type": "1RTT", "packet_number": 0}}}"#,
            r#"{"time": 9, "name": "quic:packet_lost", "data": {"header": {"packet_type": "1RTT", "packet_number": "0"}}}"#,
            r#"{"time": 9.5, "name": "quic:packet_lost", "data": {"trigger": "pto_expired"}}"#,
            r#"{"time": 10, "name": "quic:connection_closed", "data": {}}"#,
            r#"{"time": 11, "name": "quic:packet_sent", "group_id": "other", "data": {"header": {"packet_type": "1RTT", "packet_number": 9}}}"#,
        ]);
        let e = derive_endpoint(&f, trace(&f, 0), 0);
        assert!(e.warnings.is_empty(), "{:?}", e.warnings);
        assert_eq!((e.start, e.end), (2.0, 8.0));
        let sent: Vec<_> = e.sent.iter().map(|p| (p.t, p.row, p.key)).collect();
        assert_eq!(
            sent,
            vec![
                (3.0, 1, Some(key(Initial, None, 0))),
                (5.0, 3, Some(key(ApplicationData, None, 0))),
                (6.5, 5, None),
            ]
        );
        let received: Vec<_> = e.received.iter().map(|p| (p.t, p.key)).collect();
        // path_id 0 is not "absent" (multipath-00 §6).
        assert_eq!(
            received,
            vec![(4.0, Some(key(ApplicationData, Some(0), 0))), (6.0, None)]
        );
        // The same lost packet twice is one key; a loss without a header has none.
        assert_eq!(e.lost, vec![key(ApplicationData, None, 0)]);
        assert_eq!(e.dropped, vec![Mark { t: 7.0, row: 6 }]);
        assert_eq!(e.buffered, vec![Mark { t: 8.0, row: 7 }]);
        let ticks: Vec<_> = e
            .ticks
            .iter()
            .zip(&e.tick_names)
            .map(|(m, &n)| (m.t, e.names[n as usize].as_str()))
            .collect();
        assert_eq!(
            ticks,
            vec![
                (2.0, "quic:parameters_set"),
                (9.0, "quic:packet_lost"),
                (9.0, "quic:packet_lost"),
                (9.5, "quic:packet_lost"),
                (10.0, "quic:connection_closed"),
            ]
        );
        // The other group has only its own packet.
        let other = trace(&f, 0)
            .groups
            .iter()
            .position(|g| g == "other")
            .unwrap() as u32;
        let o = derive_endpoint(&f, trace(&f, 0), other);
        assert_eq!((o.sent.len(), o.received.len(), o.ticks.len()), (1, 0, 0));
        assert_eq!((o.start, o.end), (11.0, 11.0));
    }

    #[test]
    fn bad_packet_data_is_skipped_with_a_warning() {
        let f = events(&[
            // header is required (quic-events-14 §5.5, §5.6).
            r#"{"time": 1, "name": "quic:packet_sent", "data": {"raw": {"length": 5}}}"#,
            r#"{"time": 2, "name": "quic:packet_received", "data": {}}"#,
            // Wrong types (spec §5.8).
            r#"{"time": 3, "name": "quic:packet_sent", "data": {"header": {"packet_type": 1}}}"#,
            r#"{"time": 4, "name": "quic:packet_lost", "data": {"header": "x"}}"#,
            r#"{"time": 5, "name": "quic:packet_dropped", "data": {"trigger": 5}}"#,
            // Triggers outside quic-events-14 §5.7 and §5.8.
            r#"{"time": 6, "name": "quic:packet_dropped", "data": {"trigger": "padding_packet"}}"#,
            r#"{"time": 7, "name": "quic:packet_buffered", "data": {"trigger": "keys_unavailable"}}"#,
            r#"{"time": 8, "name": "quic:packet_buffered", "data": {"trigger": "later"}}"#,
            // No data at all: the index warned already.
            r#"{"time": 9, "name": "quic:packet_sent"}"#,
        ]);
        let e = derive_endpoint(&f, trace(&f, 0), 0);
        assert!(e.sent.is_empty() && e.received.is_empty() && e.lost.is_empty());
        assert_eq!(e.warnings.count(WarningKind::PacketHeaderMissing), 2);
        assert_eq!(e.warnings.count(WarningKind::MalformedEventData), 3);
        assert_eq!(e.warnings.count(WarningKind::DropTrigger), 1);
        assert_eq!(e.warnings.count(WarningKind::BufferTrigger), 1);
        assert_eq!(e.warnings.total(), 7);
        // Drops and buffers with a draft trigger, or an unknown one, are drawn.
        assert_eq!(e.dropped.len(), 1);
        assert_eq!(e.buffered.len(), 2);
    }

    #[test]
    fn an_explicit_null_is_wrong_typed_not_absent() {
        // `? key: T` allows absence, never null (spec §9.2), as in the
        // congestion view.
        let f = events(&[
            r#"{"time": 1, "name": "quic:packet_sent", "data": {"header": null}}"#,
            r#"{"time": 2, "name": "quic:packet_received", "data": {"header": {"packet_type": "1RTT", "packet_number": null}}}"#,
            r#"{"time": 3, "name": "quic:packet_lost", "data": {"header": null}}"#,
            r#"{"time": 4, "name": "quic:packet_dropped", "data": {"trigger": null}}"#,
            r#"{"time": 5, "name": "quic:packet_buffered", "data": {}}"#,
        ]);
        let e = derive_endpoint(&f, trace(&f, 0), 0);
        assert_eq!(e.warnings.count(WarningKind::MalformedEventData), 4);
        assert_eq!(e.warnings.total(), 4);
        assert!(e.sent.is_empty() && e.received.is_empty() && e.dropped.is_empty());
        // An absent trigger is fine: the marker is drawn.
        assert_eq!(e.buffered.len(), 1);
    }

    #[test]
    fn frames_are_skipped_unread_so_a_bad_frame_keeps_the_packet() {
        // `each` runs with `lossy: false`: `frames` is never read here, so
        // invalid UTF-8 in an extension frame, a number out of range and an
        // element that is not an object do not fail the event.
        let frames = r#"[{"frame_type": "x:@@"}, {"frame_type": 1e400}, 7]"#;
        let event = |t: u32, name: &str, pn: u64| {
            format!(
                r#"{{"time": {t}, "name": "quic:packet_{name}", "data": {{"header": {{"packet_type": "1RTT", "packet_number": {pn}}}, "frames": {frames}}}}}"#
            )
        };
        let s = format!(
            r#"{{{HEADER}, "traces": [{{"event_schemas": ["urn:ietf:params:qlog:events:quic"], "events": [{}, {}]}}]}}"#,
            event(1, "sent", 0),
            event(2, "received", 5),
        );
        let mut bytes = Vec::new();
        for (i, part) in s.split("@@").enumerate() {
            if i > 0 {
                bytes.extend_from_slice(&[0xFF, 0xFE]);
            }
            bytes.extend_from_slice(part.as_bytes());
        }
        let f = load_bytes(bytes).unwrap();
        let e = derive_endpoint(&f, trace(&f, 0), 0);
        assert!(e.warnings.is_empty(), "{:?}", e.warnings);
        let keys = |p: &[Packet]| p.iter().map(|p| p.key).collect::<Vec<_>>();
        let app = PacketNumberSpace::ApplicationData;
        assert_eq!(keys(&e.sent), vec![Some(key(app, None, 0))]);
        assert_eq!(keys(&e.received), vec![Some(key(app, None, 5))]);
    }

    #[test]
    fn events_too_far_from_the_group_start_are_skipped() {
        let f = events(&[
            &packet(-1e308, "sent", "1RTT", 0, ""),
            &packet(0.0, "sent", "1RTT", 1, ""),
            &packet(1e308, "sent", "1RTT", 2, ""),
            r#"{"time": 1e308, "name": "quic:connection_closed", "data": {}}"#,
        ]);
        let e = derive_endpoint(&f, trace(&f, 0), 0);
        assert_eq!(e.warnings.count(WarningKind::RelativeTimeOverflow), 2);
        assert_eq!(e.sent.len(), 2);
        assert!(e.ticks.is_empty());
        assert!((e.end - e.start).is_finite());
    }

    #[test]
    fn the_lane_ends_at_its_last_packet_or_else_its_last_event() {
        let f = events(&[
            &packet(1.0, "sent", "1RTT", 0, ""),
            r#"{"time": 40, "name": "loglevel:info", "data": {}}"#,
        ]);
        assert_eq!(derive_endpoint(&f, trace(&f, 0), 0).end, 1.0);
        let f = events(&[
            r#"{"time": 3, "name": "loglevel:info", "data": {}}"#,
            r#"{"time": 40, "name": "loglevel:info", "data": {}}"#,
        ]);
        let e = derive_endpoint(&f, trace(&f, 0), 0);
        assert_eq!((e.start, e.end), (3.0, 40.0));
        // An empty group: start and end at 0.
        let e = derive_endpoint(&f, trace(&f, 0), 7);
        assert_eq!((e.start, e.end, e.ticks.len()), (0.0, 0.0, 0));
    }
}
