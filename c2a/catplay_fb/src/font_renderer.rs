use std::{borrow::Cow, collections::HashMap};

use ab_glyph::{Font, FontArc, FontRef, GlyphId, OutlineCurve, Point, PxScale, ScaleFont, point};
use ab_glyph_rasterizer::Rasterizer;

use crate::Mask;

const ELLIPSIS: char = '…';
/// Glyphs start at a quarter of a pixel, as rounding to whole pixels makes the spacing uneven.
const SUBPIXELS: f32 = 4.0;

/// Returns the text without characters that are missing from the font, or `None` if that is no font.
pub fn drawable_text(font: &'static [u8], text: &str) -> Option<String> {
    let font = FontRef::try_from_slice(font).ok()?;
    let known: String = text.chars().filter(|c| font.glyph_id(*c).0 != 0).collect();
    Some(known.trim().into())
}

/// Draws one font at one size.
pub struct FontRenderer {
    font: FontArc,
    scale: PxScale,
    glyphs: HashMap<(GlyphId, u8), Option<CachedGlyph>>,
}

struct CachedGlyph {
    mask: Mask,
    offset_x: i32,
    offset_y: i32,
}

impl FontRenderer {
    /// `size` is that of the em square in pixels, like a CSS font size.
    pub fn new(font: FontArc, size: f32) -> Self {
        // ab_glyph scales by the height of a line instead
        let units_per_em = font.units_per_em().unwrap_or(1000.0);
        let scale = PxScale::from(size * font.height_unscaled() / units_per_em);
        Self {
            font,
            scale,
            glyphs: HashMap::new(),
        }
    }

    /// Calls `put(glyph, x)` for every character that the font has, and returns the width of them all.
    fn layout(&self, text: &str, mut put: impl FnMut(GlyphId, f32)) -> f32 {
        let font = self.font.as_scaled(self.scale);
        let mut x = 0.0;
        let mut previous = None;
        for glyph in text.chars().map(|c| font.glyph_id(c)) {
            // What an incomplete font draws instead of a missing character is worse than nothing
            if glyph.0 == 0 {
                continue;
            }
            if let Some(previous) = previous {
                x += font.kern(previous, glyph);
            }
            put(glyph, x);
            x += font.h_advance(glyph);
            previous = Some(glyph);
        }
        x
    }

    pub fn measure(&self, text: &str) -> f32 {
        self.layout(text, |_, _| {})
    }

    /// Shortens text that is wider than `max_width`, ending it in an ellipsis.
    pub fn elide<'a>(&self, text: &'a str, max_width: f32) -> Cow<'a, str> {
        if self.measure(text) <= max_width {
            return text.into();
        }
        let mut short = text.to_string();
        while short.pop().is_some() {
            let kept = short.trim_end().len();
            short.truncate(kept);
            short.push(ELLIPSIS);
            if self.measure(&short) <= max_width {
                break;
            }
            short.pop();
        }
        short.into()
    }

    /// Calls `blend(mask, x, y)` with the bitmap of every glyph and where to put it.
    pub fn draw(&mut self, text: &str, x: f32, baseline: f32, mut blend: impl FnMut(&Mask, i32, i32)) {
        let mut positions = Vec::with_capacity(text.len());
        self.layout(text, |glyph, offset| positions.push((glyph, offset)));

        let baseline = baseline.round() as i32;
        for (glyph, offset) in positions {
            let steps = ((x + offset) * SUBPIXELS).round() as i32;
            let (column, fraction) = (steps.div_euclid(SUBPIXELS as i32), steps.rem_euclid(SUBPIXELS as i32) as u8);
            let (font, scale) = (&self.font, self.scale);
            let cached = self
                .glyphs
                .entry((glyph, fraction))
                .or_insert_with(|| CachedGlyph::new(font, scale, glyph, f32::from(fraction) / SUBPIXELS));
            if let Some(cached) = cached {
                blend(&cached.mask, column + cached.offset_x, baseline + cached.offset_y);
            }
        }
    }
}

impl CachedGlyph {
    /// Returns `None` for glyphs without an outline, such as a space.
    fn new(font: &FontArc, scale: PxScale, glyph: GlyphId, x: f32) -> Option<Self> {
        let outline = font.outline(glyph)?;
        let factor = scale.y / font.height_unscaled();
        // Fonts have their y axis pointing up
        let (mask, offset_x, offset_y) = rasterize(&outline.curves, |p| point(x + p.x * factor, -p.y * factor))?;
        Some(Self { mask, offset_x, offset_y })
    }
}

fn points(curve: &OutlineCurve) -> Vec<Point> {
    match *curve {
        OutlineCurve::Line(a, b) => vec![a, b],
        OutlineCurve::Quad(a, b, c) => vec![a, b, c],
        OutlineCurve::Cubic(a, b, c, d) => vec![a, b, c, d],
    }
}

