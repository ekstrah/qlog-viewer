//! The wire image of one direction of one (trace, group) (spec §5.8, §5.9):
//! packets with their lengths and segments, and the frames inside them with
//! their sizes, including frames logged outside packet events; and the
//! HTTP/3 frames and stream types. The Streams and Packets views (spec §6.5,
//! §6.6) are built from it.

use std::collections::HashMap;
use std::ops::Range;

use serde::Deserialize;
use serde_json::value::RawValue;

use crate::LoadedFile;
use crate::congestion::{Decoded, Header, Parsed, each};
use crate::filter;
use crate::num::Uint64;
use crate::quic::{PacketNumberSpace, RawInfo, present};
use crate::trace::Trace;
use crate::warnings::{WarningKind, Warnings};

/// Every protected packet ends with a 16-byte AEAD tag, counted as a trailer
/// in its RawInfo lengths (quic-events-14 §1.2).
pub const AEAD_TAG: u64 = 16;

/// The half of a trace a view shows (spec §6.5, §6.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    Sent,
    Received,
}

impl Direction {
    /// `quic:packet_sent` (quic-events-14 §5.5) or `quic:packet_received` (§5.6).
    pub fn packet_event(self) -> &'static str {
        match self {
            Direction::Sent => "quic:packet_sent",
            Direction::Received => "quic:packet_received",
        }
    }

    /// `quic:frames_created` (quic-events-14 §5.14.1) or
    /// `quic:frames_parsed` (§5.14.2).
    pub fn frames_event(self) -> &'static str {
        match self {
            Direction::Sent => "quic:frames_created",
            Direction::Received => "quic:frames_parsed",
        }
    }

    /// `http3:frame_created` (h3-events-14 §3.5) or `http3:frame_parsed`
    /// (§3.6).
    pub fn h3_event(self) -> &'static str {
        match self {
            Direction::Sent => "http3:frame_created",
            Direction::Received => "http3:frame_parsed",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Direction::Sent => "sent",
            Direction::Received => "received",
        }
    }
}

/// PacketType (quic-events-14 §8.6, Figure 46). `$PacketType` is a socket:
/// another value is an `Extension`, whose name is `Wire::extensions[i]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PacketType {
    Initial,
    Handshake,
    ZeroRtt,
    OneRtt,
    Retry,
    VersionNegotiation,
    StatelessReset,
    Unknown,
    Extension(u32),
}

const PACKET_TYPES: [(&str, PacketType); 8] = [
    ("initial", PacketType::Initial),
    ("handshake", PacketType::Handshake),
    ("0RTT", PacketType::ZeroRtt),
    ("1RTT", PacketType::OneRtt),
    ("retry", PacketType::Retry),
    ("version_negotiation", PacketType::VersionNegotiation),
    ("stateless_reset", PacketType::StatelessReset),
    ("unknown", PacketType::Unknown),
];

impl PacketType {
    /// The `packet_type` value, with `extensions` for an extension's name.
    pub fn name(self, extensions: &[String]) -> &str {
        match self {
            PacketType::Extension(i) => extension(extensions, i),
            t => draft_name(&PACKET_TYPES, t),
        }
    }
}

/// The `frame_type` of a $QuicFrame: one of the 23 that quic-events-14
/// §8.13 defines (Figure 54, QuicBaseFrames), or an `Extension`, whose name
/// is `Wire::extensions[i]` (Figure 53 allows any frame). A `frame_type`
/// that is not a string is the extension named `?`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FrameType {
    Padding,
    Ping,
    Ack,
    ResetStream,
    ResetStreamAt,
    StopSending,
    Crypto,
    NewToken,
    Stream,
    MaxData,
    MaxStreamData,
    MaxStreams,
    DataBlocked,
    StreamDataBlocked,
    StreamsBlocked,
    NewConnectionId,
    RetireConnectionId,
    PathChallenge,
    PathResponse,
    ConnectionClose,
    HandshakeDone,
    Unknown,
    Datagram,
    Extension(u32),
}

/// quic-events-14 §8.13.1 to §8.13.23.
pub const FRAME_TYPES: [(&str, FrameType); 23] = [
    ("padding", FrameType::Padding),
    ("ping", FrameType::Ping),
    ("ack", FrameType::Ack),
    ("reset_stream", FrameType::ResetStream),
    ("reset_stream_at", FrameType::ResetStreamAt),
    ("stop_sending", FrameType::StopSending),
    ("crypto", FrameType::Crypto),
    ("new_token", FrameType::NewToken),
    ("stream", FrameType::Stream),
    ("max_data", FrameType::MaxData),
    ("max_stream_data", FrameType::MaxStreamData),
    ("max_streams", FrameType::MaxStreams),
    ("data_blocked", FrameType::DataBlocked),
    ("stream_data_blocked", FrameType::StreamDataBlocked),
    ("streams_blocked", FrameType::StreamsBlocked),
    ("new_connection_id", FrameType::NewConnectionId),
    ("retire_connection_id", FrameType::RetireConnectionId),
    ("path_challenge", FrameType::PathChallenge),
    ("path_response", FrameType::PathResponse),
    ("connection_close", FrameType::ConnectionClose),
    ("handshake_done", FrameType::HandshakeDone),
    ("unknown", FrameType::Unknown),
    ("datagram", FrameType::Datagram),
];

impl FrameType {
    /// The `frame_type` value, with `extensions` for an extension's name.
    pub fn name(self, extensions: &[String]) -> &str {
        match self {
            FrameType::Extension(i) => extension(extensions, i),
            t => draft_name(&FRAME_TYPES, t),
        }
    }
}

/// The `frame_type` of an $HTTP3Frame: one that h3-events-14 §4.2 defines
/// (Figure 13), or an `Extension`, whose name is `Wire::extensions[i]`
/// (Figure 12 allows any frame).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum H3FrameType {
    Data,
    Headers,
    CancelPush,
    Settings,
    PushPromise,
    Goaway,
    MaxPushId,
    Reserved,
    Unknown,
    PriorityUpdate,
    Origin,
    Extension(u32),
}

/// h3-events-14 §4.2.1 to §4.2.11.
pub const H3_FRAME_TYPES: [(&str, H3FrameType); 11] = [
    ("data", H3FrameType::Data),
    ("headers", H3FrameType::Headers),
    ("cancel_push", H3FrameType::CancelPush),
    ("settings", H3FrameType::Settings),
    ("push_promise", H3FrameType::PushPromise),
    ("goaway", H3FrameType::Goaway),
    ("max_push_id", H3FrameType::MaxPushId),
    ("reserved", H3FrameType::Reserved),
    ("unknown", H3FrameType::Unknown),
    ("priority_update", H3FrameType::PriorityUpdate),
    ("origin", H3FrameType::Origin),
];

impl H3FrameType {
    /// The `frame_type` value, with `extensions` for an extension's name.
    pub fn name(self, extensions: &[String]) -> &str {
        match self {
            H3FrameType::Extension(i) => extension(extensions, i),
            t => draft_name(&H3_FRAME_TYPES, t),
        }
    }
}

/// $HTTP3StreamType (h3-events-14 §3.3, Figure 4). It is a socket: another
/// value is an `Extension`, whose name is `Wire::extensions[i]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamType {
    Request,
    Control,
    Push,
    Reserved,
    Unknown,
    QpackEncode,
    QpackDecode,
    Extension(u32),
}

const STREAM_TYPES: [(&str, StreamType); 7] = [
    ("request", StreamType::Request),
    ("control", StreamType::Control),
    ("push", StreamType::Push),
    ("reserved", StreamType::Reserved),
    ("unknown", StreamType::Unknown),
    ("qpack_encode", StreamType::QpackEncode),
    ("qpack_decode", StreamType::QpackDecode),
];

