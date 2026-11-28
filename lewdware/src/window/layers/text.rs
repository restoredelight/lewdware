//! Laying out and painting a text layer's glyphs with ab_glyph outlines and tiny-skia paths.
//!
//! Glyphs are turned into vector paths rather than coverage bitmaps (as the header does), because
//! layers need a real stroke for `outline_color`: the outline path is stroked and then the same
//! path filled over it, which gives an even outline at any width.

use ab_glyph::{Font, FontArc, GlyphId, OutlineCurve, PxScale, ScaleFont};
use tiny_skia::{PathBuilder, Pixmap};

use crate::lua::TextAlign;

/// One laid-out line: its glyphs with their pen positions, and its advance width.
#[derive(Debug)]
struct Line {
    glyphs: Vec<(GlyphId, f32)>,
    width: f32,
}

/// Text broken into lines at one font and size, in physical pixels.
#[derive(Debug)]
pub struct TextLayout {
    lines: Vec<Line>,
    px: f32,
    ascent: f32,
    line_height: f32,
}

impl TextLayout {
    /// Lay `text` out at `px` pixels to the em, wrapping at `max_width` (if given). Words wrap at
    /// whitespace; a word wider than the whole line is broken between characters. Explicit
    /// newlines are kept.
    pub fn new(text: &str, font: &FontArc, px: f32, max_width: Option<f32>) -> Self {
        let scale = px_scale(font, px);
        let scaled = font.as_scaled(scale);
        let max_width = max_width.map(|w| w.max(0.0));

        let mut lines = Vec::new();
        for paragraph in text.split('\n') {
            lay_out_paragraph(paragraph, &scaled, max_width, &mut lines);
        }

        Self {
            lines,
            px,
            ascent: scaled.ascent(),
            line_height: scaled.ascent() - scaled.descent() + scaled.line_gap(),
        }
    }

    /// The widest line's advance.
    pub fn width(&self) -> f32 {
        self.lines.iter().map(|line| line.width).fold(0.0, f32::max)
    }

    pub fn height(&self) -> f32 {
        self.lines.len() as f32 * self.line_height
    }

    #[cfg(test)]
    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// The outlines of every glyph, as one path, with the first line's top at `top` and each line
    /// aligned within `left..left + width`. `None` for text with nothing to draw (all spaces).
    pub fn path(
        &self,
        font: &FontArc,
        left: f32,
        top: f32,
        width: f32,
        align: TextAlign,
    ) -> Option<tiny_skia::Path> {
        let scaled = font.as_scaled(px_scale(font, self.px));
        let (h_factor, v_factor) = (scaled.h_scale_factor(), scaled.v_scale_factor());

        let mut builder = PathBuilder::new();
        for (index, line) in self.lines.iter().enumerate() {
            let x = left
                + match align {
                    TextAlign::Left => 0.0,
                    TextAlign::Center => (width - line.width) / 2.0,
                    TextAlign::Right => width - line.width,
                };
            let baseline = top + self.ascent + index as f32 * self.line_height;

            for &(glyph, pen) in &line.glyphs {
                let Some(outline) = font.outline(glyph) else {
                    continue;
                };
                let map = |point: ab_glyph::Point| {
                    (x + pen + point.x * h_factor, baseline - point.y * v_factor)
                };
                push_outline(&mut builder, &outline.curves, map);
            }
        }

        builder.finish()
    }
}

/// The ab_glyph scale that makes the font's em `px` pixels tall. ab_glyph's own `PxScale` is the
/// ascent-to-descent height instead, which differs from face to face; sizing by the em is what
/// font sizes mean everywhere else.
fn px_scale(font: &FontArc, px: f32) -> PxScale {
    let units_per_em = font.units_per_em().unwrap_or(font.height_unscaled());
    PxScale::from(px * font.height_unscaled() / units_per_em)
}

