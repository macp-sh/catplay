//! Anti-aliased shapes. They are blended over pixels that are opaque already, and leave them opaque.

use crate::{Canvas, Surface};

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }

    pub fn intersects(&self, other: &Self) -> bool {
        self.x < other.x + other.w && other.x < self.x + self.w && self.y < other.y + other.h && other.y < self.y + self.h
    }

    /// Grows by `by` on every side.
    pub fn outset(&self, by: f32) -> Self {
        Self::new(self.x - by, self.y - by, self.w + 2.0 * by, self.h + 2.0 * by)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub const WHITE: Self = Self::rgb(0xFFFFFF);

    /// An opaque colour from 0xRRGGBB.
    pub const fn rgb(hex: u32) -> Self {
        Self {
            r: (hex >> 16) as u8,
            g: (hex >> 8) as u8,
            b: hex as u8,
            a: 255,
        }
    }

    pub const fn alpha(self, alpha: f32) -> Self {
        Self {
            a: (alpha * 255.0 + 0.5) as u8,
            ..self
        }
    }

    pub fn faded(self, opacity: f32) -> Self {
        self.alpha(self.a as f32 / 255.0 * opacity)
    }

    fn mix(self, other: Self, t: f32) -> Self {
        let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t + 0.5) as u8;
        Self {
            r: mix(self.r, other.r),
            g: mix(self.g, other.g),
            b: mix(self.b, other.b),
            a: mix(self.a, other.a),
        }
    }

    fn word(self) -> u32 {
        u32::from_le_bytes([self.r, self.g, self.b, self.a])
    }
}

/// Offsets go from 0 at the top of the shape to 1 at its bottom, in ascending order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Fill<'a> {
    Solid(Color),
    Vertical(&'a [(f32, Color)]),
}

impl Fill<'_> {
    fn at(&self, t: f32) -> Color {
        let stops = match self {
            Self::Solid(color) => return *color,
            Self::Vertical(stops) => stops,
        };
        let next = stops.iter().position(|(offset, _)| *offset > t);
        match next {
            None => stops.last().expect("gradient without stops").1,
            Some(0) => stops[0].1,
            Some(i) => {
                let ((from, a), (to, b)) = (stops[i - 1], stops[i]);
                a.mix(b, (t - from) / (to - from))
            }
        }
    }
}

/// A colour that is ready to be blended.
#[derive(Clone, Copy)]
struct Ink {
    rb: u32,
    g: u32,
    /// 0..=256, so that dividing is a shift
    alpha: u32,
    word: u32,
}

impl Ink {
    fn new(color: Color) -> Self {
        let word = color.word();
        Self {
            rb: word & 0x00FF_00FF,
            g: word >> 8 & 0xFF,
            alpha: u32::from(color.a) + u32::from(color.a >> 7),
            word: word | 0xFF00_0000,
        }
    }

    /// `coverage` is 0..=256.
    #[inline(always)]
    fn blend(&self, dst: u32, coverage: u32) -> u32 {
        let alpha = (self.alpha * coverage) >> 8;
        let keep = 256 - alpha;
        let rb = ((dst & 0x00FF_00FF) * keep + self.rb * alpha + 0x0080_0080) >> 8 & 0x00FF_00FF;
        let g = ((dst >> 8 & 0xFF) * keep + self.g * alpha + 0x80) & 0xFF00;
        0xFF00_0000 | rb | g
    }

    #[inline]
    fn blend_span(&self, dst: &mut [u32], coverage: u32) {
        if self.alpha * coverage == 256 * 256 {
            dst.fill(self.word);
            return;
        }
        for pixel in dst {
            *pixel = self.blend(*pixel, coverage);
        }
    }
}

/// Coverage as 0..=256
fn quantize(coverage: f32) -> u32 {
    (coverage.clamp(0.0, 1.0) * 256.0 + 0.5) as u32
}

/// Radii are in the order top left, top right, bottom right, bottom left.
#[derive(Clone, Copy)]
struct RoundRect {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    radii: [f32; 4],
}

impl RoundRect {
    fn new(rect: Rect, radii: [f32; 4]) -> Self {
        let max = (rect.w.min(rect.h) / 2.0).max(0.0);
        Self {
            x0: rect.x,
            y0: rect.y,
            x1: rect.x + rect.w,
            y1: rect.y + rect.h,
            radii: radii.map(|r| r.clamp(0.0, max)),
        }
    }

