//! Stream multiplexing data (spec §6.5): every STREAM frame of one direction
//! on a strip whose x axis is cumulative STREAM data bytes, retransmissions
//! marked, and one waterfall row per stream.

use std::collections::{BTreeMap, HashMap};

use crate::index::EventIndex;
use crate::lod::Dominant;
use crate::warnings::{WarningKind, Warnings};
use crate::wire::Wire;

/// Everything the Streams view draws for one direction of one (trace,
/// group).
#[derive(Debug, Default)]
pub struct Multiplex {
    /// Every STREAM frame in packet order, with x rising.
    pub items: Vec<StreamItem>,
    /// One waterfall row per stream, in the order of each stream's first
    /// frame.
    pub rows: Vec<StreamRow>,
    /// x is frame index, each frame 1 wide, because some STREAM frame has
    /// no `raw.length` (spec §6.5).
    pub by_index: bool,
    /// The strip's extent: total STREAM data bytes, or the frame count.
    pub total: f64,
    /// The dominant stream (`StreamItem::stream`) of any range of items,
    /// weighted by width (spec §7).
    pub dominant: Dominant<u32>,
    /// Warnings found while deriving (spec §9.2).
    pub warnings: Warnings,
}

/// One STREAM frame on the strip.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StreamItem {
    /// Its start and end on the strip: its width is its data length, or 1
    /// in frame index mode. Both come from one exact running sum, so an
    /// item ends where the next one starts, also where f64 rounds.
    pub x: f64,
    pub end: f64,
    /// Index into `Multiplex::rows`.
    pub stream: u32,
    pub offset: u64,
    /// `raw.length`, the data length (quic-events-14 §8.13.9).
    pub length: Option<u64>,
    /// `[offset, offset + length)` overlaps bytes of the stream seen
    /// earlier in this direction (spec §6.5).
    pub retransmission: bool,
    /// The event the frame was logged in.
    pub row: u32,
    /// The packet that carried it: its number and time, ms since the
    /// group's first event.
    pub packet_number: Option<u64>,
    pub t: f64,
}

/// One stream of the waterfall.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StreamRow {
    pub stream_id: u64,
    /// The start of its first frame and the end of its last on the strip.
    pub first: f64,
    pub last: f64,
    pub frames: u64,
    /// The data bytes of its frames.
    pub bytes: u64,
    /// The data bytes of its frames that overlap bytes seen earlier.
    pub retransmitted: u64,
}

/// The byte ranges of one stream seen so far: disjoint, with touching ranges
/// merged, start → end.
#[derive(Debug, Default)]
pub(crate) struct Seen(BTreeMap<u64, u64>);

impl Seen {
    /// Adds `[a, b)`, and calls `fresh` with each part of it not seen
    /// before, in order. Returns whether any of it had been seen. O(log k)
    /// per range, plus the ranges it merges.
    pub(crate) fn add(&mut self, a: u64, b: u64, mut fresh: impl FnMut(u64, u64)) -> bool {
        if a >= b {
            return false;
        }
        let (mut start, mut end, mut cursor, mut seen) = (a, b, a, false);
        if let Some((&s, &e)) = self.0.range(..a).next_back()
            && e >= a
        {
            self.0.remove(&s);
            (start, end, cursor) = (s, end.max(e), e);
            seen = e > a;
        }
        while let Some((&s, &e)) = self.0.range(a..=b).next() {
            self.0.remove(&s);
            if s > cursor {
                fresh(cursor, s);
            }
            seen |= s < b;
            cursor = cursor.max(e);
            end = end.max(e);
        }
        if cursor < b {
            fresh(cursor, b);
        }
        self.0.insert(start, end);
        seen
    }
}

