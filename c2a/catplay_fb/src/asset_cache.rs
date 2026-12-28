use std::collections::{HashMap, hash_map::Entry};

use ab_glyph::{FontArc, InvalidFont};
use catplay_jpeg::DecodeError as JpegDecodeError;
use log::debug;

use crate::{FontRenderer, Surface};

const JPEG_MAGIC: &[u8; 3] = &[0xFF, 0xD8, 0xFF];

pub struct AssetCache {
    img_originals: HashMap<String, Surface>,

    img_scaled: HashMap<(String, u32, u32), Surface>,

    fonts: HashMap<&'static str, FontArc>,
    fonts_cache: HashMap<(&'static str, u32), FontRenderer>,
}

#[derive(thiserror::Error, Debug)]
pub enum AssetCacheError {
    #[error("Failed to load image: {0}")]
    Io(#[from] std::io::Error),
    #[error("Failed to decode PNG: {0}")]
    Png(#[from] png::DecodingError),
    #[error("Failed to decode JPEG: {0}")]
    Jpeg(#[from] JpegDecodeError),
    #[error("Failed to decode JPEG: invalid RGBA buffer")]
    InvalidJpegBuffer,
    #[error("Invalid font: {0}")]
    InvalidFont(#[from] InvalidFont),
    #[error("Asset not found: {0}")]
    AssetNotFound(String),
}

impl AssetCache {
    pub fn new() -> Self {
        Self {
            img_originals: HashMap::new(),
            img_scaled: HashMap::new(),
            fonts: HashMap::new(),
            fonts_cache: HashMap::new(),
        }
    }

    pub fn clear(&mut self) {
        *self = Self::new();
    }

    pub fn load(&mut self, id: String, path: &std::path::Path) -> Result<(), AssetCacheError> {
        if self.img_originals.contains_key(&id) {
            return Ok(());
        }

        let buf = std::fs::read(path)?;
        let surf = Self::decode_surface(&buf)?;
        self.img_originals.insert(id, surf);
        Ok(())
    }

    pub fn load_buf(&mut self, id: String, buf: &[u8]) -> Result<(), AssetCacheError> {
        if self.img_originals.contains_key(&id) {
            return Ok(());
        }

        let surf = Self::decode_surface(buf)?;
        self.img_originals.insert(id, surf);
        Ok(())
    }

    fn decode_surface(buf: &[u8]) -> Result<Surface, AssetCacheError> {
        if buf.starts_with(JPEG_MAGIC) {
            let image = catplay_jpeg::decode_rgba(buf)?;
            return Surface::from_rgba(image.width as i32, image.height as i32, image.pixels).ok_or(AssetCacheError::InvalidJpegBuffer);
        }

        Ok(crate::png::decode(buf)?)
    }

    pub fn release_img(&mut self, id: &str) {
        self.img_originals.retain(|k, _v| k != id);
        self.img_scaled.retain(|k, _v| k.0 != id);
        debug!("Releasing asset {id}");
    }

    pub fn get_scaled(&mut self, id: String, w: u32, h: u32) -> Result<&Surface, AssetCacheError> {
        let original = self
            .img_originals
            .get(&id)
            .ok_or_else(|| AssetCacheError::AssetNotFound(id.clone()))?;
        if (original.width as u32, original.height as u32) == (w, h) {
            return Ok(original);
        }
        Ok(self
            .img_scaled
            .entry((id, w, h))
            .or_insert_with(|| original.downsampled(w, h)))
    }

    pub fn load_font(&mut self, id: &'static str, data: &'static [u8]) -> Result<(), AssetCacheError> {
        if let Entry::Vacant(entry) = self.fonts.entry(id) {
            entry.insert(FontArc::try_from_slice(data)?);
        }
        Ok(())
    }

    /// `size` is that of the em square in pixels.
    pub fn font(&mut self, id: &'static str, size: f32) -> Result<&mut FontRenderer, AssetCacheError> {
        let font = self
            .fonts
            .get(id)
            .ok_or_else(|| AssetCacheError::AssetNotFound(id.into()))?;
        Ok(self
            .fonts_cache
            .entry((id, size.to_bits()))
            .or_insert_with(|| FontRenderer::new(font.clone(), size)))
    }
}

impl Default for AssetCache {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Canvas;

    #[test]
    fn native_size_borrows_original_without_caching_a_copy() {
        let mut cache = AssetCache::new();
        cache
            .load_buf("logo".into(), include_bytes!("../tests/fixtures/red.jpg"))
            .unwrap();
        let pixels = cache.img_originals["logo"].rgba().as_ptr();
        assert_eq!(
            cache
                .get_scaled("logo".into(), 8, 5)
                .unwrap()
                .rgba()
                .as_ptr(),
            pixels
        );
        assert!(cache.img_scaled.is_empty());
        cache.get_scaled("logo".into(), 4, 3).unwrap();
        assert_eq!(cache.img_scaled.len(), 1);
        cache.release_img("logo");
        assert!(cache.get_scaled("logo".into(), 4, 3).is_err());
    }
}