/// The name of a type the draft defines, from its `table`.
fn draft_name<T: PartialEq>(table: &[(&'static str, T)], t: T) -> &'static str {
    table
        .iter()
        .find(|(_, d)| *d == t)
        .map_or("?", |(name, _)| name)
}

/// An extension type's name.
fn extension(extensions: &[String], i: u32) -> &str {
    extensions.get(i as usize).map_or("?", String::as_str)
}

/// How a packet's bytes divide into segments (spec §5.9, §6.6): `head`, then
/// `payload`, then the [`AEAD_TAG`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Split {
    /// The bytes before the payload: the whole header, or only the packet
    /// number when `prefix_missing`.
    pub head: u64,
    pub payload: u64,
    /// An Initial, Handshake or 0-RTT packet with `raw.length`, which holds
    /// the header's Length field, the packet number plus the payload
    /// (quic-events-14 §8.8): the long-header bytes before the packet number
    /// are not logged.
    pub prefix_missing: bool,
}

/// One `packet_sent` or `packet_received` of the direction.
#[derive(Debug, Clone, PartialEq)]
pub struct WirePacket {
    /// The event's index row in its trace.
    pub row: u32,
    /// ms since the group's first event (spec §5.6).
    pub t: f64,
    pub packet_type: PacketType,
    pub number: Option<u64>,
    /// Absent is not path 0 (multipath-00 §6).
    pub path_id: Option<u32>,
    /// `raw.length`, else derived from `raw.data` (main-schema-15 §11.4).
    /// None leaves the packet out of the Packets view (spec §6.6).
    pub length: Option<u64>,
    pub split: Option<Split>,
    /// The packet's frames, an index range into `Wire::frames`.
    pub frames: Range<u32>,
}

/// One frame of a packet.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WireFrame {
    /// The event the frame was logged in.
    pub row: u32,
    pub frame_type: FrameType,
    /// Its size in the packet (spec §5.9), or None when it was not logged.
    pub size: Option<u64>,
}

/// What a STREAM frame (quic-events-14 §8.13.9) carries.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StreamPart {
    /// Index into `Wire::frames`.
    pub frame: u32,
    /// Index into `Wire::packets`.
    pub packet: u32,
    pub stream_id: u64,
    /// Defaults to 0.
    pub offset: u64,
    /// The data length: `raw.length`, the frame's Length field, never
    /// derived from `raw.data` (spec §5.9).
    pub length: Option<u64>,
    /// Defaults to false.
    pub fin: bool,
}

/// One `http3:frame_created` or `http3:frame_parsed`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct H3Frame {
    /// The event's index row in its trace.
    pub row: u32,
    pub stream_id: u64,
    pub frame_type: H3FrameType,
    /// `frame.raw.length`, else derived from `frame.raw.data`
    /// (main-schema-15 §11.4): the whole frame, header included
    /// (main-schema-15 §10).
    pub length: Option<u64>,
}

/// One direction of one (trace, group), in packet order: the index's row
/// order, which is time order (spec §5.6).
#[derive(Debug, Default)]
pub struct Wire {
    pub packets: Vec<WirePacket>,
    /// Every packet's frames, packet by packet.
    pub frames: Vec<WireFrame>,
    /// The STREAM frames, in the order of `frames`.
    pub streams: Vec<StreamPart>,
    /// The direction's HTTP/3 frames, in event row order.
    pub h3: Vec<H3Frame>,
    /// Whether the group has the direction's HTTP/3 frame event; the
    /// Packets view shows its h3 row only then (spec §6.6).
    pub has_h3: bool,
    /// Stream types from `http3:stream_type_set`, of either direction. The
    /// first event for a stream wins.
    pub stream_types: HashMap<u64, StreamType>,
    /// The names of extension types (the `Extension` variants).
    pub extensions: Vec<String>,
    /// Warnings found while deriving (spec §9.2).
    pub warnings: Warnings,
}

/// The event names the wire image reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Packet,
    Frames,
    H3,
    StreamType,
}

fn kind_of(name: &str, direction: Direction) -> Option<Kind> {
    if name == direction.packet_event() {
        Some(Kind::Packet)
    } else if name == direction.frames_event() {
        Some(Kind::Frames)
    } else if name == direction.h3_event() {
        Some(Kind::H3)
    } else if name == "http3:stream_type_set" {
        Some(Kind::StreamType)
    } else {
        None
    }
}

/// A type field's value: one the draft defines, or an extension's name.
enum Named<T> {
    Draft(T),
    Extension(String),
}

/// `name` looked up in a draft's `table` of types.
fn named<T: Copy>(table: &[(&str, T)], name: String) -> Named<T> {
    match table.iter().find(|(d, _)| *d == name) {
        Some(&(_, t)) => Named::Draft(t),
        None => Named::Extension(name),
    }
}

/// One frame, parsed (spec §5.8: in two stages, `frame_type` first).
struct Frame {
    name: Named<FrameType>,
    size: Option<u64>,
    stream: Option<(u64, u64, Option<u64>, bool)>,
    /// A CRYPTO frame without `raw.length`.
    crypto_no_length: bool,
    /// `frame_type` holds U+FFFD: bad bytes if the event was decoded lossily.
    replaced: bool,
}

/// A $QuicFrame's `frame_type` (quic-events-14 §8.13, Figure 53), read
/// alone, as raw JSON: any value is allowed.
#[derive(Deserialize)]
struct FrameHead {
    #[serde(default)]
    frame_type: Option<Box<RawValue>>,
}

/// StreamFrame (quic-events-14 §8.13.9, Figure 63): the fields read here.
#[derive(Deserialize)]
struct StreamFields {
    stream_id: Uint64,
    #[serde(default, deserialize_with = "present")]
    offset: Option<Uint64>,
    #[serde(default, deserialize_with = "present")]
    fin: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    raw: Option<RawInfo>,
}

/// Any other frame (quic-events-14 §8.13.1 to §8.13.23, or an extension):
/// only its `raw` (main-schema-15 §10, Figure 41).
#[derive(Deserialize)]
struct RawField {
    #[serde(default, deserialize_with = "present")]
    raw: Option<RawInfo>,
}

/// One element of a `frames` array: None when it is not a $QuicFrame
/// (quic-events-14 §8.13; not an object) or a field read here does not match
/// its definition. One bad frame never fails its packet.
struct FrameElem(Option<Frame>);

impl<'de> Deserialize<'de> for FrameElem {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = Box::<RawValue>::deserialize(d)?;
        Ok(FrameElem(frame(raw.get())))
    }
}

/// The first stage of decoding a frame (spec §5.8): its `frame_type` alone,
/// looked up in the draft's `table`. A `frame_type` that is not a string
/// names the extension `?`. Also whether the name holds U+FFFD. None when
/// `text` is not an object (an array would read as a struct's fields in
/// order), or names `frame_type` twice (main-schema-15 §11.3).
fn frame_type<T: Copy>(text: &str, table: &[(&str, T)]) -> Option<(Named<T>, bool)> {
    if !text.starts_with('{') {
        return None;
    }
    let head: FrameHead = serde_json::from_str(text).ok()?;
    let name = head
        .frame_type
        .and_then(|r| serde_json::from_str::<String>(r.get()).ok())
        .unwrap_or_else(|| "?".to_string());
    let replaced = name.contains('\u{FFFD}');
    Some((named(table, name), replaced))
}

/// Decodes one frame in two stages (spec §5.8), and sizes it (spec §5.9).
fn frame(text: &str) -> Option<Frame> {
    let (name, replaced) = frame_type(text, &FRAME_TYPES)?;
    let field = |raw: &Option<RawInfo>| raw.as_ref().and_then(|r| r.length).map(|n| n.0);
    let (size, stream, crypto_no_length) = match name {
        Named::Draft(FrameType::Stream) => {
            let s: StreamFields = serde_json::from_str(text).ok()?;
            let len = field(&s.raw);
            let part = (
                s.stream_id.0,
                s.offset.map_or(0, |n| n.0),
                len,
                s.fin.unwrap_or(false),
            );
            (len, Some(part), false)
        }
        _ => {
            let r: RawField = serde_json::from_str(text).ok()?;
            match name {
                // quic-events-14 §8.13.1: one PaddingFrame for the packet,
                // with the count of PADDING bytes in raw.payload_length.
                Named::Draft(FrameType::Padding) => (
                    r.raw.and_then(|r| r.payload_length).map(|n| n.0),
                    None,
                    false,
                ),
                // §8.13.7 and §8.13.23: raw.length is the Length field;
                // raw.data holds the whole frame. §8.13.7: "The length field
                // of the CRYPTO frame MUST be logged in the qlog raw.length
                // field."
                Named::Draft(t @ (FrameType::Crypto | FrameType::Datagram)) => {
                    let len = field(&r.raw);
                    (len, None, t == FrameType::Crypto && len.is_none())
                }
                _ => (r.raw.as_ref().and_then(RawInfo::length), None, false),
            }
        }
    };
    Some(Frame {
        name,
        size,
        stream,
        crypto_no_length,
        replaced,
    })
}

