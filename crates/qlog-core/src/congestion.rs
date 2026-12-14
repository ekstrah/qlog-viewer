//! Congestion / RTT view data (spec §6.3), derived from one (trace, group)
//! (spec §3.4, §5.8).
//!
//! Events are parsed in parallel (rayon), a chunk at a time so memory stays
//! bounded, then applied in time order. Each event is parsed once: pass 1
//! reads `packet_sent`, pass 2 everything else.

use std::collections::HashMap;
use std::ops::Range;

use rayon::prelude::*;
use serde::Deserialize;

use crate::LoadedFile;
use crate::filter;
use crate::lod::Series;
use crate::num::Uint64;
use crate::quic::{AckRange, PacketNumberSpace, RawInfo};
use crate::trace::Trace;
use crate::warnings::{WarningKind, Warnings};

/// Events parsed per parallel batch.
const CHUNK: usize = 1 << 16;

/// The packet_lost triggers quic-events-14 §7.4 (Figure 38) defines.
const LOSS_TRIGGERS: [&str; 3] = ["reordering_threshold", "time_threshold", "pto_expired"];

/// Everything the congestion view draws for one (trace, group). Times are ms
/// since the group's first event (spec §5.6).
#[derive(Debug, Default)]
pub struct CongestionData {
    /// The data plot's y is bytes when every `packet_sent` has a RawInfo
    /// length, else packet counts (spec §6.3).
    pub y_is_bytes: bool,
    /// One point per `packet_sent`: (time, cumulative bytes or packets).
    pub sent: Series,
    /// One point per first ack of a sent packet: (ack time, that packet's y).
    pub acked: Series,
    /// One point per placed `packet_lost`: the lost packet's (send time, y).
    pub lost: Series,
    /// Like `lost`, for MTU probes (quic-events-14 §7.4, `is_mtu_probe_packet`).
    pub lost_mtu: Series,
    /// Step lines from `recovery_metrics_updated` (quic-events-14 §7.2).
    pub cwnd: Series,
    pub bytes_in_flight: Series,
    pub ssthresh: Series,
    pub min_rtt: Series,
    pub smoothed_rtt: Series,
    pub latest_rtt: Series,
    pub rtt_variance: Series,
    /// Background bands from `congestion_state_updated` (quic-events-14 §7.3).
    pub states: Vec<StateBand>,
    /// `packet_lost` events that could not be placed: no `header`, no
    /// `packet_number`, or no matching `packet_sent` (spec §6.3).
    pub unplaced_losses: u64,
    /// The time of the group's last packet sent, received or acked, or of its
    /// last event if it has none: step lines and the last band end here.
    pub end_ms: f64,
    /// Warnings found while deriving (spec §9.2), shown as "[congestion]".
    pub warnings: Warnings,
}

/// One `congestion_state_updated` state, from its event until the next one.
#[derive(Debug, Clone, PartialEq)]
pub struct StateBand {
    pub start_ms: f64,
    pub end_ms: f64,
    /// `new`: free text (quic-events-14 §7.3).
    pub state: String,
    pub row: u32,
}

impl CongestionData {
    /// Whether there is nothing to draw.
    pub fn is_empty(&self) -> bool {
        [
            &self.sent,
            &self.cwnd,
            &self.bytes_in_flight,
            &self.ssthresh,
            &self.min_rtt,
            &self.smoothed_rtt,
            &self.latest_rtt,
            &self.rtt_variance,
        ]
        .iter()
        .all(|s| s.is_empty())
            && self.states.is_empty()
    }
}

/// The event names this view reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    Sent,
    Received,
    Acked,
    Lost,
    Metrics,
    State,
}

fn kind_of(name: &str) -> Option<Kind> {
    match name {
        "quic:packet_sent" => Some(Kind::Sent),
        "quic:packet_received" => Some(Kind::Received),
        "quic:packets_acked" => Some(Kind::Acked),
        "quic:packet_lost" => Some(Kind::Lost),
        "quic:recovery_metrics_updated" => Some(Kind::Metrics),
        "quic:congestion_state_updated" => Some(Kind::State),
        _ => None,
    }
}

/// An event's `data`, typed (main-schema-15 §7, Abstract Event Class, Figure 14:
/// `data: $ProtocolEventData`). Other event fields are read from the index.
#[derive(Deserialize)]
struct Event<T> {
    data: Option<T>,
}

/// PacketHeader (quic-events-14 §8.8, Figure 48): the fields this view reads.
#[derive(Deserialize)]
struct Header {
    packet_type: String,
    packet_number: Option<Uint64>,
}

/// What ACK matching needs of one `$QuicFrame` (quic-events-14 §8.13,
/// Figure 53: `{ * text => any }`, so any object is a valid frame).
#[derive(Debug, PartialEq)]
enum Frame {
    /// Any frame but `ack` and `path_ack`, including extension frames.
    Other,
    /// AckFrame (quic-events-14 §8.13.3): `acked_ranges` is optional.
    Ack(Option<Vec<AckRange>>),
    /// PathAckFrame (multipath-00 §8.1): `path_id` is required.
    PathAck(u32, Option<Vec<AckRange>>),
}

/// `frame_type`, read alone (spec §5.8: frames are decoded in two stages).
/// Any value that is not the string `ack` or `path_ack` is `Other`: an
/// extension frame may use any value (Figure 53).
enum FrameType {
    Ack,
    PathAck,
    Other,
}

impl<'de> Deserialize<'de> for FrameType {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = FrameType;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_str<E>(self, v: &str) -> Result<FrameType, E> {
                Ok(match v {
                    "ack" => FrameType::Ack,
                    "path_ack" => FrameType::PathAck,
                    _ => FrameType::Other,
                })
            }
            fn visit_bool<E>(self, _: bool) -> Result<FrameType, E> {
                Ok(FrameType::Other)
            }
            fn visit_i64<E>(self, _: i64) -> Result<FrameType, E> {
                Ok(FrameType::Other)
            }
            fn visit_u64<E>(self, _: u64) -> Result<FrameType, E> {
                Ok(FrameType::Other)
            }
            fn visit_f64<E>(self, _: f64) -> Result<FrameType, E> {
                Ok(FrameType::Other)
            }
            fn visit_unit<E>(self) -> Result<FrameType, E> {
                Ok(FrameType::Other)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<FrameType, A::Error> {
                while a.next_element::<IgnoredAny>()?.is_some() {}
                Ok(FrameType::Other)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<FrameType, A::Error> {
                while a.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(FrameType::Other)
            }
        }
        d.deserialize_any(V)
    }
}

