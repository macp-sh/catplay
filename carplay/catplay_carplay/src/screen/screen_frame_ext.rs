use std::{
    mem,
    sync::Arc,
    time::{Duration, Instant},
};

use bytes::BytesMut;
use catplay_plist::{PlistSerializable, plist_struct};
use log::{debug, warn};

use crate::{
    clock::{MediaClock, NtpU64},
    screen::{ScreenFlag, ScreenFrame, ScreenOpCode, Value64},
    video::{
        AnnexBConverter, AnnexBIter, AvccConfig, AvccConfigExtended, EncodedVideoFrame, HevcNalType, NalChunk, NalError, NalFraming,
        NalType, avcc_config_deserialize, avcc_config_serialize, hvcc_config_deserialize, hvcc_config_serialize,
        hvcc_sample_entry_extract_codec_config, hvcc_write_stsd_atom_from_old_format_with_tags,
    },
};

impl ScreenFrame {
    /// Converts Annex-B data to the length prefixes of AVCC/HVCC.
    fn convert_to_length_prefixed(&mut self, nal_size_len: usize) -> Result<(), NalError> {
        if nal_size_len != 4 {
            // In transmit mode, we don't support legacy nal_size_len configurations != 4
            return Err(NalError::Param);
        }
        debug!("AnnexB -> HVCC/AVCC; cache size {}", self.nal_offset_cache.len());

        let mut converter = AnnexBConverter::with_cache(nal_size_len, mem::take(&mut self.nal_offset_cache));
        self.data = converter.convert(&mut self.data, true)?;
        self.nal_offset_cache = converter.offsets_cache;
        Ok(())
    }

    /// Convert [EncodedVideoFrame] back to [ScreenFrame] in an optimal fashion.
    ///
    /// Data that already has length prefixes of the right size is passed on untouched.
    pub fn video_proxied(mut other: EncodedVideoFrame, nal_size_len: usize, clock: &dyn MediaClock) -> Result<Self, NalError> {
        let mut me = if other.framing == (NalFraming::LengthPrefixed { nal_size_len }) {
            Self::video_avcc(other.data, other.pts.0, clock)
        } else {
            other = other.into_annexb()?;
            Self::video_annexb_cached(other.data, nal_size_len, other.pts.0, clock, other.nal_offsets.unwrap_or_default())?
        };
        me.header_buf = other.header_buf;
        me.chacha_tag_buf = other.chacha_tag_buf;

        debug!(
            "<- ScreenFrame header={:?} data={:?} chacha={:?}",
            me.header_buf.as_ptr(),
            me.data.as_ptr(),
            me.chacha_tag_buf.as_ptr(),
        );

        Ok(me)
    }

    /// Create video frame from AnnexB buffer, converting it to AVCC/HVCC.
    pub fn video_annexb(data: BytesMut, nal_size_len: usize, pts: Instant, clock: &dyn MediaClock) -> Result<Self, NalError> {
        Self::video_annexb_cached(data, nal_size_len, pts, clock, Vec::new())
    }

    /// Create video frame from AnnexB buffer, converting it to AVCC/HVCC using cached NAL offsets.
    pub fn video_annexb_cached(
        data: BytesMut,
        nal_size_len: usize,
        pts: Instant,
        clock: &dyn MediaClock,
        cache: Vec<NalChunk>,
    ) -> Result<Self, NalError> {
        let mut me = Self::video_avcc(data, pts, clock);
        me.nal_offset_cache = cache;
        me.convert_to_length_prefixed(nal_size_len)?;
        Ok(me)
    }

    /// Create video frame from AVCC/HVCC buffer.
    pub fn video_avcc(data: BytesMut, pts: Instant, clock: &dyn MediaClock) -> Self {
        let mut frame: ScreenFrame = ScreenFrame::default();
        let header = &mut frame.header;
        header.opcode = ScreenOpCode::VideoFrame;
        header.params[0] = Value64::from_u64(clock.encode_local(pts).0);

        frame.data = data;
        frame
    }

