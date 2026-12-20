//! The Packets view (spec §6.6): one direction on an x axis of cumulative
//! bytes on the wire, in three rows: packets with their segments, the QUIC
//! frames inside them, and, when the group has them, HTTP/3 frames on the
//! STREAM bytes that first carried them.
//!
//! Each row is one row of [`crate::bytes_view`], so a frame costs O(W log n)
//! for a view W points wide, whatever the number of packets and frames.
//!
//! On the development Mac, in release, a hovered frame over 10M packets of 3
//! frames each and 10M HTTP/3 frames takes about 5 ms zoomed out while its
//! bars are not in the cache, about 1 ms once they are, and under 0.1 ms
//! zoomed in (`a_frame_of_10m_packets_stays_within_budget`).

use egui::{Color32, Id, LayerId, Order, Rangef, Rect, Shape, Stroke, pos2};
use qlog_core::packetization::{FrameBar, FrameKind, H3Bar, PacketBar, Packetization};
use qlog_core::wire::{AEAD_TAG, FRAME_TYPES, H3_FRAME_TYPES, H3FrameType, PacketType};

use crate::bytes_view::{
    self, Column, EXTENSION, Frame, Hit, Layout, PALETTE, UNACCOUNTED, View, axis, count, darker,
    lighter, opening, row, stream_color,
};

/// The height of one row, in points.
pub const ROW: f32 = 28.0;

/// The space between rows, in points.
pub const GAP: f32 = 8.0;

/// The side of the mark on a packet whose long-header prefix is not logged,
/// in points.
const PREFIX_MARK: f32 = 6.0;

/// What a hit is: an index into one of the rows of [`Packetization`]; or,
/// in a crowded row, the index of the item at a column's middle, and the
/// column.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Item {
    Packet(usize),
    Frame(usize),
    H3(usize),
    PacketColumn(usize, Column<PacketType>),
    FrameColumn(usize, Column<FrameKind>),
    H3Column(usize, Column<H3FrameType>),
}

/// A packet type's colour: the draft's types (quic-events-14 §8.6) from the
/// palette, extension types grey.
pub fn packet_color(t: PacketType) -> Color32 {
    let i = match t {
        PacketType::Initial => 0,
        PacketType::Handshake => 4,
        PacketType::ZeroRtt => 1,
        PacketType::OneRtt => 2,
        PacketType::Retry => 3,
        PacketType::VersionNegotiation => 5,
        PacketType::StatelessReset => 6,
        PacketType::Unknown => 7,
        PacketType::Extension(_) => return EXTENSION,
    };
    PALETTE[i]
}

/// A frames-row bar's colour: a STREAM frame its stream's, another of the
/// draft's frame types (quic-events-14 §8.13) a palette colour by its place
/// in the draft, an extension type grey, and unaccounted bytes mid grey.
pub fn kind_color(k: FrameKind) -> Color32 {
    match k {
        FrameKind::Stream(id) => stream_color(id),
        FrameKind::Frame(t) => FRAME_TYPES
            .iter()
            .position(|(_, d)| *d == t)
            .map_or(EXTENSION, |i| PALETTE[i % PALETTE.len()]),
        FrameKind::Unaccounted => UNACCOUNTED,
    }
}

/// An HTTP/3 frame type's colour: the draft's types (h3-events-14 §4.2) from
/// the palette by their place in the draft, extension types grey.
pub fn h3_color(t: H3FrameType) -> Color32 {
    H3_FRAME_TYPES
        .iter()
        .position(|(_, d)| *d == t)
        .map_or(EXTENSION, |i| PALETTE[i % PALETTE.len()])
}

/// The band of row `n`, counted from the top of `f`, cut to it.
fn band(f: &Frame, n: usize) -> Rangef {
    let top = f.rect.top() + n as f32 * (ROW + GAP);
    Rangef::new(top.min(f.rect.bottom()), (top + ROW).min(f.rect.bottom()))
}

/// Lays the view out in `f`: the axis, then the packets, frames and (only
/// when the group has the direction's HTTP/3 frame event) HTTP/3 rows.
pub fn layout(p: &Packetization, f: &Frame) -> Layout<Item> {
    let mut out = Layout::default();
    if !f.valid() {
        return out;
    }
    axis(f, false, &mut out);
    packets(p, f, band(f, 0), &mut out);
    let frames = band(f, 1);
    let span = |b: &FrameBar| (b.x, b.end);
    for (rect, i, column) in row(f, frames, &p.frames, span, &p.frame_dominant) {
        // A frame cut to nothing by an overflow, or logged with size 0,
        // has no bar.
        let Some(bar) = p.frames.get(i).filter(|b| column.is_some() || b.width > 0) else {
            continue;
        };
        let color = kind_color(column.map_or(bar.kind, |c| c.key));
        out.shapes.push(Shape::rect_filled(rect, 0.0, color));
        let item = match column {
            Some(c) => Item::FrameColumn(i, c),
            None => Item::Frame(i),
        };
        out.hits.push(Hit { rect, item });
    }
    out.labels.push((frames.center(), "frames".to_owned()));
    if p.has_h3 {
        let h3 = band(f, 2);
        let span = |b: &H3Bar| (b.x, b.end);
        for (rect, i, column) in row(f, h3, &p.h3, span, &p.h3_dominant) {
            // An HTTP/3 frame of no bytes has no bar either.
            let Some(bar) = p.h3.get(i).filter(|b| column.is_some() || b.width > 0) else {
                continue;
            };
            let color = h3_color(column.map_or(bar.frame_type, |c| c.key));
            out.shapes.push(Shape::rect_filled(rect, 0.0, color));
            let item = match column {
                Some(c) => Item::H3Column(i, c),
                None => Item::H3(i),
            };
            out.hits.push(Hit { rect, item });
        }
        out.labels.push((h3.center(), "HTTP/3".to_owned()));
    }
    out
}

