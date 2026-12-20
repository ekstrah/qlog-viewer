//! The congestion / RTT view (spec §6.3): three plots with linked x axes,
//! painted on the view's own layer so that export can read them back (spec §7,
//! §8).

use egui::{Align2, Color32, Id, LayerId, Order, Rect, UiBuilder};
use egui_plot::{
    Axis, Corner, HoverPosition, ItemId, ItemIdSet, Legend, Line, MarkerShape, Plot, PlotMemory,
    PlotPoint, PlotUi, Points, Span,
};
use qlog_core::congestion::{CongestionData, StateBand};
use qlog_core::lod::Series;

/// How far from a marker, in points, a click still selects it.
const CLICK_RADIUS: f64 = 8.0;

/// The width of every plot's y axis, in points, so the three plots' frames
/// start at the same x. Measured with egui_plot's tick font: 88 holds an
/// 8-digit packet count (85.4), the widest default label; "999.5 MB" and RTT
/// labels are narrower. Some stacks log ssthresh as u64::MAX, but the window
/// plot opens on cwnd and bytes_in_flight and cannot zoom out past that, so
/// an ssthresh above its top stays off the chart and its labels never appear.
/// The exception is a group that logs neither cwnd nor bytes_in_flight: the
/// plot then opens on every window series, ssthresh included, and a huge
/// ssthresh may widen that one axis.
const Y_AXIS_WIDTH: f32 = 88.0;

/// The layer the view paints on (spec §7). Export reads it back (spec §8).
pub fn layer() -> LayerId {
    LayerId::new(Order::Background, Id::unique("qlog-viewer congestion view"))
}

/// Draws the view in the space left in `ui`, on [`layer`]. Returns the rect
/// it covers and the row of the event whose marker was clicked.
pub fn show(ui: &mut egui::Ui, data: &CongestionData) -> (egui::Rect, Option<u32>) {
    let rect = ui.available_rect_before_wrap();
    let layer = layer();
    claim(ui.ctx(), layer, rect);
    let clicked = ui
        .scope_builder(UiBuilder::new().layer_id(layer).max_rect(rect), |ui| {
            ui.painter().rect_filled(rect, 0.0, ui.visuals().panel_fill);
            plots(ui, data)
        })
        .inner;
    (rect, clicked)
}

/// Tells egui that `layer` covers `rect`: a layer of our own takes input only
/// once egui knows where it is.
pub(crate) fn claim(ctx: &egui::Context, layer: LayerId, rect: Rect) {
    ctx.memory_mut(|m| {
        m.areas_mut().set_state(
            layer,
            egui::AreaState {
                pivot_pos: Some(rect.min),
                pivot: Align2::LEFT_TOP,
                size: Some(rect.size()),
                interactable: true,
                last_became_visible_at: None,
            },
        )
    });
}

