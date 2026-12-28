//! The iAP2 sessions of a simulated car and simulated iPhones, bridged by the real proxy.
//!
//! The car's runs over a pipe in place of USB, the iPhone's inside its AirPlay session as it does for real.

use std::{
    mem,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use catplay_carplay::{
    carplay_tx::{AirPlayTransmitter, AirPlayTransmitterProxyRef},
    modes::AirPlayModeState,
    msg::{Command, CommandIApSendMessage},
};
use catplay_carplay_tx_gadget::{carplay_client_session::CarPlayClientSession, iap2_bridge::Iap2Bridge};
use catplay_csm::{
    decoder::{CsmFlag, CsmPacket, CsmPacketBox, CsmPacketId},
    files::FileTransferSetupMetaType,
    msg::*,
};
use catplay_iap2_client::{
    CsmClientHandleRef, CsmFileTransferEvent, CsmRemote, CsmSession, CsmSessionBox, CsmSessionResult,
    tokio::{AsyncClient, AsyncClientStream, ClientSessionHelper},
};
use catplay_mfi::{MfiDeficeRef, MfiDevice, MfiResult};
use catplay_util::{AbortOnDropHandle, EventReconciler, EventSleeper, event_select, mpsc, spawn};
use tokio::io::DuplexStream;

use super::{
    AppContext, CarManager, CarPlayRxSession, TxAdapter, TxAdapterOp,
    loopback_sim::{SimCar, connect, connect_car, listen},
};

/// Transfer IDs and contents.
type Files = Vec<(u8, Vec<u8>)>;

/// One end of an iAP2 link, which notes everything it receives.
#[derive(Clone, Default)]
struct Peer {
    handle: Arc<Mutex<Option<CsmClientHandleRef>>>,
    packets: Arc<Mutex<Vec<CsmPacketBox>>>,
    files: Arc<Mutex<Files>>,
}

impl Peer {
    fn handle(&self) -> CsmClientHandleRef {
        self.handle.lock().unwrap().clone().expect("no iAP2 link")
    }

    /// Waits for the next packets of a type and forgets everything that came before the last one.
    async fn receive<T: CsmPacket + Clone>(&self, count: usize) -> Vec<T> {
        let mut found = Vec::new();
        wait_for(std::any::type_name::<T>(), || {
            let mut packets = self.packets.lock().unwrap();
            while found.len() < count && !packets.is_empty() {
                found.extend(packets.remove(0).cast::<T>().cloned());
            }
            found.len() == count
        })
        .await;
        found
    }

    async fn receive_files(&self, count: usize) -> Files {
        wait_for("files", || self.files.lock().unwrap().len() >= count).await;
        mem::take(&mut *self.files.lock().unwrap())
    }

    async fn on_file_event(&self, id: u8, event: CsmFileTransferEvent) {
        if let CsmFileTransferEvent::Completed { data, file_type, .. } = event {
            assert_eq!(file_type, u16::from(FileTransferSetupMetaType::NowPlayingArtworkData));
            self.files.lock().unwrap().push((id, data));
        }
    }
}

async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("still waiting for {what}"));
}

struct CarSession {
    peer: Peer,
    info: IdentificationInformation,
}

#[async_trait]
impl CsmSession for CarSession {
    async fn start(&mut self, handle: CsmClientHandleRef) -> CsmSessionResult<()> {
        self.peer.handle.lock().unwrap().replace(handle);
        Ok(())
    }

    async fn respond(&mut self, packet: CsmPacketBox, handle: CsmClientHandleRef) -> CsmSessionResult<()> {
        ClientSessionHelper::handle_auth(None, &packet, handle.clone()).await?;
        ClientSessionHelper::handle_id(&packet, handle, &mut false, &self.info).await?;
        self.peer.packets.lock().unwrap().push(packet);
        Ok(())
    }

    async fn on_file_event(&mut self, id: u8, event: CsmFileTransferEvent, _handle: CsmClientHandleRef) -> CsmSessionResult<()> {
        self.peer.on_file_event(id, event).await;
        Ok(())
    }
}

