use std::{
    fs, io,
    sync::Arc,
    time::{Duration, Instant},
};

use catplay_carplay::carplay_rx::{
    AirPlayReceiverHandleRef, AirPlayReceiverProfile, AirPlayReceiverSink,
    sink::{AirPlayServer, AirPlayServerShared},
};
use catplay_hap::HomekitStorageRef;
use catplay_iap2_bt::{BluetoothError, BluetoothManager};
use catplay_iap2_usb::{GadgetError, NcmHelper};
use catplay_mfi::MfiDeficeRef;
use catplay_util::{
    AbortOnDropHandle, ArcBox, AsyncShutdown, EventSleeper, Reconcilable, Reconciler, deadline_after, event_select, sleep, spawn,
};
use log::{debug, error, info, trace, warn};
use macaddr::MacAddr6;

use crate::{
    CarPlayServerSession, CarPlaySessionIdentity,
    unglitch::{UnglitchConfig, Unglitcher},
};

/// CarPlay HeadUnit (Wireless)
pub struct CarPlayWirelessGadget<T: AirPlayReceiverSink> {
    // AirPlay server
    server: Option<AirPlayServer>,
    // Bluetooth manager
    bluetooth: Option<BluetoothManager>,
    last_bt_peer: Option<MacAddr6>,
    last_bt_peer_task: Option<AbortOnDropHandle<()>>,
    name: String,

    hci: String,
    iface: String,
    ssid: String,
    pass: Option<String>,
    channel: Option<u8>,
    wpa: bool,

    // AirPlay shared state
    shared: AirPlayServerShared,

    // Dependencies
    homekit: HomekitStorageRef,
    mfi: Option<MfiDeficeRef>,

    // AirPlay sink
    sink: Arc<dyn Fn() -> T + Send + Sync + 'static>,

    invites_blocked: bool,
    last_mac: Option<MacAddr6>,

    // BT "last-connect" cache file
    bt_last_connect_cache_file: Option<String>,
    bt_last_connect_cache_loaded: bool,
    /// What the cache file is known to contain
    bt_last_connect_cached: Option<MacAddr6>,

    burst_wakeups: bool,

    unglitcher: Unglitcher,
    new_identity: Option<CarPlaySessionIdentity>,
}

impl<T: AirPlayReceiverSink> CarPlayWirelessGadget<T> {
    pub fn new(
        homekit: HomekitStorageRef,
        mfi: Option<MfiDeficeRef>,
        shared: AirPlayServerShared,
        name: &str,

        hci: &str,
        iface: &str,
        ssid: &str,
        pass: Option<&str>,
        wpa: bool,
        channel: Option<u8>,

        bt_last_connect_cache_file: Option<&str>,
        sink: impl Fn() -> T + Send + Sync + 'static,
    ) -> Reconciler<Self> {
        Reconciler::new(
            Self {
                last_bt_peer: None,
                last_bt_peer_task: None,
                name: name.into(),
                server: None,
                bluetooth: None,

                hci: hci.into(),
                iface: iface.into(),
                ssid: ssid.into(),
                pass: pass.map(|p| p.into()),
                wpa,
                channel,

                homekit,
                mfi,
                shared,
                sink: Arc::new(sink),
                invites_blocked: false,
                last_mac: None,
                bt_last_connect_cache_file: bt_last_connect_cache_file.map(|p| p.into()),
                bt_last_connect_cache_loaded: false,
                bt_last_connect_cached: None,
                burst_wakeups: false,
                unglitcher: Unglitcher::new(UnglitchConfig::for_iface(iface)),
                new_identity: None,
            },
            Ok(LocalState::Initial),
        )
    }
}

#[derive(thiserror::Error, Clone, PartialEq, Debug)]
pub enum CarPlayWirelessGadgetError {
    #[error("AirPlayServer: {0}")]
    AirPlayServer(ArcBox<io::Error>),
    #[error("Bonjour: {0}")]
    Bonjour(ArcBox<io::Error>),
    #[error("Bluetooth: {0}")]
    Bluetooth(ArcBox<BluetoothError>),

