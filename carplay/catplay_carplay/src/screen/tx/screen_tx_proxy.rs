use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use catplay_util::{event_select, notify::Notify};
use log::debug;

use crate::{
    screen::tx::{
        screen_tx_session::ScreenTransmitOp,
        screen_tx_sink::{ScreenTransmitError, ScreenTransmitSink},
    },
    video::{AvccConfigExtended, EncodedVideoFrame},
};

/// What [ScreenTransmitProxy] hands over to [ScreenTransmitSession](crate::screen::tx::ScreenTransmitSession).
#[derive(Default)]
pub struct ScreenTransmitQueue {
    ops: VecDeque<ScreenTransmitOp>,
    frames: usize,
    closed: bool,
}

impl ScreenTransmitQueue {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            ops: VecDeque::with_capacity(capacity),
            ..Default::default()
        }
    }

    pub fn push(&mut self, op: ScreenTransmitOp) {
        self.frames += usize::from(op.is_frame());
        self.ops.push_back(op);
    }

    pub fn pop(&mut self) -> Option<ScreenTransmitOp> {
        let op = self.ops.pop_front()?;
        self.frames -= usize::from(op.is_frame());
        Some(op)
    }

    /// Everything waiting, configs included.
    pub fn len(&self) -> usize {
        self.ops.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    pub fn frames(&self) -> usize {
        self.frames
    }

    pub fn close(&mut self) {
        self.closed = true;
    }
}

pub struct ScreenTransmitProxy {
    stream_latency: Duration,

    queue: Arc<Mutex<ScreenTransmitQueue>>,
    notify_frame_added: Notify,
    notify_frame_consumed: Notify,
    max_queued_frames: usize,
    last_config: Option<Arc<AvccConfigExtended>>,

    needs_keyframe: bool,
}

impl ScreenTransmitProxy {
    pub fn new(
        stream_latency: Duration,
        queue: Arc<Mutex<ScreenTransmitQueue>>,
        notify_frame_added: Notify,
        notify_frame_consumed: Notify,
        max_queue: usize,
    ) -> Self {
        Self {
            stream_latency,
            queue,
            notify_frame_added,
            notify_frame_consumed,
            max_queued_frames: max_queue,
            last_config: None,
            needs_keyframe: true,
        }
    }

    /// True if [ScreenTransmitSink::push_frame] would have to wait.
    pub fn would_block(&self) -> bool {
        let queue = self.queue.lock().unwrap();
        !queue.closed && queue.frames >= self.max_queued_frames
    }

    /// Accepts nothing but a keyframe next, as at the start. For when the frames come from another source from here on.
    pub fn require_keyframe(&mut self) {
        self.needs_keyframe = true;
    }

    /// Waits until the session has taken a frame or closed. May return early, so check [Self::would_block] again.
    pub async fn frame_consumed(&mut self) {
        event_select!(self.notify_frame_consumed);
    }

    fn push_config(
        queue: &mut ScreenTransmitQueue,
        last_config: &mut Option<Arc<AvccConfigExtended>>,
        added: &Notify,
        config: &Arc<AvccConfigExtended>,
    ) {
        if last_config
            .as_ref()
            .is_some_and(|last| Arc::ptr_eq(last, config))
        {
            return;
        }
        if last_config.as_ref() != Some(config) {
            queue.push(ScreenTransmitOp::Configure(config.clone()));
            added.notify();
        }
        *last_config = Some(config.clone());
    }
}

impl ScreenTransmitSink for ScreenTransmitProxy {
    fn stream_latency(&self) -> Duration {
        self.stream_latency
    }

    fn queue_len(&self) -> usize {
        self.queue.lock().unwrap().frames()
    }

    fn queue_max(&self) -> usize {
        self.max_queued_frames
    }

    fn is_full(&self) -> bool {
        self.queue_len() >= self.queue_max()
    }

    fn is_closed(&self) -> bool {
        self.queue.lock().unwrap().closed
    }

