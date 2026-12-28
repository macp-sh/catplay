//! Icons as SVG path data, turned into coverage bitmaps at their exact size.

use ab_glyph_rasterizer::{Rasterizer, point};

use crate::Mask;

type Point = (f32, f32);

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PathStyle {
    Fill,
    /// Line width in units of the path. Ends and corners are round.
    Stroke(f32),
}

/// Lines through the points of every subpath.
struct Outline(Vec<Vec<Point>>);

/// Splits path data into commands and their numbers.
struct Tokens<'a>(&'a str);

impl<'a> Tokens<'a> {
    fn skip_separators(&mut self) {
        self.0 = self
            .0
            .trim_start_matches(|c: char| c == ',' || c.is_ascii_whitespace());
    }

    fn command(&mut self) -> Option<char> {
        self.skip_separators();
        let command = self.0.chars().next().filter(char::is_ascii_alphabetic)?;
        self.0 = &self.0[1..];
        Some(command)
    }

    fn number(&mut self) -> Option<f32> {
        self.skip_separators();
        let mut dots = 0;
        let end = self
            .0
            .char_indices()
            .find(|(i, c)| {
                dots += usize::from(*c == '.');
                !(c.is_ascii_digit() || (*c == '.' && dots < 2) || (*i == 0 && matches!(c, '-' | '+')))
            })
            .map_or(self.0.len(), |(i, _)| i);
        let number = self.0[..end].parse().ok()?;
        self.0 = &self.0[end..];
        Some(number)
    }
}

impl Outline {
    /// Points are multiplied by `scale`, which also decides how finely curves are divided.
    ///
    /// Understands everything but quadratic curves and rotated ellipses.
    fn parse(data: &str, scale: f32) -> Option<Self> {
        let mut tokens = Tokens(data);
        let mut paths: Vec<Vec<Point>> = Vec::new();
        let (mut at, mut start): (Point, Point) = Default::default();
        let mut last_control: Option<Point> = None;
        let mut command = None;
        let scaled = |p: Point| (p.0 * scale, p.1 * scale);

        loop {
            match tokens.command() {
                Some(next) => command = Some(next),
                None if tokens.0.is_empty() => break,
                // Further coordinates of a moveto are lines
                None => {
                    command = command.map(|command| match command {
                        'M' => 'L',
                        'm' => 'l',
                        other => other,
                    })
                }
            }
            let command = command?;
            let origin = if command.is_ascii_lowercase() { at } else { (0.0, 0.0) };
            let mut point = || Some((tokens.number()? + origin.0, tokens.number()? + origin.1));

            let mut control = None;
            match command.to_ascii_uppercase() {
                'M' => {
                    at = point()?;
                    start = at;
                    paths.push(vec![scaled(at)]);
                }
                'L' => {
                    at = point()?;
                    paths.last_mut()?.push(scaled(at));
                }
                'H' => {
                    at.0 = tokens.number()? + origin.0;
                    paths.last_mut()?.push(scaled(at));
                }
                'V' => {
                    at.1 = tokens.number()? + origin.1;
                    paths.last_mut()?.push(scaled(at));
                }
                'C' | 'S' => {
                    let first = match command.to_ascii_uppercase() {
                        'C' => point()?,
                        _ => last_control.map_or(at, |c| (2.0 * at.0 - c.0, 2.0 * at.1 - c.1)),
                    };
                    let (second, end) = (point()?, point()?);
                    add_cubic(paths.last_mut()?, [at, first, second, end].map(scaled));
                    control = Some(second);
                    at = end;
                }
                'A' => {
                    let (rx, ry) = (tokens.number()?, tokens.number()?);
                    if tokens.number()? != 0.0 {
                        return None;
                    }
                    let (large, sweep) = (tokens.number()? != 0.0, tokens.number()? != 0.0);
                    let end = (tokens.number()? + origin.0, tokens.number()? + origin.1);
                    add_arc(paths.last_mut()?, scaled(at), (rx * scale, ry * scale), large, sweep, scaled(end));
                    at = end;
                }
                'Z' => {
                    paths.last_mut()?.push(scaled(start));
                    at = start;
                }
                _ => return None,
            }
            last_control = control;
        }
        Some(Self(paths))
    }
}

fn add_cubic(path: &mut Vec<Point>, [a, b, c, d]: [Point; 4]) {
    let length = |a: Point, b: Point| (a.0 - b.0).hypot(a.1 - b.1);
    let steps = ((length(a, b) + length(b, c) + length(c, d)) / 2.0).clamp(4.0, 48.0) as usize;
    for step in 1..=steps {
        let t = step as f32 / steps as f32;
        let s = 1.0 - t;
        let weights = [s * s * s, 3.0 * s * s * t, 3.0 * s * t * t, t * t * t];
        let sum = |axis: fn(Point) -> f32| {
            [a, b, c, d]
                .into_iter()
                .zip(weights)
                .map(|(p, w)| axis(p) * w)
                .sum()
        };
        path.push((sum(|p| p.0), sum(|p| p.1)));
    }
}

