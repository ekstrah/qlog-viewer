//! Sequence diagram data (spec §6.4): the client and server lanes, packets
//! matched across two traces, and the clock alignment between them.

use std::collections::HashMap;
use std::fmt::Write;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::value::RawValue;

use crate::LoadedFile;
use crate::congestion::{Decoded, Header, Parsed, each};
use crate::filter;
use crate::head::ReferenceTime;
use crate::index::DEFAULT_GROUP;
use crate::num::Uint64;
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
    /// The resolved time of the group's last drawn `packet_sent`,
    /// `packet_received`, `packet_dropped` or `packet_buffered` (one whose
    /// data parsed), or else of its last tick, or else `start`.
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
        let kind = kinds.get(ix.name[row] as usize).copied().flatten();
        if let Some(k) = kind {
            rows[k as usize].push(row as u32);
        }
        if matches!(kind, None | Some(Kind::Lost)) {
            e.ticks.push(Mark { t, row: row as u32 });
            e.tick_names.push(ix.name[row]);
        }
    }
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
    e.end = [
        e.sent.last().map(|p| p.t),
        e.received.last().map(|p| p.t),
        e.dropped.last().map(|m| m.t),
        e.buffered.last().map(|m| m.t),
    ]
    .into_iter()
    .flatten()
    .reduce(f64::max)
    .or_else(|| e.ticks.last().map(|m| m.t))
    .unwrap_or(start);
    e
}

/// How an arrow is drawn (spec §6.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrowKind {
    /// A send whose far end has no timestamp: one-sided mode, or a packet
    /// that cannot be matched (no packet number space, or no
    /// `packet_number`). The far end is dashed, at a fixed slope.
    Sent,
    /// The same, for a receive.
    Received,
    /// A send and its first receive.
    Matched,
    /// A further receive of a matched send; flagged (spec §6.4).
    Duplicate,
    /// Merged mode: sent, never received. It ends partway with ✕; `lost`
    /// when the sender logged `quic:packet_lost` for it.
    Unreceived { lost: bool },
    /// Merged mode: received, with no matching send. Dashed from the
    /// sender's lane.
    Unsent,
}

/// One arrow, anchored on the lane whose clock `t` is on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Arrow {
    /// The send, or for [`ArrowKind::Received`] and [`ArrowKind::Unsent`]
    /// the receive.
    pub t: f64,
    /// The index row of that event in its lane's trace.
    pub row: u32,
    /// The receive of a matched or duplicate arrow, on the other lane's
    /// clock and in the other lane's trace.
    pub far: Option<Mark>,
    pub kind: ArrowKind,
}

impl Arrow {
    /// Whether the arrow leaves its anchor lane (a send) rather than
    /// entering it (a receive).
    pub fn leaves(&self) -> bool {
        !matches!(self.kind, ArrowKind::Received | ArrowKind::Unsent)
    }
}

/// What matching found in one direction of a merged pair.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MatchStats {
    /// Sends with a receive.
    pub matched: u64,
    /// Receives after the first of one send.
    pub duplicates: u64,
    /// Sends never received.
    pub unreceived: u64,
    /// Of those, the ones the sender declared lost.
    pub lost: u64,
    /// Receives with no send.
    pub unsent: u64,
    /// Sends and receives that cannot be matched (no key).
    pub unkeyed: u64,
}