/// QUICPacketSent (quic-events-14 §5.5, Figure 14) and QUICPacketReceived
/// (§5.6, Figure 15): the fields read here. `header` is required; a missing
/// one is warned, not a parse failure, so the warning can name it.
#[derive(Deserialize)]
struct PacketData {
    #[serde(default, deserialize_with = "present")]
    header: Option<Header>,
    #[serde(default, deserialize_with = "present")]
    raw: Option<RawInfo>,
    #[serde(default, deserialize_with = "present")]
    frames: Option<Vec<FrameElem>>,
    /// Set when the event was decoded lossily (see `congestion::each`).
    #[serde(skip)]
    lossy: bool,
}

impl Decoded for PacketData {
    fn decoded_lossily(&mut self) {
        self.lossy = true;
    }
}

/// QUICFramesCreated (quic-events-14 §5.14.1, Figure 23) and
/// QUICFramesParsed (§5.14.2, Figure 24).
#[derive(Deserialize)]
struct FramesData {
    frames: Vec<FrameElem>,
    #[serde(default, deserialize_with = "present")]
    packet_numbers: Option<Vec<Uint64>>,
    /// Set when the event was decoded lossily (see `congestion::each`).
    #[serde(skip)]
    lossy: bool,
}

impl Decoded for FramesData {
    fn decoded_lossily(&mut self) {
        self.lossy = true;
    }
}

/// Packets in time order: (time, index into `Wire::packets`).
type ByTime = Vec<(f64, u32)>;

/// The packets a frames event can attach to.
#[derive(Default)]
struct Candidates {
    /// By packet number.
    by_number: HashMap<u64, ByTime>,
    /// By packet number and `path_id`, for the packets that have one.
    by_path: HashMap<(u64, u32), ByTime>,
}

impl Candidates {
    fn add(&mut self, number: u64, path_id: Option<u32>, t: f64, packet: u32) {
        self.by_number.entry(number).or_default().push((t, packet));
        if let Some(path) = path_id {
            self.by_path
                .entry((number, path))
                .or_default()
                .push((t, packet));
        }
    }

    /// The packet numbered `number` nearest to `t`, earlier or later; on a
    /// tie, the earlier one (spec §5.8). With `path_id`, only packets on
    /// that path.
    fn nearest(&self, number: u64, path_id: Option<u32>, t: f64) -> Option<u32> {
        let list = match path_id {
            Some(path) => self.by_path.get(&(number, path))?,
            None => self.by_number.get(&number)?,
        };
        let first_at = |time: f64| list.partition_point(|&(c, _)| c < time);
        let i = first_at(t);
        let later = list.get(i);
        // The first of the latest packets before `t`.
        let earlier = i
            .checked_sub(1)
            .and_then(|j| list.get(j))
            .and_then(|&(c, _)| list.get(first_at(c)));
        let best = match (earlier, later) {
            (Some(e), Some(l)) if t - e.0 <= l.0 - t => e,
            (_, Some(l)) => l,
            (e, None) => e?,
        };
        Some(best.1)
    }
}

/// An $HTTP3Frame (h3-events-14 §4.2, Figure 12), decoded in two stages
/// like a QUIC frame: its type, length and whether the type name holds
/// U+FFFD. None when it is not an object or its `raw` does not match
/// RawInfo.
struct H3Elem(Option<(Named<H3FrameType>, Option<u64>, bool)>);

impl<'de> Deserialize<'de> for H3Elem {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = Box::<RawValue>::deserialize(d)?;
        let decode = |text: &str| {
            let (name, replaced) = frame_type(text, &H3_FRAME_TYPES)?;
            let r: RawField = serde_json::from_str(text).ok()?;
            Some((name, r.raw.as_ref().and_then(RawInfo::length), replaced))
        };
        Ok(H3Elem(decode(raw.get())))
    }
}

/// HTTP3FrameCreated (h3-events-14 §3.5, Figure 6) and HTTP3FrameParsed
/// (§3.6, Figure 7).
#[derive(Deserialize)]
struct H3Data {
    stream_id: Uint64,
    frame: H3Elem,
    /// Set when the event was decoded lossily (see `congestion::each`).
    #[serde(skip)]
    lossy: bool,
}

impl Decoded for H3Data {
    fn decoded_lossily(&mut self) {
        self.lossy = true;
    }
}

/// HTTP3StreamTypeSet (h3-events-14 §3.3, Figure 4): the fields read here.
#[derive(Deserialize)]
struct StreamTypeData {
    stream_id: Uint64,
    stream_type: String,
    /// Set when the event was decoded lossily (see `congestion::each`).
    #[serde(skip)]
    lossy: bool,
}

impl Decoded for StreamTypeData {
    fn decoded_lossily(&mut self) {
        self.lossy = true;
    }
}

/// Extension type names, each stored once.
#[derive(Default)]
struct Extensions {
    names: Vec<String>,
    ids: HashMap<String, u32>,
}

impl Extensions {
    fn id(&mut self, name: String) -> u32 {
        if let Some(&id) = self.ids.get(&name) {
            return id;
        }
        let id = self.names.len() as u32;
        self.names.push(name.clone());
        self.ids.insert(name, id);
        id
    }

    /// The type `n` names: a draft type, or `extension` of its name's id.
    fn resolve<T>(&mut self, n: Named<T>, extension: fn(u32) -> T) -> T {
        match n {
            Named::Draft(t) => t,
            Named::Extension(name) => extension(self.id(name)),
        }
    }
}

/// The segments of a packet of type `t` (spec §5.9), or None when none are
/// shown. Warns when the lengths cannot be the ones the drafts define.
fn split(t: PacketType, raw: &RawInfo, w: &mut Warnings, at: Option<u64>) -> Option<Split> {
    use PacketType::*;
    let long = matches!(t, Initial | Handshake | ZeroRtt);
    if !long && t != OneRtt {
        // Retry, Version Negotiation, Stateless Reset, unknown: no split.
        return None;
    }
    let length = raw.length()?;
    let payload = raw.payload_length?.0;
    let Some(head) = length
        .checked_sub(payload)
        .and_then(|n| n.checked_sub(AEAD_TAG))
    else {
        w.add(WarningKind::PacketLengths, at);
        return None;
    };
    // raw.length of a long-header packet is its Length field (quic-events-14
    // §8.8). A length derived from raw.data is the whole packet, header
    // included (main-schema-15 §10), so it splits like a 1-RTT packet.
    let prefix_missing = long && raw.length.is_some();
    // A packet number is 1 to 4 bytes (RFC 9000 §17.1).
    if prefix_missing && !(1..=4).contains(&head) {
        w.add(WarningKind::PacketNumberSize, at);
        return None;
    }
    // A whole packet's header (RFC 9000 §17.3.1, §17.2): 1-RTT has a flags
    // byte, a Destination Connection ID of at most 20 bytes and a 1 to 4
    // byte packet number. A long header has a flags byte, 4 version bytes,
    // 2 connection ID length bytes, a Length of at least 1 byte and a
    // packet number of at least 1 byte; Initial adds a Token Length of at
    // least 1 byte. Connection IDs and the token are unbounded here.
    let fits = match t {
        _ if prefix_missing => true,
        OneRtt => (2..=25).contains(&head),
        Initial => head >= 10,
        _ => head >= 9,
    };
    if !fits {
        w.add(WarningKind::HeaderSize, at);
        return None;
    }
    Some(Split {
        head,
        payload,
        prefix_missing,
    })
}

