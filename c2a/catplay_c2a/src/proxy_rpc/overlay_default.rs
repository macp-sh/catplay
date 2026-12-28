use std::{
    collections::HashMap,
    fs, io,
    path::PathBuf,
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};

use catplay_bt::{BluezManager, BluezResult, PairedDevice, PairingRequest};
use catplay_carplay::msg::{CommandHidSendReport, HidDevice};
use catplay_carplay_rx_gadget::PhoneControl;
use catplay_util::{Deadline, EventSleeper, EventToken, LazyAsync, event_select, spawn, spawn_blocking};
use log::{debug, error, info, warn};
use macaddr::MacAddr6;

use super::{
    hid_touch_layout::{ButtonLayout, TouchLayout},
    phone_app::{AppAction, CarTraits, PairingPrompt, Phone, PhoneApp},
};
use crate::{
    proxy_rpc::{OverlayPeerState, OverlayPolicy},
    ui::{Footer, UiState, display_name},
};

/// Restarts the dongle. Only returns if that fails, or shortly before it happens.
pub type RebootAction = Arc<dyn Fn(RebootKind) -> io::Result<()> + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebootKind {
    /// Everything that runs is asked to stop first.
    Orderly,
    /// By the kernel at once, for when something doesn't stop
    Forced,
}

/// The dongle: what outlives the session with a car
#[derive(Clone)]
pub struct AppContext {
    pub persist_dir: Option<PathBuf>,
    pub hci: String,
    /// What iPhones call us in their Bluetooth settings
    pub bt_name: String,
    /// Describes our Wi-Fi to the user.
    pub wifi: Option<String>,
    pub phones: PhoneControl,
    pub reboot: RebootAction,
}

impl Default for AppContext {
    fn default() -> Self {
        Self {
            persist_dir: None,
            hci: "hci0".into(),
            bt_name: "CatPlay".into(),
            wifi: None,
            phones: Default::default(),
            reboot: Arc::new(|_| Err(io::ErrorKind::Unsupported.into())),
        }
    }
}

pub fn reboot_system(kind: RebootKind) -> io::Result<()> {
    unsafe { libc::sync() };
    match kind {
        RebootKind::Orderly => {
            let status = Command::new("/sbin/reboot").status()?;
            match status.success() {
                true => Ok(()),
                false => Err(io::Error::other(format!("reboot failed: {status}"))),
            }
        }
        // Doesn't return if it works
        RebootKind::Forced => {
            unsafe { libc::reboot(libc::RB_AUTOBOOT) };
            Err(io::Error::last_os_error())
        }
    }
}

struct Touchscreen {
    layout: TouchLayout,
    touch: Option<Touch>,
}

/// From when a finger comes down until it is gone. All of it is for whoever had the screen when it began.
#[derive(Clone, Copy)]
struct Touch {
    is_for_app: bool,
    /// The screen has changed hands meanwhile, so the rest is for nobody.
    is_lost: bool,
}
/// Runs [PhoneApp]: tells it what happens, and does what it wants.
pub struct OverlayPolicyDefault {
    context: AppContext,
    app: PhoneApp,
    touchscreens: HashMap<String, Touchscreen>,
    buttons: HashMap<String, ButtonLayout>,

    bluez: LazyAsync<BluezManager>,
    phones: LazyAsync<BluezResult<Vec<PairedDevice>>>,
    is_querying_phones: bool,
    phones_due: Instant,
    /// Pairings that the next query has to delete first
    to_delete: Vec<MacAddr6>,
    /// Whether the iPhone that was accepted last has been paired
    pairing: LazyAsync<BluezResult<bool>>,
    footer_due: Instant,
    reboot: LazyAsync<io::Result<()>>,
    /// When to force the reboot, as an orderly one should be long over
    force_reboot_at: Option<Instant>,
    wants_car_menu: bool,
}

impl OverlayPolicyDefault {
    const PHONES_REFRESH: Duration = Duration::from_secs(3);
    const FOOTER_REFRESH: Duration = Duration::from_secs(10);
    /// iPhones ask their user for about half a minute.
    const PAIRING_TIMEOUT: Duration = Duration::from_secs(45);
    const REBOOT_TIMEOUT: Duration = Duration::from_secs(8);