/// Returns the bitmap and its position.
///
/// The parts of a letter may overlap, as they do in fonts that were made from a variable one. Simply adding them up
/// would count edges twice, which shows as a nick where they meet.
fn rasterize(curves: &[OutlineCurve], transform: impl Fn(Point) -> Point) -> Option<(Mask, i32, i32)> {
    let corners = || curves.iter().flat_map(points).map(&transform);
    let first = corners().next()?;
    let (min, max) = corners().fold((first, first), |(min, max), p| {
        (point(min.x.min(p.x), min.y.min(p.y)), point(max.x.max(p.x), max.y.max(p.y)))
    });
    let (left, top) = (min.x.floor(), min.y.floor());
    let mut mask = Mask::new((max.x.ceil() - left) as usize + 1, (max.y.ceil() - top) as usize + 1);
    let to_mask = |p: Point| {
        let p = transform(p);
        point(p.x - left, p.y - top)
    };

    // Signed area and coverage of every contour. Holes go around the other way.
    let contours: Vec<(f32, Vec<f32>)> = curves
        .chunk_by(|a, b| points(a).last() == points(b).first())
        .map(|contour| {
            let mut rasterizer = Rasterizer::new(mask.width, mask.height);
            let mut area = 0.0;
            for curve in contour {
                let corners: Vec<_> = points(curve).into_iter().map(to_mask).collect();
                area += corners
                    .windows(2)
                    .map(|line| line[0].x * line[1].y - line[1].x * line[0].y)
                    .sum::<f32>();
                match corners[..] {
                    [a, b] => rasterizer.draw_line(a, b),
                    [a, b, c] => rasterizer.draw_quad(a, b, c),
                    [a, b, c, d] => rasterizer.draw_cubic(a, b, c, d),
                    _ => unreachable!("a curve has two to four points"),
                }
            }
            let mut coverage = vec![0.0; mask.coverage.len()];
            rasterizer.for_each_pixel(|i, amount| coverage[i] = amount.min(1.0));
            (area, coverage)
        })
        .collect();

    let outside = contours
        .iter()
        .map(|(area, _)| *area)
        .max_by(|a, b| a.abs().total_cmp(&b.abs()))?
        .signum();
    for (i, pixel) in mask.coverage.iter_mut().enumerate() {
        let (mut sum, mut largest) = (0.0f32, 0.0f32);
        for (area, coverage) in &contours {
            if area.signum() == outside {
                sum += coverage[i];
                largest = largest.max(coverage[i]);
            } else {
                sum -= coverage[i];
            }
        }
        *pixel = (sum.clamp(0.0, largest) * 255.0 + 0.5) as u8;
    }
    Some((mask, left as i32, top as i32))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: f32, top: f32, right: f32, bottom: f32, is_hole: bool) -> Vec<OutlineCurve> {
        let mut corners = [point(left, top), point(right, top), point(right, bottom), point(left, bottom)];
        if is_hole {
            corners.reverse();
        }
        (0..4)
            .map(|i| OutlineCurve::Line(corners[i], corners[(i + 1) % 4]))
            .collect()
    }

    fn draw(contours: &[Vec<OutlineCurve>]) -> Vec<Vec<u8>> {
        let (mask, x, y) = rasterize(&contours.concat(), |p| p).unwrap();
        assert_eq!((x, y), (0, 0));
        mask.coverage
            .chunks(mask.width)
            .map(<[u8]>::to_vec)
            .collect()
    }

    #[test]
    fn overlapping_contours_do_not_add_up() {
        let rows = draw(&[rect(0.0, 0.5, 6.0, 8.0, false), rect(3.0, 0.5, 12.0, 4.0, false)]);
        assert_eq!(rows[0][..12], [128; 12], "the common edge is counted once");
        assert_eq!(rows[2][..12], [255; 12]);
        assert_eq!(rows[6][..7], [255, 255, 255, 255, 255, 255, 0]);
    }

    #[test]
    fn holes_are_cut_out_unless_something_else_covers_them() {
        let ring = [rect(0.0, 0.0, 10.0, 10.0, false), rect(2.5, 2.0, 8.0, 8.0, true)];
        assert_eq!(draw(&ring)[5][..10], [255, 255, 128, 0, 0, 0, 0, 0, 255, 255]);

        let [outer, hole] = ring;
        let crossed = draw(&[outer, hole, rect(0.0, 4.0, 10.0, 6.0, false)]);
        assert_eq!(crossed[5][..10], [255; 10]);
        assert_eq!(crossed[3][5], 0);
    }
}