    fn push_avcc_config(&mut self, config: AvccConfigExtended) -> Result<(), ScreenTransmitError> {
        let mut queue = self.queue.lock().unwrap();
        if queue.closed {
            return Err(ScreenTransmitError::Closed);
        }

        Self::push_config(&mut queue, &mut self.last_config, &self.notify_frame_added, &Arc::new(config));
        Ok(())
    }

    fn needs_keyframe(&self) -> bool {
        self.needs_keyframe
    }

    fn try_push_frame(&mut self, frame: EncodedVideoFrame) -> Result<(), (ScreenTransmitError, EncodedVideoFrame)> {
        let mut queue = self.queue.lock().unwrap();
        if queue.closed {
            return Err((ScreenTransmitError::Closed, frame));
        }

        if let Some(config) = frame.config.as_ref() {
            Self::push_config(&mut queue, &mut self.last_config, &self.notify_frame_added, config);
        }

        if self.last_config.is_none() {
            return Err((ScreenTransmitError::NotConfigured, frame));
        }

        if self.needs_keyframe && !frame.is_known_keyframe() {
            return Err((ScreenTransmitError::NeedsKeyframe, frame));
        }

        if queue.frames >= self.max_queued_frames {
            return Err((ScreenTransmitError::QueueOverflow, frame));
        }

        queue.push(ScreenTransmitOp::Frame(frame));
        self.notify_frame_added.notify();
        self.needs_keyframe = false;
        Ok(())
    }

    async fn push_frame(&mut self, mut frame: EncodedVideoFrame) -> Result<(), (ScreenTransmitError, EncodedVideoFrame)> {
        loop {
            match self.try_push_frame(frame) {
                Err((ScreenTransmitError::QueueOverflow, rejected)) => frame = rejected,
                result => return result,
            }
            self.frame_consumed().await;
        }
    }
}

/// Frames that are still queued are sent anyway: the session goes on until its stream is torn down.
impl Drop for ScreenTransmitProxy {
    fn drop(&mut self) {
        debug!("Screen transmitter was dropped!");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cipher::AirPlayStreamEncryption,
        clock::MediaClockSession,
        rtsp_frame::RtspResult,
        screen::{ScreenFrame, ScreenFrameCodec, ScreenOpCode, tx::ScreenTransmitSession},
        video::{AvccConfig, NalFraming},
    };
    use bytes::BytesMut;
    use catplay_tokio::{TcpSession, TcpSink};
    use futures::FutureExt;
    use std::time::Instant;

    const MAX: usize = 3;

    #[derive(Default)]
    struct Sink(Vec<ScreenOpCode>);

    impl TcpSink<ScreenTransmitSession> for Sink {
        fn codec_mut(&mut self) -> &mut ScreenFrameCodec {
            unimplemented!()
        }
        fn is_writable(&self) -> bool {
            true
        }
        fn write(&mut self, item: ScreenFrame) -> RtspResult<()> {
            self.0.push(item.header.opcode);
            Ok(())
        }
        fn write_composite(&mut self, item: ScreenFrame) -> RtspResult<()> {
            self.write(item)
        }
    }

    fn stream() -> (ScreenTransmitSession, ScreenTransmitProxy) {
        ScreenTransmitSession::new(
            AirPlayStreamEncryption::None,
            1,
            Box::new(MediaClockSession::new()),
            MAX,
            Duration::ZERO,
            false,
            Duration::ZERO,
        )
    }

    fn frame(is_keyframe: bool) -> EncodedVideoFrame {
        EncodedVideoFrame {
            pts: Instant::now().into(),
            width: 800,
            height: 480,
            data: BytesMut::from(&[0, 0, 0, 1, 0x65][..]),
            framing: NalFraming::LengthPrefixed { nal_size_len: 4 },
            config: Some(Arc::new(AvccConfigExtended {
                hevc: false,
                avcc: AvccConfig {
                    nal_size_len: 4,
                    sps_pps: vec![0, 0, 0, 1, 0x67, 0x42, 0xe0, 0x1e, 0, 0, 0, 1, 0x68, 0xce],
                },
                video_latency: Duration::ZERO,
                width: 800,
                height: 480,
                respect_timestamps: true,
                view_area: [[0; 8]; 2],
            })),
            nal_offsets: None,
            is_keyframe: Some(is_keyframe),
            header_buf: BytesMut::new(),
            chacha_tag_buf: BytesMut::new(),
        }
    }