/// The packets row. Each packet on its own is a bar in its type's colour,
/// split into its segments (spec §5.9): the header, or only the packet number
/// for a long-header packet, darker; the payload; the AEAD tag lighter. A
/// long-header packet whose prefix is not logged gets a mark in its top left
/// corner. A line of the background parts packets wide enough to show it.
fn packets(p: &Packetization, f: &Frame, band: Rangef, out: &mut Layout<Item>) {
    let span = |b: &PacketBar| (b.x, b.end);
    for (rect, i, column) in row(f, band, &p.packets, span, &p.packet_dominant) {
        let Some(bar) = p.packets.get(i) else {
            continue;
        };
        let base = packet_color(column.map_or(bar.packet_type, |c| c.key));
        out.shapes.push(Shape::rect_filled(rect, 0.0, base));
        let item = match column {
            Some(c) => Item::PacketColumn(i, c),
            None => Item::Packet(i),
        };
        out.hits.push(Hit { rect, item });
        if column.is_some() {
            continue;
        }
        if let Some(s) = bar.split {
            for (a, b, color) in [
                (bar.x, s.payload, darker(base, 0.6)),
                (s.tag, bar.end, lighter(base, 0.45)),
            ] {
                let (x0, x1) = (f.x(a), f.x(b));
                if x0 < x1 {
                    let r = Rect::from_x_y_ranges(x0..=x1, band);
                    out.shapes.push(Shape::rect_filled(r, 0.0, color));
                }
            }
            if s.sizes.prefix_missing && f.lo <= bar.x {
                let side = PREFIX_MARK.min(rect.width()).min(band.span());
                let corner = pos2(rect.left(), band.min);
                out.shapes.push(Shape::convex_polygon(
                    vec![
                        corner,
                        corner + egui::vec2(side, 0.0),
                        corner + egui::vec2(0.0, side),
                    ],
                    f.fg,
                    Stroke::NONE,
                ));
            }
        }
        if rect.width() >= 4.0 && f.lo <= bar.x {
            out.shapes
                .push(Shape::vline(rect.left(), band, Stroke::new(1.0, f.bg)));
        }
    }
    out.labels.push((band.center(), "packets".to_owned()));
}

/// The event a pick of `item` selects: the packet event; the frames event
/// for a frame attached from `frames_created` or `frames_parsed`, else the
/// packet event; the HTTP/3 frame event. A column selects the event of the
/// item at its middle.
pub fn event(p: &Packetization, item: Item) -> Option<u32> {
    match item {
        Item::Packet(i) | Item::PacketColumn(i, _) => p.packets.get(i).map(|b| b.row),
        Item::Frame(i) | Item::FrameColumn(i, _) => p.frames.get(i).map(|b| b.row),
        Item::H3(i) | Item::H3Column(i, _) => p.h3.get(i).map(|b| b.row),
    }
}

/// `[a, b)` with its length: exact byte ranges (spec §6.6).
fn range(a: f64, b: f64, len: u64) -> String {
    format!("[{a:.0}, {b:.0}) {}", count(len, "byte"))
}

/// The first line of a column's readout: its byte range, how many items
/// reach into it, and what most of its bytes are.
fn column<K>(c: &Column<K>, noun: &str, key: &str) -> String {
    let n = count(c.count as u64, noun);
    format!("column [{:.0}, {:.0}), {n}, mostly {key}", c.v0, c.v1)
}

/// A packet's type and number, as "1RTT 7".
fn packet_name(p: &Packetization, b: &PacketBar) -> String {
    let t = b.packet_type.name(&p.extensions);
    match b.number {
        Some(n) => format!("{t} {n}"),
        None => format!("{t}, no packet number"),
    }
}

