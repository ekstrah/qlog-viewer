//! Packetization data (spec §6.6): one direction of one (trace, group) on an
//! x axis of cumulative bytes on the wire, in three rows: packets with their
//! segments, the QUIC frames inside them, and HTTP/3 frames mapped onto the
//! STREAM bytes that first carried them.

use std::collections::HashMap;

use crate::index::EventIndex;
use crate::lod::Dominant;
use crate::streams::Seen;
use crate::warnings::{WarningKind, Warnings};
use crate::wire::{FrameType, H3FrameType, PacketType, Split, StreamType, Wire};

/// Everything the Packets view draws for one direction of one (trace,
/// group). Each row's bars are in x order and do not overlap: each one ends
/// at or before the next one starts. A bar's start and end come from one
/// exact running sum of bytes, so this holds also where f64 rounds.
#[derive(Debug, Default)]
pub struct Packetization {
    /// The packets with a length, in packet order.
    pub packets: Vec<PacketBar>,
    /// The frames row: frames and unaccounted bytes.
    pub frames: Vec<FrameBar>,
    /// The HTTP/3 row: pieces of HTTP/3 frames, on the STREAM bytes that
    /// first carried them.
    pub h3: Vec<H3Bar>,
    /// Whether the h3 row is shown: the group has the direction's HTTP/3
    /// frame event (spec §6.6).
    pub has_h3: bool,
    /// The x axis's extent: the bytes of every packet with a length.
    pub total: f64,
    /// The names of extension types (`Wire::extensions`).
    pub extensions: Vec<String>,
    /// The dominant key of any range of each row's bars, weighted by width
    /// (spec §7).
    pub packet_dominant: Dominant<PacketType>,
    pub frame_dominant: Dominant<FrameKind>,
    pub h3_dominant: Dominant<H3FrameType>,
    /// Warnings found while deriving (spec §9.2).
    pub warnings: Warnings,
}

/// One packet: `length` bytes from `x` to `end`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PacketBar {
    pub x: f64,
    pub end: f64,
    pub length: u64,
    /// Its segments, when it has a split (spec §5.9).
    pub split: Option<SplitBar>,
    pub packet_type: PacketType,
    pub number: Option<u64>,
    /// The packet event's index row.
    pub row: u32,
}

/// A packet's segments (spec §5.9): their sizes, and where its payload and
/// its AEAD tag start. Each start is rounded to f64 once from the exact
/// running sum, as the packet's `x` and `end` are, so `x <= payload <= tag
/// <= end` holds also where f64 rounds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SplitBar {
    pub sizes: Split,
    /// Where the payload starts: the end of the header.
    pub payload: f64,
    /// Where the AEAD tag starts: the end of the payload.
    pub tag: f64,
}

/// What a bar of the frames row shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FrameKind {
    /// A frame other than STREAM.
    Frame(FrameType),
    /// A STREAM frame's data, by stream id.
    Stream(u64),
    /// Bytes of the packet no logged size accounts for, frame headers of
    /// STREAM, CRYPTO and DATAGRAM frames included (spec §6.6).
    Unaccounted,
}

/// One bar of the frames row: `width` bytes from `x` to `end`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameBar {
    pub x: f64,
    pub end: f64,
    pub width: u64,
    pub kind: FrameKind,
    /// Index into `Packetization::packets`.
    pub packet: u32,
    /// The event the frame was logged in; the packet's for unaccounted
    /// bytes.
    pub row: u32,
}

/// A piece of an HTTP/3 frame: `width` bytes from `x` to `end`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct H3Bar {
    pub x: f64,
    pub end: f64,
    pub width: u64,
    pub frame_type: H3FrameType,
    pub stream_id: u64,
    /// The `http3:frame_created` or `http3:frame_parsed` event's index row.
    pub row: u32,
}

/// Stream bytes `[start, end)` first sent at `x`.
#[derive(Debug, Clone, Copy)]
struct Piece {
    start: u64,
    end: u64,
    x: u128,
}

/// Where a stream's HTTP/3 frames start (spec §6.6), or None when they are
/// not mapped. Request streams start at 0; a bidirectional stream (bit 0x2
/// clear, RFC 9000 §2.1) is one unless `stream_type_set` says otherwise. The
/// control stream starts at 1, after its one-byte stream type (h3-events-14
/// §3.3). Push streams (the push ID's size is not logged), QPACK streams,
/// and other unidirectional streams are not mapped.
fn first_offset(stream_id: u64, types: &HashMap<u64, StreamType>) -> Option<u64> {
    match types.get(&stream_id) {
        Some(StreamType::Request) => Some(0),
        Some(StreamType::Control) => Some(1),
        Some(_) => None,
        None => (stream_id & 0x2 == 0).then_some(0),
    }
}