fn lay_out_paragraph(
    paragraph: &str,
    font: &ab_glyph::PxScaleFont<&FontArc>,
    max_width: Option<f32>,
    lines: &mut Vec<Line>,
) {
    let advance = |text: &str| -> f32 {
        let mut previous: Option<GlyphId> = None;
        text.chars()
            .map(|c| {
                let id = font.glyph_id(c);
                let kern = previous.map_or(0.0, |prev| font.kern(prev, id));
                previous = Some(id);
                kern + font.h_advance(id)
            })
            .sum()
    };

    // Break into lines of words first; glyph positions are worked out per finished line.
    let mut current = String::new();
    let mut finished: Vec<String> = Vec::new();

    for word in paragraph.split(' ') {
        let candidate = if current.is_empty() {
            word.to_owned()
        } else {
            format!("{current} {word}")
        };

        match max_width {
            Some(max) if advance(&candidate) > max && !current.is_empty() => {
                finished.push(std::mem::take(&mut current));
                current = word.to_owned();
            }
            _ => current = candidate,
        }

        // A single word too wide for a line of its own: break it between characters.
        if let Some(max) = max_width {
            while advance(&current) > max && current.chars().count() > 1 {
                let mut split = 0;
                for (index, _) in current.char_indices().skip(1) {
                    if advance(&current[..index]) > max {
                        break;
                    }
                    split = index;
                }
                // At least one character per line, however narrow the line.
                let split = if split == 0 {
                    current
                        .char_indices()
                        .nth(1)
                        .map_or(current.len(), |(i, _)| i)
                } else {
                    split
                };
                finished.push(current[..split].to_owned());
                current = current[split..].to_owned();
            }
        }
    }
    finished.push(current);

    for text in finished {
        let mut glyphs = Vec::with_capacity(text.len());
        let mut pen = 0.0;
        let mut previous: Option<GlyphId> = None;
        for c in text.chars() {
            let id = font.glyph_id(c);
            if let Some(prev) = previous {
                pen += font.kern(prev, id);
            }
            glyphs.push((id, pen));
            pen += font.h_advance(id);
            previous = Some(id);
        }
        lines.push(Line { glyphs, width: pen });
    }
}

/// Append one glyph's outline curves to `builder`, closing each contour.
fn push_outline(
    builder: &mut PathBuilder,
    curves: &[OutlineCurve],
    map: impl Fn(ab_glyph::Point) -> (f32, f32),
) {
    let mut last: Option<ab_glyph::Point> = None;

    for curve in curves {
        let (start, end) = match *curve {
            OutlineCurve::Line(a, b) => (a, b),
            OutlineCurve::Quad(a, _, b) => (a, b),
            OutlineCurve::Cubic(a, _, _, b) => (a, b),
        };

        if last != Some(start) {
            if last.is_some() {
                builder.close();
            }
            let (x, y) = map(start);
            builder.move_to(x, y);
        }

        match *curve {
            OutlineCurve::Line(_, b) => {
                let (x, y) = map(b);
                builder.line_to(x, y);
            }
            OutlineCurve::Quad(_, c, b) => {
                let (cx, cy) = map(c);
                let (x, y) = map(b);
                builder.quad_to(cx, cy, x, y);
            }
            OutlineCurve::Cubic(_, c0, c1, b) => {
                let (c0x, c0y) = map(c0);
                let (c1x, c1y) = map(c1);
                let (x, y) = map(b);
                builder.cubic_to(c0x, c0y, c1x, c1y, x, y);
            }
        }

        last = Some(end);
    }

    if last.is_some() {
        builder.close();
    }
}

/// How to paint a laid-out text path.
pub struct TextPaint {
    pub color: tiny_skia::Color,
    /// The outline colour and how far it extends outside the glyphs, in physical pixels.
    pub outline: Option<(tiny_skia::Color, f32)>,
    /// Synthetic bold: how far the fill is grown outwards, in physical pixels. Zero for regular.
    pub embolden: f32,
}

/// Paint `path` (from [`TextLayout::path`]) into `pixmap`: the outline stroke first, then the fill
/// over it.
pub fn paint(pixmap: &mut Pixmap, path: &tiny_skia::Path, paint: &TextPaint) {
    let transform = tiny_skia::Transform::identity();
    let stroke = |width: f32| tiny_skia::Stroke {
        width,
        line_join: tiny_skia::LineJoin::Round,
        line_cap: tiny_skia::LineCap::Round,
        ..Default::default()
    };
    let solid = |color: tiny_skia::Color| {
        let mut p = tiny_skia::Paint::default();
        p.set_color(color);
        p.anti_alias = true;
        p
    };

    if let Some((color, width)) = paint.outline
        && width > 0.0
    {
        // Centred on the glyph edge, so twice as wide as the part left showing outside the fill.
        // Grown by the bold amount too, or bold text would eat into its own outline.
        pixmap.stroke_path(
            path,
            &solid(color),
            &stroke(2.0 * (width + paint.embolden)),
            transform,
            None,
        );
    }

    let fill = solid(paint.color);
    pixmap.fill_path(path, &fill, tiny_skia::FillRule::Winding, transform, None);
    if paint.embolden > 0.0 {
        pixmap.stroke_path(path, &fill, &stroke(2.0 * paint.embolden), transform, None);
    }
}
