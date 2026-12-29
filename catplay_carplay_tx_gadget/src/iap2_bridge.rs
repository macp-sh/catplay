//! Connects the iAP2 session of the car with the one of the iPhone: location one way, Now Playing the other.

use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::Instant,
};

use catplay_carplay_rx_gadget::{CarPlayServerSession, CarPlayServerSessionEventRx, CarPlayServerSessionEventTx, CarPlaySessionIdentity};
use catplay_csm::{
    decoder::{AsCsmPacket, CsmFlag, CsmPacketId},
    files::FileTransferSetupMetaType,
    msg::*,
};
use catplay_iap2_client::CsmClientHandleRef;
use catplay_mfi::MfiDeficeRef;
use catplay_util::{mpsc, spawn};
use futures::StreamExt;
use log::{debug, info, warn};

/// Lives as long as the dongle does, while cars and iPhones come and go in any order.
///
/// Either side can be missing. What the other one has asked for or played is kept until it returns.
#[derive(Clone, Default)]
pub struct Iap2Bridge(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    next_id: u64,
    car: Option<Car>,
    iphone: Option<Iphone>,
    identity: CarPlaySessionIdentity,
}

struct Car {
    id: u64,
    handle: CsmClientHandleRef,
    info: IdentificationInformation,
    authenticated: bool,
    power_negotiated: bool,

    /// The location data it was last asked for
    location: Option<StartLocationInformation>,
    /// The Now Playing attributes it has asked for
    now_playing: Option<StartNowPlayingUpdates>,
    /// File transfer that was announced to the car, but whose cover art is yet to arrive
    pending_cover_art: Option<u8>,
}

struct Iphone {
    id: u64,
    events: mpsc::UnboundedSender<CarPlayServerSessionEventRx>,

    location: Option<StartLocationInformation>,
    now_playing: Option<NowPlaying>,
}

struct NowPlaying {
    update: NowPlayingUpdate,
    updated: Instant,
    cover_art: CoverArt,
}

enum CoverArt {
    None,
    Pending,
    Ready(Vec<u8>),
}

impl Iap2Bridge {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }

    /// How the dongle introduces itself to iPhones. Location and Now Playing are up to the bridge.
    pub fn set_identity(&self, identity: CarPlaySessionIdentity) {
        self.lock().identity = identity;
    }

    /// Creates the session for an iPhone that has just connected. Must be called within a Tokio runtime.
    pub fn open_iphone(&self, mfi: Option<MfiDeficeRef>) -> CarPlayServerSession {
        let mut state = self.lock();
        let location = state.car.as_ref().and_then(Car::location_component);
        let declares = |list: fn(&IdentificationInformation, u16) -> bool| {
            state
                .car
                .as_ref()
                .is_some_and(|car| list(&car.info, GPRMCDataStatusValuesNotification::PACKET_ID))
        };
        let identity = CarPlaySessionIdentity {
            is_usb_transport: false,
            has_gps: location.is_some(),
            wants_gprmc_status: declares(IdentificationInformation::wants_rx),
            sends_gprmc_status: declares(IdentificationInformation::wants_tx),
            location,
            wants_now_playing: true,
            ..state.identity.clone()
        };
        info!("Opening iAP2 session for iPhone, location: {:?}", identity.location);

        let (session, events_tx, mut events_rx) = CarPlayServerSession::new(mfi, identity);
        state.disconnect_iphone();
        let id = state.take_id();
        state.iphone = Some(Iphone {
            id,
            events: events_tx,
            location: None,
            now_playing: None,
        });
        drop(state);

        let bridge = self.clone();
        spawn(async move {
            // Ends when the session is dropped
            while let Some(event) = events_rx.next().await {
                let mut state = bridge.lock();
                if state.iphone.as_ref().is_some_and(|iphone| iphone.id == id) {
                    state.on_iphone_event(event);
                }
            }
            let mut state = bridge.lock();
            if state.iphone.as_ref().is_some_and(|iphone| iphone.id == id) {
                state.disconnect_iphone();
            }
        })
        .detach();
        session
    }

    /// The car has told what it can do. Returns the ID to disconnect it with.
    pub(crate) fn connect_car(&self, handle: CsmClientHandleRef, info: IdentificationInformation) -> u64 {
        let mut state = self.lock();
        let id = state.take_id();
        state.car = Some(Car {
            id,
            handle,
            info,
            authenticated: false,
            power_negotiated: false,
            location: None,
            now_playing: None,
            pending_cover_art: None,
        });
        id
    }

    pub(crate) fn disconnect_car(&self, id: u64) {
        let mut state = self.lock();
        if state.car.as_ref().is_some_and(|car| car.id == id) {
            state.car = None;
        }
    }

    pub(crate) fn on_car_authenticated(&self) {
        let mut state = self.lock();
        if let Some(car) = state.car.as_mut() {
            car.authenticated = true;
        }
        state.sync_location();
    }

    /// The car has told how much power it provides, and has got its answer.
    pub(crate) fn on_car_power_negotiated(&self) {
        let mut state = self.lock();
        if let Some(car) = state.car.as_mut() {
            car.power_negotiated = true;
        }
        state.sync_location();
    }

    pub(crate) fn on_car_location(&self, location: &LocationInformation) {
        self.lock()
            .send_to_iphone(CarPlayServerSessionEventRx::FeedGpsNmea(location.clone()));
    }

    pub(crate) fn on_car_gprmc_status(&self, status: &GPRMCDataStatusValuesNotification) {
        self.lock()
            .send_to_iphone(CarPlayServerSessionEventRx::FeedGpsGprmc(status.clone()));
    }

    pub(crate) fn on_car_start_now_playing(&self, request: &StartNowPlayingUpdates) {
        let mut state = self.lock();
        let State {
            car: Some(car), iphone, ..
        } = &mut *state
        else {
            return;
        };
        car.finish_cover_art(Vec::new());
        car.now_playing = Some(request.clone());
        match iphone
            .as_ref()
            .and_then(|iphone| iphone.now_playing.as_ref())
        {
            Some(now_playing) => car.send_now_playing(&now_playing.current(), &now_playing.cover_art),
            None => car.send_now_playing_reset(),
        }
    }

    pub(crate) fn on_car_stop_now_playing(&self) {
        if let Some(car) = self.lock().car.as_mut() {
            car.finish_cover_art(Vec::new());
            car.now_playing = None;
        }
    }

    pub(crate) fn on_car_set_now_playing(&self, request: &SetNowPlayingInformation) {
        let request = SetNowPlayingInformation {
            // Belongs to the queue list, which the car isn't offered
            playback_queue_list_content_transfer_start_index: None,
            ..request.clone()
        };
        if request != Default::default() {
            self.lock()
                .send_to_iphone(CarPlayServerSessionEventRx::SetNowPlaying(request));
        }
    }
}