    /// How much of the pixel around this centre is inside.
    fn coverage(&self, x: f32, y: f32) -> f32 {
        let [tl, tr, br, bl] = self.radii;
        let corner = |r: f32, dx: f32, dy: f32| (dx > 0.0 && dy > 0.0).then(|| r - (dx * dx + dy * dy).sqrt() + 0.5);
        corner(tl, self.x0 + tl - x, self.y0 + tl - y)
            .or_else(|| corner(tr, x - self.x1 + tr, self.y0 + tr - y))
            .or_else(|| corner(br, x - self.x1 + br, y - self.y1 + br))
            .or_else(|| corner(bl, self.x0 + bl - x, y - self.y1 + bl))
            .unwrap_or_else(|| {
                (x - self.x0)
                    .min(self.x1 - x)
                    .min(y - self.y0)
                    .min(self.y1 - y)
                    + 0.5
            })
            .clamp(0.0, 1.0)
    }

    /// The part of a row that is certainly covered in full.
    fn solid(&self, y: f32) -> Option<(f32, f32)> {
        if y - self.y0 < 0.5 || self.y1 - y < 0.5 {
            return None;
        }
        let inset = |top: f32, bottom: f32| {
            let (r, dy) = if self.y0 + top > y {
                (top, self.y0 + top - y)
            } else if y > self.y1 - bottom {
                (bottom, y - self.y1 + bottom)
            } else {
                return 0.0;
            };
            r - ((r - 0.5).max(0.0).powi(2) - dy * dy).max(0.0).sqrt()
        };
        let [tl, tr, br, bl] = self.radii;
        let (from, to) = (self.x0 + inset(tl, bl), self.x1 - inset(tr, br));
        (from < to).then_some((from, to))
    }
}

/// Calls `emit(row, from, to, coverage)` for all runs of pixels that are in `outer` but not in `inner`.
fn rasterize(outer: &RoundRect, inner: Option<&RoundRect>, width: i32, height: i32, mut emit: impl FnMut(usize, usize, usize, u32)) {
    let columns = |from: f32, to: f32| ((from.floor() as i32).clamp(0, width), (to.ceil() as i32).clamp(0, width));
    let (left, right) = columns(outer.x0, outer.x1);
    let (top, bottom) = (
        (outer.y0.floor() as i32).clamp(0, height),
        (outer.y1.ceil() as i32).clamp(0, height),
    );

    for row in top..bottom {
        let y = row as f32 + 0.5;
        let solid = |shape: &RoundRect| {
            shape
                .solid(y)
                // Pixels whose centre is at least half a pixel inside
                .map(|(from, to)| ((from.ceil() as i32).clamp(left, right), (to.floor() as i32).clamp(left, right)))
                .filter(|(from, to)| from < to)
        };
        let hole = inner.map(&solid);
        let in_hole = |y: f32| inner.is_some_and(|inner| y + 0.5 > inner.y0 && y - 0.5 < inner.y1);
        // Either a run that is covered completely, or one that isn't at all
        let (skip, skip_coverage) = match hole {
            Some(Some(hole)) => (Some(hole), 0),
            _ if in_hole(y) => (None, 0),
            _ => (solid(outer), 256),
        };

        let mut edge = |from: i32, to: i32| {
            for x in from..to {
                let center = x as f32 + 0.5;
                let inside = inner.map_or(0.0, |inner| inner.coverage(center, y));
                let coverage = quantize(outer.coverage(center, y) - inside);
                if coverage > 0 {
                    emit(row as usize, x as usize, x as usize + 1, coverage);
                }
            }
        };
        match skip {
            None => edge(left, right),
            Some((from, to)) => {
                edge(left, from);
                edge(to, right);
                if skip_coverage > 0 {
                    emit(row as usize, from as usize, to as usize, skip_coverage);
                }
            }
        }
    }
}

/// A coverage bitmap, such as an icon at its exact size.
pub struct Mask {
    pub width: usize,
    pub height: usize,
    pub coverage: Vec<u8>,
}

impl Mask {
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            coverage: vec![0; width * height],
        }
    }

    /// Adds a line with round ends. Where lines meet they join round, without the overlap showing.
    pub fn add_line(&mut self, from: (f32, f32), to: (f32, f32), width: f32) {
        let (columns, coverage) = (self.width, &mut self.coverage);
        rasterize_line(from, to, width, self.width as i32, self.height as i32, |x, y, amount| {
            let pixel = &mut coverage[y * columns + x];
            *pixel = (*pixel).max((amount * 255.0 + 0.5) as u8);
        });
    }
}

