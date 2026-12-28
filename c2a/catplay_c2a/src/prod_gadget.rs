use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use catplay_carplay::{
    carplay_rx::sink::AirPlayServerShared,
    carplay_tx::{AirPlayTransmitterImpl, AirPlayTransmitterProxyRef, AirPlayTransmitterSessionError, TeardownGuard},
    rtsp_frame::RtspError,
};
use catplay_carplay_rx_gadget::{CarPlayWirelessGadget, CarPlayWirelessGadgetError, CarPlayWirelessGadgetState, PhoneControl};
use catplay_carplay_tx_gadget::{
    client::{CarPlayUsbClientGadget, CarPlayUsbClientGadgetError, CarPlayUsbClientGadgetStatus},
    iap2_bridge::Iap2Bridge,
};
use catplay_hap::HomekitStorageRef;
use catplay_iap2_usb::GadgetError;
use catplay_mfi::MfiDeficeRef;
use catplay_util::{
    AsyncShutdown, EventReconciler, EventSleeper, EventToken, Reconcilable, Reconciler, deadline_after, event_select, mpsc,
};
use log::{debug, error, info};
use tokio::sync::Mutex as TokioMutex;

use crate::proxy_rpc::{AppContext, CarManager, CarPlayRxSession, TxAdapter, TxAdapterOp, reboot_system};

pub struct ProdGadgetConfig {
    pub homekit_rx: HomekitStorageRef,
    pub homekit_tx: HomekitStorageRef,
    pub mfi: Option<MfiDeficeRef>,

    // Car side UDC. None = autodiscover only UDC, Some = UDC name
    pub udc_tx: Option<String>,
    // Extra UDC for optional USB receive. None = disabled, Some = UDC name
    pub udc_rx: Option<String>,

    pub bt_name: String,
    pub hci: String,
    pub iface: String,
    pub wpa: bool,
    pub ssid: String,
    pub channel: Option<u8>,
    pub passphrase: String,

    pub bt_cache_file: String,
    pub persist_dir: Option<PathBuf>,
}

pub struct ProdGadget {
    cfg: ProdGadgetConfig,

    rx: Option<Reconciler<CarPlayWirelessGadget<CarPlayRxSession>>>,
    // rx_usb: Option<Reconciler<CarPlayUsbGadget<CarPlayRxSession>>>,
    tx: Option<Reconciler<CarPlayUsbClientGadget>>,
    pending_transmitter: Arc<TokioMutex<Option<TeardownGuard<AirPlayTransmitterImpl>>>>,

    last_tx: Arc<Mutex<Option<ProdGadgetSession>>>,
    iap2: Iap2Bridge,
    phones: PhoneControl,
    burst_wakeups: bool,
}