/// The sequence diagram of one (trace, group), or of a client and a server
/// (trace, group) merged (spec §6.4).
#[derive(Debug, Default)]
pub struct Diagram {
    /// The endpoint on each lane, `[client, server]`. In one-sided mode only
    /// one is set.
    pub lanes: [Option<Arc<Endpoint>>; 2],
    /// The arrows anchored on each lane, sorted by `t` (stable).
    pub arrows: [Vec<Arrow>; 2],
    /// Per lane and per arrow `i`, the largest `far.t` over `arrows[..=i]`
    /// (arrows without a far end count as −∞): non-decreasing. Empty in
    /// one-sided mode.
    pub far_max: [Vec<f64>; 2],
    /// Per lane and per arrow `i`, the smallest `far.t` over `arrows[i..]`
    /// (arrows without a far end count as +∞): non-decreasing. Empty in
    /// one-sided mode.
    pub far_min: [Vec<f64>; 2],
    /// Merged mode only.
    pub alignment: Option<Alignment>,
    /// Merged mode: `[client → server, server → client]`.
    pub stats: [MatchStats; 2],
    /// Warnings of the merge (spec §9.2). They concern two files, so they
    /// carry no byte offsets.
    pub warnings: Warnings,
}

impl Diagram {
    /// One (trace, group) on the lane of `side`: its sends leave the lane,
    /// its receives enter it, and the far ends have no time (spec §6.4).
    pub fn one_sided(ep: Arc<Endpoint>, side: Side) -> Diagram {
        let lane = side.lane();
        let mut arrows: Vec<Arrow> = ep
            .sent
            .iter()
            .map(|p| (p, ArrowKind::Sent))
            .chain(ep.received.iter().map(|p| (p, ArrowKind::Received)))
            .map(|(p, kind)| Arrow {
                t: p.t,
                row: p.row,
                far: None,
                kind,
            })
            .collect();
        arrows.sort_by(|a, b| a.t.total_cmp(&b.t));
        let mut d = Diagram::default();
        d.arrows[lane] = arrows;
        d.lanes[lane] = Some(ep);
        d
    }

    /// A client and a server (trace, group) merged (spec §6.4): each
    /// `packet_sent` matches the `packet_received` of the other side with the
    /// same (direction, packet number space, `path_id` or absent,
    /// `packet_number`), and θ is chosen from the matches.
    pub fn merged(client: Arc<Endpoint>, server: Arc<Endpoint>) -> Diagram {
        let mut d = Diagram::default();
        let mut pairs: [Vec<(f64, f64)>; 2] = Default::default();
        for (dir, (from, to)) in [(&client, &server), (&server, &client)]
            .into_iter()
            .enumerate()
        {
            let (anchor, other) = (dir, 1 - dir);
            let stats = &mut d.stats[dir];
            let mut first: HashMap<PacketKey, usize> = HashMap::new();
            for (i, p) in from.sent.iter().enumerate() {
                if let Some(k) = p.key {
                    first.entry(k).or_insert(i);
                }
            }
            let mut received = vec![false; from.sent.len()];
            for r in &to.received {
                let send = r.key.and_then(|k| first.get(&k).copied());
                let Some(i) = send else {
                    let kind = if r.key.is_some() {
                        stats.unsent += 1;
                        ArrowKind::Unsent
                    } else {
                        stats.unkeyed += 1;
                        ArrowKind::Received
                    };
                    d.arrows[other].push(Arrow {
                        t: r.t,
                        row: r.row,
                        far: None,
                        kind,
                    });
                    continue;
                };
                let s = from.sent[i];
                let kind = if received[i] {
                    stats.duplicates += 1;
                    ArrowKind::Duplicate
                } else {
                    stats.matched += 1;
                    pairs[dir].push((s.t, r.t));
                    ArrowKind::Matched
                };
                received[i] = true;
                d.arrows[anchor].push(Arrow {
                    t: s.t,
                    row: s.row,
                    far: Some(Mark { t: r.t, row: r.row }),
                    kind,
                });
            }
            for (s, _) in from.sent.iter().zip(&received).filter(|(_, r)| !**r) {
                let kind = match s.key {
                    None => {
                        stats.unkeyed += 1;
                        ArrowKind::Sent
                    }
                    Some(k) => {
                        let lost = from.lost.binary_search(&k).is_ok();
                        stats.unreceived += 1;
                        stats.lost += u64::from(lost);
                        ArrowKind::Unreceived { lost }
                    }
                };
                d.arrows[anchor].push(Arrow {
                    t: s.t,
                    row: s.row,
                    far: None,
                    kind,
                });
            }
        }
        for (lane, arrows) in d.arrows.iter_mut().enumerate() {
            arrows.sort_by(|a, b| a.t.total_cmp(&b.t));
            let far = |a: &Arrow, none: f64| a.far.map_or(none, |e| e.t);
            let mut max = f64::NEG_INFINITY;
            d.far_max[lane] = arrows
                .iter()
                .map(|a| {
                    max = max.max(far(a, f64::NEG_INFINITY));
                    max
                })
                .collect();
            let mut min = f64::INFINITY;
            let mut v: Vec<f64> = arrows
                .iter()
                .rev()
                .map(|a| {
                    min = min.min(far(a, f64::INFINITY));
                    min
                })
                .collect();
            v.reverse();
            d.far_min[lane] = v;
        }
        let epoch = theta_epoch(
            client.reference_time.as_ref(),
            server.reference_time.as_ref(),
        );
        d.alignment = Some(align(&pairs[0], &pairs[1], epoch, &mut d.warnings));
        d.lanes = [Some(client), Some(server)];
        d
    }