fn rasterize_line(from: (f32, f32), to: (f32, f32), line_width: f32, width: i32, height: i32, mut emit: impl FnMut(usize, usize, f32)) {
    let reach = line_width / 2.0 + 0.5;
    let range =
        |a: f32, b: f32, max: i32| ((a.min(b) - reach).floor() as i32).clamp(0, max)..((a.max(b) + reach).ceil() as i32).clamp(0, max);
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    let length_squared = (dx * dx + dy * dy).max(f32::EPSILON);

    for y in range(from.1, to.1, height) {
        for x in range(from.0, to.0, width) {
            let (px, py) = (x as f32 + 0.5 - from.0, y as f32 + 0.5 - from.1);
            let along = ((px * dx + py * dy) / length_squared).clamp(0.0, 1.0);
            let (ox, oy) = (px - along * dx, py - along * dy);
            let coverage = (reach - (ox * ox + oy * oy).sqrt()).min(1.0);
            if coverage > 0.0 {
                emit(x as usize, y as usize, coverage);
            }
        }
    }
}

/// A light that is strongest in its centre and gone at its radius.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Glow {
    pub x: f32,
    pub y: f32,
    pub radius: f32,
    pub color: Color,
}

/// What a whole screen is drawn on. Covers every pixel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Backdrop {
    pub top: Color,
    pub bottom: Color,
    pub glows: [Glow; 2],
}

impl Backdrop {
    /// Distance of the pixels that are computed. Everything changes so slowly that those between can be interpolated.
    const STEP: usize = 8;

    pub fn paint(&self, surface: &mut Surface) {
        let (width, height) = (surface.width as usize, surface.height as usize);
        let channels = |color: Color| [color.r as f32, color.g as f32, color.b as f32];
        let (top, bottom) = (channels(self.top), channels(self.bottom));
        let glows = self
            .glows
            .map(|glow| (glow, channels(glow.color), glow.color.a as f32 / 255.0));

        for (y, row) in surface
            .as_rgba_u32()
            .chunks_exact_mut(width.max(1))
            .enumerate()
        {
            let y = y as f32 + 0.5;
            let t = y / height as f32;
            let base: [f32; 3] = std::array::from_fn(|i| top[i] + (bottom[i] - top[i]) * t);
            // In 16.16 fixed point, as rounding only once at the end avoids needless banding
            let at = |x: usize| -> [i32; 3] {
                let x = x as f32 + 0.5;
                let mut color = base;
                for (glow, light, strength) in &glows {
                    let (dx, dy) = (x - glow.x, y - glow.y);
                    let distance_squared = dx * dx + dy * dy;
                    if distance_squared < glow.radius * glow.radius {
                        let alpha = strength * (1.0 - distance_squared.sqrt() / glow.radius);
                        for (channel, light) in color.iter_mut().zip(light) {
                            *channel += (light - *channel) * alpha;
                        }
                    }
                }
                color.map(|channel| (channel * 65536.0) as i32)
            };

            let mut from = at(0);
            for (i, pixels) in row.chunks_mut(Self::STEP).enumerate() {
                let to = at((i + 1) * Self::STEP);
                let step: [i32; 3] = std::array::from_fn(|c| (to[c] - from[c]) / Self::STEP as i32);
                let [mut r, mut g, mut b] = from.map(|channel| channel + 0x8000);
                for pixel in pixels {
                    *pixel = u32::from_le_bytes([(r >> 16) as u8, (g >> 16) as u8, (b >> 16) as u8, 255]);
                    r += step[0];
                    g += step[1];
                    b += step[2];
                }
                from = to;
            }
        }
    }
}

impl Surface {
    /// Radii are in the order top left, top right, bottom right, bottom left.
    pub fn fill_round_rect(&mut self, rect: Rect, radii: [f32; 4], fill: &Fill) {
        self.paint(&RoundRect::new(rect, radii), None, rect, fill);
    }

    /// Draws a line of the given width along the inside of the outline.
    pub fn stroke_round_rect(&mut self, rect: Rect, radii: [f32; 4], width: f32, fill: &Fill) {
        let inner = RoundRect::new(rect.outset(-width), radii.map(|r| r - width));
        self.paint(&RoundRect::new(rect, radii), Some(&inner), rect, fill);
    }