type HoverFn = fn(&HoverPosition<'_>) -> Option<String>;

fn plots(ui: &mut egui::Ui, d: &CongestionData) -> Option<u32> {
    if d.unplaced_losses > 0 {
        ui.label(format!(
            "{} packet_lost events could not be placed: no header.packet_number, or no matching packet_sent.",
            d.unplaced_losses
        ));
    }
    let key = data_key(d);
    let link = Id::unique(("qlog-viewer congestion x axis", key));
    let gap = ui.spacing().item_spacing.y;
    let height = ((ui.available_height() - 2.0 * gap) / 3.0).max(60.0);
    let end = x_end(d.end_ms);
    // The three plots, one above the other: a zoom over any of them moves the
    // x range of all three in the same frame.
    let stack = Rect::from_min_size(
        ui.cursor().min,
        egui::vec2(ui.available_width(), 3.0 * height + 2.0 * gap),
    );
    let shift = ui.input(|i| i.modifiers.shift);
    // `scale` are the series the default y range fits.
    let plot = |id: &str, y_label: &str, scale: &[&Series], bytes: bool, hover: HoverFn| {
        let p = Plot::new(id)
            // Left-drag draws a box to zoom into; Shift+left-drag moves the
            // view (see `navigate`); the wheel zooms.
            // Every zoom (wheel, Ctrl/Cmd+wheel, pinch) goes through
            // `navigate`, so none can leave the data; egui_plot's own zoom and
            // axis-drag zoom run after it and are off.
            .allow_drag(false)
            .allow_scroll(false)
            .allow_zoom(false)
            .allow_axis_zoom_drag(false)
            .allow_boxed_zoom(!shift)
            .boxed_zoom_pointer_button(egui::PointerButton::Primary)
            .id(plot_id(id, key))
            .height(height)
            .link_axis(link, [true, false])
            .link_cursor(link, [true, false])
            .legend(Legend::default().position(Corner::LeftTop))
            .x_axis_label("time (ms)")
            .y_axis_label(y_label)
            .y_axis_min_width(Y_AXIS_WIDTH)
            .default_x_bounds(0.0, end)
            .default_y_bounds(0.0, y_top(scale));
        let p = p.label_formatter(hover);
        if bytes {
            p.y_axis_formatter(|mark, range| {
                bytes_label(
                    mark.value,
                    mark.step_size,
                    range.start().abs().max(range.end().abs()),
                )
            })
            .label_formatter(byte_hover)
        } else {
            p
        }
    };

    let markers = [
        ("sent", &d.sent),
        ("acked", &d.acked),
        ("lost", &d.lost),
        ("lost (MTU probe)", &d.lost_mtu),
    ];
    let marker_series = markers.map(|(_, s)| s);
    let y_label = if d.y_is_bytes { "bytes" } else { "packets" };
    let data_hover: HoverFn = if d.y_is_bytes {
        byte_hover
    } else {
        packet_hover
    };
    let clicked = plot(
        "congestion data",
        y_label,
        &marker_series,
        d.y_is_bytes,
        data_hover,
    )
    .show(ui, |pui| {
        navigate(pui, end, y_top(&marker_series), stack);
        bands(pui, d);
        let (lo, hi, max) = window(pui);
        let dots = |name: &str, s: &Series, shape, color: Color32, radius| {
            Points::new(name, s.visible(lo, hi, max))
                .shape(shape)
                .color(color)
                .filled(true)
                .radius(radius)
        };
        pui.points(dots(
            "sent",
            &d.sent,
            MarkerShape::Circle,
            Color32::from_rgb(70, 130, 220),
            1.5,
        ));
        pui.points(dots(
            "acked",
            &d.acked,
            MarkerShape::Circle,
            Color32::from_rgb(60, 170, 90),
            1.5,
        ));
        pui.points(dots(
            "lost",
            &d.lost,
            MarkerShape::Cross,
            Color32::from_rgb(220, 50, 50),
            4.0,
        ));
        pui.points(dots(
            "lost (MTU probe)",
            &d.lost_mtu,
            MarkerShape::Diamond,
            Color32::from_rgb(230, 150, 30),
            4.0,
        ));
        click(pui, plot_id("congestion data", key), &markers)
    })
    .inner;

    let window_series = [&d.cwnd, &d.bytes_in_flight, &d.ssthresh];
    // ssthresh may be u64::MAX ("no threshold yet"): it is drawn, but the
    // plot opens on cwnd and bytes_in_flight, unless both are empty.
    let scale: &[&Series] = if d.cwnd.is_empty() && d.bytes_in_flight.is_empty() {
        &window_series
    } else {
        &window_series[..2]
    };
    plot("congestion window", "bytes", scale, true, byte_hover).show(ui, |pui| {
        navigate(pui, end, y_top(scale), stack);
        bands(pui, d);
        let (lo, hi, max) = window(pui);
        for (name, s) in ["congestion_window", "bytes_in_flight", "ssthresh"]
            .into_iter()
            .zip(window_series)
        {
            pui.line(Line::new(name, s.visible(lo, hi, max)));
        }
    });

    let rtt_series = [&d.min_rtt, &d.smoothed_rtt, &d.latest_rtt, &d.rtt_variance];
    plot("congestion rtt", "ms", &rtt_series, false, ms_hover).show(ui, |pui| {
        navigate(pui, end, y_top(&rtt_series), stack);
        bands(pui, d);
        let (lo, hi, max) = window(pui);
        for (name, s) in ["min_rtt", "smoothed_rtt", "latest_rtt", "rtt_variance"]
            .into_iter()
            .zip(rtt_series)
        {
            pui.line(Line::new(name, s.visible(lo, hi, max)));
        }
    });
    clicked
}

/// The opening x range ends this fraction of the span after the end time.
pub(crate) const X_MARGIN: f64 = 0.02;

/// How much the wheel zooms per point scrolled: egui's own ctrl+scroll speed.
pub(crate) const WHEEL_ZOOM_SPEED: f64 = 1.0 / 200.0;

/// The right edge of the opening x range: the end time and the margin. Times
/// and values come from the file, so a product that overflows stops at the
/// largest finite number, not infinity.
fn x_end(end_ms: f64) -> f64 {
    (end_ms.max(1e-3) * (1.0 + X_MARGIN)).min(f64::MAX)
}

/// The top of the y range a plot opens on: 5% above the highest value of
/// `scale` (at most [`f64::MAX`]); 1 if there is no positive finite value.
fn y_top(scale: &[&Series]) -> f64 {
    let top = scale
        .iter()
        .filter_map(|s| s.y_range())
        .map(|r| r[1])
        .fold(0.0, f64::max);
    if top > 0.0 && top.is_finite() {
        (top * 1.05).min(f64::MAX)
    } else {
        1.0
    }
}

/// Navigation of one plot (spec §6.3), before it is drawn: Shift+left-drag
/// moves the view, the wheel, Ctrl/Cmd+wheel and pinch zoom around the
/// pointer, and the result stays inside the opening view, `0..x_max` by
/// `0..y_top`. A box zoom lands after this and gets the floor and the
/// bounds from the next frame (one frame may be below the floor; it is valid). The plots are linked on x, but one drawn before the zoomed one would
/// take the new x range a frame late, so the x zoom is applied by every plot
/// under a pointer that is over `stack` (the y zoom only by the plot it is over).
fn navigate(pui: &mut PlotUi, x_max: f64, y_top: f64, stack: Rect) {
    let b = pui.plot_bounds();
    let mut x = (b.min()[0], b.max()[0]);
    let mut y = (b.min()[1], b.max()[1]);
    let moved = pui.ctx().input(|i| i.modifiers.shift)
        && pui.response().dragged_by(egui::PointerButton::Primary);
    if moved {
        let d = pui.pointer_coordinate_drag_delta();
        x = (x.0 - f64::from(d.x), x.1 - f64::from(d.x));
        y = (y.0 - f64::from(d.y), y.1 - f64::from(d.y));
    }
    // Ctrl/Cmd+wheel is in `zoom_delta_2d`, not in `smooth_scroll_delta`, so
    // it is not counted twice.
    let (scroll, pinch) = pui
        .ctx()
        .input(|i| (i.smooth_scroll_delta.y, i.zoom_delta_2d()));
    let wheel = (f64::from(scroll) * WHEEL_ZOOM_SPEED).exp();
    let f = (wheel * f64::from(pinch.x), wheel * f64::from(pinch.y));
    let zoomed = f != (1.0, 1.0);
    let pos = pui.ctx().input(|i| i.pointer.hover_pos());
    let over = pui
        .ctx()
        .rect_contains_pointer(pui.response().layer_id, stack);
    if let (true, Some(pos)) = (zoomed && over, pos) {
        let about = |(lo, hi): (f64, f64), c: f64, f: f64| (c - (c - lo) / f, c + (hi - c) / f);
        x = about(x, pui.transform().value_from_position(pos).x, f.0);
        if let (true, Some(at)) = (pui.response().contains_pointer(), pui.pointer_coordinate()) {
            y = about(y, at.y, f.1);
        }
    }
    let (x, y) = (
        zoom_range(x.0, x.1, 0.0, x_max, MIN_X_WIDTH),
        zoom_range(y.0, y.1, 0.0, y_top, MIN_Y_HEIGHT),
    );
    if x != (b.min()[0], b.max()[0]) {
        pui.set_plot_bounds_x(x.0..=x.1);
    }
    if y != (b.min()[1], b.max()[1]) {
        pui.set_plot_bounds_y(y.0..=y.1);
    }
    if moved || zoomed {
        pui.ctx().request_repaint();
    }
}

const UNITS: [(&str, f64); 5] = [
    ("B", 1.0),
    ("kB", 1e3),
    ("MB", 1e6),
    ("GB", 1e9),
    ("TB", 1e12),
];

/// `x` with `decimals` decimals, trailing zeros and a trailing "." trimmed;
/// a result that trims to "-0" is "0".
pub(crate) fn trimmed(x: f64, decimals: usize) -> String {
    let s = format!("{x:.decimals$}");
    let s = if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        s
    };
    if s == "-0" { "0".to_owned() } else { s }
}

/// A byte count as an axis tick label. The unit (B, kB, MB, GB, TB) is the
/// largest one that fits in `range_max`, the largest magnitude on the axis,
/// so all ticks of an axis share it; the decimals come from the tick `step`.
pub(crate) fn bytes_label(value: f64, step: f64, range_max: f64) -> String {
    if !value.is_finite() {
        return String::new();
    }
    let (name, unit) = UNITS
        .iter()
        .rev()
        .find(|(_, u)| *u <= range_max)
        .copied()
        .unwrap_or(UNITS[0]);
    let scaled = step / unit;
    let decimals = (0..=3)
        .find(|d| {
            let x = scaled * 10f64.powi(*d);
            (x - x.round()).abs() < 1e-6
        })
        .unwrap_or(3);
    let n = trimmed(value / unit, decimals as usize);
    if n == "0" { n } else { format!("{n} {name}") }
}

/// A byte count for the hover readout, with 3 significant digits. A value
/// that rounds up to 1000 moves into the next unit.
fn bytes_value(value: f64) -> String {
    if !value.is_finite() {
        return String::new();
    }
    let mut i = UNITS
        .iter()
        .rposition(|(_, u)| *u <= value.abs())
        .unwrap_or(0);
    loop {
        let x = value / UNITS[i].1;
        let decimals = match x.abs() {
            _ if i == 0 => 0, // bytes are whole
            a if a < 9.995 => 2,
            a if a < 99.95 => 1,
            _ => 0,
        };
        let s = trimmed(x, decimals);
        if s.trim_start_matches('-').len() >= 4 && !s.contains('.') && i + 1 < UNITS.len() {
            i += 1;
        } else {
            return format!("{s} {}", UNITS[i].0);
        }
    }
}

