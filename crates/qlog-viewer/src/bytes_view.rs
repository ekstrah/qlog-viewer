//! The horizontal byte axis that the Streams and Packets views share (spec
//! §6.5, §6.6): the frame, the opening range, the axis, rows of bars drawn
//! one by one or per column, and picking.
//!
//! A row costs two binary searches to find its visible bars. When they are
//! more than one per [`COLUMN`] points, it is drawn per column instead, with
//! two galloping searches, a binary search and a [`Dominant`] query per
//! column (spec §7): O(W log n) for a view W points wide, whatever the number
//! of bars.

use egui::{
    Align2, Color32, Id, LayerId, Pos2, Rangef, Rect, Sense, Shape, Stroke, TextStyle, UiBuilder,
    pos2,
};
use qlog_core::lod::Dominant;

use crate::congestion_view::{X_MARGIN, bytes_label, claim, trimmed};
use crate::sequence_view::{
    Axis, CLICK_RADIUS, MIN_SPACING, gallop, navigate, nice_step, zoom_band,
};

/// The width of one column of a dense row, in points: below one bar per
/// column, bars would be under 2 points apart (spec §7).
pub const COLUMN: f32 = MIN_SPACING;

/// The narrowest range the views zoom to: one byte, or one frame when the
/// strip is by frame index.
pub const FLOOR: f64 = 1.0;

/// The fewest points between two axis lines: room for a label such as
/// "999.5 kB".
const AXIS_SPACING: f32 = 80.0;

/// The width of the row labels left of the rows, in points.
const GUTTER: f32 = 70.0;

/// The height of the title line, in points.
const TITLE: f32 = 20.0;

/// The height of the axis labels under the title, in points.
const AXIS_LABELS: f32 = 16.0;

/// Twelve colours, mid-tone, so each stands out on egui's dark and light
/// panels alike. Grey is left out: it is for bytes no size accounts for and
/// for types the drafts do not define.
pub const PALETTE: [Color32; 12] = [
    Color32::from_rgb(31, 119, 180),
    Color32::from_rgb(255, 127, 14),
    Color32::from_rgb(44, 160, 44),
    Color32::from_rgb(214, 39, 40),
    Color32::from_rgb(148, 103, 189),
    Color32::from_rgb(140, 86, 75),
    Color32::from_rgb(227, 119, 194),
    Color32::from_rgb(188, 189, 34),
    Color32::from_rgb(23, 190, 207),
    Color32::from_rgb(57, 59, 121),
    Color32::from_rgb(0, 128, 128),
    Color32::from_rgb(204, 153, 0),
];

/// Bytes of a packet that no logged size accounts for (spec §6.6).
pub const UNACCOUNTED: Color32 = Color32::from_rgb(128, 128, 128);

/// A frame or packet type that the drafts do not define.
pub const EXTENSION: Color32 = Color32::from_rgb(180, 180, 180);

/// A stream's colour, from its id. The two low bits are the stream's type
/// (RFC 9000 §2.1) and the rest its number, so consecutive streams of one
/// type get consecutive colours.
pub fn stream_color(id: u64) -> Color32 {
    PALETTE[(((id >> 2) + (id & 3) * 3) % 12) as usize]
}

/// `c` with each channel scaled by `k` (below 1: darker).
pub fn darker(c: Color32, k: f32) -> Color32 {
    let f = |v: u8| (f32::from(v) * k) as u8;
    Color32::from_rgb(f(c.r()), f(c.g()), f(c.b()))
}

/// `c` moved the share `k` of the way to white.
pub fn lighter(c: Color32, k: f32) -> Color32 {
    let f = |v: u8| (f32::from(v) + (255.0 - f32::from(v)) * k) as u8;
    Color32::from_rgb(f(c.r()), f(c.g()), f(c.b()))
}

/// Where a byte view's rows are drawn and which values they show.
#[derive(Debug, Clone, Copy)]
pub struct Frame {
    /// The rows' area, under the axis labels and right of the row labels.
    pub rect: Rect,
    /// The values (bytes, or frames) at the left and right edges.
    pub lo: f64,
    pub hi: f64,
    pub fg: Color32,
    /// The view's background, which parts adjacent packets.
    pub bg: Color32,
}

