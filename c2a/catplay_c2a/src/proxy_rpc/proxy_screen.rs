use async_trait::async_trait;
use catplay_carplay::{
    carplay_rx::AirPlayReceiverHandleRef,
    rtsp_frame::{RtspError, RtspResult},
    screen::{
        rx::ScreenReceiverSink,
        tx::{ScreenTransmitError, ScreenTransmitProxy, ScreenTransmitSink},
    },
    video::{AvccConfigExtended, EncodedVideoFrame},
};
use catplay_util::{AsyncShutdown, EventSleeper, EventToken, mpsc};
use log::{debug, warn};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::timeout,
};

pub enum ScreenProxyOp {
    IphoneConfig {
        config: AvccConfigExtended,
    },
    IphoneFrame {
        frame: EncodedVideoFrame,
        handle: AirPlayReceiverHandleRef,
        /// Frames before this one were left out, so the car can only go on with a keyframe.
        after_gap: bool,
        /// Lets the next frame in once dropped.
        slot: OwnedSemaphorePermit,
    },
    IphoneStreamStart {
        handle: AirPlayReceiverHandleRef,
    },
    IphoneStreamFinish,
}

impl ScreenProxyOp {
    pub fn is_frame(&self) -> bool {
        matches!(self, Self::IphoneFrame { .. })
    }
}

pub struct ScreenProxy {
    channel: mpsc::UnboundedSender<ScreenProxyOp>,
    handle: AirPlayReceiverHandleRef,
    slots: Arc<Semaphore>,
    after_gap: bool,
}

impl ScreenProxy {
    /// Frames on their way to the car's own queue. While all slots are taken nothing more is read from the iPhone,
    /// so TCP makes it slow down.
    const MAX_WAITING_FRAMES: usize = 2;
    /// How long to wait for a slot before leaving a frame out. The iPhone's session can't end while one waits.
    const SLOT_TIMEOUT: Duration = Duration::from_millis(500);

    pub fn new(handle: AirPlayReceiverHandleRef) -> (Self, mpsc::UnboundedReceiver<ScreenProxyOp>) {
        let channel = mpsc::unbounded();
        (Self::with_channel(handle, channel.0), channel.1)
    }

    pub fn with_channel(handle: AirPlayReceiverHandleRef, tx: mpsc::UnboundedSender<ScreenProxyOp>) -> Self {
        let _ = tx.unbounded_send(ScreenProxyOp::IphoneStreamStart { handle: handle.clone() });
        Self {
            channel: tx,
            handle,
            slots: Arc::new(Semaphore::new(Self::MAX_WAITING_FRAMES)),
            after_gap: false,
        }
    }
}

impl Drop for ScreenProxy {
    fn drop(&mut self) {
        let _ = self
            .channel
            .unbounded_send(ScreenProxyOp::IphoneStreamFinish);
    }
}

#[async_trait]
impl ScreenReceiverSink for ScreenProxy {
    async fn init(&mut self) -> RtspResult<()> {
        Ok(())
    }

    async fn set_avcc_config(&mut self, config: AvccConfigExtended) -> RtspResult<()> {
        let _ = self
            .channel
            .unbounded_send(ScreenProxyOp::IphoneConfig { config });
        Ok(())
    }

    fn accepts_length_prefixed(&self) -> bool {
        true
    }

    async fn process_frame(&mut self, frame: EncodedVideoFrame) -> RtspResult<()> {
        let slot = match self.slots.clone().try_acquire_owned() {
            Ok(slot) => slot,
            Err(_) => match timeout(Self::SLOT_TIMEOUT, self.slots.clone().acquire_owned()).await {
                Ok(slot) => slot.map_err(|_| RtspError::Closed)?,
                Err(_) => {
                    if !self.after_gap {
                        warn!("Car screen is blocked, dropping iPhone frames until it goes on");
                    }
                    self.after_gap = true;
                    return Ok(());
                }
            },
        };

        let after_gap = self.after_gap;
        self.after_gap &= !frame.is_known_keyframe();
        let _ = self.channel.unbounded_send(ScreenProxyOp::IphoneFrame {
            frame,
            handle: self.handle.clone(),
            after_gap,
            slot,
        });
        Ok(())
    }
}

impl AsyncShutdown for ScreenProxy {}

/// Passes iPhone frames on to the car, and wakes its owner only for everything else.
///
/// Being part of the owner's `sleep()`, a frame doesn't cost a round through its `reconcile()`, and a car that is behind
/// makes frames wait here without holding up anything else. That is cancel safe, as there is no await between taking a
/// frame and queueing it.
pub(super) struct FrameForwarder<'a> {
    pub iphone: Option<&'a mut mpsc::UnboundedReceiver<ScreenProxyOp>>,
    /// Without a car screen, frames wake the owner too.
    pub car: Option<&'a mut ScreenTransmitProxy>,
    pub display: ForwardedDisplay<'a>,
}

/// Which display to ask the iPhone for a keyframe for.
#[derive(Clone, Copy)]
pub(super) enum ForwardedDisplay<'a> {
    Main,
    Alt { uuid: Option<&'a str> },
}

impl ForwardedDisplay<'_> {
    fn request_keyframe(self, iphone: &AirPlayReceiverHandleRef) {
        match self {
            Self::Main => iphone.request_keyframe(),
            Self::Alt { uuid: Some(uuid) } => iphone.request_display_keyframe(uuid),
            Self::Alt { uuid: None } => warn!("Cannot request alt screen keyframe without display UUID"),
        }
    }
}

impl EventSleeper for FrameForwarder<'_> {
    async fn sleep(&mut self) -> Option<EventToken> {
        let iphone = self.iphone.as_mut()?;
        loop {
            if iphone.peek().is_none() {
                iphone.sleep().await?;
            }
            let Some(car) = self.car.as_mut() else {
                return Some(EventToken(1));
            };
            if !iphone.peek().is_some_and(ScreenProxyOp::is_frame) {
                return Some(EventToken(1));
            }
            if car.would_block() {
                car.frame_consumed().await;
                continue;
            }

            let Some(ScreenProxyOp::IphoneFrame {
                frame,
                handle,
                after_gap,
                slot,
            }) = iphone.take()
            else {
                continue;
            };
            let result = match after_gap && !frame.is_known_keyframe() {
                true => Err((ScreenTransmitError::NeedsKeyframe, frame)),
                false => car.try_push_frame(frame),
            };
            match result {
                Ok(()) => debug!("Proxied iPhone frame"),
                Err((ScreenTransmitError::NeedsKeyframe, _)) => {
                    warn!("Dropping iPhone delta frame, requesting a keyframe ASAP");
                    self.display.request_keyframe(&handle);
                }
                Err((err, _)) => warn!("Sink rejected iPhone frame?: {err}"),
            }
            drop(slot);
        }
    }
}