impl State {
    fn take_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn send_to_iphone(&self, event: CarPlayServerSessionEventRx) {
        if let Some(iphone) = self.iphone.as_ref() {
            let _ = iphone.events.unbounded_send(event);
        }
    }

    fn on_iphone_event(&mut self, event: CarPlayServerSessionEventTx) {
        let Some(iphone) = self.iphone.as_mut() else {
            return;
        };

        match event {
            CarPlayServerSessionEventTx::StartLocationInformation(request) => {
                iphone.location = Some(request);
                self.sync_location();
            }
            CarPlayServerSessionEventTx::StopLocationInformat(_) => {
                iphone.location = None;
                self.sync_location();
            }
            CarPlayServerSessionEventTx::GprmcStatus(status) => {
                if let Some(car) = self.car.as_ref()
                    && car
                        .info
                        .wants_rx(GPRMCDataStatusValuesNotification::PACKET_ID)
                {
                    car.send(&status);
                }
            }
            CarPlayServerSessionEventTx::NowPlayingChanged(changes) => {
                let now_playing = iphone.now_playing();
                now_playing.merge(changes.clone());
                if let Some(car) = self.car.as_mut() {
                    let cover_art = match now_playing.cover_art {
                        CoverArt::Pending => &CoverArt::Pending,
                        // The car already has it
                        CoverArt::None | CoverArt::Ready(_) => &CoverArt::None,
                    };
                    car.send_now_playing(&changes, cover_art);
                }
            }
            CarPlayServerSessionEventTx::NowPlayingMerged(_) => {}
            // The update that announces it follows
            CarPlayServerSessionEventTx::CoverArtInvalidated => iphone.now_playing().cover_art = CoverArt::Pending,
            CarPlayServerSessionEventTx::CoverArtFailure => {
                iphone.now_playing().cover_art = CoverArt::None;
                if let Some(car) = self.car.as_mut() {
                    car.finish_cover_art(Vec::new());
                }
            }
            CarPlayServerSessionEventTx::CoverArt(jpeg) => {
                let cover_art = CoverArt::Ready(jpeg);
                if let Some(car) = self.car.as_mut() {
                    car.send_now_playing(&Default::default(), &cover_art);
                }
                iphone.now_playing().cover_art = cover_art;
            }
        }
    }

    fn disconnect_iphone(&mut self) {
        let Some(iphone) = self.iphone.take() else {
            return;
        };
        self.sync_location();
        if iphone.now_playing.is_some()
            && let Some(car) = self.car.as_mut()
            && car.now_playing.is_some()
        {
            car.finish_cover_art(Vec::new());
            car.send_now_playing_reset();
        }
    }

    /// Asks the car for exactly the location data that the iPhone wants and the car has.
    fn sync_location(&mut self) {
        let Some(car) = self.car.as_mut().filter(|car| car.is_ready()) else {
            return;
        };
        let wanted = self
            .iphone
            .as_ref()
            .and_then(|iphone| iphone.location.as_ref())
            .and_then(|request| car.supported_location(request));
        if wanted == car.location {
            return;
        }

        info!("Location wanted from the car: {wanted:?}");
        match &wanted {
            Some(request) => car.send(request),
            None => car.send(&StopLocationInformation {}),
        }
        car.location = wanted;
    }
}