/// Derives the wire image of one direction of group `group` of `trace`.
/// Events are parsed in parallel, a chunk at a time (spec §5.8).
pub fn derive(file: &LoadedFile, trace: &Trace, group: u32, direction: Direction) -> Wire {
    let ix = &trace.events;
    let base = filter::group_start(ix, Some(group)).unwrap_or(0.0);
    let kinds: Vec<Option<Kind>> = ix.names.iter().map(|n| kind_of(n, direction)).collect();
    let mut rows: [Vec<u32>; 4] = Default::default();
    let mut wire = Wire::default();
    for row in 0..ix.len() {
        if ix.group[row] != group {
            continue;
        }
        let Some(kind) = kinds.get(ix.name[row] as usize).copied().flatten() else {
            continue;
        };
        // Two finite times far apart (-1e308, 1e308) differ by infinity.
        if !(ix.time_ms[row] - base).is_finite() {
            wire.warnings
                .add(WarningKind::RelativeTimeOverflow, Some(ix.offset[row]));
            continue;
        }
        rows[kind as usize].push(row as u32);
    }
    let offset_of = |row: u32| Some(ix.offset[row as usize]);
    let t_of = |row: u32| ix.time_ms[row as usize] - base;
    let w = &mut wire.warnings;
    let mut ext = Extensions::default();
    // (packet, event row, frame), in packet order.
    let mut pending: Vec<(u32, u32, Frame)> = Vec::new();
    let mut candidates = Candidates::default();
    // Without a frames event of this direction nothing could match.
    let has_frames_events = !rows[Kind::Frames as usize].is_empty();
    let packets = &mut wire.packets;
    let packet_rows = &rows[Kind::Packet as usize];
    each::<PacketData>(file, trace, packet_rows, true, |row, p| match p {
        Parsed::Ok(d) => {
            let Some(h) = d.header else {
                w.add(WarningKind::PacketHeaderMissing, offset_of(row));
                return;
            };
            // After a lossy decode, U+FFFD in a string read here is bad bytes.
            if d.lossy && h.packet_type.contains('\u{FFFD}') {
                w.add(WarningKind::MalformedEventData, offset_of(row));
                return;
            }
            // Only a packet with a packet number space (quic-events-14 §8.7)
            // holds frames.
            let space = PacketNumberSpace::of_packet_type(&h.packet_type);
            let packet_type =
                ext.resolve(named(&PACKET_TYPES, h.packet_type), PacketType::Extension);
            let raw = d.raw.unwrap_or_default();
            let length = raw.length();
            if length.is_none() {
                w.add(WarningKind::PacketNoLength, offset_of(row));
            }
            let i = packets.len() as u32;
            let path_id = ix.path_id(row as usize);
            // A packet event without `frames` takes the frames of frames
            // events (spec §5.8).
            if let (true, None, Some(_), Some(pn)) =
                (has_frames_events, &d.frames, space, h.packet_number)
            {
                candidates.add(pn.0, path_id, t_of(row), i);
            }
            for FrameElem(f) in d.frames.into_iter().flatten() {
                match f {
                    Some(f) if !(d.lossy && f.replaced) => pending.push((i, row, f)),
                    _ => w.add(WarningKind::MalformedEventData, offset_of(row)),
                }
            }
            packets.push(WirePacket {
                row,
                t: t_of(row),
                packet_type,
                number: h.packet_number.map(|n| n.0),
                path_id,
                length,
                split: split(packet_type, &raw, w, offset_of(row)),
                frames: 0..0,
            });
        }
        Parsed::NoData => {}
        Parsed::Malformed => w.add(WarningKind::MalformedEventData, offset_of(row)),
    });

    // Frames logged outside packet events go to packets by `packet_numbers`
    // (spec §5.8, quic-events-14 §5.14). Without it they belong to no packet.
    let frames_rows = &rows[Kind::Frames as usize];
    each::<FramesData>(file, trace, frames_rows, true, |row, p| match p {
        Parsed::Ok(d) => {
            let Some(numbers) = d.packet_numbers else {
                return;
            };
            // "If the packet_numbers field is logged, every frame MUST have a
            // corresponding packet number at the same index."
            if numbers.len() != d.frames.len() {
                w.add(WarningKind::FramesPacketNumbers, offset_of(row));
                return;
            }
            let path_id = ix.path_id(row as usize);
            for (pn, FrameElem(f)) in numbers.into_iter().zip(d.frames) {
                let f = match f {
                    Some(f) if !(d.lossy && f.replaced) => f,
                    _ => {
                        w.add(WarningKind::MalformedEventData, offset_of(row));
                        continue;
                    }
                };
                match candidates.nearest(pn.0, path_id, t_of(row)) {
                    Some(packet) => pending.push((packet, row, f)),
                    None => w.add(WarningKind::FramesUnattached, offset_of(row)),
                }
            }
        }
        Parsed::NoData => {}
        Parsed::Malformed => w.add(WarningKind::MalformedEventData, offset_of(row)),
    });

    // Lay the frames out packet by packet; frames of one packet keep their
    // logged order, and attached frames their events' row order.
    pending.sort_by_key(|&(packet, _, _)| packet);
    let mut owner: Vec<u32> = Vec::with_capacity(pending.len());
    for (packet, row, f) in pending {
        if f.crypto_no_length {
            w.add(WarningKind::CryptoNoLength, offset_of(row));
        }
        let frame_type = ext.resolve(f.name, FrameType::Extension);
        let index = wire.frames.len() as u32;
        if let Some((stream_id, offset, length, fin)) = f.stream {
            wire.streams.push(StreamPart {
                frame: index,
                packet,
                stream_id,
                offset,
                length,
                fin,
            });
        }
        wire.frames.push(WireFrame {
            row,
            frame_type,
            size: f.size,
        });
        owner.push(packet);
    }
    let first = |i: u32| owner.partition_point(|&o| o < i) as u32;
    for (i, p) in (0..).zip(&mut wire.packets) {
        p.frames = first(i)..first(i + 1);
    }

    // HTTP/3 frames (h3-events-14 §3.5, §3.6) and stream types (§3.3).
    let h3_rows = &rows[Kind::H3 as usize];
    wire.has_h3 = !h3_rows.is_empty();
    each::<H3Data>(file, trace, h3_rows, true, |row, p| match p {
        Parsed::Ok(H3Data {
            stream_id,
            frame: H3Elem(Some((name, length, replaced))),
            lossy,
        }) if !(lossy && replaced) => wire.h3.push(H3Frame {
            row,
            stream_id: stream_id.0,
            frame_type: ext.resolve(name, H3FrameType::Extension),
            length,
        }),
        Parsed::NoData => {}
        _ => w.add(WarningKind::MalformedEventData, offset_of(row)),
    });
    let types_rows = &rows[Kind::StreamType as usize];
    each::<StreamTypeData>(file, trace, types_rows, true, |row, p| match p {
        Parsed::Ok(d) if !(d.lossy && d.stream_type.contains('\u{FFFD}')) => {
            let t = ext.resolve(named(&STREAM_TYPES, d.stream_type), StreamType::Extension);
            wire.stream_types.entry(d.stream_id.0).or_insert(t);
        }
        Parsed::NoData => {}
        _ => w.add(WarningKind::MalformedEventData, offset_of(row)),
    });
    wire.extensions = ext.names;
    wire
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{TraceEntry, load_bytes};

    const HEADER: &str = r#""file_schema": "urn:ietf:params:qlog:file:contained", "serialization_format": "application/qlog+json""#;

    /// A one-trace file whose events are the given JSON objects. Every `@@`
    /// becomes the bytes 0xFF 0xFE, which are not UTF-8.
    fn file(events: &[&str]) -> LoadedFile {
        let s = format!(
            r#"{{{HEADER}, "traces": [{{"event_schemas": ["urn:ietf:params:qlog:events:quic"], "events": [{}]}}]}}"#,
            events.join(",")
        );
        let mut bytes = Vec::new();
        for (i, part) in s.split("@@").enumerate() {
            if i > 0 {
                bytes.extend_from_slice(&[0xFF, 0xFE]);
            }
            bytes.extend_from_slice(part.as_bytes());
        }
        load_bytes(bytes).unwrap()
    }

    fn wire(f: &LoadedFile, direction: Direction) -> Wire {
        let TraceEntry::Trace(t) = &f.traces[0] else {
            panic!("TraceError")
        };
        derive(f, t, 0, direction)
    }

    /// An event at time `t` named `name` with `data`.
    fn ev(t: f64, name: &str, data: &str) -> String {
        format!(r#"{{"time": {t}, "name": "{name}", "data": {data}}}"#)
    }

    /// A packet_sent with header `{"packet_type": ty, "packet_number": 0}`
    /// and `rest`: more fields of `data`, or "".
    fn sent(ty: &str, rest: &str) -> String {
        let rest = if rest.is_empty() {
            String::new()
        } else {
            format!(", {rest}")
        };
        ev(
            1.0,
            "quic:packet_sent",
            &format!(r#"{{"header": {{"packet_type": "{ty}", "packet_number": 0}}{rest}}}"#),
        )
    }

    /// A 1-RTT packet_sent with these frames.
    fn with_frames(frames: &str) -> String {
        sent(
            "1RTT",
            &format!(r#""raw": {{"length": 1000}}, "frames": [{frames}]"#),
        )
    }

    fn split(head: u64, payload: u64, prefix_missing: bool) -> Option<Split> {
        Some(Split {
            head,
            payload,
            prefix_missing,
        })
    }

    #[test]
    fn packets_are_split_into_segments_by_type() {
        // spec §5.9; 60 bytes of raw.data.
        let data = "00".repeat(60);
        let f = file(&[
            &sent("1RTT", r#""raw": {"length": 1220, "payload_length": 1200}"#),
            &sent(
                "initial",
                r#""raw": {"length": 1200, "payload_length": 1182}"#,
            ),
            &sent(
                "handshake",
                r#""raw": {"length": 100, "payload_length": 80}"#,
            ),
            &sent("0RTT", r#""raw": {"length": 50, "payload_length": 33}"#),
            &sent(
                "initial",
                &format!(r#""raw": {{"data": "{data}", "payload_length": 20}}"#),
            ),
            &sent("retry", r#""raw": {"length": 100, "payload_length": 50}"#),
            &sent(
                "version_negotiation",
                r#""raw": {"length": 100, "payload_length": 50}"#,
            ),
            &sent(
                "stateless_reset",
                r#""raw": {"length": 100, "payload_length": 50}"#,
            ),
            &sent("unknown", r#""raw": {"length": 100, "payload_length": 50}"#),
            &sent(
                "x:custom",
                r#""raw": {"length": 100, "payload_length": 50}"#,
            ),
            &sent("1RTT", r#""raw": {"length": 1252}"#),
            &sent("1RTT", ""),
        ]);
        let w = wire(&f, Direction::Sent);
        let splits: Vec<_> = w.packets.iter().map(|p| p.split).collect();
        assert_eq!(
            splits,
            vec![
                split(1220 - 1200 - 16, 1200, false),
                split(2, 1182, true),
                split(4, 80, true),
                split(1, 33, true),
                // Sized from raw.data: the whole packet, so the whole header.
                split(60 - 20 - 16, 20, false),
                None,
                None,
                None,
                None,
                None,
                // No payload_length.
                None,
                None,
            ]
        );
        let lengths: Vec<_> = w.packets.iter().map(|p| p.length).collect();
        assert_eq!(lengths[4], Some(60));
        assert_eq!(lengths[11], None);
        assert_eq!(w.packets[9].packet_type, PacketType::Extension(0));
        assert_eq!(w.packets[9].packet_type.name(&w.extensions), "x:custom");
        assert_eq!(w.packets[3].packet_type.name(&w.extensions), "0RTT");
        // The packet without a length is still kept, for the Streams view.
        assert_eq!(w.packets.len(), 12);
        assert_eq!(w.warnings.count(WarningKind::PacketNoLength), 1);
        assert_eq!(w.warnings.total(), 1, "{:?}", w.warnings);
    }

    #[test]
    fn a_long_header_packet_number_must_be_1_to_4_bytes() {
        // quic-events-14 §8.8 makes raw.length the Length field; picoquic
        // logs the whole packet there: 1216 − 1186 − 16 = 14 bytes.
        let f = file(&[
            &sent(
                "initial",
                r#""raw": {"length": 1216, "payload_length": 1186}"#,
            ),
            &sent(
                "handshake",
                r#""raw": {"length": 116, "payload_length": 100}"#,
            ),
            &sent("0RTT", r#""raw": {"length": 121, "payload_length": 100}"#),
            &sent(
                "handshake",
                r#""raw": {"length": 120, "payload_length": 100}"#,
            ),
            // 1-RTT has no such rule: its raw.length is the whole packet.
            &sent("1RTT", r#""raw": {"length": 1216, "payload_length": 1186}"#),
        ]);
        let w = wire(&f, Direction::Sent);
        let splits: Vec<_> = w.packets.iter().map(|p| p.split).collect();
        assert_eq!(
            splits,
            vec![
                None,
                None,
                None,
                split(4, 100, true),
                split(14, 1186, false)
            ]
        );
        assert_eq!(w.packets[0].length, Some(1216));
        assert_eq!(w.warnings.count(WarningKind::PacketNumberSize), 3);
        assert_eq!(w.warnings.total(), 3);
    }

    /// A packet of type `ty` whose raw.data has `head + 20 + 16` bytes and
    /// whose payload_length is 20: a header of `head` bytes.
    fn sized_from_data(ty: &str, head: usize) -> String {
        let data = "00".repeat(head + 20 + 16);
        sent(
            ty,
            &format!(r#""raw": {{"data": "{data}", "payload_length": 20}}"#),
        )
    }

    #[test]
    fn a_header_size_the_packet_type_cannot_have_gets_no_split() {
        // RFC 9000 §17.3.1: a 1-RTT header is 2 to 25 bytes.
        // §17.2: a long header is at least 9 bytes, 10 with a Token Length.
        let f = file(&[
            &sized_from_data("1RTT", 1),
            &sized_from_data("1RTT", 2),
            &sized_from_data("1RTT", 25),
            &sized_from_data("1RTT", 26),
            &sized_from_data("initial", 9),
            &sized_from_data("initial", 10),
            &sized_from_data("handshake", 8),
            &sized_from_data("handshake", 9),
            &sized_from_data("0RTT", 8),
            &sized_from_data("0RTT", 9),
        ]);
        let w = wire(&f, Direction::Sent);
        let splits: Vec<_> = w.packets.iter().map(|p| p.split).collect();
        assert_eq!(
            splits,
            vec![
                None,
                split(2, 20, false),
                split(25, 20, false),
                None,
                None,
                split(10, 20, false),
                None,
                split(9, 20, false),
                None,
                split(9, 20, false),
            ]
        );
        assert_eq!(w.warnings.count(WarningKind::HeaderSize), 5);
        assert_eq!(w.warnings.total(), 5);
    }

    #[test]
    fn lengths_below_payload_plus_tag_get_no_split() {
        let f = file(&[
            &sent("1RTT", r#""raw": {"length": 100, "payload_length": 90}"#),
            &sent("initial", r#""raw": {"length": 100, "payload_length": 85}"#),
            &sent(
                "handshake",
                r#""raw": {"data": "00112233", "payload_length": 0}"#,
            ),
            &sent(
                "1RTT",
                r#""raw": {"length": 10, "payload_length": "18446744073709551615"}"#,
            ),
        ]);
        let w = wire(&f, Direction::Sent);
        assert!(w.packets.iter().all(|p| p.split.is_none()));
        assert_eq!(w.warnings.count(WarningKind::PacketLengths), 4);
        assert_eq!(w.warnings.total(), 4);
    }

    #[test]
    fn frames_are_sized_by_their_type() {
        let f = file(&[&with_frames(
            r#"{"frame_type": "padding", "raw": {"payload_length": 30}},
            {"frame_type": "padding", "raw": {"length": 30}},
            {"frame_type": "padding"},
            {"frame_type": "stream", "stream_id": 4, "offset": 100, "fin": true, "raw": {"length": 50, "data": "0011"}},
            {"frame_type": "stream", "stream_id": "8", "raw": {"data": "0a0b0c"}},
            {"frame_type": "crypto", "offset": 0, "raw": {"length": 300, "data": "00"}},
            {"frame_type": "crypto", "offset": 0, "raw": {"data": "0011"}},
            {"frame_type": "crypto", "offset": 0},
            {"frame_type": "datagram", "raw": {"length": 9, "data": "00"}},
            {"frame_type": "datagram", "raw": {"data": "0011"}},
            {"frame_type": "ack", "acked_ranges": [[0]], "raw": {"length": 7}},
            {"frame_type": "ping", "raw": {"data": "01"}},
            {"frame_type": "x:custom", "raw": {"length": 12}},
            {"frame_type": "max_data"}"#,
        )]);
        let w = wire(&f, Direction::Sent);
        let sizes: Vec<_> = w.frames.iter().map(|f| f.size).collect();
        assert_eq!(
            sizes,
            vec![
                Some(30),
                None,
                None,
                Some(50),
                None,
                Some(300),
                None,
                None,
                Some(9),
                None,
                Some(7),
                Some(1),
                Some(12),
                None
            ]
        );
        let names: Vec<_> = w
            .frames
            .iter()
            .map(|f| f.frame_type.name(&w.extensions))
            .collect();
        assert_eq!(names[3], "stream");
        assert_eq!(names[12], "x:custom");
        assert_eq!(names[13], "max_data");
        assert_eq!(
            w.streams,
            vec![
                StreamPart {
                    frame: 3,
                    packet: 0,
                    stream_id: 4,
                    offset: 100,
                    length: Some(50),
                    fin: true
                },
                // offset defaults to 0 and fin to false (§8.13.9).
                StreamPart {
                    frame: 4,
                    packet: 0,
                    stream_id: 8,
                    offset: 0,
                    length: None,
                    fin: false
                },
            ]
        );
        assert_eq!(w.packets[0].frames, 0..14);
        assert!(w.frames.iter().all(|f| f.row == w.packets[0].row));
        // §8.13.7: "The length field of the CRYPTO frame MUST be logged in
        // the qlog raw.length field."
        assert_eq!(w.warnings.count(WarningKind::CryptoNoLength), 2);
        assert_eq!(w.warnings.total(), 2);
    }

    #[test]
    fn a_bad_frame_costs_only_itself() {
        let f = file(&[&with_frames(
            r#"5,
            ["stream", 0],
            {"frame_type": "stream", "frame_type": "stream", "stream_id": 0},
            {"frame_type": "stream", "raw": {"length": 5}},
            {"frame_type": "stream", "stream_id": "x"},
            {"frame_type": "stream", "stream_id": 0, "offset": null},
            {"frame_type": "ack", "raw": null},
            {"frame_type": "ack", "raw": {"length": -1}},
            {"frame_type": "ping", "raw": {"payload_length": null}},
            {"frame_type": 1e400, "raw": {"length": 3}},
            {"raw": {"length": 4}},
            {"frame_type": "stream", "stream_id": 0, "raw": {"length": 2}, "x": [1e400]}"#,
        )]);
        let w = wire(&f, Direction::Sent);
        assert_eq!(w.warnings.count(WarningKind::MalformedEventData), 9);
        assert_eq!(w.warnings.total(), 9);
        let kept: Vec<_> = w
            .frames
            .iter()
            .map(|f| (f.frame_type.name(&w.extensions), f.size))
            .collect();
        // A frame_type that is not a string, or none, is an extension (Figure 53).
        assert_eq!(
            kept,
            vec![("?", Some(3)), ("?", Some(4)), ("stream", Some(2))]
        );
        assert_eq!(w.packets.len(), 1);
    }

    #[test]
    fn explicit_nulls_and_missing_headers_skip_the_packet() {
        // `? key: T` allows absence, never null (spec §9.2).
        let f = file(&[
            &ev(1.0, "quic:packet_sent", r#"{"header": null}"#),
            &ev(
                1.0,
                "quic:packet_sent",
                r#"{"header": {"packet_type": "1RTT", "packet_number": null}}"#,
            ),
            &sent("1RTT", r#""raw": null"#),
            &sent("1RTT", r#""raw": {"length": null}"#),
            &sent("1RTT", r#""raw": {"length": 9, "payload_length": null}"#),
            &sent("1RTT", r#""frames": null"#),
            &sent("1RTT", r#""frames": "bad""#),
            &ev(1.0, "quic:packet_sent", r#"{"raw": {"length": 9}}"#),
            &sent("1RTT", r#""raw": {"length": 9}, "frames": []"#),
        ]);
        let w = wire(&f, Direction::Sent);
        assert_eq!(w.warnings.count(WarningKind::MalformedEventData), 7);
        assert_eq!(w.warnings.count(WarningKind::PacketHeaderMissing), 1);
        assert_eq!(w.warnings.total(), 8);
        assert_eq!(w.packets.len(), 1);
        assert_eq!(w.packets[0].frames, 0..0);
    }

    #[test]
    fn a_direction_reads_its_own_packets_of_one_group() {
        let f = file(&[
            r#"{"time": 10, "name": "quic:packet_received", "data": {"header": {"packet_type": "initial", "packet_number": 3}, "raw": {"length": 1200}}}"#,
            r#"{"time": 12, "name": "quic:packet_sent", "path_id": 2, "data": {"header": {"packet_type": "1RTT", "packet_number": "9"}, "raw": {"length": 50}}}"#,
            r#"{"time": 13, "name": "quic:packet_sent", "group_id": "b", "data": {"header": {"packet_type": "1RTT", "packet_number": 1}, "raw": {"length": 60}}}"#,
            r#"{"time": 15, "name": "quic:packet_sent", "data": {"header": {"packet_type": "retry"}, "raw": {"length": 70}}}"#,
            r#"{"time": 16, "name": "quic:frames_created", "data": {"frames": []}}"#,
        ]);
        let w = wire(&f, Direction::Sent);
        let got: Vec<_> = w
            .packets
            .iter()
            .map(|p| (p.row, p.t, p.number, p.path_id, p.length))
            .collect();
        assert_eq!(
            got,
            vec![
                (1, 2.0, Some(9), Some(2), Some(50)),
                (3, 5.0, None, None, Some(70))
            ]
        );
        let w = wire(&f, Direction::Received);
        assert_eq!(w.packets.len(), 1);
        assert_eq!(w.packets[0].packet_type, PacketType::Initial);
        assert_eq!((w.packets[0].t, w.packets[0].number), (0.0, Some(3)));
        assert!(w.warnings.is_empty());
    }

    #[test]
    fn invalid_utf8_fails_only_the_strings_that_are_read() {
        let f = file(&[
            &with_frames(
                r#"{"frame_type": "x:ext", "blob": "@@"}, {"frame_type": "a@@"}, {"frame_type": "ping"}"#,
            ),
            &sent("1RTT@@", r#""raw": {"length": 9}"#),
        ]);
        let w = wire(&f, Direction::Sent);
        assert_eq!(w.warnings.count(WarningKind::MalformedEventData), 2);
        assert_eq!(w.warnings.total(), 2);
        assert_eq!(w.packets.len(), 1);
        let names: Vec<_> = w
            .frames
            .iter()
            .map(|f| f.frame_type.name(&w.extensions))
            .collect();
        assert_eq!(names, vec!["x:ext", "ping"]);
        // U+FFFD means bad bytes only when the event was decoded lossily.
        let f = file(&[&with_frames("{\"frame_type\": \"x:\u{FFFD}\"}")]);
        let w = wire(&f, Direction::Sent);
        assert!(w.warnings.is_empty());
        assert_eq!(w.frames[0].frame_type.name(&w.extensions), "x:\u{FFFD}");
    }

    /// A packet event at time `t`: its type and number, and `rest`.
    fn packet(t: f64, name: &str, ty: &str, pn: u64, rest: &str) -> String {
        ev(
            t,
            name,
            &format!(
                r#"{{"header": {{"packet_type": "{ty}", "packet_number": {pn}}}, "raw": {{"length": 100}}{rest}}}"#
            ),
        )
    }

    /// The (packet number, frame type, event row) of each attached frame.
    fn attached(w: &Wire) -> Vec<(Option<u64>, &str, u32)> {
        w.packets
            .iter()
            .flat_map(|p| {
                w.frames[p.frames.start as usize..p.frames.end as usize]
                    .iter()
                    .map(|f| (p.number, f.frame_type.name(&w.extensions), f.row))
            })
            .collect()
    }

    #[test]
    fn frames_events_attach_by_packet_number_to_packets_without_frames() {
        // quic-events-14 §5.14: the draft's example, four STREAM frames
        // received over two packets.
        let f = file(&[
            &packet(1.0, "quic:packet_received", "1RTT", 1, ""),
            &packet(1.0, "quic:packet_received", "1RTT", 2, ""),
            &ev(
                1.5,
                "quic:frames_parsed",
                r#"{"frames":[
                    {"frame_type":"stream","stream_id":0,"offset":0,"raw":{"length":5}},
                    {"frame_type":"stream","stream_id":0,"offset":5,"raw":{"length":5}},
                    {"frame_type":"stream","stream_id":1,"offset":0,"raw":{"length":9}},
                    {"frame_type":"stream","stream_id":1,"offset":9,"raw":{"length":9}}
                ], "packet_numbers":[1, 1, 2, 2]}"#,
            ),
            // The sent direction's frames event is not read for received.
            &ev(
                1.6,
                "quic:frames_created",
                r#"{"frames": [{"frame_type": "ping"}], "packet_numbers": [1]}"#,
            ),
        ]);
        let w = wire(&f, Direction::Received);
        assert_eq!(
            attached(&w),
            vec![
                (Some(1), "stream", 2),
                (Some(1), "stream", 2),
                (Some(2), "stream", 2),
                (Some(2), "stream", 2)
            ]
        );
        let parts: Vec<_> = w
            .streams
            .iter()
            .map(|s| (s.packet, s.stream_id, s.offset, s.length))
            .collect();
        assert_eq!(
            parts,
            vec![
                (0, 0, 0, Some(5)),
                (0, 0, 5, Some(5)),
                (1, 1, 0, Some(9)),
                (1, 1, 9, Some(9))
            ]
        );
        assert_eq!(
            (w.packets[0].frames.clone(), w.packets[1].frames.clone()),
            (0..2, 2..4)
        );
        assert!(w.warnings.is_empty(), "{:?}", w.warnings);
    }

    #[test]
    fn frames_go_to_the_packet_nearest_in_time_earlier_or_later() {
        let f = file(&[
            &packet(1.0, "quic:packet_sent", "initial", 0, ""),
            // Logged before the packet_sent it ends up in.
            &ev(
                9.0,
                "quic:frames_created",
                r#"{"frames": [{"frame_type": "ping"}], "packet_numbers": [0]}"#,
            ),
            &packet(10.0, "quic:packet_sent", "1RTT", 0, ""),
            &ev(
                2.0,
                "quic:frames_created",
                r#"{"frames": [{"frame_type": "ack"}], "packet_numbers": [0]}"#,
            ),
            // A tie between #5 at 20 and #5 at 24: the earlier one.
            &packet(20.0, "quic:packet_sent", "handshake", 5, ""),
            &ev(
                22.0,
                "quic:frames_created",
                r#"{"frames": [{"frame_type": "crypto", "offset": 0, "raw": {"length": 1}}], "packet_numbers": [5]}"#,
            ),
            &packet(24.0, "quic:packet_sent", "1RTT", 5, ""),
            // Two events for one packet keep their row order.
            &ev(
                23.5,
                "quic:frames_created",
                r#"{"frames": [{"frame_type": "max_data"}], "packet_numbers": [5]}"#,
            ),
            &ev(
                23.9,
                "quic:frames_created",
                r#"{"frames": [{"frame_type": "padding"}], "packet_numbers": [5]}"#,
            ),
        ]);
        let w = wire(&f, Direction::Sent);
        let types: Vec<_> = w
            .packets
            .iter()
            .map(|p| {
                w.frames[p.frames.start as usize..p.frames.end as usize]
                    .iter()
                    .map(|f| f.frame_type.name(&w.extensions))
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(
            types,
            vec![
                vec!["ack"],
                vec!["ping"],
                vec!["crypto"],
                vec!["max_data", "padding"]
            ]
        );
        assert!(w.warnings.is_empty(), "{:?}", w.warnings);
    }

    #[test]
    fn a_frames_event_with_a_path_id_attaches_on_that_path_only() {
        let f = file(&[
            r#"{"time": 1, "name": "quic:packet_sent", "path_id": 1, "data": {"header": {"packet_type": "1RTT", "packet_number": 0}, "raw": {"length": 9}}}"#,
            r#"{"time": 1.9, "name": "quic:packet_sent", "path_id": 0, "data": {"header": {"packet_type": "1RTT", "packet_number": 0}, "raw": {"length": 9}}}"#,
            r#"{"time": 2, "name": "quic:frames_created", "path_id": 1, "data": {"frames": [{"frame_type": "ping"}], "packet_numbers": [0]}}"#,
            r#"{"time": 2, "name": "quic:frames_created", "data": {"frames": [{"frame_type": "ack"}], "packet_numbers": [0]}}"#,
            r#"{"time": 2, "name": "quic:frames_created", "path_id": 7, "data": {"frames": [{"frame_type": "ack"}], "packet_numbers": [0]}}"#,
        ]);
        let w = wire(&f, Direction::Sent);
        let by_path: Vec<_> = w
            .packets
            .iter()
            .map(|p| (p.path_id, p.frames.len()))
            .collect();
        // Without a path_id, the nearest in time on any path.
        assert_eq!(by_path, vec![(Some(1), 1), (Some(0), 1)]);
        assert_eq!(w.frames[0].frame_type, FrameType::Ping);
        assert_eq!(w.frames[1].frame_type, FrameType::Ack);
        // No packet 0 on path 7.
        assert_eq!(w.warnings.count(WarningKind::FramesUnattached), 1);
        assert_eq!(w.warnings.total(), 1);
    }

    #[test]
    fn a_frames_event_on_path_0_does_not_attach_to_a_packet_without_a_path_id() {
        // multipath-00 section 6: an omitted path_id does not imply path 0.
        let f = file(&[
            r#"{"time": 1, "name": "quic:packet_sent", "data": {"header": {"packet_type": "1RTT", "packet_number": 9}, "raw": {"length": 9}}}"#,
            r#"{"time": 2, "name": "quic:frames_created", "path_id": 0, "data": {"frames": [{"frame_type": "ping"}], "packet_numbers": [9]}}"#,
        ]);
        let w = wire(&f, Direction::Sent);
        assert_eq!(w.packets.len(), 1);
        assert_eq!(w.packets[0].path_id, None);
        assert!(w.packets[0].frames.is_empty());
        assert_eq!(w.warnings.count(WarningKind::FramesUnattached), 1);
        assert_eq!(w.warnings.total(), 1);
    }

    #[test]
    fn wire_events_whose_relative_time_overflows_are_skipped() {
        // The base is -1e308, so the events at 1e308 are inf after it.
        let f = file(&[
            &packet(-1e308, "quic:packet_sent", "1RTT", 0, ""),
            &packet(0.0, "quic:packet_sent", "1RTT", 1, ""),
            &packet(1e308, "quic:packet_sent", "1RTT", 2, ""),
            &ev(
                1e308,
                "quic:frames_created",
                r#"{"frames": [{"frame_type": "ping"}], "packet_numbers": [0]}"#,
            ),
        ]);
        let w = wire(&f, Direction::Sent);
        assert_eq!(w.packets.len(), 2);
        assert!(w.packets.iter().all(|p| p.t.is_finite()));
        assert_eq!(w.warnings.count(WarningKind::RelativeTimeOverflow), 2);
        assert_eq!(w.warnings.total(), 2);
    }

    #[test]
    fn frames_are_not_attached_without_a_match() {
        let f = file(&[
            // frames: [] is logged frames: this packet is not a candidate.
            &packet(1.0, "quic:packet_sent", "1RTT", 0, r#", "frames": []"#),
            &packet(
                1.0,
                "quic:packet_sent",
                "1RTT",
                1,
                r#", "frames": [{"frame_type": "ping"}]"#,
            ),
            &packet(1.0, "quic:packet_sent", "1RTT", 2, ""),
            &packet(1.0, "quic:packet_sent", "retry", 3, ""),
            // No packet_numbers: these frames belong to no packet.
            &ev(
                2.0,
                "quic:frames_created",
                r#"{"frames": [{"frame_type": "ack"}]}"#,
            ),
            // §5.14: "every frame MUST have a corresponding packet number at
            // the same index".
            &ev(
                2.0,
                "quic:frames_created",
                r#"{"frames": [{"frame_type": "ack"}, {"frame_type": "ack"}], "packet_numbers": [2]}"#,
            ),
            &ev(
                2.0,
                "quic:frames_created",
                r#"{"frames": [], "packet_numbers": [2]}"#,
            ),
            // No candidate: 0 and 1 have frames, 9 was not sent, and a
            // Retry has no packet number space (quic-events-14 §8.7), so it
            // carries no frames.
            &ev(
                2.0,
                "quic:frames_created",
                r#"{"frames": [{"frame_type": "ack"}, {"frame_type": "ack"}, {"frame_type": "ack"}], "packet_numbers": [0, 1, 9]}"#,
            ),
            &ev(
                2.0,
                "quic:frames_created",
                r#"{"frames": [{"frame_type": "ping"}], "packet_numbers": [3]}"#,
            ),
            // frames is required (Figure 23); null is wrong-typed.
            &ev(2.0, "quic:frames_created", r#"{"packet_numbers": [2]}"#),
            &ev(
                2.0,
                "quic:frames_created",
                r#"{"frames": [{"frame_type": "ping"}], "packet_numbers": null}"#,
            ),
            // A bad frame costs only itself.
            &ev(
                2.0,
                "quic:frames_created",
                r#"{"frames": [5, {"frame_type": "max_data"}], "packet_numbers": [2, 2]}"#,
            ),
        ]);
        let w = wire(&f, Direction::Sent);
        let counts: Vec<_> = w.packets.iter().map(|p| p.frames.len()).collect();
        assert_eq!(counts, vec![0, 1, 1, 0]);
        assert_eq!(w.frames[1].frame_type, FrameType::MaxData);
        assert_eq!(w.warnings.count(WarningKind::FramesPacketNumbers), 2);
        assert_eq!(w.warnings.count(WarningKind::FramesUnattached), 4);
        assert_eq!(w.warnings.count(WarningKind::MalformedEventData), 3);
        assert_eq!(w.warnings.total(), 9, "{:?}", w.warnings);
    }

    /// An HTTP/3 frame event at time `t` on `stream` with this `frame`.
    fn h3(t: f64, name: &str, stream: u64, frame: &str) -> String {
        ev(
            t,
            &format!("http3:{name}"),
            &format!(r#"{{"stream_id": {stream}, "frame": {frame}}}"#),
        )
    }

    fn stream_type(stream: u64, ty: &str) -> String {
        ev(
            0.5,
            "http3:stream_type_set",
            &format!(r#"{{"stream_id": {stream}, "stream_type": "{ty}"}}"#),
        )
    }

    #[test]
    fn http3_frames_are_read_for_their_direction() {
        let f = file(&[
            &h3(
                1.0,
                "frame_created",
                0,
                r#"{"frame_type": "headers", "raw": {"length": 30}}"#,
            ),
            &h3(
                1.1,
                "frame_created",
                0,
                r#"{"frame_type": "data", "raw": {"length": "1000"}}"#,
            ),
            &h3(
                1.2,
                "frame_created",
                4,
                r#"{"frame_type": "data", "raw": {"data": "0003616263"}}"#,
            ),
            &h3(1.3, "frame_created", 4, r#"{"frame_type": "data"}"#),
            &h3(
                1.4,
                "frame_created",
                2,
                r#"{"frame_type": "x:custom", "raw": {"length": 7}}"#,
            ),
            &h3(
                1.5,
                "frame_created",
                2,
                r#"{"frame_type": "unknown", "frame_type_bytes": 33, "raw": {"length": 3}}"#,
            ),
            &h3(
                2.0,
                "frame_parsed",
                3,
                r#"{"frame_type": "settings", "raw": {"length": 9}}"#,
            ),
        ]);
        let w = wire(&f, Direction::Sent);
        assert!(w.has_h3);
        let got: Vec<_> =
            w.h3.iter()
                .map(|h| {
                    (
                        h.row,
                        h.stream_id,
                        h.frame_type.name(&w.extensions),
                        h.length,
                    )
                })
                .collect();
        assert_eq!(
            got,
            vec![
                (0, 0, "headers", Some(30)),
                (1, 0, "data", Some(1000)),
                // main-schema-15 §11.4: derived from raw.data.
                (2, 4, "data", Some(5)),
                (3, 4, "data", None),
                (4, 2, "x:custom", Some(7)),
                (5, 2, "unknown", Some(3)),
            ]
        );
        assert_eq!(w.h3[4].frame_type, H3FrameType::Extension(0));
        let w = wire(&f, Direction::Received);
        assert!(w.has_h3);
        assert_eq!(w.h3.len(), 1);
        assert_eq!(w.h3[0].frame_type, H3FrameType::Settings);
        assert!(w.warnings.is_empty(), "{:?}", w.warnings);
        // No HTTP/3 frame event in this direction: no h3 row (spec §6.6).
        let f = file(&[&h3(1.0, "frame_parsed", 0, r#"{"frame_type": "data"}"#)]);
        assert!(!wire(&f, Direction::Sent).has_h3);
    }

    #[test]
    fn stream_types_come_from_stream_type_set() {
        // h3-events-14 §3.3, Figure 4.
        let f = file(&[
            &stream_type(0, "request"),
            &stream_type(2, "control"),
            &stream_type(6, "push"),
            &stream_type(10, "qpack_encode"),
            &stream_type(14, "qpack_decode"),
            &stream_type(18, "reserved"),
            &stream_type(22, "unknown"),
            &stream_type(26, "x:webtransport"),
            // The first one for a stream wins.
            &stream_type(2, "push"),
            r#"{"time": 1, "name": "http3:stream_type_set", "group_id": "b", "data": {"stream_id": 30, "stream_type": "control"}}"#,
        ]);
        let w = wire(&f, Direction::Received);
        let mut types: Vec<_> = w.stream_types.iter().map(|(&id, &t)| (id, t)).collect();
        types.sort_by_key(|&(id, _)| id);
        use StreamType::*;
        assert_eq!(
            types,
            vec![
                (0, Request),
                (2, Control),
                (6, Push),
                (10, QpackEncode),
                (14, QpackDecode),
                (18, Reserved),
                (22, Unknown),
                (26, Extension(0)),
            ]
        );
        assert_eq!(w.extensions, vec!["x:webtransport"]);
        assert!(!w.has_h3);
        assert!(w.warnings.is_empty(), "{:?}", w.warnings);
    }

    #[test]
    fn bad_http3_events_are_skipped_with_a_warning() {
        let f = file(&[
            &ev(1.0, "http3:frame_created", r#"{"stream_id": 0}"#),
            &ev(
                1.0,
                "http3:frame_created",
                r#"{"stream_id": 0, "frame": null}"#,
            ),
            &ev(
                1.0,
                "http3:frame_created",
                r#"{"stream_id": 0, "frame": 5}"#,
            ),
            &ev(
                1.0,
                "http3:frame_created",
                r#"{"stream_id": "x", "frame": {"frame_type": "data"}}"#,
            ),
            &h3(
                1.0,
                "frame_created",
                0,
                r#"{"frame_type": "data", "raw": null}"#,
            ),
            &h3(
                1.0,
                "frame_created",
                0,
                r#"{"frame_type": "data", "frame_type": "data"}"#,
            ),
            &h3(1.0, "frame_created", 0, r#"{"frame_type": "d@@"}"#),
            &ev(
                1.0,
                "http3:stream_type_set",
                r#"{"stream_id": 2, "stream_type": null}"#,
            ),
            &ev(1.0, "http3:stream_type_set", r#"{"stream_id": 2}"#),
            &stream_type(2, "c@@"),
            // Bad bytes in a part not read here are fine.
            &h3(
                1.0,
                "frame_created",
                0,
                r#"{"frame_type": "data", "x": "@@"}"#,
            ),
        ]);
        let w = wire(&f, Direction::Sent);
        assert_eq!(w.warnings.count(WarningKind::MalformedEventData), 10);
        assert_eq!(w.warnings.total(), 10);
        assert_eq!(w.h3.len(), 1);
        assert!(w.stream_types.is_empty());
    }
}