impl Frame {
    /// The x of value `v`, which is first moved into `lo..=hi`: whatever is
    /// left or right of the view stops at its edge.
    pub fn x(&self, v: f64) -> f32 {
        let v = v.max(self.lo).min(self.hi);
        let w = f64::from(self.rect.width());
        self.rect.left() + ((v - self.lo) / (self.hi - self.lo) * w) as f32
    }

    /// The value at `x`.
    pub fn value(&self, x: f32) -> f64 {
        self.lo + f64::from(x - self.rect.left()) * self.per_point()
    }

    pub fn per_point(&self) -> f64 {
        (self.hi - self.lo) / f64::from(self.rect.width())
    }

    /// Whether the frame can be drawn: a finite, ascending range and a rect
    /// with some area.
    pub fn valid(&self) -> bool {
        self.lo.is_finite()
            && self.hi.is_finite()
            && self.lo < self.hi
            && (self.hi - self.lo).is_finite()
            && self.per_point().is_finite()
            && self.rect.is_finite()
            && self.rect.width() > 0.0
            && self.rect.height() > 0.0
    }
}

/// The range a view opens on: 0 to `total` plus 2% (as the congestion
/// view), stopping at [`f64::MAX`]; 0 to 1 when there is nothing to show.
pub fn opening(total: f64) -> (f64, f64) {
    if total > 0.0 && total.is_finite() {
        (0.0, (total * (1.0 + X_MARGIN)).min(f64::MAX))
    } else {
        (0.0, 1.0)
    }
}

/// Something the pointer can be over: a drawn bar, column or row, and what
/// it stands for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hit<T> {
    pub rect: Rect,
    pub item: T,
}

/// The item of the hit nearest to `pos`, within [`CLICK_RADIUS`]; the first
/// one when several are as near, as when `pos` is inside two.
pub fn nearest<T: Copy>(hits: &[Hit<T>], pos: Pos2) -> Option<T> {
    hits.iter()
        .map(|h| (h.rect.distance_to_pos(pos), h.item))
        .filter(|(d, _)| *d <= CLICK_RADIUS)
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, item)| item)
}

/// A byte view laid out in one [`Frame`].
#[derive(Debug)]
pub struct Layout<T> {
    pub shapes: Vec<Shape>,
    /// Axis labels: their x and text, above the rows.
    pub axis: Vec<(f32, String)>,
    /// Row labels: the y of their middle and text, right-aligned left of
    /// the rows.
    pub labels: Vec<(f32, String)>,
    pub hits: Vec<Hit<T>>,
}

impl<T> Default for Layout<T> {
    fn default() -> Self {
        Layout {
            shapes: Vec::new(),
            axis: Vec::new(),
            labels: Vec::new(),
            hits: Vec::new(),
        }
    }
}

/// Vertical grid lines with their labels, at a 1, 2 or 5 × 10^k step at
/// least [`AXIS_SPACING`] points apart and at least 1 (bytes and frames are
/// whole). Bytes are labelled as the congestion view labels them; with
/// `by_index`, values are plain frame counts. A range so wide that the step
/// is not finite gets no axis.
pub fn axis<T>(f: &Frame, by_index: bool, out: &mut Layout<T>) {
    let min = f64::from(AXIS_SPACING) * f.per_point();
    if !min.is_finite() {
        return;
    }
    let step = nice_step(min).max(1.0);
    if !step.is_finite() {
        return;
    }
    let range_max = f.lo.abs().max(f.hi.abs());
    let first = (f.lo / step).ceil();
    let grid = Stroke::new(1.0, f.fg.gamma_multiply(0.15));
    for k in 0..1000 {
        let v = (first + f64::from(k)) * step;
        if v > f.hi {
            break;
        }
        let x = f.x(v);
        out.shapes.push(Shape::vline(x, f.rect.y_range(), grid));
        let text = if by_index {
            trimmed(v, 0)
        } else {
            bytes_label(v, step, range_max)
        };
        out.axis.push((x, text));
    }
}

/// The rect of a bar from value `a` to `b` in `band`: cut to the frame, and
/// at least 1 point wide so that it can be seen and pointed at, inside the
/// frame.
pub fn bar_rect(f: &Frame, a: f64, b: f64, band: Rangef) -> Rect {
    let (left, right) = (f.rect.left(), f.rect.right());
    let x0 = f.x(a).min(right - 1.0).max(left);
    let x1 = f.x(b).max(x0 + 1.0).min(right);
    Rect::from_x_y_ranges(x0..=x1, band)
}