    /// Whether this is a merged pair.
    pub fn is_merged(&self) -> bool {
        self.alignment.is_some()
    }

    /// The display time of every event: ms since the first event of the
    /// client lane, or of the only lane (spec §5.6).
    fn origin(&self) -> f64 {
        self.lanes.iter().flatten().next().map_or(0.0, |e| e.start)
    }

    /// The display time of time `t` of lane `lane`, in ms since
    /// [`Diagram::origin`]. A server time is first moved onto the client's
    /// clock with `theta` (spec §6.4: `t_client = t_server − θ`).
    pub fn display(&self, lane: usize, t: f64, theta: f64) -> f64 {
        let shift = if lane == 1 && self.is_merged() {
            theta
        } else {
            0.0
        };
        t - shift - self.origin()
    }

    /// The display range from the earliest lane start (0 or less) to the
    /// latest lane end, with θ applied.
    pub fn span(&self, theta: f64) -> (f64, f64) {
        let mut start: f64 = 0.0;
        let mut end: f64 = 0.0;
        for (lane, e) in self.lanes.iter().enumerate() {
            if let Some(e) = e {
                start = start.min(self.display(lane, e.start, theta));
                end = end.max(self.display(lane, e.end, theta));
            }
        }
        (start, end)
    }
}

/// An event's `data` (main-schema-15 §7, Figure 14), for a label.
#[derive(Deserialize)]
struct LabelEvent {
    data: Option<LabelData>,
}

/// QUICPacketSent / QUICPacketReceived (quic-events-14 §5.5, §5.6): the
/// header, and the frames kept as raw JSON: the array and then each frame are
/// read on their own.
#[derive(Deserialize)]
struct LabelData {
    header: Option<Header>,
    frames: Option<Box<RawValue>>,
}

/// A frame (quic-events-14 §8.13): its `frame_type`, and a `stream_id` kept
/// raw. It is read only for a StreamFrame (§8.13.9): any other frame may
/// carry a field of that name with any value (Figure 53).
#[derive(Deserialize)]
struct LabelFrame {
    frame_type: String,
    stream_id: Option<Box<RawValue>>,
}

/// Frames named in a label before the rest are counted.
const LABEL_FRAMES: usize = 4;