    /// Decode AVCC/HVCC video frame and convert payload to AnnexB.
    pub fn video_decode(self, config: &AvccConfigExtended, clock: &dyn MediaClock) -> Result<Option<EncodedVideoFrame>, NalError> {
        self.video_decode_raw(&Arc::new(config.clone()), clock)?
            .map(EncodedVideoFrame::into_annexb)
            .transpose()
    }

    /// Decode AVCC/HVCC video frame and leave the payload as it is, which is all that [Self::video_proxied] needs.
    pub fn video_decode_raw(self, config: &Arc<AvccConfigExtended>, clock: &dyn MediaClock) -> Result<Option<EncodedVideoFrame>, NalError> {
        if self.header.opcode != ScreenOpCode::VideoFrame || self.data.is_empty() {
            return Ok(None);
        }

        let nal_size_len = config.avcc.nal_size_len;
        let pts = self.header.params[0].as_u64();
        let now = Instant::now();
        let mut pts_decoded = clock.decode_remote(NtpU64(pts));
        if !config.respect_timestamps {
            pts_decoded.replace(now);
        }

        let is_keyframe = Self::validate_nals(&self.data, nal_size_len, config.hevc)?;

        debug!(
            "-> ScreenFrame header={:?} data={:?} chacha={:?} keyframe={is_keyframe}",
            self.header_buf.as_ptr(),
            self.data.as_ptr(),
            self.chacha_tag_buf.as_ptr(),
        );

        Ok(Some(EncodedVideoFrame {
            pts: pts_decoded.unwrap_or(now).into(),
            width: config.width,
            height: config.height,
            data: self.data,
            framing: NalFraming::LengthPrefixed { nal_size_len },
            config: Some(config.clone()),
            nal_offsets: None,
            is_keyframe: Some(is_keyframe),
            chacha_tag_buf: self.chacha_tag_buf,
            header_buf: self.header_buf,
        }))
    }

    /// Checks that the length prefixes add up and returns whether any NAL unit is a keyframe slice.
    ///
    /// The slice is not always first: an access unit delimiter, SEI or parameter sets may come before it.
    fn validate_nals(data: &[u8], nal_size_len: usize, hevc: bool) -> Result<bool, NalError> {
        let mut is_keyframe = false;
        for chunk in AnnexBIter::length_prefixed(data, nal_size_len) {
            let chunk = chunk?;
            if chunk.data_size == 0 {
                continue;
            }
            let header = data[chunk.prefix_start + chunk.prefix_len];
            is_keyframe |= match hevc {
                true => HevcNalType::from_byte(header).is_irap(),
                false => NalType::from_byte(header).is_keyframe(),
            };
        }
        Ok(is_keyframe)
    }

    pub fn config(avcc: &AvccConfigExtended) -> Self {
        let mut frame = ScreenFrame::default();
        let header = &mut frame.header;
        header.opcode = ScreenOpCode::VideoConfig;
        header.params[1] = Value64::from_f32_floor(avcc.width, avcc.height);
        header.params[3] = Value64::new(avcc.view_area[0]);
        header.params[4] = Value64::new(avcc.view_area[1]);
        header.small_param[1] |= ScreenFlag::Encrypted.bits();

        if avcc.respect_timestamps {
            header.small_param[1] |= ScreenFlag::RespectTimestamps.bits();
        }

        if avcc.hevc {
            if let Some(hvcc) = hvcc_config_serialize(&avcc.avcc) {
                header.small_param[1] |= ScreenFlag::UseFormatDescription.bits();
                let stsd = hvcc_write_stsd_atom_from_old_format_with_tags(avcc.width, avcc.height, &hvcc, *b"hvc1", *b"hvcC");
                frame.data.extend_from_slice(&stsd);
            }
        } else if let Some(data) = avcc_config_serialize(&avcc.avcc) {
            // From AnnexB
            frame.data.extend_from_slice(&data);
        }

        frame
    }

    pub fn flags(&self) -> ScreenFlag {
        ScreenFlag::from_bits_truncate(self.header.small_param[1])
    }

