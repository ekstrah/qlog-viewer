//! The sequence diagram (spec §6.4): the client lane on the left, the server
//! lane on the right and time running down, painted on the view's own layer so
//! that export can read it back (spec §7, §8).
//!
//! Every frame costs at most:
//! - two binary searches per lane to find the candidate arrows, then at most
//!   [`MAX_ARROWS`] arrows drawn; past that, or when a lane has more than one
//!   packet per [`MIN_SPACING`] points, density bars instead, which cost
//!   O(H log(n/H)) for a view H points high;
//! - O(H log(n/H)) for ticks and markers, at most one of each per
//!   [`MIN_SPACING`] points;
//! - at most 2·H / row height label parses;
//! - with the pointer over the view, one pass over what was drawn to find
//!   the item under it, and at most two reads of events for the readout.
//!
//! On the development Mac, in release, a lane of 10M packets and 10M ticks
//! takes about 4 ms for two hovered frames (`a_frame_of_10m_packets_stays_within_budget`);
//! a merged pair, each lane with 5M sends, 5M receives and 10M ticks, about 8 ms for the zoomed-out frame and 0.1 ms zoomed in
//! (`a_frame_of_a_merged_10m_pair_stays_within_budget`).

use std::collections::BTreeSet;
use std::sync::{Arc, Weak};

use egui::{
    Align2, Color32, Id, LayerId, Order, PointerButton, Pos2, Rangef, Rect, Response, Sense, Shape,
    Stroke, TextStyle, UiBuilder, Vec2, pos2, vec2,
};
use qlog_core::sequence::{Arrow, ArrowKind, Diagram, Endpoint, Mark, Packet};

