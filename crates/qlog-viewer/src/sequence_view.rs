//! The sequence diagram (spec §6.4): the client lane on the left, the server
//! lane on the right and time running down, painted on the view's own layer so
//! that export can read it back (spec §7, §8).
//!
//! Every frame costs at most:
//! - two binary searches per lane to find the candidate arrows, then at most
//!   [`MAX_ARROWS`] arrows drawn; past that, or when a lane has more than one
//!   packet per [`MIN_SPACING`] points, density bars instead, which cost
//!   O(H log n) for a view H points high;
//! - O(H log n) for ticks and markers, at most one of each per
//!   [`MIN_SPACING`] points;
//! - at most 2·H / row height label parses.

use std::collections::BTreeSet;
use std::sync::{Arc, Weak};

use egui::{Color32, Pos2, Rect, Shape, Stroke, pos2, vec2};
use qlog_core::sequence::{Arrow, ArrowKind, Diagram, Endpoint, Mark, Packet};

use crate::congestion_view::trimmed;

/// The distance from each edge of the view to its lane, in points. The time
/// labels sit left of the client lane.
const LANE_INSET: f32 = 70.0;

/// A one-sided arrow (spec §6.4) reaches the middle between the lanes and
/// drops this many points per point across: its fixed slope.
const SLOPE: f32 = 0.15;

/// Below this many points between packets, on average, a lane would be
/// unreadable: the view shows density bars (spec §6.4).
pub const MIN_SPACING: f32 = 2.0;

/// The most arrows one frame draws; more and the view shows density bars.
pub const MAX_ARROWS: usize = 20_000;

/// The height of one density bar, in points.
const BUCKET: f32 = 2.0;

/// How far from an arrow or a marker, in points, a click still selects it.
pub const CLICK_RADIUS: f32 = 8.0;

/// The fewest points between two time-axis lines.
const AXIS_SPACING: f32 = 40.0;

/// A one-sided arrow is dashed for this many points at the end whose time is
/// unknown (spec §6.4).
const DASHED: f32 = 40.0;

const HEAD: f32 = 7.0;
const CROSS: f32 = 4.0;
const TICK: f32 = 6.0;
const MARK: f32 = 3.5;

/// Arrows from the client (blue) and from the server (green).
const DIRECTION: [Color32; 2] = [
    Color32::from_rgb(70, 130, 220),
    Color32::from_rgb(60, 170, 90),
];
const DUPLICATE: Color32 = Color32::from_rgb(230, 150, 30);
const LOST: Color32 = Color32::from_rgb(220, 50, 50);
const NOT_LOST: Color32 = Color32::from_rgb(140, 140, 140);

/// One event of the diagram: its lane and its index row in that lane's trace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventRef {
    pub lane: usize,
    pub row: u32,
}

/// What a click selected: an event, and for a matched or duplicate arrow the
/// event at its other end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pick {
    pub event: EventRef,
    pub far: Option<EventRef>,
}

/// Where the diagram is drawn and which times it shows.
#[derive(Debug, Clone, Copy)]
pub struct Frame {
    /// The time area: lanes, arrows and ticks.
    pub rect: Rect,
    /// The display time (ms, see [`Diagram::display`]) at the top and bottom.
    pub lo: f64,
    pub hi: f64,
    /// θ with the manual offset added.
    pub theta: f64,
    /// The height of one label, in points.
    pub row_height: f32,
    pub fg: Color32,
}

impl Frame {
    /// The x of a lane.
    pub fn x(&self, lane: usize) -> f32 {
        // In a view narrower than two insets, the lanes still keep their
        // order: the client on the left (spec §6.4).
        let inset = LANE_INSET.min(self.rect.width() / 4.0);
        if lane == 0 {
            self.rect.left() + inset
        } else {
            self.rect.right() - inset
        }
    }

    /// The y of display time `ms`.
    pub fn y(&self, ms: f64) -> f32 {
        let h = f64::from(self.rect.height());
        self.rect.top() + ((ms - self.lo) / (self.hi - self.lo) * h) as f32
    }

    /// The display time at `y`.
    pub fn ms(&self, y: f32) -> f64 {
        self.lo + f64::from(y - self.rect.top()) * self.ms_per_point()
    }

    pub fn ms_per_point(&self) -> f64 {
        (self.hi - self.lo) / f64::from(self.rect.height())
    }

    /// How far down a one-sided arrow drops, in points.
    fn drop(&self) -> f32 {
        (self.x(1) - self.x(0)).abs() / 2.0 * SLOPE
    }

    fn valid(&self) -> bool {
        self.lo.is_finite()
            && self.hi.is_finite()
            && self.lo < self.hi
            && (self.hi - self.lo).is_finite()
            && self.ms_per_point().is_finite()
            && self.theta.is_finite()
            && self.rect.is_finite()
            && self.rect.height() > 0.0
            && self.rect.width() > 0.0
    }

    /// The part of the line from (`x0`, `t0`) to (`x1`, `t1`), times in
    /// display ms, between `lo` and `hi`: `s0..s1` along it, 0 at the start
    /// and 1 at the end. Clipping in time keeps a far-off end from
    /// overflowing a point.
    fn clip(&self, t0: f64, t1: f64) -> Option<(f64, f64)> {
        if !(t0.is_finite() && t1.is_finite()) {
            return None;
        }
        let (s0, s1) = if t0 == t1 {
            if t0 < self.lo || t0 > self.hi {
                return None;
            }
            (0.0, 1.0)
        } else {
            // At half scale, so that no difference overflows.
            let (h0, d) = (t0 / 2.0, t1 / 2.0 - t0 / 2.0);
            let a = (self.lo / 2.0 - h0) / d;
            let b = (self.hi / 2.0 - h0) / d;
            (a.min(b).max(0.0), a.max(b).min(1.0))
        };
        (s0 <= s1).then_some((s0, s1))
    }

    /// The point `s` along the line from (`x0`, `t0`) to (`x1`, `t1`), for
    /// an `s` that [`Frame::clip`] returned.
    fn along(&self, (x0, t0): (f32, f64), (x1, t1): (f32, f64), s: f64) -> Pos2 {
        let t = (t0 * (1.0 - s) + t1 * s).clamp(self.lo, self.hi);
        pos2(x0 + (x1 - x0) * s as f32, self.y(t))
    }
}