/// The hover readout of `item` (spec §6.6): its exact byte range and what it
/// is. A packet: its type and number, and its segments. A frame: its type,
/// or its stream for STREAM data, and its packet. An HTTP/3 frame: its type
/// and stream. A column: its byte range, item count and dominant type or
/// stream, then the item at its middle.
pub fn readout(p: &Packetization, item: Item) -> String {
    let mut out = Vec::new();
    match item {
        Item::Packet(i) => {
            let Some(b) = p.packets.get(i) else {
                return String::new();
            };
            out.push(packet_name(p, b));
            out.push(range(b.x, b.end, b.length));
            if let Some(s) = b.split {
                let head = if s.sizes.prefix_missing {
                    "packet number (long-header prefix not logged)"
                } else {
                    "header"
                };
                out.push(format!("{head} {}", range(b.x, s.payload, s.sizes.head)));
                out.push(format!(
                    "payload {}",
                    range(s.payload, s.tag, s.sizes.payload)
                ));
                out.push(format!("AEAD tag {}", range(s.tag, b.end, AEAD_TAG)));
            }
        }
        Item::Frame(i) => {
            let Some(b) = p.frames.get(i) else {
                return String::new();
            };
            out.push(match b.kind {
                FrameKind::Frame(t) => t.name(&p.extensions).to_owned(),
                FrameKind::Stream(id) => format!("stream data of stream {id}"),
                FrameKind::Unaccounted => {
                    "unaccounted: no logged size covers these bytes".to_owned()
                }
            });
            out.push(range(b.x, b.end, b.width));
            if let Some(packet) = p.packets.get(b.packet as usize) {
                out.push(format!("in {}", packet_name(p, packet)));
            }
        }
        Item::H3(i) => {
            let Some(b) = p.h3.get(i) else {
                return String::new();
            };
            let t = b.frame_type.name(&p.extensions);
            out.push(format!("HTTP/3 {t} on stream {}", b.stream_id));
            out.push(range(b.x, b.end, b.width));
        }
        Item::PacketColumn(i, c) => {
            out.push(column(&c, "packet", c.key.name(&p.extensions)));
            out.push(readout(p, Item::Packet(i)));
        }
        Item::FrameColumn(i, c) => {
            let key = match c.key {
                FrameKind::Frame(t) => t.name(&p.extensions).to_owned(),
                FrameKind::Stream(id) => format!("stream {id}"),
                FrameKind::Unaccounted => "unaccounted bytes".to_owned(),
            };
            out.push(column(&c, "frame", &key));
            out.push(readout(p, Item::Frame(i)));
        }
        Item::H3Column(i, c) => {
            out.push(column(&c, "HTTP/3 frame", c.key.name(&p.extensions)));
            out.push(readout(p, Item::H3(i)));
        }
    }
    out.join("\n")
}

/// The layer the view paints on (spec §7). Export reads it back (spec §8).
pub fn layer() -> LayerId {
    LayerId::new(Order::Background, Id::unique("qlog-viewer packets view"))
}