struct IphoneSession {
    peer: Peer,
    rejects_mfi: bool,
}

#[async_trait]
impl CsmSession for IphoneSession {
    async fn start(&mut self, handle: CsmClientHandleRef) -> CsmSessionResult<()> {
        handle.send(&RequestAuthenticationCertificate::default())?;
        self.peer.handle.lock().unwrap().replace(handle);
        Ok(())
    }

    async fn respond(&mut self, packet: CsmPacketBox, handle: CsmClientHandleRef) -> CsmSessionResult<()> {
        if packet.cast::<AuthenticationCertificate>().is_some() {
            handle.send(&RequestAuthenticationChallengeResponse {
                authentication_challenge: vec![1; 32].into(),
            })?;
        } else if packet.cast::<AuthenticationResponse>().is_some() {
            if self.rejects_mfi {
                handle.send(&AuthenticationFailed::default())?;
            } else {
                handle.send(&AuthenticationSucceeded::default())?;
                handle.send(&StartIdentification::default())?;
            }
        } else if packet.cast::<IdentificationInformation>().is_some() {
            handle.send(&IdentificationAccepted::default())?;
        }
        self.peer.packets.lock().unwrap().push(packet);
        Ok(())
    }

    async fn on_file_event(&mut self, id: u8, event: CsmFileTransferEvent, _handle: CsmClientHandleRef) -> CsmSessionResult<()> {
        self.peer.on_file_event(id, event).await;
        Ok(())
    }
}

struct Iphone {
    iap2: Peer,
    airplay: AirPlayTransmitterProxyRef,
    _tasks: [AbortOnDropHandle<()>; 2],
}

impl Iphone {
    async fn connect(dongle: &Dongle) -> Self {
        Self::connect_with(dongle, None, false).await
    }

    async fn connect_with(dongle: &Dongle, mfi: Option<MfiDeficeRef>, rejects_mfi: bool) -> Self {
        let session = CarPlayRxSession::new(TxAdapter::new(dongle.ops.clone())).with_iap2(dongle.bridge.clone(), mfi);
        let (mut server, addr) = listen(session);
        let server = spawn(async move {
            while server.reconcile().await.is_ok() {
                server.sleep().await;
            }
        });
        let airplay = connect(addr).await;
        airplay.record().await.unwrap();

        let iap2 = Peer::default();
        let session = IphoneSession {
            peer: iap2.clone(),
            rejects_mfi,
        };
        Self {
            iap2,
            airplay: airplay.clone(),
            _tasks: [server, spawn(Self::tunnel(airplay, Box::new(session)))],
        }
    }

    async fn tunnel(airplay: AirPlayTransmitterProxyRef, session: CsmSessionBox) {
        let (mut client, mut drain) = AsyncClient::new(true, CsmRemote::airplay(), session);
        loop {
            client.reconcile().await.unwrap();
            if let Some(packet) = drain.take() {
                let command = Command::IApSendMessage(CommandIApSendMessage {
                    data: packet.into_inner().into(),
                });
                airplay
                    .send_command_noresp(&command, Duration::from_secs(10))
                    .unwrap()
                    .await
                    .unwrap()
                    .ok()
                    .unwrap();
            }
            tokio::select! {
                _ = event_select!(future; client, drain) => {}
                Some(mut command) = airplay.pop_command() => {
                    if let Command::IApSendMessage(message) = command.command() {
                        client.read_frame_buf(&message.data);
                    }
                    command.respond_ok();
                }
            }
        }
    }

    /// Waits until the dongle has introduced itself.
    async fn introduction(&self) -> IdentificationInformation {
        self.iap2.receive(1).await.remove(0)
    }
}

/// Both ends of the car's iAP2 link. It breaks when they are dropped.
type CarLink = [AbortOnDropHandle<()>; 2];

/// The dongle and the car it is plugged into.
struct Dongle {
    bridge: Iap2Bridge,
    ops: mpsc::UnboundedSender<TxAdapterOp>,
    _car: Box<dyn Send>,
}

