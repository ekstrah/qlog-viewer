//! The Streams view (spec §6.5): every STREAM frame of one direction on a
//! strip whose x axis is cumulative STREAM data bytes, retransmissions
//! darker, and under it a waterfall with one row per stream.
//!
//! A frame lays out the strip as one row of [`crate::bytes_view`] and only
//! the waterfall rows in view, so it costs O(W log n + H / [`ROW`]) for a
//! view W by H points, whatever the number of frames and streams.

use egui::{Rangef, Rect, Shape, pos2};
use qlog_core::streams::{Multiplex, StreamItem};

use crate::bytes_view::{
    Column, Frame, Hit, Layout, axis, bar_rect, count, darker, row, stream_color,
};

/// The strip's height, in points.
pub const STRIP: f32 = 32.0;

/// The space between the strip and the waterfall, in points.
pub const GAP: f32 = 8.0;

/// The height of one waterfall row, in points.
pub const ROW: f32 = 16.0;

/// A retransmitted frame is drawn at this share of its stream's brightness.
const RETRANSMITTED: f32 = 0.6;

/// What a hit is: a frame on the strip, a column of a crowded strip, or a
/// waterfall row.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Item {
    /// An index into `Multiplex::items`.
    Frame(usize),
    /// The frame at the column's middle, and the column, keyed by the index
    /// into `Multiplex::rows` of its dominant stream.
    Column(usize, Column<u32>),
    /// An index into `Multiplex::rows`.
    Stream(usize),
}

/// The waterfall's area in `f`: under the strip, empty when there is no
/// room left.
pub fn waterfall(f: &Frame) -> Rect {
    let top = (f.rect.top() + STRIP + GAP).min(f.rect.bottom());
    Rect::from_min_max(pos2(f.rect.left(), top), f.rect.max)
}

/// The colour of the stream of `Multiplex::rows[row]`.
fn row_color(m: &Multiplex, row: u32) -> egui::Color32 {
    stream_color(m.rows.get(row as usize).map_or(0, |r| r.stream_id))
}

/// Lays the view out in `f`, with the waterfall scrolled down by `scroll`
/// points: the strip, its axis, and the waterfall rows in view, each a bar
/// from its first frame to its last.
pub fn layout(m: &Multiplex, f: &Frame, scroll: f32) -> Layout<Item> {
    let mut out = Layout::default();
    if !f.valid() {
        return out;
    }
    axis(f, m.by_index, &mut out);
    let strip = Rangef::new(f.rect.top(), (f.rect.top() + STRIP).min(f.rect.bottom()));
    let span = |i: &StreamItem| (i.x, i.end);
    for (rect, i, column) in row(f, strip, &m.items, span, &m.dominant) {
        let Some(item) = m.items.get(i) else {
            continue;
        };
        let color = match column {
            Some(c) => row_color(m, c.key),
            None if item.retransmission => darker(row_color(m, item.stream), RETRANSMITTED),
            None => row_color(m, item.stream),
        };
        out.shapes.push(Shape::rect_filled(rect, 0.0, color));
        let item = match column {
            Some(c) => Item::Column(i, c),
            None => Item::Frame(i),
        };
        out.hits.push(Hit { rect, item });
    }
    out.labels.push((strip.center(), "frames".to_owned()));
    waterfall_rows(m, f, scroll, &mut out);
    out
}

/// The waterfall rows in view, which follow from `scroll` because rows have
/// a fixed height. A row cut by the area's edge is clipped to it, and
/// labelled only when its middle shows. A row's bar shows when its stream
/// reaches into `[lo, hi)`, as a row of bytes does; a stream of no bytes,
/// when it sits there.
fn waterfall_rows(m: &Multiplex, f: &Frame, scroll: f32, out: &mut Layout<Item>) {
    let area = waterfall(f);
    if area.height() <= 0.0 {
        return;
    }
    let scroll = if scroll.is_finite() {
        scroll.max(0.0)
    } else {
        0.0
    };
    let first = (scroll / ROW).floor() as usize;
    let last = ((scroll + area.height()) / ROW).ceil() as usize;
    let clip = |a: f32, b: f32| Rangef::new(a.max(area.top()), b.min(area.bottom()));
    for (r, s) in m.rows.iter().enumerate().take(last).skip(first) {
        let top = area.top() + (r as f32 * ROW - scroll);
        let band = clip(top, top + ROW);
        if band.min >= band.max {
            continue;
        }
        let bar = clip(top + 3.0, top + ROW - 3.0);
        let in_view = (s.last > f.lo || s.first >= f.lo) && s.first < f.hi;
        if bar.min < bar.max && in_view {
            let rect = bar_rect(f, s.first, s.last, bar);
            out.shapes
                .push(Shape::rect_filled(rect, 0.0, stream_color(s.stream_id)));
        }
        out.hits.push(Hit {
            rect: Rect::from_x_y_ranges(f.rect.x_range(), band),
            item: Item::Stream(r),
        });
        let middle = top + ROW / 2.0;
        if area.y_range().contains(middle) {
            out.labels.push((middle, s.stream_id.to_string()));
        }
    }
}