/// The hover label of a byte plot.
fn byte_hover(pos: &HoverPosition<'_>) -> Option<String> {
    hover(pos, bytes_value)
}

/// The hover label of the packets plot.
fn packet_hover(pos: &HoverPosition<'_>) -> Option<String> {
    hover(pos, |y| format!("{} packets", y.round()))
}

/// The hover label of the RTT plot.
fn ms_hover(pos: &HoverPosition<'_>) -> Option<String> {
    hover(pos, |y| format!("{y:.2} ms"))
}

/// A hover label: the series name if any, x in ms, y as `value` writes it.
fn hover(pos: &HoverPosition<'_>, value: fn(f64) -> String) -> Option<String> {
    let (name, p) = match pos {
        HoverPosition::NearDataPoint {
            plot_name,
            position,
            ..
        } if !plot_name.is_empty() => (format!("{plot_name}\n"), position),
        HoverPosition::NearDataPoint { position, .. } | HoverPosition::Elsewhere { position } => {
            (String::new(), position)
        }
    };
    Some(format!("{name}x = {:.3} ms\ny = {}", p.x, value(p.y)))
}

/// Identifies a dataset by its content. The plots' ids and the x link group
/// are salted with it, so a different dataset gets fresh plot memory and opens
/// at its default bounds, while the same one keeps its zoom.
fn data_key(d: &CongestionData) -> Id {
    let series = [
        &d.sent,
        &d.acked,
        &d.lost,
        &d.lost_mtu,
        &d.cwnd,
        &d.bytes_in_flight,
        &d.ssthresh,
        &d.min_rtt,
        &d.smoothed_rtt,
        &d.latest_rtt,
        &d.rtt_variance,
    ];
    Id::unique((d.end_ms.to_bits(), series.map(Series::len), d.states.len()))
}

/// The id of the plot called `name` for the dataset with `key`.
fn plot_id(name: &str, key: Id) -> Id {
    Id::unique(("qlog-viewer congestion plot", name, key))
}

/// The narrowest x range `navigate` produces, in ms (spec §6.3, §9.1).
const MIN_X_WIDTH: f64 = 1e-6;
/// The narrowest y range `navigate` produces, in the axis unit (bytes, packets or
/// ms) (spec §6.3, §9.1).
const MIN_Y_HEIGHT: f64 = 1e-6;

/// `lo..hi` made at least `floor` wide, but at least 1e-12 of its centre (above
/// one f64 step there) and at most `min..max`: a narrower range is widened
/// around its centre, then moved inside like [`clamp_range`]. The result is
/// finite and ascending (spec §6.3, §9.1).
pub(crate) fn zoom_range(lo: f64, hi: f64, min: f64, max: f64, floor: f64) -> (f64, f64) {
    if !(lo.is_finite() && hi.is_finite() && lo <= hi) {
        return (min, max);
    }
    let c = lo / 2.0 + hi / 2.0;
    let floor = floor.max(1e-12 * c.abs()).min(max - min);
    if hi - lo < floor {
        let r = clamp_range(c - floor / 2.0, c + floor / 2.0, min, max);
        return if r.0 < r.1 { r } else { (min, max) };
    }
    clamp_range(lo, hi, min, max)
}

/// `lo..hi` moved into `min..max`: shifted back inside with its width kept, or
/// `min..max` itself when it is wider, not finite or not ascending.
pub(crate) fn clamp_range(lo: f64, hi: f64, min: f64, max: f64) -> (f64, f64) {
    let width = hi - lo;
    if !(lo.is_finite() && hi.is_finite() && lo <= hi) || width >= max - min {
        (min, max)
    } else if lo < min {
        (min, min + width)
    } else if hi > max {
        (max - width, max)
    } else {
        (lo, hi)
    }
}

/// The visible x range and the most points to draw: two per pixel column,
/// a block's min and max (spec §7).
fn window(pui: &PlotUi) -> (f64, f64, usize) {
    let b = pui.plot_bounds();
    let px = pui.transform().frame().width().max(1.0) as usize;
    (b.min()[0], b.max()[0], 2 * px)
}

/// congestion_state_updated `new` as labeled background bands (spec §6.3).
/// Only the bands that reach the visible range and are at least one point
/// wide are drawn (spec §7).
fn bands(pui: &mut PlotUi, d: &CongestionData) {
    let (lo, hi, _) = window(pui);
    let point = pui.transform().dvalue_dpos()[0].abs();
    for s in visible_bands(&d.states, lo, hi, point) {
        pui.span(
            Span::new(s.state.as_str(), s.start_ms..=s.end_ms)
                .axis(Axis::X)
                .fill(state_color(&s.state))
                .border_width(0.0)
                .label_align(Align2::LEFT_TOP),
        );
    }
}

/// The `states` that overlap `lo..=hi` and are at least `min_width` wide.
/// Bands are consecutive (`start_ms` and `end_ms` both ascend), so two binary
/// searches find the overlapping run.
fn visible_bands(
    states: &[StateBand],
    lo: f64,
    hi: f64,
    min_width: f64,
) -> impl Iterator<Item = &StateBand> {
    let from = states.partition_point(|s| s.end_ms < lo);
    let to = states.partition_point(|s| s.start_ms <= hi);
    states
        .get(from..to.max(from))
        .unwrap_or_default()
        .iter()
        .filter(move |s| s.end_ms - s.start_ms >= min_width)
}

/// The marker series whose legend entry is not hidden. egui_plot keeps the
/// hidden set by [`ItemId`] of the name an item is drawn with.
fn shown<'a>(markers: &[(&str, &'a Series)], hidden: &ItemIdSet) -> Vec<&'a Series> {
    markers
        .iter()
        .filter(|(name, _)| !hidden.contains(&ItemId::new(name)))
        .map(|&(_, s)| s)
        .collect()
}

/// The row of the visible marker clicked, if the plot `plot` was clicked near
/// one.
fn click(pui: &PlotUi, plot: Id, markers: &[(&str, &Series)]) -> Option<u32> {
    if !pui.response().clicked() {
        return None;
    }
    let pointer = pui.response().interact_pointer_pos()?;
    let t = pui.transform();
    let at = t.value_from_position(pointer);
    let dx = CLICK_RADIUS * t.dvalue_dpos()[0].abs();
    let dist = |p: [f64; 2]| {
        let screen = t.position_from_point(&PlotPoint::new(p[0], p[1]));
        f64::from(screen.distance(pointer))
    };
    let hidden = PlotMemory::load(pui.ctx(), plot).map(|m| m.hidden_items);
    let markers = shown(markers, &hidden.unwrap_or_default());
    pick(&markers, at.x - dx, at.x + dx, dist)
}

/// The row of the nearest marker within [`CLICK_RADIUS`] of the pointer, over
/// all `markers` with x in `lo..=hi`. When markers are decimated this is the
/// raw event nearest to the pointer, not a block (spec §6.3).
fn pick(markers: &[&Series], lo: f64, hi: f64, dist: impl Fn([f64; 2]) -> f64) -> Option<u32> {
    markers
        .iter()
        .filter_map(|s| {
            let i = s.nearest(lo, hi, &dist)?;
            Some((dist(s.pts[i]), s.rows[i]))
        })
        .filter(|&(d, _)| d <= CLICK_RADIUS)
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, row)| row)
}