/// What a hit is: the arrow, tick or marker drawn there.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Item {
    /// An arrow anchored on lane `.0`.
    Arrow(usize, Arrow),
    /// Tick `.1` of lane `.0`: an index into its [`Endpoint::ticks`].
    Tick(usize, u32),
    /// A `packet_dropped` marker on lane `.0`.
    Dropped(usize, Mark),
    /// A `packet_buffered` marker on lane `.0`.
    Buffered(usize, Mark),
}

/// Something a click can select, in points: what it picks, and what it is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Hit {
    Segment(Pos2, Pos2, Pick, Item),
    Point(Pos2, Pick, Item),
}

/// The diagram laid out in one [`Frame`].
#[derive(Default)]
pub struct Layout {
    pub shapes: Vec<Shape>,
    /// Arrow labels, centred above their arrow's middle.
    pub labels: Vec<(Pos2, String)>,
    /// Time-axis labels: their y and text, right-aligned left of the client
    /// lane.
    pub axis: Vec<(f32, String)>,
    pub hits: Vec<Hit>,
    /// Density bars instead of arrows: picks go through [`dense_pick`].
    pub dense: bool,
}

/// Each lane's endpoint (weakly held, so its address cannot be reused while
/// cached) and tick count: the lanes a tick cache was made for.
type LaneKey = [(Weak<Endpoint>, usize); 2];

/// What the user set in the view of one lanes pair: the manual offset; and
/// the ticks drawn for the tick names turned on.
#[derive(Default)]
pub struct ViewState {
    /// Added to θ, in ms (spec §6.4).
    pub manual_ms: f64,
    shown: [Vec<u32>; 2],
    shown_for: Option<(LaneKey, BTreeSet<String>)>,
}

impl ViewState {
    /// The ticks to draw on each lane, as indices into the lane's
    /// [`Endpoint::ticks`]: those whose name is in `on` (spec §6.4: ticks
    /// start off, and the user turns names on). Cached until the lanes or
    /// `on` change, so that a frame does not walk every tick.
    pub fn ticks(&mut self, d: &Diagram, on: &BTreeSet<String>) -> &[Vec<u32>; 2] {
        let lanes = d.lanes.each_ref().map(|l| {
            l.as_ref()
                .map_or((Weak::new(), 0), |e| (Arc::downgrade(e), e.ticks.len()))
        });
        let fresh = self.shown_for.as_ref().is_some_and(|(l, o)| {
            o == on
                && l.iter()
                    .zip(&lanes)
                    .all(|(a, b)| a.0.ptr_eq(&b.0) && a.1 == b.1)
        });
        if !fresh {
            self.shown = d
                .lanes
                .each_ref()
                .map(|l| l.as_ref().map(|e| shown_ticks(e, on)).unwrap_or_default());
            self.shown_for = Some((lanes, on.clone()));
        }
        &self.shown
    }
}

fn shown_ticks(e: &Endpoint, on: &BTreeSet<String>) -> Vec<u32> {
    let shown: Vec<bool> = e.names.iter().map(|n| on.contains(n)).collect();
    if !shown.contains(&true) {
        return Vec::new();
    }
    (0..e.ticks.len())
        .filter(|&i| {
            e.tick_names
                .get(i)
                .and_then(|&n| shown.get(usize::from(n)))
                .copied()
                .unwrap_or(false)
        })
        .map(|i| i as u32)
        .collect()
}

/// The smallest 1, 2 or 5 × 10^k at least `min`.
pub fn nice_step(min: f64) -> f64 {
    if !(min.is_finite() && min > 0.0) {
        return 1.0;
    }
    let p = 10f64.powf(min.log10().floor());
    [1.0, 2.0, 5.0, 10.0]
        .into_iter()
        .map(|m| m * p)
        .find(|&s| s >= min)
        .unwrap_or(10.0 * p)
}

/// The items with `t` in `from..to`, split into `rows` equal rows: the first
/// item of each row that has one. One binary search per row (spec §7).
pub fn thinned<T>(items: &[T], t: impl Fn(&T) -> f64, from: f64, to: f64, rows: usize) -> Vec<&T> {
    let mut out = Vec::new();
    let step = (to - from) / rows.max(1) as f64;
    let mut next = 0;
    for r in 0..rows.max(1) {
        let (lo, hi) = (from + step * r as f64, from + step * (r + 1) as f64);
        let i = next + items[next..].partition_point(|x| t(x) < lo);
        match items.get(i) {
            Some(x) if t(x) < hi => {
                out.push(x);
                next = i + 1;
            }
            _ => next = i,
        }
    }
    out
}

/// The arrows of `lane` that may cross the frame: those whose anchor lies
/// in the time range widened by the lane's spread and a one-sided drop.
fn candidates<'a>(d: &'a Diagram, f: &Frame, lane: usize) -> &'a [Arrow] {
    let arrows = &d.arrows[lane];
    // Everything is compared in display time, which is monotonic in a lane's
    // own time. Going back to lane time would subtract the lane's origin and
    // θ, which can overflow when every display time is finite.
    let shift = |l: usize| {
        if l == 1 && d.is_merged() {
            f.theta
        } else {
            0.0
        }
    };
    // A far end's display time minus its anchor's is `spread` plus this.
    let c = shift(lane) - shift(1 - lane);
    let (dmin, dmax) = d.spread[lane].map_or((0.0, 0.0), |(a, b)| (a + c, b + c));
    // An unsent arrow drops twice as far as a one-sided one.
    let pad = 2.0 * f64::from(f.drop()) * f.ms_per_point();
    let from = f.lo - dmax.max(0.0) - pad;
    let to = f.hi - dmin.min(0.0) + pad;
    let at = |x: &Arrow| d.display(lane, x.t, f.theta);
    let a = arrows.partition_point(|x| at(x) < from);
    let b = arrows.partition_point(|x| at(x) <= to);
    &arrows[a..b.max(a)]
}

/// How many packets of `e` lie in the frame on lane `lane`.
fn packets_in_view(d: &Diagram, f: &Frame, lane: usize, e: &Endpoint) -> usize {
    let at = |x: &Packet| d.display(lane, x.t, f.theta);
    let count = |p: &[Packet]| {
        let a = p.partition_point(|x| at(x) < f.lo);
        p.partition_point(|x| at(x) <= f.hi).saturating_sub(a)
    };
    count(&e.sent) + count(&e.received)
}