/// The label of a packet event (spec §6.4), e.g. `1RTT 42 · STREAM(4) ACK`:
/// `header.packet_type` and `header.packet_number`, then each frame's
/// `frame_type` in capitals, a STREAM frame with its `stream_id` when it is a
/// uint64. A frame that does not parse is `?`: any object is a frame
/// (quic-events-14 §8.13, Figure 53), so one frame never costs the label, and
/// a `frames` that is not an array leaves the header's label. Bad bytes show
/// as U+FFFD. None when the event has no header or does not parse.
pub fn label(event: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(event);
    let data = serde_json::from_str::<LabelEvent>(&text).ok()?.data?;
    let h = data.header?;
    let mut s = h.packet_type;
    if let Some(pn) = h.packet_number {
        let _ = write!(s, " {}", pn.0);
    }
    let frames: Vec<Box<RawValue>> = data
        .frames
        .and_then(|raw| serde_json::from_str(raw.get()).ok())
        .unwrap_or_default();
    for (i, raw) in frames.iter().take(LABEL_FRAMES).enumerate() {
        s.push_str(if i == 0 { " · " } else { " " });
        let Ok(f) = serde_json::from_str::<LabelFrame>(raw.get()) else {
            s.push('?');
            continue;
        };
        s.push_str(&f.frame_type.to_uppercase());
        if f.frame_type == "stream"
            && let Some(Ok(id)) = f.stream_id.map(|r| serde_json::from_str::<Uint64>(r.get()))
        {
            let _ = write!(s, "({})", id.0);
        }
    }
    if frames.len() > LABEL_FRAMES {
        let _ = write!(s, " +{}", frames.len() - LABEL_FRAMES);
    }
    Some(s)
}

/// The `trigger` of a `packet_dropped` (quic-events-14 §5.7, Figure 16) or
/// `packet_buffered` (§5.8, Figure 17) event, for the view's hover readout
/// (spec §6.4), whether or not the draft lists it. None when it is absent or
/// not a string, or when the event does not parse.
pub fn trigger(event: &[u8]) -> Option<String> {
    /// An event (main-schema-15 §7, Figure 14); only its data's trigger is read.
    #[derive(Deserialize)]
    struct Event {
        data: Option<WithTrigger>,
    }
    let text = String::from_utf8_lossy(event);
    serde_json::from_str::<Event>(&text).ok()?.data?.trigger
}