    #[error("MacAddressChanged: {prev} vs {current}")]
    MacAddressChanged { prev: MacAddr6, current: MacAddr6 },
    #[error("InterfaceGone: {0}")]
    InterfaceGone(GadgetError),
    #[error("Unexpected state")]
    UnexpectedState,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum CarPlayWirelessGadgetState {
    Initial,
    WaitingForBluetooth { hci: String },
    StartingBluetoothPower { hci: String, mac: MacAddr6 },
    StartingBluetooth { hci: String, mac: MacAddr6 },
    StartingLastConnect { hci: String, mac: MacAddr6, peer_mac: MacAddr6 },

    WaitingForInterface { iface: String },
    WaitingForInterfaceRunning { iface: String, mac: MacAddr6 },
    WaitingForStableMulticast { iface: String, mac: MacAddr6 },
    StartingServer { iface: String, mac: MacAddr6 },

    Inviting,
    Receiving,
    Passive,
}

type LocalResult<T> = Result<T, LocalError>;
type LocalStatus = LocalResult<LocalState>;
type LocalError = CarPlayWirelessGadgetError;
type LocalState = CarPlayWirelessGadgetState;

impl<T> From<LocalError> for LocalResult<T> {
    fn from(value: LocalError) -> Self {
        Err(value)
    }
}

impl From<LocalState> for LocalStatus {
    fn from(value: LocalState) -> Self {
        Ok(value)
    }
}

impl<T: AirPlayReceiverSink> CarPlayWirelessGadget<T> {
    const RESTART_DELAY: Duration = Duration::from_millis(1000);

    pub fn get_bt_last_connect(&mut self) -> Option<MacAddr6> {
        if let Some(bt) = self.bluetooth.as_mut() {
            return bt.get_last_connected();
        }
        None
    }

    pub fn set_bt_last_connect_cache_file(&mut self, file: impl Into<String>) {
        self.bt_last_connect_cache_file.replace(file.into());
        self.bt_last_connect_cache_loaded = false;
        self.bt_last_connect_cached = None;
    }

    fn load_bt_last_connect(&mut self) {
        if self.bt_last_connect_cache_loaded {
            return;
        }

        let Some(file) = self.bt_last_connect_cache_file.as_ref() else {
            return;
        };

        self.bt_last_connect_cache_loaded = true;

        let Ok(current) = fs::read_to_string(file) else {
            return;
        };

        match current.trim().parse::<MacAddr6>() {
            Ok(mac) => {
                self.last_bt_peer.replace(mac);
                self.bt_last_connect_cached.replace(mac);
            }
            Err(err) => {
                warn!("Failed to parse Bluetooth last-connect cache file {file}: {err:?}");
            }
        }
    }

    fn sync_bt_last_connect(&mut self) {
        if let Some(last_connect) = self.get_bt_last_connect() {
            self.cache_bt_last_connect(last_connect);
        }
    }

    /// Called on every wakeup, so it only touches the file when the address changes.
    fn cache_bt_last_connect(&mut self, mac: MacAddr6) {
        let Some(file) = self.bt_last_connect_cache_file.as_ref() else {
            return;
        };
        if self.bt_last_connect_cached == Some(mac) {
            return;
        }

        match fs::write(file, format!("{mac}\n")) {
            Ok(()) => self.bt_last_connect_cached = Some(mac),
            Err(err) => warn!("Failed to sync Bluetooth last-connect cache file {file}: {err:?}"),
        }
    }

    /// Keeps calling the iPhone over Bluetooth until it answers.
    fn page_iphone(hci: String, peer_mac: MacAddr6) -> AbortOnDropHandle<()> {
        spawn(async move {
            const INVITE_DEADLINE: Duration = Duration::from_millis(60000);
            const INVITE_RETRY: Duration = Duration::from_millis(100);
            // After the first minute, keep paging at a lower duty cycle so a phone that
            // arrives late (or turns Bluetooth on late) still gets reconnected. The task is
            // dropped, and the paging stops, once a session is received.
            const INVITE_RETRY_SLOW: Duration = Duration::from_millis(10000);

            let invite_deadline = Instant::now() + INVITE_DEADLINE;
            let mut last_err = None;
            let mut slow = false;

            loop {
                match BluetoothManager::invite_iphone(&hci, &peer_mac).await {
                    Ok(_) => {
                        info!("Successful reconnect to iPhone peer {peer_mac}");
                        return;
                    }
                    Err(err) => {
                        last_err.replace(err);
                    }
                }

                let remaining = invite_deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    if !slow {
                        slow = true;
                        if let Some(err) = last_err.as_ref() {
                            warn!(
                                "Failed to reconnect to iPhone peer {peer_mac} before invite deadline: {err:?}; retrying every {INVITE_RETRY_SLOW:?}"
                            );
                        }
                    }
                    sleep(INVITE_RETRY_SLOW).await;
                    continue;
                }

                sleep(remaining.min(INVITE_RETRY)).await;
            }
        })
    }

