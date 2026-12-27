use bytes::BytesMut;
use std::{os::fd::OwnedFd, sync::Arc};

#[allow(unused)]
use crate::screen::ScreenFrame;
use crate::video::{AnnexBConverter, AvccConfigExtended, NalChunk, NalError, Pts};

/// How the NAL units in [EncodedVideoFrame::data] are told apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NalFraming {
    /// A 4-byte start code before each NAL unit
    #[default]
    AnnexB,
    /// AVCC/HVCC: the size of each NAL unit in `nal_size_len` bytes before it
    LengthPrefixed { nal_size_len: usize },
}

/// Represents incoming H264/HEVC video frame.
#[derive(Debug, Clone)]
pub struct EncodedVideoFrame {
    /// Optimal presentation timestamp, already adjusted by media clock
    pub pts: Pts,
    /// Width as described by last VideoConfig opcode
    pub width: u32,
    /// Height as described by last VideoConfig opcode
    pub height: u32,
    /// H264/HEVC data that are _expected_ to produce 1 full frame, framed as described by [Self::framing]
    pub data: BytesMut,
    /// Always Annex-B, unless the frame went to a sink that [accepts length prefixes](crate::screen::rx::ScreenReceiverSink::accepts_length_prefixed)
    pub framing: NalFraming,
    /// Optional copy of [AvccConfigExtended] relevant to this frame
    pub config: Option<Arc<AvccConfigExtended>>,
    /// Optional list of offsets where NAL segments really start, without AnnexB/AVCC header (if such analysis was performed).
    ///
    /// Can be used to inspect the packet before passing it to decoder.
    pub nal_offsets: Option<Vec<NalChunk>>,
    /// Keyframe status of this frame, if known
    pub is_keyframe: Option<bool>,

    /// 128b [ScreenFrame] header slice (optional)
    pub header_buf: BytesMut,
    /// 16b [ScreenFrame] ChaCha tag suffix slice (optional)
    pub chacha_tag_buf: BytesMut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YuvLayout {
    I420,
    Nv12,
}

#[derive(Debug)]
pub struct DmaBufPlane {
    pub fd: OwnedFd,
    pub offset: u32,
    pub pitch: u32,
    pub modifier: u64,
}

#[derive(Debug)]
pub struct DmaBufFrame {
    pub width: u32,
    pub height: u32,
    pub drm_format: u32,
    pub planes: Vec<DmaBufPlane>,
}

impl EncodedVideoFrame {
    pub fn is_known_keyframe(&self) -> bool {
        self.is_keyframe == Some(true)
    }

    /// Converts the data to Annex-B, unless it already is.
    pub fn into_annexb(mut self) -> Result<Self, NalError> {
        if let NalFraming::LengthPrefixed { nal_size_len } = self.framing {
            let mut converter = AnnexBConverter::with_cache(nal_size_len, self.nal_offsets.take().unwrap_or_default());
            self.data = converter.convert(&mut self.data, false)?;
            self.nal_offsets = Some(converter.offsets_cache);
            self.framing = NalFraming::AnnexB;
        }
        Ok(self)
    }
}

/// Represents structs which allow access to YUV-decoded buffers of previously-encoded H264 frames.
pub trait YuvDecoded {
    fn pts(&self) -> Pts;

    fn width(&self) -> u32;

    fn height(&self) -> u32;

    fn layout(&self) -> YuvLayout;

    fn yuv(&self) -> [&[u8]; 3];

    fn strides(&self) -> [usize; 3];

    fn plane_ptrs(&self) -> [*const u8; 3] {
        let yuv = self.yuv();
        [yuv[0].as_ptr(), yuv[1].as_ptr(), yuv[2].as_ptr()]
    }

    fn dmabuf(&self) -> Option<&DmaBufFrame> {
        None
    }
}