    pub fn new(context: AppContext, car: CarTraits, hid_devices: &[HidDevice], night: bool) -> Self {
        let now = Instant::now();
        let hci = context.hci.clone();
        Self {
            app: PhoneApp::new(car, context.bt_name.clone(), night, now),
            touchscreens: hid_devices
                .iter()
                .filter_map(|device| {
                    let layout = TouchLayout::parse(device.hid_descriptor.as_ref())?;
                    Some((device.uuid.clone(), Touchscreen { layout, touch: None }))
                })
                .collect(),
            buttons: hid_devices
                .iter()
                .filter_map(|device| {
                    let layout = ButtonLayout::parse(device.hid_descriptor.as_ref())?;
                    Some((device.uuid.clone(), layout))
                })
                .collect(),
            bluez: LazyAsync::new(move || Self::start_pin_agent(hci)),
            phones: Default::default(),
            is_querying_phones: false,
            phones_due: now,
            to_delete: Vec::new(),
            pairing: Default::default(),
            footer_due: now,
            reboot: Default::default(),
            force_reboot_at: None,
            wants_car_menu: false,
            context,
        }
    }

    async fn start_pin_agent(hci: String) -> BluezManager {
        loop {
            let mut mgr = BluezManager::new();
            match mgr.register_pin_agent().await {
                Ok(()) => match Self::accept_new_phones(&hci).await {
                    Ok(()) => return mgr,
                    Err(err) => warn!("Failed to make the BlueZ adapter discoverable and pairable: {err}"),
                },
                Err(err) => debug!("BlueZ agent not available: {err}"),
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    async fn accept_new_phones(hci: &str) -> BluezResult<()> {
        let mgr = BluezManager::new();
        mgr.set_discoverable(hci, true).await?;
        mgr.set_pairable(hci, true).await
    }

    fn pairing_request(&self) -> Option<PairingRequest> {
        self.bluez.as_ref().as_ref()?.get_pairing_request()
    }

    /// Asks BlueZ for the paired iPhones, once it has deleted those that the user doesn't want any more.
    ///
    /// Must not be called while it is busy with that, as starting over would lose its answer and maybe the deletion.
    fn query_phones(&mut self, now: Instant) {
        let hci = self.context.hci.clone();
        let to_delete = std::mem::take(&mut self.to_delete);
        self.is_querying_phones = true;
        self.phones_due = now + Self::PHONES_REFRESH;
        self.phones.reset(move || async move {
            let mgr = BluezManager::new();
            for mac in to_delete {
                match mgr.remove_device(&hci, mac).await {
                    Ok(()) => info!("Deleted the pairing with {mac}"),
                    Err(err) => error!("Failed to delete the pairing with {mac}: {err}"),
                }
            }
            mgr.list_paired_devices(&hci).await
        });
    }

    fn start_reboot(&mut self, kind: RebootKind) {
        let reboot = self.context.reboot.clone();
        self.reboot
            .reset(move || async move { spawn_blocking(move || reboot(kind)).await? });
    }

    fn perform(&mut self, action: AppAction) {
        info!("User action: {action:?}");
        match action {
            AppAction::StartPairing => {
                let hci = self.context.hci.clone();
                spawn(async move {
                    if let Err(err) = Self::accept_new_phones(&hci).await {
                        error!("Failed to make the BlueZ adapter discoverable and pairable: {err}");
                    }
                })
                .detach();
            }
            AppAction::AcceptPairing => {
                if let Some(request) = self.pairing_request() {
                    if let Ok(mac) = request.remote_mac.parse() {
                        let hci = self.context.hci.clone();
                        self.pairing.reset(move || async move {
                            BluezManager::new()
                                .wait_until_paired(&hci, mac, Self::PAIRING_TIMEOUT)
                                .await
                        });
                    }
                    request.accept();
                }
            }
            AppAction::RejectPairing => {
                if let Some(request) = self.pairing_request() {
                    request.reject();
                }
            }
            AppAction::Connect(mac) => self.context.phones.connect(mac),
            AppAction::Disconnect(mac) => self.context.phones.disconnect(mac),
            AppAction::Forget(mac) => {
                self.context.phones.forget(mac);
                self.to_delete.push(mac);
            }
            AppAction::OpenCarMenu => self.wants_car_menu = true,
            AppAction::Reboot => self.start_reboot(RebootKind::Orderly),
        }
    }

    fn refresh(&mut self, now: Instant) {
        if let Some(result) = self.phones.take() {
            self.is_querying_phones = false;
            match result {
                Ok(devices) => self.app.set_phones(
                    devices
                        .into_iter()
                        .filter(|device| !self.to_delete.contains(&device.mac))
                        .map(|device| Phone {
                            name: display_name(&device.name).unwrap_or_else(|| device.mac.to_string()),
                            mac: device.mac,
                        })
                        .collect(),
                ),
                Err(err) => debug!("Can't get the paired iPhones: {err}"),
            }
        }
        let is_visible = self.app.is_visible();
        let is_due = !self.to_delete.is_empty() || (is_visible && self.phones_due <= now);
        if is_due && !self.is_querying_phones {
            self.query_phones(now);
        }
        if !is_visible {
            return;
        }
        if self.footer_due <= now {
            self.footer_due = now + Self::FOOTER_REFRESH;
            self.app.set_footer(read_footer(self.context.wifi.clone()));
        }
    }

    /// Notes which fingers were down while the screen went from the iPhone to the app, or back.
    fn follow_touches(&mut self) {
        let is_visible = self.app.is_visible();
        for touch in self
            .touchscreens
            .values_mut()
            .filter_map(|screen| screen.touch.as_mut())
        {
            touch.is_lost |= touch.is_for_app != is_visible;
        }
    }

    /// To be called regularly, and before [Self::overlay].
    pub fn reconcile(&mut self, now: Instant) {
        self.follow_touches();
        if let Some(result) = self.pairing.take() {
            let is_paired = result.unwrap_or_else(|err| {
                error!("Can't tell whether the iPhone was paired: {err}");
                false
            });
            info!("Pairing is over, successful: {is_paired}");
            self.app.on_pairing_done(is_paired, now);
        }
        // Before anything else, as a request that was answered must not show up again
        for action in self.app.take_actions(now) {
            self.perform(action);
        }
        match self.reboot.take() {
            Some(Ok(())) => self.force_reboot_at = Some(now + Self::REBOOT_TIMEOUT),
            Some(Err(err)) => {
                error!("Failed to reboot: {err}");
                self.app.on_reboot_failed(now);
            }
            None => {}
        }
        if self.force_reboot_at.take_if(|at| *at <= now).is_some() {
            warn!("Still running, forcing the reboot");
            self.start_reboot(RebootKind::Forced);
        }

        self.app.set_link(self.context.phones.status(), now);
        let pairing = self.pairing_request().map(|request| PairingPrompt {
            mac: request.remote_mac.parse().ok(),
            name: request.remote_name.as_deref().and_then(display_name),
            passkey: request.passkey,
        });
        self.app.set_pairing(pairing, now);
        self.refresh(now);
    }

    pub fn open(&mut self) {
        self.app.open(Instant::now());
        // The list may be from long ago
        self.phones_due = Instant::now();
    }

    pub fn close(&mut self) {
        self.app.close();
    }

    pub fn set_night(&mut self, night: bool) {
        self.app.set_night(night);
    }

    pub fn on_shown(&mut self) {
        self.app.on_shown(Instant::now());
    }

    /// True once after the user has asked for the car's own menu.
    pub fn take_car_menu_request(&mut self) -> bool {
        std::mem::take(&mut self.wants_car_menu)
    }
}

impl OverlayPolicy for OverlayPolicyDefault {
    fn overlay(&mut self) -> Option<UiState> {
        self.app.view(Instant::now())
    }

    fn on_hid_report(&mut self, report: &CommandHidSendReport) -> bool {
        self.follow_touches();
        let is_visible = self.app.is_visible();
        let data = report.hid_report.as_ref();
        let Some(screen) = self.touchscreens.get_mut(&report.uuid) else {
            let is_pressed = self
                .buttons
                .get(&report.uuid)
                .is_some_and(|buttons| buttons.is_pressed(data));
            return is_visible && is_pressed && self.app.on_button(Instant::now());
        };

        let (width, height) = self.app.size();
        let Some(sample) = screen.layout.decode_touch(data, width, height) else {
            return is_visible;
        };
        let touch = *screen.touch.get_or_insert(Touch {
            is_for_app: is_visible,
            is_lost: false,
        });
        if !sample.down {
            screen.touch = None;
        }
        if touch.is_for_app && !touch.is_lost {
            self.app
                .on_touch(sample.down, sample.x, sample.y, Instant::now());
        }
        touch.is_for_app || touch.is_lost
    }

    fn set_peer_state(&mut self, state: OverlayPeerState) {
        self.app.set_peer_state(state);
    }
}

impl EventSleeper for OverlayPolicyDefault {
    async fn sleep(&mut self) -> Option<EventToken> {
        let mut next_change = match self.app.next_change(Instant::now()) {
            Some(at) => Deadline::SleepUntil(at),
            None => Deadline::Never,
        };
        event_select!(self.bluez, self.phones, self.pairing, self.reboot, next_change)
    }
}

fn read_footer(wifi: Option<String>) -> Footer {
    let read = |path: &str| fs::read_to_string(path).ok();
    Footer {
        wifi,
        celsius: read("/sys/class/thermal/thermal_zone0/temp").and_then(|text| parse_celsius(&text)),
        free_mb: read("/proc/meminfo").and_then(|text| parse_free_mb(&text)),
    }
}

/// The kernel reports thousandths of a degree.
fn parse_celsius(temp: &str) -> Option<i32> {
    let millis: i32 = temp.trim().parse().ok()?;
    Some((millis as f32 / 1000.0).round() as i32)
}

fn parse_free_mb(meminfo: &str) -> Option<u32> {
    let available = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let kb: u32 = available.trim().strip_suffix("kB")?.trim().parse().ok()?;
    Some(kb / 1024)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use catplay_hid::{KnobReport, TouchScreenSingleReport};

    use super::*;
    use crate::ui::{Screen, Target, targets};

    const TOUCH: &str = "touch";
    const KNOB: &str = "knob";

    fn policy(context: AppContext) -> OverlayPolicyDefault {
        let car = CarTraits {
            width: 1264,
            height: 640,
            ..Default::default()
        };
        let device = |uuid: &str, descriptor: &[u8]| HidDevice {
            uuid: uuid.into(),
            hid_descriptor: descriptor.to_vec().into(),
            ..Default::default()
        };
        let devices = [
            device(TOUCH, &TouchScreenSingleReport::descriptor(1264, 640)),
            device(KNOB, &KnobReport::descriptor()),
        ];
        let mut policy = OverlayPolicyDefault::new(context, car, &devices, true);
        policy.app.set_phones(vec![Phone {
            mac: PHONE,
            name: "Phone".into(),
        }]);
        policy
    }

    const PHONE: MacAddr6 = MacAddr6::new(2, 0, 0, 0, 0, 1);

    fn report(uuid: &str, data: &[u8]) -> CommandHidSendReport {
        CommandHidSendReport {
            uuid: uuid.into(),
            hid_report: data.to_vec().into(),
            timestamp: None,
        }
    }

    impl OverlayPolicyDefault {
        /// Returns true if the iPhone gets it.
        fn touch(&mut self, down: bool, x: u16, y: u16) -> bool {
            !self.on_hid_report(&report(TOUCH, &TouchScreenSingleReport::new(down, x, y).to_bytes()))
        }

        fn center(&self, target: Target) -> (f32, f32) {
            let state = self.app.view(Instant::now()).unwrap();
            let (_, rect) = targets(&state, 1264, 640)
                .into_iter()
                .find(|(other, _)| *other == target)
                .unwrap();
            (rect.x + rect.w / 2.0, rect.y + rect.h / 2.0)
        }

        fn screen(&self) -> Screen {
            self.app.view(Instant::now()).unwrap().screen
        }
    }

    #[test]
    fn touch_that_began_on_the_iphone_never_reaches_the_app() {
        let mut policy = policy(AppContext::default());
        policy.set_peer_state(OverlayPeerState::Connected);
        assert!(policy.touch(true, 600, 300));

        policy.open();
        let (x, y) = policy.center(Target::PairNewPhone);
        assert!(!policy.touch(true, x as u16, y as u16));
        assert!(!policy.touch(false, x as u16, y as u16));
        assert!(matches!(policy.screen(), Screen::Main(_)), "it has pressed a button");

        // The next one does
        assert!(!policy.touch(true, x as u16, y as u16));
        assert!(!policy.touch(false, x as u16, y as u16));
        assert!(matches!(policy.screen(), Screen::Pair { .. }));
    }

    #[test]
    fn touch_that_began_in_the_app_never_reaches_the_iphone() {
        let mut policy = policy(AppContext::default());
        policy.set_peer_state(OverlayPeerState::Connected);
        policy.open();
        assert!(!policy.touch(true, 600, 300));
        policy.close();
        assert!(!policy.touch(true, 610, 300));
        assert!(!policy.touch(false, 610, 300));
        assert!(policy.touch(true, 610, 300), "the next one is for the iPhone");
        assert!(policy.touch(false, 610, 300));
    }

    #[test]
    fn touch_is_for_nobody_once_the_app_was_open_meanwhile() {
        let mut policy = policy(AppContext::default());
        policy.set_peer_state(OverlayPeerState::Connected);
        assert!(policy.touch(true, 600, 300));
        policy.open();
        policy.reconcile(Instant::now());
        policy.close();
        policy.reconcile(Instant::now());
        // The iPhone was told that the finger is gone
        assert!(!policy.touch(true, 600, 300));
        assert!(!policy.touch(false, 600, 300));
        assert!(policy.touch(true, 600, 300));
    }

    #[test]
    fn only_a_button_accepts_a_pairing() {
        let mut policy = policy(AppContext::default());
        let prompt = PairingPrompt {
            mac: Some(PHONE),
            name: None,
            passkey: 1,
        };
        policy
            .app
            .set_pairing(Some(prompt), Instant::now() - Duration::from_secs(1));
        let mut knob = |button, wheel| policy.on_hid_report(&report(KNOB, &KnobReport::new(button, false, false, 0, 0, wheel).to_bytes()));
        assert!(!knob(false, 1), "turned");
        assert!(!knob(false, 0), "let go");
        assert!(knob(true, 0));
        assert!(!policy.on_hid_report(&report("unknown", &[1, 1])));
        assert_eq!(policy.app.take_actions(Instant::now()), [AppAction::AcceptPairing]);
    }

    #[tokio::test]
    async fn deleting_waits_for_the_query_that_is_running() {
        let mut policy = policy(AppContext::default());
        let now = Instant::now();
        policy.reconcile(now);
        assert!(policy.is_querying_phones);
        // Neither is it started over when it is slow, nor when something is to be deleted
        policy.phones = LazyAsync::new(|| async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            Ok(vec![PairedDevice {
                mac: PHONE,
                name: "Phone".into(),
                connected: false,
            }])
        });
        policy.perform(AppAction::Forget(PHONE));
        policy.reconcile(now + Duration::from_secs(9));
        assert_eq!(policy.to_delete, [PHONE]);

        policy.phones.sleep().await;
        policy.app.set_phones(vec![]);
        policy.close();
        policy.set_peer_state(OverlayPeerState::Connected);
        policy.reconcile(now + Duration::from_secs(9));
        assert!(policy.is_querying_phones && policy.to_delete.is_empty(), "nothing was deleted");
        policy.set_peer_state(OverlayPeerState::Unconnected);
        assert!(
            matches!(policy.screen(), Screen::WaitingForConnection { .. }),
            "it is back in the list"
        );
    }

    #[tokio::test]
    async fn reboot_is_forced_if_it_gets_stuck() {
        let kinds = Arc::new(Mutex::new(Vec::new()));
        let log = kinds.clone();
        let mut policy = policy(AppContext {
            reboot: Arc::new(move |kind| {
                log.lock().unwrap().push(kind);
                match kind {
                    RebootKind::Orderly => Ok(()),
                    RebootKind::Forced => Err(io::ErrorKind::PermissionDenied.into()),
                }
            }),
            ..Default::default()
        });
        let mut now = Instant::now();
        let mut tap = |policy: &mut OverlayPolicyDefault, target| {
            now += Duration::from_millis(500);
            let (x, y) = policy.center(target);
            policy.app.on_touch(true, x, y, now);
            policy.app.on_touch(false, x, y, now);
        };
        tap(&mut policy, Target::Reboot);
        tap(&mut policy, Target::ConfirmSheet);
        now += Duration::from_secs(4);
        policy.reconcile(now);
        policy.reboot.sleep().await;
        policy.reconcile(now);
        policy.reconcile(now + Duration::from_millis(7900));
        assert_eq!(*kinds.lock().unwrap(), [RebootKind::Orderly]);
        policy.reconcile(now + Duration::from_secs(8));
        policy.reboot.sleep().await;
        policy.reconcile(now + Duration::from_secs(8));
        assert_eq!(*kinds.lock().unwrap(), [RebootKind::Orderly, RebootKind::Forced]);
        assert!(matches!(policy.screen(), Screen::Main(_)), "no way out");
    }

    #[test]
    fn footer_values_are_parsed_or_left_out() {
        assert_eq!(parse_celsius("52876\n"), Some(53));
        assert_eq!(parse_celsius("-1500"), Some(-2));
        assert_eq!(parse_celsius(""), None);

        let meminfo = "MemTotal:         124512 kB\nMemFree:           31000 kB\nMemAvailable:      90112 kB\n";
        assert_eq!(parse_free_mb(meminfo), Some(88));
        assert_eq!(parse_free_mb("MemTotal: 1 kB\n"), None);
    }
}