    fn find_active_session(&mut self) -> Option<AirPlayReceiverHandleRef> {
        if let Some(session) = self.shared.borrow()
            && self.iface == session.iface()
        {
            return Some(session);
        }

        None
    }

    /// How we introduce ourselves to iPhones over Bluetooth. Returned once, and again after a restart.
    pub fn take_new_identity(&mut self) -> Option<CarPlaySessionIdentity> {
        self.new_identity.take()
    }

    pub fn set_invites_blocked(&mut self, blocked: bool) {
        self.invites_blocked = blocked;
    }
}

impl<T: AirPlayReceiverSink> AsyncShutdown for CarPlayWirelessGadget<T> {
    async fn shutdown(&mut self) {
        self.unglitcher.cancel().await;
        self.server.take().shutdown().await;

        self.bluetooth.take();
        self.last_bt_peer_task.take();
    }
}

impl<T: AirPlayReceiverSink> EventSleeper for CarPlayWirelessGadget<T> {
    async fn sleep(&mut self) -> Option<catplay_util::EventToken> {
        event_select!(deadline_after(if self.burst_wakeups {
            Duration::from_millis(50)
        } else {
            // AirPlay does not provide a callback when a session is released,
            // so we periodically check find_active_session(). This fallback
            // exists primarily to detect that session release.
            Duration::from_millis(500)
        }))
    }
}

impl<T: AirPlayReceiverSink> Reconcilable for CarPlayWirelessGadget<T> {
    type Output = LocalStatus;

    async fn on_update(&mut self, new: LocalStatus) -> LocalStatus {
        match new {
            Ok(ref ok) => info!("Progressing -> {ok:?}"),
            Err(ref err) => error!("Entered error state: {err:?}"),
        };

        if new.is_err() {
            debug!("Cleaning up due to error state");
            if let Some(mut server) = self.server.take() {
                server.shutdown().await;
            }
            self.bluetooth.take();
            self.last_mac.take();
        }

        if !matches!(new, Ok(LocalState::Inviting)) {
            self.unglitcher.cancel().await;
        }
        if matches!(new, Ok(LocalState::Receiving)) {
            self.unglitcher.on_session();
        }

        self.burst_wakeups = match new {
            Err(_) => true,
            Ok(LocalState::Inviting | LocalState::Receiving | LocalState::Passive) => false,
            Ok(_) => true,
        };

        new
    }