    fn paint(&mut self, outer: &RoundRect, inner: Option<&RoundRect>, rect: Rect, fill: &Fill) {
        let (width, height, stride) = (self.width, self.height, self.stride());
        let pixels = self.as_rgba_u32();
        let mut row = usize::MAX;
        let mut ink = Ink::new(fill.at(0.0));
        rasterize(outer, inner, width, height, |y, from, to, coverage| {
            if row != y {
                row = y;
                ink = Ink::new(fill.at((y as f32 + 0.5 - rect.y) / rect.h));
            }
            ink.blend_span(&mut pixels[y * stride + from..y * stride + to], coverage);
        });
    }

    /// Draws a line with round ends.
    pub fn draw_line(&mut self, from: (f32, f32), to: (f32, f32), line_width: f32, color: Color) {
        let (width, height, stride) = (self.width, self.height, self.stride());
        let ink = Ink::new(color);
        let pixels = self.as_rgba_u32();
        rasterize_line(from, to, line_width, width, height, |x, y, coverage| {
            let pixel = &mut pixels[y * stride + x];
            *pixel = ink.blend(*pixel, quantize(coverage));
        });
    }

    /// Blends a whole image with straight alpha over the surface, cut to round corners.
    pub fn blend_image(&mut self, image: &Surface, x: i32, y: i32, radius: f32) {
        let (width, height, stride) = (self.width, self.height, self.stride());
        let shape = RoundRect::new(Rect::new(x as f32, y as f32, image.width as f32, image.height as f32), [radius; 4]);
        let source = image.rgba_u32();
        let source_stride = image.stride();
        let pixels = self.as_rgba_u32();
        rasterize(&shape, None, width, height, |row, from, to, coverage| {
            let offset = (row as i32 - y) as usize * source_stride;
            let source = &source[offset + (from as i32 - x) as usize..];
            for (pixel, source) in pixels[row * stride + from..row * stride + to]
                .iter_mut()
                .zip(source)
            {
                let [r, g, b, a] = source.to_le_bytes();
                *pixel = Ink::new(Color { r, g, b, a }).blend(*pixel, coverage);
            }
        });
    }