#[derive(Deserialize)]
struct FrameHead {
    frame_type: Option<FrameType>,
}

#[derive(Deserialize)]
struct AckFields {
    acked_ranges: Option<Vec<AckRange>>,
}

#[derive(Deserialize)]
struct PathAckFields {
    path_id: crate::num::Uint32,
    acked_ranges: Option<Vec<AckRange>>,
}

impl Frame {
    /// Decodes one element of `frames`. `Err` when it is not a `$QuicFrame`
    /// (not an object) or is an `ack` / `path_ack` frame that does not match
    /// its definition; the rest of the event is still used.
    ///
    /// `raw` is a borrowed slice of the file (no allocation): only `ack` and
    /// `path_ack` frames are parsed a second time.
    fn decode(raw: &serde_json::value::RawValue) -> Result<Frame, ()> {
        let text = raw.get();
        if !text.starts_with('{') {
            return Err(());
        }
        // Valid JSON was already checked, so the head can only fail on a
        // duplicate `frame_type`: not an ack, so not ours to read.
        let kind = serde_json::from_str::<FrameHead>(text)
            .ok()
            .and_then(|h| h.frame_type);
        match kind {
            Some(FrameType::Ack) => serde_json::from_str::<AckFields>(text)
                .map(|f| Frame::Ack(f.acked_ranges))
                .map_err(|_| ()),
            Some(FrameType::PathAck) => serde_json::from_str::<PathAckFields>(text)
                .map(|f| Frame::PathAck(f.path_id.0, f.acked_ranges))
                .map_err(|_| ()),
            _ => Ok(Frame::Other),
        }
    }
}

/// QUICPacketSent (quic-events-14 §5.5, Figure 14). `header` is required; a
/// missing one is warned, not a parse failure, so the warning can name it.
#[derive(Deserialize)]
struct Sent {
    header: Option<Header>,
    raw: Option<RawInfo>,
    is_mtu_probe_packet: Option<bool>,
}

/// QUICPacketReceived (quic-events-14 §5.6, Figure 15).
#[derive(Deserialize)]
struct Received<'a> {
    header: Option<Header>,
    #[serde(borrow)]
    frames: Option<Vec<&'a serde_json::value::RawValue>>,
}

/// QUICPacketsAcked (quic-events-14 §5.9).
#[derive(Deserialize)]
struct Acked {
    packet_number_space: Option<String>,
    packet_numbers: Option<Vec<Uint64>>,
}

/// QUICPacketLost (quic-events-14 §7.4, Figure 38).
#[derive(Deserialize)]
struct Lost {
    header: Option<Header>,
    is_mtu_probe_packet: Option<bool>,
    trigger: Option<String>,
}

/// QUICRecoveryMetricsUpdated (quic-events-14 §7.2): the plotted fields.
#[derive(Deserialize)]
struct Metrics {
    min_rtt: Option<f64>,
    smoothed_rtt: Option<f64>,
    latest_rtt: Option<f64>,
    rtt_variance: Option<f64>,
    congestion_window: Option<Uint64>,
    bytes_in_flight: Option<Uint64>,
    ssthresh: Option<Uint64>,
}

/// QUICCongestionStateUpdated (quic-events-14 §7.3).
#[derive(Deserialize)]
struct State {
    new: String,
}

/// The result of parsing one event's `data`.
enum Parsed<T> {
    Ok(T),
    /// No `data`: already warned by the index (main-schema-15 §7).
    NoData,
    /// `data` does not match the draft's definition (spec §5.8).
    Malformed,
}

fn parse<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Parsed<T> {
    match serde_json::from_slice::<Event<T>>(bytes) {
        Ok(Event { data: Some(d) }) => Parsed::Ok(d),
        Ok(Event { data: None }) => Parsed::NoData,
        Err(_) => Parsed::Malformed,
    }
}

/// Parses `rows` in parallel, a chunk at a time, and hands each result to
/// `apply` in row order.
fn each<'a, T: Deserialize<'a> + Send>(
    file: &'a LoadedFile,
    trace: &Trace,
    rows: &[u32],
    mut apply: impl FnMut(u32, Parsed<T>),
) {
    for chunk in rows.chunks(CHUNK) {
        let parsed: Vec<Parsed<T>> = chunk
            .par_iter()
            .map(|&row| parse(file.event_bytes(trace, row as usize)))
            .collect();
        for (&row, p) in chunk.iter().zip(parsed) {
            apply(row, p);
        }
    }
}

/// Sent packets are keyed by (packet number space, `path_id` or absent,
/// `packet_number`) (spec §6.3). Absent is not path 0 (multipath-00 §6).
type PathKey = (PacketNumberSpace, Option<u32>);

/// The sent packets of one (space, path): sorted packet numbers, with the
/// sent point and send time of each, and which are acked. `next[i]` leads
/// to the first unacked position at or after `i` (a disjoint-set "next
/// free" list), so a range that is acked again costs nothing per packet.
struct Space {
    pns: Vec<u64>,
    sent: Vec<u32>,
    x: Vec<f64>,
    next: Vec<u32>,
}

impl Space {
    /// `pairs` holds (packet number, index into `packets`) in send order.
    fn new(mut pairs: Vec<(u64, u32)>, packets: &[SentPacket]) -> Space {
        // Stable: of two sends with one number, the first one is kept.
        pairs.sort_by_key(|&(pn, _)| pn);
        pairs.dedup_by_key(|&mut (pn, _)| pn);
        Space {
            pns: pairs.iter().map(|&(pn, _)| pn).collect(),
            sent: pairs.iter().map(|&(_, i)| i).collect(),
            x: pairs.iter().map(|&(_, i)| packets[i as usize].x).collect(),
            next: (0..=pairs.len() as u32).collect(),
        }
    }