#[derive(Clone, PartialEq, Debug, thiserror::Error)]
pub enum ProdGadgetError {
    #[error("Rx error: {0}")]
    Rx(#[from] CarPlayWirelessGadgetError),
    #[error("Tx error: {0}")]
    Tx(#[from] CarPlayUsbClientGadgetError),

    #[error("Failed to setup usb client, missing udc? {0}")]
    FailedToSetupUsbClient(GadgetError),

    #[error("Failed to start the car session: {0}")]
    CarSession(RtspError),

    #[error("Transmitter reached eof before pickup: {0}")]
    UnpickedTransmitterEof(#[from] AirPlayTransmitterSessionError),
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ProdGadgetState {
    Initial,
    WaitingForUdc,
    WaitingForUsbTransmitterGadget,
    WaitingForWirelessCarPlayGadget,

    WaitingForCar,
    WaitingForIPhone,

    Running,
}

type LocalResult<T> = Result<T, LocalError>;
type LocalStatus = LocalResult<LocalState>;
type LocalError = ProdGadgetError;
type LocalState = ProdGadgetState;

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

impl ProdGadget {
    const RESTART_DELAY: Duration = Duration::from_millis(1000);

    pub fn new(cfg: ProdGadgetConfig) -> Reconciler<Self> {
        Reconciler::new(
            Self {
                cfg,
                // rx_usb: None,
                rx: None,
                tx: None,
                pending_transmitter: Default::default(),
                last_tx: Default::default(),
                iap2: Default::default(),
                phones: Default::default(),
                burst_wakeups: false,
            },
            Ok(ProdGadgetState::Initial),
        )
    }

    fn app_context(cfg: &ProdGadgetConfig, phones: &PhoneControl) -> AppContext {
        AppContext {
            persist_dir: cfg.persist_dir.clone(),
            hci: cfg.hci.clone(),
            bt_name: cfg.bt_name.clone(),
            wifi: Some(match cfg.channel {
                Some(channel) => format!("{}, channel {channel}", cfg.ssid),
                None => cfg.ssid.clone(),
            }),
            phones: phones.clone(),
            reboot: Arc::new(reboot_system),
        }
    }
}

impl AsyncShutdown for ProdGadget {
    async fn shutdown(&mut self) {
        self.pending_transmitter.lock().await.take();

        if let Some(mut rx) = self.rx.take() {
            rx.shutdown().await;
        }
        // if let Some(mut rx_usb) = self.rx_usb.take() {
        //     rx_usb.shutdown().await;
        // }
        if let Some(mut tx) = self.tx.take() {
            tx.shutdown().await;
        }
    }
}

#[derive(Clone)]
pub struct ProdGadgetSession {
    pub proxy_tx: mpsc::UnboundedSender<TxAdapterOp>,
}

impl ProdGadgetSession {
    /// Starts the [CarManager] of a car that has just connected.
    pub async fn start(car: TeardownGuard<AirPlayTransmitterProxyRef>, context: AppContext) -> LocalResult<Self> {
        let (proxy_tx, proxy_rx) = mpsc::unbounded();
        CarManager::new(car, proxy_rx, context)
            .await
            .map_err(LocalError::CarSession)?
            .background();
        Ok(Self { proxy_tx })
    }

    /// False once the [CarManager] is gone, usually because the car has disconnected.
    pub fn is_alive(&self) -> bool {
        !self.proxy_tx.is_closed()
    }

    /// Returns the current session, and forgets it if it is over.
    fn current(last: &Mutex<Option<Self>>) -> Option<Self> {
        let mut last = last.lock().unwrap();
        if last.as_ref().is_some_and(|session| !session.is_alive()) {
            info!("Car session is over");
            last.take();
        }
        last.clone()
    }
}

impl EventSleeper for ProdGadget {
    async fn sleep(&mut self) -> Option<EventToken> {
        let mut pending_transmitter = self.pending_transmitter.lock().await;
        let fallback = if self.burst_wakeups {
            Duration::from_millis(50)
        } else {
            Duration::from_millis(500)
        };

        event_select!(
            pending_transmitter.as_mut(),
            self.tx,
            // self.rx_usb,
            self.rx,
            deadline_after(fallback)
        )
    }
}

impl Reconcilable for ProdGadget {
    type Output = LocalStatus;

    async fn on_update(&mut self, new: LocalStatus) -> LocalStatus {
        match new {
            Ok(ref ok) => info!("Progressing -> {ok:?}"),
            Err(ref err) => error!("Entered error state: {err:?}"),
        };

        if new.is_err() {
            debug!("Cleaning up due to error state");
            self.pending_transmitter.lock().await.take();
            if let Some(rx) = self.rx.as_mut() {
                rx.child_mut().set_invites_blocked(true)
            };
        }

        self.burst_wakeups = new.is_err()
            || matches!(
                new,
                Ok(ProdGadgetState::Initial)
                    | Ok(ProdGadgetState::WaitingForUdc)
                    | Ok(ProdGadgetState::WaitingForUsbTransmitterGadget)
                    | Ok(ProdGadgetState::WaitingForWirelessCarPlayGadget)
            );

        new
    }

    async fn render(&mut self, prev: LocalStatus, update: Instant) -> LocalStatus {
        let _ = self.rx.reconcile().await;
        // let _ = self.rx_usb.reconcile().await;
        let _ = self.tx.reconcile().await;

        let Ok(_status) = prev.as_ref() else {
            let err = prev.err().unwrap();

            if update.elapsed() > Self::RESTART_DELAY {
                return LocalState::Initial.into();
            }

            return err.into();
        };

        let shared = AirPlayServerShared::new();

        if self.rx.is_none() {
            self.rx.replace(CarPlayWirelessGadget::new(
                self.cfg.homekit_rx.clone(),
                self.cfg.mfi.clone(),
                shared.clone(),
                &self.cfg.bt_name,
                &self.cfg.hci,
                &self.cfg.iface,
                &self.cfg.ssid,
                Some(&self.cfg.passphrase),
                self.cfg.wpa,
                self.cfg.channel,
                Some(&self.cfg.bt_cache_file),
                self.phones.clone(),
                {
                    let car = self.last_tx.clone();
                    let iap2 = self.iap2.clone();
                    let mfi = self.cfg.mfi.clone();
                    let phones = self.phones.clone();

                    move || {
                        let Some(car) = ProdGadgetSession::current(&car) else {
                            return CarPlayRxSession::reject();
                        };

                        let sess = TxAdapter::new(car.proxy_tx.clone());
                        CarPlayRxSession::new(sess)
                            .with_iap2(iap2.clone(), mfi.clone())
                            .with_phone_control(phones.clone())
                    }
                },
            ));
        }

        if self.tx.is_none() {
            let gadget = CarPlayUsbClientGadget::new(
                "default",
                "aa:bb:cc:dd:ee:ff",
                self.cfg.udc_tx.as_deref(),
                self.cfg.homekit_tx.clone(),
                false,
                self.iap2.clone(),
            )
            .map_err(|err| LocalError::FailedToSetupUsbClient(err))?;
            self.tx.replace(gadget);
        }
        let mut pending_transmitter = self.pending_transmitter.lock().await;

        // Transmitter reached error status after successful handshake, but before being picked up by the receiver.
        if let Err(err) = pending_transmitter.reconcile().await {
            return Err(err)?;
        }

        let tx = self.tx.as_mut().unwrap();
        let rx = self.rx.as_mut().unwrap();
        if let Some(identity) = rx.child_mut().take_new_identity() {
            self.iap2.set_identity(identity);
        }
        if pending_transmitter.is_none()
            && let Some(transmitter) = tx.child_mut().pop_transmitter()
        {
            debug!("Got a transmitter");
            // pending_transmitter.replace(transmitter);

            let session = ProdGadgetSession::start(transmitter, Self::app_context(&self.cfg, &self.phones)).await?;
            self.phones.resume();
            self.last_tx.lock().unwrap().replace(session);
        }

        rx.child_mut()
            .set_invites_blocked(ProdGadgetSession::current(&self.last_tx).is_none());

        match _status {
            ProdGadgetState::Initial => ProdGadgetState::WaitingForUdc.into(),
            ProdGadgetState::WaitingForUdc => ProdGadgetState::WaitingForUsbTransmitterGadget.into(),
            ProdGadgetState::WaitingForUsbTransmitterGadget => ProdGadgetState::WaitingForWirelessCarPlayGadget.into(),
            ProdGadgetState::WaitingForWirelessCarPlayGadget => ProdGadgetState::WaitingForCar.into(),
            ProdGadgetState::WaitingForCar => match tx.state() {
                Ok(CarPlayUsbClientGadgetStatus::Transmitting | CarPlayUsbClientGadgetStatus::TransmitterReadyForPickup) => {
                    ProdGadgetState::WaitingForIPhone.into()
                }

                _ if pending_transmitter.is_some() => ProdGadgetState::WaitingForIPhone.into(),
                _ => ProdGadgetState::WaitingForCar.into(),
            },
            ProdGadgetState::WaitingForIPhone => match rx.state() {
                Ok(CarPlayWirelessGadgetState::Receiving) => ProdGadgetState::Running.into(),
                _ => ProdGadgetState::WaitingForIPhone.into(),
            },
            ProdGadgetState::Running => {
                let still_transmitting = matches!(tx.state(), Ok(CarPlayUsbClientGadgetStatus::Transmitting));
                let still_receiving = matches!(rx.state(), Ok(CarPlayWirelessGadgetState::Receiving));

                match still_receiving && still_transmitting {
                    true => ProdGadgetState::Running.into(),
                    false => ProdGadgetState::WaitingForCar.into(),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy_rpc::loopback_sim::{SimCar, connect_car};

    #[tokio::test]
    async fn session_is_forgotten_once_the_car_has_left() {
        let (car, transmitter) = connect_car(SimCar::default()).await;
        let session = ProdGadgetSession::start(transmitter, AppContext::default())
            .await
            .unwrap();
        let last = Mutex::new(Some(session));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(ProdGadgetSession::current(&last).is_some());

        drop(car);
        tokio::time::timeout(Duration::from_secs(5), async {
            while ProdGadgetSession::current(&last).is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the session outlived the car");
        assert!(last.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn car_without_a_display_is_an_error_instead_of_a_panic() {
        let (_car, transmitter) = connect_car(SimCar {
            without_display: true,
            ..Default::default()
        })
        .await;
        assert!(matches!(
            ProdGadgetSession::start(transmitter, AppContext::default()).await,
            Err(ProdGadgetError::CarSession(_))
        ));
    }
}