impl Iphone {
    fn now_playing(&mut self) -> &mut NowPlaying {
        self.now_playing.get_or_insert_with(|| NowPlaying {
            update: Default::default(),
            updated: Instant::now(),
            cover_art: CoverArt::None,
        })
    }
}

impl NowPlaying {
    fn merge(&mut self, changes: NowPlayingUpdate) {
        self.update = self.current();
        self.updated = Instant::now();
        self.update.deep_merge(changes);
    }

    /// The iPhone only sends the elapsed time when it jumps. In between, it has to be worked out.
    fn current(&self) -> NowPlayingUpdate {
        let mut update = self.update.clone();
        if let Some(playback) = update.playback_attributes.as_mut()
            && playback.playback_status == Some(PlaybackStatus::Playing)
            && let Some(elapsed) = playback.playback_elapsed_time_in_milliseconds.as_mut()
        {
            // In percent. 0 stands for unknown while playing.
            let speed = match playback.playback_speed {
                None | Some(0) => 100,
                Some(speed) => u128::from(speed),
            };
            let played = self.updated.elapsed().as_millis() * speed / 100;
            *elapsed = elapsed.saturating_add(u32::try_from(played).unwrap_or(u32::MAX));
        }
        update
    }
}

/// Clears the fields that were not requested.
macro_rules! retain_requested {
    ($update:expr, $request:expr, $($field:ident),+ $(,)?) => {
        $(
            if !*$request.$field {
                $update.$field = None;
            }
        )+
    };
}

impl Car {
    /// Whether it can be asked for something. Some cars may not cope with that before power is negotiated.
    fn is_ready(&self) -> bool {
        self.authenticated && (self.power_negotiated || !self.info.wants_tx(PowerSourceUpdate::PACKET_ID))
    }

    fn send(&self, packet: &dyn AsCsmPacket) {
        debug!("<- Bridged packet: {:?}", packet.as_csm());
        if let Err(err) = self.handle.send(packet) {
            warn!("Failed to send to the car: {err}");
        }
    }

    /// The location data that the car can provide, if any.
    fn location_component(&self) -> Option<LocationInformationComponent> {
        let usable = self.info.wants_tx(LocationInformation::PACKET_ID) && self.info.wants_rx(StartLocationInformation::PACKET_ID);
        self.info
            .location_information_component
            .clone()
            .filter(|_| usable)
    }

    /// Leaves out what the car has not declared. None if nothing remains.
    fn supported_location(&self, request: &StartLocationInformation) -> Option<StartLocationInformation> {
        let has = self.location_component()?;
        let both = |a: CsmFlag, b: CsmFlag| CsmFlag::from(*a && *b);

        let gpgga = both(request.global_positioning_system_fix_data, has.global_positioning_system_fix_data);
        let gprmc = both(
            request.recommended_minimum_specific_gps_transit_data,
            has.recommended_minimum_specific_gps_transit_data,
        );
        let gpgsv = both(request.gps_satellites_in_view, has.gps_satellites_in_view);
        let pascd = both(request.vehicle_speed_data, has.vehicle_speed_data);
        let pagcd = both(request.vehicle_gyro_data, has.vehicle_gyro_data);
        let paacd = both(request.vehicle_accelerometer_data, has.vehicle_accelerometer_data);
        let gphdt = both(request.vehicle_heading_data, has.vehicle_heading_data);
        if ![gpgga, gprmc, gpgsv, pascd, pagcd, paacd, gphdt].contains(&CsmFlag::Yes) {
            return None;
        }

        Some(StartLocationInformation {
            global_positioning_system_fix_data: gpgga,
            recommended_minimum_specific_gps_transit_data: gprmc,
            gps_satellites_in_view: gpgsv,
            vehicle_speed_data: pascd,
            vehicle_gyro_data: pagcd,
            vehicle_accelerometer_data: paacd,
            vehicle_heading_data: gphdt,
            nmea_sentence_rsvd_interval_min: None,
            nmea_sentence_gpgga_interval_min: request.nmea_sentence_gpgga_interval_min.filter(|_| *gpgga),
            nmea_sentence_gprmc_interval_min: request.nmea_sentence_gprmc_interval_min.filter(|_| *gprmc),
            nmea_sentence_gpgsv_interval_min: request.nmea_sentence_gpgsv_interval_min.filter(|_| *gpgsv),
            nmea_sentence_pascd_interval_min: request.nmea_sentence_pascd_interval_min.filter(|_| *pascd),
            nmea_sentence_pagcd_interval_min: request.nmea_sentence_pagcd_interval_min.filter(|_| *pagcd),
            nmea_sentence_paacd_interval_min: request.nmea_sentence_paacd_interval_min.filter(|_| *paacd),
            nmea_sentence_gphdt_interval_min: request.nmea_sentence_gphdt_interval_min.filter(|_| *gphdt),
        })
    }