    /// The first unacked position at or after `i`.
    fn find(&mut self, mut i: usize) -> usize {
        while self.next[i] as usize != i {
            let up = self.next[self.next[i] as usize];
            self.next[i] = up;
            i = up as usize;
        }
        i
    }

    /// Marks the packets at `positions` acked by an ack at time `at`, and
    /// pushes the sent points of those not acked before, in packet number
    /// order. A packet sent after `at` ends the range: packet numbers rise
    /// with send order in each space (RFC 9000 §12.3), and an ack cannot
    /// cover a packet not yet sent, even if a range such as `[0, 10^12]`
    /// says so.
    fn ack(&mut self, positions: Range<usize>, at: f64, out: &mut Vec<u32>) {
        let mut i = self.find(positions.start);
        while i < positions.end && self.x[i] <= at {
            out.push(self.sent[i]);
            self.next[i] = i as u32 + 1;
            i = self.find(i + 1);
        }
    }

    fn position(&self, pn: u64) -> Option<usize> {
        self.pns.binary_search(&pn).ok()
    }
}

/// One sent packet, before its y is known.
struct SentPacket {
    x: f64,
    row: u32,
    len: Option<u64>,
    mtu: bool,
}

/// Derives the congestion view of one group of a trace.
pub fn derive(file: &LoadedFile, trace: &Trace, group: u32) -> CongestionData {
    let ix = &trace.events;
    let base = filter::group_start(ix, Some(group)).unwrap_or(0.0);
    let kinds: Vec<Option<Kind>> = ix.names.iter().map(|n| kind_of(n)).collect();
    let mut rows: HashMap<Kind, Vec<u32>> = HashMap::new();
    let mut last = None;
    let mut last_packet = None;
    let mut warnings = Warnings::default();
    for row in 0..ix.len() {
        if ix.group[row] != group {
            continue;
        }
        // Two finite times far apart (-1e308, 1e308) differ by infinity; such
        // an event cannot be placed on the time axis.
        if !(ix.time_ms[row] - base).is_finite() {
            warnings.add(WarningKind::RelativeTimeOverflow, Some(ix.offset[row]));
            continue;
        }
        last = Some(row);
        if let Some(k) = kinds.get(ix.name[row] as usize).copied().flatten() {
            if matches!(k, Kind::Sent | Kind::Received | Kind::Acked) {
                last_packet = Some(row);
            }
            rows.entry(k).or_default().push(row as u32);
        }
    }
    // The view ends at the last packet, as in qvis (spec §6.3); a group
    // without packets ends at its last event.
    let last = last_packet.or(last);
    let rows_of = |k: Kind| rows.get(&k).map_or(&[][..], Vec::as_slice);
    let x_of = |row: u32| ix.time_ms[row as usize] - base;
    let offset_of = |row: u32| Some(ix.offset[row as usize]);
    let path_of = |row: u32| ix.path_id(row as usize);
    let mut d = CongestionData {
        end_ms: last.map_or(0.0, |r| ix.time_ms[r] - base),
        warnings,
        ..Default::default()
    };
    let w = &mut d.warnings;

    // Pass 1: packet_sent.
    let mut sent: Vec<SentPacket> = Vec::new();
    let mut keyed: HashMap<PathKey, Vec<(u64, u32)>> = HashMap::new();
    each::<Sent>(file, trace, rows_of(Kind::Sent), |row, p| match p {
        Parsed::Ok(s) => {
            let Some(h) = s.header else {
                w.add(WarningKind::PacketHeaderMissing, offset_of(row));
                return;
            };
            let len = s.raw.as_ref().and_then(RawInfo::length);
            if len.is_none() {
                w.add(WarningKind::NoRawLength, offset_of(row));
            }
            if let (Some(space), Some(pn)) = (
                PacketNumberSpace::of_packet_type(&h.packet_type),
                h.packet_number,
            ) {
                let i = sent.len() as u32;
                keyed
                    .entry((space, path_of(row)))
                    .or_default()
                    .push((pn.0, i));
            }
            sent.push(SentPacket {
                x: x_of(row),
                row,
                len,
                mtu: s.is_mtu_probe_packet.unwrap_or(false),
            });
        }
        Parsed::NoData => {}
        Parsed::Malformed => w.add(WarningKind::MalformedEventData, offset_of(row)),
    });
    d.y_is_bytes = !sent.is_empty() && sent.iter().all(|s| s.len.is_some());
    let mut total = 0.0;
    let sent_y: Vec<f64> = sent
        .iter()
        .map(|s| {
            total += if d.y_is_bytes {
                s.len.unwrap_or(0) as f64
            } else {
                1.0
            };
            total
        })
        .collect();
    let mut spaces: HashMap<PathKey, Space> = keyed
        .into_iter()
        .map(|(k, pairs)| (k, Space::new(pairs, &sent)))
        .collect();

    // Pass 2a: acks. packets_acked when the group has any (quic-events-14
    // §5.9), else the ack and path_ack frames of packet_received.
    let mut acked: Vec<([f64; 2], u32)> = Vec::new();
    let mut newly = Vec::new();
    // `positions` gives the ranges of positions in the space's sorted packet
    // numbers to ack, in order.
    let mut ack = |row: u32, key: PathKey, positions: &dyn Fn(&Space) -> Vec<Range<usize>>| {
        let Some(space) = spaces.get_mut(&key) else {
            return;
        };
        newly.clear();
        for r in positions(space) {
            space.ack(r, x_of(row), &mut newly);
        }
        for &i in &newly {
            acked.push(([x_of(row), sent_y[i as usize]], row));
        }
    };
    if !rows_of(Kind::Acked).is_empty() {
        each::<Acked>(file, trace, rows_of(Kind::Acked), |row, p| match p {
            Parsed::Ok(a) => {
                let space = match a.packet_number_space.as_deref() {
                    None => Some(PacketNumberSpace::ApplicationData),
                    Some(name) => PacketNumberSpace::from_name(name),
                };
                let (Some(space), Some(pns)) = (space, a.packet_numbers) else {
                    return;
                };
                // `[+ uint64]` (quic-events-14 §5.9): at least one number.
                if pns.is_empty() {
                    w.add(WarningKind::MalformedEventData, offset_of(row));
                    return;
                }
                // multipath-00 §6: path_id is the path of the acked packets.
                ack(row, (space, path_of(row)), &|s: &Space| {
                    pns.iter()
                        .filter_map(|pn| s.position(pn.0))
                        .map(|pos| pos..pos + 1)
                        .collect()
                });
            }
            Parsed::NoData => {}
            Parsed::Malformed => w.add(WarningKind::MalformedEventData, offset_of(row)),
        });
    } else {
        each::<Received>(file, trace, rows_of(Kind::Received), |row, p| match p {
            Parsed::Ok(r) => {
                let Some(h) = r.header else {
                    w.add(WarningKind::PacketHeaderMissing, offset_of(row));
                    return;
                };
                for raw in r.frames.into_iter().flatten() {
                    // An ack frame acks the space of the packet carrying it, on
                    // that packet's path; a path_ack frame names its path, in
                    // the application data space (multipath-00 §8.1).
                    let (key, ranges) = match Frame::decode(raw) {
                        Ok(Frame::Other) => continue,
                        Ok(Frame::Ack(ranges)) => {
                            match PacketNumberSpace::of_packet_type(&h.packet_type) {
                                Some(space) => ((space, path_of(row)), ranges),
                                None => continue,
                            }
                        }
                        Ok(Frame::PathAck(p, ranges)) => {
                            ((PacketNumberSpace::ApplicationData, Some(p)), ranges)
                        }
                        Err(()) => {
                            w.add(WarningKind::MalformedEventData, offset_of(row));
                            continue;
                        }
                    };
                    let ranges_present = ranges.is_some();
                    let ranges = ranges.unwrap_or_default();
                    // `acked_ranges` is `[+ AckRange]` (quic-events-14 §8.13.3,
                    // multipath-00 §8.1) when present.
                    if ranges_present && ranges.is_empty() {
                        w.add(WarningKind::MalformedEventData, offset_of(row));
                        continue;
                    }
                    for r in &ranges {
                        if r.is_inverted() {
                            w.add(WarningKind::InvertedAckRange, offset_of(row));
                        }
                    }
                    ack(row, key, &|s: &Space| {
                        ranges.iter().map(|r| r.positions(&s.pns)).collect()
                    });
                }
            }
            Parsed::NoData => {}
            Parsed::Malformed => w.add(WarningKind::MalformedEventData, offset_of(row)),
        });
    }
    let (pts, rows): (Vec<_>, Vec<_>) = acked.into_iter().unzip();
    d.acked = Series::new(pts, rows);

    // Pass 2b: losses, placed at the lost packet's send (spec §6.3).
    let mut lost: Vec<([f64; 2], u32)> = Vec::new();
    let mut lost_mtu: Vec<([f64; 2], u32)> = Vec::new();
    let mut unplaced = 0;
    each::<Lost>(file, trace, rows_of(Kind::Lost), |row, p| match p {
        Parsed::Ok(l) => {
            if l.trigger
                .as_deref()
                .is_some_and(|t| !LOSS_TRIGGERS.contains(&t))
            {
                w.add(WarningKind::LossTrigger, offset_of(row));
            }
            let placed = l.header.and_then(|h| {
                let space = PacketNumberSpace::of_packet_type(&h.packet_type)?;
                let pn = h.packet_number?.0;
                let s = spaces.get(&(space, path_of(row)))?;
                s.position(pn).map(|pos| s.sent[pos] as usize)
            });
            let Some(i) = placed else {
                unplaced += 1;
                return;
            };
            let point = ([sent[i].x, sent_y[i]], row);
            if l.is_mtu_probe_packet.unwrap_or(false) || sent[i].mtu {
                lost_mtu.push(point);
            } else {
                lost.push(point);
            }
        }
        Parsed::NoData => {}
        Parsed::Malformed => w.add(WarningKind::MalformedEventData, offset_of(row)),
    });
    d.unplaced_losses = unplaced;
    d.lost = sorted_series(lost);
    d.lost_mtu = sorted_series(lost_mtu);

    // Pass 2c: recovery metrics, as step lines.
    let mut steps: [Vec<([f64; 2], u32)>; 7] = Default::default();
    each::<Metrics>(file, trace, rows_of(Kind::Metrics), |row, p| match p {
        Parsed::Ok(m) => {
            let x = x_of(row);
            // Later updates stay in the Events tab (spec §6.3): the last value
            // up to the view's end holds until the end.
            if x > d.end_ms {
                return;
            }
            let uint = |v: Option<Uint64>| v.map(|n| n.0 as f64);
            let values = [
                uint(m.congestion_window),
                uint(m.bytes_in_flight),
                uint(m.ssthresh),
                m.min_rtt,
                m.smoothed_rtt,
                m.latest_rtt,
                m.rtt_variance,
            ];
            for (series, v) in steps.iter_mut().zip(values) {
                if let Some(v) = v {
                    series.push(([x, v], row));
                }
            }
        }
        Parsed::NoData => {}
        Parsed::Malformed => w.add(WarningKind::MalformedEventData, offset_of(row)),
    });
    let [
        cwnd,
        bif,
        ssthresh,
        min_rtt,
        smoothed_rtt,
        latest_rtt,
        rtt_variance,
    ] = steps.map(|s| step_series(s, d.end_ms));
    (d.cwnd, d.bytes_in_flight, d.ssthresh) = (cwnd, bif, ssthresh);
    (d.min_rtt, d.smoothed_rtt, d.latest_rtt, d.rtt_variance) =
        (min_rtt, smoothed_rtt, latest_rtt, rtt_variance);

    // Pass 2d: congestion states, as bands.
    let mut states: Vec<StateBand> = Vec::new();
    each::<State>(file, trace, rows_of(Kind::State), |row, p| match p {
        // A state change after the view's end is not drawn (spec §6.3).
        Parsed::Ok(_) if x_of(row) > d.end_ms => {}
        Parsed::Ok(s) => states.push(StateBand {
            start_ms: x_of(row),
            end_ms: d.end_ms,
            state: s.new,
            row,
        }),
        Parsed::NoData => {}
        Parsed::Malformed => w.add(WarningKind::MalformedEventData, offset_of(row)),
    });
    for i in 1..states.len() {
        states[i - 1].end_ms = states[i].start_ms;
    }
    d.states = states;

    let (pts, rows): (Vec<_>, Vec<_>) = sent
        .iter()
        .zip(&sent_y)
        .map(|(s, &y)| ([s.x, y], s.row))
        .unzip();
    d.sent = Series::new(pts, rows);
    d
}