/// The event a pick of `item` selects: a frame's event, or that of the frame
/// at a column's middle; a waterfall row stands for a whole stream, so it
/// selects none.
pub fn event(m: &Multiplex, item: Item) -> Option<u32> {
    match item {
        Item::Frame(i) | Item::Column(i, _) => m.items.get(i).map(|it| it.row),
        Item::Stream(_) => None,
    }
}

/// The hover readout of `item` (spec §6.5): a frame's stream id, offset,
/// length, packet number and time; a column's values, frame count and
/// dominant stream, then the frame at its middle; a row's stream id, its
/// first and last x, and its frames, bytes and retransmitted bytes.
pub fn readout(m: &Multiplex, item: Item) -> String {
    let id = |stream: u32| {
        m.rows
            .get(stream as usize)
            .map_or("?".to_owned(), |r| r.stream_id.to_string())
    };
    let unit = if m.by_index { "frames" } else { "bytes" };
    let mut out = Vec::new();
    match item {
        Item::Frame(i) => {
            let Some(it) = m.items.get(i) else {
                return String::new();
            };
            out.push(format!("stream {}", id(it.stream)));
            out.push(match it.length {
                Some(len) => format!("offset {}, length {len}", it.offset),
                None => format!("offset {}, no raw.length", it.offset),
            });
            if it.retransmission {
                out.push("retransmission".to_owned());
            }
            let packet = it
                .packet_number
                .map_or("packet with no number".to_owned(), |n| {
                    format!("packet {n}")
                });
            out.push(format!("{packet} at {:.3} ms", it.t));
        }
        Item::Column(i, c) => {
            out.push(format!(
                "column {unit} {:.0} – {:.0}, {}, mostly stream {}",
                c.v0,
                c.v1,
                count(c.count as u64, "frame"),
                id(c.key)
            ));
            out.push(readout(m, Item::Frame(i)));
        }
        Item::Stream(r) => {
            let Some(row) = m.rows.get(r) else {
                return String::new();
            };
            out.push(format!("stream {}", row.stream_id));
            out.push(format!("strip {unit} {:.0} – {:.0}", row.first, row.last));
            out.push(format!(
                "frames: {}, bytes: {}, retransmitted: {}",
                row.frames, row.bytes, row.retransmitted
            ));
        }
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use egui::{Color32, vec2};
    use qlog_core::lod::Dominant;
    use qlog_core::streams::StreamRow;

    use crate::bytes_view::{Column, nearest};

    /// A strip of `frames`, (stream id, offset, length or None), with the
    /// retransmissions, rows and dominant pyramid worked out as
    /// `streams::multiplex` does: event row 10 + i, packet i at i ms.
    fn multiplex(frames: &[(u64, u64, Option<u64>)]) -> Multiplex {
        let by_index = frames.iter().any(|f| f.2.is_none());
        let mut m = Multiplex {
            by_index,
            ..Default::default()
        };
        let mut x = 0.0;
        let mut ids = HashMap::new();
        let mut sent: HashMap<u64, Vec<(u64, u64)>> = HashMap::new();
        for (i, &(id, offset, length)) in frames.iter().enumerate() {
            let stream = *ids.entry(id).or_insert_with(|| {
                m.rows.push(StreamRow {
                    stream_id: id,
                    first: x,
                    last: x,
                    frames: 0,
                    bytes: 0,
                    retransmitted: 0,
                });
                m.rows.len() - 1
            });
            // The bytes of it that earlier frames of the stream sent.
            let earlier = sent.entry(id).or_default();
            let end = offset + length.unwrap_or(0);
            let mut seen: Vec<(u64, u64)> = earlier
                .iter()
                .map(|&(a, b)| (a.max(offset), b.min(end)))
                .filter(|(a, b)| a < b)
                .collect();
            seen.sort_unstable();
            let (mut overlap, mut upto) = (0, offset);
            for (a, b) in seen {
                overlap += b.saturating_sub(a.max(upto));
                upto = upto.max(b);
            }
            if length.is_some() {
                earlier.push((offset, end));
            }
            let width = if by_index {
                1.0
            } else {
                length.unwrap_or(0) as f64
            };
            let item = StreamItem {
                x,
                end: x + width,
                stream: stream as u32,
                offset,
                length,
                retransmission: overlap > 0,
                row: 10 + i as u32,
                packet_number: Some(i as u64),
                t: i as f64,
            };
            x += width;
            let r = &mut m.rows[stream];
            r.last = x;
            r.frames += 1;
            r.bytes += length.unwrap_or(0);
            r.retransmitted += overlap;
            m.items.push(item);
        }
        m.total = x;
        m.dominant = Dominant::new(
            m.items
                .iter()
                .map(|i| (i.stream, if by_index { 1 } else { i.length.unwrap_or(0) })),
        );
        m
    }

    /// Stream 0 sends [0, 100), stream 4 [0, 50), stream 0 [0, 100) again
    /// and then [100, 150): x 0, 100, 150 and 250, up to 300.
    fn four() -> Multiplex {
        multiplex(&[
            (0, 0, Some(100)),
            (4, 0, Some(50)),
            (0, 0, Some(100)),
            (0, 100, Some(50)),
        ])
    }

    /// 1 point per value: x = 100 + v, rows from y 20 to 220.
    fn frame(lo: f64, hi: f64) -> Frame {
        Frame {
            rect: Rect::from_min_size(pos2(100.0, 20.0), vec2(300.0, 200.0)),
            lo,
            hi,
            fg: Color32::WHITE,
            bg: Color32::BLACK,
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
    fn the_strip_draws_each_frame_and_retransmissions_darker() {
        let m = four();
        assert_eq!(m.total, 300.0);
        let l = layout(&m, &frame(0.0, 300.0), 0.0);
        let strip = Rangef::new(20.0, 52.0);
        let (red, blue) = (stream_color(0), stream_color(4));
        let at = |a: f32, b: f32| Rect::from_x_y_ranges(a..=b, strip);
        assert_eq!(
            rects(&l.shapes)[..4],
            [
                (at(100.0, 200.0), red),
                (at(200.0, 250.0), blue),
                (at(250.0, 350.0), darker(red, 0.6)),
                (at(350.0, 400.0), red),
            ]
        );
        assert_ne!(red, blue);
        // One hit per frame, then one per row; the row labels.
        let frames: Vec<Item> = l.hits[..4].iter().map(|h| h.item).collect();
        assert_eq!(frames, (0..4).map(Item::Frame).collect::<Vec<_>>());
        assert_eq!(
            l.labels,
            vec![
                (36.0, "frames".to_owned()),
                (68.0, "0".to_owned()),
                (84.0, "4".to_owned()),
            ]
        );
        let axis: Vec<&str> = l.axis.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(axis, ["0", "100 B", "200 B", "300 B"]);
    }

    #[test]
    fn each_waterfall_row_spans_its_streams_first_and_last_frame() {
        let m = four();
        let l = layout(&m, &frame(0.0, 300.0), 0.0);
        // The waterfall starts at 20 + 32 + 8 = 60; rows are 16 high, bars
        // 10 high in them.
        let bars = &rects(&l.shapes)[4..];
        assert_eq!(
            bars,
            [
                (
                    Rect::from_min_max(pos2(100.0, 63.0), pos2(400.0, 73.0)),
                    stream_color(0)
                ),
                (
                    Rect::from_min_max(pos2(200.0, 79.0), pos2(250.0, 89.0)),
                    stream_color(4)
                ),
            ]
        );
        // A row's hit spans the whole width of its row.
        assert_eq!(
            l.hits[4..],
            [
                Hit {
                    rect: Rect::from_min_max(pos2(100.0, 60.0), pos2(400.0, 76.0)),
                    item: Item::Stream(0)
                },
                Hit {
                    rect: Rect::from_min_max(pos2(100.0, 76.0), pos2(400.0, 92.0)),
                    item: Item::Stream(1)
                },
            ]
        );
        // Zoomed onto 260..300, stream 4's row is off to the left: its row
        // is there to hover, with no bar.
        let l = layout(&m, &frame(260.0, 300.0), 0.0);
        let bars: Vec<Color32> = rects(&l.shapes).iter().map(|r| r.1).collect();
        assert!(!bars.contains(&stream_color(4)), "{bars:?}");
        assert_eq!(nearest(&l.hits, pos2(150.0, 80.0)), Some(Item::Stream(1)));
    }

    #[test]
    fn only_the_waterfall_rows_in_view_are_laid_out() {
        // 100,000 streams of one frame each.
        let frames: Vec<(u64, u64, Option<u64>)> =
            (0..100_000).map(|i| (4 * i, 0, Some(10))).collect();
        let m = multiplex(&frames);
        // The waterfall is 160 points high: 10 rows. Scrolled a quarter of
        // a row past row 5000, 11 rows show, the first and last cut.
        let l = layout(&m, &frame(0.0, 1e6), 5000.25 * ROW);
        let rows: Vec<Item> = l
            .hits
            .iter()
            .map(|h| h.item)
            .filter(|i| matches!(i, Item::Stream(_)))
            .collect();
        assert_eq!(rows, (5000..5011).map(Item::Stream).collect::<Vec<_>>());
        let first = l
            .hits
            .iter()
            .find(|h| h.item == Item::Stream(5000))
            .unwrap();
        assert_eq!(first.rect.y_range(), Rangef::new(60.0, 72.0));
        // Labels only where the row's middle shows: rows 5000 to 5009.
        let labels: Vec<&str> = l.labels[1..].iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(labels.first(), Some(&"20000"));
        assert_eq!(labels.len(), 10);
        // Scrolled past the end, or by a value that is not finite.
        let past = layout(&m, &frame(0.0, 1e6), 1e9);
        assert!(!past.hits.iter().any(|h| matches!(h.item, Item::Stream(_))));
        let nan = layout(&m, &frame(0.0, 1e6), f32::NAN);
        assert!(nan.hits.iter().any(|h| h.item == Item::Stream(0)));
    }

    #[test]
    fn a_crowded_strip_is_drawn_per_column_in_its_dominant_stream() {
        // 1,000 frames of 1 byte: streams 0 and 4 take turns, but stream 8
        // has 5 bytes each in frames 500 to 599.
        let frames: Vec<(u64, u64, Option<u64>)> = (0..1000u64)
            .map(|i| match i {
                500..600 => (8, 5 * (i - 500), Some(5)),
                _ => (4 * (i % 2), i, Some(1)),
            })
            .collect();
        let m = multiplex(&frames);
        assert_eq!(m.total, 1400.0);
        let l = layout(&m, &frame(0.0, 1400.0), 0.0);
        let strip: Vec<&Hit<Item>> = l
            .hits
            .iter()
            .filter(|h| matches!(h.item, Item::Column(..)))
            .collect();
        // 150 columns of 2 points, 9.33 bytes each.
        assert_eq!(strip.len(), 150);
        // Column 60, 560 to 569.3 bytes, is stream 8's, row 2: frames 512
        // and 513 reach into it, and the frame at its middle, 564.7, is
        // frame 500 + 64 / 5 = 512.
        let col = strip[60];
        let Item::Column(512, c) = col.item else {
            panic!("{:?}", col.item)
        };
        assert_eq!((c.v0, c.count, c.key), (560.0, 2, 2));
        assert_eq!(rects(&l.shapes)[60].1, stream_color(8));
        // Hovering the column reads out the column, then that frame; a
        // click picks that frame's event.
        let at = col.rect.center();
        assert_eq!(nearest(&l.hits, at), Some(col.item));
        assert_eq!(
            readout(&m, col.item),
            "column bytes 560 – 569, 2 frames, mostly stream 8\nstream 8\noffset 60, length 5\npacket 512 at 512.000 ms"
        );
        assert_eq!(event(&m, col.item), Some(522));
    }

    #[test]
    fn readouts_say_what_a_frame_and_a_row_are() {
        let m = four();
        assert_eq!(
            readout(&m, Item::Frame(2)),
            "stream 0\noffset 0, length 100\nretransmission\npacket 2 at 2.000 ms"
        );
        assert_eq!(
            readout(&m, Item::Stream(0)),
            "stream 0\nstrip bytes 0 – 300\nframes: 3, bytes: 250, retransmitted: 100"
        );
        assert_eq!(event(&m, Item::Frame(2)), Some(12));
        assert_eq!(event(&m, Item::Stream(0)), None);
        // A column of a crowded strip: its bytes, its frame count and its
        // dominant stream, then the frame at its middle, whose event a
        // click picks.
        let col = Item::Column(
            1,
            Column {
                v0: 100.0,
                v1: 150.0,
                count: 1,
                key: 1,
            },
        );
        assert_eq!(
            readout(&m, col),
            "column bytes 100 – 150, 1 frame, mostly stream 4\nstream 4\noffset 0, length 50\npacket 1 at 1.000 ms"
        );
        assert_eq!(event(&m, col), Some(11));
        // Out of range: nothing.
        assert_eq!(readout(&m, Item::Frame(9)), "");
        assert_eq!(event(&m, Item::Frame(9)), None);
        // A frame with no length puts the strip in frame index mode.
        let mut m = multiplex(&[(0, 0, Some(100)), (4, 7, None)]);
        assert!(m.by_index);
        m.items[1].packet_number = None;
        assert_eq!(
            readout(&m, Item::Frame(1)),
            "stream 4\noffset 7, no raw.length\npacket with no number at 1.000 ms"
        );
        assert_eq!(
            readout(&m, Item::Stream(1)),
            "stream 4\nstrip frames 1 – 2\nframes: 1, bytes: 0, retransmitted: 0"
        );
    }

    /// The waterfall's bars in the view from `lo` to `hi`: their left and
    /// right x and colour.
    fn waterfall_bars(m: &Multiplex, lo: f64, hi: f64) -> Vec<(f32, f32, Color32)> {
        let f = frame(lo, hi);
        rects(&layout(m, &f, 0.0).shapes)
            .into_iter()
            .filter(|(r, _)| r.top() >= waterfall(&f).top())
            .map(|(r, c)| (r.left(), r.right(), c))
            .collect()
    }

    #[test]
    fn a_waterfall_bar_shows_only_when_its_stream_has_bytes_in_view() {
        let m = four();
        let (red, blue) = (stream_color(0), stream_color(4));
        // Stream 4 spans 100 to 150: not in a view that starts where it
        // ends, nor in one that ends where it starts.
        assert_eq!(waterfall_bars(&m, 150.0, 300.0), [(100.0, 400.0, red)]);
        assert_eq!(waterfall_bars(&m, 0.0, 100.0), [(100.0, 400.0, red)]);
        assert_eq!(
            waterfall_bars(&m, 149.0, 449.0),
            [(100.0, 251.0, red), (100.0, 101.0, blue)]
        );
        // A stream of no bytes, at 100, shows when it is in the view,
        // [lo, hi), with its bar inside the frame.
        let m = multiplex(&[(0, 0, Some(100)), (4, 0, Some(0)), (0, 100, Some(50))]);
        assert_eq!(
            waterfall_bars(&m, 100.0, 400.0),
            [(100.0, 150.0, red), (100.0, 101.0, blue)]
        );
        assert_eq!(waterfall_bars(&m, 0.0, 100.0), [(100.0, 400.0, red)]);
        assert_eq!(
            waterfall_bars(&m, 0.0, 100.1),
            [(100.0, 400.0, red), (399.0, 400.0, blue)]
        );
    }

    #[test]
    fn hostile_values_lay_out_nothing_or_stay_finite() {
        let m = four();
        // A frame that cannot be drawn lays out nothing.
        let none = layout(&m, &frame(5.0, 5.0), 0.0);
        assert!(none.shapes.is_empty() && none.hits.is_empty());
        // A strip near the largest u64 total: every rect is finite.
        let huge = multiplex(&[(0, 0, Some(u64::MAX / 2)), (4, 0, Some(u64::MAX / 2))]);
        let l = layout(&huge, &frame(0.0, huge.total), 0.0);
        assert_eq!(l.hits.len(), 4);
        assert!(l.hits.iter().all(|h| h.rect.is_finite()));
        // A view too short for the strip has no waterfall.
        let short = Frame {
            rect: Rect::from_min_size(pos2(100.0, 20.0), vec2(300.0, 30.0)),
            ..frame(0.0, 300.0)
        };
        let l = layout(&m, &short, 0.0);
        assert!(waterfall(&short).height() == 0.0);
        assert!(!l.hits.iter().any(|h| matches!(h.item, Item::Stream(_))));
        // An empty strip lays out its axis and label only.
        let empty = layout(&Multiplex::default(), &frame(0.0, 1.0), 0.0);
        assert!(empty.hits.is_empty() && empty.labels.len() == 1);
    }
}
