//! The congestion / RTT view (spec §6.3): three plots with linked x axes,
//! painted on the view's own layer so that export can read them back (spec §7,
//! §8).

use egui::{Align2, Color32, Id, LayerId, Order, UiBuilder};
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
/// labels are narrower. Some stacks log ssthresh as u64::MAX and the window
/// plot opens on cwnd and bytes_in_flight, so huge labels only appear when
/// zoomed far out, where egui_plot may widen that one axis.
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
    // A layer of our own takes input only once egui knows where it is.
    ui.ctx().memory_mut(|m| {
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
    let clicked = ui
        .scope_builder(UiBuilder::new().layer_id(layer).max_rect(rect), |ui| {
            ui.painter().rect_filled(rect, 0.0, ui.visuals().panel_fill);
            plots(ui, data)
        })
        .inner;
    (rect, clicked)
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
    let end = d.end_ms.max(1e-3);
    // `scale` are the series the default y range fits.
    let plot = |id: &str, y_label: &str, scale: &[&Series], bytes: bool, hover: HoverFn| {
        let top = scale
            .iter()
            .filter_map(|s| s.y_range())
            .map(|r| r[1])
            .fold(0.0, f64::max);
        let p = Plot::new(id)
            .id(plot_id(id, key))
            .height(height)
            .link_axis(link, [true, false])
            .link_cursor(link, [true, false])
            .legend(Legend::default().position(Corner::LeftTop))
            .x_axis_label("time (ms)")
            .y_axis_label(y_label)
            .y_axis_min_width(Y_AXIS_WIDTH)
            .default_x_bounds(0.0, end)
            .default_y_bounds(0.0, if top > 0.0 { top * 1.05 } else { 1.0 });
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

const UNITS: [(&str, f64); 5] = [
    ("B", 1.0),
    ("kB", 1e3),
    ("MB", 1e6),
    ("GB", 1e9),
    ("TB", 1e12),
];

/// `x` with `decimals` decimals, trailing zeros and a trailing "." trimmed;
/// a result that trims to "-0" is "0".
fn trimmed(x: f64, decimals: usize) -> String {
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
fn bytes_label(value: f64, step: f64, range_max: f64) -> String {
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
        assert!((x[1] - b.end_ms).abs() < 1e-6, "{x:?} vs {}", b.end_ms);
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