/// A column of a dense row: the values it covers, `[v0, v1)`, how many
/// items reach into it, and their dominant key (spec §7).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Column<K> {
    pub v0: f64,
    pub v1: f64,
    pub count: usize,
    pub key: K,
}

/// `n` and `noun`, plural unless `n` is 1: "1 byte", "2 bytes".
pub fn count(n: u64, noun: &str) -> String {
    let s = if n == 1 { "" } else { "s" };
    format!("{n} {noun}{s}")
}

/// What one row of bars draws in `f`, in `band`. `items` are in x order and
/// do not overlap: `span` gives each one's start and end, and each ends at or
/// before the next one starts. `dominant` is over the same items, weighted
/// by width.
///
/// - When the bars in view are at most one per [`COLUMN`] points, each one:
///   its rect (see [`bar_rect`]), its index, and None. A bar in view reaches
///   into `[lo, hi)`; a bar of width 0 is in view when it sits there.
/// - Otherwise each column of [`COLUMN`] points that has bars: its rect, the
///   index of the bar at its middle value (or the nearest bar of the column),
///   and the [`Column`]: its values, its bar count and their dominant key
///   (spec §7). A column costs two galloping searches, one from the last bar
///   of the column before it, a binary search among its own bars and a
///   [`Dominant`] query.
pub fn row<T, K: Copy + Eq>(
    f: &Frame,
    band: Rangef,
    items: &[T],
    span: impl Fn(&T) -> (f64, f64),
    dominant: &Dominant<K>,
) -> Vec<(Rect, usize, Option<Column<K>>)> {
    let a = items.partition_point(|t| {
        let (s, e) = span(t);
        e <= f.lo && s < f.lo
    });
    let b = a + items
        .get(a..)
        .map_or(0, |rest| rest.partition_point(|t| span(t).0 < f.hi));
    let columns = (f.rect.width() / COLUMN).ceil() as usize;
    if b - a <= columns {
        return (a..b)
            .filter_map(|i| {
                let (s, e) = span(items.get(i)?);
                Some((bar_rect(f, s, e, band), i, None))
            })
            .collect();
    }
    let mut out = Vec::with_capacity(columns);
    let edge = |c: usize| (f.rect.left() + c as f32 * COLUMN).min(f.rect.right());
    let mut from = a;
    for c in 0..columns {
        let (x0, x1) = (edge(c), edge(c + 1));
        let (v0, v1) = (f.value(x0), f.value(x1).min(f.hi));
        let start = gallop(items, from, |t| {
            let (s, e) = span(t);
            e <= v0 && s < v0
        });
        let end = gallop(items, start, |t| span(t).0 < v1);
        // The bars before the last one that starts in this column end
        // where it starts, at the latest: none of them reaches the next
        // column.
        from = end.saturating_sub(1).max(start);
        let Some(key) = dominant.query(start..end) else {
            continue;
        };
        let middle = v0 + (v1 - v0) / 2.0;
        let mid = start + items[start..end].partition_point(|t| span(t).1 <= middle);
        let column = Column {
            v0,
            v1,
            count: end - start,
            key,
        };
        out.push((
            Rect::from_x_y_ranges(x0..=x1, band),
            mid.min(end - 1),
            Some(column),
        ));
    }
    out
}

/// The rows' area of a view that covers `rect`: right of the row labels
/// and under the title and axis labels; empty, never inverted, in a view too
/// small for them.
pub(crate) fn rows(rect: Rect) -> Rect {
    let left = (rect.left() + GUTTER).min(rect.right());
    let top = (rect.top() + TITLE + AXIS_LABELS).min(rect.bottom());
    Rect::from_min_max(pos2(left, top), rect.max)
}

/// What [`show`] draws a byte view with, besides its layout.
pub(crate) struct View<'a> {
    /// The layer the view paints on (spec §7). Export reads it back (spec §8).
    pub layer: LayerId,
    /// Where the range shown is kept, in egui's memory.
    pub id: Id,
    /// The range the view opens on (see [`opening`]).
    pub open: (f64, f64),
    /// The line above the axis.
    pub title: &'a str,
    /// The axis's unit, left of its labels.
    pub unit: &'a str,
    /// Whether the hover readout may show: the app turns it off while an
    /// export is pending, so a PNG screenshot never has it.
    pub hover: bool,
}