impl Dongle {
    async fn start() -> Self {
        let (car, transmitter) = connect_car(SimCar::default()).await;
        let (ops, op_rx) = mpsc::unbounded();
        CarManager::new(transmitter, op_rx, AppContext::default())
            .await
            .unwrap()
            .background();
        Self {
            bridge: Default::default(),
            ops,
            _car: Box::new(car),
        }
    }

    async fn plug_in(&self, info: IdentificationInformation) -> (Peer, CarLink) {
        async fn run(server: bool, session: CsmSessionBox, pipe: DuplexStream) {
            let (client, drain) = AsyncClient::new(server, CsmRemote::unknown(), session);
            let mut stream = AsyncClientStream::new(client, drain, pipe);
            while stream.reconcile().await.is_ok() {
                stream.sleep().await;
            }
        }

        let (ours, theirs) = tokio::io::duplex(16 * 1024);
        let car = Peer::default();
        let session = CarSession { peer: car.clone(), info };
        let tasks = [
            spawn(run(true, Box::new(CarPlayClientSession::new(self.bridge.clone())), ours)),
            spawn(run(false, Box::new(session), theirs)),
        ];
        car.receive::<AuthenticationSucceeded>(1).await;
        (car, tasks)
    }
}

fn car_with_gps() -> IdentificationInformation {
    IdentificationInformation {
        location_information_component: Some(LocationInformationComponent {
            identifier: 9,
            name: "gps".into(),
            global_positioning_system_fix_data: CsmFlag::Yes,
            recommended_minimum_specific_gps_transit_data: CsmFlag::Yes,
            ..Default::default()
        }),
        ..car_without_gps()
    }
}

fn car_without_gps() -> IdentificationInformation {
    IdentificationInformation {
        name: "car".into(),
        messages_sent_by_accessory: [
            LocationInformation::PACKET_ID,
            StartNowPlayingUpdates::PACKET_ID,
            StopNowPlayingUpdates::PACKET_ID,
            SetNowPlayingInformation::PACKET_ID,
        ][..]
            .into(),
        messages_received_from_device: [
            StartLocationInformation::PACKET_ID,
            StopLocationInformation::PACKET_ID,
            GPRMCDataStatusValuesNotification::PACKET_ID,
            NowPlayingUpdate::PACKET_ID,
        ][..]
            .into(),
        ..Default::default()
    }
}

fn nmea(sentence: &str) -> LocationInformation {
    LocationInformation {
        nmea_sentence: vec![sentence.into()],
    }
}

const GPGGA: &str = "$GPGGA,123519,4807.038,N,01131.000,E,1,08,0.9,545.4,M,46.9,M,,*47";

#[tokio::test]
async fn iphones_get_the_location_of_the_car_for_as_long_as_they_want_it() {
    let dongle = Dongle::start().await;
    let (car, _link) = dongle.plug_in(car_with_gps()).await;

    // One after the other in the same car
    for _ in 0..2 {
        let iphone = Iphone::connect(&dongle).await;
        let info = iphone.introduction().await;
        let offered = info
            .location_information_component
            .as_ref()
            .expect("location was not offered");
        assert!(*offered.global_positioning_system_fix_data && !*offered.vehicle_speed_data);
        assert!(info.wants_tx(LocationInformation::PACKET_ID));
        assert!(info.wants_rx(GPRMCDataStatusValuesNotification::PACKET_ID));
        iphone.iap2.receive::<StartNowPlayingUpdates>(1).await;

        iphone
            .iap2
            .handle()
            .send(&StartLocationInformation::all())
            .unwrap();
        let request = &car.receive::<StartLocationInformation>(1).await[0];
        let expected = StartLocationInformation {
            global_positioning_system_fix_data: CsmFlag::Yes,
            recommended_minimum_specific_gps_transit_data: CsmFlag::Yes,
            ..Default::default()
        };
        assert_eq!(request, &expected);

        let status = GPRMCDataStatusValuesNotification {
            gprmc_data_status_value_a: CsmFlag::Yes,
            ..Default::default()
        };
        iphone.iap2.handle().send(&status).unwrap();
        assert_eq!(car.receive::<GPRMCDataStatusValuesNotification>(1).await, [status]);

        car.handle().send(&nmea(GPGGA)).unwrap();
        assert_eq!(iphone.iap2.receive::<LocationInformation>(1).await, [nmea(GPGGA)]);

        drop(iphone);
        car.receive::<StopLocationInformation>(1).await;
    }
}