/// Draws the view in the space left in `ui`, on [`layer`], under `title`.
/// The range shown is kept under `id`. The hover readout shows only when
/// `hover` is true. Returns the rect the view covers, the event row a click
/// picked, and the hover readout shown, if any.
pub fn show(
    ui: &mut egui::Ui,
    p: &Packetization,
    id: Id,
    title: &str,
    hover: bool,
) -> (Rect, Option<u32>, Option<String>) {
    let view = View {
        layer: layer(),
        id,
        open: opening(p.total),
        title,
        unit: "bytes",
        hover,
    };
    let body = |_: &mut egui::Ui, f: &Frame| layout(p, f);
    let (rect, picked, shown) = bytes_view::show(ui, &view, body, |item| readout(p, item));
    (rect, picked.and_then(|item| event(p, item)), shown)
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::vec2;
    use qlog_core::lod::Dominant;
    use qlog_core::packetization::SplitBar;
    use qlog_core::wire::{FrameType, Split};

    use crate::bytes_view::{Column, nearest};

    /// 1 point per byte: x = 100 + v over 0..300, rows from y 20 to 220.
    fn frame(lo: f64, hi: f64) -> Frame {
        Frame {
            rect: Rect::from_min_size(pos2(100.0, 20.0), vec2(300.0, 200.0)),
            lo,
            hi,
            fg: Color32::WHITE,
            bg: Color32::BLACK,
        }
    }

    /// An Initial packet of 100 bytes whose long-header prefix is not
    /// logged (2-byte packet number, 82 bytes of payload), then a 1-RTT
    /// packet of 200 bytes (header 20, payload 164) with a STREAM frame of
    /// stream 4 (100 bytes), an ACK (10) and 54 unaccounted bytes; HTTP/3
    /// DATA on the first 60 bytes of the stream.
    fn two() -> Packetization {
        let packets = vec![
            PacketBar {
                x: 0.0,
                end: 100.0,
                length: 100,
                split: Some(SplitBar {
                    sizes: Split {
                        head: 2,
                        payload: 82,
                        prefix_missing: true,
                    },
                    payload: 2.0,
                    tag: 84.0,
                }),
                packet_type: PacketType::Initial,
                number: Some(0),
                row: 1,
            },
            PacketBar {
                x: 100.0,
                end: 300.0,
                length: 200,
                split: Some(SplitBar {
                    sizes: Split {
                        head: 20,
                        payload: 164,
                        prefix_missing: false,
                    },
                    payload: 120.0,
                    tag: 284.0,
                }),
                packet_type: PacketType::OneRtt,
                number: Some(7),
                row: 2,
            },
        ];
        let bar = |x, width, kind, packet, row| FrameBar {
            x,
            end: x + width as f64,
            width,
            kind,
            packet,
            row,
        };
        let frames = vec![
            bar(2.0, 82, FrameKind::Frame(FrameType::Crypto), 0, 1),
            bar(120.0, 100, FrameKind::Stream(4), 1, 2),
            bar(220.0, 10, FrameKind::Frame(FrameType::Ack), 1, 3),
            bar(230.0, 0, FrameKind::Frame(FrameType::Ping), 1, 3),
            bar(230.0, 54, FrameKind::Unaccounted, 1, 2),
        ];
        let h3 = vec![H3Bar {
            x: 120.0,
            end: 180.0,
            width: 60,
            frame_type: H3FrameType::Data,
            stream_id: 4,
            row: 9,
        }];
        Packetization {
            packet_dominant: Dominant::new(packets.iter().map(|b| (b.packet_type, b.length))),
            frame_dominant: Dominant::new(frames.iter().map(|b| (b.kind, b.width))),
            h3_dominant: Dominant::new(h3.iter().map(|b| (b.frame_type, b.width))),
            packets,
            frames,
            h3,
            has_h3: true,
            total: 300.0,
            ..Default::default()
        }
    }

    /// The filled rects among `shapes`: rect and colour.
    fn rects(shapes: &[Shape]) -> Vec<(Rect, Color32)> {
        shapes
            .iter()
            .filter_map(|s| match s {
                Shape::Rect(r) => Some((r.rect, r.fill)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn packets_show_their_segments_and_a_mark_when_the_prefix_is_not_logged() {
        let p = two();
        let l = layout(&p, &frame(0.0, 300.0));
        let at = |a: f32, b: f32| Rect::from_x_y_ranges(a..=b, 20.0..=48.0);
        let (initial, one) = (
            packet_color(PacketType::Initial),
            packet_color(PacketType::OneRtt),
        );
        assert_eq!(
            rects(&l.shapes)[..6],
            [
                // The whole packet, then its packet number and its tag.
                (at(100.0, 200.0), initial),
                (at(100.0, 102.0), darker(initial, 0.6)),
                (at(184.0, 200.0), lighter(initial, 0.45)),
                (at(200.0, 400.0), one),
                (at(200.0, 220.0), darker(one, 0.6)),
                (at(384.0, 400.0), lighter(one, 0.45)),
            ]
        );
        // One mark, on the Initial packet's top left corner.
        let marks: Vec<&Shape> = l
            .shapes
            .iter()
            .filter(|s| matches!(s, Shape::Path(_)))
            .collect();
        assert_eq!(marks.len(), 1);
        let Shape::Path(mark) = marks[0] else {
            unreachable!()
        };
        assert_eq!(
            mark.points,
            vec![pos2(100.0, 20.0), pos2(106.0, 20.0), pos2(100.0, 26.0)]
        );
        // A line of the background at each packet's start.
        let lines: Vec<f32> = l
            .shapes
            .iter()
            .filter_map(|s| match s {
                Shape::LineSegment { points, stroke } if stroke.color == Color32::BLACK => {
                    Some(points[0].x)
                }
                _ => None,
            })
            .collect();
        assert_eq!(lines, [100.0, 200.0]);
        // Zoomed past the start of the Initial packet: neither its mark nor
        // its line, which would stand at the view's edge.
        let l = layout(&p, &frame(50.0, 300.0));
        assert!(!l.shapes.iter().any(|s| matches!(s, Shape::Path(_))));
        let lines: Vec<f32> = l
            .shapes
            .iter()
            .filter_map(|s| match s {
                Shape::LineSegment { points, stroke } if stroke.color == Color32::BLACK => {
                    Some(points[0].x)
                }
                _ => None,
            })
            .collect();
        assert_eq!(lines, [160.0]);
    }

    #[test]
    fn frames_lie_inside_their_packets_with_unaccounted_bytes_grey() {
        let p = two();
        let l = layout(&p, &frame(0.0, 300.0));
        let at = |a: f32, b: f32| Rect::from_x_y_ranges(a..=b, 56.0..=84.0);
        let frames: Vec<(Rect, Color32)> = rects(&l.shapes)
            .into_iter()
            .filter(|(r, _)| r.top() == 56.0)
            .collect();
        assert_eq!(
            frames,
            [
                (
                    at(102.0, 184.0),
                    kind_color(FrameKind::Frame(FrameType::Crypto))
                ),
                (at(220.0, 320.0), stream_color(4)),
                (
                    at(320.0, 330.0),
                    kind_color(FrameKind::Frame(FrameType::Ack))
                ),
                (at(330.0, 384.0), UNACCOUNTED),
            ]
        );
        // The PING cut to nothing has no bar and no hit.
        assert!(!l.hits.iter().any(|h| h.item == Item::Frame(3)));
        assert_eq!(nearest(&l.hits, pos2(325.0, 70.0)), Some(Item::Frame(2)));
        assert_eq!(event(&p, Item::Frame(2)), Some(3));
    }

    #[test]
    fn the_http3_row_is_there_only_when_the_group_has_http3_frames() {
        let mut p = two();
        let l = layout(&p, &frame(0.0, 300.0));
        let names: Vec<&str> = l.labels.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(names, ["packets", "frames", "HTTP/3"]);
        let h3 = Rect::from_x_y_ranges(220.0..=280.0, 92.0..=120.0);
        assert!(rects(&l.shapes).contains(&(h3, h3_color(H3FrameType::Data))));
        assert_eq!(nearest(&l.hits, h3.center()), Some(Item::H3(0)));
        assert_eq!(event(&p, Item::H3(0)), Some(9));
        // An HTTP/3 bar of no bytes is not drawn, as a frame of no bytes is
        // not.
        p.h3.push(H3Bar {
            x: 250.0,
            end: 250.0,
            width: 0,
            frame_type: H3FrameType::Headers,
            stream_id: 8,
            row: 10,
        });
        let l = layout(&p, &frame(0.0, 300.0));
        assert!(!l.hits.iter().any(|h| h.item == Item::H3(1)));
        let h3_row: Vec<_> = rects(&l.shapes)
            .into_iter()
            .filter(|(r, _)| r.top() == 92.0)
            .collect();
        assert_eq!(h3_row, [(h3, h3_color(H3FrameType::Data))]);
        p.has_h3 = false;
        let l = layout(&p, &frame(0.0, 300.0));
        let names: Vec<&str> = l.labels.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(names, ["packets", "frames"]);
        assert!(!l.hits.iter().any(|h| matches!(h.item, Item::H3(_))));
    }

    #[test]
    fn a_split_packet_past_2_pow_53_stays_inside_its_bar() {
        // At 2^58, f64 holds only multiples of 64. A 50-byte packet at
        // 2^58 + 33 (header 33, payload 1, tag 16): A6 rounds each of its
        // boundaries from the exact sum, all to 2^58 + 64, where x + 33
        // would give 2^58 + 128, past the packet's end.
        let x = (1u128 << 58) + 33;
        let at = |k: u128| (x + k) as f64;
        let packets = vec![PacketBar {
            x: at(0),
            end: at(50),
            length: 50,
            split: Some(SplitBar {
                sizes: Split {
                    head: 33,
                    payload: 1,
                    prefix_missing: false,
                },
                payload: at(33),
                tag: at(34),
            }),
            packet_type: PacketType::OneRtt,
            number: Some(0),
            row: 0,
        }];
        let p = Packetization {
            packet_dominant: Dominant::new(packets.iter().map(|b| (b.packet_type, b.length))),
            packets,
            total: at(50),
            ..Default::default()
        };
        // 256 bytes from 2^58 over 300 points.
        let lo = (1u128 << 58) as f64;
        let l = layout(&p, &frame(lo, lo + 256.0));
        let drawn = rects(&l.shapes);
        let Some(((bar, _), segments)) = drawn.split_first() else {
            panic!("no packet drawn")
        };
        for (r, _) in segments {
            assert!(bar.contains_rect(*r), "{r:?} outside {bar:?}");
        }
        // The packet and its three segments, none starting after it ends.
        let text = readout(&p, Item::Packet(0));
        let ranges: Vec<(f64, f64)> = text
            .lines()
            .filter_map(|line| {
                let (_, rest) = line.split_once('[')?;
                let (a, b) = rest.split_once(')')?.0.split_once(", ")?;
                Some((a.parse().ok()?, b.parse().ok()?))
            })
            .collect();
        assert_eq!(ranges.len(), 4, "{text}");
        for (a, b) in ranges {
            assert!(a <= b, "{text}");
        }
    }

    #[test]
    fn crowded_packets_are_drawn_per_column_in_their_dominant_type() {
        // 1,000 packets of 20 bytes, 1-RTT but for Handshake 300 to 399.
        let packets: Vec<PacketBar> = (0..1000)
            .map(|i| PacketBar {
                x: f64::from(i) * 20.0,
                end: f64::from(i + 1) * 20.0,
                length: 20,
                split: Some(SplitBar {
                    sizes: Split {
                        head: 2,
                        payload: 2,
                        prefix_missing: true,
                    },
                    payload: f64::from(i) * 20.0 + 2.0,
                    tag: f64::from(i) * 20.0 + 4.0,
                }),
                packet_type: if (300..400).contains(&i) {
                    PacketType::Handshake
                } else {
                    PacketType::OneRtt
                },
                number: Some(u64::from(i)),
                row: i,
            })
            .collect();
        let p = Packetization {
            packet_dominant: Dominant::new(packets.iter().map(|b| (b.packet_type, b.length))),
            packets,
            total: 20_000.0,
            ..Default::default()
        };
        let l = layout(&p, &frame(0.0, 20_000.0));
        let cols: Vec<(Rect, Color32)> = rects(&l.shapes);
        assert_eq!(cols.len(), 150);
        // Column 50, 6667 to 6800 bytes, is Handshake; its middle is in
        // packet 336.
        assert_eq!(cols[50].1, packet_color(PacketType::Handshake));
        assert_eq!(cols[0].1, packet_color(PacketType::OneRtt));
        // Packets 333 to 340 reach into it: in f64, its end is a hair past
        // 6800, where packet 340 starts.
        let Item::PacketColumn(336, c) = l.hits[50].item else {
            panic!("{:?}", l.hits[50].item)
        };
        assert_eq!((c.count, c.key), (8, PacketType::Handshake));
        assert_eq!(
            readout(&p, l.hits[50].item),
            "column [6667, 6800), 8 packets, mostly handshake\nhandshake 336\n[6720, 6740) 20 bytes\npacket number (long-header prefix not logged) [6720, 6722) 2 bytes\npayload [6722, 6724) 2 bytes\nAEAD tag [6724, 6740) 16 bytes"
        );
        assert_eq!(event(&p, l.hits[50].item), Some(336));
        // No segments, marks or lines per packet in columns.
        assert!(!l.shapes.iter().any(|s| matches!(s, Shape::Path(_))));
    }

    #[test]
    fn readouts_give_exact_byte_ranges() {
        let p = two();
        assert_eq!(
            readout(&p, Item::Packet(0)),
            "initial 0\n[0, 100) 100 bytes\npacket number (long-header prefix not logged) [0, 2) 2 bytes\npayload [2, 84) 82 bytes\nAEAD tag [84, 100) 16 bytes"
        );
        assert_eq!(
            readout(&p, Item::Packet(1)),
            "1RTT 7\n[100, 300) 200 bytes\nheader [100, 120) 20 bytes\npayload [120, 284) 164 bytes\nAEAD tag [284, 300) 16 bytes"
        );
        assert_eq!(
            readout(&p, Item::Frame(1)),
            "stream data of stream 4\n[120, 220) 100 bytes\nin 1RTT 7"
        );
        assert_eq!(
            readout(&p, Item::Frame(2)),
            "ack\n[220, 230) 10 bytes\nin 1RTT 7"
        );
        assert_eq!(
            readout(&p, Item::Frame(4)),
            "unaccounted: no logged size covers these bytes\n[230, 284) 54 bytes\nin 1RTT 7"
        );
        assert_eq!(
            readout(&p, Item::H3(0)),
            "HTTP/3 data on stream 4\n[120, 180) 60 bytes"
        );
        // No split, no number, an extension type.
        let mut q = two();
        q.extensions = vec!["x_probe".into()];
        q.packets[1].split = None;
        q.packets[1].number = None;
        q.packets[1].packet_type = PacketType::Extension(0);
        assert_eq!(
            readout(&q, Item::Packet(1)),
            "x_probe, no packet number\n[100, 300) 200 bytes"
        );
        assert_eq!(readout(&q, Item::Packet(5)), "");
        assert_eq!(event(&q, Item::Packet(5)), None);
        // One byte is "1 byte".
        q.frames[3].width = 1;
        q.frames[3].end = 231.0;
        assert_eq!(
            readout(&q, Item::Frame(3)),
            "ping\n[230, 231) 1 byte\nin x_probe, no packet number"
        );
        // A column of a crowded row: its byte range, its item count and what
        // most of its bytes are, then the item at its middle, whose event a
        // click picks.
        fn column<K>(count: usize, key: K) -> Column<K> {
            Column {
                v0: 100.0,
                v1: 300.0,
                count,
                key,
            }
        }
        let packets = Item::PacketColumn(1, column(1, PacketType::OneRtt));
        assert_eq!(
            readout(&p, packets),
            "column [100, 300), 1 packet, mostly 1RTT\n1RTT 7\n[100, 300) 200 bytes\nheader [100, 120) 20 bytes\npayload [120, 284) 164 bytes\nAEAD tag [284, 300) 16 bytes"
        );
        assert_eq!(event(&p, packets), Some(2));
        for (key, text) in [
            (FrameKind::Stream(4), "stream 4"),
            (FrameKind::Frame(FrameType::Ack), "ack"),
            (FrameKind::Unaccounted, "unaccounted bytes"),
        ] {
            let frames = Item::FrameColumn(2, column(4, key));
            assert_eq!(
                readout(&p, frames),
                format!(
                    "column [100, 300), 4 frames, mostly {text}\nack\n[220, 230) 10 bytes\nin 1RTT 7"
                )
            );
            assert_eq!(event(&p, frames), Some(3));
        }
        let h3 = Item::H3Column(0, column(2, H3FrameType::Data));
        assert_eq!(
            readout(&p, h3),
            "column [100, 300), 2 HTTP/3 frames, mostly data\nHTTP/3 data on stream 4\n[120, 180) 60 bytes"
        );
        assert_eq!(event(&p, h3), Some(9));
    }

    #[test]
    fn every_draft_type_has_a_colour_and_extensions_are_grey() {
        for (_, t) in FRAME_TYPES {
            assert_ne!(kind_color(FrameKind::Frame(t)), EXTENSION, "{t:?}");
        }
        assert_eq!(
            kind_color(FrameKind::Frame(FrameType::Extension(0))),
            EXTENSION
        );
        assert_eq!(kind_color(FrameKind::Unaccounted), UNACCOUNTED);
        for (_, t) in H3_FRAME_TYPES {
            assert_ne!(h3_color(t), EXTENSION, "{t:?}");
        }
        assert_eq!(h3_color(H3FrameType::Extension(3)), EXTENSION);
        assert_eq!(packet_color(PacketType::Extension(0)), EXTENSION);
    }

    #[test]
    fn hostile_values_lay_out_nothing_or_stay_finite() {
        let p = two();
        let none = layout(&p, &frame(f64::NAN, 1.0));
        assert!(none.shapes.is_empty() && none.hits.is_empty());
        // Packets near the largest u64 total: every rect is finite.
        let mut huge = two();
        huge.packets[1].x = u64::MAX as f64 / 2.0;
        huge.packets[1].end = u64::MAX as f64;
        huge.packets[1].length = u64::MAX / 2;
        let l = layout(&huge, &frame(0.0, u64::MAX as f64));
        assert!(
            l.shapes
                .iter()
                .all(|s| s.visual_bounding_rect().is_finite())
        );
        // A view too short for its rows: the rows shrink to nothing.
        let short = Frame {
            rect: Rect::from_min_size(pos2(100.0, 20.0), vec2(300.0, 10.0)),
            ..frame(0.0, 300.0)
        };
        let l = layout(&p, &short);
        assert!(l.hits.iter().all(|h| h.rect.bottom() <= 30.0));
    }

    #[test]
    fn the_view_paints_its_rows_on_its_own_layer_and_a_click_picks_an_event() {
        let p = two();
        let ctx = egui::Context::default();
        let id = Id::unique("packets view test");
        let frame_at = |events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))),
                time: Some(ctx.input(|i| i.time) + 0.1),
                events,
                ..Default::default()
            };
            let mut got = (Rect::NOTHING, None, None);
            let mut svg = String::new();
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    got = show(ui, &p, id, "server · received", true);
                });
                let shapes = ui.ctx().graphics(|g| {
                    g.get(layer())
                        .map(|l| l.all_entries().cloned().collect::<Vec<_>>())
                        .unwrap_or_default()
                });
                svg = crate::export::svg(&shapes, got.0);
            });
            out.textures_delta.clear();
            (got, svg)
        };
        let ((rect, ..), _) = frame_at(vec![]);
        let (_, svg) = frame_at(vec![]);
        for text in [
            ">server · received</tspan>",
            ">packets</tspan>",
            ">frames</tspan>",
            ">HTTP/3</tspan>",
            ">bytes</tspan>",
        ] {
            assert!(svg.contains(text), "no {text}");
        }
        assert_eq!(ctx.data(|d| d.get_temp(id)), Some((0.0, 306.0)));
        let f = Frame {
            rect: crate::bytes_view::rows(rect),
            ..frame(0.0, 306.0)
        };
        // Over the ACK in the frames row: its readout, then a click picks
        // its event.
        let at = pos2(f.x(225.0), f.rect.top() + ROW + GAP + ROW / 2.0);
        let moved = egui::Event::PointerMoved(at);
        let ((_, _, text), _) = frame_at(vec![moved.clone()]);
        assert_eq!(text.as_deref(), Some("ack\n[220, 230) 10 bytes\nin 1RTT 7"));
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let ((_, down, _), _) = frame_at(vec![moved.clone(), button(true)]);
        let ((_, up, _), _) = frame_at(vec![moved, button(false)]);
        assert_eq!(down.or(up), Some(3));
    }

    /// Spec §7: a frame over 10M packets of 3 frames each, and an HTTP/3
    /// frame on each packet's STREAM data, stays under 16 ms, zoomed out
    /// (columns) and zoomed in (one bar per item), with the pointer on each
    /// row. Run by hand, in release:
    ///
    /// cargo test --release -p qlog-viewer packets_view::tests::a_frame -- --ignored --nocapture
    #[test]
    #[ignore = "large; run by hand before closing a milestone"]
    fn a_frame_of_10m_packets_stays_within_budget() {
        const N: u32 = 10_000_000;
        const STREAMS: u32 = 1_000_000;
        const LENGTH: u64 = 1252;
        // Packet i: 1-RTT, 20 bytes of header, 1216 of payload and the tag.
        // Its payload: an ACK of 16 bytes, 1150 bytes of stream 4 (i mod 1M)
        // and 50 bytes of PADDING. An HTTP/3 frame covers the stream data:
        // HEADERS on a stream's first packet, DATA on the others.
        let start = std::time::Instant::now();
        let x = |i: u32| f64::from(i) * LENGTH as f64;
        let packets: Vec<PacketBar> = (0..N)
            .map(|i| PacketBar {
                x: x(i),
                end: x(i + 1),
                length: LENGTH,
                split: Some(SplitBar {
                    sizes: Split {
                        head: 20,
                        payload: 1216,
                        prefix_missing: false,
                    },
                    payload: x(i) + 20.0,
                    tag: x(i) + 1236.0,
                }),
                packet_type: PacketType::OneRtt,
                number: Some(u64::from(i)),
                row: i,
            })
            .collect();
        let frames: Vec<FrameBar> = (0..N)
            .flat_map(|i| {
                let bar = |at: f64, width, kind| FrameBar {
                    x: x(i) + at,
                    end: x(i) + at + width as f64,
                    width,
                    kind,
                    packet: i,
                    row: i,
                };
                [
                    bar(20.0, 16, FrameKind::Frame(FrameType::Ack)),
                    bar(36.0, 1150, FrameKind::Stream(4 * u64::from(i % STREAMS))),
                    bar(1186.0, 50, FrameKind::Frame(FrameType::Padding)),
                ]
            })
            .collect();
        let h3: Vec<H3Bar> = (0..N)
            .map(|i| H3Bar {
                x: x(i) + 36.0,
                end: x(i) + 1186.0,
                width: 1150,
                frame_type: if i < STREAMS {
                    H3FrameType::Headers
                } else {
                    H3FrameType::Data
                },
                stream_id: 4 * u64::from(i % STREAMS),
                row: N + i,
            })
            .collect();
        let p = Packetization {
            packet_dominant: Dominant::new(packets.iter().map(|b| (b.packet_type, b.length))),
            frame_dominant: Dominant::new(frames.iter().map(|b| (b.kind, b.width))),
            h3_dominant: Dominant::new(h3.iter().map(|b| (b.frame_type, b.width))),
            packets,
            frames,
            h3,
            has_h3: true,
            total: x(N),
            ..Default::default()
        };
        let build = start.elapsed();
        let big = Rect::from_min_size(pos2(0.0, 0.0), vec2(1200.0, 1400.0));
        let at = |lo: f64, hi: f64| Frame {
            rect: big,
            ..frame(lo, hi)
        };
        // Inside a column or bar, off its edges, in each row's middle.
        let on = |n: f32| pos2(601.0, n * (ROW + GAP) + ROW / 2.0);
        let zoomed = at(x(4_000_000), x(4_000_010));
        let cases = [
            // The whole trace: 600 columns of 16,667 packets.
            (at(0.0, p.total), on(0.0)),
            (at(0.0, p.total), on(1.0)),
            (at(0.0, p.total), on(2.0)),
            // 10 packets.
            (zoomed, on(0.0)),
            (zoomed, on(1.0)),
            (zoomed, on(2.0)),
        ];
        let mut out = Vec::new();
        for (f, pointer) in &cases {
            let start = std::time::Instant::now();
            let l = layout(&p, f);
            let text = nearest(&l.hits, *pointer).map(|item| readout(&p, item));
            out.push((l.shapes.len(), text, start.elapsed()));
        }
        let times: Vec<_> = out.iter().map(|o| o.2).collect();
        let shapes: Vec<_> = out.iter().map(|o| o.0).collect();
        println!(
            "{N} packets, {} frames, {} HTTP/3 frames: built in {build:?}; frames in {times:?} -> {shapes:?} shapes",
            p.frames.len(),
            p.h3.len()
        );
        let texts: Vec<Option<&str>> = out.iter().map(|o| o.1.as_deref()).collect();
        assert_eq!(
            texts,
            [
                // Column 300, 6,260,000,000 to 6,280,866,667 bytes: the
                // column, then packet 5,008,333 at its middle, and in it,
                // its STREAM data and the HTTP/3 DATA frame on it. The
                // frames of one stream are a third of the frames row's bars
                // in a column, so the vote there names some stream of it.
                Some(
                    "column [6260000000, 6280866667), 16667 packets, mostly 1RTT\n1RTT 5008333\n[6270432916, 6270434168) 1252 bytes\nheader [6270432916, 6270432936) 20 bytes\npayload [6270432936, 6270434152) 1216 bytes\nAEAD tag [6270434152, 6270434168) 16 bytes"
                ),
                Some(
                    "column [6260000000, 6280866667), 50000 frames, mostly stream 54012\nstream data of stream 33332\n[6270432952, 6270434102) 1150 bytes\nin 1RTT 5008333"
                ),
                Some(
                    "column [6260000000, 6280866667), 16667 HTTP/3 frames, mostly data\nHTTP/3 data on stream 33332\n[6270432952, 6270434102) 1150 bytes"
                ),
                // 10.4 bytes into packet 4,000,005, in its header: the
                // packet, and the ACK and the DATA frame nearest.
                Some(
                    "1RTT 4000005\n[5008006260, 5008007512) 1252 bytes\nheader [5008006260, 5008006280) 20 bytes\npayload [5008006280, 5008007496) 1216 bytes\nAEAD tag [5008007496, 5008007512) 16 bytes"
                ),
                Some("ack\n[5008006280, 5008006296) 16 bytes\nin 1RTT 4000005"),
                Some("HTTP/3 data on stream 20\n[5008006296, 5008007446) 1150 bytes"),
            ]
        );
        for t in &times {
            assert!(t.as_secs_f64() < 0.016, "a frame took {t:?}");
        }
    }
}