/// How θ was chosen (spec §6.4, "Choosing θ", steps 1 to 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// Step 1: θ_epoch, which lies in [θ_min, θ_max].
    Epoch,
    /// Step 2: the midpoint of [θ_min, θ_max].
    Midpoint,
    /// Step 3: only one direction has matches; θ_epoch, within that
    /// direction's bound.
    EpochOneDirection,
    /// Step 3: only one direction has matches and there is no θ_epoch, or it
    /// is outside that bound; the one bound there is.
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
    let theta_epoch = theta_epoch.filter(|e| e.is_finite());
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
        (Some(lo), None, Some(e)) if e >= lo => (e, Method::EpochOneDirection),
        (None, Some(hi), Some(e)) if e <= hi => (e, Method::EpochOneDirection),
        (Some(b), None, _) | (None, Some(b), _) => (b, Method::Bound),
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
        assert!(w.is_empty(), "{w:?}");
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
        // An epoch outside the one bound would draw every arrow backward.
        let a = align(&up, &[], Some(10.0), &mut w);
        assert_eq!((a.method, a.theta), (Method::Bound, 7.25));
        let a = align(&[], &down, Some(5.0), &mut w);
        assert_eq!((a.method, a.theta), (Method::Bound, 6.25));
        assert!(w.is_empty(), "{w:?}");
    }

    #[test]
    fn a_non_finite_epoch_is_ignored() {
        let (up, _) = pairs(7.0, &[0.5, 0.25], &[0.75]);
        for bad in [f64::NAN, f64::INFINITY] {
            let mut w = Warnings::default();
            let a = align(&up, &[], Some(bad), &mut w);
            assert!(a.theta.is_finite(), "{a:?}");
            assert_eq!((a.method, a.theta), (Method::Bound, 7.25));
            assert!(w.is_empty(), "{w:?}");
            let a = align(&[], &[], Some(bad), &mut w);
            assert!(a.theta.is_finite(), "{a:?}");
            assert_eq!((a.method, a.theta), (Method::NoMatches, 0.0));
            assert_eq!(w.count(WarningKind::ClockNoMatches), 1);
        }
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
        let a = align(&[(0.0, 1.0)], &[(10.0, 5.0)], Some(2.0), &mut w);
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
            // The same number on another path is another packet.
            r#"{"time": 9, "name": "quic:packet_lost", "path_id": 1, "data": {"header": {"packet_type": "1RTT", "packet_number": 0}}}"#,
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
        assert_eq!(
            e.lost,
            vec![
                key(ApplicationData, None, 0),
                key(ApplicationData, Some(1), 0)
            ]
        );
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

    #[test]
    fn the_lane_ends_at_its_last_drawn_packet_event() {
        // A malformed packet_sent draws nothing, so it does not extend the lane.
        let f = events(&[
            &packet(1.0, "sent", "1RTT", 0, ""),
            r#"{"time": 2, "name": "loglevel:info", "data": {}}"#,
            r#"{"time": 3, "name": "quic:packet_sent", "data": {}}"#,
            r#"{"time": 4, "name": "quic:packet_sent", "data": {"header": "x"}}"#,
        ]);
        assert_eq!(derive_endpoint(&f, trace(&f, 0), 0).end, 1.0);
        // With no drawn packet event the lane ends at its last tick.
        let f = events(&[
            r#"{"time": 1, "name": "quic:packet_sent", "data": {"header": "x"}}"#,
            r#"{"time": 2, "name": "loglevel:info", "data": {}}"#,
        ]);
        assert_eq!(derive_endpoint(&f, trace(&f, 0), 0).end, 2.0);
    }

    /// A file with a client trace and a server trace; `common` is each
    /// trace's `common_fields` JSON (or "").
    fn pair_file(client: &[&str], server: &[&str], common: [&str; 2]) -> LoadedFile {
        let trace = |vp: &str, events: &[&str], common: &str| {
            let common = if common.is_empty() {
                String::new()
            } else {
                format!(r#""common_fields": {common}, "#)
            };
            format!(
                r#"{{"vantage_point": {{"type": "{vp}"}}, {common}"event_schemas": ["urn:ietf:params:qlog:events:quic"], "events": [{}]}}"#,
                events.join(",")
            )
        };
        let s = format!(
            r#"{{{HEADER}, "traces": [{}, {}]}}"#,
            trace("client", client, common[0]),
            trace("server", server, common[1])
        );
        load_bytes(s.into_bytes()).unwrap()
    }

    fn endpoints(f: &LoadedFile) -> (Arc<Endpoint>, Arc<Endpoint>) {
        let ep = |i| Arc::new(derive_endpoint(f, trace(f, i), 0));
        (ep(0), ep(1))
    }

    /// (t, far t, kind) of each arrow of a lane.
    fn arrows(d: &Diagram, lane: usize) -> Vec<(f64, Option<f64>, ArrowKind)> {
        d.arrows[lane]
            .iter()
            .map(|a| (a.t, a.far.map(|m| m.t), a.kind))
            .collect()
    }

    #[test]
    fn one_sided_sends_leave_the_lane_and_receives_enter_it() {
        let f = events(&[
            &packet(1.0, "sent", "1RTT", 0, ""),
            &packet(2.0, "received", "1RTT", 0, ""),
            &packet(3.0, "sent", "1RTT", 1, ""),
        ]);
        let ep = Arc::new(derive_endpoint(&f, trace(&f, 0), 0));
        let d = Diagram::one_sided(ep, Side::Server);
        use ArrowKind::*;
        assert_eq!(
            arrows(&d, 1),
            vec![(1.0, None, Sent), (2.0, None, Received), (3.0, None, Sent)]
        );
        assert!(d.arrows[0].is_empty() && d.lanes[0].is_none());
        assert!(!d.is_merged() && d.warnings.is_empty());
        assert!(d.far_max[1].is_empty() && d.far_min[1].is_empty());
        assert!(d.arrows[1][0].leaves() && !d.arrows[1][1].leaves());
        // One lane: θ does not apply, times count from that lane's start.
        assert_eq!(d.display(1, 3.0, 99.0), 2.0);
        assert_eq!(d.span(99.0), (0.0, 2.0));
    }

    #[test]
    fn merged_packets_match_on_direction_space_path_and_number() {
        use ArrowKind::*;
        let f = pair_file(
            &[
                &packet(10.0, "sent", "initial", 0, ""),
                &packet(11.0, "sent", "1RTT", 0, ""),
                // path_id 0 is not "absent" (multipath-00 §6).
                &packet(12.0, "sent", "1RTT", 1, r#""path_id": 0, "#),
                &packet(13.0, "sent", "1RTT", 2, ""),
                &packet(14.0, "sent", "1RTT", 3, ""),
                // No packet_number: cannot be matched.
                r#"{"time": 15, "name": "quic:packet_sent", "data": {"header": {"packet_type": "1RTT"}}}"#,
                r#"{"time": 16, "name": "quic:packet_lost", "data": {"header": {"packet_type": "1RTT", "packet_number": 2}}}"#,
                &packet(30.0, "received", "1RTT", 0, ""),
                &packet(31.0, "received", "1RTT", 0, ""),
                &packet(32.0, "received", "1RTT", 7, ""),
            ],
            &[
                &packet(20.0, "received", "initial", 0, ""),
                &packet(21.0, "received", "1RTT", 0, ""),
                &packet(22.0, "received", "1RTT", 1, ""),
                &packet(25.0, "sent", "1RTT", 0, ""),
            ],
            ["", ""],
        );
        let (c, s) = endpoints(&f);
        let d = Diagram::merged(c, s);
        assert_eq!(
            arrows(&d, 0),
            vec![
                (10.0, Some(20.0), Matched),
                (11.0, Some(21.0), Matched),
                (12.0, None, Unreceived { lost: false }),
                (13.0, None, Unreceived { lost: true }),
                (14.0, None, Unreceived { lost: false }),
                (15.0, None, Sent),
                // Received by the client with no send from the server.
                (32.0, None, Unsent),
            ]
        );
        assert_eq!(
            arrows(&d, 1),
            vec![
                (22.0, None, Unsent),
                (25.0, Some(30.0), Matched),
                // The second receive of server 1RTT #0 is flagged.
                (25.0, Some(31.0), Duplicate),
            ]
        );
        assert_eq!(
            d.stats[0],
            MatchStats {
                matched: 2,
                duplicates: 0,
                unreceived: 3,
                lost: 1,
                unsent: 1,
                unkeyed: 1,
            }
        );
        assert_eq!(
            d.stats[1],
            MatchStats {
                matched: 1,
                duplicates: 1,
                unreceived: 0,
                lost: 0,
                unsent: 1,
                unkeyed: 0,
            }
        );
        // Client: far ends 20, 21 and five arrows without one; server: an
        // unsent receive, then the match (30) and its duplicate (31).
        let inf = f64::INFINITY;
        assert_eq!(
            d.far_max,
            [
                vec![20.0, 21.0, 21.0, 21.0, 21.0, 21.0, 21.0],
                vec![-inf, 30.0, 31.0]
            ]
        );
        assert_eq!(
            d.far_min,
            [
                vec![20.0, 21.0, inf, inf, inf, inf, inf],
                vec![30.0, 30.0, 31.0]
            ]
        );
        // θ ≤ 20 − 10 and 21 − 11; θ ≥ 25 − 30. No epochs: the midpoint.
        let a = d.alignment.unwrap();
        assert_eq!((a.theta_min, a.theta_max), (Some(-5.0), Some(10.0)));
        assert_eq!((a.method, a.theta), (Method::Midpoint, 2.5));
        assert!(d.warnings.is_empty(), "{:?}", d.warnings);
        // Display times count from the client's first event; server times
        // move by θ first.
        assert_eq!(d.display(0, 14.0, a.theta), 4.0);
        assert_eq!(d.display(1, 25.0, a.theta), 12.5);
        assert_eq!(d.span(a.theta), (0.0, 22.0));
        // A server that starts before the client: the span starts below 0.
        assert_eq!(d.span(15.0), (-5.0, 22.0));
    }

    #[test]
    fn the_first_send_matches_and_an_unkeyed_receive_stays_unmatched() {
        use ArrowKind::*;
        let f = pair_file(
            &[
                // The same key twice: the receive matches the first.
                &packet(10.0, "sent", "1RTT", 0, ""),
                &packet(11.0, "sent", "1RTT", 0, ""),
            ],
            &[
                &packet(20.0, "received", "1RTT", 0, ""),
                // No packet number space, or no packet number: no send to match.
                r#"{"time": 21, "name": "quic:packet_received", "data": {"header": {"packet_type": "retry"}}}"#,
                r#"{"time": 22, "name": "quic:packet_received", "data": {"header": {"packet_type": "1RTT"}}}"#,
            ],
            ["", ""],
        );
        let (c, s) = endpoints(&f);
        let d = Diagram::merged(c, s);
        assert_eq!(
            arrows(&d, 0),
            vec![
                (10.0, Some(20.0), Matched),
                (11.0, None, Unreceived { lost: false }),
            ]
        );
        assert_eq!(
            arrows(&d, 1),
            vec![(21.0, None, Received), (22.0, None, Received)]
        );
        assert_eq!(
            d.stats[0],
            MatchStats {
                matched: 1,
                duplicates: 0,
                unreceived: 1,
                lost: 0,
                unsent: 0,
                unkeyed: 2,
            }
        );
    }

    #[test]
    fn merged_pairs_use_the_reference_time_epochs() {
        let f = pair_file(
            &[
                &packet(10.0, "sent", "1RTT", 0, ""),
                &packet(30.0, "received", "1RTT", 0, ""),
            ],
            &[
                &packet(20.0, "received", "1RTT", 0, ""),
                &packet(25.0, "sent", "1RTT", 0, ""),
            ],
            [
                r#"{"reference_time": {"clock_type": "system", "epoch": "2026-01-01T00:00:00.000Z"}}"#,
                r#"{"reference_time": {"clock_type": "system", "epoch": "2026-01-01T00:00:00.003Z"}}"#,
            ],
        );
        let (c, s) = endpoints(&f);
        let a = Diagram::merged(c, s).alignment.unwrap();
        assert_eq!(a.theta_epoch, Some(-3.0));
        assert_eq!((a.method, a.theta), (Method::Epoch, -3.0));
    }

    #[test]
    fn a_merged_pair_without_matches_warns() {
        let f = pair_file(
            &[&packet(10.0, "sent", "1RTT", 0, "")],
            &[&packet(20.0, "received", "1RTT", 5, "")],
            ["", ""],
        );
        let (c, s) = endpoints(&f);
        let d = Diagram::merged(c, s);
        assert_eq!(d.alignment.map(|a| a.method), Some(Method::NoMatches));
        assert_eq!(d.warnings.count(WarningKind::ClockNoMatches), 1);
        assert!(
            d.far_max
                .iter()
                .chain(&d.far_min)
                .all(|v| v.iter().all(|t| t.is_infinite()))
        );
    }

    #[test]
    fn labels_name_the_packet_and_its_frames() {
        let l = |json: &str| label(json.as_bytes());
        assert_eq!(
            l(r#"{"data": {"header": {"packet_type": "1RTT", "packet_number": 42}, "frames": [{"frame_type": "stream", "stream_id": "4"}, {"frame_type": "ack", "acked_ranges": [[1, 2]]}]}}"#)
                .as_deref(),
            Some("1RTT 42 · STREAM(4) ACK")
        );
        assert_eq!(
            l(r#"{"data": {"header": {"packet_type": "initial", "packet_number": 0}}}"#).as_deref(),
            Some("initial 0")
        );
        assert_eq!(
            l(r#"{"data": {"header": {"packet_type": "retry"}, "frames": []}}"#).as_deref(),
            Some("retry")
        );
        let six = r#"{"frame_type": "padding"}"#;
        let many = format!(
            r#"{{"data": {{"header": {{"packet_type": "1RTT", "packet_number": 1}}, "frames": [{}]}}}}"#,
            [six; 6].join(",")
        );
        assert_eq!(
            l(&many).as_deref(),
            Some("1RTT 1 · PADDING PADDING PADDING PADDING +2")
        );
        assert_eq!(l(r#"{"data": {"frames": []}}"#), None);
        assert_eq!(l(r#"{"data": {"header": 5}}"#), None);
        assert_eq!(l("not json"), None);
    }

    #[test]
    fn extension_fields_and_a_bad_frames_field_keep_the_label() {
        let l = |data: &str| label(format!(r#"{{"data": {data}}}"#).as_bytes());
        // `stream_id` is a StreamFrame field (quic-events-14 §8.13.9); any
        // other frame may carry any field under that name (Figure 53).
        assert_eq!(
            l(r#"{"header": {"packet_type": "1RTT", "packet_number": 3}, "frames": [{"frame_type": "x:custom", "stream_id": "abc"}, {"frame_type": "stream", "stream_id": [1]}]}"#)
                .as_deref(),
            Some("1RTT 3 · X:CUSTOM STREAM")
        );
        // A `frames` that is not an array still leaves the header's label.
        assert_eq!(
            l(r#"{"header": {"packet_type": "1RTT", "packet_number": 3}, "frames": "bad"}"#)
                .as_deref(),
            Some("1RTT 3")
        );
    }

    #[test]
    fn a_frame_that_does_not_parse_costs_only_its_own_name() {
        // Any object is a frame (quic-events-14 §8.13, Figure 53), and bad
        // bytes in one string are that string's problem (as in congestion).
        let l = |frames: &[u8]| {
            let mut event =
                br#"{"data": {"header": {"packet_type": "1RTT", "packet_number": 3}, "frames": ["#
                    .to_vec();
            event.extend_from_slice(frames);
            event.extend_from_slice(b"]}}");
            label(&event)
        };
        assert_eq!(
            l(br#"{"length": 3}, {"frame_type": "stream", "stream_id": 4}"#).as_deref(),
            Some("1RTT 3 · ? STREAM(4)")
        );
        assert_eq!(
            l(br#"7, {"frame_type": 1e400}, {"frame_type": "ack"}"#).as_deref(),
            Some("1RTT 3 · ? ? ACK")
        );
        assert_eq!(
            l(b"{\"frame_type\": \"x:\xFF\"}, {\"frame_type\": \"ping\"}").as_deref(),
            Some("1RTT 3 · X:\u{FFFD} PING")
        );
        // The frames of `frames_are_skipped_unread_so_a_bad_frame_keeps_the_packet`:
        // only the two that do not parse are `?`.
        assert_eq!(
            l(b"{\"frame_type\": \"x:\xFF\xFE\"}, {\"frame_type\": 1e400}, 7").as_deref(),
            Some("1RTT 3 · X:\u{FFFD}\u{FFFD} ? ?")
        );
    }

    #[test]
    fn a_marker_trigger_is_read_for_the_hover_readout() {
        let t = |data: &str| trigger(format!(r#"{{"data": {data}}}"#).as_bytes());
        assert_eq!(
            t(r#"{"trigger": "decryption_failure"}"#).as_deref(),
            Some("decryption_failure")
        );
        // Not in the draft's list: read all the same (the warning is A3's).
        assert_eq!(
            t(r#"{"trigger": "padding_packet"}"#).as_deref(),
            Some("padding_packet")
        );
        assert_eq!(t(r#"{"raw": {"length": 3}}"#), None);
        assert_eq!(t(r#"{"trigger": 7}"#), None);
        assert_eq!(t(r#"{"trigger": null}"#), None);
        assert_eq!(trigger(b"not json"), None);
    }
}