/// Derives the Packets view (spec §6.6) from a wire image. `index` is the
/// trace's, for the warnings' byte offsets.
pub fn packetize(wire: &Wire, index: &EventIndex) -> Packetization {
    let mut p = Packetization {
        has_h3: wire.has_h3,
        extensions: wire.extensions.clone(),
        ..Default::default()
    };
    let offset_of = |row: u32| index.offset.get(row as usize).copied();
    // STREAM bytes seen so far, and the pieces first sent in a drawn bar.
    let mut seen: HashMap<u64, Seen> = HashMap::new();
    let mut pieces: HashMap<u64, Vec<Piece>> = HashMap::new();
    let mut streams = wire.streams.iter().peekable();
    // Byte positions on the wire. In u128, a sum of u64 lengths never
    // overflows.
    let mut x: u128 = 0;
    for packet in &wire.packets {
        let bar = packet.length.map(|length| PacketBar {
            x: x as f64,
            end: (x + u128::from(length)) as f64,
            length,
            split: packet.split.map(|sizes| {
                let payload = x + u128::from(sizes.head);
                SplitBar {
                    sizes,
                    payload: payload as f64,
                    tag: (payload + u128::from(sizes.payload)) as f64,
                }
            }),
            packet_type: packet.packet_type,
            number: packet.number,
            row: packet.row,
        });
        let index = p.packets.len() as u32;
        // Frames are laid out from the payload's start, or the packet's
        // when it has no segments, in their logged order.
        let (start, space) = match (packet.length, packet.split) {
            (Some(_), Some(s)) => (x + u128::from(s.head), s.payload),
            (Some(length), None) => (x, length),
            (None, _) => (x, 0),
        };
        let mut used: u64 = 0;
        let mut overflow = false;
        for i in packet.frames.clone() {
            let Some(f) = wire.frames.get(i as usize) else {
                continue;
            };
            let part = streams.next_if(|s| s.frame == i);
            // The bar this frame gets: its start and drawn width.
            let mut drawn = None;
            if let (Some(_), Some(size)) = (bar, f.size) {
                let width = size.min(space - used);
                overflow |= width < size;
                let kind = match part {
                    Some(s) => FrameKind::Stream(s.stream_id),
                    None => FrameKind::Frame(f.frame_type),
                };
                let at = start + u128::from(used);
                p.frames.push(FrameBar {
                    x: at as f64,
                    end: (at + u128::from(width)) as f64,
                    width,
                    kind,
                    packet: index,
                    row: f.row,
                });
                used += width;
                drawn = Some((at, width));
            }
            // The first transmission of each STREAM byte, for HTTP/3.
            let Some(s) = part else {
                continue;
            };
            let Some(len) = s.length else {
                continue;
            };
            let list = pieces.entry(s.stream_id).or_default();
            seen.entry(s.stream_id).or_default().add(
                s.offset,
                s.offset.saturating_add(len),
                |a, b| {
                    let Some((at, width)) = drawn else {
                        return;
                    };
                    let end = b.min(s.offset.saturating_add(width));
                    if a < end {
                        list.push(Piece {
                            start: a,
                            end,
                            x: at + u128::from(a - s.offset),
                        });
                    }
                },
            );
        }
        let Some(bar) = bar else {
            continue;
        };
        if overflow {
            p.warnings
                .add(WarningKind::FramesOverflow, offset_of(packet.row));
        }
        if used < space {
            p.frames.push(FrameBar {
                x: (start + u128::from(used)) as f64,
                end: (start + u128::from(space)) as f64,
                width: space - used,
                kind: FrameKind::Unaccounted,
                packet: index,
                row: packet.row,
            });
        }
        x += u128::from(bar.length);
        p.packets.push(bar);
    }
    p.total = x as f64;
    for list in pieces.values_mut() {
        list.sort_unstable_by_key(|piece| piece.start);
    }

    // HTTP/3 frames, per stream in event row order: each one's stream range
    // goes onto the first transmission of those bytes (spec §6.6).
    // Per stream: the next frame's offset, or None once mapping stopped.
    let mut next: HashMap<u64, Option<u64>> = HashMap::new();
    // The bars, with their exact start for sorting.
    let mut h3: Vec<(u128, H3Bar)> = Vec::new();
    for h in &wire.h3 {
        let Some(first) = first_offset(h.stream_id, &wire.stream_types) else {
            continue;
        };
        let state = next.entry(h.stream_id).or_insert(Some(first));
        let Some(a) = *state else {
            continue;
        };
        let Some(len) = h.length else {
            // The offsets of the stream's later frames are unknown.
            p.warnings.add(WarningKind::H3NoLength, offset_of(h.row));
            *state = None;
            continue;
        };
        let b = a.saturating_add(len);
        *state = Some(b);
        // A frame of no bytes has no bar.
        if a == b {
            continue;
        }
        let list = pieces.get(&h.stream_id).map_or(&[][..], Vec::as_slice);
        let from = list.partition_point(|piece| piece.end <= a);
        for piece in list[from..].iter().take_while(|piece| piece.start < b) {
            let (lo, hi) = (a.max(piece.start), b.min(piece.end));
            let at = piece.x + u128::from(lo - piece.start);
            let bar = H3Bar {
                x: at as f64,
                end: (at + u128::from(hi - lo)) as f64,
                width: hi - lo,
                frame_type: h.frame_type,
                stream_id: h.stream_id,
                row: h.row,
            };
            h3.push((at, bar));
        }
    }
    h3.sort_by_key(|&(at, _)| at);
    p.h3 = h3.into_iter().map(|(_, bar)| bar).collect();

    p.packet_dominant = Dominant::new(p.packets.iter().map(|b| (b.packet_type, b.length)));
    p.frame_dominant = Dominant::new(p.frames.iter().map(|b| (b.kind, b.width)));
    p.h3_dominant = Dominant::new(p.h3.iter().map(|b| (b.frame_type, b.width)));
    p
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{H3Frame, StreamPart, WireFrame, WirePacket};

    /// A frame of a test packet.
    enum F {
        /// Any frame but STREAM: its type and size.
        T(FrameType, Option<u64>),
        /// A STREAM frame: stream id, offset and length.
        S(u64, u64, u64),
    }

    /// A wire of 1-RTT packets: (length, split, frames). Packet `i` is
    /// logged in event row `i`, number `i`.
    fn wire(packets: Vec<(Option<u64>, Option<Split>, Vec<F>)>) -> Wire {
        let mut w = Wire::default();
        for (i, (length, split, frames)) in (0..).zip(packets) {
            let start = w.frames.len() as u32;
            for f in frames {
                let (frame_type, size) = match f {
                    F::T(t, size) => (t, size),
                    F::S(stream_id, offset, length) => {
                        w.streams.push(StreamPart {
                            frame: w.frames.len() as u32,
                            packet: i,
                            stream_id,
                            offset,
                            length: Some(length),
                            fin: false,
                        });
                        (FrameType::Stream, Some(length))
                    }
                };
                w.frames.push(WireFrame {
                    row: i,
                    frame_type,
                    size,
                });
            }
            w.packets.push(WirePacket {
                row: i,
                t: i as f64,
                packet_type: PacketType::OneRtt,
                number: Some(i as u64),
                path_id: None,
                length,
                split,
                frames: start..w.frames.len() as u32,
            });
        }
        w
    }

    /// Event offsets: row `i` is at byte `100 * i`.
    fn index(n: u64) -> EventIndex {
        EventIndex {
            offset: (0..n).map(|i| 100 * i).collect(),
            ..Default::default()
        }
    }

    fn split(head: u64, payload: u64, prefix_missing: bool) -> Option<Split> {
        Some(Split {
            head,
            payload,
            prefix_missing,
        })
    }

    /// (x, width, kind) of each frame bar.
    fn bars(p: &Packetization) -> Vec<(f64, u64, FrameKind)> {
        p.frames.iter().map(|b| (b.x, b.width, b.kind)).collect()
    }

    /// Asserts that the bars of a row are in order: each one's start and
    /// end are finite, and it ends at or before the next one starts, or the
    /// total.
    fn ordered<T>(bars: &[T], span: impl Fn(&T) -> (f64, f64), total: f64) {
        for (i, b) in bars.iter().enumerate() {
            let (x, end) = span(b);
            assert!(x.is_finite() && x <= end, "bar {i}: {x} {end}");
            let next = bars.get(i + 1).map_or(total, |n| span(n).0);
            assert!(end <= next, "bar {i} ends at {end}, after {next}");
        }
    }

    /// Asserts that every row of `p` is in order.
    fn rows_ordered(p: &Packetization) {
        ordered(&p.packets, |b| (b.x, b.end), p.total);
        ordered(&p.frames, |b| (b.x, b.end), p.total);
        ordered(&p.h3, |b| (b.x, b.end), p.total);
    }

    #[test]
    fn packets_follow_each_other_on_the_wire() {
        let w = wire(vec![
            (Some(100), split(20, 64, false), vec![]),
            // No length: left out (spec §6.6).
            (None, None, vec![]),
            (Some(50), None, vec![]),
        ]);
        let p = packetize(&w, &index(3));
        let got: Vec<_> = p
            .packets
            .iter()
            .map(|b| (b.x, b.length, b.split.map(|s| s.sizes), b.number, b.row))
            .collect();
        assert_eq!(
            got,
            vec![
                (0.0, 100, split(20, 64, false), Some(0), 0),
                (100.0, 50, None, Some(2), 2)
            ]
        );
        assert_eq!(p.total, 150.0);
        assert_eq!(p.packet_dominant.query(0..2), Some(PacketType::OneRtt));
    }

    #[test]
    fn frames_fill_the_payload_and_the_rest_is_unaccounted() {
        use FrameKind::*;
        let w = wire(vec![
            (
                Some(100),
                split(20, 64, false),
                vec![
                    F::T(FrameType::Ack, Some(10)),
                    F::S(4, 0, 30),
                    // Not drawn: no size.
                    F::T(FrameType::Padding, None),
                    F::T(FrameType::Ping, Some(1)),
                ],
            ),
            (Some(50), None, vec![F::T(FrameType::Crypto, Some(20))]),
            // The long-header prefix is not logged: frames start after the
            // packet number.
            (
                Some(48),
                split(2, 30, true),
                vec![F::T(FrameType::Crypto, Some(30))],
            ),
        ]);
        let p = packetize(&w, &index(3));
        assert_eq!(
            bars(&p),
            vec![
                (20.0, 10, Frame(FrameType::Ack)),
                (30.0, 30, Stream(4)),
                (60.0, 1, Frame(FrameType::Ping)),
                // STREAM frame headers fall here too (spec §6.6).
                (61.0, 23, Unaccounted),
                (100.0, 20, Frame(FrameType::Crypto)),
                (120.0, 30, Unaccounted),
                (152.0, 30, Frame(FrameType::Crypto)),
            ]
        );
        let owners: Vec<_> = p.frames.iter().map(|b| (b.packet, b.row)).collect();
        assert_eq!(
            owners,
            vec![(0, 0), (0, 0), (0, 0), (0, 0), (1, 1), (1, 1), (2, 2)]
        );
        assert!(p.warnings.is_empty());
        // By bytes: stream 4 holds 30 of the 54 bytes of bars 1 to 3.
        assert_eq!(p.frame_dominant.query(1..4), Some(Stream(4)));
        assert_eq!(p.frame_dominant.query(4..7), Some(Frame(FrameType::Crypto)));
    }

    #[test]
    fn frames_that_do_not_fit_are_cut_at_the_end_with_a_warning() {
        use FrameKind::*;
        let mut w = wire(vec![
            (
                Some(40),
                None,
                vec![
                    F::T(FrameType::Ack, Some(30)),
                    F::T(FrameType::Ping, Some(20)),
                    F::T(FrameType::MaxData, Some(5)),
                ],
            ),
            (Some(40), split(14, 10, false), vec![F::S(0, 0, 15)]),
        ]);
        w.h3.push(H3Frame {
            row: 9,
            stream_id: 0,
            frame_type: H3FrameType::Data,
            length: Some(15),
        });
        let p = packetize(&w, &index(10));
        assert_eq!(
            bars(&p),
            vec![
                (0.0, 30, Frame(FrameType::Ack)),
                (30.0, 10, Frame(FrameType::Ping)),
                (40.0, 0, Frame(FrameType::MaxData)),
                (54.0, 10, Stream(0)),
            ]
        );
        assert_eq!(p.warnings.count(WarningKind::FramesOverflow), 2);
        assert_eq!(p.warnings.total(), 2);
        // Only the drawn bytes of the cut STREAM frame carry HTTP/3 bytes.
        let h3: Vec<_> = p.h3.iter().map(|b| (b.x, b.width)).collect();
        assert_eq!(h3, vec![(54.0, 10)]);
    }

    #[test]
    fn http3_frames_map_onto_the_first_transmission_of_their_bytes() {
        let mut w = wire(vec![
            // x 0: stream 0 [0, 100) at 0, stream 2 [0, 20) at 100.
            (Some(300), None, vec![F::S(0, 0, 100), F::S(2, 0, 20)]),
            // x 300: [100, 200) at 300, then a retransmission of [0, 100).
            (Some(300), None, vec![F::S(0, 100, 100), F::S(0, 0, 100)]),
            // Left out of the view: [200, 220) is first sent here.
            (None, None, vec![F::S(0, 200, 20)]),
            // x 600: [150, 250), of which [220, 250) is new, at 670.
            (Some(300), None, vec![F::S(0, 150, 100)]),
        ]);
        w.has_h3 = true;
        w.stream_types.insert(2, StreamType::Control);
        w.stream_types.insert(6, StreamType::Push);
        w.stream_types.insert(10, StreamType::QpackEncode);
        let h3 = [
            (0, H3FrameType::Headers, Some(30)),
            (0, H3FrameType::Data, Some(150)),
            (0, H3FrameType::Data, Some(100)),
            (2, H3FrameType::Settings, Some(10)),
            (6, H3FrameType::Data, Some(5)),
            (10, H3FrameType::Unknown, Some(5)),
            (3, H3FrameType::Data, Some(5)),
            (4, H3FrameType::Headers, None),
            (4, H3FrameType::Data, Some(5)),
            (4, H3FrameType::Data, None),
            (8, H3FrameType::Data, Some(7)),
        ];
        for (i, &(stream_id, frame_type, length)) in (10..).zip(&h3) {
            w.h3.push(H3Frame {
                row: i,
                stream_id,
                frame_type,
                length,
            });
        }
        let p = packetize(&w, &index(30));
        assert!(p.has_h3);
        assert_eq!(p.total, 900.0);
        let got: Vec<_> =
            p.h3.iter()
                .map(|b| (b.x, b.width, b.frame_type, b.stream_id, b.row))
                .collect();
        use H3FrameType::*;
        assert_eq!(
            got,
            vec![
                // Request stream 0 starts at offset 0.
                (0.0, 30, Headers, 0, 10),
                // [30, 180) spans the first two packets.
                (30.0, 70, Data, 0, 11),
                // The control stream starts at offset 1 (h3-events-14 §3.3).
                (101.0, 10, Settings, 2, 13),
                (300.0, 80, Data, 0, 11),
                // [180, 280): [200, 220) went in the packet left out, and
                // [250, 280) was never sent.
                (380.0, 20, Data, 0, 12),
                (670.0, 30, Data, 0, 12),
            ]
        );
        // Push, QPACK, an unidirectional stream with no type, and stream 4
        // after its frame without a length, are not mapped.
        assert_eq!(p.warnings.count(WarningKind::H3NoLength), 1);
        assert_eq!(p.warnings.total(), 1);
        let (_, e) = p.warnings.iter().next().unwrap();
        assert_eq!(e.offsets, vec![1700]);
        assert_eq!(p.h3_dominant.query(0..6), Some(Data));
    }

    #[test]
    fn an_http3_frame_of_length_0_has_no_bar() {
        let mut w = wire(vec![(Some(200), None, vec![F::S(0, 0, 100)])]);
        w.has_h3 = true;
        // DATA of length 0 at offset 30, inside the STREAM frame's bytes.
        for (i, (frame_type, length)) in (10..).zip([
            (H3FrameType::Headers, 30),
            (H3FrameType::Data, 0),
            (H3FrameType::Data, 50),
        ]) {
            w.h3.push(H3Frame {
                row: i,
                stream_id: 0,
                frame_type,
                length: Some(length),
            });
        }
        let p = packetize(&w, &index(13));
        let got: Vec<_> = p.h3.iter().map(|b| (b.x, b.width, b.row)).collect();
        assert_eq!(got, vec![(0.0, 30, 10), (30.0, 50, 12)]);
        assert_eq!(p.h3_dominant.len(), 2);
        rows_ordered(&p);
    }

    #[test]
    fn positions_past_u64_max_and_2_pow_53_keep_each_row_in_order() {
        use FrameKind::*;
        // Two packets of u64::MAX bytes and a short one, each with a STREAM
        // frame and HTTP/3 frames on them: x runs past u64::MAX.
        let mut w = wire(vec![
            (Some(u64::MAX), None, vec![F::S(0, 0, 100)]),
            (Some(u64::MAX), None, vec![F::S(0, 100, 100)]),
            (Some(100), None, vec![F::S(4, 0, 50)]),
        ]);
        w.has_h3 = true;
        for (i, (frame_type, length)) in
            (10..).zip([(H3FrameType::Headers, 30), (H3FrameType::Data, 170)])
        {
            w.h3.push(H3Frame {
                row: i,
                stream_id: 0,
                frame_type,
                length: Some(length),
            });
        }
        let p = packetize(&w, &index(12));
        rows_ordered(&p);
        let (p64, p65) = (2f64.powi(64), 2f64.powi(65));
        let packets: Vec<_> = p.packets.iter().map(|b| (b.x, b.end)).collect();
        // 2^65 - 2 + 100 rounds to 2^65 as f64.
        assert_eq!(packets, vec![(0.0, p64), (p64, p65), (p65, p65)]);
        assert_eq!(p.total, p65);
        let frames: Vec<_> = p.frames.iter().map(|b| (b.x, b.end, b.kind)).collect();
        assert_eq!(
            frames,
            vec![
                (0.0, 100.0, Stream(0)),
                (100.0, p64, Unaccounted),
                (p64, p64, Stream(0)),
                (p64, p65, Unaccounted),
                (p65, p65, Stream(4)),
                (p65, p65, Unaccounted),
            ]
        );
        let h3: Vec<_> = p.h3.iter().map(|b| (b.x, b.end, b.width)).collect();
        assert_eq!(
            h3,
            vec![(0.0, 30.0, 30), (30.0, 100.0, 70), (p64, p64, 100)]
        );
        // Just past 2^53, f64 holds only even integers: 2^53 + 3 and
        // 2^53 + 5 both round to 2^53 + 4, so x + length would reach past
        // the next packet's start, but the stored end does not.
        let p53 = 1u64 << 53;
        let w = wire(vec![
            (Some(p53 + 3), None, vec![]),
            (Some(2), None, vec![F::T(FrameType::Ping, Some(1))]),
            (Some(1), None, vec![]),
            (Some(5), None, vec![]),
        ]);
        let p = packetize(&w, &index(4));
        rows_ordered(&p);
        let at = |k: u64| (p53 + k) as f64;
        let packets: Vec<_> = p.packets.iter().map(|b| (b.x, b.end)).collect();
        assert_eq!(
            packets,
            vec![
                (0.0, at(4)),
                (at(4), at(4)),
                (at(4), at(6)),
                (at(6), at(12))
            ]
        );
        assert!(p.packets[1].x + 2.0 > p.packets[2].x);
    }

    #[test]
    fn a_split_past_2_pow_53_keeps_its_segments_inside_the_packet() {
        // At 2^58, f64 holds only multiples of 64. A 50-byte packet at
        // 2^58 + 33 (header 33, payload 1, tag 16): each of its boundaries
        // rounds to 2^58 + 64, but x + 33 would round to 2^58 + 128, past
        // the packet's end.
        let big = (1u64 << 58) + 33;
        let w = wire(vec![
            (Some(big), None, vec![]),
            (
                Some(50),
                split(33, 1, false),
                vec![F::T(FrameType::Ping, Some(1))],
            ),
        ]);
        let p = packetize(&w, &index(2));
        rows_ordered(&p);
        let b = p.packets[1];
        let s = b.split.expect("a split");
        // Each one the exact sum, rounded once.
        let at = |k: u64| (u128::from(big) + u128::from(k)) as f64;
        assert_eq!(
            (b.x, s.payload, s.tag, b.end),
            (at(0), at(33), at(34), at(50))
        );
        assert!(b.x <= s.payload && s.payload <= s.tag && s.tag <= b.end);
        assert!(b.x + 33.0 > b.end);
        // The frames start where the payload does.
        let ping = p.frames.last().map(|f| (f.x, f.end, f.kind));
        assert_eq!(
            ping,
            Some((s.payload, s.tag, FrameKind::Frame(FrameType::Ping)))
        );
    }

    #[test]
    fn without_http3_events_there_is_no_h3_row() {
        let w = wire(vec![(Some(100), None, vec![F::S(0, 0, 50)])]);
        let p = packetize(&w, &index(1));
        assert!(!p.has_h3 && p.h3.is_empty());
    }
}