    pub fn config_decode(&self, video_latency: Duration) -> Option<AvccConfigExtended> {
        if self.header.opcode != ScreenOpCode::VideoConfig {
            return None;
        }

        let (width, height) = self.header.params[1].as_f32_floor();

        let flags = self.flags();
        let (avcc, hevc) = if flags.contains(ScreenFlag::UseFormatDescription) {
            let (tag, payload) = hvcc_sample_entry_extract_codec_config(&self.data)?;
            if &tag == b"avcC" {
                (avcc_config_deserialize(&payload)?, false)
            } else if &tag == b"hvcC" {
                let hvcc = hvcc_config_deserialize(&payload)?;
                (
                    AvccConfig {
                        nal_size_len: hvcc.nal_size_len,
                        sps_pps: hvcc.vps_sps_pps,
                    },
                    true,
                )
            } else {
                return None;
            }
        } else {
            (avcc_config_deserialize(&self.data)?, false)
        };

        Some(AvccConfigExtended {
            hevc,
            avcc,
            video_latency,
            width,
            height,
            respect_timestamps: flags.contains(ScreenFlag::RespectTimestamps),
            view_area: [self.header.params[3].serialize(), self.header.params[4].serialize()],
        })
    }

    pub fn keep_alive() -> Self {
        let mut frame = ScreenFrame::default();
        let header = &mut frame.header;
        header.opcode = ScreenOpCode::KeepAlive;
        frame
    }

    pub fn keep_alive_with_stats(stats: &ScreenSenderStats) -> Self {
        let Ok(body) = stats.pencode() else {
            return Self::keep_alive();
        };
        let mut frame = ScreenFrame::default();
        frame.header.opcode = ScreenOpCode::KeepAliveWithBody;
        frame.header.params[14] = Value64::from_f32(0.0, body.len() as f32);
        frame.data = body;
        frame
    }

    pub fn sender_stats_decode(&self) -> Option<ScreenSenderStats> {
        if self.header.opcode != ScreenOpCode::KeepAliveWithBody {
            return None;
        }

        match ScreenSenderStats::pdecode(&self.data) {
            Ok(stats) => Some(stats),
            Err(e) => {
                warn!("Unreadable keep-alive body ({} bytes): {e:?}", self.data.len());
                None
            }
        }
    }
}