    #[tokio::test]
    async fn queue_holds_exactly_its_maximum() {
        let (mut session, mut proxy) = stream();
        for queued in 0..MAX {
            assert_eq!(proxy.queue_len(), queued);
            assert!(!proxy.is_full() && !proxy.would_block());
            proxy.try_push_frame(frame(true)).unwrap();
        }
        assert_eq!(proxy.queue_len(), MAX);
        assert!(proxy.is_full() && proxy.would_block());
        assert!(matches!(
            proxy.try_push_frame(frame(true)),
            Err((ScreenTransmitError::QueueOverflow, _))
        ));

        session.reconcile(&mut Sink::default()).await.unwrap();
        assert_eq!(proxy.queue_len(), 0);
        assert!(!proxy.is_full());
    }

    #[tokio::test]
    async fn push_waits_for_a_slot_and_ends_when_the_session_closes() {
        let (mut session, mut proxy) = stream();
        for _ in 0..MAX {
            proxy.push_frame(frame(true)).await.unwrap();
        }
        assert!(proxy.push_frame(frame(true)).now_or_never().is_none());

        let (pushed, _) = tokio::join!(proxy.push_frame(frame(true)), async {
            session.reconcile(&mut Sink::default()).await.unwrap();
        });
        pushed.unwrap();

        while !proxy.is_full() {
            proxy.push_frame(frame(true)).await.unwrap();
        }
        let (pushed, _) = tokio::join!(proxy.push_frame(frame(true)), async { drop(session) });
        assert!(matches!(pushed, Err((ScreenTransmitError::Closed, _))));
        assert!(!proxy.would_block());
    }

    #[tokio::test]
    async fn config_is_sent_once_and_before_the_first_frame() {
        let (mut session, mut proxy) = stream();
        assert!(matches!(
            proxy.try_push_frame(frame(false)),
            Err((ScreenTransmitError::NeedsKeyframe, _))
        ));
        proxy.try_push_frame(frame(true)).unwrap();
        proxy.try_push_frame(frame(false)).unwrap();

        let mut sink = Sink::default();
        session.reconcile(&mut sink).await.unwrap();
        assert_eq!(
            sink.0,
            [ScreenOpCode::VideoConfig, ScreenOpCode::VideoFrame, ScreenOpCode::VideoFrame]
        );
    }

    #[tokio::test]
    async fn required_keyframe_holds_back_other_frames() {
        let (_session, mut proxy) = stream();
        proxy.try_push_frame(frame(true)).unwrap();
        proxy.require_keyframe();
        assert!(matches!(
            proxy.try_push_frame(frame(false)),
            Err((ScreenTransmitError::NeedsKeyframe, _))
        ));
        proxy.try_push_frame(frame(true)).unwrap();
        proxy.try_push_frame(frame(false)).unwrap();
    }

    /// The car session fails if a screen session ends by itself, so dropping the proxy must not end it.
    #[tokio::test]
    async fn dropping_the_proxy_sends_what_is_queued_without_an_error() {
        let (mut session, mut proxy) = stream();
        for _ in 0..MAX {
            proxy.try_push_frame(frame(true)).unwrap();
        }
        drop(proxy);

        let mut sink = Sink::default();
        session.reconcile(&mut sink).await.unwrap();
        assert_eq!(
            sink.0
                .iter()
                .filter(|op| **op == ScreenOpCode::VideoFrame)
                .count(),
            MAX
        );
        session.reconcile(&mut sink).await.unwrap();
    }
}