/// A translucent color per congestion state, the same for the same name.
/// States are free text (quic-events-14 §7.3), so colors are not per meaning.
fn state_color(state: &str) -> Color32 {
    const PALETTE: [(u8, u8, u8); 6] = [
        (90, 140, 230),
        (230, 160, 60),
        (110, 190, 110),
        (200, 90, 160),
        (150, 120, 220),
        (90, 190, 200),
    ];
    // FNV-1a, so the color does not change between runs.
    let hash = state.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    let (r, g, b) = PALETTE[(hash % PALETTE.len() as u64) as usize];
    Color32::from_rgba_unmultiplied(r, g, b, 40)
}

#[cfg(test)]
mod view_tests {
    use super::*;
    use qlog_core::TraceEntry;

    fn data() -> CongestionData {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/edge/congestion.qlog"
        );
        let f = qlog_core::open(std::path::Path::new(path), &Default::default()).unwrap();
        let TraceEntry::Trace(t) = &f.traces[0] else {
            panic!("TraceError")
        };
        qlog_core::congestion::derive(&f, t, 0)
    }

    fn run(ctx: &egui::Context, d: &CongestionData) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        for _ in 0..2 {
            let mut out = ctx.run_ui(input.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    show(ui, d);
                });
            });
            out.textures_delta.clear();
        }
    }

    #[test]
    fn byte_ticks_use_the_unit_of_the_axis_range() {
        assert_eq!(bytes_label(0.0, 1e9, 4.2e9), "0");
        assert_eq!(bytes_label(4e9, 1e9, 4.2e9), "4 GB");
        assert_eq!(bytes_label(1_250_000.0, 250_000.0, 2e6), "1.25 MB");
        assert_eq!(bytes_label(-2000.0, 1000.0, 5000.0), "-2 kB");
        assert_eq!(bytes_label(5e8, 5e8, 1e9), "0.5 GB");
        assert_eq!(bytes_label(5.0, 1.0, 10.0), "5 B");
        assert_eq!(bytes_label(5.0, 1.0, 0.0), "5 B");
        assert_eq!(bytes_label(f64::NAN, 1000.0, 5000.0), "");
        assert_eq!(bytes_label(-1e-9, 1000.0, 5000.0), "0");
    }

    /// Every mark of an egui-style grid: steps s and 10s, a multiple of
    /// 10s carries 10s.
    fn labels(range_max: f64, step: f64, n: u32) -> Vec<(f64, String)> {
        (0..=n)
            .map(|i| {
                let v = f64::from(i) * step;
                let st = if i % 10 == 0 { step * 10.0 } else { step };
                (v, bytes_label(v, st, range_max))
            })
            .collect()
    }

    #[test]
    fn one_axis_never_mixes_byte_units() {
        let l = labels(105_000.0, 1e4, 10);
        assert!(
            l.iter().all(|(v, s)| *v == 0.0 || s.ends_with(" kB")),
            "{l:?}"
        );
        assert_eq!(l[10].1, "100 kB");
        let l = labels(3e8, 1e7, 30);
        assert!(
            l.iter().all(|(v, s)| *v == 0.0 || s.ends_with(" MB")),
            "{l:?}"
        );
        assert_eq!(l[10].1, "100 MB");
    }

    #[test]
    fn a_byte_readout_has_three_significant_digits() {
        assert_eq!(bytes_value(2_733_000_000.0), "2.73 GB");
        assert_eq!(bytes_value(999.0), "999 B");
        assert_eq!(bytes_value(1_500_000.0), "1.5 MB");
    }

    #[test]
    fn every_plot_has_the_same_hover_readout() {
        let near = |name, y| HoverPosition::NearDataPoint {
            plot_name: name,
            position: PlotPoint::new(12.3456, y),
            index: 0,
        };
        let at = |y| HoverPosition::Elsewhere {
            position: PlotPoint::new(12.3456, y),
        };
        assert_eq!(
            byte_hover(&near("cwnd", 2_733_000.0)).as_deref(),
            Some("cwnd\nx = 12.346 ms\ny = 2.73 MB")
        );
        assert_eq!(
            packet_hover(&near("sent", 1234.0)).as_deref(),
            Some("sent\nx = 12.346 ms\ny = 1234 packets")
        );
        assert_eq!(
            ms_hover(&near("min_rtt", 25.0)).as_deref(),
            Some("min_rtt\nx = 12.346 ms\ny = 25.00 ms")
        );
        assert_eq!(
            ms_hover(&at(0.126)).as_deref(),
            Some("x = 12.346 ms\ny = 0.13 ms")
        );
        assert_eq!(
            packet_hover(&at(7.0)).as_deref(),
            Some("x = 12.346 ms\ny = 7 packets")
        );
    }

    #[test]
    fn a_rounded_readout_moves_into_the_next_unit() {
        assert_eq!(bytes_value(999_700.0), "1 MB");
        assert_eq!(bytes_value(999.7), "1 kB");
        assert_eq!(bytes_value(999_600_000.0), "1 GB");
        assert_eq!(bytes_value(-999_700.0), "-1 MB");
        assert_eq!(bytes_value(0.0), "0 B");
        assert_eq!(bytes_value(-0.2), "0 B");
    }

    #[test]
    fn the_three_plots_start_at_the_same_x() {
        let d = data();
        let ctx = egui::Context::default();
        run(&ctx, &d);
        let key = data_key(&d);
        let left = |name: &str| {
            egui_plot::PlotMemory::load(&ctx, plot_id(name, key))
                .expect("plot has memory")
                .transform()
                .frame()
                .left()
        };
        let lefts = [
            left("congestion data"),
            left("congestion window"),
            left("congestion rtt"),
        ];
        assert!(lefts.iter().all(|l| *l == lefts[0]), "{lefts:?}");
    }

    /// The y range a plot of `d` opens on.
    fn opening_y(d: &CongestionData, plot: &str) -> [f64; 2] {
        let ctx = egui::Context::default();
        run(&ctx, d);
        let mem =
            egui_plot::PlotMemory::load(&ctx, plot_id(plot, data_key(d))).expect("plot has memory");
        [mem.bounds().min()[1], mem.bounds().max()[1]]
    }

    fn series(y: &[f64]) -> Series {
        Series::new(
            y.iter().enumerate().map(|(i, y)| [i as f64, *y]).collect(),
            (0..y.len() as u32).collect(),
        )
    }

    #[test]
    fn a_metric_logged_after_the_last_packet_does_not_stretch_the_y_axis() {
        let events = |late: &str| {
            format!(
                r#"{{"file_schema": "urn:ietf:params:qlog:file:contained", "serialization_format": "application/qlog+json", "traces": [{{"event_schemas": ["urn:ietf:params:qlog:events:quic"], "events": [
                {{"time": 0, "name": "quic:packet_sent", "data": {{"header": {{"packet_type": "1RTT", "packet_number": 0}}, "raw": {{"length": 10}}}}}},
                {{"time": 1, "name": "quic:recovery_metrics_updated", "data": {{"congestion_window": 10000}}}},
                {{"time": 5, "name": "quic:packet_sent", "data": {{"header": {{"packet_type": "1RTT", "packet_number": 1}}, "raw": {{"length": 10}}}}}}
                {late}]}}]}}"#
            )
        };
        let derive = |late: &str| {
            let f = qlog_core::load_bytes(events(late).into_bytes()).unwrap();
            let TraceEntry::Trace(t) = &f.traces[0] else {
                panic!("TraceError")
            };
            qlog_core::congestion::derive(&f, t, 0)
        };
        let plain = derive("");
        let late = derive(
            r#", {"time": 9, "name": "quic:recovery_metrics_updated", "data": {"congestion_window": 500000}}"#,
        );
        let y = opening_y(&plain, "congestion window");
        assert!((y[1] - 10_500.0).abs() < 1.0, "{y:?}");
        assert_eq!(opening_y(&late, "congestion window"), y);
    }

    #[test]
    fn the_window_plot_opens_on_cwnd_and_bytes_in_flight_not_ssthresh() {
        let mut d = data();
        d.cwnd = series(&[10_000.0, 100_000.0]);
        d.bytes_in_flight = series(&[50_000.0]);
        d.ssthresh = series(&[u64::MAX as f64]);
        let y = opening_y(&d, "congestion window");
        assert!((y[1] - 105_000.0).abs() < 1.0, "{y:?}");

        // Without cwnd and bytes_in_flight, ssthresh is all there is.
        d.cwnd = series(&[]);
        d.bytes_in_flight = series(&[]);
        d.ssthresh = series(&[200_000.0]);
        let y = opening_y(&d, "congestion window");
        assert!((y[1] - 210_000.0).abs() < 1.0, "{y:?}");
    }

    #[test]
    fn a_new_dataset_opens_at_its_default_bounds() {
        let a = data();
        let mut b = data();
        b.end_ms = a.end_ms * 3.0 + 7.0;
        assert_ne!(data_key(&a), data_key(&b));
        assert_eq!(data_key(&a), data_key(&data()));

        let ctx = egui::Context::default();
        run(&ctx, &a);
        // Zoom A's data plot somewhere else.
        let id_a = plot_id("congestion data", data_key(&a));
        let mut mem = egui_plot::PlotMemory::load(&ctx, id_a).expect("A's plot has memory");
        mem.auto_bounds = egui::Vec2b::FALSE;
        mem.set_bounds(egui_plot::PlotBounds::from_min_max([5.0, 5.0], [6.0, 6.0]));
        mem.store(&ctx, id_a);
        run(&ctx, &b);
        let id_b = plot_id("congestion data", data_key(&b));
        assert_ne!(id_a, id_b);
        let mem = egui_plot::PlotMemory::load(&ctx, id_b).expect("B's plot has memory");
        let x = [mem.bounds().min()[0], mem.bounds().max()[0]];
        assert_eq!(x[0], 0.0);
        assert!(
            (x[1] - b.end_ms * 1.02).abs() < 1e-6,
            "{x:?} vs {}",
            b.end_ms
        );
    }

    /// Runs the view for `frames` frames, 0.1 s apart. `events` are one list per frame; `shift` is held in all of them.
    fn run_with(
        ctx: &egui::Context,
        d: &CongestionData,
        frames: u32,
        shift: bool,
        mut events: Vec<Vec<egui::Event>>,
    ) {
        for i in 0..frames {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                time: Some(ctx.input(|i| i.time) + 0.1),
                events: events
                    .get_mut(i as usize)
                    .map(std::mem::take)
                    .unwrap_or_default(),
                ..Default::default()
            };
            let input = if i == 0 {
                let mut input = input;
                input.events.insert(
                    0,
                    egui::Event::ModifiersChanged(egui::Modifiers {
                        shift,
                        ..Default::default()
                    }),
                );
                input
            } else {
                input
            };
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    show(ui, d);
                });
            });
            out.textures_delta.clear();
        }
    }

    /// The bounds of the plot called `plot`, as `[x_lo, x_hi, y_lo, y_hi]`.
    fn bounds_of(ctx: &egui::Context, d: &CongestionData, plot: &str) -> [f64; 4] {
        let mem =
            egui_plot::PlotMemory::load(ctx, plot_id(plot, data_key(d))).expect("plot has memory");
        let b = mem.bounds();
        [b.min()[0], b.max()[0], b.min()[1], b.max()[1]]
    }

    /// The middle of the data plot's frame, and a context that has shown `d`.
    fn opened(d: &CongestionData) -> (egui::Context, egui::Pos2) {
        let ctx = egui::Context::default();
        run(&ctx, d);
        let mem = egui_plot::PlotMemory::load(&ctx, plot_id("congestion data", data_key(d)))
            .expect("plot has memory");
        let at = mem.transform().frame().center();
        (ctx, at)
    }

    fn wheel(y: f32) -> egui::Event {
        egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, y),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: Default::default(),
        }
    }

    fn drag(from: egui::Pos2, to: egui::Pos2, shift: bool) -> Vec<Vec<egui::Event>> {
        let modifiers = egui::Modifiers {
            shift,
            ..Default::default()
        };
        let button = |pressed| egui::Event::PointerButton {
            pos: if pressed { from } else { to },
            button: egui::PointerButton::Primary,
            pressed,
            modifiers,
        };
        vec![
            vec![egui::Event::PointerMoved(from), button(true)],
            vec![egui::Event::PointerMoved(from + (to - from) * 0.5)],
            vec![egui::Event::PointerMoved(to)],
            vec![button(false)],
        ]
    }

    #[test]
    fn huge_times_and_rtts_keep_every_bound_finite() {
        let mut d = data();
        d.end_ms = 1.79e308;
        d.min_rtt = series(&[1.75e308]);
        d.cwnd = series(&[1.75e308]);
        // The bounds the plots open on and clamp to.
        assert!(x_end(d.end_ms).is_finite() && x_end(d.end_ms) > 1.7e308);
        assert!(y_top(&[&d.min_rtt]).is_finite() && y_top(&[&d.min_rtt]) > 1.7e308);
        assert!(clamp_range(0.0, 1e308, 0.0, x_end(d.end_ms)).1.is_finite());
        let (ctx, at) = opened(&d);
        for step in 0..3 {
            for plot in ["congestion data", "congestion window", "congestion rtt"] {
                let b = bounds_of(&ctx, &d, plot);
                assert!(b.iter().all(|v| v.is_finite()), "step {step} {plot}: {b:?}");
            }
            // Zoom in, then out, with the pointer over the plots.
            let y = if step == 0 { 300.0 } else { -300.0 };
            run_with(
                &ctx,
                &d,
                3,
                false,
                vec![vec![egui::Event::PointerMoved(at), wheel(y)]],
            );
        }
        let b = bounds_of(&ctx, &d, "congestion rtt");
        assert!(b[1] > 1e308 && b[3] > 1e308, "{b:?}");
    }

    /// Wheel `per_step` on the plot at `at`, 60 frames in then 60 out; every frame of every plot must have a finite, ascending range of finite width, and the view must end on the opening one.
    fn zoom_to_the_floor_and_back(mut d: CongestionData, end_ms: f64) {
        d.end_ms = end_ms;
        let (ctx, at) = opened(&d);
        let open = bounds_of(&ctx, &d, "congestion rtt");
        for sign in [1.0_f32, -1.0] {
            for i in 0..60 {
                let ev = egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, 300.0 * sign),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Wheel,
                    modifiers: Default::default(),
                };
                run_with(
                    &ctx,
                    &d,
                    1,
                    false,
                    vec![vec![egui::Event::PointerMoved(at), ev]],
                );
                for plot in ["congestion data", "congestion window", "congestion rtt"] {
                    let b = bounds_of(&ctx, &d, plot);
                    assert!(
                        b.iter().all(|v| v.is_finite())
                            && b[0] < b[1]
                            && b[2] < b[3]
                            && (b[1] - b[0]).is_finite()
                            && (b[3] - b[2]).is_finite(),
                        "{plot} step {i} sign {sign}: {b:?}"
                    );
                }
            }
        }
        run_with(
            &ctx,
            &d,
            30,
            false,
            vec![vec![egui::Event::PointerMoved(at), wheel(-5000.0)]],
        );
        let b = bounds_of(&ctx, &d, "congestion rtt");
        for (got, want) in b.iter().zip(open) {
            assert!(
                (got - want).abs() <= want.abs() * 1e-9 + 1e-9,
                "{b:?} vs {open:?}"
            );
        }
    }

    #[test]
    fn the_wheel_cannot_zoom_to_a_zero_width_range() {
        let d = data();
        let end = d.end_ms;
        zoom_to_the_floor_and_back(d, end);
    }

    #[test]
    fn the_wheel_floor_holds_for_a_late_end_time() {
        zoom_to_the_floor_and_back(data(), 2e12);
    }

    #[test]
    fn the_wheel_floor_holds_for_the_largest_end_time() {
        zoom_to_the_floor_and_back(data(), 1.79e308);
    }

    #[test]
    fn a_y_only_zoom_keeps_a_valid_y_range_at_the_floor() {
        // Only the window group, with a huge y: the x floor cannot rescue y.
        let mut d = data();
        d.cwnd = series(&[]);
        d.bytes_in_flight = series(&[]);
        d.ssthresh = series(&[1.8446744073709552e19]);
        let (ctx, _) = opened(&d);
        let at = egui_plot::PlotMemory::load(&ctx, plot_id("congestion window", data_key(&d)))
            .expect("plot has memory")
            .transform()
            .frame()
            .center();
        let open = bounds_of(&ctx, &d, "congestion window");
        // Ctrl+Alt is egui's vertical scroll modifier: the wheel zooms y only.
        let vertical = egui::Modifiers {
            ctrl: true,
            alt: true,
            command: true,
            ..Default::default()
        };
        for sign in [1.0_f32, -1.0] {
            for i in 0..80 {
                let ev = egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, 300.0 * sign),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Wheel,
                    modifiers: vertical,
                };
                let frame = vec![
                    egui::Event::ModifiersChanged(vertical),
                    egui::Event::PointerMoved(at),
                    ev,
                ];
                run_with(&ctx, &d, 1, false, vec![frame]);
                let b = bounds_of(&ctx, &d, "congestion window");
                assert!(
                    b.iter().all(|v| v.is_finite()) && b[2] < b[3] && (b[3] - b[2]).is_finite(),
                    "step {i} sign {sign}: {b:?}"
                );
            }
        }
        let frame = vec![
            egui::Event::ModifiersChanged(vertical),
            egui::Event::PointerMoved(at),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -5000.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel,
                modifiers: vertical,
            },
        ];
        run_with(&ctx, &d, 30, false, vec![frame]);
        let b = bounds_of(&ctx, &d, "congestion window");
        assert!(
            (b[3] - open[3]).abs() <= open[3] * 1e-9,
            "{b:?} vs {open:?}"
        );
    }

    #[test]
    fn a_tiny_box_zoom_is_widened_to_the_floor() {
        let d = data();
        let (ctx, at) = opened(&d);
        // Zoom to the floor with the wheel, then draw a real box a few points wide.
        run_with(
            &ctx,
            &d,
            60,
            false,
            (0..60)
                .map(|_| vec![egui::Event::PointerMoved(at), wheel(300.0)])
                .collect(),
        );
        run_with(
            &ctx,
            &d,
            5,
            false,
            drag(at, at + egui::vec2(12.0, 12.0), false),
        );
        for plot in ["congestion data", "congestion window", "congestion rtt"] {
            let b = bounds_of(&ctx, &d, plot);
            assert!(
                b.iter().all(|v| v.is_finite()) && b[0] < b[1] && b[2] < b[3],
                "{plot}: {b:?}"
            );
            assert!(b[1] - b[0] >= MIN_X_WIDTH * 0.999, "{plot}: {b:?}");
        }
        let b = bounds_of(&ctx, &d, "congestion data");
        assert!(b[3] - b[2] >= MIN_Y_HEIGHT * 0.999, "{b:?}");
    }

    #[test]
    fn the_floor_widens_around_the_centre_and_stays_inside() {
        assert_eq!(zoom_range(5.0, 5.0, 0.0, 10.0, 2.0), (4.0, 6.0));
        assert_eq!(zoom_range(0.0, 0.0, 0.0, 10.0, 2.0), (0.0, 2.0));
        assert_eq!(zoom_range(10.0, 10.0, 0.0, 10.0, 2.0), (8.0, 10.0));
        assert_eq!(zoom_range(1.0, 1.0, 0.0, 1.0, 2.0), (0.0, 1.0));
        let (lo, hi) = zoom_range(1e300, 1e300, 0.0, f64::MAX, 1e-6);
        assert!(lo < hi && (hi - lo).is_finite());
        assert_eq!(zoom_range(0.0, 0.0, 0.0, 5e-324, 1e-6), (0.0, 5e-324));
    }

    #[test]
    fn the_view_opens_with_a_2_percent_margin_after_the_end() {
        let d = data();
        let (ctx, _) = opened(&d);
        for plot in ["congestion data", "congestion window", "congestion rtt"] {
            let b = bounds_of(&ctx, &d, plot);
            assert_eq!(b[0], 0.0, "{plot}");
            assert!((b[1] - d.end_ms * 1.02).abs() < 1e-9, "{plot}: {b:?}");
        }
    }

    #[test]
    fn clamp_range_keeps_a_range_on_the_data() {
        assert_eq!(clamp_range(2.0, 5.0, 0.0, 10.0), (2.0, 5.0));
        assert_eq!(clamp_range(0.0, 10.0, 0.0, 10.0), (0.0, 10.0));
        // Past the right edge: shifted left, same width.
        assert_eq!(clamp_range(8.0, 12.0, 0.0, 10.0), (6.0, 10.0));
        // Past the left edge: shifted right, same width.
        assert_eq!(clamp_range(-3.0, 1.0, 0.0, 10.0), (0.0, 4.0));
        // Wider than the data: the data.
        assert_eq!(clamp_range(-1.0, 11.0, 0.0, 10.0), (0.0, 10.0));
        assert_eq!(clamp_range(-100.0, 5.0, 0.0, 10.0), (0.0, 10.0));
        // Not a range: the data.
        for (lo, hi) in [
            (f64::NAN, 5.0),
            (1.0, f64::NAN),
            (f64::NEG_INFINITY, 5.0),
            (1.0, f64::INFINITY),
            (5.0, 1.0),
        ] {
            assert_eq!(clamp_range(lo, hi, 0.0, 10.0), (0.0, 10.0), "{lo} {hi}");
        }
    }

    #[test]
    fn bounds_outside_the_data_come_back_in_a_frame() {
        let d = data();
        let (ctx, _) = opened(&d);
        let id = plot_id("congestion data", data_key(&d));
        let open = bounds_of(&ctx, &d, "congestion data");
        let mut mem = egui_plot::PlotMemory::load(&ctx, id).expect("plot has memory");
        mem.auto_bounds = egui::Vec2b::FALSE;
        mem.set_bounds(egui_plot::PlotBounds::from_min_max(
            [-50.0, -1e6],
            [open[1] - 1.0, open[3] - 1.0],
        ));
        mem.store(&ctx, id);
        run_with(&ctx, &d, 2, false, vec![]);
        let b = bounds_of(&ctx, &d, "congestion data");
        assert!(b[0] >= 0.0 && b[1] <= open[1] + 1e-9, "{b:?}");
        assert!(b[2] >= 0.0 && b[3] <= open[3] + 1e-9, "{b:?}");
    }

    #[test]
    fn the_wheel_zooms_around_the_pointer_and_never_past_the_opening_view() {
        let d = data();
        let (ctx, at) = opened(&d);
        let open = bounds_of(&ctx, &d, "congestion data");
        let mut events = vec![vec![egui::Event::PointerMoved(at), wheel(300.0)]];
        run_with(&ctx, &d, 8, false, std::mem::take(&mut events));
        let b = bounds_of(&ctx, &d, "congestion data");
        assert!(b[1] - b[0] < (open[1] - open[0]) * 0.8, "{b:?}");
        assert!(b[0] > 0.0 && b[1] < open[1], "{b:?}");
        // Wheel the other way, a lot: back at the opening view, not beyond.
        run_with(
            &ctx,
            &d,
            20,
            false,
            vec![vec![egui::Event::PointerMoved(at), wheel(-5000.0)]],
        );
        let b = bounds_of(&ctx, &d, "congestion data");
        for (got, want) in b.iter().zip(open) {
            assert!((got - want).abs() < 1e-6, "{b:?} vs {open:?}");
        }
    }

    #[test]
    fn plain_drag_zooms_a_box_and_shift_drag_moves_the_view() {
        let d = data();
        let (ctx, at) = opened(&d);
        let open = bounds_of(&ctx, &d, "congestion data");
        // Zoom into the right half with a box first.
        let a = at + egui::vec2(0.0, -20.0);
        run_with(
            &ctx,
            &d,
            5,
            false,
            drag(a, a + egui::vec2(100.0, 40.0), false),
        );
        let boxed = bounds_of(&ctx, &d, "congestion data");
        assert!(boxed[1] - boxed[0] < (open[1] - open[0]) * 0.5, "{boxed:?}");
        assert!(boxed[2] > open[2] || boxed[3] < open[3], "{boxed:?}");
        // Plain drag does not move a view: drag again would zoom, so check the
        // shifted one only: it keeps the width and moves the view left.
        run_with(
            &ctx,
            &d,
            5,
            true,
            drag(at, at + egui::vec2(60.0, 0.0), true),
        );
        let moved = bounds_of(&ctx, &d, "congestion data");
        let width = |b: [f64; 4]| b[1] - b[0];
        assert!(
            (width(moved) - width(boxed)).abs() < 1e-6,
            "{moved:?} {boxed:?}"
        );
        assert!(moved[0] < boxed[0] - 1e-6, "{moved:?} {boxed:?}");
        // Dragging far right stops at the left edge of the data.
        run_with(
            &ctx,
            &d,
            5,
            true,
            drag(at, at + egui::vec2(5000.0, 0.0), true),
        );
        let edge = bounds_of(&ctx, &d, "congestion data");
        assert!(
            edge[0] >= 0.0 && (width(edge) - width(boxed)).abs() < 1e-6,
            "{edge:?}"
        );
    }

    #[test]
    fn a_click_without_a_drag_still_selects_a_marker() {
        let d = data();
        let (ctx, _) = opened(&d);
        let mem = egui_plot::PlotMemory::load(&ctx, plot_id("congestion data", data_key(&d)))
            .expect("plot has memory");
        // The last one: the legend covers the top left of the plot.
        let n = d.sent.len() - 1;
        let m = d.sent.pts[n];
        let at = mem
            .transform()
            .position_from_point(&PlotPoint::new(m[0], m[1]));
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let frames = [
            vec![egui::Event::PointerMoved(at)],
            vec![egui::Event::PointerMoved(at), button(true)],
            vec![egui::Event::PointerMoved(at), button(false)],
            vec![],
        ];
        let mut got = None;
        for events in frames {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                time: Some(ctx.input(|i| i.time) + 0.1),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    got = got.or(show(ui, &d).1);
                });
            });
            out.textures_delta.clear();
        }
        assert_eq!(got, Some(d.sent.rows[n]));
    }

    #[test]
    fn plain_scroll_does_not_pan() {
        let d = data();
        let (ctx, at) = opened(&d);
        // Zoom in on the wheel, then see that the view only changes in width.
        run_with(
            &ctx,
            &d,
            8,
            false,
            vec![vec![egui::Event::PointerMoved(at), wheel(300.0)]],
        );
        let z = bounds_of(&ctx, &d, "congestion data");
        let centre = |b: [f64; 4]| (b[0] + b[1]) / 2.0;
        // The pointer is in the middle of the plot: the middle stays.
        let open = 0.0..=d.end_ms * 1.02;
        assert!(
            (centre(z) - (open.end() / 2.0)).abs() < open.end() * 0.05,
            "{z:?}"
        );
        // A sideways wheel does nothing.
        let sideways = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(200.0, 0.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: Default::default(),
        };
        run_with(
            &ctx,
            &d,
            8,
            false,
            vec![vec![egui::Event::PointerMoved(at), sideways]],
        );
        assert_eq!(bounds_of(&ctx, &d, "congestion data"), z);
    }

    #[test]
    fn a_click_skips_markers_hidden_in_the_legend() {
        let sent = Series::new(vec![[4.0, 0.0]], vec![1]);
        let lost = Series::new(vec![[0.0, 0.0]], vec![9]);
        let named = [("sent", &sent), ("lost", &lost)];
        let at = |p: [f64; 2]| (p[0] - 1.0).abs() + p[1].abs();
        let pick_with =
            |hidden: &egui_plot::ItemIdSet| pick(&shown(&named, hidden), -100.0, 100.0, at);
        // `lost` is nearer (1) than `sent` (3), both within the radius.
        assert_eq!(pick_with(&Default::default()), Some(9));
        let hidden: egui_plot::ItemIdSet = [egui_plot::ItemId::new("lost")].into_iter().collect();
        assert_eq!(pick_with(&hidden), Some(1));
    }

    #[test]
    fn only_bands_that_reach_the_screen_are_drawn() {
        let band = |start_ms: f64, end_ms: f64| qlog_core::congestion::StateBand {
            start_ms,
            end_ms,
            state: String::new(),
            row: 0,
        };
        let bands = [
            band(0.0, 10.0),  // before the window
            band(10.0, 20.0), // crosses the left edge
            band(20.0, 20.4), // narrower than one point
            band(20.4, 30.0), // inside
            band(30.0, 40.0), // crosses the right edge
            band(40.0, 50.0), // after the window
        ];
        // The window is 15..=35 and one point is 0.5 ms.
        let kept: Vec<f64> = visible_bands(&bands, 15.0, 35.0, 0.5)
            .map(|b| b.start_ms)
            .collect();
        assert_eq!(kept, [10.0, 20.4, 30.0]);
    }

    /// Every plot shows the same x range, inside `0..=end * 1.02`.
    fn assert_aligned(ctx: &egui::Context, d: &CongestionData, what: &str) {
        let b = ["congestion data", "congestion window", "congestion rtt"]
            .map(|p| bounds_of(ctx, d, p));
        for b in b {
            assert!(
                b[0] >= -1e-9 && b[1] <= d.end_ms * 1.02 + 1e-9,
                "{what}: {b:?}"
            );
        }
        assert!(
            b.iter().all(|x| x[0] == b[0][0] && x[1] == b[0][1]),
            "{what}: {b:?}"
        );
    }

    /// The middle of the rtt plot's frame.
    fn rtt_centre(ctx: &egui::Context, d: &CongestionData) -> egui::Pos2 {
        egui_plot::PlotMemory::load(ctx, plot_id("congestion rtt", data_key(d)))
            .expect("plot has memory")
            .transform()
            .frame()
            .center()
    }

    /// `per_frame` is sent on every frame over the rtt plot; no frame may leave the data or the plots apart.
    fn gesture_stays_aligned(per_frame: impl Fn() -> Vec<egui::Event>, frames: u32) {
        let d = data();
        let (ctx, _) = opened(&d);
        let at = rtt_centre(&ctx, &d);
        for i in 0..frames {
            let mut ev = vec![egui::Event::PointerMoved(at)];
            ev.extend(per_frame());
            run_with(&ctx, &d, 1, false, vec![ev]);
            assert_aligned(&ctx, &d, &format!("frame {i}"));
        }
        run_with(&ctx, &d, 3, false, vec![]);
        assert_aligned(&ctx, &d, "after");
    }

    #[test]
    fn a_pinch_out_at_the_opening_view_stays_on_the_data_and_aligned() {
        gesture_stays_aligned(|| vec![egui::Event::Zoom(0.9)], 12);
    }

    #[test]
    fn a_pinch_in_then_out_stays_on_the_data_and_aligned() {
        let d = data();
        let (ctx, _) = opened(&d);
        let at = rtt_centre(&ctx, &d);
        let open = bounds_of(&ctx, &d, "congestion rtt");
        for (i, z) in [1.15_f32; 6].into_iter().chain([0.8_f32; 30]).enumerate() {
            run_with(
                &ctx,
                &d,
                1,
                false,
                vec![vec![egui::Event::PointerMoved(at), egui::Event::Zoom(z)]],
            );
            assert_aligned(&ctx, &d, "pinch");
            if i == 5 {
                // The pinch in did zoom in: 1.15^6 is about 2.3.
                let b = bounds_of(&ctx, &d, "congestion rtt");
                assert!(b[1] - b[0] < (open[1] - open[0]) * 0.8, "{b:?} vs {open:?}");
            }
        }
        let b = bounds_of(&ctx, &d, "congestion rtt");
        assert!(
            (b[0] - open[0]).abs() < 1e-6 && (b[1] - open[1]).abs() < 1e-6,
            "{b:?}"
        );
    }

    #[test]
    fn ctrl_wheel_zooms_once_and_stays_on_the_data_and_aligned() {
        // Zoom out at the opening view: nothing may leave the data.
        gesture_stays_aligned(
            || {
                vec![egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, -60.0),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Wheel,
                    modifiers: egui::Modifiers::COMMAND,
                }]
            },
            12,
        );
        // Zoom in: the view narrows, and by the zoom only, not zoom plus scroll.
        let d = data();
        let (ctx, _) = opened(&d);
        let at = rtt_centre(&ctx, &d);
        let open = bounds_of(&ctx, &d, "congestion rtt");
        let ev = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, 40.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::COMMAND,
        };
        run_with(
            &ctx,
            &d,
            1,
            false,
            vec![vec![egui::Event::PointerMoved(at), ev]],
        );
        assert_aligned(&ctx, &d, "ctrl+wheel in");
        // egui smooths a wheel over frames: let all of it arrive.
        run_with(&ctx, &d, 60, false, vec![]);
        let b = bounds_of(&ctx, &d, "congestion rtt");
        // The factor is 1 / exp(40 / 200), once: not squared by a second
        // source of the same zoom.
        let want = (-40.0_f64 / 200.0).exp();
        let got = (b[1] - b[0]) / (open[1] - open[0]);
        assert!((got - want).abs() < 0.005, "{got} vs {want}: {b:?}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use qlog_core::TraceEntry;

    fn data() -> CongestionData {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/edge/congestion.qlog"
        );
        let f = qlog_core::open(std::path::Path::new(path), &Default::default()).unwrap();
        let TraceEntry::Trace(t) = &f.traces[0] else {
            panic!("TraceError")
        };
        qlog_core::congestion::derive(&f, t, 0)
    }

    #[test]
    fn pick_takes_the_nearest_marker_within_the_radius() {
        let sent = Series::new(vec![[0.0, 0.0], [10.0, 0.0]], vec![1, 2]);
        let lost = Series::new(vec![[4.0, 0.0]], vec![9]);
        let markers = [&sent, &lost];
        // Screen distance = data distance here.
        let at = |x: f64| move |p: [f64; 2]| (p[0] - x).abs() + p[1].abs();
        assert_eq!(pick(&markers, -100.0, 100.0, at(3.0)), Some(9));
        assert_eq!(pick(&markers, -100.0, 100.0, at(9.0)), Some(2));
        // Nothing within CLICK_RADIUS.
        assert_eq!(pick(&markers, -100.0, 100.0, at(30.0)), None);
        // Only the window counts.
        assert_eq!(pick(&markers, 5.0, 100.0, at(4.0)), Some(2));
    }

    #[test]
    fn state_colors_are_stable_and_translucent() {
        assert_eq!(state_color("recovery"), state_color("recovery"));
        assert_ne!(state_color("recovery"), state_color("slow_start"));
        assert!(state_color("65539").a() < 255);
    }

    #[test]
    fn the_view_paints_on_its_own_layer() {
        let d = data();
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        let mut shapes = Vec::new();
        let mut rect = egui::Rect::NOTHING;
        // Two passes: egui_plot lays out on the first.
        for _ in 0..2 {
            let mut out = ctx.run_ui(input.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    rect = show(ui, &d).0;
                });
                // Read back as export does (spec §8), at the end of the pass.
                shapes = ui.ctx().graphics(|g| {
                    g.get(layer())
                        .map(|l| l.all_entries().cloned().collect::<Vec<_>>())
                        .unwrap_or_default()
                });
            });
            out.textures_delta.clear();
        }
        assert!(rect.width() > 700.0 && rect.height() > 500.0, "{rect:?}");
        // The view's layer paints after (above) the panels' background layer.
        let order: Vec<LayerId> = ctx.memory(|m| m.layer_ids().collect());
        let at = |l: LayerId| order.iter().position(|&x| x == l);
        assert!(at(layer()) > at(LayerId::background()), "{order:?}");
        // Background, three plots with their axes, legends, markers and lines.
        assert!(
            shapes.len() > 30,
            "{} shapes on the view's layer",
            shapes.len()
        );
        let svg = crate::export::svg(&shapes, rect);
        assert!(svg.contains(">time (ms)</tspan>"), "no axis label");
        assert!(
            svg.contains(">congestion_window</tspan>"),
            "no legend entry"
        );
        assert!(svg.matches("<path").count() > 3, "no lines");
    }
}