#[tokio::test]
async fn location_goes_on_after_the_car_was_plugged_in_again() {
    let dongle = Dongle::start().await;
    let (car, link) = dongle.plug_in(car_with_gps()).await;
    let iphone = Iphone::connect(&dongle).await;
    iphone.introduction().await;
    iphone
        .iap2
        .handle()
        .send(&StartLocationInformation::all())
        .unwrap();
    car.receive::<StartLocationInformation>(1).await;

    drop(link);
    let (car, _link) = dongle.plug_in(car_with_gps()).await;
    car.receive::<StartLocationInformation>(1).await;
    car.handle().send(&nmea(GPGGA)).unwrap();
    assert_eq!(iphone.iap2.receive::<LocationInformation>(1).await, [nmea(GPGGA)]);
}

#[tokio::test]
async fn iphone_is_not_offered_a_location_the_car_does_not_have() {
    let dongle = Dongle::start().await;
    let (_car, _link) = dongle.plug_in(car_without_gps()).await;
    let info = Iphone::connect(&dongle).await.introduction().await;
    assert!(info.location_information_component.is_none());
    assert!(!info.wants_tx(LocationInformation::PACKET_ID));
    assert!(!info.wants_rx(StartLocationInformation::PACKET_ID));
}

/// Title and cover art, but not the artist.
fn title_and_art() -> StartNowPlayingUpdates {
    StartNowPlayingUpdates {
        media_item_attributes: Some(StartNowPlayingUpdatesMediaItemAttributes {
            media_item_title: CsmFlag::Yes,
            media_item_artwork_file_transfer_identifier: CsmFlag::Yes,
            ..Default::default()
        }),
        playback_attributes: Some(StartNowPlayingUpdatesPlaybackAttributes {
            playback_status: CsmFlag::Yes,
            ..Default::default()
        }),
        playback_queue_list_content_transfer_info_request: None,
    }
}

async fn assert_reset(car: &Peer) {
    let updates = car.receive::<NowPlayingUpdate>(5).await;
    let playback = updates[0].playback_attributes.as_ref().unwrap();
    assert_eq!(playback.playback_status, Some(PlaybackStatus::Stopped));
    let media = updates[0].media_item_attributes.as_ref().unwrap();
    assert_eq!(media.media_item_title.as_deref(), Some(""));
    let files = car.receive_files(2).await;
    assert!(files.iter().all(|(_, data)| data.is_empty()));
}