    /// The part of the update that the car has asked for.
    ///
    /// File transfer IDs of the iPhone mean nothing to the car, so they are left out.
    fn requested(&self, update: &NowPlayingUpdate) -> NowPlayingUpdate {
        let Some(request) = self.now_playing.as_ref() else {
            return Default::default();
        };

        let media_item_attributes = match (&update.media_item_attributes, &request.media_item_attributes) {
            (Some(update), Some(request)) => {
                let mut update = update.clone();
                update.media_item_artwork_file_transfer_identifier = None;
                retain_requested!(
                    update,
                    request,
                    media_item_persistent_identifier,
                    media_item_title,
                    media_item_playback_duration_in_milliseconds,
                    media_item_album_title,
                    media_item_album_track_number,
                    media_item_album_track_count,
                    media_item_album_disc_number,
                    media_item_album_disc_count,
                    media_item_artist,
                    media_item_genre,
                    media_item_composer,
                    media_item_is_like_supported,
                    media_item_is_ban_supported,
                    media_item_is_liked,
                    media_item_is_banned,
                    media_item_chapter_count,
                );
                Some(update)
            }
            _ => None,
        };
        let playback_attributes = match (&update.playback_attributes, &request.playback_attributes) {
            (Some(update), Some(request)) => {
                let mut update = update.clone();
                // The queue list would be a file transfer too, and is not bridged
                update.playback_queue_list_avail = update.playback_queue_list_avail.map(|_| false);
                update.playback_queue_list_transfer_id = None;
                update.playback_queue_list_content_transfer = CsmFlag::No;
                retain_requested!(
                    update,
                    request,
                    playback_status,
                    playback_elapsed_time_in_milliseconds,
                    playback_queue_index,
                    playback_queue_count,
                    playback_queue_chapter_index,
                    playback_shuffle_mode,
                    playback_repeat_mode,
                    playback_app_name,
                    playback_media_library_unique_identifier,
                    playback_apple_music_radio_ad,
                    playback_apple_music_radio_station_name,
                    playback_apple_music_radio_station_media_playlist_id,
                    playback_speed,
                    playback_set_elapsed_time_available,
                    playback_queue_list_avail,
                    playback_app_bundle_id,
                );
                Some(update)
            }
            _ => None,
        };

        NowPlayingUpdate {
            media_item_attributes: media_item_attributes.filter(|attributes| attributes != &Default::default()),
            playback_attributes: playback_attributes.filter(|attributes| attributes != &Default::default()),
        }
    }

    fn wants_cover_art(&self) -> bool {
        self.now_playing
            .as_ref()
            .and_then(|request| request.media_item_attributes.as_ref())
            .is_some_and(|request| *request.media_item_artwork_file_transfer_identifier)
    }

    /// Sends an update and the cover art that goes with it. The car learns about cover art as soon as it is
    /// pending, so that it stops showing the one before.
    fn send_now_playing(&mut self, update: &NowPlayingUpdate, cover_art: &CoverArt) {
        let mut update = self.requested(update);

        if !matches!(cover_art, CoverArt::None) && self.wants_cover_art() && self.pending_cover_art.is_none() {
            self.pending_cover_art = self.handle.send_file_reserve();
            match self.pending_cover_art {
                None => warn!("No file transfer is free for the cover art"),
                id => {
                    update
                        .media_item_attributes
                        .get_or_insert_default()
                        .media_item_artwork_file_transfer_identifier = id;
                }
            }
        }

        if update != Default::default() {
            self.send(&update);
        }
        if let CoverArt::Ready(jpeg) = cover_art {
            self.finish_cover_art(jpeg.clone());
        }
    }

    /// Starts the file transfer that the car is waiting for, if any. An empty file means that there is no cover art.
    fn finish_cover_art(&mut self, jpeg: Vec<u8>) {
        if let Some(id) = self.pending_cover_art.take() {
            debug!("Sending cover art of {} bytes to the car", jpeg.len());
            self.handle
                .send_file(id, FileTransferSetupMetaType::NowPlayingArtworkData.into(), &[], jpeg);
        }
    }