/// Lays the diagram out in `f`: lanes, time axis, arrows or density bars,
/// ticks (`ticks`, see [`ViewState::ticks`]) and markers. `label` gives an
/// arrow's label from its anchor event and is called only for labels that
/// will be drawn.
pub fn layout(
    d: &Diagram,
    f: &Frame,
    ticks: &[Vec<u32>; 2],
    label: &mut dyn FnMut(usize, u32) -> Option<String>,
) -> Layout {
    let mut out = Layout::default();
    if !f.valid() {
        return out;
    }
    axis(f, &mut out);
    let lanes: Vec<(usize, &Endpoint)> = d
        .lanes
        .iter()
        .enumerate()
        .filter_map(|(l, e)| Some((l, e.as_deref()?)))
        .collect();
    for &(lane, _) in &lanes {
        let x = f.x(lane);
        out.shapes
            .push(Shape::vline(x, f.rect.y_range(), Stroke::new(1.0, f.fg)));
    }
    let candidates = [candidates(d, f, 0), candidates(d, f, 1)];
    let limit = (f.rect.height() / MIN_SPACING) as usize;
    out.dense = candidates.iter().map(|c| c.len()).sum::<usize>() > MAX_ARROWS
        || lanes
            .iter()
            .any(|&(lane, e)| packets_in_view(d, f, lane, e) > limit);
    if out.dense {
        for &(lane, e) in &lanes {
            bars(d, f, lane, e, &mut out);
        }
    } else {
        arrows(d, f, candidates, label, &mut out);
    }
    for &(lane, e) in &lanes {
        marks(d, f, lane, e, &ticks[lane], &mut out);
    }
    out
}

fn axis(f: &Frame, out: &mut Layout) {
    // In a short view over a wide range, the spacing, or the nice step up
    // from it, can be more ms than an f64 holds: no step, so no axis.
    let min = f64::from(AXIS_SPACING) * f.ms_per_point();
    if !min.is_finite() {
        return;
    }
    let step = nice_step(min);
    if !step.is_finite() {
        return;
    }
    let decimals = (-step.log10().floor()).max(0.0) as usize;
    let first = (f.lo / step).ceil();
    let grid = Stroke::new(1.0, f.fg.gamma_multiply(0.15));
    let across = f.x(0)..=f.x(1);
    for k in 0..1000 {
        let v = (first + f64::from(k)) * step;
        if v > f.hi {
            break;
        }
        let y = f.y(v);
        out.shapes.push(Shape::hline(across.clone(), y, grid));
        out.axis.push((y, trimmed(v, decimals)));
    }
}

/// Which part of an arrow is dashed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dash {
    No,
    /// The last [`DASHED`] points: a send whose receive is unknown.
    End,
    /// The first [`DASHED`] points: a receive whose send is unknown.
    Start,
    /// All of it: a receive with no send in the sender's trace.
    All,
}

/// Draws the part of an arrow inside the frame, with a head (or with `head`
/// false, a ✕) at its end when the end is inside, and returns its ends for
/// picking.
fn arrow(
    f: &Frame,
    from: (f32, f64),
    to: (f32, f64),
    (color, dash, head): (Color32, Dash, bool),
    out: &mut Layout,
) -> Option<(Pos2, Pos2)> {
    let (s0, s1) = f.clip(from.1, to.1)?;
    let at = |s: f64| f.along(from, to, s);
    let (a, b) = (at(s0), at(s1));
    let stroke = Stroke::new(1.5, color);
    // The dashed share of the arrow. Only one-sided arrows have a part
    // dashed; they are short, so their unclipped length is a few points.
    let k = match dash {
        Dash::No => 0.0,
        Dash::All => 1.0,
        Dash::End | Dash::Start => {
            let full = (pos2(to.0, f.y(to.1)) - pos2(from.0, f.y(from.1))).length();
            f64::from((DASHED / full).min(1.0))
        }
    };
    let (solid, dashed) = match dash {
        Dash::No => ((s0, s1), (1.0, 0.0)),
        Dash::All => ((1.0, 0.0), (s0, s1)),
        Dash::End => ((s0, s1.min(1.0 - k)), (s0.max(1.0 - k), s1)),
        Dash::Start => ((s0.max(k), s1), (s0, s1.min(k))),
    };
    if solid.0 < solid.1 || (dash == Dash::No && solid.0 == solid.1) {
        out.shapes
            .push(Shape::line_segment([at(solid.0), at(solid.1)], stroke));
    }
    if dashed.0 < dashed.1 {
        let line = [at(dashed.0), at(dashed.1)];
        out.shapes
            .extend(Shape::dashed_line(&line, stroke, 5.0, 3.0));
    }
    if s1 >= 1.0 && a != b {
        let dir = (b - a).normalized();
        if head {
            let n = dir.rot90() * (HEAD / 2.0);
            out.shapes.push(Shape::convex_polygon(
                vec![b, b - dir * HEAD + n, b - dir * HEAD - n],
                color,
                Stroke::NONE,
            ));
        } else {
            let s = Stroke::new(2.0, color);
            let (u, v) = (vec2(CROSS, CROSS), vec2(CROSS, -CROSS));
            out.shapes.push(Shape::line_segment([b - u, b + u], s));
            out.shapes.push(Shape::line_segment([b - v, b + v], s));
        }
    }
    Some((a, b))
}