    pub fn blend_mask(&mut self, mask: &Mask, x: i32, y: i32, color: Color) {
        let (width, height, stride) = (self.width, self.height, self.stride());
        let ink = Ink::new(color);
        let columns = (-x).clamp(0, mask.width as i32) as usize..(width - x).clamp(0, mask.width as i32) as usize;
        if columns.is_empty() {
            return;
        }
        let start = (x + columns.start as i32) as usize;
        let pixels = self.as_rgba_u32();
        for (row, coverage) in mask.coverage.chunks_exact(mask.width).enumerate() {
            let y = y + row as i32;
            if y < 0 || y >= height {
                continue;
            }
            let row = &mut pixels[y as usize * stride + start..];
            for (pixel, coverage) in row.iter_mut().zip(&coverage[columns.clone()]) {
                if *coverage != 0 {
                    let coverage = u32::from(*coverage);
                    *pixel = ink.blend(*pixel, coverage + (coverage >> 7));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: Color = Color::rgb(0xFF0000);

    fn canvas(width: i32, height: i32) -> Surface {
        let mut surface = Surface::new(width, height);
        surface.fill(0x000000FF);
        surface
    }

    fn at(surface: &Surface, x: usize, y: usize) -> [u8; 4] {
        surface.rgba_u32()[y * surface.width as usize + x].to_le_bytes()
    }

    fn red_sum(surface: &Surface) -> f64 {
        surface
            .rgba()
            .chunks_exact(4)
            .map(|p| p[0] as f64 / 255.0)
            .sum()
    }

    #[test]
    fn aligned_rect_has_sharp_edges() {
        let mut surface = canvas(6, 5);
        surface.fill_round_rect(Rect::new(1.0, 1.0, 4.0, 3.0), [0.0; 4], &Fill::Solid(RED));
        for y in 0..5 {
            for x in 0..6 {
                let inside = (1..5).contains(&x) && (1..4).contains(&y);
                assert_eq!(at(&surface, x, y), [if inside { 255 } else { 0 }, 0, 0, 255], "{x},{y}");
            }
        }
    }

    #[test]
    fn alpha_mixes_with_what_is_below_and_stays_opaque() {
        let mut surface = canvas(1, 1);
        surface.fill(0x0000FFFF);
        surface.fill_round_rect(Rect::new(0.0, 0.0, 1.0, 1.0), [0.0; 4], &Fill::Solid(RED.alpha(0.5)));
        let [r, g, b, a] = at(&surface, 0, 0);
        assert!(
            r.abs_diff(128) <= 1 && g == 0 && b.abs_diff(127) <= 1 && a == 255,
            "{r} {g} {b} {a}"
        );
        surface.fill_round_rect(Rect::new(0.0, 0.0, 1.0, 1.0), [0.0; 4], &Fill::Solid(RED.alpha(0.0)));
        assert_eq!(at(&surface, 0, 0), [r, g, b, a]);
    }

    #[test]
    fn circle_has_the_area_of_a_circle_and_is_symmetric() {
        let mut surface = canvas(64, 64);
        surface.fill_round_rect(Rect::new(8.0, 8.0, 48.0, 48.0), [24.0; 4], &Fill::Solid(RED));
        let area = std::f64::consts::PI * 24.0 * 24.0;
        assert!((red_sum(&surface) - area).abs() < 3.0, "{} vs {area}", red_sum(&surface));
        for y in 0..64 {
            for x in 0..64 {
                assert_eq!(at(&surface, x, y), at(&surface, 63 - x, y));
                assert_eq!(at(&surface, x, y), at(&surface, y, x));
            }
        }
        let partly = (0..64)
            .filter(|x| !matches!(at(&surface, *x, 12)[0], 0 | 255))
            .count();
        assert!(partly >= 2, "edges are not anti-aliased");
    }

    #[test]
    fn corners_have_their_own_radii() {
        let mut surface = canvas(40, 40);
        surface.fill_round_rect(Rect::new(0.0, 0.0, 40.0, 40.0), [18.0, 2.0, 18.0, 2.0], &Fill::Solid(RED));
        let near = |x, y| at(&surface, x, y)[0];
        assert_eq!((near(2, 2), near(37, 37)), (0, 0));
        assert_eq!((near(37, 2), near(2, 37)), (255, 255));
    }

    #[test]
    fn solid_run_agrees_with_the_coverage_of_every_pixel() {
        for rect in [Rect::new(3.0, 2.0, 31.0, 25.0), Rect::new(2.3, 1.6, 30.9, 27.2)] {
            let radii = [12.0, 5.0, 9.5, 0.0];
            let mut surface = canvas(40, 32);
            surface.fill_round_rect(rect, radii, &Fill::Solid(RED));
            let shape = RoundRect::new(rect, radii);
            for y in 0..32 {
                for x in 0..40 {
                    let expected = shape.coverage(x as f32 + 0.5, y as f32 + 0.5) * 255.0;
                    let actual = at(&surface, x, y)[0] as f32;
                    assert!((expected - actual).abs() <= 1.5, "{x},{y}: {expected} vs {actual}");
                }
            }
        }
    }

    #[test]
    fn gradient_goes_through_its_stops() {
        let mut surface = canvas(1, 101);
        let stops = [(0.0, RED), (0.5, Color::rgb(0x00FF00)), (1.0, Color::rgb(0x0000FF))];
        surface.fill_round_rect(Rect::new(0.0, 0.0, 1.0, 101.0), [0.0; 4], &Fill::Vertical(&stops));
        assert!(at(&surface, 0, 0)[0] >= 250);
        assert_eq!(at(&surface, 0, 50), [0, 255, 0, 255]);
        assert!(at(&surface, 0, 100)[2] >= 250);
        assert!(at(&surface, 0, 25)[0].abs_diff(at(&surface, 0, 25)[1]) <= 3);
    }

    #[test]
    fn rim_is_one_pixel_wide_and_follows_its_gradient() {
        let mut surface = canvas(40, 40);
        let stops = [(0.0, RED), (1.0, RED.alpha(0.2))];
        surface.stroke_round_rect(Rect::new(2.0, 2.0, 36.0, 36.0), [10.0; 4], 1.0, &Fill::Vertical(&stops));
        let red = |x, y| at(&surface, x, y)[0];
        assert!(red(20, 2) > 245 && red(20, 1) == 0 && red(20, 3) == 0);
        assert!(red(20, 37).abs_diff(54) <= 3 && red(20, 38) == 0);
        assert!(red(2, 20) > 130 && red(3, 20) == 0 && red(37, 20) > 130);
        assert_eq!(red(20, 20), 0);

        let mut surface = canvas(40, 40);
        surface.stroke_round_rect(Rect::new(2.0, 2.0, 36.0, 36.0), [10.0; 4], 1.0, &Fill::Solid(RED));
        let length = 4.0 * 16.0 + std::f64::consts::PI * 2.0 * 9.5;
        assert!((red_sum(&surface) - length).abs() < 2.0, "{} vs {length}", red_sum(&surface));
    }

    #[test]
    fn lines_have_round_ends_and_even_width() {
        let mut surface = canvas(40, 20);
        surface.draw_line((10.0, 10.0), (30.0, 10.0), 6.0, RED);
        let area = 20.0 * 6.0 + std::f64::consts::PI * 9.0;
        assert!((red_sum(&surface) - area).abs() < 1.5, "{} vs {area}", red_sum(&surface));
        assert_eq!(at(&surface, 7, 7)[0], 0, "the end is not round");
        assert!(at(&surface, 7, 10)[0] > 200);
    }

    #[test]
    fn joined_lines_do_not_add_up() {
        let mut mask = Mask::new(20, 20);
        mask.add_line((4.0, 10.5), (10.0, 10.5), 2.5);
        let single = mask.coverage.clone();
        mask.add_line((10.0, 10.5), (16.0, 10.5), 2.5);
        assert_eq!(mask.coverage[9 * 20 + 6], single[9 * 20 + 6]);
        assert!(
            (5..15)
                .map(|x| mask.coverage[9 * 20 + x])
                .all(|coverage| coverage == mask.coverage[9 * 20 + 5])
        );
    }

    #[test]
    fn image_is_blended_by_its_alpha_and_cut_to_round_corners() {
        let mut image = Surface::new(20, 20);
        for (i, pixel) in image.as_rgba().chunks_exact_mut(4).enumerate() {
            pixel.copy_from_slice(&[255, 255, 255, if i % 20 < 10 { 255 } else { 128 }]);
        }
        let mut surface = canvas(24, 24);
        surface.blend_image(&image, 2, 2, 6.0);
        assert_eq!(at(&surface, 2, 2), [0, 0, 0, 255], "corner");
        assert_eq!(at(&surface, 8, 12), [255, 255, 255, 255]);
        assert!(at(&surface, 16, 12)[0].abs_diff(128) <= 1);
        assert_eq!(at(&surface, 1, 12), [0, 0, 0, 255]);
    }

    #[test]
    fn shapes_are_clipped_at_all_sides() {
        let mut surface = canvas(8, 8);
        let mut image = Surface::new(20, 20);
        image.fill(0xFF0000FF);
        let mut mask = Mask::new(20, 20);
        mask.coverage.fill(255);
        for (x, y) in [(-6, -6), (4, 4), (-30, 0), (0, 30), (100, 100)] {
            let rect = Rect::new(x as f32, y as f32, 20.0, 20.0);
            surface.fill_round_rect(rect, [5.0; 4], &Fill::Solid(RED));
            surface.stroke_round_rect(rect, [5.0; 4], 1.0, &Fill::Solid(RED));
            surface.blend_image(&image, x, y, 5.0);
            surface.blend_mask(&mask, x, y, RED);
            surface.draw_line((rect.x, rect.y), (rect.x + 20.0, rect.y + 20.0), 4.0, RED);
        }
        assert!(surface.rgba().chunks_exact(4).all(|p| p[3] == 255));
    }

    #[test]
    fn backdrop_blends_its_glows_over_the_gradient() {
        let backdrop = Backdrop {
            top: Color::rgb(0x000000),
            bottom: Color::rgb(0x646464),
            glows: [
                Glow {
                    x: 50.0,
                    y: 50.0,
                    radius: 40.0,
                    color: RED,
                },
                Glow {
                    x: -500.0,
                    y: 0.0,
                    radius: 10.0,
                    color: RED,
                },
            ],
        };
        let mut surface = Surface::new(100, 100);
        backdrop.paint(&mut surface);
        assert_eq!(at(&surface, 0, 0), [1, 1, 1, 255]);
        assert!(at(&surface, 0, 99)[1].abs_diff(100) <= 1);
        assert!(at(&surface, 50, 50)[0] > 230);
        assert_eq!(at(&surface, 97, 50)[0], at(&surface, 97, 50)[1], "outside the glow");
    }
}