/// Derives the Streams view (spec §6.5) from a wire image. `index` is the
/// trace's, for the warnings' byte offsets.
pub fn multiplex(wire: &Wire, index: &EventIndex) -> Multiplex {
    let mut m = Multiplex::default();
    let offset_of = |row: u32| index.offset.get(row as usize).copied();
    for s in wire.streams.iter().filter(|s| s.length.is_none()) {
        let row = wire.frames.get(s.frame as usize).map_or(0, |f| f.row);
        m.warnings.add(WarningKind::StreamNoLength, offset_of(row));
    }
    m.by_index = !m.warnings.is_empty();
    let mut ids: HashMap<u64, u32> = HashMap::new();
    let mut seen: Vec<Seen> = Vec::new();
    // In u128, a sum of u64 lengths never overflows.
    let mut x: u128 = 0;
    for s in &wire.streams {
        let stream = *ids.entry(s.stream_id).or_insert_with(|| {
            m.rows.push(StreamRow {
                stream_id: s.stream_id,
                first: x as f64,
                last: x as f64,
                frames: 0,
                bytes: 0,
                retransmitted: 0,
            });
            seen.push(Seen::default());
            m.rows.len() as u32 - 1
        });
        // The bytes of the frame not seen before, and those seen.
        let (mut fresh, mut overlap) = (0, 0);
        let retransmission = match (s.length, seen.get_mut(stream as usize)) {
            (Some(len), Some(seen)) => {
                let end = s.offset.saturating_add(len);
                let r = seen.add(s.offset, end, |a, b| fresh += b - a);
                overlap = end - s.offset - fresh;
                r
            }
            _ => false,
        };
        let width = if m.by_index { 1 } else { s.length.unwrap_or(0) };
        let packet = wire.packets.get(s.packet as usize);
        let start = x;
        x += u128::from(width);
        m.items.push(StreamItem {
            x: start as f64,
            end: x as f64,
            stream,
            offset: s.offset,
            length: s.length,
            retransmission,
            row: wire.frames.get(s.frame as usize).map_or(0, |f| f.row),
            packet_number: packet.and_then(|p| p.number),
            t: packet.map_or(0.0, |p| p.t),
        });
        if let Some(r) = m.rows.get_mut(stream as usize) {
            r.last = x as f64;
            r.frames += 1;
            r.bytes = r.bytes.saturating_add(s.length.unwrap_or(0));
            r.retransmitted = r.retransmitted.saturating_add(overlap);
        }
    }
    m.total = x as f64;
    m.dominant = Dominant::new(m.items.iter().map(|i| {
        let w = if m.by_index { 1 } else { i.length.unwrap_or(0) };
        (i.stream, w)
    }));
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{FrameType, PacketType, StreamPart, Wire, WireFrame, WirePacket};

    /// A wire with one 1-RTT packet per STREAM frame: (stream, offset,
    /// length). Packet `i` is number `10 + i` at `i` ms, logged in event
    /// row `i`.
    fn wire(parts: &[(u64, u64, Option<u64>)]) -> Wire {
        let mut w = Wire::default();
        for (i, &(stream_id, offset, length)) in (0..).zip(parts) {
            w.packets.push(WirePacket {
                row: i,
                t: i as f64,
                packet_type: PacketType::OneRtt,
                number: Some(10 + i as u64),
                path_id: None,
                length: Some(1000),
                split: None,
                frames: i..i + 1,
            });
            w.frames.push(WireFrame {
                row: i,
                frame_type: FrameType::Stream,
                size: length,
            });
            w.streams.push(StreamPart {
                frame: i,
                packet: i,
                stream_id,
                offset,
                length,
                fin: false,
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

    fn xs(m: &Multiplex) -> Vec<f64> {
        m.items.iter().map(|i| i.x).collect()
    }

    fn retransmissions(m: &Multiplex) -> Vec<bool> {
        m.items.iter().map(|i| i.retransmission).collect()
    }

    /// Asserts that every item's start and end are finite, that it ends
    /// where the next one starts, and that the last ends at the total.
    fn ordered(m: &Multiplex) {
        for (i, it) in m.items.iter().enumerate() {
            assert!(it.x.is_finite() && it.x <= it.end, "item {i}: {it:?}");
            let next = m.items.get(i + 1).map_or(m.total, |n| n.x);
            assert_eq!(it.end, next, "item {i}");
        }
    }

    #[test]
    fn x_is_cumulative_stream_data_bytes_in_packet_order() {
        let w = wire(&[(0, 0, Some(100)), (4, 0, Some(50)), (0, 100, Some(100))]);
        let m = multiplex(&w, &index(3));
        assert!(!m.by_index);
        assert_eq!(xs(&m), vec![0.0, 100.0, 150.0]);
        assert_eq!(m.total, 250.0);
        let ends: Vec<_> = m.items.iter().map(|i| i.end).collect();
        assert_eq!(ends, vec![100.0, 150.0, 250.0]);
        let i = &m.items[2];
        assert_eq!(
            (i.stream, i.offset, i.length, i.packet_number, i.t, i.row),
            (0, 100, Some(100), Some(12), 2.0, 2)
        );
        assert!(m.warnings.is_empty());
    }

    #[test]
    fn a_frame_overlapping_bytes_already_seen_is_a_retransmission() {
        let w = wire(&[
            (0, 0, Some(100)),
            // Partial overlap: [50, 150) against [0, 100).
            (0, 50, Some(100)),
            // Exact repeat.
            (0, 0, Some(100)),
            // Adjacent, after a gap, and the gap filled: all new bytes.
            (0, 150, Some(10)),
            (0, 300, Some(10)),
            (0, 160, Some(140)),
            // A bare FIN at a seen offset carries no bytes.
            (0, 50, Some(0)),
            // Another stream's bytes are its own.
            (4, 0, Some(100)),
            // Inside the merged [0, 310).
            (0, 305, Some(1)),
            // Ends where seen bytes start: no overlap.
            (4, 200, Some(10)),
            (4, 190, Some(10)),
        ]);
        let m = multiplex(&w, &index(11));
        assert_eq!(
            retransmissions(&m),
            vec![
                false, true, true, false, false, false, false, false, true, false, false
            ]
        );
        let rows: Vec<_> = m
            .rows
            .iter()
            .map(|r| (r.stream_id, r.frames, r.bytes, r.retransmitted))
            .collect();
        // Only the bytes seen before count as retransmitted: 50 of the
        // partial overlap, 100 of the repeat and 1 inside [0, 310).
        assert_eq!(rows, vec![(0, 8, 461, 151), (4, 3, 120, 0)]);
    }

    #[test]
    fn a_missing_length_puts_the_strip_on_frame_index() {
        // spec §6.5: the x axis falls back to frame index, with a warning.
        let w = wire(&[
            (0, 0, Some(100)),
            (4, 0, None),
            (0, 0, Some(100)),
            (8, 0, None),
        ]);
        let m = multiplex(&w, &index(4));
        assert!(m.by_index);
        assert_eq!(xs(&m), vec![0.0, 1.0, 2.0, 3.0]);
        assert_eq!(m.total, 4.0);
        assert!(m.items.iter().all(|i| i.end - i.x == 1.0));
        // Retransmission still comes from offset and raw.length.
        assert_eq!(retransmissions(&m), vec![false, false, true, false]);
        assert_eq!(m.warnings.count(WarningKind::StreamNoLength), 2);
        assert_eq!(m.warnings.total(), 2);
        let (_, e) = m.warnings.iter().next().unwrap();
        assert_eq!(e.offsets, vec![100, 300]);
    }

    #[test]
    fn waterfall_rows_span_from_first_to_last_frame_in_first_frame_order() {
        let w = wire(&[
            (8, 0, Some(10)),
            (0, 0, Some(20)),
            (8, 10, Some(30)),
            (4, 0, Some(5)),
            (0, 20, Some(1)),
        ]);
        let m = multiplex(&w, &index(5));
        let rows: Vec<_> = m
            .rows
            .iter()
            .map(|r| (r.stream_id, r.first, r.last))
            .collect();
        assert_eq!(rows, vec![(8, 0.0, 60.0), (0, 10.0, 66.0), (4, 60.0, 65.0)]);
        let streams: Vec<_> = m.items.iter().map(|i| i.stream).collect();
        assert_eq!(streams, vec![0, 1, 0, 2, 1]);
    }

    #[test]
    fn the_dominant_stream_is_kept_per_range_of_frames() {
        let w = wire(&[
            (0, 0, Some(10)),
            (4, 0, Some(1000)),
            (0, 10, Some(10)),
            (0, 20, Some(10)),
        ]);
        let m = multiplex(&w, &index(4));
        // By bytes: stream 4 holds 1000 of 1030.
        assert_eq!(m.dominant.query(0..4), Some(1));
        assert_eq!(m.dominant.query(2..4), Some(0));
        assert_eq!(m.dominant.len(), 4);
    }

    #[test]
    fn positions_past_u64_max_and_2_pow_53_keep_the_items_in_order() {
        // Two frames of u64::MAX bytes and a short one: x runs past
        // u64::MAX, and the short frame still starts where the second ends.
        let w = wire(&[
            (0, 0, Some(u64::MAX)),
            (4, 0, Some(u64::MAX)),
            (8, 0, Some(100)),
        ]);
        let m = multiplex(&w, &index(3));
        ordered(&m);
        let (p64, p65) = (2f64.powi(64), 2f64.powi(65));
        let spans: Vec<_> = m.items.iter().map(|i| (i.x, i.end)).collect();
        // 2^65 + 100 rounds to 2^65 as f64.
        assert_eq!(spans, vec![(0.0, p64), (p64, p65), (p65, p65)]);
        assert_eq!(m.total, p65);
        let rows: Vec<_> = m.rows.iter().map(|r| (r.first, r.last)).collect();
        assert_eq!(rows, vec![(0.0, p64), (p64, p65), (p65, p65)]);
        // Just past 2^53, f64 holds only even integers: 2^53 + 3 and
        // 2^53 + 5 both round to 2^53 + 4, so x + width would reach past
        // the next item's start, but the stored end does not.
        let p53 = 1u64 << 53;
        let w = wire(&[
            (0, 0, Some(p53 + 3)),
            (4, 0, Some(2)),
            (8, 0, Some(1)),
            (12, 0, Some(5)),
        ]);
        let m = multiplex(&w, &index(4));
        ordered(&m);
        let at = |k: u64| (p53 + k) as f64;
        let spans: Vec<_> = m.items.iter().map(|i| (i.x, i.end)).collect();
        assert_eq!(
            spans,
            vec![
                (0.0, at(4)),
                (at(4), at(4)),
                (at(4), at(6)),
                (at(6), at(12))
            ]
        );
        assert!(m.items[1].x + 2.0 > m.items[2].x);
    }

    #[test]
    fn seen_reports_the_new_parts_of_a_range() {
        let mut seen = Seen::default();
        let mut add = |a, b| {
            let mut fresh = Vec::new();
            let overlap = seen.add(a, b, |x, y| fresh.push((x, y)));
            (overlap, fresh)
        };
        assert_eq!(add(10, 20), (false, vec![(10, 20)]));
        assert_eq!(add(30, 40), (false, vec![(30, 40)]));
        assert_eq!(add(0, 50), (true, vec![(0, 10), (20, 30), (40, 50)]));
        assert_eq!(add(50, 60), (false, vec![(50, 60)]));
        assert_eq!(add(5, 5), (false, vec![]));
        assert_eq!(add(59, u64::MAX), (true, vec![(60, u64::MAX)]));
        assert_eq!(seen.0.len(), 1);
    }
}