fn arrows(
    d: &Diagram,
    f: &Frame,
    candidates: [&[Arrow]; 2],
    label: &mut dyn FnMut(usize, u32) -> Option<String>,
    out: &mut Layout,
) {
    let drop = f64::from(f.drop()) * f.ms_per_point();
    // A one-sided arrow's made-up far end stays a finite time.
    let near = |t: f64| t.clamp(-f64::MAX, f64::MAX);
    let mut slots: Vec<(Pos2, usize, u32)> = Vec::new();
    for (lane, list) in candidates.into_iter().enumerate() {
        let other = 1 - lane;
        let (x0, xo) = (f.x(lane), f.x(other));
        let xm = (x0 + xo) / 2.0;
        for a in list {
            let t0 = near(d.display(lane, a.t, f.theta));
            let from = if a.leaves() { lane } else { other };
            let color = DIRECTION[from];
            let event = EventRef { lane, row: a.row };
            let mut far = None;
            let drawn = match a.kind {
                ArrowKind::Matched | ArrowKind::Duplicate => {
                    let Some(m) = a.far else { continue };
                    far = Some(EventRef {
                        lane: other,
                        row: m.row,
                    });
                    let t1 = near(d.display(other, m.t, f.theta));
                    let color = if a.kind == ArrowKind::Duplicate {
                        DUPLICATE
                    } else {
                        color
                    };
                    arrow(f, (x0, t0), (xo, t1), (color, Dash::No, true), out)
                }
                ArrowKind::Sent => arrow(
                    f,
                    (x0, t0),
                    (xm, near(t0 + drop)),
                    (color, Dash::End, true),
                    out,
                ),
                ArrowKind::Received => arrow(
                    f,
                    (xm, near(t0 - drop)),
                    (x0, t0),
                    (color, Dash::Start, true),
                    out,
                ),
                ArrowKind::Unreceived { lost } => {
                    let color = if lost { LOST } else { NOT_LOST };
                    arrow(
                        f,
                        (x0, t0),
                        (xm, near(t0 + drop)),
                        (color, Dash::No, false),
                        out,
                    )
                }
                ArrowKind::Unsent => {
                    let from = (xo, near(t0 - 2.0 * drop));
                    arrow(f, from, (x0, t0), (color, Dash::All, true), out)
                }
            };
            if let Some((p, q)) = drawn {
                let item = Item::Arrow(lane, *a);
                out.hits.push(Hit::Segment(p, q, Pick { event, far }, item));
                slots.push((p + (q - p) / 2.0, lane, a.row));
            }
        }
    }
    // Labels where they do not overlap (spec §6.4): top down, each at least a
    // row below the last. Only the labels tried count against the budget.
    slots.sort_by(|a, b| a.0.y.total_cmp(&b.0.y));
    let budget = 2 * (f.rect.height() / f.row_height.max(1.0)) as usize + 2;
    let mut last = f32::NEG_INFINITY;
    let mut tried = 0;
    for (at, lane, row) in slots {
        if at.y - last < f.row_height {
            continue;
        }
        if tried == budget {
            break;
        }
        tried += 1;
        if let Some(text) = label(lane, row) {
            out.labels.push((at, text));
            last = at.y;
        }
    }
}

/// Density bars on `lane`: per [`BUCKET`] points, the packets sent (toward
/// the middle, in the lane's send colour) and received (after them, in the
/// other colour), scaled to the fullest bucket.
fn bars(d: &Diagram, f: &Frame, lane: usize, e: &Endpoint, out: &mut Layout) {
    let rows = (f.rect.height() / BUCKET).ceil() as usize;
    // Where each bucket starts in a list, and the end of the last: one
    // binary search per boundary, shared by the buckets on either side. The
    // last bucket may reach past the bottom; its end is `hi`, which keeps it
    // finite.
    let bounds = |p: &[Packet]| -> Vec<usize> {
        (0..=rows)
            .map(|r| {
                let t = edge(f, r);
                p.partition_point(|x| d.display(lane, x.t, f.theta) < t)
            })
            .collect()
    };
    let (sb, rb) = (bounds(&e.sent), bounds(&e.received));
    let buckets: Vec<(usize, usize)> = (0..rows)
        .map(|r| {
            (
                sb[r + 1].saturating_sub(sb[r]),
                rb[r + 1].saturating_sub(rb[r]),
            )
        })
        .collect();
    let max = buckets.iter().map(|(s, r)| s + r).max().unwrap_or(0).max(1);
    let full = (f.x(1) - f.x(0)).abs() * 0.4;
    let toward = if lane == 0 { 1.0 } else { -1.0 };
    let x = f.x(lane);
    for (r, (s, rc)) in buckets.into_iter().enumerate() {
        let y = f.rect.top() + r as f32 * BUCKET;
        let ws = full * s as f32 / max as f32;
        let wr = full * rc as f32 / max as f32;
        for (x0, w, color) in [
            (x, ws, DIRECTION[lane]),
            (x + toward * ws, wr, DIRECTION[1 - lane]),
        ] {
            if w > 0.0 {
                let r = Rect::from_two_pos(pos2(x0, y), pos2(x0 + toward * w, y + BUCKET));
                out.shapes.push(Shape::rect_filled(r, 0.0, color));
            }
        }
    }
}

/// The display time where density bar `r` starts, counted from the top;
/// the bar ends where bar `r + 1` starts.
fn edge(f: &Frame, r: usize) -> f64 {
    f.ms(f.rect.top() + r as f32 * BUCKET).min(f.hi)
}

/// Ticks for the shown non-packet events, filled circles for
/// `packet_dropped` and hollow squares for `packet_buffered`, on `lane`.
fn marks(d: &Diagram, f: &Frame, lane: usize, e: &Endpoint, shown: &[u32], out: &mut Layout) {
    let (from, to) = (f.lo, f.hi);
    // One of each per MIN_SPACING points, as for arrows.
    let rows = (f.rect.height() / MIN_SPACING).ceil() as usize;
    let x = f.x(lane);
    let outward = if lane == 0 { -TICK } else { TICK };
    // In display time, as in `candidates`.
    let show = |t: f64| d.display(lane, t, f.theta);
    let at = |t: f64| pos2(x, f.y(show(t)));
    let tick_t = |&i: &u32| e.ticks.get(i as usize).map_or(f64::NAN, |m| show(m.t));
    for &i in thinned(shown, tick_t, from, to, rows) {
        let Some(m) = e.ticks.get(i as usize) else {
            continue;
        };
        let p = at(m.t);
        out.shapes.push(Shape::hline(
            p.x.min(p.x + outward)..=p.x.max(p.x + outward),
            p.y,
            Stroke::new(1.0, f.fg),
        ));
        out.hits
            .push(Hit::Point(p, pick(lane, m.row), Item::Tick(lane, i)));
    }
    for m in thinned(&e.dropped, |m| show(m.t), from, to, rows) {
        let p = at(m.t);
        out.shapes.push(Shape::circle_filled(p, MARK, f.fg));
        out.hits
            .push(Hit::Point(p, pick(lane, m.row), Item::Dropped(lane, *m)));
    }
    for m in thinned(&e.buffered, |m| show(m.t), from, to, rows) {
        let p = at(m.t);
        let r = Rect::from_center_size(p, vec2(2.0 * MARK, 2.0 * MARK));
        out.shapes.push(Shape::rect_stroke(
            r,
            0.0,
            Stroke::new(1.0, f.fg),
            egui::StrokeKind::Middle,
        ));
        out.hits
            .push(Hit::Point(p, pick(lane, m.row), Item::Buffered(lane, *m)));
    }
}