use crate::congestion_view::{WHEEL_ZOOM_SPEED, X_MARGIN, claim, clamp_range, trimmed, zoom_range};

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
        // At half scale, so that no difference overflows. Two times an ulp
        // apart can have no difference left: that is a point too.
        let (h0, d) = (t0 / 2.0, t1 / 2.0 - t0 / 2.0);
        let (s0, s1) = if t0 == t1 || d == 0.0 {
            if t0 < self.lo || t0 > self.hi {
                return None;
            }
            (0.0, 1.0)
        } else {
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
    /// A density bar on `lane`: its display times, and the packets sent and
    /// received in it. Bars are not hits: [`hovered`] finds them.
    Bar {
        lane: usize,
        from: f64,
        to: f64,
        sent: usize,
        received: usize,
    },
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
    /// Density bars instead of arrows: picks go through [`dense_hit`].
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

/// The first index at or after `from` where `before` is false, for `before`
/// true then false over `items` (as `partition_point`). Gallops from `from`
/// (steps 1, 2, 4, …) and then binary-searches the last step, so a run of
/// increasing thresholds stays near the previous answer: O(log d) for a
/// distance d, not O(log n).
pub(crate) fn gallop<T>(items: &[T], from: usize, before: impl Fn(&T) -> bool) -> usize {
    let n = items.len();
    let (mut lo, mut hi, mut step) = (from.min(n), from.min(n), 1usize);
    while hi < n && before(&items[hi]) {
        lo = hi + 1;
        hi = lo.saturating_add(step).min(n);
        step = step.saturating_mul(2);
    }
    lo + items[lo..hi].partition_point(before)
}

/// The items with `t` in `from..to`, split into `rows` equal rows: the first
/// item of each row that has one. One galloping search per row, from the
/// previous one (spec §7).
pub fn thinned<T>(items: &[T], t: impl Fn(&T) -> f64, from: f64, to: f64, rows: usize) -> Vec<&T> {
    let mut out = Vec::new();
    let step = (to - from) / rows.max(1) as f64;
    let mut next = 0;
    for r in 0..rows.max(1) {
        if next == items.len() {
            break;
        }
        let (lo, hi) = (from + step * r as f64, from + step * (r + 1) as f64);
        let i = gallop(items, next, |x| t(x) < lo);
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

/// The arrows of `lane` that may cross the frame: those not entirely left
/// or right of it, going by their anchor, their far end (through the
/// running extremes of [`Diagram::far_max`] and [`Diagram::far_min`], which
/// are bounded locally, not by the lane's widest delay) and a one-sided
/// drop. Two binary searches, no allocation.
fn candidates<'a>(d: &'a Diagram, f: &Frame, lane: usize) -> &'a [Arrow] {
    let arrows = &d.arrows[lane];
    // Everything is compared in display time, which is monotonic in a lane's
    // own time. Going back to lane time would subtract the lane's origin and
    // θ, which can overflow when every display time is finite.
    let at = |t: f64| d.display(lane, t, f.theta);
    let far_at = |t: f64| d.display(1 - lane, t, f.theta);
    // An unsent arrow drops twice as far as a one-sided one.
    let pad = 2.0 * f64::from(f.drop()) * f.ms_per_point();
    // The first arrow that is not left of the view with all those before it.
    let a = first_false(arrows.len(), |i| {
        at(arrows[i].t) < f.lo - pad && d.far_max[lane].get(i).is_none_or(|&m| far_at(m) < f.lo)
    });
    // The first arrow that is right of the view with all those after it.
    let b = first_false(arrows.len(), |i| {
        at(arrows[i].t) <= f.hi + pad || d.far_min[lane].get(i).is_some_and(|&m| far_at(m) <= f.hi)
    });
    &arrows[a..b.max(a)]
}

/// The first `i` in `0..n` for which `pred` is false, or `n`: `pred` must
/// be true up to there and false from there.
fn first_false(n: usize, pred: impl Fn(usize) -> bool) -> usize {
    let (mut lo, mut hi) = (0, n);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if pred(mid) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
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
        let mut at = 0;
        (0..=rows)
            .map(|r| {
                let t = edge(f, r);
                at = gallop(p, at, |x| d.display(lane, x.t, f.theta) < t);
                at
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
#[cfg(test)]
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
#[cfg(test)]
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

/// What the pointer at `pos` is over, for the hover readout:
/// the nearest thing within [`CLICK_RADIUS`], found as a click finds it,
/// except that with density bars a packet stands for its
/// bar. It never looks for a packet's far end, so a hovered frame makes no
/// pass over the arrows.
pub fn hovered(d: &Diagram, f: &Frame, lay: &Layout, pos: Pos2) -> Option<Item> {
    let drawn = nearest_hit(&lay.hits, pos).map(|(dist, _, item)| (dist, item));
    // A packet just outside the view has no bar shown to read out.
    let bar = lay
        .dense
        .then(|| dense_packet(d, f, pos))
        .flatten()
        .filter(|&(.., t)| f.lo <= t && t < f.hi)
        .map(|(dist, lane, _, t)| (dist, bar_at(d, f, lane, t)));
    [drawn, bar]
        .into_iter()
        .flatten()
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, item)| item)
}

/// The density bar of `lane` that holds display time `t`, counted as
/// [`bars`] counts it: from [`edge`] `r` to `r + 1`.
fn bar_at(d: &Diagram, f: &Frame, lane: usize, t: f64) -> Item {
    let rows = (f.rect.height() / BUCKET).ceil() as usize;
    let r = (1..rows).take_while(|&r| edge(f, r) <= t).count();
    let (from, to) = (edge(f, r), edge(f, r + 1));
    let at = |x: &Packet| d.display(lane, x.t, f.theta);
    let count = |p: &[Packet]| {
        let a = p.partition_point(|x| at(x) < from);
        p.partition_point(|x| at(x) < to).saturating_sub(a)
    };
    let (sent, received) = d.lanes[lane]
        .as_deref()
        .map_or((0, 0), |e| (count(&e.sent), count(&e.received)));
    Item::Bar {
        lane,
        from,
        to,
        sent,
        received,
    }
}

/// What the view reads from an event, and only for the labels it draws and
/// the item the pointer is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Read {
    /// A packet's label ([`qlog_core::sequence::label`]).
    Label,
    /// The `trigger` of a `packet_dropped` or `packet_buffered`
    /// ([`qlog_core::sequence::trigger`]).
    Trigger,
    /// The event's `path_id` (multipath-00 §6).
    PathId,
}

/// The lanes' names.
const SIDES: [&str; 2] = ["client", "server"];

/// The hover readout of `item`. Times are display times, θ
/// applied, in ms with three decimals, as the congestion view writes time
/// (spec §6.3). `read` is called for this item only: at most twice.
pub fn readout(
    d: &Diagram,
    f: &Frame,
    item: &Item,
    read: &mut dyn FnMut(usize, u32, Read) -> Option<String>,
) -> String {
    let ms = |t: f64| format!("{t:.3} ms");
    let mut out: Vec<String> = Vec::new();
    match *item {
        Item::Arrow(lane, a) => {
            let from = if a.leaves() { lane } else { 1 - lane };
            out.push(format!("{} → {}", SIDES[from], SIDES[1 - from]));
            out.extend(read(lane, a.row, Read::Label));
            out.extend(read(lane, a.row, Read::PathId).map(|p| format!("path_id {p}")));
            let t = d.display(lane, a.t, f.theta);
            match (a.kind, a.far) {
                (ArrowKind::Matched | ArrowKind::Duplicate, Some(m)) => {
                    let r = d.display(1 - lane, m.t, f.theta);
                    out.push(format!("sent {}", ms(t)));
                    out.push(format!("received {}", ms(r)));
                    out.push(format!("one-way delay {}", ms(r - t)));
                    if a.kind == ArrowKind::Duplicate {
                        out.push("duplicate receive".into());
                    }
                }
                (ArrowKind::Unreceived { lost }, _) => {
                    out.push(format!("sent {}", ms(t)));
                    out.push(
                        if lost {
                            "never received (lost)"
                        } else {
                            "never received"
                        }
                        .into(),
                    );
                }
                (ArrowKind::Unsent, _) => {
                    out.push(format!("received {}", ms(t)));
                    out.push("no send logged".into());
                }
                _ => {
                    // The far end is not known: one-sided mode, or a packet
                    // with no key to match on.
                    let what = if a.leaves() { "sent" } else { "received" };
                    out.push(format!("{what} {}", ms(t)));
                    out.push(
                        if d.is_merged() {
                            "not matched: no packet number"
                        } else {
                            "other side not shown"
                        }
                        .into(),
                    );
                }
            }
        }
        Item::Tick(lane, i) => {
            if let Some(e) = d.lanes[lane].as_deref()
                && let Some(m) = e.ticks.get(i as usize)
            {
                let name = e
                    .tick_names
                    .get(i as usize)
                    .and_then(|&n| e.names.get(usize::from(n)));
                out.push(name.map_or("?", String::as_str).to_owned());
                let t = d.display(lane, m.t, f.theta);
                out.push(format!("{} lane, {}", SIDES[lane], ms(t)));
            }
        }
        Item::Dropped(lane, m) | Item::Buffered(lane, m) => {
            let name = if matches!(item, Item::Dropped(..)) {
                "quic:packet_dropped"
            } else {
                "quic:packet_buffered"
            };
            out.push(name.into());
            let t = d.display(lane, m.t, f.theta);
            out.push(format!("{} lane, {}", SIDES[lane], ms(t)));
            out.extend(read(lane, m.row, Read::Trigger).map(|t| format!("trigger {t}")));
        }
        Item::Bar {
            lane,
            from,
            to,
            sent,
            received,
        } => {
            out.push(format!("{} lane, {:.3} – {}", SIDES[lane], from, ms(to)));
            out.push(format!("{sent} sent, {received} received"));
        }
    }
    out.join("\n")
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

/// The height of the lane titles above the time area, in points.
const HEADER: f32 = 24.0;

/// The narrowest time range the view zooms to, in ms. Far from 0,
/// [`zoom_range`] makes it 1e-12 of the time at the middle instead, as in
/// the congestion view.
const MIN_WIDTH: f64 = 1e-6;

/// The layer the view paints on (spec §7). Export reads it back (spec §8).
pub fn layer() -> LayerId {
    LayerId::new(Order::Background, Id::unique("qlog-viewer sequence view"))
}

/// θ as drawn: the chosen θ plus the manual offset; 0 in one-sided mode.
pub fn theta(d: &Diagram, state: &ViewState) -> f64 {
    d.alignment.map_or(0.0, |a| a.theta + state.manual_ms)
}

/// The range a diagram opens on: from its earliest lane start to its latest
/// lane end plus 2% (as the congestion view). Both ends and the width are
/// finite: a display time past [`f64::MAX`] stops there, a span wider than
/// [`f64::MAX`] is cut to ±[`f64::MAX`] / 2, and the margin is left out when
/// it would make the width overflow.
pub fn opening(d: &Diagram, theta: f64) -> (f64, f64) {
    let (lo, hi) = d.span(theta);
    let (mut lo, mut hi) = (lo.max(-f64::MAX), hi.min(f64::MAX));
    if !(hi - lo).is_finite() {
        (lo, hi) = (lo.max(-f64::MAX / 2.0), hi.min(f64::MAX / 2.0));
    }
    let w = hi - lo;
    let end = (hi + w * X_MARGIN).min(f64::MAX);
    if w <= 0.0 {
        // The span always holds 0, so an empty one is (0, 0).
        (lo, lo + 1.0)
    } else if (end - lo).is_finite() {
        (lo, end)
    } else {
        (lo, hi)
    }
}

/// Identifies a diagram by its lanes and arrows. The view range is kept per
/// diagram, so a new diagram opens at its opening range, while a manual
/// offset keeps the zoom.
fn data_key(d: &Diagram) -> Id {
    // The address alone can be reused by another diagram once this one is
    // dropped: the lane's span tells them apart too.
    let lanes = d.lanes.each_ref().map(|l| {
        l.as_ref().map_or((0, 0, 0), |e| {
            (Arc::as_ptr(e) as usize, e.start.to_bits(), e.end.to_bits())
        })
    });
    Id::unique((
        "qlog-viewer sequence range",
        lanes,
        d.arrows.each_ref().map(Vec::len),
        d.is_merged(),
    ))
}

/// The time range shown for `d`, once the view has been drawn.
#[cfg(test)]
pub fn range(ctx: &egui::Context, d: &Diagram) -> Option<(f64, f64)> {
    ctx.data(|m| m.get_temp(data_key(d)))
}

/// Draws the diagram in the space left in `ui`, on [`layer`], with the lane
/// titles `titles` (`[client, server]`) and the ticks of the names in `on`.
/// The hover readout shows only when `hover` is true: the app turns it off
/// while an export is pending, so a PNG screenshot never has it. `read`
/// reads an event (see [`Read`]). Returns the rect the view covers, what a
/// click picked, and the hover readout shown, if any.
pub fn show(
    ui: &mut egui::Ui,
    d: &Diagram,
    state: &mut ViewState,
    on: &BTreeSet<String>,
    titles: [&str; 2],
    hover: bool,
    read: &mut dyn FnMut(usize, u32, Read) -> Option<String>,
) -> (Rect, Option<Pick>, Option<String>) {
    let rect = ui.available_rect_before_wrap();
    let layer = layer();
    claim(ui.ctx(), layer, rect);
    let (picked, shown) = ui
        .scope_builder(UiBuilder::new().layer_id(layer).max_rect(rect), |ui| {
            let painter = ui.painter_at(rect);
            painter.rect_filled(rect, 0.0, ui.visuals().panel_fill);
            // Under the lane titles; empty, never inverted, when the view is
            // shorter than them.
            let top = (rect.top() + HEADER).min(rect.bottom());
            let area = Rect::from_min_max(pos2(rect.left(), top), rect.max);
            let theta = theta(d, state);
            let open = opening(d, theta);
            let id = data_key(d);
            let resp = ui.interact(area, id, Sense::click_and_drag());
            let range = ui.ctx().data(|m| m.get_temp(id)).unwrap_or(open);
            let range = navigate(ui, &resp, (area, Axis::Y), range, (open, MIN_WIDTH));
            ui.ctx().data_mut(|m| m.insert_temp(id, range));
            let small = TextStyle::Small.resolve(ui.style());
            let body = TextStyle::Body.resolve(ui.style());
            let fg = ui.visuals().text_color();
            let f = Frame {
                rect: area,
                lo: range.0,
                hi: range.1,
                theta,
                row_height: small.size + 4.0,
                fg,
            };
            let mut label = |lane, row| read(lane, row, Read::Label);
            let mut lay = layout(d, &f, state.ticks(d, on), &mut label);
            painter.extend(std::mem::take(&mut lay.shapes));
            for (at, text) in &lay.labels {
                let at = *at - vec2(0.0, 2.0);
                painter.text(at, Align2::CENTER_BOTTOM, text, small.clone(), fg);
            }
            for (y, text) in &lay.axis {
                let at = pos2(f.x(0) - 8.0, *y);
                painter.text(at, Align2::RIGHT_CENTER, text, small.clone(), fg);
            }
            let mid = rect.top() + HEADER / 2.0;
            let at = pos2(rect.left() + 4.0, mid);
            painter.text(at, Align2::LEFT_CENTER, "time (ms)", small.clone(), fg);
            for (lane, align) in [(0, Align2::LEFT_CENTER), (1, Align2::RIGHT_CENTER)] {
                if d.lanes[lane].is_some() {
                    painter.text(pos2(f.x(lane), mid), align, titles[lane], body.clone(), fg);
                }
            }
            if !d.is_merged() {
                let at = pos2(rect.center().x, mid);
                painter.text(at, Align2::CENTER_CENTER, "one-sided", body, fg);
            }
            if let Some(r) = zoom_band(ui, &resp, area, Axis::Y) {
                painter.rect_filled(r, 0.0, ui.visuals().selection.bg_fill.gamma_multiply(0.3));
            }
            // The second click of a double-click resets the view instead.
            let at = (resp.clicked() && !resp.double_clicked())
                .then(|| resp.interact_pointer_pos())
                .flatten();
            // The nearest of the arrows, ticks and markers drawn and, with
            // density bars, of the packets in them.
            let picked = at.and_then(|p| {
                let drawn = nearest_hit(&lay.hits, p).map(|(dist, pick, _)| (dist, pick));
                let packet = lay.dense.then(|| dense_hit(d, &f, p)).flatten();
                [drawn, packet]
                    .into_iter()
                    .flatten()
                    .min_by(|a, b| a.0.total_cmp(&b.0))
                    .map(|(_, pick)| pick)
            });
            // The hover readout: one hit test, and reads for
            // the hovered item only, while the pointer is over the view, no
            // drag is under way and no export is pending. It is a tooltip,
            // on its own layer, so SVG export leaves it out.
            let shown = resp
                .hover_pos()
                .filter(|_| hover && !resp.dragged() && !resp.drag_stopped())
                .and_then(|p| hovered(d, &f, &lay, p))
                .map(|item| readout(d, &f, &item, read));
            if let Some(text) = &shown {
                resp.clone().on_hover_text_at_pointer(text.as_str());
            }
            (picked, shown)
        })
        .inner;
    (rect, picked, shown)
}

/// The axis a view zooms and moves along: time runs down the sequence
/// diagram, and bytes run across the Streams and Packets views.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Axis {
    X,
    Y,
}

impl Axis {
    /// The part of `v` along the axis.
    fn of(self, v: Vec2) -> f32 {
        match self {
            Axis::X => v.x,
            Axis::Y => v.y,
        }
    }

    /// The extent of `r` along the axis.
    fn span(self, r: Rect) -> Rangef {
        match self {
            Axis::X => r.x_range(),
            Axis::Y => r.y_range(),
        }
    }

    /// The part of `r` from `a` to `b` along the axis, across all of it.
    fn band(self, r: Rect, a: f32, b: f32) -> Rect {
        let along = Rangef::new(a.min(b), a.max(b));
        match self {
            Axis::X => Rect::from_x_y_ranges(along, r.y_range()),
            Axis::Y => Rect::from_x_y_ranges(r.x_range(), along),
        }
    }
}

/// The box-zoom band of a drag under way on `resp`: from where it started to
/// the pointer, inside `area`, across it.
pub(crate) fn zoom_band(ui: &egui::Ui, resp: &Response, area: Rect, axis: Axis) -> Option<Rect> {
    let start = ui.ctx().data(|m| m.get_temp::<f32>(resp.id.with("box")))?;
    let p = ui.input(|i| i.pointer.latest_pos())?;
    if !resp.dragged_by(PointerButton::Primary) {
        return None;
    }
    let span = axis.span(area);
    Some(axis.band(area, span.clamp(start), span.clamp(axis.of(p.to_vec2()))))
}

/// Navigation, as the congestion view (spec §6.3) but along one `axis` of
/// `area`: left-drag zooms to the dragged band, Shift+left-drag moves the
/// view, the wheel, Ctrl/Cmd+wheel and pinch zoom around the pointer, a
/// double-click goes back to the opening view `open`, and the range stays
/// inside it, no narrower than `floor` (see [`zoom_range`]).
pub(crate) fn navigate(
    ui: &egui::Ui,
    resp: &Response,
    (area, axis): (Rect, Axis),
    (mut lo, mut hi): (f64, f64),
    (open, floor): ((f64, f64), f64),
) -> (f64, f64) {
    let band = resp.id.with("box");
    let span = axis.span(area);
    if span.span() <= 0.0 {
        // Nothing to zoom or move in, and no band to keep.
        ui.ctx().data_mut(|m| m.remove::<f32>(band));
        return clamp_range(lo, hi, open.0, open.1);
    }
    if resp.double_clicked() {
        return open;
    }
    let per_point = (hi - lo) / f64::from(span.span());
    let (lo0, start) = (lo, span.min);
    let at = move |v: f32| lo0 + f64::from(v - start) * per_point;
    let along = |p: Pos2| axis.of(p.to_vec2());
    let shift = ui.input(|i| i.modifiers.shift);
    let mut changed = false;
    if resp.drag_started_by(PointerButton::Primary)
        && !shift
        && let Some(p) = ui.input(|i| i.pointer.press_origin())
    {
        ui.ctx().data_mut(|m| m.insert_temp(band, along(p)));
    }
    if resp.drag_stopped_by(PointerButton::Primary) {
        let v0 = ui.ctx().data_mut(|m| m.remove_temp::<f32>(band));
        // The view may have moved or shrunk since the drag started.
        let v0 = v0.map(|v0| span.clamp(v0));
        let v = ui
            .input(|i| i.pointer.latest_pos())
            .map(|p| span.clamp(along(p)));
        // Shift pressed by the frame the button comes up cancels it too.
        if !shift
            && let (Some(v0), Some(v)) = (v0, v)
            && (v - v0).abs() >= 4.0
        {
            (lo, hi) = (at(v0.min(v)), at(v0.max(v)));
            changed = true;
        }
    } else if !resp.dragged_by(PointerButton::Primary) {
        // A drag that ended where the view could not see it (another tab,
        // focus lost) leaves no band behind.
        ui.ctx().data_mut(|m| m.remove::<f32>(band));
    } else if shift {
        // Shift pressed during a box zoom turns it into a move.
        ui.ctx().data_mut(|m| m.remove::<f32>(band));
        let d = f64::from(axis.of(resp.drag_delta())) * per_point;
        (lo, hi) = (lo - d, hi - d);
        changed = true;
    }
    // Ctrl/Cmd+wheel is in `zoom_delta`, not in `smooth_scroll_delta`.
    let (scroll, zoom) = ui.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta()));
    let f = (f64::from(scroll) * WHEEL_ZOOM_SPEED).exp() * f64::from(zoom);
    if let (true, Some(p)) = (f != 1.0, resp.hover_pos()) {
        let c = at(along(p));
        (lo, hi) = (c - (c - lo) / f, c + (hi - c) / f);
        changed = true;
    }
    if changed {
        ui.ctx().request_repaint();
    }
    // No narrower than the floor, inside the opening view, so that a deep
    // zoom never ends on one value.
    zoom_range(lo, hi, open.0, open.1, floor)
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

    /// More than [`MAX_ARROWS`] arrows crossing the view make density bars,
    /// even with no packet inside the view.
    #[test]
    fn too_many_candidate_arrows_switch_to_density_bars() {
        let n = MAX_ARROWS as u64 + 1;
        let client = Endpoint {
            start: 0.0,
            end: 100.0,
            sent: (0..n).map(|i| p(i as f64 * 1e-4, i as u32, i)).collect(),
            ..Default::default()
        };
        let server = Endpoint {
            start: 0.0,
            end: 100.0,
            received: (0..n)
                .map(|i| p(90.0 + i as f64 * 1e-4, i as u32, i))
                .collect(),
            ..Default::default()
        };
        let d = Diagram::merged(Arc::new(client), Arc::new(server));
        let mut s = ViewState::default();
        let l = layout(&d, &frame(40.0, 60.0), s.ticks(&d, &on(&[])), &mut label);
        assert!(l.dense);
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

    /// 25,000 matched client sends 0.1 ms apart with 1 ms delay, and a last
    /// send at 2,600 ms that the server receives at 12,600 ms. (An outlier
    /// first in the trace would cross every later view: it is a candidate
    /// there, and a lane's candidates are one contiguous run.)
    fn outlier_diagram() -> Diagram {
        let mut sent = Vec::new();
        let mut got = Vec::new();
        for i in 1..=25_000u32 {
            let t = f64::from(i) * 0.1;
            sent.push(p(t, i, u64::from(i)));
            got.push(p(t + 1.0, i, u64::from(i)));
        }
        sent.push(p(2_600.0, 0, 0));
        got.push(p(12_600.0, 0, 0));
        let client = Endpoint {
            start: 0.0,
            end: 2_600.0,
            sent,
            ..Default::default()
        };
        let server = Endpoint {
            start: 0.0,
            end: 12_600.0,
            received: got,
            ..Default::default()
        };
        Diagram::merged(Arc::new(client), Arc::new(server))
    }

    #[test]
    fn one_late_packet_does_not_make_every_view_dense() {
        let d = outlier_diagram();
        let mut s = ViewState::default();
        let ticks = s.ticks(&d, &on(&[])).clone();
        let l = layout(&d, &frame(2000.0, 2001.0), &ticks, &mut label);
        assert!(!l.dense);
        assert!(segments(&l).len() >= 10);
        // The late arrow crosses a view far from its send and is drawn.
        let l = layout(&d, &frame(5000.0, 5001.0), &ticks, &mut label);
        assert!(!l.dense);
        let late = Pick {
            event: ev(0, 0),
            far: Some(ev(1, 0)),
        };
        assert!(segments(&l).iter().any(|s| s.2 == late));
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
    fn gallop_equals_partition_point_from_any_start() {
        let lists: Vec<Vec<i32>> = vec![
            vec![],
            vec![5],
            vec![1, 2, 3],
            vec![7, 8, 9],
            vec![1, 1, 2, 2, 2, 3, 3],
            (0..1000).map(|i| i / 3).collect(),
        ];
        for items in &lists {
            for cut in [-1, 0, 1, 2, 5, 50, 300, 400] {
                for from in 0..=items.len() {
                    let want = from + items[from..].partition_point(|&x| x < cut);
                    assert_eq!(gallop(items, from, |&x| x < cut), want, "from {from}");
                }
                let n = items.len();
                assert_eq!(gallop(items, n + 5, |&x| x < cut), n);
                assert_eq!(gallop(items, usize::MAX, |&x| x < cut), n);
            }
        }
    }

    #[test]
    fn thinned_matches_a_plain_binary_search_per_row() {
        fn old<T>(items: &[T], t: impl Fn(&T) -> f64, from: f64, to: f64, rows: usize) -> Vec<&T> {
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
        let none: Vec<f64> = vec![];
        assert!(thinned(&none, |x| *x, 0.0, 10.0, 300).is_empty());
        let dense: Vec<f64> = (0..5000).map(|i| f64::from(i) * 0.002).collect();
        let sparse = vec![0.0, 0.5, 0.5, 3.0, 9.99, 10.0, 12.0];
        // The app never passes NaN times: `shown_ticks` makes only valid
        // indices. The search stops at a NaN, which here happens to leave
        // the same marks as `partition_point` does for this small input.
        let nan = vec![0.0, 1.0, f64::NAN, 5.0];
        for ts in [&dense, &sparse, &nan] {
            for (from, to, rows) in [
                (0.0, 10.0, 300),
                (2.0, 4.0, 7),
                (-5.0, 20.0, 1),
                (3.0, 3.0, 0),
            ] {
                let got: Vec<*const f64> = thinned(ts, |x| *x, from, to, rows)
                    .into_iter()
                    .map(|x| x as *const f64)
                    .collect();
                let want: Vec<*const f64> = old(ts, |x| *x, from, to, rows)
                    .into_iter()
                    .map(|x| x as *const f64)
                    .collect();
                assert_eq!(got, want, "{from}..{to} in {rows}");
            }
        }
    }

    #[test]
    fn density_bars_count_each_bucket() {
        let e = Endpoint {
            start: 0.0,
            end: 10.0,
            sent: (0..1000)
                .filter(|i| i % 7 != 0)
                .map(|i| p(f64::from(i) * 0.01, i, u64::from(i)))
                .collect(),
            ..Default::default()
        };
        let sent = e.sent.clone();
        let d = Diagram::one_sided(Arc::new(e), qlog_core::sequence::Side::Client);
        let mut s = ViewState::default();
        let ticks = s.ticks(&d, &on(&[])).clone();
        let f = frame(0.0, 10.0);
        let l = layout(&d, &f, &ticks, &mut label);
        assert!(l.dense);
        let rows = (f.rect.height() / BUCKET).ceil() as usize;
        let counts: Vec<usize> = (0..rows)
            .map(|r| {
                let (a, b) = (edge(&f, r), edge(&f, r + 1));
                sent.iter().filter(|x| x.t >= a && x.t < b).count()
            })
            .collect();
        let max = *counts.iter().max().unwrap() as f32;
        let full = (f.x(1) - f.x(0)).abs() * 0.4;
        let widths: Vec<f32> = l
            .shapes
            .iter()
            .filter_map(|s| match s {
                Shape::Rect(r) => Some(r.rect.width()),
                _ => None,
            })
            .collect();
        assert_eq!(widths.len(), counts.iter().filter(|&&c| c > 0).count());
        let want: Vec<f32> = counts
            .iter()
            .filter(|&&c| c > 0)
            .map(|&c| full * c as f32 / max)
            .collect();
        for (w, x) in widths.iter().zip(&want) {
            assert!((w - x).abs() < 1e-3, "{w} vs {x}");
        }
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

    /// Reads an event for [`show`]: labels as [`label`], a trigger, and
    /// path 3 for the client's row 1.
    fn read(lane: usize, row: u32, what: Read) -> Option<String> {
        match what {
            Read::Label => label(lane, row),
            Read::Trigger => Some("decryption_failure".into()),
            Read::PathId => (lane, row).eq(&(0, 1)).then(|| "3".into()),
        }
    }

    /// One frame of the view in an 800 × 600 window, 0.1 s after the last.
    fn run(
        ctx: &egui::Context,
        d: &Diagram,
        s: &mut ViewState,
        shift: bool,
        events: Vec<egui::Event>,
    ) -> (Rect, Option<Pick>, Option<String>) {
        run_in(ctx, d, s, vec2(800.0, 600.0), shift, events)
    }

    /// [`run`] with the readout allowed or not, as during an export.
    fn run_hover(
        ctx: &egui::Context,
        d: &Diagram,
        s: &mut ViewState,
        hover: bool,
        events: Vec<egui::Event>,
    ) -> Option<String> {
        run_with(ctx, d, s, vec2(800.0, 600.0), false, hover, events).2
    }

    /// [`run`] in a window of `size`.
    fn run_in(
        ctx: &egui::Context,
        d: &Diagram,
        s: &mut ViewState,
        size: egui::Vec2,
        shift: bool,
        events: Vec<egui::Event>,
    ) -> (Rect, Option<Pick>, Option<String>) {
        run_with(ctx, d, s, size, shift, true, events)
    }

    fn run_with(
        ctx: &egui::Context,
        d: &Diagram,
        s: &mut ViewState,
        size: egui::Vec2,
        shift: bool,
        hover: bool,
        events: Vec<egui::Event>,
    ) -> (Rect, Option<Pick>, Option<String>) {
        let shift = egui::Event::ModifiersChanged(egui::Modifiers {
            shift,
            ..Default::default()
        });
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
            time: Some(ctx.input(|i| i.time) + 0.1),
            events: std::iter::once(shift).chain(events).collect(),
            ..Default::default()
        };
        let mut got = (Rect::NOTHING, None, None);
        let mut out = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                got = show(
                    ui,
                    d,
                    s,
                    &on(&["quic:packet_lost"]),
                    SIDES,
                    hover,
                    &mut read,
                );
            });
        });
        out.textures_delta.clear();
        got
    }

    /// A context that has shown `d` once, and the view's time area.
    fn opened(d: &Diagram, s: &mut ViewState) -> (egui::Context, Rect) {
        let ctx = egui::Context::default();
        let (rect, ..) = run(&ctx, d, s, false, vec![]);
        run(&ctx, d, s, false, vec![]);
        let area = Rect::from_min_max(pos2(rect.left(), rect.top() + HEADER), rect.max);
        (ctx, area)
    }

    fn button(at: Pos2, pressed: bool, shift: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos: at,
            button: PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers {
                shift,
                ..Default::default()
            },
        }
    }

    fn drag(
        ctx: &egui::Context,
        d: &Diagram,
        s: &mut ViewState,
        from: Pos2,
        to: Pos2,
        shift: bool,
    ) {
        for events in [
            vec![egui::Event::PointerMoved(from), button(from, true, shift)],
            vec![egui::Event::PointerMoved(from + (to - from) * 0.5)],
            vec![egui::Event::PointerMoved(to)],
            vec![button(to, false, shift)],
            vec![],
        ] {
            run(ctx, d, s, shift, events);
        }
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

    /// One frame of the view, as SVG: its layer read back at the end of the
    /// pass, as export does (spec §8).
    fn painted(ctx: &egui::Context, d: &Diagram, s: &mut ViewState) -> String {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0))),
            ..Default::default()
        };
        let mut svg = String::new();
        let mut out = ctx.run_ui(input, |ui| {
            let mut rect = Rect::NOTHING;
            egui::CentralPanel::default().show(ui, |ui| {
                rect = show(ui, d, s, &on(&["quic:packet_lost"]), SIDES, true, &mut read).0;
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
    fn the_view_paints_on_its_own_layer_and_says_when_it_is_one_sided() {
        let d = diagram();
        let mut s = ViewState::default();
        let ctx = egui::Context::default();
        let svg = painted(&ctx, &d, &mut s);
        for text in [
            ">time (ms)</tspan>",
            ">client</tspan>",
            ">server</tspan>",
            ">0:1</tspan>",
        ] {
            assert!(svg.contains(text), "no {text}");
        }
        assert!(!svg.contains(">one-sided</tspan>"));
        let client = d.lanes[0].clone().unwrap();
        let one = Diagram::one_sided(client, qlog_core::sequence::Side::Client);
        let svg = painted(&ctx, &one, &mut s);
        assert!(svg.contains(">one-sided</tspan>"));
        assert!(!svg.contains(">server</tspan>"));
    }

    #[test]
    fn the_view_opens_on_the_span_plus_2_percent() {
        let d = diagram();
        let mut s = ViewState::default();
        let (ctx, _) = opened(&d, &mut s);
        // The client ends at 20, the server at 14; both start at 0.
        assert_eq!(range(&ctx, &d), Some((0.0, 20.4)));
    }

    #[test]
    fn the_wheel_zooms_around_the_pointer_and_never_past_the_opening_view() {
        let d = diagram();
        let mut s = ViewState::default();
        let (ctx, area) = opened(&d, &mut s);
        let at = area.center();
        let f = |r: (f64, f64)| Frame {
            rect: area,
            lo: r.0,
            hi: r.1,
            ..frame(0.0, 1.0)
        };
        let before = f((0.0, 20.4)).ms(at.y);
        for _ in 0..4 {
            run(
                &ctx,
                &d,
                &mut s,
                false,
                vec![egui::Event::PointerMoved(at), wheel(300.0)],
            );
        }
        let r = range(&ctx, &d).unwrap();
        assert!(r.1 - r.0 < 20.4 * 0.8, "{r:?}");
        // The time under the pointer stays under it.
        assert!((f(r).ms(at.y) - before).abs() < 1e-6, "{r:?}");
        for _ in 0..10 {
            run(
                &ctx,
                &d,
                &mut s,
                false,
                vec![egui::Event::PointerMoved(at), wheel(-5000.0)],
            );
        }
        assert_eq!(range(&ctx, &d), Some((0.0, 20.4)));
    }

    #[test]
    fn plain_drag_zooms_a_band_shift_drag_moves_and_a_double_click_resets() {
        let d = diagram();
        let mut s = ViewState::default();
        let (ctx, area) = opened(&d, &mut s);
        let f = Frame {
            rect: area,
            ..frame(0.0, 20.4)
        };
        // The band from 5 to 10 ms.
        let (a, b) = (pos2(400.0, f.y(5.0)), pos2(420.0, f.y(10.0)));
        drag(&ctx, &d, &mut s, a, b, false);
        let r = range(&ctx, &d).unwrap();
        assert!(
            (r.0 - 5.0).abs() < 1e-3 && (r.1 - 10.0).abs() < 1e-3,
            "{r:?}"
        );
        // Shift+drag 1/10 of the height down: 0.5 ms earlier, same width.
        let dy = area.height() / 10.0;
        drag(&ctx, &d, &mut s, a, a + vec2(0.0, dy), true);
        let m = range(&ctx, &d).unwrap();
        assert!(
            (m.0 - 4.5).abs() < 1e-3 && (m.1 - 9.5).abs() < 1e-3,
            "{m:?}"
        );
        // Far down: stops at the top of the data.
        drag(&ctx, &d, &mut s, a, a + vec2(0.0, 5000.0), true);
        let m = range(&ctx, &d).unwrap();
        assert!(m.0 == 0.0 && (m.1 - 5.0).abs() < 1e-3, "{m:?}");
        // A double-click goes back to the opening view.
        let click = |p| {
            vec![
                egui::Event::PointerMoved(p),
                button(p, true, false),
                button(p, false, false),
            ]
        };
        run(&ctx, &d, &mut s, false, click(a));
        run(&ctx, &d, &mut s, false, click(a));
        run(&ctx, &d, &mut s, false, vec![]);
        assert_eq!(range(&ctx, &d), Some((0.0, 20.4)));
    }

    #[test]
    fn the_second_click_of_a_double_click_picks_nothing() {
        let d = diagram();
        let mut s = ViewState::default();
        let (ctx, area) = opened(&d, &mut s);
        let f = Frame {
            rect: area,
            ..frame(0.0, 20.4)
        };
        let at = pos2((f.x(0) + f.x(1)) / 2.0, f.y(12.0));
        let click = || {
            vec![
                egui::Event::PointerMoved(at),
                button(at, true, false),
                button(at, false, false),
            ]
        };
        let first = run(&ctx, &d, &mut s, false, click()).1;
        let second = run(&ctx, &d, &mut s, false, click()).1;
        assert!(first.is_some(), "the first click picks the arrow");
        assert_eq!(second, None);
    }

    #[test]
    fn a_line_between_subnormal_times_is_clipped_to_a_view_starting_at_zero() {
        let f = frame(0.0, 10.0);
        assert_eq!(f.clip(0.0, 5e-324), Some((0.0, 1.0)));
        assert_eq!(f.clip(5e-324, 0.0), Some((0.0, 1.0)));
        // Outside the view, such a line is still dropped.
        assert_eq!(frame(1.0, 10.0).clip(0.0, 5e-324), None);
    }

    #[test]
    fn a_click_selects_an_arrow_with_both_ends() {
        let d = diagram();
        let mut s = ViewState::default();
        let (ctx, area) = opened(&d, &mut s);
        let f = Frame {
            rect: area,
            ..frame(0.0, 20.4)
        };
        // The middle of the client → server arrow #1 (10 → 14 ms).
        let at = pos2((f.x(0) + f.x(1)) / 2.0, f.y(12.0));
        let mut got = None;
        for events in [
            vec![egui::Event::PointerMoved(at)],
            vec![egui::Event::PointerMoved(at), button(at, true, false)],
            vec![egui::Event::PointerMoved(at), button(at, false, false)],
        ] {
            got = got.or(run(&ctx, &d, &mut s, false, events).1);
        }
        assert_eq!(
            got,
            Some(Pick {
                event: ev(0, 1),
                far: Some(ev(1, 0)),
            })
        );
        // Clicking does not zoom.
        assert_eq!(range(&ctx, &d), Some((0.0, 20.4)));
    }

    #[test]
    fn a_huge_end_time_keeps_the_view_range_finite() {
        // As in the congestion view: the 2% margin stops at the largest
        // finite number, so the range stays drawable.
        let e = Endpoint {
            end: 1.79e308,
            sent: vec![p(1.79e308, 0, 0)],
            ..Default::default()
        };
        let d = Diagram::one_sided(Arc::new(e), qlog_core::sequence::Side::Client);
        assert_eq!(opening(&d, 0.0), (0.0, f64::MAX));
        let mut s = ViewState::default();
        let (ctx, area) = opened(&d, &mut s);
        assert_eq!(range(&ctx, &d), Some((0.0, f64::MAX)));
        // Zoom in, then out past the opening range.
        let at = area.center();
        for y in [300.0, -5000.0] {
            run(
                &ctx,
                &d,
                &mut s,
                false,
                vec![egui::Event::PointerMoved(at), wheel(y)],
            );
            let (lo, hi) = range(&ctx, &d).unwrap();
            assert!(
                lo.is_finite() && hi.is_finite() && lo < hi,
                "{y}: {lo} {hi}"
            );
        }
    }

    #[test]
    fn a_manual_offset_moves_the_server_lane_and_keeps_the_zoom() {
        let d = diagram();
        let mut s = ViewState::default();
        let (ctx, area) = opened(&d, &mut s);
        s.manual_ms = 1.0;
        assert_eq!(theta(&d, &s), 1.0);
        // The server now starts at −1: the opening view is −1..20.42, and
        // the range shown stays 0..20.4.
        assert_eq!(opening(&d, 1.0), (-1.0, 20.0 + 21.0 * 0.02));
        run(&ctx, &d, &mut s, false, vec![]);
        assert_eq!(range(&ctx, &d), Some((0.0, 20.4)));
        // The server's send of #7 is now drawn at 12 − 1 = 11 ms.
        let f = Frame {
            rect: area,
            theta: 1.0,
            ..frame(0.0, 20.4)
        };
        let l = layout(&d, &f, s.ticks(&d, &on(&[])), &mut label);
        let s2c = segments(&l)
            .into_iter()
            .find(|h| h.2.event == ev(1, 1))
            .unwrap();
        assert!((s2c.0.y - f.y(11.0)).abs() < 1e-3, "{s2c:?}");
    }

    /// One frame, with the view shown or not, and the shapes on the view's
    /// layer at the end of the pass.
    fn frame_shapes(
        ctx: &egui::Context,
        d: &Diagram,
        s: &mut ViewState,
        shown: bool,
        events: Vec<egui::Event>,
    ) -> Vec<Shape> {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0))),
            time: Some(ctx.input(|i| i.time) + 0.1),
            events,
            ..Default::default()
        };
        let mut shapes = Vec::new();
        let mut out = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                if shown {
                    show(ui, d, s, &on(&["quic:packet_lost"]), SIDES, true, &mut read);
                }
            });
            shapes = ui.ctx().graphics(|g| {
                g.get(layer())
                    .map(|l| l.all_entries().map(|c| c.shape.clone()).collect())
                    .unwrap_or_default()
            });
        });
        out.textures_delta.clear();
        shapes
    }

    /// The box-zoom band among `shapes`: a rect as wide as the time area
    /// that is not the view's background.
    fn band(shapes: &[Shape], area: Rect) -> Option<Rect> {
        let view = Rect::from_min_max(pos2(area.left(), area.top() - HEADER), area.max);
        shapes.iter().find_map(|s| match s {
            Shape::Rect(r) if r.rect.x_range() == area.x_range() && r.rect != view => Some(r.rect),
            _ => None,
        })
    }

    #[test]
    fn a_view_shorter_than_its_lane_titles_survives_a_drag() {
        let d = diagram();
        let mut s = ViewState::default();
        let (ctx, area) = opened(&d, &mut s);
        let a = area.center();
        let moved = |p: Pos2| egui::Event::PointerMoved(p);
        run(
            &ctx,
            &d,
            &mut s,
            false,
            vec![moved(a), button(a, true, false)],
        );
        run(&ctx, &d, &mut s, false, vec![moved(a + vec2(0.0, 40.0))]);
        // The window shrinks to 20 points, under the 24-point lane titles,
        // while the drag goes on and ends.
        let small = vec2(800.0, 20.0);
        let low = pos2(a.x, 10.0);
        for events in [vec![moved(low)], vec![button(low, false, false)], vec![]] {
            run_in(&ctx, &d, &mut s, small, false, events);
        }
        // A drag wholly in the short view.
        let high = pos2(a.x, 2.0);
        for events in [
            vec![moved(low), button(low, true, false)],
            vec![moved(high)],
            vec![button(high, false, false)],
            vec![],
        ] {
            run_in(&ctx, &d, &mut s, small, false, events);
        }
        assert_eq!(range(&ctx, &d), Some((0.0, 20.4)));
        let key = data_key(&d).with("box");
        assert_eq!(ctx.data(|m| m.get_temp::<f32>(key)), None);
    }

    #[test]
    fn shift_pressed_during_a_box_zoom_cancels_it() {
        let d = diagram();
        let mut s = ViewState::default();
        let (ctx, area) = opened(&d, &mut s);
        let (a, b) = (area.center(), area.center() + vec2(0.0, 60.0));
        let moved = |p: Pos2| egui::Event::PointerMoved(p);
        run(
            &ctx,
            &d,
            &mut s,
            false,
            vec![moved(a), button(a, true, false)],
        );
        run(&ctx, &d, &mut s, false, vec![moved(a + vec2(0.0, 30.0))]);
        // Shift goes down mid-drag: the drag pans from here on.
        run(&ctx, &d, &mut s, true, vec![moved(b)]);
        let key = data_key(&d).with("box");
        assert_eq!(ctx.data(|m| m.get_temp::<f32>(key)), None);
        let shapes = frame_shapes(&ctx, &d, &mut s, true, vec![]);
        assert_eq!(band(&shapes, area), None);
        run(&ctx, &d, &mut s, true, vec![button(b, false, true)]);
        run(&ctx, &d, &mut s, true, vec![]);
        // No zoom to the band: the range is as wide as before.
        let (lo, hi) = range(&ctx, &d).unwrap();
        assert!((hi - lo - 20.4).abs() < 1e-9, "{lo} {hi}");
    }

    #[test]
    fn an_overflowing_span_still_opens_on_a_finite_range() {
        let endpoint = |start: f64, end: f64| {
            Arc::new(Endpoint {
                start,
                end,
                ..Default::default()
            })
        };
        // The client starts at 1e308 and the server at −1e308, with θ = 0:
        // the server's start shows at −2e308. Then a span from −1.2e308 to
        // 1.2e308, whose width is past f64::MAX.
        for (client, server) in [
            (endpoint(1e308, 1e308), endpoint(-1e308, -1e308)),
            (endpoint(0.0, 1.2e308), endpoint(-1.2e308, 0.0)),
        ] {
            let d = Diagram::merged(client, server);
            let (lo, hi) = opening(&d, 0.0);
            assert!(lo.is_finite() && hi.is_finite() && lo < hi, "{lo:e} {hi:e}");
            assert!((hi - lo).is_finite(), "{lo:e} {hi:e}");
            let mut s = ViewState::default();
            let (ctx, area) = opened(&d, &mut s);
            assert_eq!(range(&ctx, &d), Some((lo, hi)));
            let f = Frame {
                rect: area,
                ..frame(lo, hi)
            };
            assert!(f.valid());
        }
        // A frame whose width overflows is not drawn.
        assert!(!frame(-1.2e308, 1.2e308).valid());
    }

    #[test]
    fn a_deep_zoom_at_a_large_time_keeps_a_range_and_zooms_back_out() {
        // The huge-end diagram, and one whose times are around 1e12 ms.
        let huge = Endpoint {
            end: 1.79e308,
            sent: vec![p(1.79e308, 0, 0)],
            ..Default::default()
        };
        let large = Endpoint {
            end: 2e12,
            sent: vec![p(1e12, 0, 0), p(2e12, 1, 1)],
            ..Default::default()
        };
        for e in [huge, large] {
            let d = Diagram::one_sided(Arc::new(e), qlog_core::sequence::Side::Client);
            let open = opening(&d, 0.0);
            let mut s = ViewState::default();
            let (ctx, area) = opened(&d, &mut s);
            let at = area.center();
            // 60 steps in, far past what an f64 can tell apart, then 60 out.
            for (i, y) in [300.0; 60].into_iter().chain([-300.0; 60]).enumerate() {
                run(
                    &ctx,
                    &d,
                    &mut s,
                    false,
                    vec![egui::Event::PointerMoved(at), wheel(y)],
                );
                let (lo, hi) = range(&ctx, &d).unwrap();
                assert!(
                    lo.is_finite() && hi.is_finite() && lo < hi,
                    "{:e}, step {i}: {lo:e} {hi:e}",
                    open.1
                );
            }
            assert_eq!(range(&ctx, &d), Some(open));
        }
    }

    #[test]
    fn a_subnormal_opening_width_zooms_to_the_opening_range() {
        // The client ends one f64 step after 0: an opening width of 5e-324,
        // too small to halve. Zooming in must keep the opening range.
        let e = Endpoint {
            end: 5e-324,
            sent: vec![p(5e-324, 0, 0)],
            ..Default::default()
        };
        let d = Diagram::one_sided(Arc::new(e), qlog_core::sequence::Side::Client);
        let open = opening(&d, 0.0);
        assert_eq!(open, (0.0, 5e-324));
        let mut s = ViewState::default();
        let (ctx, area) = opened(&d, &mut s);
        for i in 0..3 {
            run(
                &ctx,
                &d,
                &mut s,
                false,
                vec![egui::Event::PointerMoved(area.center()), wheel(300.0)],
            );
            assert_eq!(range(&ctx, &d), Some(open), "step {i}");
        }
    }

    #[test]
    fn shift_pressed_as_the_button_comes_up_cancels_the_box_zoom() {
        let d = diagram();
        let mut s = ViewState::default();
        let (ctx, area) = opened(&d, &mut s);
        let (a, b) = (area.center(), area.center() + vec2(0.0, 60.0));
        let moved = |p: Pos2| egui::Event::PointerMoved(p);
        run(
            &ctx,
            &d,
            &mut s,
            false,
            vec![moved(a), button(a, true, false)],
        );
        run(&ctx, &d, &mut s, false, vec![moved(a + vec2(0.0, 30.0))]);
        // Shift goes down and the button comes up in the same frame.
        run(
            &ctx,
            &d,
            &mut s,
            true,
            vec![moved(b), button(b, false, true)],
        );
        run(&ctx, &d, &mut s, true, vec![]);
        let key = data_key(&d).with("box");
        assert_eq!(ctx.data(|m| m.get_temp::<f32>(key)), None);
        let (lo, hi) = range(&ctx, &d).unwrap();
        assert!((hi - lo - 20.4).abs() < 1e-9, "{lo} {hi}");
    }

    #[test]
    fn the_hover_readout_says_what_each_item_is() {
        let d = diagram();
        // θ + manual offset = 1: the server's times show 1 ms earlier.
        let f = Frame {
            theta: 1.0,
            ..frame(0.0, 30.0)
        };
        let mut reads = 0;
        let mut text = |item: Item| {
            readout(&d, &f, &item, &mut |lane, row, what| {
                reads += 1;
                read(lane, row, what)
            })
        };
        let arrow = |lane: usize, row: u32| {
            let a = d.arrows[lane].iter().find(|a| a.row == row).unwrap();
            Item::Arrow(lane, *a)
        };
        assert_eq!(
            text(arrow(0, 1)),
            "client → server\n0:1\npath_id 3\nsent 10.000 ms\nreceived 13.000 ms\none-way delay 3.000 ms"
        );
        assert_eq!(
            text(arrow(1, 1)),
            "server → client\n1:1\nsent 11.000 ms\nreceived 16.000 ms\none-way delay 5.000 ms"
        );
        assert_eq!(
            text(arrow(0, 2)),
            "client → server\n0:2\nsent 20.000 ms\nnever received (lost)"
        );
        // The other kinds, on made-up arrows of the client lane.
        let made = |kind, far| {
            Item::Arrow(
                0,
                Arrow {
                    t: 3.0,
                    row: 9,
                    far,
                    kind,
                },
            )
        };
        let far = Some(Mark { t: 5.0, row: 8 });
        assert_eq!(
            text(made(ArrowKind::Duplicate, far)),
            "client → server\n0:9\nsent 3.000 ms\nreceived 4.000 ms\none-way delay 1.000 ms\nduplicate receive"
        );
        assert_eq!(
            text(made(ArrowKind::Unreceived { lost: false }, None)),
            "client → server\n0:9\nsent 3.000 ms\nnever received"
        );
        assert_eq!(
            text(made(ArrowKind::Unsent, None)),
            "server → client\n0:9\nreceived 3.000 ms\nno send logged"
        );
        assert_eq!(
            text(made(ArrowKind::Sent, None)),
            "client → server\n0:9\nsent 3.000 ms\nnot matched: no packet number"
        );
        assert_eq!(
            text(Item::Tick(0, 0)),
            "quic:packet_lost\nclient lane, 5.000 ms"
        );
        let m = Mark { t: 13.0, row: 2 };
        assert_eq!(
            text(Item::Dropped(1, m)),
            "quic:packet_dropped\nserver lane, 12.000 ms\ntrigger decryption_failure"
        );
        assert_eq!(
            text(Item::Buffered(1, m)),
            "quic:packet_buffered\nserver lane, 12.000 ms\ntrigger decryption_failure"
        );
        let bar = Item::Bar {
            lane: 1,
            from: 2.0,
            to: 2.25,
            sent: 3,
            received: 0,
        };
        assert_eq!(
            text(bar),
            "server lane, 2.000 – 2.250 ms\n3 sent, 0 received"
        );
        // A label and a path_id per arrow, a trigger per marker; nothing else.
        drop(text);
        assert_eq!(reads, 7 * 2 + 2);
        // One-sided, the far end is not shown.
        let one = Diagram::one_sided(
            d.lanes[0].clone().unwrap(),
            qlog_core::sequence::Side::Client,
        );
        let received = Item::Arrow(0, one.arrows[0][1]);
        assert_eq!(
            readout(&one, &f, &received, &mut read),
            "server → client\n0:3\nreceived 16.000 ms\nother side not shown"
        );
    }

    #[test]
    fn hovering_finds_the_nearest_item_within_8_points() {
        let d = diagram();
        let mut s = ViewState::default();
        let f = frame(0.0, 30.0);
        let l = layout(&d, &f, s.ticks(&d, &on(&["quic:packet_lost"])), &mut label);
        let c2s = *d.arrows[0].iter().find(|a| a.row == 1).unwrap();
        assert_eq!(
            hovered(&d, &f, &l, pos2(200.0, 121.0)),
            Some(Item::Arrow(0, c2s))
        );
        assert_eq!(
            hovered(&d, &f, &l, pos2(333.0, 131.0)),
            Some(Item::Dropped(1, Mark { t: 13.0, row: 2 }))
        );
        // The tick at (70, 50): 7.5 points away it is found, 8.5 not.
        assert_eq!(
            hovered(&d, &f, &l, pos2(77.5, 50.0)),
            Some(Item::Tick(0, 0))
        );
        assert_eq!(hovered(&d, &f, &l, pos2(78.5, 50.0)), None);
    }

    #[test]
    fn a_density_bar_reads_out_its_times_and_its_packets() {
        // 1000 sends 0.01 ms apart and a receive 0.005 ms after each: 300
        // points for 10 ms, so bars of 1/15 ms.
        let e = Endpoint {
            start: 0.0,
            end: 10.0,
            sent: (0..1000)
                .map(|i| p(f64::from(i) * 0.01, i, u64::from(i)))
                .collect(),
            received: (0..1000)
                .map(|i| p(f64::from(i) * 0.01 + 0.005, 1000 + i, u64::from(i)))
                .collect(),
            ..Default::default()
        };
        let d = Diagram::one_sided(Arc::new(e), qlog_core::sequence::Side::Client);
        let f = frame(0.0, 10.0);
        let l = layout(&d, &f, &[vec![], vec![]], &mut label);
        assert!(l.dense);
        // At 5 ms: the bar from 5 to 5.067 ms, with the sends at 5.00 to
        // 5.06 ms and the receives at 5.005 to 5.065 ms.
        let item = hovered(&d, &f, &l, pos2(80.0, 150.5)).unwrap();
        assert_eq!(
            readout(&d, &f, &item, &mut read),
            "client lane, 5.000 – 5.067 ms\n7 sent, 7 received"
        );
        // Far from the lane, nothing.
        assert_eq!(hovered(&d, &f, &l, pos2(80.0, 400.0)), None);
    }

    #[test]
    fn a_packet_just_outside_the_view_reads_out_no_bar() {
        // Sends 0.01 ms apart over 0 to 10 ms, none in 5.0 to 5.1 ms; the
        // view starts at 5 ms, so the packet nearest its top is at 4.99 ms,
        // outside it.
        let e = Endpoint {
            start: 0.0,
            end: 10.0,
            sent: (0..1000)
                .filter(|i| !(500..510).contains(i))
                .map(|i| p(f64::from(i) * 0.01, i, u64::from(i)))
                .collect(),
            ..Default::default()
        };
        let d = Diagram::one_sided(Arc::new(e), qlog_core::sequence::Side::Client);
        let f = frame(5.0, 10.0);
        let l = layout(&d, &f, &[vec![], vec![]], &mut label);
        assert!(l.dense);
        let item = hovered(&d, &f, &l, pos2(f.x(0), f.y(5.0)));
        assert_eq!(item.map(|i| readout(&d, &f, &i, &mut read)), None);
        // Lower down, the bar holds the sends in it.
        let item = hovered(&d, &f, &l, pos2(f.x(0), f.y(5.15))).unwrap();
        assert!(matches!(item, Item::Bar { sent: 3, .. }), "{item:?}");
        // A packet exactly at the bottom is in no bucket, so it reads out
        // nothing either.
        let e = Endpoint {
            start: 0.0,
            end: 1000.0,
            sent: (0..2000)
                .map(|i| p(f64::from(i) * 0.5, i, u64::from(i)))
                .collect(),
            ..Default::default()
        };
        let d = Diagram::one_sided(Arc::new(e), qlog_core::sequence::Side::Client);
        let f = frame(0.0, 500.0);
        let l = layout(&d, &f, &[vec![], vec![]], &mut label);
        assert!(l.dense);
        let item = hovered(&d, &f, &l, pos2(f.x(0), f.y(500.0)));
        assert_eq!(item.map(|i| readout(&d, &f, &i, &mut read)), None);
    }

    #[test]
    fn the_readout_shows_while_hovering_but_not_while_dragging_or_in_the_export() {
        let d = diagram();
        let mut s = ViewState::default();
        let (ctx, area) = opened(&d, &mut s);
        let f = Frame {
            rect: area,
            ..frame(0.0, 20.4)
        };
        // The middle of the client → server arrow #1 (10 → 14 ms).
        let at = pos2((f.x(0) + f.x(1)) / 2.0, f.y(12.0));
        let moved = |p: Pos2| egui::Event::PointerMoved(p);
        let (.., text) = run(&ctx, &d, &mut s, false, vec![moved(at)]);
        let text = text.expect("a readout");
        assert!(text.starts_with("client → server\n0:1\n"), "{text}");
        // The view's layer, which export reads, does not have it, in a
        // frame that shows it.
        let svg = painted(&ctx, &d, &mut s);
        assert!(svg.contains(">0:1</tspan>") && !svg.contains("one-way"));
        assert!(run(&ctx, &d, &mut s, false, vec![]).2.is_some());
        // Not while dragging, nor in the frame the drag ends, with the
        // pointer back on the arrow both times.
        run(
            &ctx,
            &d,
            &mut s,
            false,
            vec![moved(at), button(at, true, false)],
        );
        let down = at + vec2(0.0, 30.0);
        run(&ctx, &d, &mut s, false, vec![moved(down)]);
        let (.., text) = run(&ctx, &d, &mut s, false, vec![moved(at)]);
        assert_eq!(text, None, "while dragging");
        let (.., text) = run(&ctx, &d, &mut s, false, vec![button(at, false, false)]);
        assert_eq!(text, None, "release frame");
        // The next frame shows it again.
        assert!(run(&ctx, &d, &mut s, false, vec![]).2.is_some());
        // Not while an export is pending: a PNG is a screenshot.
        assert_eq!(run_hover(&ctx, &d, &mut s, false, vec![moved(at)]), None);
        assert!(run_hover(&ctx, &d, &mut s, true, vec![moved(at)]).is_some());
    }

    #[test]
    fn the_zoom_band_stays_in_the_time_area_and_goes_with_its_drag() {
        let d = diagram();
        let mut s = ViewState::default();
        let (ctx, area) = opened(&d, &mut s);
        let a = area.center();
        frame_shapes(
            &ctx,
            &d,
            &mut s,
            true,
            vec![egui::Event::PointerMoved(a), button(a, true, false)],
        );
        // Dragged up into the lane titles: the band stops at the time area.
        let up = pos2(a.x, area.top() - 15.0);
        let shapes = frame_shapes(&ctx, &d, &mut s, true, vec![egui::Event::PointerMoved(up)]);
        let r = band(&shapes, area).expect("a band while dragging");
        assert_eq!((r.top(), r.bottom()), (area.top(), a.y));
        // The button comes up while the view is not shown (another tab):
        // the view never sees the drag stop, and no band is left behind.
        frame_shapes(&ctx, &d, &mut s, false, vec![button(up, false, false)]);
        let shapes = frame_shapes(&ctx, &d, &mut s, true, vec![]);
        assert_eq!(band(&shapes, area), None);
        let key = data_key(&d).with("box");
        assert_eq!(ctx.data(|m| m.get_temp::<f32>(key)), None);
        assert_eq!(range(&ctx, &d), Some((0.0, 20.4)));
    }

    #[test]
    fn with_density_bars_a_click_still_picks_the_nearest_marker_or_packet() {
        // 1000 sends 0.01 ms apart, a drop at 5.004 ms and a tick at 2.004 ms.
        let e = Endpoint {
            start: 0.0,
            end: 10.0,
            sent: (0..1000)
                .map(|i| p(f64::from(i) * 0.01, i, u64::from(i)))
                .collect(),
            dropped: vec![Mark {
                t: 5.004,
                row: 5000,
            }],
            ticks: vec![Mark {
                t: 2.004,
                row: 6000,
            }],
            tick_names: vec![0],
            names: vec!["quic:packet_lost".into()],
            ..Default::default()
        };
        let d = Diagram::one_sided(Arc::new(e), qlog_core::sequence::Side::Client);
        let mut s = ViewState::default();
        let (ctx, area) = opened(&d, &mut s);
        let (lo, hi) = range(&ctx, &d).unwrap();
        let f = Frame {
            rect: area,
            ..frame(lo, hi)
        };
        let mut click = |at: Pos2| {
            let mut got = None;
            for events in [
                vec![egui::Event::PointerMoved(at)],
                vec![egui::Event::PointerMoved(at), button(at, true, false)],
                vec![egui::Event::PointerMoved(at), button(at, false, false)],
                vec![],
            ] {
                got = got.or(run(&ctx, &d, &mut s, false, events).1);
            }
            got.map(|p| p.event.row)
        };
        let x = f.x(0);
        // On the drop and on the tick: they win over packets a fraction of a
        // point away.
        assert_eq!(click(pos2(x, f.y(5.004))), Some(5000));
        assert_eq!(click(pos2(x, f.y(2.004))), Some(6000));
        // On the send at 5.1 ms, about 5 points from the drop: the send.
        assert_eq!(click(pos2(x, f.y(5.1))), Some(510));
    }

    /// Spec §7: one frame over a lane of 10M packets and 10M ticks
    /// stays far below a 16 ms frame, zoomed out (density bars) and zoomed in
    /// (arrows), with the pointer over the view. Run by hand, in release:
    ///
    /// cargo test --release -p qlog-viewer frame_of_10m -- --ignored --nocapture
    ///
    /// Label parsing is not included: at most 2·H / row height labels per frame.
    #[test]
    #[ignore = "large; run by hand before closing a milestone"]
    fn a_frame_of_10m_packets_stays_within_budget() {
        const N: u32 = 10_000_000;
        let end = f64::from(N) * 0.001;
        let e = Endpoint {
            start: 0.0,
            end,
            sent: (0..N)
                .map(|i| p(f64::from(i) * 0.001, i, u64::from(i)))
                .collect(),
            ticks: (0..N)
                .map(|i| Mark {
                    t: f64::from(i) * 0.001,
                    row: i,
                })
                .collect(),
            tick_names: vec![0; N as usize],
            names: vec!["quic:packet_lost".into()],
            ..Default::default()
        };
        let start = std::time::Instant::now();
        let d = Diagram::one_sided(Arc::new(e), qlog_core::sequence::Side::Client);
        let mut s = ViewState::default();
        let ticks = s.ticks(&d, &on(&["quic:packet_lost"])).clone();
        let build = start.elapsed();
        let big = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 1400.0));
        let (full, zoomed) = (
            Frame {
                rect: big,
                ..frame(0.0, end)
            },
            Frame {
                rect: big,
                ..frame(end * 0.4, end * 0.4 + 0.5)
            },
        );
        let start = std::time::Instant::now();
        // Each frame hovered in its middle: on a density bar, then on an
        // arrow or a tick.
        let hovered_frame = |f: &Frame| {
            let l = layout(&d, f, &ticks, &mut label);
            let item = hovered(&d, f, &l, f.rect.center());
            (l, item.map(|i| readout(&d, f, &i, &mut read)))
        };
        let (full, full_text) = hovered_frame(&full);
        let (zoomed, zoomed_text) = hovered_frame(&zoomed);
        let frames = start.elapsed();
        println!(
            "{N} packets: diagram and tick cache in {build:?}; two hovered frames in {frames:?} -> {} and {} shapes",
            full.shapes.len(),
            zoomed.shapes.len()
        );
        assert!(full.dense && !zoomed.dense);
        assert!(full_text.is_some_and(|t| t.contains(" sent, ")));
        assert!(zoomed_text.is_some());
        assert!(frames.as_secs_f64() < 0.010, "two frames took {frames:?}");
    }

    /// Spec §7: one frame over a merged pair, each lane with 5M sent, 5M
    /// received (all matched) and 10M ticks, all on, stays under 16 ms, zoomed
    /// out (density bars) and zoomed in (arrows), pointer over the view. Run by
    /// hand, in release:
    ///
    /// cargo test --release -p qlog-viewer frame_of_a_merged -- --ignored --nocapture
    ///
    /// Label parsing is not included: at most 2·H / row height labels per frame.
    #[test]
    #[ignore = "large; run by hand before closing a milestone"]
    fn a_frame_of_a_merged_10m_pair_stays_within_budget() {
        const N: u32 = 5_000_000;
        const T: u32 = 10_000_000;
        let end = f64::from(N) * 0.002;
        let lane = |sent_base: u64, recv_base: u64, shift: f64| Endpoint {
            start: 0.0,
            end,
            sent: (0..N)
                .map(|i| p(f64::from(i) * 0.002 + shift, i, sent_base + u64::from(i)))
                .collect(),
            received: (0..N)
                .map(|i| {
                    p(
                        f64::from(i) * 0.002 + 0.001 + shift,
                        N + i,
                        recv_base + u64::from(i),
                    )
                })
                .collect(),
            ticks: (0..T)
                .map(|i| Mark {
                    t: f64::from(i) * 0.001,
                    row: 2 * N + i,
                })
                .collect(),
            tick_names: vec![0; T as usize],
            names: vec!["quic:packet_lost".into()],
            ..Default::default()
        };
        // Client sends 0..N (server receives them 1.5 us later: 0.002 i +
        // 0.001 + 0.0005 - 0.002 i ms), server sends N..2N (client receives
        // them 0.5 us later).
        let start = std::time::Instant::now();
        let d = Diagram::merged(
            Arc::new(lane(0, u64::from(N), 0.0)),
            Arc::new(lane(u64::from(N), 0, 0.0005)),
        );
        let mut s = ViewState::default();
        let ticks = s.ticks(&d, &on(&["quic:packet_lost"])).clone();
        let build = start.elapsed();
        let big = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 1400.0));
        let theta = d.alignment.unwrap().theta;
        let frames = [
            Frame {
                rect: big,
                theta,
                ..frame(0.0, end)
            },
            Frame {
                rect: big,
                theta,
                ..frame(end * 0.4, end * 0.4 + 0.5)
            },
        ];
        let mut out = Vec::new();
        for f in &frames {
            let start = std::time::Instant::now();
            let l = layout(&d, f, &ticks, &mut label);
            let item = hovered(&d, f, &l, f.rect.center());
            let text = item.map(|i| readout(&d, f, &i, &mut read));
            out.push((l, text, start.elapsed()));
        }
        println!(
            "merged pair of 2x{N} sent: diagram and tick cache in {build:?}; frames in {:?} and {:?} -> {} and {} shapes",
            out[0].2,
            out[1].2,
            out[0].0.shapes.len(),
            out[1].0.shapes.len()
        );
        assert!(out[0].0.dense && !out[1].0.dense);
        assert!(out[0].1.as_deref().is_some_and(|t| t.contains(" sent, ")));
        assert!(out[1].1.is_some());
        for (_, _, t) in &out {
            assert!(t.as_secs_f64() < 0.016, "a frame took {t:?}");
        }
    }
}