/// Draws a byte view in the space left in `ui`, on its own layer: the title,
/// the axis labels and unit, the row labels, and what `body` lays out in the
/// rows' frame. `body` gets the view's `Ui` too, for widgets of its own over
/// the rows; they are drawn on top of the layout.
///
/// Navigation is the sequence view's, along x (spec §6.3): box zoom,
/// Shift-drag pan, wheel and pinch zoom around the pointer, double-click
/// reset, every change through `zoom_range` with a floor of [`FLOOR`]. A
/// click picks the nearest hit; the hover readout, `readout` of the hit
/// under the pointer, shows as a tooltip (on its own layer, so export leaves
/// it out) while no drag is under way. Returns the rect the view covers, the
/// item a click picked and the readout shown.
pub(crate) fn show<T: Copy>(
    ui: &mut egui::Ui,
    v: &View<'_>,
    body: impl FnOnce(&mut egui::Ui, &Frame) -> Layout<T>,
    readout: impl Fn(T) -> String,
) -> (Rect, Option<T>, Option<String>) {
    let rect = ui.available_rect_before_wrap();
    claim(ui.ctx(), v.layer, rect);
    let (picked, shown) = ui
        .scope_builder(UiBuilder::new().layer_id(v.layer).max_rect(rect), |ui| {
            let painter = ui.painter_at(rect);
            painter.rect_filled(rect, 0.0, ui.visuals().panel_fill);
            // The layout goes here, under whatever `body` adds.
            let slot = painter.add(Shape::Noop);
            let area = rows(rect);
            let resp = ui.interact(area, v.id, Sense::click_and_drag());
            let range = ui.ctx().data(|m| m.get_temp(v.id)).unwrap_or(v.open);
            let range = navigate(ui, &resp, (area, Axis::X), range, (v.open, FLOOR));
            ui.ctx().data_mut(|m| m.insert_temp(v.id, range));
            let f = Frame {
                rect: area,
                lo: range.0,
                hi: range.1,
                fg: ui.visuals().text_color(),
                bg: ui.visuals().panel_fill,
            };
            let mut lay = body(ui, &f);
            painter.set(slot, Shape::Vec(std::mem::take(&mut lay.shapes)));
            let small = TextStyle::Small.resolve(ui.style());
            let axis_y = area.top() - AXIS_LABELS / 2.0;
            for (x, text) in &lay.axis {
                let at = pos2(*x, axis_y);
                painter.text(at, Align2::CENTER_CENTER, text, small.clone(), f.fg);
            }
            let at = pos2(area.left() - 6.0, axis_y);
            painter.text(at, Align2::RIGHT_CENTER, v.unit, small.clone(), f.fg);
            for (y, text) in &lay.labels {
                let at = pos2(area.left() - 6.0, *y);
                painter.text(at, Align2::RIGHT_CENTER, text, small.clone(), f.fg);
            }
            let body_font = TextStyle::Body.resolve(ui.style());
            let at = pos2(rect.left() + 4.0, rect.top() + TITLE / 2.0);
            painter.text(at, Align2::LEFT_CENTER, v.title, body_font, f.fg);
            if let Some(r) = zoom_band(ui, &resp, area, Axis::X) {
                painter.rect_filled(r, 0.0, ui.visuals().selection.bg_fill.gamma_multiply(0.3));
            }
            // The second click of a double-click resets the view instead.
            let picked = (resp.clicked() && !resp.double_clicked())
                .then(|| resp.interact_pointer_pos())
                .flatten()
                .and_then(|p| nearest(&lay.hits, p));
            let shown = resp
                .hover_pos()
                .filter(|_| v.hover && !resp.dragged() && !resp.drag_stopped())
                .and_then(|p| nearest(&lay.hits, p))
                .map(readout);
            if let Some(text) = &shown {
                resp.clone().on_hover_text_at_pointer(text.as_str());
            }
            (picked, shown)
        })
        .inner;
    (rect, picked, shown)
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{pos2, vec2};

    /// 1 point per value: x = 100 + v over 0..300, rows from y 20 to 220.
    fn frame(lo: f64, hi: f64) -> Frame {
        Frame {
            rect: Rect::from_min_size(pos2(100.0, 20.0), vec2(300.0, 200.0)),
            lo,
            hi,
            fg: Color32::WHITE,
            bg: Color32::BLACK,
        }
    }

    #[test]
    fn a_frame_maps_values_to_points_and_stops_at_its_edges() {
        let f = frame(0.0, 300.0);
        assert!(f.valid());
        assert_eq!((f.x(0.0), f.x(150.0), f.x(300.0)), (100.0, 250.0, 400.0));
        assert_eq!(f.value(250.0), 150.0);
        // Values outside the view stop at its edge: no point overflows.
        assert_eq!((f.x(-1e300), f.x(1e300)), (100.0, 400.0));
        assert_eq!(f.x(f64::NAN), 100.0);
        for bad in [
            frame(5.0, 5.0),
            frame(6.0, 5.0),
            frame(f64::NAN, 5.0),
            frame(0.0, f64::INFINITY),
            frame(-f64::MAX, f64::MAX),
            Frame {
                rect: Rect::from_min_size(pos2(0.0, 0.0), vec2(0.0, 10.0)),
                ..frame(0.0, 1.0)
            },
        ] {
            assert!(!bad.valid(), "{bad:?}");
        }
    }

    #[test]
    fn a_view_opens_on_the_total_plus_2_percent() {
        assert_eq!(opening(300.0), (0.0, 306.0));
        assert_eq!(opening(0.0), (0.0, 1.0));
        assert_eq!(opening(f64::NAN), (0.0, 1.0));
        assert_eq!(opening(f64::MAX), (0.0, f64::MAX));
        // The largest total a u64 sum gives.
        let (lo, hi) = opening(u64::MAX as f64);
        assert!(lo == 0.0 && hi.is_finite() && hi > u64::MAX as f64);
    }

    #[test]
    fn the_axis_labels_bytes_frames_and_never_a_fraction() {
        let labels = |f: &Frame, by_index: bool| {
            let mut out = Layout::<()>::default();
            axis(f, by_index, &mut out);
            out.axis
        };
        // 1 byte per point: lines 100 bytes (80 points or more) apart.
        let bytes = labels(&frame(0.0, 300.0), false);
        assert_eq!(
            bytes,
            vec![
                (100.0, "0".to_owned()),
                (200.0, "100 B".to_owned()),
                (300.0, "200 B".to_owned()),
                (400.0, "300 B".to_owned()),
            ]
        );
        let frames = labels(&frame(0.0, 300.0), true);
        let texts: Vec<&str> = frames.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(texts, ["0", "100", "200", "300"]);
        // Megabytes share one unit.
        let mb = labels(&frame(0.0, 3e6), false);
        let texts: Vec<&str> = mb.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(texts, ["0", "1 MB", "2 MB", "3 MB"]);
        // Zoomed to 3 bytes: whole bytes only.
        let few = labels(&frame(10.0, 13.0), false);
        let texts: Vec<&str> = few.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(texts, ["10 B", "11 B", "12 B", "13 B"]);
        // A range too wide for a finite step: no axis.
        assert!(labels(&frame(-f64::MAX, f64::MAX), false).is_empty());
    }

    /// `n` bars of width 1 from 0, the first half key 1 and the rest key 2.
    fn ones(n: usize) -> (Vec<(f64, f64)>, Dominant<u8>) {
        let bars: Vec<(f64, f64)> = (0..n).map(|i| (i as f64, i as f64 + 1.0)).collect();
        let keys = (0..n).map(|i| (if i < n / 2 { 1 } else { 2 }, 1));
        (bars, Dominant::new(keys))
    }

    #[test]
    fn a_row_draws_each_bar_until_they_are_under_2_points_apart() {
        let band = Rangef::new(20.0, 40.0);
        // 150 bars in 300 points: each one, at least 1 point wide.
        let (bars, dom) = ones(150);
        let each = row(&frame(0.0, 300.0), band, &bars, |b| *b, &dom);
        assert_eq!(each.len(), 150);
        assert_eq!(
            each[3],
            (Rect::from_x_y_ranges(103.0..=104.0, band), 3, None)
        );
        // Zoomed in on bars 10 to 12: only they are drawn.
        let zoomed = row(&frame(10.5, 12.5), band, &bars, |b| *b, &dom);
        let shown: Vec<usize> = zoomed.iter().map(|r| r.1).collect();
        assert_eq!(shown, [10, 11, 12]);
        // 151 bars: 150 columns, each with the bar at its middle and the
        // dominant key.
        let (bars, dom) = ones(1000);
        let cols = row(&frame(0.0, 1000.0), band, &bars, |b| *b, &dom);
        assert_eq!(cols.len(), 150);
        // Column 0 is 0 to 6.67: bars 0 to 6, bar 3 at its middle, key 1.
        let (rect, mid, col) = cols[0];
        assert_eq!((rect, mid), (Rect::from_x_y_ranges(100.0..=102.0, band), 3));
        let col = col.unwrap();
        assert_eq!((col.v0, col.count, col.key), (0.0, 7, 1));
        assert!((col.v1 - 20.0 / 3.0).abs() < 1e-9, "{col:?}");
        assert_eq!(cols[149].2.map(|c| c.key), Some(2));
        assert!(cols.iter().all(|c| c.0.width() > 0.0));
    }

    #[test]
    fn a_dense_column_takes_the_key_with_most_of_its_bytes() {
        // Per 10 bytes: one bar of 7 (key 1) and three of 1 (keys 2, 3, 4),
        // 40 bars in 2 points of 10 bytes each.
        let mut bars = Vec::new();
        let mut keys = Vec::new();
        for k in 0..10 {
            let x = f64::from(k) * 10.0;
            bars.push((x, x + 7.0));
            keys.push((1u8, 7));
            for j in 0..3 {
                let s = x + 7.0 + f64::from(j);
                bars.push((s, s + 1.0));
                keys.push((2 + j as u8, 1));
            }
        }
        let dom = Dominant::new(keys);
        let f = Frame {
            rect: Rect::from_min_size(pos2(0.0, 0.0), vec2(20.0, 10.0)),
            ..frame(0.0, 100.0)
        };
        let cols = row(&f, Rangef::new(0.0, 10.0), &bars, |b| *b, &dom);
        assert_eq!(cols.len(), 10);
        assert!(
            cols.iter().all(|c| c.2.is_some_and(|c| c.key == 1)),
            "{cols:?}"
        );
        // 30 bars in the first 3 bytes and one at 99: only the first and
        // last columns have bars, and only they are drawn.
        let gappy: Vec<(f64, f64)> = (0..30)
            .map(|i| (f64::from(i) / 10.0, f64::from(i + 1) / 10.0))
            .chain([(99.0, 100.0)])
            .collect();
        let dom = Dominant::new(gappy.iter().map(|_| (0u8, 1)));
        let cols = row(&f, Rangef::new(0.0, 10.0), &gappy, |b| *b, &dom);
        let xs: Vec<f32> = cols.iter().map(|c| c.0.left()).collect();
        assert_eq!(xs, [0.0, 18.0]);
    }

    #[test]
    fn a_dense_row_finds_the_bars_of_each_column_as_a_scan_does() {
        // 5,000 bars of 0 to 6 bytes, some after a gap, with keys 0 to 3,
        // from a fixed 64-bit LCG.
        let mut state = 7u64;
        let mut next = |m: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) % m
        };
        let mut x = 0.0;
        let mut bars = Vec::new();
        let mut keys = Vec::new();
        for _ in 0..5000 {
            x += if next(4) == 0 { next(20) as f64 } else { 0.0 };
            let w = next(7);
            bars.push((x, x + w as f64));
            keys.push((next(4) as u8, w));
            x += w as f64;
        }
        let dom = Dominant::new(keys);
        let band = Rangef::new(0.0, 10.0);
        for (lo, hi) in [(0.0, x), (1000.0, 9000.0), (3.5, 2503.5)] {
            let f = frame(lo, hi);
            let cols = row(&f, band, &bars, |b| *b, &dom);
            let mut got = cols.iter();
            for c in 0..150 {
                let (x0, x1) = (100.0 + 2.0 * c as f32, 102.0 + 2.0 * c as f32);
                let (v0, v1) = (f.value(x0), f.value(x1).min(hi));
                // Every bar that reaches into the column, by a scan.
                let mut inside = (0..bars.len())
                    .filter(|&i| (bars[i].1 > v0 || bars[i].0 >= v0) && bars[i].0 < v1);
                let Some(first) = inside.next() else {
                    continue;
                };
                let end = inside.next_back().map_or(first + 1, |i| i + 1);
                let middle = v0 + (v1 - v0) / 2.0;
                let mid = (first..end)
                    .find(|&i| bars[i].1 > middle)
                    .unwrap_or(end - 1);
                let column = dom.query(first..end).map(|key| Column {
                    v0,
                    v1,
                    count: end - first,
                    key,
                });
                let want = (Rect::from_x_y_ranges(x0..=x1, band), mid, column);
                assert_eq!(got.next(), Some(&want), "{lo}..{hi}, column {c}");
            }
            assert_eq!(got.next(), None);
        }
    }

    #[test]
    fn a_bar_of_width_0_at_the_left_edge_is_drawn_and_no_bar_leaves_the_frame() {
        let band = Rangef::new(20.0, 40.0);
        // A bar that ends at the left edge is out of view; one of width 0
        // that starts there is in it, as it is anywhere further right.
        let bars = [(0.0, 10.0), (10.0, 10.0), (10.0, 20.0)];
        let dom = Dominant::new([(0u8, 10), (0, 0), (0, 10)]);
        let drawn = row(&frame(10.0, 310.0), band, &bars, |b| *b, &dom);
        let at: Vec<(usize, f32, f32)> = drawn
            .iter()
            .map(|(r, i, _)| (*i, r.left(), r.right()))
            .collect();
        assert_eq!(at, [(1, 100.0, 101.0), (2, 100.0, 110.0)]);
        // A bar at the right edge keeps its point inside the frame.
        let f = frame(0.0, 300.0);
        assert_eq!(
            bar_rect(&f, 300.0, 300.0, band),
            Rect::from_x_y_ranges(399.0..=400.0, band)
        );
        assert_eq!(
            bar_rect(&f, 299.5, 1e9, band),
            Rect::from_x_y_ranges(399.0..=400.0, band)
        );
    }

    /// A wire of one 1-RTT packet per length, each holding one STREAM
    /// frame of that many bytes, of streams 0, 4 and 8 in turn.
    fn wire(lengths: &[u64]) -> qlog_core::wire::Wire {
        use qlog_core::wire::{FrameType, PacketType, StreamPart, Wire, WireFrame, WirePacket};
        let mut w = Wire::default();
        for (i, &length) in (0..).zip(lengths) {
            w.packets.push(WirePacket {
                row: i,
                t: f64::from(i),
                packet_type: PacketType::OneRtt,
                number: Some(u64::from(i)),
                path_id: None,
                length: Some(length),
                split: None,
                frames: i..i + 1,
            });
            w.frames.push(WireFrame {
                row: i,
                frame_type: FrameType::Stream,
                size: Some(length),
            });
            w.streams.push(StreamPart {
                frame: i,
                packet: i,
                stream_id: 4 * u64::from(i % 3),
                offset: 0,
                length: Some(length),
                fin: false,
            });
        }
        w
    }

    /// Asserts that a row over `spans` is drawn per column in `f`, and that
    /// each column holds the bars a scan finds: as many, the one at its
    /// middle among them, and their dominant key.
    fn columns_match_a_scan<K: Copy + Eq + std::fmt::Debug>(
        f: &Frame,
        spans: &[(f64, f64)],
        dom: &Dominant<K>,
    ) {
        let cols = row(f, Rangef::new(0.0, 10.0), spans, |b| *b, dom);
        assert!(!cols.is_empty());
        for (_, mid, col) in cols {
            let col = col.expect("drawn per column");
            let inside: Vec<usize> = (0..spans.len())
                .filter(|&i| (spans[i].1 > col.v0 || spans[i].0 >= col.v0) && spans[i].0 < col.v1)
                .collect();
            assert_eq!(col.count, inside.len(), "{col:?}");
            assert!(inside.contains(&mid), "{col:?}: {mid}");
            let (first, last) = (inside[0], inside[inside.len() - 1]);
            assert_eq!(Some(col.key), dom.query(first..last + 1), "{col:?}");
        }
    }

    #[test]
    fn a_dense_row_finds_its_bars_past_u64_max_and_2_pow_53() {
        use qlog_core::packetization::packetize;
        use qlog_core::streams::multiplex;
        let index = qlog_core::EventIndex::default();
        // 200 packets and frames of u64::MAX bytes, then 200 of 100 bytes:
        // the short ones start past 200 × u64::MAX, where f64 rounds them
        // all to the same value.
        let mut lengths = vec![u64::MAX; 200];
        lengths.extend([100; 200]);
        // 2^53 bytes, then 399 frames of 1 to 3 bytes, where f64 holds
        // only even values.
        let mut past_2_53 = vec![1u64 << 53];
        past_2_53.extend((0..399).map(|i| 1 + i % 3));
        for (lengths, lo) in [(lengths, 0.0), (past_2_53, 2f64.powi(53))] {
            let w = wire(&lengths);
            let m = multiplex(&w, &index);
            let p = packetize(&w, &index);
            let f = frame(lo, lo + (m.total - lo) * 1.02);
            let items: Vec<_> = m.items.iter().map(|i| (i.x, i.end)).collect();
            columns_match_a_scan(&f, &items, &m.dominant);
            let packets: Vec<_> = p.packets.iter().map(|b| (b.x, b.end)).collect();
            columns_match_a_scan(&f, &packets, &p.packet_dominant);
            let frames: Vec<_> = p.frames.iter().map(|b| (b.x, b.end)).collect();
            columns_match_a_scan(&f, &frames, &p.frame_dominant);
        }
    }

    #[test]
    fn a_dense_row_counts_zero_width_bars_at_the_left_edge() {
        // 200 bare-FIN bars at byte 0, more than the 150 columns: the view
        // opens on (0, 1), so they all sit on its left edge.
        let spans = vec![(0.0, 0.0); 200];
        let dom = Dominant::new(spans.iter().map(|_| (0u8, 0)));
        let f = frame(0.0, 1.0);
        let cols = row(&f, Rangef::new(0.0, 10.0), &spans, |b| *b, &dom);
        let total: usize = cols
            .iter()
            .filter_map(|(_, _, c)| c.as_ref())
            .map(|c| c.count)
            .sum();
        assert_eq!(total, 200);
        columns_match_a_scan(&f, &spans, &dom);
    }

    #[test]
    fn the_nearest_hit_within_8_points_wins() {
        let hits = [
            Hit {
                rect: Rect::from_min_max(pos2(0.0, 0.0), pos2(10.0, 10.0)),
                item: 'a',
            },
            Hit {
                rect: Rect::from_min_max(pos2(30.0, 0.0), pos2(40.0, 10.0)),
                item: 'b',
            },
        ];
        assert_eq!(nearest(&hits, pos2(5.0, 5.0)), Some('a'));
        assert_eq!(nearest(&hits, pos2(25.0, 5.0)), Some('b'));
        assert_eq!(nearest(&hits, pos2(17.5, 5.0)), Some('a'));
        assert_eq!(nearest(&hits, pos2(20.0, 5.0)), None);
        assert_eq!(nearest(&hits, pos2(5.0, 18.5)), None);
        assert_eq!(nearest::<char>(&[], pos2(5.0, 5.0)), None);
    }

    #[test]
    fn consecutive_streams_of_one_type_get_different_colours() {
        // Client-initiated bidirectional streams 0, 4, 8, ... (RFC 9000 §2.1).
        let bidi: Vec<Color32> = (0..12).map(|n| stream_color(4 * n)).collect();
        for (i, c) in bidi.iter().enumerate() {
            assert!(!bidi[..i].contains(c), "stream {} repeats", 4 * i);
        }
        assert_eq!(stream_color(48), stream_color(0));
        assert_eq!(stream_color(u64::MAX), stream_color(u64::MAX));
        assert!(!PALETTE.contains(&UNACCOUNTED) && !PALETTE.contains(&EXTENSION));
        assert_eq!(
            darker(Color32::from_rgb(100, 200, 50), 0.6),
            Color32::from_rgb(60, 120, 30)
        );
        assert_eq!(
            lighter(Color32::from_rgb(55, 255, 0), 0.5),
            Color32::from_rgb(155, 255, 127)
        );
    }
}