fn pick(lane: usize, row: u32) -> Pick {
    Pick {
        event: EventRef { lane, row },
        far: None,
    }
}

/// The hit nearest to `pos`, within [`CLICK_RADIUS`].
pub fn nearest(hits: &[Hit], pos: Pos2) -> Option<Pick> {
    nearest_hit(hits, pos).map(|(_, p, _)| p)
}

/// [`nearest`], with its distance in points and what it is.
fn nearest_hit(hits: &[Hit], pos: Pos2) -> Option<(f32, Pick, Item)> {
    hits.iter()
        .map(|h| match *h {
            Hit::Segment(a, b, p, item) => {
                let ab = b - a;
                let s = if ab.length_sq() > 0.0 {
                    ((pos - a).dot(ab) / ab.length_sq()).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                ((a + ab * s).distance(pos), p, item)
            }
            Hit::Point(q, p, item) => (q.distance(pos), p, item),
        })
        .filter(|(dist, ..)| *dist <= CLICK_RADIUS)
        .min_by(|a, b| a.0.total_cmp(&b.0))
}

/// With density bars, the packet nearest in time to `pos` on the nearer
/// lane, within [`CLICK_RADIUS`].
pub fn dense_pick(d: &Diagram, f: &Frame, pos: Pos2) -> Option<Pick> {
    dense_hit(d, f, pos).map(|(_, p)| p)
}

/// [`dense_pick`], with its distance in points.
fn dense_hit(d: &Diagram, f: &Frame, pos: Pos2) -> Option<(f32, Pick)> {
    let (dist, lane, row, _) = dense_packet(d, f, pos)?;
    let far = far_of(d, lane, row);
    Some((
        dist,
        Pick {
            event: EventRef { lane, row },
            far,
        },
    ))
}

/// With density bars, the packet nearest in time to `pos` on the nearer
/// lane, within [`CLICK_RADIUS`]: its distance in points, lane, row and
/// display time. The distance is in y only: a density bar spans across the
/// lane.
fn dense_packet(d: &Diagram, f: &Frame, pos: Pos2) -> Option<(f32, usize, u32, f64)> {
    if !f.valid() {
        return None;
    }
    let (lane, e) = d
        .lanes
        .iter()
        .enumerate()
        .filter_map(|(l, e)| Some((l, e.as_deref()?)))
        .min_by(|a, b| {
            (f.x(a.0) - pos.x)
                .abs()
                .total_cmp(&(f.x(b.0) - pos.x).abs())
        })?;
    // In display time, as in `candidates`.
    let t = f.ms(pos.y);
    let at = |x: &Packet| d.display(lane, x.t, f.theta);
    let near = |p: &[Packet]| {
        let i = p.partition_point(|x| at(x) < t);
        [i.checked_sub(1), Some(i)]
            .into_iter()
            .flatten()
            .filter_map(|i| p.get(i).copied())
            .collect::<Vec<_>>()
    };
    let best = near(&e.sent)
        .into_iter()
        .chain(near(&e.received))
        .min_by(|a, b| (at(a) - t).abs().total_cmp(&(at(b) - t).abs()))?;
    let t = at(&best);
    let dist = (f.y(t) - pos.y).abs();
    (dist <= CLICK_RADIUS).then_some((dist, lane, best.row, t))
}

/// The other end of the matched or duplicate arrow at event `row` of `lane`:
/// one pass over the arrows, for one click.
fn far_of(d: &Diagram, lane: usize, row: u32) -> Option<EventRef> {
    let other = 1 - lane;
    let mine = d.arrows[lane]
        .iter()
        .find(|a| a.row == row && a.far.is_some())
        .and_then(|a| a.far);
    if let Some(m) = mine {
        return Some(EventRef {
            lane: other,
            row: m.row,
        });
    }
    d.arrows[other]
        .iter()
        .find(|a| a.far.is_some_and(|m| m.row == row))
        .map(|a| EventRef {
            lane: other,
            row: a.row,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use qlog_core::quic::PacketNumberSpace;
    use qlog_core::sequence::{Mark, PacketKey};

    fn key(n: u64) -> Option<PacketKey> {
        Some(PacketKey {
            space: PacketNumberSpace::ApplicationData,
            path_id: None,
            number: n,
        })
    }

    fn p(t: f64, row: u32, n: u64) -> Packet {
        Packet {
            t,
            row,
            key: key(n),
        }
    }

    /// Client: sends #1 at 10 (row 1) and #2 at 20 (row 2, declared lost),
    /// receives #7 at 16 (row 3), ticks at 5 (row 0). Server: receives #1 at
    /// 14 (row 0) and sends #7 at 12 (row 1). θ ≤ 14 − 10 = 4 and
    /// θ ≥ 12 − 16 = −4: the midpoint θ = 0.
    fn diagram() -> Diagram {
        let client = Endpoint {
            start: 0.0,
            end: 20.0,
            sent: vec![p(10.0, 1, 1), p(20.0, 2, 2)],
            received: vec![p(16.0, 3, 7)],
            lost: vec![key(2).unwrap()],
            ticks: vec![Mark { t: 5.0, row: 0 }],
            tick_names: vec![0],
            names: vec!["quic:packet_lost".into()],
            ..Default::default()
        };
        let server = Endpoint {
            start: 0.0,
            end: 14.0,
            sent: vec![p(12.0, 1, 7)],
            received: vec![p(14.0, 0, 1)],
            dropped: vec![Mark { t: 13.0, row: 2 }],
            ..Default::default()
        };
        Diagram::merged(Arc::new(client), Arc::new(server))
    }

    /// 400 × 300 points: lanes at x = 70 and 330, `lo..hi` ms top to bottom.
    fn frame(lo: f64, hi: f64) -> Frame {
        Frame {
            rect: Rect::from_min_size(Pos2::ZERO, vec2(400.0, 300.0)),
            lo,
            hi,
            theta: 0.0,
            row_height: 14.0,
            fg: Color32::WHITE,
        }
    }

    fn label(lane: usize, row: u32) -> Option<String> {
        Some(format!("{lane}:{row}"))
    }

    /// The tick names `names`, turned on.
    fn on(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    fn segments(l: &Layout) -> Vec<(Pos2, Pos2, Pick)> {
        l.hits
            .iter()
            .filter_map(|h| match *h {
                Hit::Segment(a, b, p, _) => Some((a, b, p)),
                Hit::Point(..) => None,
            })
            .collect()
    }

    fn ev(lane: usize, row: u32) -> EventRef {
        EventRef { lane, row }
    }

    #[test]
    fn arrows_run_between_the_lanes_at_their_display_times() {
        let d = diagram();
        assert_eq!(d.alignment.unwrap().theta, 0.0);
        let mut s = ViewState::default();
        let ticks = s.ticks(&d, &on(&["quic:packet_lost"]));
        let l = layout(&d, &frame(0.0, 30.0), ticks, &mut label);
        assert!(!l.dense);
        // 10 points per ms. The unreceived arrow drops 0.15 × 130 = 19.5.
        let c2s = Pick {
            event: ev(0, 1),
            far: Some(ev(1, 0)),
        };
        let lost = Pick {
            event: ev(0, 2),
            far: None,
        };
        let s2c = Pick {
            event: ev(1, 1),
            far: Some(ev(0, 3)),
        };
        assert_eq!(
            segments(&l),
            vec![
                (pos2(70.0, 100.0), pos2(330.0, 140.0), c2s),
                (pos2(70.0, 200.0), pos2(200.0, 219.5), lost),
                (pos2(330.0, 120.0), pos2(70.0, 160.0), s2c),
            ]
        );
        // The tick at 5 ms and the drop at 13 ms are points.
        let points: Vec<_> = l
            .hits
            .iter()
            .filter_map(|h| match *h {
                Hit::Point(q, p, _) => Some((q, p.event)),
                Hit::Segment(..) => None,
            })
            .collect();
        assert_eq!(
            points,
            vec![(pos2(70.0, 50.0), ev(0, 0)), (pos2(330.0, 130.0), ev(1, 2))]
        );
        // All three labels fit: their middles are 20 and 70 points apart.
        let labels: Vec<_> = l.labels.iter().map(|(p, s)| (p.y, s.as_str())).collect();
        assert_eq!(
            labels,
            vec![(120.0, "0:1"), (140.0, "1:1"), (209.75, "0:2")]
        );
        // Axis lines every 5 ms (50 points ≥ 40).
        let axis: Vec<_> = l.axis.iter().map(|(y, s)| (*y, s.as_str())).collect();
        assert_eq!(axis[..3], [(0.0, "0"), (50.0, "5"), (100.0, "10")]);
        assert_eq!(axis.len(), 7);
    }

    #[test]
    fn a_click_picks_the_nearest_arrow_with_both_ends() {
        let d = diagram();
        let mut s = ViewState::default();
        let l = layout(&d, &frame(0.0, 30.0), s.ticks(&d, &on(&[])), &mut label);
        // On the client → server arrow: y = 100 + 40 × 130 / 260 = 120.
        let got = nearest(&l.hits, pos2(200.0, 121.0)).unwrap();
        assert_eq!(got.event, ev(0, 1));
        assert_eq!(got.far, Some(ev(1, 0)));
        // The drop marker.
        assert_eq!(
            nearest(&l.hits, pos2(333.0, 131.0)).unwrap().event,
            ev(1, 2)
        );
        // Nothing within 8 points.
        assert_eq!(nearest(&l.hits, pos2(200.0, 60.0)), None);
    }

    #[test]
    fn labels_that_would_overlap_are_left_out() {
        let d = diagram();
        let mut s = ViewState::default();
        // 1 point per ms: the middles at 12, 14 and 20 + 19.5 / 2 = 29.75.
        let l = layout(&d, &frame(0.0, 300.0), s.ticks(&d, &on(&[])), &mut label);
        let texts: Vec<_> = l.labels.iter().map(|(_, s)| s.as_str()).collect();
        assert_eq!(texts, ["0:1", "0:2"]);
        // A label that cannot be made does not take the slot.
        let mut calls = 0;
        let l = layout(
            &d,
            &frame(0.0, 300.0),
            s.ticks(&d, &on(&[])),
            &mut |lane, row| {
                calls += 1;
                (lane == 1).then(|| format!("{lane}:{row}"))
            },
        );
        let texts: Vec<_> = l.labels.iter().map(|(_, s)| s.as_str()).collect();
        assert_eq!(texts, ["1:1"]);
        assert_eq!(calls, 3);
    }

    #[test]
    fn an_arrow_crossing_the_view_is_found_and_clipped() {
        let d = diagram();
        let mut s = ViewState::default();
        // 12..13 ms: both matched arrows start at or before the top and end
        // after the bottom. The c2s arrow (10 → 14) is half-way across at
        // 12 and three quarters at 13: x = 200 → 265.
        let l = layout(&d, &frame(12.0, 13.0), s.ticks(&d, &on(&[])), &mut label);
        let got = segments(&l);
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!((got[0].0, got[0].1), (pos2(200.0, 0.0), pos2(265.0, 300.0)));
        assert_eq!((got[1].0, got[1].1), (pos2(330.0, 0.0), pos2(265.0, 300.0)));
        // Neither end is inside, so neither has a head: two plain segments
        // and nothing else besides lanes, grid, ticks and markers.
        let polygons = l
            .shapes
            .iter()
            .filter(|s| matches!(s, Shape::Path(p) if p.closed))
            .count();
        assert_eq!(polygons, 0);
    }

    #[test]
    fn crowded_lanes_switch_to_density_bars() {
        // One-sided: 1000 sends 0.01 ms apart; 300 points high.
        let e = Endpoint {
            start: 0.0,
            end: 10.0,
            sent: (0..1000)
                .map(|i| p(f64::from(i) * 0.01, i, u64::from(i)))
                .collect(),
            ..Default::default()
        };
        let d = Diagram::one_sided(Arc::new(e), qlog_core::sequence::Side::Client);
        let mut s = ViewState::default();
        let ticks = s.ticks(&d, &on(&[])).clone();
        let l = layout(&d, &frame(0.0, 10.0), &ticks, &mut label);
        assert!(l.dense);
        assert!(l.labels.is_empty() && l.hits.is_empty());
        // 150 buckets of 2 points, 6 or 7 sends each, as bars.
        let bars = l
            .shapes
            .iter()
            .filter(|s| matches!(s, Shape::Rect(_)))
            .count();
        assert_eq!(bars, 150);
        // A click picks the nearest send: 5 ms is y = 150.
        let got = dense_pick(&d, &frame(0.0, 10.0), pos2(80.0, 150.0)).unwrap();
        assert_eq!(got.event, ev(0, 500));
        assert_eq!(got.far, None);
        // 51 sends in 5..5.5 ms: arrows again. Each drops
        // 19.5 × 0.5 / 300 = 0.0325 ms, so the sends at 4.97, 4.98 and 4.99
        // reach into the view too.
        let l = layout(&d, &frame(5.0, 5.5), &ticks, &mut label);
        assert!(!l.dense);
        assert_eq!(segments(&l).len(), 54);
    }

    #[test]
    fn a_dense_pick_finds_the_other_end() {
        let d = diagram();
        // The client's receive of #7 at 16 ms, y = 160 in 0..30.
        let got = dense_pick(&d, &frame(0.0, 30.0), pos2(75.0, 161.0)).unwrap();
        assert_eq!(got.event, ev(0, 3));
        assert_eq!(got.far, Some(ev(1, 1)));
        // The server's send of #7.
        let got = dense_pick(&d, &frame(0.0, 30.0), pos2(320.0, 119.0)).unwrap();
        assert_eq!(got.event, ev(1, 1));
        assert_eq!(got.far, Some(ev(0, 3)));
    }

    #[test]
    fn a_burst_of_packets_does_not_use_up_the_label_budget() {
        // One-sided: 100 sends in the first ms, one at 250 ms. 300 points
        // high, 1 point per ms, rows of 14: the budget is 2 × 21 + 2 = 44
        // label attempts, and 101 packets do not need density bars.
        let mut sent: Vec<Packet> = (0..100)
            .map(|i| p(f64::from(i) * 0.01, i, u64::from(i)))
            .collect();
        sent.push(p(250.0, 100, 100));
        let e = Endpoint {
            start: 0.0,
            end: 250.0,
            sent,
            ..Default::default()
        };
        let d = Diagram::one_sided(Arc::new(e), qlog_core::sequence::Side::Client);
        let mut s = ViewState::default();
        let ticks = s.ticks(&d, &on(&[])).clone();
        let mut calls = 0;
        let l = layout(&d, &frame(0.0, 300.0), &ticks, &mut |lane, row| {
            calls += 1;
            label(lane, row)
        });
        assert!(!l.dense);
        // The burst gets one label; the lone send at the bottom gets its own.
        let texts: Vec<_> = l.labels.iter().map(|(_, s)| s.as_str()).collect();
        assert_eq!(texts, ["0:0", "0:100"]);
        assert_eq!(calls, 2);
    }

    #[test]
    fn ticks_start_off_show_the_names_turned_on_and_are_thinned_per_point_row() {
        let d = diagram();
        let mut s = ViewState::default();
        let none = [Vec::<u32>::new(), vec![]];
        assert_eq!(s.ticks(&d, &on(&[])), &none);
        // A name this diagram does not have draws nothing.
        let names = on(&["quic:packet_lost", "quic:other"]);
        assert_eq!(s.ticks(&d, &names), &[vec![0], vec![]]);
        assert_eq!(s.ticks(&d, &on(&["quic:other"])), &none);
        // With no tick on, the ✕ of the packet declared lost is still red.
        let l = layout(&d, &frame(0.0, 30.0), s.ticks(&d, &on(&[])), &mut label);
        let red =
            |s: &Shape| matches!(s, Shape::LineSegment { stroke, .. } if stroke.color == LOST);
        assert_eq!(l.shapes.iter().filter(|s| red(s)).count(), 3);
        let ts: Vec<f64> = (0..10_000).map(|i| f64::from(i) * 0.001).collect();
        let kept = thinned(&ts, |x| *x, 0.0, 10.0, 300);
        assert_eq!(kept.len(), 300);
        assert!(kept.windows(2).all(|w| w[1] - w[0] > 0.03));
        assert!(thinned(&ts, |x| *x, 20.0, 30.0, 300).is_empty());
    }

    #[test]
    fn nice_steps_are_1_2_or_5_times_a_power_of_ten() {
        assert_eq!(nice_step(0.37), 0.5);
        assert_eq!(nice_step(3.0), 5.0);
        assert_eq!(nice_step(10.0), 10.0);
        assert_eq!(nice_step(11.0), 20.0);
        assert_eq!(nice_step(f64::NAN), 1.0);
    }

    #[test]
    fn a_frame_without_a_range_lays_out_nothing() {
        let d = diagram();
        let mut s = ViewState::default();
        let ticks = s.ticks(&d, &on(&[])).clone();
        for (lo, hi) in [(5.0, 5.0), (f64::NAN, 1.0), (0.0, f64::INFINITY)] {
            let l = layout(&d, &frame(lo, hi), &ticks, &mut label);
            assert!(l.shapes.is_empty() && l.hits.is_empty(), "{lo} {hi}");
        }
    }

    #[test]
    fn a_lane_whose_clock_shift_overflows_is_still_drawn() {
        // The client's first event is at −1e308 and it receives #1 at 0; the
        // server sends #1 and 199 more at −1e308 and drops a packet there.
        // θ = −1e308 (one direction, its bound), so every event shows at
        // 1e308, but 0 − θ − origin overflows.
        let client = Endpoint {
            start: -1e308,
            end: 0.0,
            received: vec![p(0.0, 1, 1)],
            ..Default::default()
        };
        let server = Endpoint {
            start: -1e308,
            end: -1e308,
            sent: (1..=200).map(|n| p(-1e308, n as u32, n)).collect(),
            dropped: vec![Mark { t: -1e308, row: 0 }],
            ..Default::default()
        };
        let d = Diagram::merged(Arc::new(client), Arc::new(server));
        let theta = d.alignment.map(|a| a.theta);
        assert_eq!(theta, Some(-1e308));
        assert_eq!(d.display(1, -1e308, -1e308), 1e308);
        // 301 points tall: the last 2-point bucket ends past the bottom, and
        // the range ends at f64::MAX.
        let f = Frame {
            rect: Rect::from_min_size(Pos2::ZERO, vec2(400.0, 301.0)),
            theta: -1e308,
            ..frame(0.0, f64::MAX)
        };
        let l = layout(&d, &f, &[vec![], vec![]], &mut label);
        assert!(l.dense, "200 packets in 301 points");
        let y = f.y(1e308);
        let dropped = l.hits.iter().any(
            |h| matches!(h, Hit::Point(q, k, _) if k.event == ev(1, 0) && (q.y - y).abs() < 1.0),
        );
        assert!(dropped, "the drop marker is drawn at 1e308");
        let picked = dense_pick(&d, &f, pos2(f.x(1), y)).map(|k| k.event.lane);
        assert_eq!(picked, Some(1));
        // Not dense: the matched arrow is drawn from the server lane.
        let f = Frame {
            rect: Rect::from_min_size(Pos2::ZERO, vec2(400.0, 3000.0)),
            ..f
        };
        let l = layout(&d, &f, &[vec![], vec![]], &mut label);
        assert!(!l.dense);
        assert!(segments(&l).iter().any(|s| s.2.far == Some(ev(0, 1))));
    }

    #[test]
    fn an_arrow_near_the_largest_time_keeps_its_far_end() {
        // A send at 1.79e308 drops past f64::MAX, and a receive at −1.79e308
        // starts before −f64::MAX: their far ends stop at the limit.
        for (t, sent, lo, hi) in [
            (1.79e308, true, 0.0, f64::MAX),
            (-1.79e308, false, -f64::MAX, 0.0),
        ] {
            let e = Endpoint {
                start: 0.0,
                end: 0.0,
                sent: if sent { vec![p(t, 0, 0)] } else { vec![] },
                received: if sent { vec![] } else { vec![p(t, 0, 0)] },
                ..Default::default()
            };
            let d = Diagram::one_sided(Arc::new(e), qlog_core::sequence::Side::Client);
            let l = layout(&d, &frame(lo, hi), &[vec![], vec![]], &mut label);
            assert_eq!(segments(&l).len(), 1, "{t:e}");
        }
    }

    #[test]
    fn a_view_too_short_for_its_range_stacks_no_axis_labels() {
        let d = diagram();
        // 0.5 points tall with the widest range: a point is more than
        // f64::MAX ms, so the frame is not drawn.
        let f = Frame {
            rect: Rect::from_min_size(Pos2::ZERO, vec2(400.0, 0.5)),
            ..frame(0.0, f64::MAX)
        };
        let l = layout(&d, &f, &[vec![], vec![]], &mut label);
        assert_eq!(l.axis.len(), 0, "0.5 points tall");
        assert!(l.shapes.is_empty() && !f.valid());
        // 39 points tall: a point is finite, but 40 points of it are not, so
        // there is no axis step.
        let f = Frame {
            rect: Rect::from_min_size(Pos2::ZERO, vec2(400.0, 39.0)),
            ..frame(0.0, f64::MAX)
        };
        let l = layout(&d, &f, &[vec![], vec![]], &mut label);
        assert_eq!(l.axis.len(), 0, "39 points tall");
        assert!(f.valid() && !l.shapes.is_empty());
        // 50 points tall: 40 points are finite, but the next nice step up
        // from them is not, so there is no axis either.
        let f = Frame {
            rect: Rect::from_min_size(Pos2::ZERO, vec2(400.0, 50.0)),
            ..frame(0.0, f64::MAX)
        };
        let l = layout(&d, &f, &[vec![], vec![]], &mut label);
        assert!(l.axis.is_empty(), "{:?}", l.axis);
        assert!(f.valid() && !l.shapes.is_empty());
    }

    #[test]
    fn an_arrow_between_far_apart_ends_stays_finite() {
        // The two display times differ by more than f64::MAX, so their
        // difference is infinite; the arrow still crosses the view.
        let client = Endpoint {
            start: 0.0,
            end: 0.5e308,
            sent: vec![p(0.5e308, 0, 1)],
            ..Default::default()
        };
        let server = Endpoint {
            start: -1.5e308,
            end: -1.5e308,
            received: vec![p(-1.5e308, 0, 1)],
            ..Default::default()
        };
        let d = Diagram::merged(Arc::new(client), Arc::new(server));
        let f = frame(0.4e308, 0.6e308);
        let l = layout(&d, &f, &[vec![], vec![]], &mut label);
        let got = segments(&l);
        assert_eq!(got.len(), 1, "{got:?}");
        let (a, b, _) = got[0];
        assert_eq!(a, pos2(f.x(0), f.y(d.display(0, 0.5e308, f.theta))));
        assert_eq!(b.y, f.rect.top());
        for h in &l.hits {
            let ok = match *h {
                Hit::Segment(a, b, ..) => a.is_finite() && b.is_finite(),
                Hit::Point(q, ..) => q.is_finite(),
            };
            assert!(ok, "{h:?}");
        }
        assert!(l.labels.iter().all(|(p, _)| p.is_finite()));
    }

    #[test]
    fn a_narrow_view_keeps_the_client_on_the_left() {
        let d = diagram();
        for w in [100.0, 2.0] {
            let f = Frame {
                rect: Rect::from_min_size(Pos2::ZERO, vec2(w, 300.0)),
                ..frame(0.0, 30.0)
            };
            assert!(f.x(0) < f.x(1), "{w}: {} {}", f.x(0), f.x(1));
            let l = layout(&d, &f, &[vec![], vec![]], &mut label);
            assert!(!l.hits.is_empty(), "{w}");
        }
        // No width, nothing to draw.
        let f = Frame {
            rect: Rect::from_min_size(Pos2::ZERO, vec2(0.0, 300.0)),
            ..frame(0.0, 30.0)
        };
        assert!(
            layout(&d, &f, &[vec![], vec![]], &mut label)
                .shapes
                .is_empty()
        );
    }
}
