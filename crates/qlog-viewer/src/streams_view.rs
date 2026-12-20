//! The Streams view (spec §6.5): every STREAM frame of one direction on a
//! strip whose x axis is cumulative STREAM data bytes, retransmissions
//! darker, and under it a waterfall with one row per stream.
//!
//! A frame lays out the strip as one row of [`crate::bytes_view`] and only
//! the waterfall rows in view, so it costs O(W log n + H / [`ROW`]) for a
//! view W by H points, whatever the number of frames and streams.
//!
//! On the development Mac, in release, a hovered frame over 10M STREAM frames
//! of 1M streams takes about 1.5 ms zoomed out and under 0.1 ms zoomed in
//! (`a_frame_of_10m_stream_frames_stays_within_budget`).

use egui::containers::scroll_area::{ScrollBarVisibility, ScrollSource};
use egui::{Id, LayerId, Order, Rangef, Rect, ScrollArea, Shape, UiBuilder, pos2};
use qlog_core::streams::{Multiplex, StreamItem};

use crate::bytes_view::{
    self, Column, Frame, Hit, Layout, View, axis, bar_rect, count, darker, opening, row,
    stream_color,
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

/// The layer the view paints on (spec §7). Export reads it back (spec §8).
pub fn layer() -> LayerId {
    LayerId::new(Order::Background, Id::unique("qlog-viewer streams view"))
}

/// Draws the view in the space left in `ui`, on [`layer`], under `title`.
/// The range shown, and the waterfall's scroll position, are kept under
/// `id`. The waterfall scrolls with its scroll bar; the wheel zooms, as
/// everywhere in the view. The hover readout shows only when `hover` is
/// true. Returns the rect the view covers, the event row a click picked,
/// and the hover readout shown, if any.
pub fn show(
    ui: &mut egui::Ui,
    m: &Multiplex,
    id: Id,
    title: &str,
    hover: bool,
) -> (Rect, Option<u32>, Option<String>) {
    let view = View {
        layer: layer(),
        id,
        open: opening(m.total),
        title,
        unit: if m.by_index { "frames" } else { "bytes" },
        hover,
    };
    let body = |ui: &mut egui::Ui, f: &Frame| {
        let area = waterfall(f);
        let height = m.rows.len() as f32 * ROW;
        let scroll = if area.height() > 0.0 {
            // The bar fades out over animation_time; an export is written in
            // the frame after it is asked for, so hide the bar at once.
            let animation_time = ui.ctx().global_style().animation_time;
            if !hover {
                ui.ctx().global_style_mut(|s| s.animation_time = 0.0);
            }
            let rows = ui.scope_builder(UiBuilder::new().max_rect(area), |ui| {
                ScrollArea::vertical()
                    .id_salt(id.with("waterfall"))
                    .scroll_source(ScrollSource::SCROLL_BAR)
                    // Not in an export (`hover` is false while one is
                    // pending); the scroll offset is kept.
                    .scroll_bar_visibility(if hover {
                        ScrollBarVisibility::AlwaysVisible
                    } else {
                        ScrollBarVisibility::AlwaysHidden
                    })
                    .auto_shrink(false)
                    .show_viewport(ui, |ui, viewport| {
                        ui.set_min_height(height);
                        viewport.min.y
                    })
                    .inner
            });
            if !hover {
                ui.ctx()
                    .global_style_mut(|s| s.animation_time = animation_time);
            }
            rows.inner
        } else {
            0.0
        };
        layout(m, f, scroll)
    };
    let (rect, picked, shown) = bytes_view::show(ui, &view, body, |item| readout(m, item));
    (rect, picked.and_then(|item| event(m, item)), shown)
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

    /// Where [`show`] keeps the tests' range.
    fn id() -> Id {
        Id::unique("streams view test")
    }

    /// One frame of the view of `m` in an 800 × 600 window, 0.1 s after the
    /// last, with Shift held or not and the readout allowed or not.
    fn run_with(
        ctx: &egui::Context,
        m: &Multiplex,
        (shift, hover): (bool, bool),
        events: Vec<egui::Event>,
    ) -> (Rect, Option<u32>, Option<String>) {
        let shift = egui::Event::ModifiersChanged(egui::Modifiers {
            shift,
            ..Default::default()
        });
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))),
            time: Some(ctx.input(|i| i.time) + 0.1),
            events: std::iter::once(shift).chain(events).collect(),
            ..Default::default()
        };
        let mut got = (Rect::NOTHING, None, None);
        let mut out = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                got = show(ui, m, id(), "client · sent", hover);
            });
        });
        out.textures_delta.clear();
        got
    }

    fn run(
        ctx: &egui::Context,
        m: &Multiplex,
        events: Vec<egui::Event>,
    ) -> (Rect, Option<u32>, Option<String>) {
        run_with(ctx, m, (false, true), events)
    }

    /// The range shown, once the view has been drawn.
    fn range(ctx: &egui::Context) -> Option<(f64, f64)> {
        ctx.data(|d| d.get_temp(id()))
    }

    /// A context that has shown `m` twice, and the rows' frame at the
    /// opening range.
    fn opened(m: &Multiplex) -> (egui::Context, Frame) {
        let ctx = egui::Context::default();
        let (rect, ..) = run(&ctx, m, vec![]);
        run(&ctx, m, vec![]);
        let (lo, hi) = range(&ctx).unwrap();
        let f = Frame {
            rect: crate::bytes_view::rows(rect),
            ..frame(lo, hi)
        };
        (ctx, f)
    }

    fn button(at: egui::Pos2, pressed: bool, shift: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers {
                shift,
                ..Default::default()
            },
        }
    }

    fn moved(at: egui::Pos2) -> egui::Event {
        egui::Event::PointerMoved(at)
    }

    fn wheel(y: f32) -> egui::Event {
        egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: vec2(0.0, y),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: Default::default(),
        }
    }

    /// A drag from `from` to `to`, with Shift held or not.
    fn drag(ctx: &egui::Context, m: &Multiplex, from: egui::Pos2, to: egui::Pos2, shift: bool) {
        for events in [
            vec![moved(from), button(from, true, shift)],
            vec![moved(from + (to - from) * 0.5)],
            vec![moved(to)],
            vec![button(to, false, shift)],
            vec![],
        ] {
            run_with(ctx, m, (shift, true), events);
        }
    }

    /// A click at `at`: what it picked.
    fn click(ctx: &egui::Context, m: &Multiplex, at: egui::Pos2) -> Option<u32> {
        let mut got = None;
        for events in [
            vec![moved(at)],
            vec![moved(at), button(at, true, false)],
            vec![moved(at), button(at, false, false)],
            vec![],
        ] {
            got = got.or(run(ctx, m, events).1);
        }
        got
    }

    /// One frame of the view, as SVG: its layer read back at the end of the
    /// pass, as export does (spec §8).
    fn painted(ctx: &egui::Context, m: &Multiplex) -> String {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))),
            ..Default::default()
        };
        let mut svg = String::new();
        let mut out = ctx.run_ui(input, |ui| {
            let mut rect = Rect::NOTHING;
            egui::CentralPanel::default().show(ui, |ui| {
                rect = show(ui, m, id(), "client · sent", true).0;
            });
            let shapes = ui.ctx().graphics(|g| {
                g.get(layer())
                    .map(|l| l.all_entries().cloned().collect::<Vec<_>>())
                    .unwrap_or_default()
            });
            svg = crate::export::svg(&shapes, rect);
        });
        out.textures_delta.clear();
        svg
    }

    #[test]
    fn the_view_paints_on_its_own_layer_and_opens_on_the_total_plus_2_percent() {
        let m = four();
        let (ctx, _) = opened(&m);
        assert_eq!(range(&ctx), Some((0.0, 306.0)));
        let svg = painted(&ctx, &m);
        for text in [
            ">client · sent</tspan>",
            ">bytes</tspan>",
            ">frames</tspan>",
            ">100 B</tspan>",
            ">4</tspan>",
        ] {
            assert!(svg.contains(text), "no {text}");
        }
        // The strip's frames are on the layer: stream 4's colour.
        let c = stream_color(4);
        assert!(svg.contains(&format!("rgb({},{},{})", c.r(), c.g(), c.b())));
    }

    #[test]
    fn the_wheel_zooms_around_the_pointer_down_to_one_byte_and_back_out() {
        let m = four();
        let (ctx, f) = opened(&m);
        let at = f.rect.center();
        let before = f.value(at.x);
        for _ in 0..4 {
            run(&ctx, &m, vec![moved(at), wheel(300.0)]);
        }
        let (lo, hi) = range(&ctx).unwrap();
        assert!(hi - lo < 306.0 * 0.8, "{lo} {hi}");
        // The byte under the pointer stays under it.
        let now = Frame { lo, hi, ..f };
        assert!((now.value(at.x) - before).abs() < 1e-6);
        // Far in: never narrower than one byte.
        for _ in 0..60 {
            run(&ctx, &m, vec![moved(at), wheel(300.0)]);
        }
        let (lo, hi) = range(&ctx).unwrap();
        assert!((hi - lo - 1.0).abs() < 1e-9, "{lo} {hi}");
        // Far out: the opening range.
        for _ in 0..10 {
            run(&ctx, &m, vec![moved(at), wheel(-5000.0)]);
        }
        assert_eq!(range(&ctx), Some((0.0, 306.0)));
    }

    #[test]
    fn a_drag_zooms_to_its_band_shift_drag_moves_and_a_double_click_resets() {
        let m = four();
        let (ctx, f) = opened(&m);
        let y = f.rect.top() + 10.0;
        let (a, b) = (pos2(f.x(50.0), y), pos2(f.x(150.0), y + 30.0));
        drag(&ctx, &m, a, b, false);
        let (lo, hi) = range(&ctx).unwrap();
        assert!(
            (lo - 50.0).abs() < 1e-3 && (hi - 150.0).abs() < 1e-3,
            "{lo} {hi}"
        );
        // Shift+drag a tenth of the width right: 10 bytes earlier.
        let dx = f.rect.width() / 10.0;
        drag(&ctx, &m, a, a + vec2(dx, 0.0), true);
        let (lo, hi) = range(&ctx).unwrap();
        assert!(
            (lo - 40.0).abs() < 1e-3 && (hi - 140.0).abs() < 1e-3,
            "{lo} {hi}"
        );
        // Far right: stops at the start.
        drag(&ctx, &m, a, a + vec2(5000.0, 0.0), true);
        let (lo, hi) = range(&ctx).unwrap();
        assert!(lo == 0.0 && (hi - 100.0).abs() < 1e-3, "{lo} {hi}");
        let twice = vec![moved(a), button(a, true, false), button(a, false, false)];
        run(&ctx, &m, twice.clone());
        run(&ctx, &m, twice);
        run(&ctx, &m, vec![]);
        assert_eq!(range(&ctx), Some((0.0, 306.0)));
    }

    #[test]
    fn a_click_picks_a_frames_event_and_a_row_picks_none() {
        let m = four();
        let (ctx, f) = opened(&m);
        // Stream 4's frame, 100 to 150 bytes: event row 11.
        let strip = pos2(f.x(125.0), f.rect.top() + 16.0);
        assert_eq!(click(&ctx, &m, strip), Some(11));
        // A waterfall row stands for a stream.
        let wf = waterfall(&f);
        assert_eq!(click(&ctx, &m, pos2(f.x(125.0), wf.top() + 24.0)), None);
        // Clicking does not zoom.
        assert_eq!(range(&ctx), Some((0.0, 306.0)));
    }

    #[test]
    fn the_readout_shows_while_hovering_but_not_while_dragging_or_in_the_export() {
        let m = four();
        let (ctx, f) = opened(&m);
        let strip = pos2(f.x(50.0), f.rect.top() + 16.0);
        let (.., text) = run(&ctx, &m, vec![moved(strip)]);
        assert_eq!(
            text.as_deref(),
            Some("stream 0\noffset 0, length 100\npacket 0 at 0.000 ms")
        );
        let row = pos2(f.x(10.0), waterfall(&f).top() + 24.0);
        let (.., text) = run(&ctx, &m, vec![moved(row)]);
        assert!(text.is_some_and(|t| t.starts_with("stream 4\nstrip bytes 100 – 150")));
        // The layer export reads does not have it.
        assert!(!painted(&ctx, &m).contains("offset"));
        // Not while dragging, nor in the frame the drag ends.
        run(&ctx, &m, vec![moved(strip), button(strip, true, false)]);
        run(&ctx, &m, vec![moved(strip + vec2(30.0, 0.0))]);
        assert_eq!(run(&ctx, &m, vec![moved(strip)]).2, None, "while dragging");
        let up = run(&ctx, &m, vec![button(strip, false, false)]).2;
        assert_eq!(up, None, "release frame");
        assert!(run(&ctx, &m, vec![]).2.is_some());
        // Not while an export is pending.
        assert_eq!(
            run_with(&ctx, &m, (false, false), vec![moved(strip)]).2,
            None
        );
    }

    #[test]
    fn the_waterfall_scrolls_with_its_scroll_bar() {
        // 100 streams of one frame each: 1600 points of rows.
        let frames: Vec<(u64, u64, Option<u64>)> = (0..100).map(|i| (4 * i, 0, Some(10))).collect();
        let m = multiplex(&frames);
        let (ctx, f) = opened(&m);
        let wf = waterfall(&f);
        let first = pos2(f.x(500.0), wf.top() + ROW / 2.0);
        let top = run(&ctx, &m, vec![moved(first)]).2.unwrap();
        assert!(top.starts_with("stream 0\n"), "{top}");
        // The bar runs down the right edge: drag it half way down.
        let bar = pos2(wf.right() - 3.0, wf.top() + 10.0);
        for events in [
            vec![moved(bar), button(bar, true, false)],
            vec![moved(bar + vec2(0.0, wf.height() / 4.0))],
            vec![moved(bar + vec2(0.0, wf.height() / 2.0))],
            vec![button(bar + vec2(0.0, wf.height() / 2.0), false, false)],
            vec![],
        ] {
            run(&ctx, &m, events);
        }
        let later = run(&ctx, &m, vec![moved(first)]).2.unwrap();
        assert!(!later.starts_with("stream 0\n"), "{later}");
        // Dragging the bar is not a box zoom.
        assert_eq!(range(&ctx), Some(opening(m.total)));
    }

    /// The tall, narrow rects in the strip along the waterfall's right edge:
    /// the scroll bar's track and handle.
    fn scroll_bar_shapes(out: &egui::FullOutput, wf: Rect) -> usize {
        fn walk(s: &egui::Shape, wf: Rect, n: &mut usize) {
            match s {
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, wf, n)),
                egui::Shape::Rect(r) => {
                    let strip = wf.right() - 20.0;
                    if r.rect.left() >= strip
                        && r.rect.width() < 20.0
                        && r.rect.height() > 2.0 * ROW
                    {
                        *n += 1;
                    }
                }
                _ => {}
            }
        }
        let mut n = 0;
        out.shapes.iter().for_each(|c| walk(&c.shape, wf, &mut n));
        n
    }

    #[test]
    fn the_scroll_bar_is_drawn_unless_an_export_is_pending() {
        let frames: Vec<(u64, u64, Option<u64>)> = (0..100).map(|i| (4 * i, 0, Some(10))).collect();
        let m = multiplex(&frames);
        let (ctx, f) = opened(&m);
        let wf = waterfall(&f);
        let mut bars = Vec::new();
        for hover in [true, false] {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))),
                time: Some(ctx.input(|i| i.time) + 0.1),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    show(ui, &m, id(), "client · sent", hover);
                });
            });
            out.textures_delta.clear();
            bars.push(scroll_bar_shapes(&out, wf));
        }
        assert!(bars[0] > 0, "no scroll bar with hover: {bars:?}");
        assert_eq!(bars[1], 0, "scroll bar while exporting: {bars:?}");
    }

    #[test]
    fn the_wheel_zooms_the_view_over_a_scrolling_waterfall() {
        let frames: Vec<(u64, u64, Option<u64>)> = (0..100).map(|i| (4 * i, 0, Some(10))).collect();
        let m = multiplex(&frames);
        let (ctx, f) = opened(&m);
        let wf = waterfall(&f);
        // Scroll the rows down with the bar, to the end.
        let bar = pos2(wf.right() - 3.0, wf.top() + 10.0);
        let end = bar + vec2(0.0, wf.height());
        for events in [
            vec![moved(bar), button(bar, true, false)],
            vec![moved(end)],
            vec![button(end, false, false)],
            vec![],
        ] {
            run(&ctx, &m, events);
        }
        let at = pos2(f.x(500.0), wf.top() + ROW / 2.0);
        let row = |ctx: &egui::Context| {
            let top = run(ctx, &m, vec![moved(at)]).2.unwrap();
            top.lines().next().unwrap().to_owned()
        };
        let before = row(&ctx);
        assert_ne!(before, "stream 0");
        let (lo0, hi0) = range(&ctx).unwrap();
        // The wheel up would scroll the rows back up, if they took it.
        for _ in 0..2 {
            run(&ctx, &m, vec![moved(at), wheel(300.0)]);
        }
        for _ in 0..5 {
            run(&ctx, &m, vec![moved(at)]);
        }
        let (lo, hi) = range(&ctx).unwrap();
        assert!(hi - lo < (hi0 - lo0) * 0.9, "{lo} {hi}");
        assert_eq!(row(&ctx), before);
    }

    /// Spec §7: a frame over 10M STREAM frames of 1M streams stays under
    /// 16 ms, zoomed out (columns) and zoomed in (one bar per frame), with
    /// the pointer on the strip or on a waterfall row. Run by hand, in
    /// release:
    ///
    /// cargo test --release -p qlog-viewer streams_view::tests::a_frame -- --ignored --nocapture
    #[test]
    #[ignore = "large; run by hand before closing a milestone"]
    fn a_frame_of_10m_stream_frames_stays_within_budget() {
        const N: u32 = 10_000_000;
        const STREAMS: u32 = 1_000_000;
        // Frame i: 1000 bytes of stream 4 (i mod 1M), in rounds of 1M
        // frames; round 9 sends round 8's bytes again.
        let start = std::time::Instant::now();
        let items: Vec<StreamItem> = (0..N)
            .map(|i| {
                let round = i / STREAMS;
                StreamItem {
                    x: f64::from(i) * 1000.0,
                    end: f64::from(i + 1) * 1000.0,
                    stream: i % STREAMS,
                    offset: u64::from(round.min(8)) * 1000,
                    length: Some(1000),
                    retransmission: round == 9,
                    row: i,
                    packet_number: Some(u64::from(i)),
                    t: f64::from(i) * 0.001,
                }
            })
            .collect();
        let rows = (0..STREAMS)
            .map(|s| StreamRow {
                stream_id: 4 * u64::from(s),
                first: f64::from(s) * 1000.0,
                last: f64::from(9 * STREAMS + s + 1) * 1000.0,
                frames: 10,
                bytes: 10_000,
                retransmitted: 1000,
            })
            .collect();
        let m = Multiplex {
            dominant: Dominant::new(items.iter().map(|i| (i.stream, 1000))),
            items,
            rows,
            total: f64::from(N) * 1000.0,
            ..Default::default()
        };
        let build = start.elapsed();
        let big = Rect::from_min_size(pos2(0.0, 0.0), vec2(1200.0, 1400.0));
        let at = |lo: f64, hi: f64| Frame {
            rect: big,
            ..frame(lo, hi)
        };
        // Inside a column or bar, off its edges.
        let strip = pos2(601.0, STRIP / 2.0);
        let row = pos2(601.0, STRIP + GAP + 2.5 * ROW);
        let half = 500_000.0 * ROW;
        let cases = [
            // The whole strip: 600 columns of 16,667 frames.
            (at(0.0, m.total), 0.0, strip),
            // 10 frames of round 9, half way down the waterfall.
            (at(9.5e9, 9.5e9 + 1e4), half, strip),
            (at(9.5e9, 9.5e9 + 1e4), half, row),
        ];
        let mut out = Vec::new();
        for (f, scroll, pointer) in &cases {
            let start = std::time::Instant::now();
            let l = layout(&m, f, *scroll);
            let text = nearest(&l.hits, *pointer).map(|item| readout(&m, item));
            out.push((l.shapes.len(), text, start.elapsed()));
        }
        println!(
            "{N} STREAM frames of {STREAMS} streams: built in {build:?}; frames in {:?}, {:?} and {:?} -> {}, {} and {} shapes",
            out[0].2, out[1].2, out[2].2, out[0].0, out[1].0, out[2].0
        );
        let texts: Vec<Option<&str>> = out.iter().map(|o| o.1.as_deref()).collect();
        assert_eq!(
            texts,
            [
                // Column 300, 5,000,000,000 to 5,016,666,667 bytes: the
                // column, whose streams have a frame each, so the vote names
                // some stream of it, then frame 5,008,333 at its middle.
                Some(
                    "column bytes 5000000000 – 5016666667, 16667 frames, mostly stream 66664\nstream 33332\noffset 5000, length 1000\npacket 5008333 at 5008.333 ms"
                ),
                Some(
                    "stream 2000020\noffset 8000, length 1000\nretransmission\npacket 9500005 at 9500.005 ms"
                ),
                // Row 500,002, the third under the top of the waterfall.
                Some(
                    "stream 2000008\nstrip bytes 500002000 – 9500003000\nframes: 10, bytes: 10000, retransmitted: 1000"
                ),
            ]
        );
        for (_, _, t) in &out {
            assert!(t.as_secs_f64() < 0.016, "a frame took {t:?}");
        }
    }
}
