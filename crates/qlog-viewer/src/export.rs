//! Export (spec §8): SVG from the shapes on a view's layer, PNG from a
//! screenshot cropped to the view.

use std::fmt::Write;
use std::path::Path;

use egui::emath::TSTransform;
use egui::epaint::{ClippedShape, ColorMode, Mesh, PathStroke, Shape, TextShape, TextureId};
use egui::{Color32, ColorImage, FontFamily, Pos2, Rect};

/// Converts the shapes of a view's layer to an SVG document whose view box is
/// `view`. Shapes are written in paint order; each run of shapes with one
/// clip rect shares a `<clipPath>` (spec §8).
pub fn svg(shapes: &[ClippedShape], view: Rect) -> String {
    let mut out = String::new();
    // No view to export (not finite, or no area): a valid empty SVG.
    if !(finite_rect(view) && view.width() > 0.0 && view.height() > 0.0) {
        out.push_str(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"0\" height=\"0\" viewBox=\"0 0 0 0\">\n</svg>\n",
        );
        return out;
    }
    let _ = writeln!(
        out,
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{w:.2}" height="{h:.2}" viewBox="{x:.2} {y:.2} {w:.2} {h:.2}">"#,
        x = view.min.x,
        y = view.min.y,
        w = view.width(),
        h = view.height(),
    );
    let mut clips: Vec<Rect> = Vec::new();
    let mut open: Option<usize> = None;
    for cs in shapes {
        let clip = cs.clip_rect.intersect(view);
        let t = cs.transform_after_tessellation;
        // Nothing of this shape can show: its clip is empty (`Rect::NOTHING`
        // intersects to infinities) or its transform is not a number.
        if !(finite_rect(clip) && clip.width() > 0.0 && clip.height() > 0.0)
            || !fin(&[t.translation.x, t.translation.y, t.scaling])
        {
            continue;
        }
        let id = match clips.iter().position(|r| *r == clip) {
            Some(id) => id,
            None => {
                clips.push(clip);
                let id = clips.len() - 1;
                let _ = writeln!(
                    out,
                    r#"<defs><clipPath id="c{id}"><rect x="{:.2}" y="{:.2}" width="{:.2}" height="{:.2}"/></clipPath></defs>"#,
                    clip.min.x,
                    clip.min.y,
                    clip.width(),
                    clip.height(),
                );
                id
            }
        };
        if open != Some(id) {
            if open.is_some() {
                out.push_str("</g>\n");
            }
            let _ = writeln!(out, r#"<g clip-path="url(#c{id})">"#);
            open = Some(id);
        }
        // A transform applied after tessellation (a popup scaling in, say)
        // becomes an SVG transform: scale, then translate.
        if t == TSTransform::IDENTITY {
            shape(&mut out, &cs.shape);
        } else {
            let _ = writeln!(
                out,
                r#"<g transform="translate({:.2} {:.2}) scale({:.4})">"#,
                t.translation.x, t.translation.y, t.scaling
            );
            shape(&mut out, &cs.shape);
            out.push_str("</g>\n");
        }
    }
    if open.is_some() {
        out.push_str("</g>\n");
    }
    out.push_str("</svg>\n");
    out
}

/// Whether every number is finite: SVG has no "inf" or "NaN".
fn fin(v: &[f32]) -> bool {
    v.iter().all(|x| x.is_finite())
}

fn finite_rect(r: Rect) -> bool {
    fin(&[r.min.x, r.min.y, r.max.x, r.max.y])
}

fn finite_pos(p: &[Pos2]) -> bool {
    p.iter().all(|p| fin(&[p.x, p.y]))
}

/// Shapes with a non-finite coordinate, radius or angle, or a negative
/// radius, are skipped: SVG cannot write them.
fn shape(out: &mut String, s: &Shape) {
    match s {
        Shape::Noop => {}
        Shape::Vec(shapes) => {
            for s in shapes {
                shape(out, s);
            }
        }
        Shape::Circle(c) => {
            if !(finite_pos(&[c.center]) && fin(&[c.radius, c.stroke.width]) && c.radius >= 0.0) {
                return;
            }
            let _ = writeln!(
                out,
                r#"<circle cx="{:.2}" cy="{:.2}" r="{:.2}" {} {}/>"#,
                c.center.x,
                c.center.y,
                c.radius,
                paint("fill", c.fill),
                stroke(c.stroke.width, c.stroke.color),
            );
        }
        Shape::Ellipse(e) => {
            let ok = finite_pos(&[e.center])
                && fin(&[e.radius.x, e.radius.y, e.angle, e.stroke.width])
                && e.radius.x >= 0.0
                && e.radius.y >= 0.0;
            if !ok {
                return;
            }
            let _ = writeln!(
                out,
                r#"<ellipse cx="{:.2}" cy="{:.2}" rx="{:.2}" ry="{:.2}" transform="rotate({:.2} {:.2} {:.2})" {} {}/>"#,
                e.center.x,
                e.center.y,
                e.radius.x,
                e.radius.y,
                e.angle.to_degrees(),
                e.center.x,
                e.center.y,
                paint("fill", e.fill),
                stroke(e.stroke.width, e.stroke.color),
            );
        }
        Shape::LineSegment { points, stroke: s } => {
            if !finite_pos(points) {
                return;
            }
            let _ = writeln!(
                out,
                r#"<line x1="{:.2}" y1="{:.2}" x2="{:.2}" y2="{:.2}" {}/>"#,
                points[0].x,
                points[0].y,
                points[1].x,
                points[1].y,
                stroke(s.width, s.color),
            );
        }
        Shape::Path(p) => {
            path(out, &p.points, p.closed, p.fill, &p.stroke);
        }
        Shape::Band(b) => {
            // The area between y.min and y.max along x: out along the top,
            // back along the bottom.
            let mut pts: Vec<Pos2> = b.points.iter().map(|p| Pos2::new(p.x, p.y.min)).collect();
            pts.extend(b.points.iter().rev().map(|p| Pos2::new(p.x, p.y.max)));
            path(out, &pts, true, b.fill, &PathStroke::from(b.stroke));
        }
        Shape::Rect(r) => {
            if !finite_rect(r.rect) {
                return;
            }
            let c = r.corner_radius;
            let radius =
                (f32::from(c.nw) + f32::from(c.ne) + f32::from(c.sw) + f32::from(c.se)) / 4.0;
            let _ = writeln!(
                out,
                r#"<rect x="{:.2}" y="{:.2}" width="{:.2}" height="{:.2}" rx="{:.2}" {} {}/>"#,
                r.rect.min.x,
                r.rect.min.y,
                r.rect.width().max(0.0),
                r.rect.height().max(0.0),
                radius,
                paint("fill", r.fill),
                stroke(r.stroke.width, r.stroke.color),
            );
        }
        Shape::Text(t) => text(out, t),
        Shape::Mesh(m) => mesh(out, m),
        Shape::QuadraticBezier(q) => {
            let [a, b, c] = q.points;
            if !finite_pos(&q.points) {
                return;
            }
            let d = format!(
                "M {:.2} {:.2} Q {:.2} {:.2} {:.2} {:.2}{}",
                a.x,
                a.y,
                b.x,
                b.y,
                c.x,
                c.y,
                if q.closed { " Z" } else { "" }
            );
            curve(out, &d, q.fill, &q.stroke);
        }
        Shape::CubicBezier(cb) => {
            let [a, b, c, e] = cb.points;
            if !finite_pos(&cb.points) {
                return;
            }
            let d = format!(
                "M {:.2} {:.2} C {:.2} {:.2} {:.2} {:.2} {:.2} {:.2}{}",
                a.x,
                a.y,
                b.x,
                b.y,
                c.x,
                c.y,
                e.x,
                e.y,
                if cb.closed { " Z" } else { "" }
            );
            curve(out, &d, cb.fill, &cb.stroke);
        }
        Shape::Callback(_) => {
            out.push_str("<!-- custom-painted area (paint callback): not exported -->\n");
        }
        // Clear punches a hole in what is below; an export has nothing below.
        Shape::Clear(_) => {}
    }
}

fn path(out: &mut String, pts: &[Pos2], closed: bool, fill: Color32, s: &PathStroke) {
    let Some((first, rest)) = pts.split_first() else {
        return;
    };
    if !finite_pos(pts) {
        return;
    }
    let mut d = format!("M {:.2} {:.2}", first.x, first.y);
    for p in rest {
        let _ = write!(d, " L {:.2} {:.2}", p.x, p.y);
    }
    if closed {
        d.push_str(" Z");
    }
    curve(out, &d, if closed { fill } else { Color32::TRANSPARENT }, s);
}

fn curve(out: &mut String, d: &str, fill: Color32, s: &PathStroke) {
    let color = match &s.color {
        ColorMode::Solid(c) => *c,
        // A per-point color function has no SVG form; use a neutral gray.
        ColorMode::UV(_) => Color32::GRAY,
    };
    let _ = writeln!(
        out,
        r#"<path d="{d}" {} {}/>"#,
        paint("fill", fill),
        stroke(s.width, color),
    );
}

/// One `<text>` per galley, one `<tspan>` per run of glyphs that share a row
/// and a section, with that section's size and color (spec §8). Rotated text
/// gets a `rotate()` around its position.
fn text(out: &mut String, t: &TextShape) {
    let g = &t.galley;
    let sections = &g.job.sections;
    // Galleys hold one glyph per character, without the newlines. Map each
    // character to its section by byte position; if the counts differ (text
    // cut with "…", say) every glyph takes the first section's style.
    let glyph_count: usize = g.rows.iter().map(|r| r.glyphs.len()).sum();
    let mut section_of: Vec<usize> = g
        .job
        .text
        .char_indices()
        .filter(|&(_, c)| c != '\n')
        .map(|(i, _)| {
            sections
                .iter()
                .position(|s| s.byte_range.start.0 <= i && i < s.byte_range.end.0)
                .unwrap_or(0)
        })
        .collect();
    if section_of.len() != glyph_count {
        section_of = vec![0; glyph_count];
    }
    if !(finite_pos(&[t.pos]) && fin(&[t.angle, t.opacity_factor])) {
        return;
    }
    let rotate = if t.angle == 0.0 {
        String::new()
    } else {
        format!(
            r#" transform="rotate({:.2} {:.2} {:.2})""#,
            t.angle.to_degrees(),
            t.pos.x,
            t.pos.y
        )
    };
    let _ = writeln!(out, r#"<text xml:space="preserve"{rotate}>"#);
    let mut k = 0;
    for row in &g.rows {
        let glyphs = &row.glyphs;
        let mut i = 0;
        while i < glyphs.len() {
            let sec = section_of[k + i];
            let mut j = i;
            while j < glyphs.len() && section_of[k + j] == sec {
                j += 1;
            }
            let run: String = glyphs[i..j].iter().map(|g| g.chr).collect();
            let at = [row.pos, glyphs[i].pos];
            if !run.trim().is_empty() && finite_pos(&at) {
                let format = sections.get(sec).map(|s| &s.format);
                let size = format.map_or(12.0, |f| f.font_id.size);
                let family = match format.map(|f| &f.font_id.family) {
                    Some(FontFamily::Monospace) => "monospace",
                    _ => "sans-serif",
                };
                let mut color = t
                    .override_text_color
                    .unwrap_or(format.map_or(t.fallback_color, |f| f.color));
                if color == Color32::PLACEHOLDER {
                    color = t.fallback_color;
                }
                let _ = writeln!(
                    out,
                    r#"<tspan x="{:.2}" y="{:.2}" font-size="{size:.2}" font-family="{family}" {}>{}</tspan>"#,
                    t.pos.x + row.pos.x + glyphs[i].pos.x,
                    t.pos.y + row.pos.y + glyphs[i].pos.y,
                    paint("fill", color.gamma_multiply(t.opacity_factor)),
                    escape(&run),
                );
            }
            i = j;
        }
        k += glyphs.len();
    }
    out.push_str("</text>\n");
}

/// One `<path>` per triangle, filled with the average of its vertex colors.
/// A textured mesh (an image) is skipped with a comment (spec §8).
fn mesh(out: &mut String, m: &Mesh) {
    if m.texture_id != TextureId::default() {
        out.push_str("<!-- textured mesh: not exported -->\n");
        return;
    }
    for tri in m.indices.as_chunks::<3>().0 {
        let v: Vec<_> = tri
            .iter()
            .filter_map(|&i| m.vertices.get(i as usize))
            .collect();
        let [a, b, c] = v[..] else {
            continue;
        };
        if !finite_pos(&[a.pos, b.pos, c.pos]) {
            continue;
        }
        let mut sum = [0u32; 4];
        for vert in [a, b, c] {
            for (s, x) in sum.iter_mut().zip(vert.color.to_srgba_unmultiplied()) {
                *s += u32::from(x);
            }
        }
        let [r, g, bl, al] = sum.map(|s| (s / 3) as u8);
        let _ = writeln!(
            out,
            r#"<path d="M {:.2} {:.2} L {:.2} {:.2} L {:.2} {:.2} Z" {}/>"#,
            a.pos.x,
            a.pos.y,
            b.pos.x,
            b.pos.y,
            c.pos.x,
            c.pos.y,
            paint("fill", Color32::from_rgba_unmultiplied(r, g, bl, al)),
        );
    }
}

/// `fill="rgb(…)"` (or `stroke`), with an opacity when the color is not
/// opaque, or `fill="none"` when it is fully transparent.
fn paint(attr: &str, c: Color32) -> String {
    let [r, g, b, a] = c.to_srgba_unmultiplied();
    match a {
        0 => format!(r#"{attr}="none""#),
        255 => format!(r#"{attr}="rgb({r},{g},{b})""#),
        _ => format!(
            r#"{attr}="rgb({r},{g},{b})" {attr}-opacity="{:.3}""#,
            f32::from(a) / 255.0
        ),
    }
}

fn stroke(width: f32, color: Color32) -> String {
    if !(width > 0.0 && width.is_finite()) || color.a() == 0 {
        return r#"stroke="none""#.to_owned();
    }
    format!(r#"{} stroke-width="{width:.2}""#, paint("stroke", color))
}

/// Escapes text for SVG, dropping the characters XML 1.0 forbids even when
/// escaped (§2.2 Char): a qlog string may hold any of them.
fn escape(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, '\0'..='\u{8}' | '\u{B}' | '\u{C}' | '\u{E}'..='\u{1F}' | '\u{FFFE}' | '\u{FFFF}'))
        .collect::<String>()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The view's rectangle in a screenshot's pixels: points × pixels per point,
/// rounded outward and clamped to the image (spec §8). `[x0, y0, x1, y1]`.
pub fn crop(view: Rect, pixels_per_point: f32, image: [usize; 2]) -> [usize; 4] {
    let px = |v: f32, max: usize| (v * pixels_per_point).clamp(0.0, max as f32);
    [
        px(view.min.x, image[0]).floor() as usize,
        px(view.min.y, image[1]).floor() as usize,
        px(view.max.x, image[0]).ceil() as usize,
        px(view.max.y, image[1]).ceil() as usize,
    ]
}

/// Writes the part of a screenshot that shows `view` as a PNG, in physical
/// pixels (spec §8).
pub fn write_png(
    path: &Path,
    shot: &ColorImage,
    view: Rect,
    pixels_per_point: f32,
) -> Result<(), String> {
    let [x0, y0, x1, y1] = crop(view, pixels_per_point, shot.resolution());
    if x1 <= x0 || y1 <= y0 {
        return Err("the view is not on screen".to_owned());
    }
    let width = shot.width();
    let mut rgba = Vec::with_capacity((x1 - x0) * (y1 - y0) * 4);
    for y in y0..y1 {
        for c in &shot.pixels()[y * width + x0..y * width + x1] {
            rgba.extend_from_slice(&c.to_srgba_unmultiplied());
        }
    }
    image::save_buffer_with_format(
        path,
        &rgba,
        (x1 - x0) as u32,
        (y1 - y0) as u32,
        image::ExtendedColorType::Rgba8,
        image::ImageFormat::Png,
    )
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::epaint::{CircleShape, RectShape, Vertex, WHITE_UV};
    use egui::text::{LayoutJob, TextFormat};
    use egui::{CornerRadius, FontId, Stroke, StrokeKind, pos2, vec2};

    fn clipped(shape: Shape) -> ClippedShape {
        ClippedShape::new(Rect::from_min_size(Pos2::ZERO, vec2(100.0, 100.0)), shape)
    }

    fn one(shape: Shape) -> String {
        svg(
            &[clipped(shape)],
            Rect::from_min_size(Pos2::ZERO, vec2(100.0, 50.0)),
        )
    }

    /// Lays out a galley with a real font, as the view would.
    fn galley(job: LayoutJob) -> std::sync::Arc<egui::Galley> {
        let ctx = egui::Context::default();
        let mut galley = None;
        let mut out = ctx.run_ui(Default::default(), |ui| {
            galley = Some(ui.painter().layout_job(job.clone()));
        });
        out.textures_delta.clear();
        galley.unwrap()
    }

    #[test]
    fn document_frame_and_clip_paths() {
        let s = svg(
            &[
                clipped(Shape::LineSegment {
                    points: [pos2(1.0, 2.0), pos2(3.0, 4.0)],
                    stroke: Stroke::new(1.5, Color32::RED),
                }),
                clipped(Shape::Noop),
                ClippedShape::new(
                    Rect::from_min_size(pos2(10.0, 10.0), vec2(5.0, 5.0)),
                    Shape::Noop,
                ),
            ],
            Rect::from_min_size(pos2(0.0, 0.0), vec2(100.0, 50.0)),
        );
        assert!(s.starts_with(r#"<svg xmlns="http://www.w3.org/2000/svg" width="100.00" height="50.00" viewBox="0.00 0.00 100.00 50.00">"#));
        assert!(s.ends_with("</svg>\n"));
        assert!(s.contains(r#"<line x1="1.00" y1="2.00" x2="3.00" y2="4.00" stroke="rgb(255,0,0)" stroke-width="1.50"/>"#));
        // Two clip rects; the first is cut to the view.
        assert!(s.contains(
            r#"<clipPath id="c0"><rect x="0.00" y="0.00" width="100.00" height="50.00"/>"#
        ));
        assert!(s.contains(r#"<clipPath id="c1">"#));
        assert_eq!(s.matches("<g ").count(), s.matches("</g>").count());
        assert_eq!(s.matches("<g ").count(), 2);
    }

    #[test]
    fn transforms_after_tessellation_are_kept() {
        let mut cs = clipped(Shape::Circle(CircleShape::filled(
            pos2(1.0, 1.0),
            1.0,
            Color32::RED,
        )));
        cs.transform_after_tessellation = TSTransform::new(vec2(5.0, 6.0), 2.0);
        let s = svg(&[cs], Rect::from_min_size(Pos2::ZERO, vec2(100.0, 50.0)));
        assert!(
            s.contains(r#"<g transform="translate(5.00 6.00) scale(2.0000)">"#),
            "{s}"
        );
        assert_eq!(s.matches("<g ").count(), s.matches("</g>").count());
    }

    #[test]
    fn rects_circles_paths_and_bands() {
        let r = one(Shape::Rect(RectShape::new(
            Rect::from_min_size(pos2(1.0, 2.0), vec2(10.0, 20.0)),
            CornerRadius::same(4),
            Color32::from_rgba_unmultiplied(0, 0, 255, 51),
            Stroke::NONE,
            StrokeKind::Inside,
        )));
        assert!(r.contains(r#"<rect x="1.00" y="2.00" width="10.00" height="20.00" rx="4.00" fill="rgb(0,0,255)" fill-opacity="0.200" stroke="none"/>"#), "{r}");
        let c = one(Shape::Circle(CircleShape::filled(
            pos2(5.0, 6.0),
            2.0,
            Color32::BLACK,
        )));
        assert!(
            c.contains(r#"<circle cx="5.00" cy="6.00" r="2.00" fill="rgb(0,0,0)" stroke="none"/>"#),
            "{c}"
        );
        let p = one(Shape::line(
            vec![pos2(0.0, 0.0), pos2(1.0, 1.0), pos2(2.0, 0.0)],
            Stroke::new(1.0, Color32::WHITE),
        ));
        assert!(p.contains(r#"<path d="M 0.00 0.00 L 1.00 1.00 L 2.00 0.00" fill="none" stroke="rgb(255,255,255)" stroke-width="1.00"/>"#), "{p}");
        let v = one(Shape::Vec(vec![
            Shape::Noop,
            Shape::Circle(CircleShape::filled(pos2(1.0, 1.0), 1.0, Color32::RED)),
        ]));
        assert_eq!(v.matches("<circle").count(), 1);
    }

    #[test]
    fn rotated_text_with_two_sections() {
        let mut job = LayoutJob::default();
        job.append(
            "ab",
            0.0,
            TextFormat::simple(FontId::proportional(14.0), Color32::RED),
        );
        job.append(
            "c<d",
            0.0,
            TextFormat::simple(FontId::monospace(20.0), Color32::BLUE),
        );
        let mut t = TextShape::new(pos2(10.0, 20.0), galley(job), Color32::BLACK);
        t.angle = -std::f32::consts::FRAC_PI_2;
        let s = one(Shape::Text(t));
        assert!(
            s.contains(r#"<text xml:space="preserve" transform="rotate(-90.00 10.00 20.00)">"#),
            "{s}"
        );
        assert!(
            s.contains(
                r#"font-size="14.00" font-family="sans-serif" fill="rgb(255,0,0)">ab</tspan>"#
            ),
            "{s}"
        );
        assert!(
            s.contains(
                r#"font-size="20.00" font-family="monospace" fill="rgb(0,0,255)">c&lt;d</tspan>"#
            ),
            "{s}"
        );
    }

    #[test]
    fn multi_row_text_gets_one_tspan_per_row() {
        let job = LayoutJob::simple(
            "one\ntwo".to_owned(),
            FontId::proportional(12.0),
            Color32::GREEN,
            f32::INFINITY,
        );
        let s = one(Shape::Text(TextShape::new(
            pos2(0.0, 0.0),
            galley(job),
            Color32::BLACK,
        )));
        assert_eq!(s.matches("<tspan").count(), 2, "{s}");
        assert!(s.contains(">one</tspan>") && s.contains(">two</tspan>"));
        assert!(!s.contains("rotate"));
    }

    #[test]
    fn meshes_average_vertex_colors_and_skip_textures() {
        let mut m = Mesh::default();
        for (pos, color) in [
            (pos2(0.0, 0.0), Color32::from_rgb(255, 0, 0)),
            (pos2(1.0, 0.0), Color32::from_rgb(0, 255, 0)),
            (pos2(0.0, 1.0), Color32::from_rgb(0, 0, 255)),
        ] {
            m.vertices.push(Vertex {
                pos,
                uv: WHITE_UV,
                color,
            });
        }
        // Shape::mesh would reject the bad index; export must not panic on it.
        m.indices = vec![0, 1, 2, 0, 1, 99];
        let s = one(Shape::Mesh(std::sync::Arc::new(m)));
        assert!(
            s.contains(r#"<path d="M 0.00 0.00 L 1.00 0.00 L 0.00 1.00 Z" fill="rgb(85,85,85)"/>"#),
            "{s}"
        );
        // The triangle with a missing vertex is skipped.
        assert_eq!(s.matches("<path").count(), 1);
        let textured = one(Shape::mesh(Mesh::with_texture(TextureId::User(1))));
        assert!(textured.contains("<!-- textured mesh: not exported -->"));
    }

    #[test]
    fn crop_rect_at_fractional_scale_factors() {
        let view = Rect::from_min_max(pos2(10.0, 20.0), pos2(110.5, 70.0));
        assert_eq!(crop(view, 1.0, [400, 300]), [10, 20, 111, 70]);
        assert_eq!(crop(view, 1.25, [500, 375]), [12, 25, 139, 88]);
        assert_eq!(crop(view, 1.5, [600, 450]), [15, 30, 166, 105]);
        assert_eq!(crop(view, 2.0, [800, 600]), [20, 40, 221, 140]);
        // Clamped to the image.
        assert_eq!(crop(view, 2.0, [100, 100]), [20, 40, 100, 100]);
    }

    #[test]
    fn png_is_the_cropped_view_in_physical_pixels() {
        let mut pixels = vec![Color32::BLACK; 8 * 6];
        pixels[2 * 8 + 4] = Color32::RED; // (4, 2): inside the crop
        let shot = ColorImage::new([8, 6], pixels);
        let path =
            std::env::temp_dir().join(format!("qlog-viewer-{}-crop.png", std::process::id()));
        // A 2×2-point view at (1, 1), at 2 pixels per point: pixels (2, 2) to (6, 6).
        let view = Rect::from_min_size(pos2(1.0, 1.0), vec2(2.0, 2.0));
        write_png(&path, &shot, view, 2.0).unwrap();
        let img = image::open(&path).unwrap().to_rgba8();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(img.dimensions(), (4, 4));
        assert_eq!(img.get_pixel(2, 0).0, [255, 0, 0, 255]);
        assert_eq!(img.get_pixel(0, 0).0, [0, 0, 0, 255]);
        let off = Rect::from_min_size(pos2(50.0, 50.0), vec2(2.0, 2.0));
        assert!(write_png(&path, &shot, off, 1.0).is_err());
    }

    #[test]
    fn escape_drops_characters_xml_forbids() {
        assert_eq!(escape("slow\u{1}start\u{FFFE}<"), "slowstart&lt;");
        assert_eq!(escape("\u{0}\u{8}\u{B}\u{C}\u{E}\u{1F}\u{FFFF}"), "");
        assert_eq!(escape("a\tb\nc\rd&\"e>"), "a\tb\nc\rd&amp;&quot;e&gt;");
    }

    #[test]
    fn bands_are_closed_paths_out_along_the_top_and_back_along_the_bottom() {
        use egui::epaint::{BandPoint, BandShape};
        let band = BandShape::filled(
            vec![
                BandPoint::new(0.0, 10.0..=20.0),
                BandPoint::new(5.0, 12.0..=30.0),
            ],
            Color32::RED,
        );
        let s = one(Shape::Band(band));
        assert!(
            s.contains(
                r#"<path d="M 0.00 10.00 L 5.00 12.00 L 5.00 30.00 L 0.00 20.00 Z" fill="rgb(255,0,0)" stroke="none"/>"#
            ),
            "{s}"
        );
        assert_eq!(s.matches("<path").count(), 1);
    }

    /// No "inf", "NaN" or negative size anywhere in an SVG.
    fn assert_clean(svg: &str) {
        for bad in ["inf", "NaN", "=\"-"] {
            assert!(!svg.contains(bad), "{bad} in {svg}");
        }
    }

    #[test]
    fn non_finite_and_negative_geometry_is_never_written() {
        let view = Rect::from_min_size(Pos2::ZERO, vec2(100.0, 50.0));
        let line = |a: Pos2, b: Pos2| Shape::LineSegment {
            points: [a, b],
            stroke: Stroke::new(1.0, Color32::RED),
        };
        let circle = Shape::Circle(CircleShape::filled(pos2(1.0, 1.0), 2.0, Color32::RED));
        let mut shapes = vec![
            // A clip that is nothing, and one that misses the view.
            ClippedShape::new(Rect::NOTHING, circle.clone()),
            ClippedShape::new(
                Rect::from_min_size(pos2(500.0, 500.0), vec2(10.0, 10.0)),
                circle.clone(),
            ),
            clipped(line(pos2(0.0, 0.0), pos2(f32::NAN, 4.0))),
            clipped(line(pos2(0.0, 0.0), pos2(f32::INFINITY, 4.0))),
            clipped(Shape::Circle(CircleShape::filled(
                pos2(1.0, 1.0),
                f32::INFINITY,
                Color32::RED,
            ))),
            clipped(Shape::Circle(CircleShape::filled(
                pos2(1.0, 1.0),
                -3.0,
                Color32::RED,
            ))),
            clipped(Shape::line(
                vec![pos2(0.0, 0.0), pos2(f32::NAN, 1.0)],
                Stroke::new(1.0, Color32::WHITE),
            )),
            clipped(Shape::Rect(RectShape::filled(
                Rect::from_min_max(pos2(10.0, 10.0), pos2(4.0, 2.0)),
                0.0,
                Color32::BLUE,
            ))),
            clipped(Shape::Rect(RectShape::filled(
                Rect::NOTHING,
                0.0,
                Color32::BLUE,
            ))),
            clipped(line(pos2(0.0, 0.0), pos2(1.0, 1.0))),
        ];
        // A stroke width that is NaN, and a non-finite transform.
        shapes.push(clipped(Shape::LineSegment {
            points: [pos2(0.0, 0.0), pos2(1.0, 1.0)],
            stroke: Stroke::new(f32::NAN, Color32::RED),
        }));
        let mut t = clipped(circle);
        t.transform_after_tessellation = TSTransform::new(vec2(f32::NAN, 0.0), 1.0);
        shapes.push(t);
        let s = svg(&shapes, view);
        assert_clean(&s);
        // Only the good line and the line with the NaN width are written.
        assert_eq!(s.matches("<line").count(), 2, "{s}");
        assert!(s.contains(r#"stroke="none""#));
        assert_eq!(s.matches("<circle").count(), 0, "{s}");
        assert_eq!(s.matches("<clipPath").count(), 1, "{s}");
        // A negative-size rect is written with no size, not a negative one.
        let r = one(Shape::Rect(RectShape::filled(
            Rect::from_min_max(pos2(10.0, 10.0), pos2(4.0, 2.0)),
            0.0,
            Color32::BLUE,
        )));
        assert_clean(&r);
        assert!(r.contains(r#"width="0.00" height="0.00""#), "{r}");
    }

    #[test]
    fn a_view_that_is_not_a_rect_gives_an_empty_valid_svg() {
        let shapes = [clipped(Shape::Circle(CircleShape::filled(
            pos2(1.0, 1.0),
            1.0,
            Color32::RED,
        )))];
        for view in [
            Rect::NOTHING,
            Rect::from_min_max(pos2(10.0, 10.0), pos2(4.0, 2.0)),
            Rect::from_min_max(pos2(0.0, 0.0), pos2(f32::NAN, 5.0)),
            Rect::from_min_size(Pos2::ZERO, vec2(0.0, 5.0)),
        ] {
            let s = svg(&shapes, view);
            assert_clean(&s);
            assert!(s.contains(r#"width="0" height="0""#), "{s}");
            assert!(!s.contains("<circle"), "{s}");
            assert!(s.ends_with("</svg>\n"));
        }
    }
}