/// A series from points in any x order (stable by x).
fn sorted_series(mut v: Vec<([f64; 2], u32)>) -> Series {
    v.sort_by(|a, b| a.0[0].total_cmp(&b.0[0]));
    let (pts, rows) = v.into_iter().unzip();
    Series::new(pts, rows)
}

/// A step line: each value holds until the next update, the last one until
/// `end` (spec §6.3). Values `(x0, v0), (x1, v1)` become
/// `(x0, v0), (x1, v0), (x1, v1), (end, v1)`.
fn step_series(v: Vec<([f64; 2], u32)>, end: f64) -> Series {
    let mut pts = Vec::with_capacity(2 * v.len());
    let mut rows = Vec::with_capacity(2 * v.len());
    for (i, &([x, y], row)) in v.iter().enumerate() {
        pts.push([x, y]);
        rows.push(row);
        let until = v.get(i + 1).map_or(end.max(x), |next| next.0[0]);
        pts.push([until, y]);
        rows.push(row);
    }
    Series::new(pts, rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{TraceEntry, load_bytes};

    const HEADER: &str = r#""file_schema": "urn:ietf:params:qlog:file:contained", "serialization_format": "application/qlog+json""#;

    /// A one-trace file whose events are the given JSON objects.
    fn file(events: &[&str]) -> LoadedFile {
        let s = format!(
            r#"{{{HEADER}, "traces": [{{"event_schemas": ["urn:ietf:params:qlog:events:quic"], "events": [{}]}}]}}"#,
            events.join(",")
        );
        load_bytes(s.into_bytes()).unwrap()
    }

    fn derive0(f: &LoadedFile) -> CongestionData {
        let TraceEntry::Trace(t) = &f.traces[0] else {
            panic!("TraceError")
        };
        derive(f, t, 0)
    }

    fn sent(t: f64, ty: &str, pn: u64, len: u64) -> String {
        format!(
            r#"{{"time": {t}, "name": "quic:packet_sent", "data": {{"header": {{"packet_type": "{ty}", "packet_number": {pn}}}, "raw": {{"length": {len}}}}}}}"#
        )
    }

    fn recv_ack(t: f64, ty: &str, ranges: &str) -> String {
        format!(
            r#"{{"time": {t}, "name": "quic:packet_received", "data": {{"header": {{"packet_type": "{ty}", "packet_number": 0}}, "frames": [{{"frame_type": "ack", "acked_ranges": {ranges}}}]}}}}"#
        )
    }

    #[test]
    fn overflowing_relative_times_do_not_panic() {
        let s = format!(
            r#"{{{HEADER}, "traces": [{{"common_fields": {{"time_format": "relative_to_previous_event"}}, "event_schemas": ["urn:ietf:params:qlog:events:quic"], "events": [{},{},{}]}}]}}"#,
            sent(1e308, "initial", 0, 100),
            sent(1e308, "initial", 1, 100).replace(r#""name""#, r#""group_id": "b", "name""#),
            sent(0.0, "initial", 2, 100).replace(r#""name""#, r#""group_id": "b", "name""#),
        );
        let f = load_bytes(s.into_bytes()).unwrap();
        let TraceEntry::Trace(t) = &f.traces[0] else {
            panic!("TraceError")
        };
        for g in 0..2 {
            let d = derive(&f, t, g);
            assert!(d.sent.pts.iter().all(|p| p[0].is_finite()));
        }
    }

    #[test]
    fn infinite_relative_times_are_skipped() {
        // The base is -1e308, so the event at 1e308 is 2e308 (inf) after it.
        let f = file(&[
            &sent(-1e308, "initial", 0, 100),
            &sent(0.0, "initial", 1, 100),
            &sent(1e308, "initial", 2, 100),
            &recv_ack(1e308, "initial", "[[0,1]]"),
        ]);
        let d = derive0(&f);
        assert!(d.end_ms.is_finite());
        assert!(d.acked.pts.is_empty());
        assert_eq!(d.warnings.count(WarningKind::RelativeTimeOverflow), 2);
        assert_eq!(d.warnings.count(WarningKind::TimeNotFinite), 0);
        assert_eq!(d.sent.pts.len(), 2);
        assert!(d.sent.pts.iter().all(|p| p[0].is_finite()));
    }

    fn ys(s: &Series) -> Vec<f64> {
        s.pts.iter().map(|p| p[1]).collect()
    }

    fn xs(s: &Series) -> Vec<f64> {
        s.pts.iter().map(|p| p[0]).collect()
    }

    #[test]
    fn sent_bytes_accumulate_and_acks_match_their_space() {
        let f = file(&[
            &sent(10.0, "initial", 0, 1200),
            &sent(11.0, "1RTT", 0, 100),
            &sent(12.0, "1RTT", 1, 50),
            // Acks 1RTT 0..1; the Initial #0 is in another space.
            &recv_ack(20.0, "1RTT", "[[0, 1]]"),
            // Acks again (first ack only) and acks Initial #0.
            &recv_ack(21.0, "1RTT", "[[1]]"),
            &recv_ack(22.0, "initial", r#"[["0"]]"#),
        ]);
        let d = derive0(&f);
        assert!(d.y_is_bytes);
        assert_eq!(xs(&d.sent), vec![0.0, 1.0, 2.0]);
        assert_eq!(ys(&d.sent), vec![1200.0, 1300.0, 1350.0]);
        assert_eq!(d.sent.rows, vec![0, 1, 2]);
        assert_eq!(xs(&d.acked), vec![10.0, 10.0, 12.0]);
        assert_eq!(ys(&d.acked), vec![1300.0, 1350.0, 1200.0]);
        assert_eq!(d.acked.rows, vec![3, 3, 5]);
        assert!(d.warnings.is_empty(), "{:?}", d.warnings);
        assert_eq!(d.end_ms, 12.0);
    }

    #[test]
    fn huge_unordered_and_inverted_ranges() {
        let f = file(&[
            &sent(0.0, "1RTT", 3, 10),
            &sent(1.0, "1RTT", 7, 10),
            &sent(2.0, "1RTT", 9, 10),
            &recv_ack(5.0, "1RTT", "[[9], [10, 5], [0, 1000000000000]]"),
            // Sent after the ack: the huge range does not cover it.
            &sent(6.0, "1RTT", 11, 10),
            &recv_ack(7.0, "1RTT", "[[0, 1000000000000]]"),
        ]);
        let d = derive0(&f);
        // [9] first, then the huge range acks 3 and 7; [10, 5] is ignored.
        // The second ack acks only #11, the one packet not acked yet.
        assert_eq!(ys(&d.acked), vec![30.0, 10.0, 20.0, 40.0]);
        assert_eq!(xs(&d.acked), vec![5.0, 5.0, 5.0, 7.0]);
        assert_eq!(d.warnings.count(WarningKind::InvertedAckRange), 1);
    }

    #[test]
    fn packets_acked_replaces_ack_frames_when_present() {
        let f = file(&[
            &sent(0.0, "handshake", 4, 10),
            &sent(1.0, "1RTT", 4, 20),
            &recv_ack(2.0, "1RTT", "[[4]]"),
            // Default space is application_data (quic-events-14 §5.9).
            r#"{"time": 3, "name": "quic:packets_acked", "data": {"packet_numbers": [4, 99]}}"#,
            r#"{"time": 4, "name": "quic:packets_acked", "data": {"packet_number_space": "handshake", "packet_numbers": ["4"]}}"#,
            r#"{"time": 5, "name": "quic:packets_acked", "data": {"packet_number_space": "no_such_space", "packet_numbers": [4]}}"#,
            r#"{"time": 6, "name": "quic:packets_acked", "data": {}}"#,
        ]);
        let d = derive0(&f);
        assert_eq!(xs(&d.acked), vec![3.0, 4.0]);
        assert_eq!(ys(&d.acked), vec![30.0, 10.0]);
        assert!(d.warnings.is_empty(), "{:?}", d.warnings);
    }

    #[test]
    fn path_id_is_part_of_the_key_and_absent_is_not_path_0() {
        let f = file(&[
            r#"{"time": 0, "name": "quic:packet_sent", "path_id": 1, "data": {"header": {"packet_type": "1RTT", "packet_number": 5}, "raw": {"length": 10}}}"#,
            r#"{"time": 1, "name": "quic:packet_sent", "data": {"header": {"packet_type": "1RTT", "packet_number": 5}, "raw": {"length": 20}}}"#,
            // On path 0: matches neither.
            r#"{"time": 2, "name": "quic:packet_received", "path_id": 0, "data": {"header": {"packet_type": "1RTT"}, "frames": [{"frame_type": "ack", "acked_ranges": [[5]]}]}}"#,
            // A path_ack names path 1 (multipath-00 §8.1).
            r#"{"time": 3, "name": "quic:packet_received", "path_id": 0, "data": {"header": {"packet_type": "1RTT"}, "frames": [{"frame_type": "path_ack", "path_id": 1, "acked_ranges": [[5]]}]}}"#,
            // No path_id: the absent-path packet.
            &recv_ack(4.0, "1RTT", "[[5]]"),
        ]);
        let d = derive0(&f);
        assert_eq!(xs(&d.acked), vec![3.0, 4.0]);
        assert_eq!(ys(&d.acked), vec![10.0, 30.0]);
    }

    #[test]
    fn path_ack_without_path_id_warns_and_acks_nothing() {
        // multipath-00 §8.1: path_id is required in PathAckFields.
        let f = file(&[
            &sent(1.0, "1RTT", 0, 10),
            r#"{"time": 2, "name": "quic:packet_received", "data": {"header": {"packet_type": "1RTT"}, "frames": [{"frame_type": "path_ack", "acked_ranges": [[0, 0]]}]}}"#,
        ]);
        let d = derive0(&f);
        assert_eq!(d.warnings.count(WarningKind::MalformedEventData), 1);
        assert!(d.acked.pts.is_empty());
    }

    #[test]
    fn losses_are_placed_at_their_send_or_counted_unplaced() {
        let f = file(&[
            &sent(0.0, "1RTT", 0, 100),
            &sent(1.0, "1RTT", 1, 100),
            r#"{"time": 2, "name": "quic:packet_sent", "data": {"header": {"packet_type": "1RTT", "packet_number": 2}, "raw": {"length": 1500}, "is_mtu_probe_packet": true}}"#,
            r#"{"time": 5, "name": "quic:packet_lost", "data": {"header": {"packet_type": "1RTT", "packet_number": 1}, "trigger": "time_threshold"}}"#,
            r#"{"time": 6, "name": "quic:packet_lost", "data": {"header": {"packet_type": "1RTT", "packet_number": 0}, "trigger": "timer"}}"#,
            r#"{"time": 7, "name": "quic:packet_lost", "data": {"header": {"packet_type": "1RTT", "packet_number": 2}}}"#,
            r#"{"time": 8, "name": "quic:packet_lost", "data": {"trigger": "pto_expired"}}"#,
            r#"{"time": 9, "name": "quic:packet_lost", "data": {"header": {"packet_type": "1RTT", "packet_number": 77}}}"#,
            r#"{"time": 9, "name": "quic:packet_lost", "data": {"header": {"packet_type": "1RTT"}}}"#,
        ]);
        let d = derive0(&f);
        // Sorted by send time, not by loss time.
        assert_eq!(d.lost.pts, vec![[0.0, 100.0], [1.0, 200.0]]);
        assert_eq!(d.lost.rows, vec![4, 3]);
        assert_eq!(d.lost_mtu.pts, vec![[2.0, 1700.0]]);
        assert_eq!(d.unplaced_losses, 3);
        // "timer" is not a quic-events-14 §7.4 trigger.
        assert_eq!(d.warnings.count(WarningKind::LossTrigger), 1);
    }

    #[test]
    fn metrics_become_step_lines_to_the_last_event() {
        let f = file(&[
            r#"{"time": 100, "name": "quic:recovery_metrics_updated", "data": {"congestion_window": 1000, "smoothed_rtt": 25.5, "pacing_rate": 9}}"#,
            r#"{"time": 104, "name": "quic:recovery_metrics_updated", "data": {"congestion_window": "500", "bytes_in_flight": 70}}"#,
            r#"{"time": 110, "name": "quic:other", "data": {}}"#,
        ]);
        let d = derive0(&f);
        assert_eq!(
            d.cwnd.pts,
            vec![[0.0, 1000.0], [4.0, 1000.0], [4.0, 500.0], [10.0, 500.0]]
        );
        assert_eq!(d.cwnd.rows, vec![0, 0, 1, 1]);
        assert_eq!(d.bytes_in_flight.pts, vec![[4.0, 70.0], [10.0, 70.0]]);
        assert_eq!(d.smoothed_rtt.pts, vec![[0.0, 25.5], [10.0, 25.5]]);
        assert!(d.ssthresh.is_empty() && d.min_rtt.is_empty() && d.sent.is_empty());
        assert!(!d.is_empty());
    }

    #[test]
    fn congestion_states_become_bands() {
        let f = file(&[
            r#"{"time": 0, "name": "quic:congestion_state_updated", "data": {"new": "slow_start"}}"#,
            r#"{"time": 3, "name": "quic:congestion_state_updated", "data": {"old": "slow_start", "new": "65539", "trigger": "x"}}"#,
            r#"{"time": 8, "name": "quic:other", "data": {}}"#,
        ]);
        let d = derive0(&f);
        assert_eq!(
            d.states,
            vec![
                StateBand {
                    start_ms: 0.0,
                    end_ms: 3.0,
                    state: "slow_start".into(),
                    row: 0
                },
                StateBand {
                    start_ms: 3.0,
                    end_ms: 8.0,
                    state: "65539".into(),
                    row: 1
                },
            ]
        );
    }

    #[test]
    fn missing_lengths_fall_back_to_packet_counts() {
        let f = file(&[
            &sent(0.0, "1RTT", 0, 100),
            r#"{"time": 1, "name": "quic:packet_sent", "data": {"header": {"packet_type": "1RTT", "packet_number": 1}}}"#,
            r#"{"time": 2, "name": "quic:packet_sent", "data": {"header": {"packet_type": "1RTT", "packet_number": 2}, "raw": {"data": "0a0b"}}}"#,
        ]);
        let d = derive0(&f);
        assert!(!d.y_is_bytes);
        assert_eq!(ys(&d.sent), vec![1.0, 2.0, 3.0]);
        assert_eq!(d.warnings.count(WarningKind::NoRawLength), 1);
    }

    #[test]
    fn bad_data_is_skipped_with_a_warning_and_missing_headers_are_named() {
        let f = file(&[
            // header is required (quic-events-14 §5.5, §5.6).
            r#"{"time": 0, "name": "quic:packet_sent", "data": {"raw": {"length": 5}}}"#,
            r#"{"time": 1, "name": "quic:packet_received", "data": {"frames": []}}"#,
            // Wrong types: skipped for this view (spec §5.8).
            r#"{"time": 2, "name": "quic:packet_sent", "data": {"header": {"packet_type": 7}}}"#,
            r#"{"time": 3, "name": "quic:recovery_metrics_updated", "data": {"congestion_window": -1}}"#,
            r#"{"time": 4, "name": "quic:packet_received", "data": {"header": {"packet_type": "1RTT"}, "frames": [{"frame_type": "ack", "acked_ranges": [[1, 2, 3]]}]}}"#,
            r#"{"time": 5, "name": "quic:congestion_state_updated", "data": {"old": "a"}}"#,
            // No data at all: the index warned already.
            r#"{"time": 6, "name": "quic:packet_lost"}"#,
            &sent(7.0, "1RTT", 0, 10),
        ]);
        let d = derive0(&f);
        assert_eq!(d.warnings.count(WarningKind::PacketHeaderMissing), 2);
        assert_eq!(d.warnings.count(WarningKind::MalformedEventData), 4);
        assert_eq!(d.warnings.total(), 6);
        assert_eq!(d.sent.pts, vec![[7.0, 10.0]]);
        assert!(d.cwnd.is_empty() && d.states.is_empty());
        assert_eq!(d.unplaced_losses, 0);
    }

    #[test]
    fn only_the_chosen_group_is_derived_and_times_start_at_its_first_event() {
        let f = file(&[
            r#"{"time": 1, "name": "quic:packet_sent", "group_id": "b", "data": {"header": {"packet_type": "1RTT", "packet_number": 0}, "raw": {"length": 7}}}"#,
            r#"{"time": 5, "name": "quic:packet_sent", "group_id": "a", "data": {"header": {"packet_type": "1RTT", "packet_number": 0}, "raw": {"length": 9}}}"#,
            r#"{"time": 9, "name": "quic:packet_sent", "group_id": "a", "data": {"header": {"packet_type": "1RTT", "packet_number": 1}, "raw": {"length": 9}}}"#,
        ]);
        let TraceEntry::Trace(t) = &f.traces[0] else {
            panic!()
        };
        let a = t.groups.iter().position(|g| g == "a").unwrap() as u32;
        let d = derive(&f, t, a);
        assert_eq!(d.sent.pts, vec![[0.0, 9.0], [4.0, 18.0]]);
        assert_eq!(d.end_ms, 4.0);
        let empty = derive(&f, t, 0);
        assert!(empty.is_empty());
    }

    #[test]
    fn the_view_ends_at_the_last_packet_not_at_a_later_log_line() {
        let f = file(&[
            r#"{"time": 0, "name": "quic:congestion_state_updated", "data": {"new": "slow_start"}}"#,
            r#"{"time": 1, "name": "quic:recovery_metrics_updated", "data": {"congestion_window": 1000}}"#,
            &sent(3.0, "1RTT", 0, 10),
            &recv_ack(5.0, "1RTT", "[[0]]"),
            r#"{"time": 40, "name": "loglevel:info", "data": {}}"#,
        ]);
        let d = derive0(&f);
        assert_eq!(d.end_ms, 5.0);
        assert_eq!(d.cwnd.pts.last(), Some(&[5.0, 1000.0]));
        assert_eq!(d.states.last().map(|b| b.end_ms), Some(5.0));
    }

    #[test]
    fn a_group_without_packets_ends_at_its_last_event() {
        let f = file(&[
            r#"{"time": 0, "name": "quic:recovery_metrics_updated", "data": {"congestion_window": 1}}"#,
            r#"{"time": 9, "name": "quic:recovery_metrics_updated", "data": {"congestion_window": 2}}"#,
        ]);
        assert_eq!(derive0(&f).end_ms, 9.0);
    }

    #[test]
    fn extension_frames_do_not_fail_the_packet() {
        // quic-events-14 §8.13, Figure 53: `$QuicFrame /= { * text => any }`.
        let f = file(&[
            &sent(1.0, "1RTT", 0, 10),
            r#"{"time": 2, "name": "quic:packet_received", "data": {"header": {"packet_type": "1RTT"}, "frames": [
                {"custom": 1},
                {"frame_type": "x:ext", "path_id": "wifi", "acked_ranges": "x"},
                {"frame_type": 7, "acked_ranges": 3},
                {"acked_ranges": [[0, 0]], "frame_type": "ack"}
            ]}}"#,
        ]);
        let d = derive0(&f);
        assert!(d.warnings.is_empty(), "{:?}", d.warnings);
        assert_eq!(ys(&d.acked), vec![10.0]);
    }

    #[test]
    fn bad_frames_warn_once_each_and_the_good_ack_still_counts() {
        let f = file(&[
            &sent(1.0, "1RTT", 0, 10),
            r#"{"time": 2, "name": "quic:packet_received", "data": {"header": {"packet_type": "1RTT"}, "frames": [
                5,
                {"frame_type": "ack", "acked_ranges": [[1, 2, 3]]},
                {"frame_type": "ack", "acked_ranges": [[0]]}
            ]}}"#,
        ]);
        let d = derive0(&f);
        assert_eq!(d.warnings.count(WarningKind::MalformedEventData), 2);
        assert_eq!(d.warnings.total(), 2);
        assert_eq!(ys(&d.acked), vec![10.0]);
    }

    #[test]
    fn empty_non_empty_arrays_are_warned() {
        // quic-events-14 §5.9 `[+ uint64]`, §8.13.3 and multipath-00 §8.1
        // `[+ AckRange]`; main-schema-15 §1.2: minimum size of 1 element.
        let f = file(&[
            &sent(1.0, "1RTT", 0, 10),
            r#"{"time": 2, "name": "quic:packets_acked", "data": {"packet_numbers": []}}"#,
        ]);
        let d = derive0(&f);
        assert_eq!(d.warnings.count(WarningKind::MalformedEventData), 1);
        assert_eq!(d.warnings.total(), 1);
        let f = file(&[
            &sent(1.0, "1RTT", 0, 10),
            &recv_ack(2.0, "1RTT", "[]"),
            r#"{"time": 3, "name": "quic:packet_received", "data": {"header": {"packet_type": "1RTT"}, "frames": [{"frame_type": "path_ack", "path_id": 0, "acked_ranges": []}]}}"#,
        ]);
        let d = derive0(&f);
        assert_eq!(d.warnings.count(WarningKind::MalformedEventData), 2);
        assert_eq!(d.warnings.total(), 2);
    }

    #[test]
    fn metrics_and_states_after_the_view_end_are_not_drawn() {
        // spec §6.3: the last value holds until the view's end; later events
        // stay in the Events tab.
        let f = file(&[
            &sent(0.0, "1RTT", 0, 10),
            r#"{"time": 1, "name": "quic:recovery_metrics_updated", "data": {"congestion_window": 1000, "min_rtt": 5}}"#,
            r#"{"time": 2, "name": "quic:congestion_state_updated", "data": {"new": "slow_start"}}"#,
            &sent(5.0, "1RTT", 1, 10),
            r#"{"time": 6, "name": "quic:recovery_metrics_updated", "data": {"congestion_window": 500000, "min_rtt": 9000}}"#,
            r#"{"time": 7, "name": "quic:congestion_state_updated", "data": {"new": "recovery"}}"#,
            r#"{"time": 8, "name": "quic:recovery_metrics_updated", "data": {"congestion_window": 600000}}"#,
        ]);
        let d = derive0(&f);
        assert_eq!(d.end_ms, 5.0);
        assert_eq!(d.cwnd.pts, vec![[1.0, 1000.0], [5.0, 1000.0]]);
        assert_eq!(d.min_rtt.pts, vec![[1.0, 5.0], [5.0, 5.0]]);
        assert_eq!(d.cwnd.y_range(), Some([1000.0, 1000.0]));
        assert_eq!(d.states.len(), 1);
        assert_eq!((d.states[0].start_ms, d.states[0].end_ms), (2.0, 5.0));
        assert!(d.warnings.is_empty());
    }
}