/// https://www.w3.org/TR/SVG/implnote.html#ArcConversionEndpointToCenter
fn add_arc(path: &mut Vec<Point>, from: Point, (mut rx, mut ry): (f32, f32), large: bool, sweep: bool, to: Point) {
    use std::f32::consts::TAU;

    let (hx, hy) = ((from.0 - to.0) / 2.0, (from.1 - to.1) / 2.0);
    let too_small = (hx / rx).powi(2) + (hy / ry).powi(2);
    if too_small > 1.0 {
        rx *= too_small.sqrt();
        ry *= too_small.sqrt();
    }
    let distance = (rx * hy).powi(2) + (ry * hx).powi(2);
    let factor = (((rx * ry).powi(2) - distance) / distance).max(0.0).sqrt() * if large == sweep { -1.0 } else { 1.0 };
    let (cx, cy) = (factor * rx * hy / ry, -factor * ry * hx / rx);
    let center = (cx + (from.0 + to.0) / 2.0, cy + (from.1 + to.1) / 2.0);

    let begin = ((hy - cy) / ry).atan2((hx - cx) / rx);
    let end = ((-hy - cy) / ry).atan2((-hx - cx) / rx);
    let angle = match (end - begin, sweep) {
        (angle, true) if angle < 0.0 => angle + TAU,
        (angle, false) if angle > 0.0 => angle - TAU,
        (angle, _) => angle,
    };
    let steps = (angle.abs() * rx.max(ry) / 1.5).clamp(4.0, 64.0) as usize;
    for step in 1..steps {
        let at = begin + angle * step as f32 / steps as f32;
        path.push((center.0 + rx * at.cos(), center.1 + ry * at.sin()));
    }
    path.push(to);
}

impl Mask {
    /// Draws path data that is made for a square of `units` into a square of `size` pixels.
    ///
    /// Returns `None` if the path can't be read.
    pub fn from_path(data: &str, units: f32, size: f32, style: PathStyle) -> Option<Self> {
        let scale = size / units;
        let pixels = size.ceil() as usize;
        let outline = Outline::parse(data, scale)?;
        let mut mask = Self::new(pixels, pixels);
        match style {
            PathStyle::Stroke(width) => {
                for line in outline.0.iter().flat_map(|path| path.windows(2)) {
                    mask.add_line(line[0], line[1], width * scale);
                }
            }
            PathStyle::Fill => {
                let mut rasterizer = Rasterizer::new(pixels, pixels);
                for path in &outline.0 {
                    let closed = path.iter().zip(path.iter().cycle().skip(1));
                    for (from, to) in closed {
                        rasterizer.draw_line(point(from.0, from.1), point(to.0, to.1));
                    }
                }
                rasterizer.for_each_pixel(|i, coverage| mask.coverage[i] = (coverage.min(1.0) * 255.0 + 0.5) as u8);
            }
        }
        Some(mask)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(mask: &Mask) -> f32 {
        mask.coverage.iter().map(|c| *c as f32 / 255.0).sum()
    }

    #[test]
    fn reads_compact_numbers_and_repeated_commands() {
        let outline = Outline::parse("M1-2.5.5l1 1 2,2H9V-1z m1 1 1 1", 2.0);
        assert!(outline.is_none(), "an odd number of coordinates");

        let outline = Outline::parse("M1-2.5l.5.25 1 1h3V4zm1 1 1 1", 2.0).unwrap();
        assert_eq!(
            outline.0,
            [
                vec![(2.0, -5.0), (3.0, -4.5), (5.0, -2.5), (11.0, -2.5), (11.0, 8.0), (2.0, -5.0)],
                vec![(4.0, -3.0), (6.0, -1.0)],
            ]
        );
    }

    #[test]
    fn unsupported_and_malformed_data_is_rejected() {
        for data in ["M0 0Q1 1 2 2", "L1 1", "1 1", "M0", "M0 0A1 1 45 0 1 2 2", "M0 0 %"] {
            assert!(Outline::parse(data, 1.0).is_none(), "{data}");
        }
    }

    #[test]
    fn arcs_make_a_circle_in_either_direction() {
        for sweep in [0, 1] {
            let data = format!("M2 10a8 8 0 0 {sweep} 16 0a8 8 0 0 {sweep} -16 0z");
            let mask = Mask::from_path(&data, 20.0, 60.0, PathStyle::Fill).unwrap();
            let expected = std::f32::consts::PI * 24.0 * 24.0;
            assert!((area(&mask) - expected).abs() < expected * 0.01, "{} vs {expected}", area(&mask));
        }
    }

    #[test]
    fn large_arc_goes_the_long_way() {
        let height = |large| {
            let outline = Outline::parse(&format!("M0 0A5 5 0 {large} 1 6 0"), 1.0).unwrap();
            outline.0[0].iter().fold(0.0f32, |top, p| top.max(-p.1))
        };
        assert!((height(0) - 1.0).abs() < 0.05, "{}", height(0));
        assert!((height(1) - 9.0).abs() < 0.05, "{}", height(1));
    }

    #[test]
    fn holes_stay_open_and_strokes_have_their_width() {
        let ring = "M0 0h12v12h-12zM3 3v6h6v-6z";
        let mask = Mask::from_path(ring, 12.0, 24.0, PathStyle::Fill).unwrap();
        assert!((area(&mask) - (24.0 * 24.0 - 12.0 * 12.0)).abs() < 1.0);
        assert_eq!(mask.coverage[12 * 24 + 12], 0);

        let mask = Mask::from_path("M4 12h16", 24.0, 48.0, PathStyle::Stroke(2.0)).unwrap();
        let expected = 32.0 * 4.0 + std::f32::consts::PI * 4.0;
        assert!((area(&mask) - expected).abs() < 2.0, "{} vs {expected}", area(&mask));
    }
}