plist_struct! {
    pub struct ScreenSenderStats {
        /// Bytes per second written to the screen socket over the last interval.
        pub tx_usage_avg: f64,
        #[plist(rename = "encoderCurrentFPS")]
        pub encoder_current_fps: u32,
        pub sent_frames_avg: u32,
        pub queued_frames_avg: u32,
        pub loss_avg: f64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::MediaClockSession;

    const H264_AUD: &[u8] = &[0x09, 0x10];
    const H264_SEI: &[u8] = &[0x06, 0x05, 0x01];
    const H264_SPS: &[u8] = &[0x67, 0x42, 0xe0, 0x1e];
    const H264_PPS: &[u8] = &[0x68, 0xce];
    const H264_IDR: &[u8] = &[0x65, 0x88, 0x84];
    const H264_P: &[u8] = &[0x41, 0x9a, 0x02];

    fn config(hevc: bool, nal_size_len: usize) -> Arc<AvccConfigExtended> {
        Arc::new(AvccConfigExtended {
            hevc,
            avcc: AvccConfig {
                nal_size_len,
                sps_pps: vec![],
            },
            video_latency: Duration::ZERO,
            width: 800,
            height: 480,
            respect_timestamps: false,
            view_area: [[0; 8]; 2],
        })
    }

    fn payload(nals: &[&[u8]], nal_size_len: usize) -> Vec<u8> {
        let mut out = vec![];
        for nal in nals {
            out.extend_from_slice(&(nal.len() as u32).to_be_bytes()[4 - nal_size_len..]);
            out.extend_from_slice(nal);
        }
        out
    }

    fn received(payload: &[u8]) -> ScreenFrame {
        ScreenFrame::video_avcc(BytesMut::from(payload), Instant::now(), &MediaClockSession::new())
    }

    fn is_keyframe(hevc: bool, nals: &[&[u8]]) -> bool {
        received(&payload(nals, 4))
            .video_decode(&config(hevc, 4), &MediaClockSession::new())
            .unwrap()
            .unwrap()
            .is_known_keyframe()
    }

    #[test]
    fn h264_keyframe_is_found_behind_other_nals() {
        assert!(is_keyframe(false, &[H264_IDR]));
        assert!(is_keyframe(false, &[H264_AUD, H264_SPS, H264_PPS, H264_IDR]));
        assert!(is_keyframe(false, &[H264_SEI, H264_IDR, H264_IDR]));

        assert!(!is_keyframe(false, &[H264_P]));
        assert!(!is_keyframe(false, &[H264_AUD, H264_SEI, H264_P]));
        assert!(!is_keyframe(false, &[H264_AUD, H264_SPS, H264_PPS]));
        assert!(!is_keyframe(false, &[&[], H264_P]));
    }

    #[test]
    fn hevc_keyframe_is_found_behind_other_nals() {
        let nal = |nal_type: u8| [nal_type << 1, 1, 0xaa];
        let (trail, idr, cra) = (nal(1), nal(19), nal(21));
        let (vps, sps, pps, aud, sei) = (nal(32), nal(33), nal(34), nal(35), nal(39));

        assert!(is_keyframe(true, &[&aud, &vps, &sps, &pps, &sei, &idr]));
        assert!(is_keyframe(true, &[&aud, &cra]));
        assert!(!is_keyframe(true, &[&aud, &sei, &trail]));
    }

    #[test]
    fn broken_length_prefixes_are_rejected() {
        let mut data = payload(&[H264_AUD, H264_IDR], 4);
        data.pop();
        for data in [&data[..], &[0, 0], &[0xff, 0xff, 0xff, 0xff, 0x65]] {
            assert!(
                received(data)
                    .video_decode_raw(&config(false, 4), &MediaClockSession::new())
                    .is_err()
            );
        }
    }

    #[test]
    fn proxied_frame_keeps_its_bytes_and_its_buffer() {
        let clock = MediaClockSession::new();
        for nal_size_len in [2, 4] {
            let data = payload(&[H264_AUD, H264_SPS, H264_PPS, H264_IDR], nal_size_len);
            let frame = received(&data);
            let buffer = frame.data.as_ptr();

            let decoded = frame
                .video_decode_raw(&config(false, nal_size_len), &clock)
                .unwrap()
                .unwrap();
            assert_eq!(decoded.framing, NalFraming::LengthPrefixed { nal_size_len });

            let proxied = ScreenFrame::video_proxied(decoded, nal_size_len, &clock).unwrap();
            assert_eq!(proxied.data, data);
            assert_eq!(proxied.data.as_ptr(), buffer);
        }
    }

    #[test]
    fn annexb_offsets_match_the_converted_data() {
        let clock = MediaClockSession::new();
        let nals = [H264_AUD, H264_SPS, H264_PPS, H264_IDR];
        for nal_size_len in [1, 2, 3, 4] {
            let data = payload(&nals, nal_size_len);
            let decoded = received(&data)
                .video_decode(&config(false, nal_size_len), &clock)
                .unwrap()
                .unwrap();
            assert_eq!(decoded.framing, NalFraming::AnnexB);

            let offsets = decoded.nal_offsets.clone().unwrap();
            assert_eq!(offsets.len(), nals.len());
            for (chunk, nal) in offsets.iter().zip(nals) {
                let start = chunk.prefix_start + chunk.prefix_len;
                assert_eq!(decoded.data[chunk.prefix_start..start], [0, 0, 0, 1]);
                assert_eq!(&decoded.data[start..start + chunk.data_size], nal);
            }

            let proxied = ScreenFrame::video_proxied(decoded, 4, &clock).unwrap();
            assert_eq!(proxied.data, payload(&nals, 4));
        }
    }

    #[test]
    fn length_prefixes_of_another_size_are_converted() {
        let clock = MediaClockSession::new();
        let decoded = received(&payload(&[H264_AUD, H264_IDR], 2))
            .video_decode_raw(&config(false, 2), &clock)
            .unwrap()
            .unwrap();
        let proxied = ScreenFrame::video_proxied(decoded, 4, &clock).unwrap();
        assert_eq!(proxied.data, payload(&[H264_AUD, H264_IDR], 4));
    }
}
