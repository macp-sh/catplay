use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use bytes::BytesMut;
use catplay_cache::{KeyframeCacheEntry, KeyframeCacheFile, KeyframeCacheFileError, KeyframeCacheKey};
use catplay_carplay::video::{AvccConfig, AvccConfigExtended, EncodedVideoFrame, NalChunk, NalFraming, Pts};
use catplay_fb::{Canvas, RenderError, Renderer};
use catplay_intra::{IntraEncoder, IntraError};
use catplay_tracing_macro::trace_time;
use log::{info, warn};

use super::{Spinner, UI_FONT_FAMILY, UiState, assets, draw};

pub struct UiRenderer {
    width: i32,
    height: i32,
    fps: u32,
    dpi: f32,
    fb: Renderer,
    headers: BytesMut,
    /// What the framebuffer shows, and its spinner
    drawn: Option<(UiState, Option<Spinner>)>,
    persist_dir: Option<PathBuf>,
}

#[derive(thiserror::Error, Debug)]
pub enum UiError {
    #[error("H264 error: {0}")]
    H264(#[from] IntraError),
    #[error("Rendering error: {0}")]
    Render(#[from] RenderError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type UiResult<T> = Result<T, UiError>;

impl UiRenderer {
    pub fn new(width: i32, height: i32, fps: u32, dpi: f32, persist_dir: Option<PathBuf>) -> UiResult<Self> {
        info!("UI font family: {UI_FONT_FAMILY}");
        let mut fb = Renderer::new(width, height);
        assets::load_fonts(&mut fb)?;
        Ok(Self {
            width,
            height,
            fps,
            dpi,
            fb,
            drawn: None,
            headers: BytesMut::new(),
            persist_dir,
        })
    }

    /// Turning the spinner leaves the rest of the picture alone.
    #[trace_time(debug)]
    pub fn update(&mut self, state: UiState) -> UiResult<()> {
        let spinner = match self.drawn.take() {
            Some((drawn, spinner)) if drawn == state => spinner,
            Some((drawn, Some(spinner))) if drawn.differs_only_in_tick(&state) => {
                spinner.turn(&mut self.fb, state.tick);
                Some(spinner)
            }
            _ => draw(&mut self.fb, &state, self.width as u32, self.height as u32)?,
        };
        self.drawn = Some((state, spinner));
        Ok(())
    }

    pub fn avcc_config(&mut self) -> UiResult<AvccConfig> {
        Ok(AvccConfig {
            nal_size_len: 4,
            sps_pps: self.headers.as_mut().into(),
        })
    }

    pub(super) fn encode(&mut self) -> UiResult<BytesMut> {
        let mut out = BytesMut::new();
        let mut encoder = IntraEncoder::new(self.width, self.height, self.fps as _)?;
        encoder.update_rgba(Canvas::as_rgba(self.fb.framebuffer()), &mut out)?;

        self.headers.clear();
        encoder.get_headers(&mut self.headers)?;
        Ok(out)
    }

    fn cache_file(&self, state: &UiState) -> Option<KeyframeCacheFile> {
        Some(KeyframeCacheFile::new(self.persist_dir.as_ref()?.join(state.cache_file_name()?)))
    }

    fn keyframe_cache_key(&self, state: &UiState) -> KeyframeCacheKey {
        KeyframeCacheKey {
            hash: state.cache_hash(),
            width: self.width as u32,
            height: self.height as u32,
            dpi: self.dpi.round() as u32,
        }
    }

    fn frame_from_keyframe_entry(&self, entry: KeyframeCacheEntry, latency: Duration) -> EncodedVideoFrame {
        let frame_len = entry.keyframe.len();
        EncodedVideoFrame {
            pts: Pts(Instant::now() + latency),
            width: self.width as _,
            height: self.height as _,
            data: BytesMut::from(entry.keyframe.as_slice()),
            framing: NalFraming::AnnexB,
            config: Some(Arc::new(AvccConfigExtended {
                hevc: false,
                avcc: AvccConfig {
                    nal_size_len: 4,
                    sps_pps: BytesMut::from(entry.sps_pps.as_slice()).into(),
                },
                video_latency: Duration::ZERO,
                width: self.width as _,
                height: self.height as _,
                respect_timestamps: true,
                view_area: [[0; 8]; 2],
            })),
            nal_offsets: Some(vec![NalChunk {
                prefix_start: 0,
                prefix_len: 4,
                data_size: frame_len.saturating_sub(4),
            }]),
            is_keyframe: Some(true),
            chacha_tag_buf: BytesMut::new(),
            header_buf: BytesMut::new(),
        }
    }

    fn try_load_keyframe_cache(&self, state: &UiState, latency: Duration) -> Option<EncodedVideoFrame> {
        let Some(_cache_file_name) = state.cache_file_name() else {
            return None;
        };
        let Some(cache) = self.cache_file(state) else {
            info!("UI keyframe cache disabled: persist_dir is not configured");
            return None;
        };

        match cache.load(&self.keyframe_cache_key(state)) {
            Ok(entry) => {
                info!("Loaded UI keyframe cache from {}", cache.path().display());
                Some(self.frame_from_keyframe_entry(entry, latency))
            }
            Err(KeyframeCacheFileError::NotFound) => {
                info!("UI keyframe cache not found at {}", cache.path().display());
                None
            }
            Err(KeyframeCacheFileError::OutOfDate) => {
                info!("UI keyframe cache is out of date at {}", cache.path().display());
                None
            }
            Err(err) => {
                warn!("Failed to load UI keyframe cache from {}: {err}", cache.path().display());
                None
            }
        }
    }

    fn store_keyframe_cache(&self, state: &UiState, frame: &BytesMut) {
        let Some(_cache_file_name) = state.cache_file_name() else {
            return;
        };
        let Some(cache) = self.cache_file(state) else {
            return;
        };

        let entry = KeyframeCacheEntry {
            sps_pps: self.headers.to_vec(),
            keyframe: frame.to_vec(),
        };
        match cache.store(&self.keyframe_cache_key(state), &entry) {
            Ok(()) => info!("Stored UI keyframe cache at {}", cache.path().display()),
            Err(err) => warn!("Failed to store UI keyframe cache at {}: {err}", cache.path().display()),
        }
    }

    #[trace_time(debug)]
    pub fn render_and_encode_frame(&mut self, state: UiState, latency: Duration) -> UiResult<EncodedVideoFrame> {
        if state.cache_file_name().is_some() {
            info!("UI renderer requested a cacheable state");
        }

        if let Some(frame) = self.try_load_keyframe_cache(&state, latency) {
            return Ok(frame);
        }

        self.update(state.clone())?;
        let frame = self.encode()?;
        let frame_len = frame.len();
        let config = self.avcc_config()?;

        if state.cache_file_name().is_some() {
            info!("Generated UI keyframe live");
        }
        self.store_keyframe_cache(&state, &frame);

        Ok(EncodedVideoFrame {
            pts: Pts(Instant::now() + latency),
            width: self.width as _,
            height: self.height as _,
            data: frame,
            framing: NalFraming::AnnexB,
            config: Some(Arc::new(AvccConfigExtended {
                hevc: false,
                avcc: config,
                video_latency: Duration::ZERO, // Ignored
                width: self.width as _,
                height: self.height as _,
                respect_timestamps: true,
                view_area: [[0; 8]; 2],
            })),
            nal_offsets: Some(vec![NalChunk {
                prefix_start: 0,
                prefix_len: 4,
                data_size: frame_len.saturating_sub(4),
            }]),
            is_keyframe: Some(true),
            chacha_tag_buf: BytesMut::new(),
            header_buf: BytesMut::new(),
        })
    }

    #[cfg(test)]
    pub fn framebuffer(&mut self) -> &catplay_fb::Surface {
        self.fb.framebuffer()
    }

    /// Draws everything again, even if nothing has changed.
    #[cfg(test)]
    pub fn redraw(&mut self, state: &UiState) {
        self.drawn = None;
        self.update(state.clone()).unwrap();
    }

    #[cfg(test)]
    pub fn export_img_to_disk(&mut self, path: PathBuf) -> UiResult<()> {
        self.fb.export_to_disk(path)?;
        Ok(())
    }

    #[cfg(test)]
    pub fn export_h264_to_disk(&mut self, path: PathBuf) -> UiResult<()> {
        let mut out = BytesMut::new();
        let encoded = self.encode()?;
        out.extend_from_slice(&self.headers);
        out.extend_from_slice(&encoded);
        std::fs::write(path, out)?;

        Ok(())
    }
}