    /// Shows that nothing is playing.
    fn send_now_playing_reset(&self) {
        let first_tx = self.handle.send_file_reserve();
        let next_tx = self.handle.send_file_reserve();

        let reset = [
            NowPlayingUpdate {
                media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
                    media_item_persistent_identifier: Some(0),
                    media_item_title: Some("".into()),
                    media_item_playback_duration_in_milliseconds: Some(0),
                    media_item_album_title: Some("".into()),
                    media_item_album_track_number: Some(0),
                    media_item_album_track_count: Some(0),
                    media_item_album_disc_number: Some(0),
                    media_item_album_disc_count: Some(0),
                    media_item_artist: Some("".into()),
                    media_item_genre: Some("".into()),
                    media_item_composer: Some("".into()),
                    media_item_is_like_supported: Some(false),
                    media_item_is_ban_supported: Some(false),
                    media_item_is_liked: Some(false),
                    media_item_is_banned: Some(false),
                    media_item_artwork_file_transfer_identifier: first_tx,
                    media_item_chapter_count: Some(0),
                }),
                playback_attributes: Some(NowPlayingUpdatePlaybackAttributes {
                    playback_status: Some(PlaybackStatus::Stopped),
                    playback_elapsed_time_in_milliseconds: Some(0),
                    playback_queue_index: Some(0),
                    playback_queue_count: Some(0),
                    playback_queue_chapter_index: Some(0),
                    playback_shuffle_mode: Some(PlaybackShuffle::Off),
                    playback_repeat_mode: Some(PlaybackRepeat::Off),
                    playback_app_name: Some("".into()),
                    playback_media_library_unique_identifier: Some("".into()),
                    playback_apple_music_radio_ad: Some(false),
                    playback_apple_music_radio_station_name: Some("".into()),
                    playback_apple_music_radio_station_media_playlist_id: Some(0),
                    playback_speed: Some(0),
                    playback_set_elapsed_time_available: Some(false),
                    playback_queue_list_avail: Some(false),
                    playback_queue_list_transfer_id: None,
                    playback_app_bundle_id: Some("".into()),
                    ..NowPlayingUpdatePlaybackAttributes::default()
                }),
            },
            NowPlayingUpdate {
                media_item_attributes: None,
                playback_attributes: Some(NowPlayingUpdatePlaybackAttributes {
                    playback_status: Some(PlaybackStatus::Stopped),
                    playback_elapsed_time_in_milliseconds: Some(0),
                    playback_queue_index: Some(0),
                    playback_queue_count: Some(0),
                    playback_queue_chapter_index: Some(0),
                    playback_shuffle_mode: Some(PlaybackShuffle::Off),
                    playback_repeat_mode: Some(PlaybackRepeat::Off),
                    playback_app_name: Some("".into()),
                    playback_media_library_unique_identifier: Some("".into()),
                    playback_apple_music_radio_ad: Some(false),
                    playback_apple_music_radio_station_name: Some("".into()),
                    playback_apple_music_radio_station_media_playlist_id: Some(0),
                    playback_speed: Some(100),
                    playback_set_elapsed_time_available: Some(false),
                    playback_app_bundle_id: Some("".into()),
                    ..NowPlayingUpdatePlaybackAttributes::default()
                }),
            },
            NowPlayingUpdate {
                media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
                    media_item_persistent_identifier: Some(0),
                    media_item_title: Some("".into()),
                    media_item_playback_duration_in_milliseconds: Some(0),
                    media_item_album_title: Some("".into()),
                    media_item_album_track_number: Some(0),
                    media_item_album_track_count: Some(0),
                    media_item_album_disc_number: Some(0),
                    media_item_album_disc_count: Some(0),
                    media_item_artist: Some("".into()),
                    media_item_genre: Some("".into()),
                    media_item_composer: Some("".into()),
                    media_item_is_like_supported: Some(false),
                    media_item_is_ban_supported: Some(false),
                    media_item_is_liked: Some(false),
                    media_item_is_banned: Some(false),
                    media_item_chapter_count: Some(0),
                    ..NowPlayingUpdateMediaItemAttributes::default()
                }),
                playback_attributes: None,
            },
            NowPlayingUpdate {
                media_item_attributes: None,
                playback_attributes: Some(NowPlayingUpdatePlaybackAttributes {
                    playback_queue_list_avail: Some(false),
                    ..NowPlayingUpdatePlaybackAttributes::default()
                }),
            },
            NowPlayingUpdate {
                media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
                    media_item_artwork_file_transfer_identifier: next_tx,
                    ..NowPlayingUpdateMediaItemAttributes::default()
                }),
                playback_attributes: None,
            },
        ];
        for update in reset {
            self.send(&update);
        }

        for id in [first_tx, next_tx].into_iter().flatten() {
            self.handle
                .send_file(id, FileTransferSetupMetaType::NowPlayingArtworkData.into(), &[], Vec::new());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use catplay_csm::decoder::{CsmPacket, CsmPacketBox, CsmPacketRegistry};
    use catplay_iap2_client::{CsmClientHandle, CsmRemote, CsmSessionResult, CsmSessionStatus};
    use std::{mem, time::Duration};

    /// Records what the car receives.
    struct CarLink {
        remote: CsmRemote,
        packets: Mutex<Vec<CsmPacketBox>>,
        files: Mutex<Vec<(u8, Vec<u8>)>>,
        next_file: Mutex<u8>,
    }

    impl CsmClientHandle for CarLink {
        fn disconnect(&self) {}
        fn is_server(&self) -> bool {
            true
        }
        fn is_closed(&self) -> bool {
            false
        }
        fn is_downgrade(&self) -> bool {
            false
        }
        fn is_writable(&self) -> bool {
            true
        }
        fn remote(&self) -> &CsmRemote {
            &self.remote
        }
        fn status(&self) -> CsmSessionStatus {
            CsmSessionStatus::Writable
        }
        fn send(&self, packet: &dyn AsCsmPacket) -> CsmSessionResult<()> {
            let registry = CsmPacketRegistry::static_registry();
            let bytes = registry.encode(packet).unwrap();
            self.packets
                .lock()
                .unwrap()
                .push(registry.decode(&bytes).unwrap());
            Ok(())
        }
        fn send_all(&self, _packets: &[CsmPacketBox]) -> CsmSessionResult<()> {
            unimplemented!()
        }
        fn send_file_reserve(&self) -> Option<u8> {
            let mut next = self.next_file.lock().unwrap();
            *next += 1;
            Some(*next)
        }
        fn send_file(&self, id: u8, file_type: u16, _setup_data: &[u8], source: Vec<u8>) {
            assert_eq!(file_type, u16::from(FileTransferSetupMetaType::NowPlayingArtworkData));
            self.files.lock().unwrap().push((id, source));
        }
    }

    impl CarLink {
        /// Everything that has arrived since the last call.
        fn received<T: CsmPacket + Clone>(&self) -> Vec<T> {
            mem::take(&mut *self.packets.lock().unwrap())
                .iter()
                .map(|packet| {
                    packet
                        .cast::<T>()
                        .unwrap_or_else(|| panic!("unexpected {packet:?}"))
                        .clone()
                })
                .collect()
        }

        fn files(&self) -> Vec<(u8, Vec<u8>)> {
            mem::take(&mut *self.files.lock().unwrap())
        }
    }

    fn car_info(location: Option<LocationInformationComponent>) -> IdentificationInformation {
        IdentificationInformation {
            messages_sent_by_accessory: [LocationInformation::PACKET_ID, StartNowPlayingUpdates::PACKET_ID][..].into(),
            messages_received_from_device: [
                StartLocationInformation::PACKET_ID,
                StopLocationInformation::PACKET_ID,
                NowPlayingUpdate::PACKET_ID,
            ][..]
                .into(),
            location_information_component: location,
            ..Default::default()
        }
    }

    fn gps_car() -> IdentificationInformation {
        car_info(Some(LocationInformationComponent {
            identifier: 7,
            name: "car".into(),
            global_positioning_system_fix_data: CsmFlag::Yes,
            vehicle_speed_data: CsmFlag::Yes,
            ..Default::default()
        }))
    }

    fn car_link() -> Arc<CarLink> {
        Arc::new(CarLink {
            remote: CsmRemote::usb_gadget(),
            packets: Default::default(),
            files: Default::default(),
            next_file: Mutex::new(127),
        })
    }

    fn connect_car(bridge: &Iap2Bridge, info: IdentificationInformation) -> (Arc<CarLink>, u64) {
        let link = car_link();
        let id = bridge.connect_car(link.clone(), info);
        bridge.on_car_authenticated();
        (link, id)
    }

    fn iphone_event(bridge: &Iap2Bridge, event: CarPlayServerSessionEventTx) {
        bridge.lock().on_iphone_event(event);
    }

    async fn disconnect_iphone(bridge: &Iap2Bridge, session: CarPlayServerSession) {
        drop(session);
        tokio::time::timeout(Duration::from_secs(5), async {
            while bridge.lock().iphone.is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the bridge did not notice that the iPhone has left");
    }

    fn all_locations() -> CarPlayServerSessionEventTx {
        CarPlayServerSessionEventTx::StartLocationInformation(StartLocationInformation {
            nmea_sentence_gpgga_interval_min: Some(1000),
            nmea_sentence_gphdt_interval_min: Some(500),
            ..StartLocationInformation::all()
        })
    }

    #[tokio::test]
    async fn car_is_only_asked_for_locations_it_has() {
        let bridge = Iap2Bridge::default();
        let (car, id) = connect_car(&bridge, gps_car());
        let session = bridge.open_iphone(None);
        iphone_event(&bridge, all_locations());

        let expected = StartLocationInformation {
            global_positioning_system_fix_data: CsmFlag::Yes,
            vehicle_speed_data: CsmFlag::Yes,
            nmea_sentence_gpgga_interval_min: Some(1000),
            ..Default::default()
        };
        assert_eq!(car.received::<StartLocationInformation>(), std::slice::from_ref(&expected));
        iphone_event(&bridge, all_locations());
        assert!(car.received::<StartLocationInformation>().is_empty(), "already asked");

        // The next car is asked too, but only once it is authenticated
        bridge.disconnect_car(id);
        let (car, _) = connect_car(&bridge, gps_car());
        assert_eq!(car.received::<StartLocationInformation>(), [expected]);

        disconnect_iphone(&bridge, session).await;
        assert_eq!(car.received::<StopLocationInformation>().len(), 1);
    }

    #[tokio::test]
    async fn car_is_asked_for_locations_after_power_is_negotiated() {
        use crate::carplay_client_session::CarPlayClientSession;
        use catplay_iap2_client::CsmSession;

        let mut info = gps_car();
        info.messages_sent_by_accessory = [LocationInformation::PACKET_ID, PowerSourceUpdate::PACKET_ID][..].into();

        // The iPhone may want them before the car is there, or any time later
        for step in 0..3 {
            let bridge = Iap2Bridge::default();
            let iphone = bridge.open_iphone(None);
            let link = car_link();
            let mut car = CarPlayClientSession::new(bridge.clone());
            let packets: [CsmPacketBox; 3] = [
                info.clone().into(),
                AuthenticationResponse::default().into(),
                PowerSourceUpdate::default().into(),
            ];
            for (i, packet) in packets.into_iter().enumerate() {
                if i == step {
                    iphone_event(&bridge, all_locations());
                }
                assert!(
                    !link
                        .packets
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|packet| packet.cast::<StartLocationInformation>().is_some())
                );
                car.respond(packet, link.clone()).await.unwrap();
            }

            let sent = mem::take(&mut *link.packets.lock().unwrap());
            let [.., power, location] = &sent[..] else {
                panic!("{sent:?}");
            };
            assert!(power.cast::<PowerUpdate>().is_some(), "{sent:?}");
            assert!(location.cast::<StartLocationInformation>().is_some(), "{sent:?}");
            drop(iphone);
        }
    }

    #[tokio::test]
    async fn iphone_that_stops_or_a_late_goodbye_of_the_old_car() {
        let bridge = Iap2Bridge::default();
        let (_, old) = connect_car(&bridge, gps_car());
        let (car, _) = connect_car(&bridge, gps_car());
        bridge.disconnect_car(old);

        let _session = bridge.open_iphone(None);
        iphone_event(&bridge, all_locations());
        assert_eq!(car.received::<StartLocationInformation>().len(), 1);
        iphone_event(
            &bridge,
            CarPlayServerSessionEventTx::StopLocationInformat(StopLocationInformation {}),
        );
        assert_eq!(car.received::<StopLocationInformation>().len(), 1);
    }

    #[tokio::test]
    async fn car_without_usable_location_is_left_alone() {
        let mute = IdentificationInformation {
            messages_sent_by_accessory: Default::default(),
            ..gps_car()
        };
        let heading_only = car_info(Some(LocationInformationComponent {
            vehicle_heading_data: CsmFlag::Yes,
            ..Default::default()
        }));
        for (info, offered) in [(car_info(None), false), (mute, false), (heading_only, true)] {
            let bridge = Iap2Bridge::default();
            let (car, _) = connect_car(&bridge, info);
            assert_eq!(
                bridge
                    .lock()
                    .car
                    .as_ref()
                    .unwrap()
                    .location_component()
                    .is_some(),
                offered
            );
            let _session = bridge.open_iphone(None);
            iphone_event(
                &bridge,
                CarPlayServerSessionEventTx::StartLocationInformation(StartLocationInformation {
                    global_positioning_system_fix_data: CsmFlag::Yes,
                    ..Default::default()
                }),
            );
            assert!(car.packets.lock().unwrap().is_empty());
        }
    }

    fn title(title: &str, artwork: Option<u8>) -> NowPlayingUpdate {
        NowPlayingUpdate {
            media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
                media_item_title: Some(title.into()),
                media_item_artist: Some("artist".into()),
                media_item_artwork_file_transfer_identifier: artwork,
                ..Default::default()
            }),
            playback_attributes: None,
        }
    }

    fn playing(elapsed: u32) -> NowPlayingUpdate {
        NowPlayingUpdate {
            media_item_attributes: None,
            playback_attributes: Some(NowPlayingUpdatePlaybackAttributes {
                playback_status: Some(PlaybackStatus::Playing),
                playback_elapsed_time_in_milliseconds: Some(elapsed),
                playback_queue_list_avail: Some(true),
                playback_queue_list_transfer_id: Some(200),
                ..Default::default()
            }),
        }
    }

    /// Asks for the title and cover art, but not for the artist.
    fn title_and_art() -> StartNowPlayingUpdates {
        StartNowPlayingUpdates {
            media_item_attributes: Some(StartNowPlayingUpdatesMediaItemAttributes {
                media_item_title: CsmFlag::Yes,
                media_item_artwork_file_transfer_identifier: CsmFlag::Yes,
                ..Default::default()
            }),
            playback_attributes: Some(StartNowPlayingUpdatesPlaybackAttributes {
                playback_status: CsmFlag::Yes,
                playback_elapsed_time_in_milliseconds: CsmFlag::Yes,
                playback_queue_list_avail: CsmFlag::Yes,
                playback_queue_list_transfer_id: CsmFlag::Yes,
                ..Default::default()
            }),
            playback_queue_list_content_transfer_info_request: None,
        }
    }

    fn assert_reset(car: &CarLink) {
        let updates = car.received::<NowPlayingUpdate>();
        assert_eq!(updates.len(), 5);
        assert_eq!(
            updates[0]
                .playback_attributes
                .as_ref()
                .unwrap()
                .playback_status,
            Some(PlaybackStatus::Stopped)
        );
        let ids: Vec<_> = updates
            .iter()
            .filter_map(|update| {
                update
                    .media_item_attributes
                    .as_ref()?
                    .media_item_artwork_file_transfer_identifier
            })
            .collect();
        assert_eq!(car.files(), ids.iter().map(|id| (*id, vec![])).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn car_gets_the_attributes_it_asked_for_and_cover_art_under_its_own_id() {
        use CarPlayServerSessionEventTx as Event;

        let bridge = Iap2Bridge::default();
        let (car, _) = connect_car(&bridge, car_info(None));
        let session = bridge.open_iphone(None);
        iphone_event(&bridge, Event::NowPlayingChanged(title("early", None)));
        assert!(car.received::<NowPlayingUpdate>().is_empty(), "nothing was asked for");
        disconnect_iphone(&bridge, session).await;

        bridge.on_car_start_now_playing(&title_and_art());
        assert_reset(&car);
        let session = bridge.open_iphone(None);

        iphone_event(&bridge, Event::CoverArtInvalidated);
        iphone_event(&bridge, Event::NowPlayingChanged(title("one", Some(255))));
        assert_eq!(
            car.received::<NowPlayingUpdate>(),
            [NowPlayingUpdate {
                media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
                    media_item_title: Some("one".into()),
                    media_item_artwork_file_transfer_identifier: Some(130),
                    ..Default::default()
                }),
                playback_attributes: None,
            }]
        );

        // The iPhone moves on before the cover art has arrived: the car keeps waiting for the same file
        iphone_event(&bridge, Event::CoverArtInvalidated);
        iphone_event(&bridge, Event::NowPlayingChanged(title("two", Some(129))));
        assert_eq!(car.received::<NowPlayingUpdate>().len(), 1);
        assert!(car.files().is_empty());
        iphone_event(&bridge, Event::CoverArt(vec![1, 2, 3]));
        assert!(car.received::<NowPlayingUpdate>().is_empty());
        assert_eq!(car.files(), [(130, vec![1, 2, 3])]);

        iphone_event(&bridge, Event::NowPlayingChanged(playing(5000)));
        let updates = car.received::<NowPlayingUpdate>();
        let playback = updates[0].playback_attributes.as_ref().unwrap();
        assert_eq!(playback.playback_elapsed_time_in_milliseconds, Some(5000));
        assert_eq!(playback.playback_queue_list_avail, Some(false));
        assert_eq!(playback.playback_queue_list_transfer_id, None);
        assert_eq!(updates[0].media_item_attributes, None);

        iphone_event(&bridge, Event::CoverArtInvalidated);
        iphone_event(&bridge, Event::NowPlayingChanged(title("three", Some(130))));
        iphone_event(&bridge, Event::CoverArtFailure);
        assert_eq!(car.files(), [(131, vec![])], "the car must not wait forever");
        car.received::<NowPlayingUpdate>();

        disconnect_iphone(&bridge, session).await;
        assert_reset(&car);
    }

    #[tokio::test]
    async fn late_car_is_told_what_is_playing_right_now() {
        use CarPlayServerSessionEventTx as Event;

        let bridge = Iap2Bridge::default();
        let _session = bridge.open_iphone(None);
        iphone_event(&bridge, Event::CoverArtInvalidated);
        iphone_event(&bridge, Event::NowPlayingChanged(title("one", Some(128))));
        iphone_event(&bridge, Event::CoverArt(vec![9]));
        iphone_event(&bridge, Event::NowPlayingChanged(playing(5000)));
        tokio::time::sleep(Duration::from_millis(60)).await;
        // Has no elapsed time, which must not make the clock stand still or start over
        iphone_event(&bridge, Event::NowPlayingChanged(title("one (live)", None)));
        tokio::time::sleep(Duration::from_millis(60)).await;

        let (car, _) = connect_car(&bridge, car_info(None));
        bridge.on_car_start_now_playing(&title_and_art());
        let updates = car.received::<NowPlayingUpdate>();
        assert_eq!(updates.len(), 1);
        let media = updates[0].media_item_attributes.as_ref().unwrap();
        assert_eq!(media.media_item_title.as_deref(), Some("one (live)"));
        assert_eq!(car.files(), [(media.media_item_artwork_file_transfer_identifier.unwrap(), vec![9])]);
        let elapsed = updates[0]
            .playback_attributes
            .as_ref()
            .unwrap()
            .playback_elapsed_time_in_milliseconds
            .unwrap();
        assert!((5110..6000).contains(&elapsed), "{elapsed}");

        bridge.on_car_stop_now_playing();
        iphone_event(&bridge, Event::NowPlayingChanged(title("two", None)));
        assert!(car.received::<NowPlayingUpdate>().is_empty());
    }

    #[tokio::test]
    async fn iphone_that_played_nothing_leaves_the_car_as_it_is() {
        let bridge = Iap2Bridge::default();
        let (car, _) = connect_car(&bridge, car_info(None));
        bridge.on_car_start_now_playing(&title_and_art());
        assert_reset(&car);
        let session = bridge.open_iphone(None);
        disconnect_iphone(&bridge, session).await;
        assert!(car.received::<NowPlayingUpdate>().is_empty());
    }
}
