use std::collections::HashMap;

use crate::{AssetCache, AssetCacheError, Backdrop, Canvas, Color, Fill, Mask, PathStyle, Rect, Surface};

/// Draws a screen, and keeps what is costly to make between frames: scaled images, glyphs, icons and the backdrop.
pub struct Renderer {
    fb: Surface,
    assets: AssetCache,
    icons: HashMap<(&'static str, u32, u32), Mask>,
    backdrop: Option<(Backdrop, Surface)>,
    opacity: f32,
}

#[derive(thiserror::Error, Debug)]
pub enum RenderError {
    #[error("IO: {0}")]
    Io(#[from] std::io::Error),
    #[error("Assets caching error: {0}")]
    AssetsCache(#[from] AssetCacheError),
    #[error("Unreadable path: {0}")]
    InvalidPath(&'static str),

    #[cfg(feature = "export")]
    #[error("Failed to export image: {0}")]
    ImageExportError(#[from] crate::SurfaceSaveError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextAlign {
    Left,
    Center,
    Right,
}

/// How to draw a line of text.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextStyle {
    /// Given to [Renderer::load_font]
    pub font: &'static str,
    /// Size of the em square in pixels
    pub size: f32,
    pub color: Color,
    /// Which part of the text is at its position
    pub align: TextAlign,
    /// Longer text is cut and ends in an ellipsis.
    pub max_width: Option<f32>,
}

/// Pixels to be put back later.
pub struct SavedRegion {
    pixels: Surface,
    x: u32,
    y: u32,
}

impl Renderer {
    pub fn new(width: i32, height: i32) -> Self {
        Self {
            fb: Surface::new(width, height),
            assets: AssetCache::new(),
            icons: HashMap::new(),
            backdrop: None,
            opacity: 1.0,
        }
    }

    #[cfg(feature = "export")]
    pub fn export_to_disk(&self, path: std::path::PathBuf) -> Result<(), RenderError> {
        self.fb.save_surface(path)?;
        Ok(())
    }

    pub fn framebuffer(&mut self) -> &mut Surface {
        &mut self.fb
    }

    pub fn load_image(&mut self, id: &'static str, data: &[u8]) -> Result<(), RenderError> {
        Ok(self.assets.load_buf(id.into(), data)?)
    }

    pub fn load_font(&mut self, id: &'static str, data: &'static [u8]) -> Result<(), RenderError> {
        Ok(self.assets.load_font(id, data)?)
    }

    /// Applies to everything but the backdrop from here on.
    pub fn set_opacity(&mut self, opacity: f32) {
        self.opacity = opacity;
    }

    fn with_opacity<T>(&mut self, fill: &Fill, draw: impl FnOnce(&mut Surface, &Fill) -> T) -> T {
        let opacity = self.opacity;
        if opacity == 1.0 {
            return draw(&mut self.fb, fill);
        }
        match fill {
            Fill::Solid(color) => draw(&mut self.fb, &Fill::Solid(color.faded(opacity))),
            Fill::Vertical(stops) => {
                let stops: Vec<_> = stops
                    .iter()
                    .map(|(offset, color)| (*offset, color.faded(opacity)))
                    .collect();
                draw(&mut self.fb, &Fill::Vertical(&stops))
            }
        }
    }

    /// Replaces the whole picture. Only computed when it differs from the last one.
    pub fn draw_backdrop(&mut self, backdrop: &Backdrop) {
        if !self
            .backdrop
            .as_ref()
            .is_some_and(|(last, _)| last == backdrop)
        {
            let mut surface = Surface::new(self.fb.width, self.fb.height);
            backdrop.paint(&mut surface);
            self.backdrop = Some((*backdrop, surface));
        }
        let (_, surface) = self.backdrop.as_ref().expect("backdrop was just painted");
        self.fb
            .blit(surface, 0, 0, surface.width as u32, surface.height as u32);
    }

    /// Radii are in the order top left, top right, bottom right, bottom left.
    pub fn fill_round_rect(&mut self, rect: Rect, radii: [f32; 4], fill: &Fill) {
        self.with_opacity(fill, |fb, fill| fb.fill_round_rect(rect, radii, fill));
    }

    pub fn stroke_round_rect(&mut self, rect: Rect, radii: [f32; 4], width: f32, fill: &Fill) {
        self.with_opacity(fill, |fb, fill| fb.stroke_round_rect(rect, radii, width, fill));
    }

    pub fn fill_circle(&mut self, x: f32, y: f32, radius: f32, color: Color) {
        self.fill_round_rect(
            Rect::new(x - radius, y - radius, 2.0 * radius, 2.0 * radius),
            [radius; 4],
            &Fill::Solid(color),
        );
    }

    pub fn draw_line(&mut self, from: (f32, f32), to: (f32, f32), width: f32, color: Color) {
        self.fb
            .draw_line(from, to, width, color.faded(self.opacity));
    }

    /// Draws SVG path data made for a square of `units` at a size in pixels.
    pub fn draw_path(
        &mut self,
        data: &'static str,
        units: f32,
        (x, y): (f32, f32),
        size: f32,
        style: PathStyle,
        color: Color,
    ) -> Result<(), RenderError> {
        use std::collections::hash_map::Entry;

        let width = match style {
            PathStyle::Fill => 0.0,
            PathStyle::Stroke(width) => width,
        };
        let mask = match self
            .icons
            .entry((data, size.to_bits(), f32::to_bits(width)))
        {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(Mask::from_path(data, units, size, style).ok_or(RenderError::InvalidPath(data))?),
        };
        self.fb
            .blend_mask(mask, x.round() as i32, y.round() as i32, color.faded(self.opacity));
        Ok(())
    }

    /// Draws an image as a square, cut to round corners.
    pub fn draw_image(&mut self, id: &str, x: i32, y: i32, size: u32, radius: f32) -> Result<(), RenderError> {
        let image = self.assets.get_scaled(id.into(), size, size)?;
        self.fb.blend_image(image, x, y, radius);
        Ok(())
    }

    pub fn measure_text(&mut self, text: &str, style: &TextStyle) -> Result<f32, RenderError> {
        Ok(self.assets.font(style.font, style.size)?.measure(text))
    }

    pub fn draw_text(&mut self, text: &str, x: f32, baseline: f32, style: &TextStyle) -> Result<(), RenderError> {
        let font = self.assets.font(style.font, style.size)?;
        let text = match style.max_width {
            Some(max_width) => font.elide(text, max_width),
            None => text.into(),
        };
        let x = match style.align {
            TextAlign::Left => x,
            TextAlign::Center => x - font.measure(&text) / 2.0,
            TextAlign::Right => x - font.measure(&text),
        };
        let (fb, color) = (&mut self.fb, style.color.faded(self.opacity));
        font.draw(&text, x, baseline, |mask, x, y| fb.blend_mask(mask, x, y, color));
        Ok(())
    }

    /// Remembers the pixels under something that is about to be drawn, so that it can be drawn anew without the rest.
    pub fn save_region(&self, rect: Rect) -> SavedRegion {
        let clamp = |v: f32, max: i32| v.clamp(0.0, max as f32) as u32;
        let (x, y) = (clamp(rect.x.floor(), self.fb.width), clamp(rect.y.floor(), self.fb.height));
        let right = clamp((rect.x + rect.w).ceil(), self.fb.width);
        let bottom = clamp((rect.y + rect.h).ceil(), self.fb.height);
        let (w, h) = (right.saturating_sub(x), bottom.saturating_sub(y));
        let mut pixels = Surface::new(w as i32, h as i32);
        pixels.blit_region(&self.fb, x, y, 0, 0, w, h);
        SavedRegion { pixels, x, y }
    }

    pub fn restore_region(&mut self, region: &SavedRegion) {
        let pixels = &region.pixels;
        self.fb
            .blit(pixels, region.x, region.y, pixels.width as u32, pixels.height as u32);
    }

    /// Like [Self::restore_region], but only where `rect` is. It has to be inside of the region, and of whole pixels.
    pub fn restore_part(&mut self, region: &SavedRegion, rect: Rect) {
        let (x, y) = (rect.x as u32, rect.y as u32);
        self.fb
            .blit_region(&region.pixels, x - region.x, y - region.y, x, y, rect.w as u32, rect.h as u32);
    }
}
