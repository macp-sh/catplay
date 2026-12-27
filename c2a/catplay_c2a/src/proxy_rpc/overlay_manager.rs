use super::proxy_screen::{ForwardedDisplay, FrameForwarder, ScreenProxyOp};
use crate::{
    proxy_rpc::OverlayPolicyDefault,
    ui::{UiRenderer, UiResult, UiState},
};
use catplay_carplay::{
    carplay_rx::AirPlayReceiverHandleRef,
    carplay_tx::TeardownGuard,
    screen::tx::{ScreenTransmitError, ScreenTransmitProxy, ScreenTransmitSink},
    video::EncodedVideoFrame,
};
use catplay_util::{
    Deadline, EventReconciler, EventSleeper, EventToken, deadline, deadline_after, event_select, futures_xordered::FuturesOrdered, mpsc,
};
use futures::{FutureExt, future::BoxFuture};
use log::{debug, error, info, warn};
use std::{
    mem,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::task::spawn_blocking;

const OVERLAY_REPEAT: Duration = Duration::from_millis(500);
/// When to try again after the car had no room for an overlay frame.
const OVERLAY_RETRY: Duration = Duration::from_millis(50);
const OVERLAY_LATENCY: Duration = Duration::from_millis(75);

pub struct OverlayManager {
    width: u32,
    height: u32,
    fps: u32,
    dpi: f32,
    persist_dir: Option<PathBuf>,
    lazy_screen: Option<TeardownGuard<ScreenTransmitProxy>>,

    overlay_render_queue: FuturesOrdered<BoxFuture<'static, UiResult<EncodedVideoFrame>>>,
    overlay_current: Option<UiState>,
    overlay_last_keyframe: Option<EncodedVideoFrame>,
    next_overlay_repeat: Deadline,

    iphone_peer: Option<AirPlayReceiverHandleRef>,

    iphone_screen_rx: Option<mpsc::UnboundedReceiver<ScreenProxyOp>>,
    iphone_screen_active: bool,

    renderer: Option<Arc<Mutex<UiRenderer>>>,

    policy: OverlayPolicyDefault,
    // stream_state: ResourceTransferType,
}

impl OverlayManager {
    pub fn new(width: u32, height: u32, fps: u32, dpi: f32, persist_dir: Option<PathBuf>) -> Self {
        Self {
            width,
            height,
            fps,
            dpi,
            persist_dir,

            overlay_render_queue: Default::default(),
            overlay_current: None,
            overlay_last_keyframe: None,
            next_overlay_repeat: Deadline::Never,

            iphone_peer: None,

            iphone_screen_rx: None,
            iphone_screen_active: false,

            renderer: None,

            policy: OverlayPolicyDefault::new(),
            lazy_screen: None,
        }
    }

    pub fn set_car_peer(&mut self, lazy_screen: TeardownGuard<ScreenTransmitProxy>) {
        self.lazy_screen.replace(lazy_screen);
        // A new car screen stream (e.g. after the reverse camera hands the screen back) only accepts a keyframe
        // first. On a still CarPlay screen the iPhone may send nothing new on its own, leaving the car screen blank
        // while audio plays, so ask it for a keyframe now.
        if let Some(iphone) = self.iphone_peer.as_mut() {
            info!("Car screen stream set up: asking the iPhone for a keyframe");
            iphone.request_keyframe();
        }
    }

    pub fn drop_car_peer(&mut self) -> Option<TeardownGuard<ScreenTransmitProxy>> {
        self.next_overlay_repeat = Deadline::Never;
        self.lazy_screen.take()
    }

    pub fn has_car_peer(&mut self) -> bool {
        self.lazy_screen.is_some()
    }

    pub fn set_iphone_peer(&mut self, iphone: Option<AirPlayReceiverHandleRef>) {
        self.iphone_peer = iphone;
    }

    pub fn set_iphone_peer_screen(&mut self, screen: Option<mpsc::UnboundedReceiver<ScreenProxyOp>>) {
        self.iphone_screen_rx = screen;
        self.iphone_screen_active = false;
        if let Some(peer) = self.iphone_peer.as_mut() {
            peer.request_keyframe();
        }
    }

    pub fn on_hid_interact(&mut self) -> bool {
        self.policy.on_hid_interact()
    }

    fn clear_render_queue(&mut self) {
        std::mem::take(&mut self.overlay_render_queue);
        self.release_renderer();
    }

    fn reset_overlay(&mut self) {
        self.overlay_current.take();
        self.overlay_last_keyframe.take();
        self.next_overlay_repeat = Deadline::Never;

        if let Some(iphone) = self.iphone_peer.as_mut() {
            iphone.request_keyframe();
        }
    }

    fn reconcile_screen_iphone(&mut self) {
        // [FrameForwarder] takes the frames that can go to the car
        let forwarding = self.overlay_current.is_none() && self.lazy_screen.is_some();
        let Some(op) = self
            .iphone_screen_rx
            .as_mut()
            .and_then(|rx| match rx.peek() {
                Some(op) if op.is_frame() && forwarding => None,
                _ => rx.take(),
            })
        else {
            return;
        };

        match op {
            ScreenProxyOp::IphoneFrame { .. } if self.overlay_current.is_some() => {
                debug!("Dropping iPhone frame because overlay is active");
            }
            ScreenProxyOp::IphoneFrame { .. } => warn!("Dropping frame, no screen"),
            ScreenProxyOp::IphoneStreamStart { .. } => self.iphone_screen_active = true,
            ScreenProxyOp::IphoneStreamFinish => self.iphone_screen_active = false,
            ScreenProxyOp::IphoneConfig { .. } => {}
        }
    }

    fn reconcile_overlay_frame(&mut self) {
        let Some(lazy_screen) = self.lazy_screen.as_ref() else {
            return;
        };

        // Check if we have a FIFO rendered frame to publish
        match self.overlay_render_queue.take() {
            Some(Ok(frame)) => {
                if self.overlay_current.is_some() {
                    self.overlay_last_keyframe.replace(frame);
                    self.send_overlay_keyframe();
                } else {
                    warn!("Dropped rendered overlay frame, because overlay is already disabled by now");
                }
                return;
            }
            Some(Err(err)) => error!("Failed to render overlay frame: {err}"),
            None => {}
        }

        // If last overlay was rendered before SETUP, unglitch by sending a copy of the overlay keyframe
        let repeat_due = matches!(self.next_overlay_repeat, Deadline::SleepUntil(at) if at <= Instant::now());
        if self.overlay_current.is_some() && (lazy_screen.needs_keyframe() || repeat_due) {
            self.send_overlay_keyframe();
        }
    }

    /// Every overlay frame is a keyframe, so one that doesn't fit can be left out: a later try sends the newest.
    fn send_overlay_keyframe(&mut self) {
        let (Some(lazy_screen), Some(mut keyframe)) = (self.lazy_screen.as_mut(), self.overlay_last_keyframe.clone()) else {
            return;
        };

        keyframe.pts = (Instant::now() + OVERLAY_LATENCY).into();
        self.next_overlay_repeat = deadline_after(OVERLAY_REPEAT);
        match lazy_screen.try_push_frame(keyframe) {
            Ok(()) => {}
            Err((ScreenTransmitError::QueueOverflow, _)) => self.next_overlay_repeat = deadline_after(OVERLAY_RETRY),
            // TODO: critical
            Err((err, _)) => warn!("Sink rejected UI frame?: {err}"),
        }
    }

    async fn reconcile_overlay_next(&mut self) {
        self.policy.set_peer_state(self.peer_state());
        let _ = self.policy.reconcile().await;

        let next = self.policy.overlay();
        if self.overlay_current == next {
            return;
        }

        match &next {
            None => {
                // Deactivate overlay and request iPhone keyframe
                self.clear_render_queue();
                self.reset_overlay();
            }
            // Something new to render
            Some(state) => self.push_overlay_queue(state.clone()),
        }
        self.overlay_current = next;
    }

    fn peer_state(&self) -> OverlayPeerState {
        match (self.iphone_peer.is_some(), self.iphone_screen_active) {
            (false, _) => OverlayPeerState::Unconnected,
            (true, false) => OverlayPeerState::ConnectedWithoutScreen,
            (true, true) => OverlayPeerState::Connected,
        }
    }

    fn push_overlay_queue(&mut self, next: UiState) {
        let renderer = self.init_renderer();
        let latency = Duration::from_millis(25);

        let task = async move {
            spawn_blocking(move || {
                let mut renderer = renderer.lock().unwrap();
                renderer.render_and_encode_frame(next, latency, false)
            })
            .await
            .unwrap()
        };

        if self.overlay_render_queue.len() >= 5 {
            error!("Overlay render queue overflowing, system too slow?");
            let _ = mem::take(&mut self.overlay_render_queue);
        }

        self.overlay_render_queue.push_back(task.boxed());
    }

    pub fn init_renderer(&mut self) -> Arc<Mutex<UiRenderer>> {
        if self.renderer.is_none() {
            let renderer = UiRenderer::new(self.width as _, self.height as _, self.fps, self.dpi, self.persist_dir.clone())
                .expect("failed to init renderer");
            self.renderer.replace(Arc::new(Mutex::new(renderer)));
            info!("Initialized UI renderer");
        }

        self.renderer.clone().unwrap()
    }

    pub fn release_renderer(&mut self) {
        if self.renderer.take().is_some() {
            info!("Released UI renderer");
        }
    }

    pub async fn reconcile(&mut self) {
        self.reconcile_overlay_frame();
        self.reconcile_overlay_next().await;
        self.reconcile_screen_iphone();
    }

    pub fn force_keyframe(&mut self) {
        if let Some(iphone) = self.iphone_peer.as_ref() {
            iphone.request_keyframe();
        } else if self.overlay_current.is_some() {
            warn!("Force keyframe: overlay frame");
            self.send_overlay_keyframe();
        }
    }
}

impl EventSleeper for OverlayManager {
    async fn sleep(&mut self) -> Option<EventToken> {
        let car = match self.overlay_current {
            None => self.lazy_screen.as_mut().map(|screen| screen.as_mut()),
            Some(_) => None,
        };
        let mut forwarder = FrameForwarder {
            iphone: self.iphone_screen_rx.as_mut(),
            car,
            display: ForwardedDisplay::Main,
        };

        event_select!(
            self.policy,
            self.overlay_render_queue,
            forwarder,
            self.next_overlay_repeat,
            deadline(Instant::now() + Duration::from_millis(200))
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayPeerState {
    Unconnected,
    Connected,
    ConnectedWithoutScreen,
}
pub trait OverlayPolicy: EventReconciler<Error = ()> + EventSleeper {
    fn set_peer_state(&mut self, state: OverlayPeerState);

    fn overlay(&mut self) -> Option<UiState>;

    fn on_hid_interact(&mut self) -> bool;
}
