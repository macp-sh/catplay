use std::time::Duration;

use async_trait::async_trait;
use catplay_carplay::{
    audio::{AudioPlayerBox, AudioRecorderBox, AudioStreamBasicDescription},
    carplay_rx::{AirPlayReceiverHandleRef, AirPlayReceiverSink},
    modes::AirPlayModeState,
    msg::{AudioFormat, AudioType, Command, ControllerFeature, InfoMessageResponse, InitialSetup, StreamType},
    rtsp_frame::{HttpStatus, RtspError, RtspResponse, RtspResult},
    screen::rx::ScreenReceiverSinkBox,
};
use catplay_carplay_rx_gadget::{PhoneControl, PhonePeer, PhoneSessionGuard};
use catplay_carplay_tx_gadget::iap2_bridge::Iap2Bridge;
use catplay_iap2_client::CsmSessionBox;
use catplay_mfi::MfiDeficeRef;
use catplay_util::{AsyncShutdown, EventReconciler, EventSleeper};
use log::info;

use crate::proxy_rpc::tx_adapter::TxAdapter;

pub struct CarPlayRxSession {
    tx: Option<TxAdapter>,
    iap2: Option<(Iap2Bridge, Option<MfiDeficeRef>)>,
    handle: Option<AirPlayReceiverHandleRef>,
    reject: bool,
    phones: PhoneControl,
    peer: Option<PhonePeer>,
    session: Option<PhoneSessionGuard>,
}

impl CarPlayRxSession {
    pub fn new(tx: TxAdapter) -> Self {
        Self {
            tx: Some(tx),
            iap2: None,
            handle: None,
            reject: false,
            phones: Default::default(),
            peer: None,
            session: None,
        }
    }

    /// Only lets in the iPhones that the user wants.
    pub fn with_phone_control(mut self, phones: PhoneControl) -> Self {
        self.phones = phones;
        self
    }

    /// Offers the iPhone an iAP2 session that is connected to the one of the car.
    pub fn with_iap2(mut self, bridge: Iap2Bridge, mfi: Option<MfiDeficeRef>) -> Self {
        self.iap2 = Some((bridge, mfi));
        self
    }

    pub fn reject() -> Self {
        Self {
            tx: None,
            iap2: None,
            handle: None,
            reject: true,
            phones: Default::default(),
            peer: None,
            session: None,
        }
    }

    fn tx(&mut self) -> &mut TxAdapter {
        self.tx.as_mut().expect("missing TX adapter")
    }

    fn reject_if_needed(&mut self) -> RtspResult<()> {
        if self.reject {
            return Err(RtspError::UnexpectedState("no TX session while RX has connected".into()));
        }
        Ok(())
    }
}

#[async_trait]
impl AirPlayReceiverSink for CarPlayRxSession {
    fn authorize(&mut self, setup: &InitialSetup) -> RtspResult<()> {
        let peer = PhonePeer {
            bt_mac: setup.device_id.parse().ok(),
            wifi_mac: setup.mac_address.parse().ok(),
            name: setup.name.clone(),
        };
        if !self.phones.admits(peer.bt_mac) {
            info!("Rejecting {peer:?}, the user doesn't want it to connect");
            // The same as for an iPhone that finds another one connected
            return Err(RtspError::Busy);
        }
        self.peer = Some(peer);
        Ok(())
    }

    fn init(&mut self, session: AirPlayReceiverHandleRef) -> RtspResult<()> {
        self.reject_if_needed()?;
        self.handle.replace(session.clone());
        self.tx().on_init(session);
        Ok(())
    }

    async fn open_audio(
        &mut self,
        latency: Duration,
        stream_type: StreamType,
        audio_type: AudioType,
        audio_format: AudioFormat,
        pcm_format: AudioStreamBasicDescription,
        duplex: bool,
    ) -> RtspResult<AudioPlayerBox<i16>> {
        self.reject_if_needed()?;
        self.tx()
            .proxy_audio(latency, stream_type, audio_type, audio_format, pcm_format, duplex)
            .await
    }

    async fn open_microphone(
        &mut self,
        stream_type: StreamType,
        audio_type: AudioType,
        pcm_format: AudioStreamBasicDescription,
    ) -> RtspResult<AudioRecorderBox<i16>> {
        self.reject_if_needed()?;
        self.tx()
            .proxy_microphone(stream_type, audio_type, pcm_format)
            .await
    }

    async fn on_record(&mut self) -> RtspResult<()> {
        self.reject_if_needed()?;
        self.tx().proxy_record().await
    }

    async fn open_iap2(&mut self) -> Option<CsmSessionBox> {
        let (bridge, mfi) = self.iap2.as_ref()?;
        Some(Box::new(bridge.open_iphone(mfi.clone())))
    }

    async fn on_info(&mut self, info: &mut InfoMessageResponse) {
        if self.reject {
            return;
        }

        self.tx().proxy_info(info).await
    }

    async fn on_initial_setup(&mut self) -> RtspResult<()> {
        self.reject_if_needed()?;
        // TODO check busy status
        self.session = self.peer.take().map(|peer| self.phones.begin_session(peer));
        Ok(())
    }

    async fn negotiate_features(&mut self, offered: &[ControllerFeature]) -> Vec<ControllerFeature> {
        if self.reject {
            return vec![];
        }

        self.tx().proxy_features(offered).await
    }

    async fn open_screen(&mut self, latency: Duration) -> RtspResult<ScreenReceiverSinkBox> {
        self.reject_if_needed()?;
        self.tx().proxy_screen(latency).await
    }

    async fn open_alt_screen(&mut self, latency: Duration, uuid: Option<String>) -> RtspResult<ScreenReceiverSinkBox> {
        self.reject_if_needed()?;
        self.tx().proxy_alt_screen(latency, uuid).await
    }

    async fn on_command_raw(&mut self, command: &Command) -> RtspResult<RtspResponse> {
        self.reject_if_needed()?;
        if matches!(command, Command::IApSendMessage(_)) {
            // For the session from open_iap2(), not for the car
            return Ok(RtspResponse::new(None, HttpStatus::Ok));
        }
        self.tx().proxy_cmd_and_spy(command).await
    }

    async fn on_modes(&mut self, modes: &AirPlayModeState) {
        if let Some(tx) = self.tx.as_mut() {
            tx.on_modes(*modes).await
        }
    }
}

impl EventReconciler for CarPlayRxSession {
    type Error = RtspError;
}

impl EventSleeper for CarPlayRxSession {}

impl AsyncShutdown for CarPlayRxSession {
    async fn shutdown(&mut self) {
        if self.reject {
            return;
        }

        self.tx().on_shutdown().await;
    }
}

impl Drop for CarPlayRxSession {
    fn drop(&mut self) {
        if self.reject {
            return;
        }

        self.tx().on_drop();
    }
}