    async fn render(&mut self, prev: LocalStatus, update: Instant) -> LocalStatus {
        let Ok(_status) = prev.as_ref() else {
            let err = prev.err().unwrap();

            if update.elapsed() > Self::RESTART_DELAY {
                return LocalState::Initial.into();
            }

            return err.into();
        };

        self.load_bt_last_connect();
        self.sync_bt_last_connect();

        // Healthcheck - AirPlay server
        if let Some(_server) = self.server.as_ref() {
            // TODO - detect accept() failures
        }

        if let Some(last_mac) = self.last_mac {
            let mac = NcmHelper::find_mac_address(&self.iface);
            match mac {
                Ok(v) if v != last_mac => {
                    return Err(LocalError::MacAddressChanged {
                        prev: last_mac,
                        current: v,
                    });
                }
                Err(err) => {
                    return Err(LocalError::InterfaceGone(err));
                }
                _ => {}
            }
        }

        match _status {
            LocalState::Initial => LocalState::WaitingForBluetooth { hci: self.hci.clone() }.into(),
            LocalState::WaitingForBluetooth { hci } => {
                let mac = match BluetoothManager::query_mac(hci).await {
                    Err(err) => {
                        trace!("BlueZ is down: {err:?}");
                        return LocalState::WaitingForBluetooth { hci: hci.into() }.into();
                    }
                    Ok(v) => v,
                };

                debug!("Discovered Bluetooth MAC: {mac}");
                LocalState::StartingBluetooth { hci: hci.clone(), mac }.into()
            }
            LocalState::StartingBluetooth { hci, mac } => {
                let mfi = self.mfi.clone();
                let identity = CarPlaySessionIdentity {
                    display_name: self.name.clone(),
                    ncm_iface: None,
                    bt_mac: Some(*mac),
                    wifi_ssid: Some(self.ssid.clone()),
                    wifi_passphrase: self.pass.clone(),
                    wifi_is_wpa: self.wpa,
                    wifi_channel: self.channel,
                    is_usb_transport: false,
                    has_gps: true,
                    wants_now_playing: false,
                    ..CarPlaySessionIdentity::default()
                };

                self.new_identity = Some(identity.clone());
                let cb = move || CarPlayServerSession::new(mfi.clone(), identity.clone()).0;
                let mut mgr = BluetoothManager::new(false, true, true, hci, cb);
                mgr.start()
                    .await
                    .map_err(|e| LocalError::Bluetooth(e.into()))?;

                self.bluetooth.replace(mgr);

                LocalState::StartingBluetoothPower {
                    hci: hci.into(),
                    mac: *mac,
                }
                .into()
            }
            LocalState::StartingBluetoothPower { hci, mac } => {
                // If possible, our app will be the first to set Powered = true;
                // this isn't strictly necessary, but reduces chances of a race where iOS caches SDP profiles without iAP2

                if let Err(err) = BluetoothManager::start_power(hci, &self.name).await {
                    debug!("Could not power-up Bluetooth: {err:?}");

                    // Repeated Powered = true attempts also automate unglitching process of some Realtek chips
                    return LocalState::StartingBluetoothPower {
                        hci: hci.into(),
                        mac: *mac,
                    }
                    .into();
                }

                LocalState::WaitingForInterface { iface: self.iface.clone() }.into()
            }
            LocalState::WaitingForInterface { iface } => {
                let mac = NcmHelper::find_mac_address(iface);
                match mac {
                    Ok(mac) => {
                        self.last_mac.replace(mac);
                        LocalState::WaitingForInterfaceRunning {
                            iface: iface.to_string(),
                            mac,
                        }
                    }
                    .into(),
                    Err(_) => LocalState::WaitingForInterface { iface: iface.to_string() }.into(),
                }
            }
            LocalState::WaitingForInterfaceRunning { iface, mac } => {
                let stable = NcmHelper::is_iface_running(iface);

                match stable {
                    Ok(true) => LocalState::WaitingForStableMulticast {
                        iface: iface.to_string(),
                        mac: *mac,
                    }
                    .into(),
                    _ => LocalState::WaitingForInterfaceRunning {
                        iface: iface.to_string(),
                        mac: *mac,
                    }
                    .into(),
                }
            }

            LocalState::WaitingForStableMulticast { iface, mac } => {
                let stable = NcmHelper::is_mdns_v6_stable(iface);

                match stable {
                    Ok(_) => LocalState::StartingServer {
                        iface: iface.to_string(),
                        mac: *mac,
                    }
                    .into(),
                    Err(_) => LocalState::WaitingForStableMulticast {
                        iface: iface.to_string(),
                        mac: *mac,
                    }
                    .into(),
                }
            }

            LocalState::StartingServer { iface, mac } => {
                const SERVER_BIND_PORT: u16 = 5000;

                let sink = self.sink.clone();
                let mut server = AirPlayServer::new(
                    SERVER_BIND_PORT,
                    *mac,
                    iface,
                    self.homekit.clone(),
                    self.mfi.clone(),
                    self.shared.clone(),
                    AirPlayReceiverProfile::CarPlay,
                    move || (sink)(),
                );

                self.last_mac.replace(*mac);
                self.unglitcher.recover().await;
                server
                    .bind()
                    .await
                    .map_err(|err| LocalError::AirPlayServer(err.into()))?;
                server
                    .start_advertise()
                    .map_err(|err| LocalError::Bonjour(err.into()))?;
                self.server.replace(server);

                if let Some(last_bt_peer) = self.last_bt_peer {
                    return LocalState::StartingLastConnect {
                        hci: self.hci.clone(),
                        mac: *mac,
                        peer_mac: last_bt_peer,
                    }
                    .into();
                }

                match self.invites_blocked {
                    true => LocalState::Passive.into(),
                    false => LocalState::Inviting.into(),
                }
            }
            LocalState::StartingLastConnect { hci, peer_mac, .. } => {
                if self.last_bt_peer_task.is_none() {
                    self.last_bt_peer_task
                        .replace(Self::page_iphone(hci.clone(), *peer_mac));
                }
                match self.invites_blocked {
                    true => LocalState::Passive.into(),
                    false => LocalState::Inviting.into(),
                }
            }
            LocalState::Inviting {} => {
                if self.find_active_session().is_some() {
                    return LocalState::Receiving.into();
                }

                let Some(server) = self.server.as_mut() else {
                    return LocalError::UnexpectedState.into();
                };

                server.start_inviting();

                if self.invites_blocked {
                    return LocalState::Passive.into();
                }

                let now = Instant::now();
                let invites = server.invites().accepted(now);
                if let Some(peer) = self.unglitcher.reconcile(invites, &self.shared, now).await {
                    server.invites().reset();
                    server.reannounce();
                    if let Some(mac) = peer
                        .bt_mac
                        .or_else(|| self.get_bt_last_connect())
                        .or(self.last_bt_peer)
                    {
                        info!("iPhone was off the Wi-Fi, calling it over Bluetooth at {mac}");
                        self.last_bt_peer_task
                            .replace(Self::page_iphone(self.hci.clone(), mac));
                    }
                }

                LocalState::Inviting.into()
            }
            LocalState::Receiving | LocalState::Passive => {
                let Some(server) = self.server.as_mut() else {
                    return LocalError::UnexpectedState.into();
                };

                if _status == &LocalState::Receiving {
                    self.last_bt_peer_task.take(); // Stop last connect task now
                }

                server.stop_inviting();

                // The session just ended (e.g. the phone's Wi-Fi went away). The phone dropped its Bluetooth
                // link when the session started, so nothing brings it back unless we page it again.
                if _status == &LocalState::Receiving
                    && self.find_active_session().is_none()
                    && let Some(mac) = self.last_mac
                    && let Some(peer_mac) = self.get_bt_last_connect().or(self.last_bt_peer)
                {
                    info!("Session ended, reconnecting to iPhone peer {peer_mac}");
                    return LocalState::StartingLastConnect {
                        hci: self.hci.clone(),
                        mac,
                        peer_mac,
                    }
                    .into();
                }

                match self.find_active_session() {
                    None if self.invites_blocked => LocalState::Passive.into(),
                    None => LocalState::Inviting.into(),
                    Some(_) => LocalState::Receiving.into(),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hostapd::fake::FakeHostapd;
    use catplay_carplay::{
        carplay_rx::sink::{AirPlayReceiverHandleImpl, AirPlaySessionGuard},
        clock::TimingClient,
        rtsp_frame::RtspError,
    };
    use catplay_hap::HomekitStorageFile;
    use catplay_util::{EventReconciler, mpsc};

    struct Sink;

    impl AsyncShutdown for Sink {}
    impl EventSleeper for Sink {}
    impl EventReconciler for Sink {
        type Error = RtspError;
    }
    impl AirPlayReceiverSink for Sink {}

    fn gadget(file: &str) -> Reconciler<CarPlayWirelessGadget<Sink>> {
        CarPlayWirelessGadget::new(
            HomekitStorageFile::memory(),
            None,
            AirPlayServerShared::new(),
            "test",
            "hci0",
            "wlan0",
            "test",
            None,
            true,
            None,
            Some(file),
            || Sink,
        )
    }

    const PHONE: MacAddr6 = MacAddr6::new(0x5a, 1, 2, 3, 4, 5);

    /// A gadget that is inviting, without Bluetooth and Bonjour.
    fn inviting(hostapd: &FakeHostapd, grace: Duration) -> Reconciler<CarPlayWirelessGadget<Sink>> {
        let mut gadget = gadget("/nonexistent/cache");
        *gadget.state_mut() = LocalState::Inviting.into();
        let child = gadget.child_mut();
        child.server = Some(AirPlayServer::new(
            0,
            MacAddr6::nil(),
            "wlan0",
            HomekitStorageFile::memory(),
            None,
            child.shared.clone(),
            AirPlayReceiverProfile::CarPlay,
            || Sink,
        ));
        child.unglitcher = Unglitcher::new(UnglitchConfig {
            hostapd: hostapd.ctrl.clone(),
            grace,
            hold: Duration::from_millis(200),
            ..UnglitchConfig::for_iface("wlan0")
        });
        gadget
    }

    fn accept_invites(gadget: &mut Reconciler<CarPlayWirelessGadget<Sink>>, count: usize) {
        let invites = gadget.child().server.as_ref().unwrap().invites();
        for _ in 0..count {
            invites.on_accepted(Some(MacAddr6::new(1, 2, 3, 4, 5, 6)), &[], Instant::now());
        }
    }

    async fn run_for(gadget: &mut Reconciler<CarPlayWirelessGadget<Sink>>, duration: Duration) {
        let end = Instant::now() + duration;
        while Instant::now() < end {
            let _ = gadget.reconcile().await;
            sleep(Duration::from_millis(5)).await;
        }
    }

    fn start_session(gadget: &Reconciler<CarPlayWirelessGadget<Sink>>) -> AirPlaySessionGuard {
        let handle = AirPlayReceiverHandleImpl::new(None, TimingClient::new().1, mpsc::unbounded().0, "wlan0", true, mpsc::channel(1).0);
        gadget.child().shared.lock(Arc::new(handle)).unwrap()
    }

    #[tokio::test]
    async fn iphone_that_never_connects_is_unglitched_once() {
        let hostapd = FakeHostapd::start(&[PHONE]);
        let mut gadget = inviting(&hostapd, Duration::from_millis(100));

        accept_invites(&mut gadget, 1);
        run_for(&mut gadget, Duration::from_millis(150)).await;
        assert!(hostapd.commands().is_empty(), "one accepted invite is normal");

        accept_invites(&mut gadget, 1);
        run_for(&mut gadget, Duration::from_millis(100)).await;
        assert_eq!(hostapd.denied(), [PHONE]);
        assert!(gadget.child().last_bt_peer_task.is_none(), "too early to call it");

        run_for(&mut gadget, Duration::from_millis(200)).await;
        assert!(hostapd.denied().is_empty());
        assert!(gadget.child().last_bt_peer_task.is_some());
        let commands = hostapd.commands().len();

        // It has come back but still does not connect
        accept_invites(&mut gadget, 5);
        run_for(&mut gadget, Duration::from_millis(200)).await;
        assert_eq!(hostapd.commands().len(), commands, "cooldown was ignored");
    }

    #[tokio::test]
    async fn session_ends_the_ban_and_prevents_another() {
        let hostapd = FakeHostapd::start(&[PHONE]);
        let mut gadget = inviting(&hostapd, Duration::ZERO);
        accept_invites(&mut gadget, 2);
        run_for(&mut gadget, Duration::from_millis(100)).await;
        assert_eq!(hostapd.denied(), [PHONE]);

        let session = start_session(&gadget);
        let _ = gadget.reconcile().await;
        assert_eq!(gadget.state(), &Ok(LocalState::Receiving));
        assert!(hostapd.denied().is_empty());

        let commands = hostapd.commands().len();
        accept_invites(&mut gadget, 5);
        run_for(&mut gadget, Duration::from_millis(100)).await;
        assert_eq!(hostapd.commands().len(), commands, "touched the Wi-Fi during a session");
        drop(session);
    }

    #[tokio::test]
    async fn leaving_the_inviting_state_ends_the_ban() {
        let hostapd = FakeHostapd::start(&[PHONE]);
        for shutdown in [false, true] {
            let mut gadget = inviting(&hostapd, Duration::ZERO);
            hostapd.state.lock().unwrap().stations = vec![PHONE];
            accept_invites(&mut gadget, 2);
            run_for(&mut gadget, Duration::from_millis(100)).await;
            assert_eq!(hostapd.denied(), [PHONE]);

            match shutdown {
                true => gadget.shutdown().await,
                false => {
                    gadget.child_mut().set_invites_blocked(true);
                    let _ = gadget.reconcile().await;
                    assert_eq!(gadget.state(), &Ok(LocalState::Passive));
                }
            }
            assert!(hostapd.denied().is_empty());
        }
    }

    #[tokio::test]
    async fn bt_cache_file_is_only_touched_when_the_address_changes() {
        let path = std::env::temp_dir().join(format!("catplay-bt-cache-{}", std::process::id()));
        let file = path.to_str().unwrap();
        let (first, second) = (MacAddr6::new(1, 2, 3, 4, 5, 6), MacAddr6::new(6, 5, 4, 3, 2, 1));
        fs::write(&path, format!("{first}\n")).unwrap();

        let mut gadget = gadget(file);
        let gadget = gadget.child_mut();
        gadget.load_bt_last_connect();
        assert_eq!(gadget.last_bt_peer, Some(first));

        // Neither read nor written again while the address stays the same
        fs::write(&path, "untouched").unwrap();
        gadget.cache_bt_last_connect(first);
        assert_eq!(fs::read_to_string(&path).unwrap(), "untouched");

        gadget.cache_bt_last_connect(second);
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("{second}\n"));
        fs::write(&path, "untouched").unwrap();
        gadget.cache_bt_last_connect(second);
        assert_eq!(fs::read_to_string(&path).unwrap(), "untouched");

        // A write that failed is tried again
        gadget.set_bt_last_connect_cache_file("/nonexistent/cache");
        gadget.cache_bt_last_connect(second);
        assert_eq!(gadget.bt_last_connect_cached, None);

        fs::remove_file(path).unwrap();
    }
}