#[tokio::test]
async fn car_shows_what_the_iphones_play() {
    let dongle = Dongle::start().await;
    let (car, _link) = dongle.plug_in(car_with_gps()).await;
    car.handle().send(&title_and_art()).unwrap();
    assert_reset(&car).await;

    for (title, size) in [("one", 150_000), ("two", 1)] {
        let iphone = Iphone::connect(&dongle).await;
        iphone.iap2.receive::<StartNowPlayingUpdates>(1).await;

        // Skips some, so that the IDs of the iPhone and the dongle differ
        let phone = iphone.iap2.handle();
        let reserved: Vec<_> = (0..5)
            .filter_map(|_| phone.send_file_reserve())
            .collect();
        let phone_id = reserved[4];
        phone
            .send(&NowPlayingUpdate {
                media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
                    media_item_title: Some(title.into()),
                    media_item_artist: Some("artist".into()),
                    media_item_artwork_file_transfer_identifier: Some(phone_id),
                    ..Default::default()
                }),
                playback_attributes: Some(NowPlayingUpdatePlaybackAttributes {
                    playback_status: Some(PlaybackStatus::Playing),
                    playback_elapsed_time_in_milliseconds: Some(1234),
                    ..Default::default()
                }),
            })
            .unwrap();
        let jpeg: Vec<u8> = (0..size).map(|i| (i * 7 % 251) as u8).collect();
        phone.send_file(phone_id, FileTransferSetupMetaType::NowPlayingArtworkData.into(), &[], jpeg.clone());

        let update = car.receive::<NowPlayingUpdate>(1).await.remove(0);
        let car_id = update
            .media_item_attributes
            .as_ref()
            .unwrap()
            .media_item_artwork_file_transfer_identifier
            .expect("cover art was not announced");
        assert_ne!(car_id, phone_id);
        let expected = NowPlayingUpdate {
            media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
                media_item_title: Some(title.into()),
                media_item_artwork_file_transfer_identifier: Some(car_id),
                ..Default::default()
            }),
            playback_attributes: Some(NowPlayingUpdatePlaybackAttributes {
                playback_status: Some(PlaybackStatus::Playing),
                ..Default::default()
            }),
        };
        assert_eq!(update, expected);
        assert!(car.receive_files(1).await == [(car_id, jpeg)], "cover art was damaged");

        let seek = SetNowPlayingInformation {
            elapsed_time: Some(60_000),
            ..Default::default()
        };
        car.handle().send(&seek).unwrap();
        assert_eq!(iphone.iap2.receive::<SetNowPlayingInformation>(1).await, [seek]);

        drop(iphone);
        assert_reset(&car).await;
    }
}

#[tokio::test]
async fn carplay_goes_on_without_iap2() {
    let dongle = Dongle::start().await;
    let (_car, _link) = dongle.plug_in(car_with_gps()).await;
    let iphone = Iphone::connect_with(&dongle, None, true).await;
    iphone.iap2.receive::<AuthenticationResponse>(1).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    iphone
        .airplay
        .assert_modes(AirPlayModeState::default())
        .await
        .expect("the AirPlay session ended with iAP2");
}

/// Takes as long as the real chip.
struct SlowMfi;

impl MfiDevice for SlowMfi {
    fn read_certificate(&self) -> MfiResult<Vec<u8>> {
        std::thread::sleep(Duration::from_millis(500));
        Ok(vec![1; 609])
    }

    fn generate_challenge_response(&self, _challenge: &[u8]) -> MfiResult<Vec<u8>> {
        std::thread::sleep(Duration::from_millis(500));
        Ok(vec![2; 64])
    }
}

#[tokio::test]
async fn mfi_chip_does_not_hold_back_the_iphones_commands() {
    let dongle = Dongle::start().await;
    let iphone = Iphone::connect_with(&dongle, Some(Arc::new(SlowMfi)), false).await;
    let start = Instant::now();
    while iphone.iap2.packets.lock().unwrap().len() < 2 {
        let sent = Instant::now();
        iphone
            .airplay
            .assert_modes(AirPlayModeState::default())
            .await
            .unwrap();
        assert!(sent.elapsed() < Duration::from_millis(250), "waited {:?}", sent.elapsed());
        assert!(start.elapsed() < Duration::from_secs(10), "never signed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(start.elapsed() > Duration::from_millis(900));
    assert_eq!(iphone.iap2.receive::<AuthenticationResponse>(1).await.len(), 1);
}

#[tokio::test]
async fn car_is_told_our_name() {
    let dongle = Dongle::start().await;
    let info = IdentificationInformation {
        messages_received_from_device: [DeviceInformationUpdate::PACKET_ID][..].into(),
        ..car_without_gps()
    };
    let (car, _link) = dongle.plug_in(info).await;
    let update = car.receive::<DeviceInformationUpdate>(1).await.remove(0);
    assert_eq!(update.device_name.as_deref(), Some("CatPlay"));
}
