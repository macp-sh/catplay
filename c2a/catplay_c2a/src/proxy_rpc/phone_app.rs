//! CatPlay's own app: what it shows and what the user's taps mean. Everything it wants done is left to its owner.

use std::time::{Duration, Instant};

use catplay_carplay_rx_gadget::{PhonePeer, PhoneStatus};
use macaddr::MacAddr6;

use crate::{
    proxy_rpc::OverlayPeerState,
    ui::{ConnectPhase, Footer, MainView, PhoneRow, PhoneRowStatus, Screen, Target, UiState, target_at},
};

/// The car: what doesn't change during its session
#[derive(Debug, Clone, Default)]
pub struct CarTraits {
    pub width: u32,
    pub height: u32,
    pub right_hand_drive: bool,
    /// Name of the car's own menu
    pub menu: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Phone {
    pub mac: MacAddr6,
    pub name: String,
}

/// An iPhone that asks to be paired
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingPrompt {
    pub mac: Option<MacAddr6>,
    pub name: Option<String>,
    pub passkey: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppAction {
    /// Make sure that iPhones can find and pair with us.
    StartPairing,
    /// Followed by [PhoneApp::on_pairing_done].
    AcceptPairing,
    RejectPairing,
    Connect(MacAddr6),
    /// Ends the session, and stops waiting for this iPhone.
    Disconnect(Option<MacAddr6>),
    /// Deletes the pairing.
    Forget(MacAddr6),
    OpenCarMenu,
    Reboot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Page {
    Main,
    Pair,
    /// Accepted, but it only counts once the iPhone has accepted as well.
    Pairing(Phone),
    Connecting(Phone),
    ConfirmDelete(Phone),
    ConfirmReboot,
    Rebooting,
}

pub struct PhoneApp {
    car: CarTraits,
    bt_name: String,

    peer: OverlayPeerState,
    /// The iPhone's session hasn't shown anything yet.
    is_new_session: bool,
    link: PhoneStatus,
    /// `None` until BlueZ has told
    phones: Option<Vec<Phone>>,
    pairing: Option<PairingPrompt>,
    night: bool,
    footer: Footer,

    /// The user wants to see the app even though an iPhone is connected.
    is_open: bool,
    page: Page,
    page_since: Instant,
    list_page: usize,
    /// Disconnected by the user
    disconnected: Option<MacAddr6>,

    /// Where the finger was last, while it is down
    finger: Option<(f32, f32)>,
    pressed: Option<Target>,
    ignore_taps_until: Option<Instant>,
    reboot_at: Option<Instant>,

    actions: Vec<AppAction>,
}

impl PhoneApp {
    /// A bump in the road must not confirm what was only just asked.
    const TAP_LOCK: Duration = Duration::from_millis(400);
    pub const SPINNER_STEP: Duration = Duration::from_millis(250);
    /// Time for the car to show the last picture
    const REBOOT_DELAY: Duration = Duration::from_millis(650);
    /// When to reboot if the car doesn't take the last picture
    const REBOOT_DEADLINE: Duration = Duration::from_secs(3);

    pub fn new(car: CarTraits, bt_name: String, night: bool, now: Instant) -> Self {
        Self {
            car,
            bt_name,
            peer: OverlayPeerState::Unconnected,
            is_new_session: true,
            link: Default::default(),
            phones: None,
            pairing: None,
            night,
            footer: Default::default(),
            is_open: false,
            page: Page::Main,
            page_since: now,
            list_page: 0,
            disconnected: None,
            finger: None,
            pressed: None,
            ignore_taps_until: None,
            reboot_at: None,
            actions: Vec::new(),
        }
    }

    /// Size of the display
    pub fn size(&self) -> (u32, u32) {
        (self.car.width, self.car.height)
    }

    // What happens around the app

    pub fn set_night(&mut self, night: bool) {
        self.night = night;
    }

    pub fn set_footer(&mut self, footer: Footer) {
        self.footer = footer;
    }

    pub fn set_phones(&mut self, phones: Vec<Phone>) {
        self.phones = Some(phones);
        self.list_page = self.list_page.min(self.page_count() - 1);
    }

    pub fn set_link(&mut self, link: PhoneStatus, now: Instant) {
        self.link = link;
        if let Page::Connecting(phone) = &self.page {
            let is_connected = self.link.connected.as_ref().and_then(|peer| peer.bt_mac) == Some(phone.mac);
            if !is_connected && self.link.target != Some(phone.mac) {
                // Nobody waits for it any more, as it hasn't come
                self.show(Page::Main, now);
            }
        }
    }

    /// The iPhone whose request was accepted has been paired, or not.
    pub fn on_pairing_done(&mut self, is_paired: bool, now: Instant) {
        // The user may have moved on meanwhile
        if let Page::Pairing(phone) = self.page.clone() {
            match is_paired {
                true => self.connect(phone, now),
                false => self.show(Page::Main, now),
            }
        }
    }

    pub fn set_pairing(&mut self, pairing: Option<PairingPrompt>, now: Instant) {
        if self.pairing == pairing {
            return;
        }
        let is_new = pairing.is_some();
        self.pairing = pairing;
        if is_new && self.is_visible() {
            // The prompt stays, even if an iPhone connects meanwhile
            self.is_open = true;
            self.release_finger();
            self.ignore_taps_until = Some(now + Self::TAP_LOCK);
        }
    }

    pub fn set_peer_state(&mut self, state: OverlayPeerState) {
        if state == OverlayPeerState::Unconnected {
            self.is_new_session = true;
        }
        if state == OverlayPeerState::Connected && std::mem::take(&mut self.is_new_session) {
            let is_waiting = matches!(self.page, Page::Main | Page::Connecting(_)) && self.pairing.is_none();
            if is_waiting {
                self.close();
            }
        }
        self.peer = state;
    }

    /// The user has tapped CatPlay on the iPhone's home screen.
    pub fn open(&mut self, now: Instant) {
        self.is_open = true;
        self.finger = None;
        self.show(Page::Main, now);
    }

    /// Goes back to CarPlay. Without an iPhone there is none, so the app stays.
    pub fn close(&mut self) {
        if self.page == Page::Rebooting {
            return;
        }
        self.is_open = false;
        self.page = Page::Main;
        self.list_page = 0;
        self.finger = None;
        self.release_finger();
    }

    /// The car has got the picture that [Self::view] asked for last.
    pub fn on_shown(&mut self, now: Instant) {
        if self.page == Page::Rebooting
            && let Some(at) = self.reboot_at.as_mut()
        {
            *at = (*at).min(now + Self::REBOOT_DELAY);
        }
    }

    pub fn on_reboot_failed(&mut self, now: Instant) {
        self.show(Page::Main, now);
    }

    pub fn take_actions(&mut self, now: Instant) -> Vec<AppAction> {
        if self.reboot_at.take_if(|at| *at <= now).is_some() {
            self.actions.push(AppAction::Reboot);
        }
        std::mem::take(&mut self.actions)
    }

    /// When to call [Self::view] and [Self::take_actions] again if nothing else happens
    pub fn next_change(&self, now: Instant) -> Option<Instant> {
        let turn = self
            .view(now)
            .is_some_and(|state| state.has_spinner())
            .then(|| {
                let steps = self.spinner_steps(now) + 1;
                self.page_since + Self::SPINNER_STEP * steps
            });
        turn.into_iter().chain(self.reboot_at).min()
    }

    fn spinner_steps(&self, now: Instant) -> u32 {
        (now.saturating_duration_since(self.page_since).as_millis() / Self::SPINNER_STEP.as_millis()) as u32
    }

    // What is shown

    pub fn is_visible(&self) -> bool {
        self.is_open || self.peer == OverlayPeerState::Unconnected || self.page == Page::Rebooting
    }

    /// Returns `None` while the iPhone has the screen.
    pub fn view(&self, now: Instant) -> Option<UiState> {
        let screen = if self.page == Page::Rebooting {
            Screen::Rebooting
        } else if !self.is_visible() {
            let is_starting = self.is_new_session && self.peer == OverlayPeerState::ConnectedWithoutScreen;
            if !is_starting {
                return None;
            }
            Screen::Connecting {
                device: self.connected_name(),
                phase: ConnectPhase::CarPlay,
                user_initiated: false,
            }
        } else if let Some(prompt) = &self.pairing {
            Screen::Pin {
                device: prompt.name.clone().unwrap_or_else(|| "iPhone".into()),
                passkey: prompt.passkey,
            }
        } else {
            self.page()
        };

        let is_welcome = matches!(screen, Screen::WaitingForConnection { .. });
        let mut state = UiState {
            // Looks the same at any time of day, so that the first picture can come from the cache
            night: self.night || is_welcome,
            right_hand_drive: self.car.right_hand_drive,
            pressed: self.pressed,
            tick: 0,
            screen,
        };
        if state.has_spinner() {
            state.tick = (self.spinner_steps(now) % 8) as u8;
        }
        Some(state)
    }

    fn page(&self) -> Screen {
        match &self.page {
            Page::Main if !self.is_open && self.phones.as_ref().is_none_or(Vec::is_empty) => Screen::WaitingForConnection {
                bt_name: self.phones.is_some().then(|| self.bt_name.clone()),
            },
            Page::Main => Screen::Main(self.main()),
            Page::Pair => Screen::Pair {
                bt_name: self.bt_name.clone(),
            },
            Page::Pairing(phone) => Screen::Connecting {
                device: phone.name.clone(),
                phase: ConnectPhase::Pairing,
                user_initiated: true,
            },
            Page::Connecting(phone) => Screen::Connecting {
                device: phone.name.clone(),
                phase: match &self.link {
                    link if self.connected_mac() == Some(phone.mac) && link.target.is_none() => ConnectPhase::CarPlay,
                    link if link.target_answered => ConnectPhase::Wifi,
                    _ => ConnectPhase::Bluetooth,
                },
                user_initiated: true,
            },
            Page::ConfirmDelete(phone) => Screen::ConfirmDelete {
                behind: self.main(),
                device: phone.name.clone(),
                is_connected: self.connected_mac() == Some(phone.mac),
            },
            Page::ConfirmReboot => Screen::ConfirmReboot { behind: self.main() },
            Page::Rebooting => Screen::Rebooting,
        }
    }

    fn main(&self) -> MainView {
        let connected = self.connected_mac();
        let phones = self
            .all_phones()
            .into_iter()
            .skip(self.list_page * MainView::ROWS)
            .take(MainView::ROWS)
            .map(|phone| PhoneRow {
                status: match phone.mac {
                    mac if connected == Some(mac) => PhoneRowStatus::Connected,
                    mac if self.disconnected == Some(mac) => PhoneRowStatus::Disconnected,
                    _ => PhoneRowStatus::Paired,
                },
                mac: phone.mac,
                name: phone.name,
            })
            .collect();
        MainView {
            car_menu: self.car.menu.clone(),
            connected: self.has_car_play().then(|| self.connected_name()),
            phones,
            page: self.list_page,
            pages: self.page_count(),
            footer: self.footer.clone(),
        }
    }

    /// The paired ones, and the connected one in case BlueZ hasn't told about it yet
    fn all_phones(&self) -> Vec<Phone> {
        let mut phones = self.phones.clone().unwrap_or_default();
        if self.phones.is_none()
            && let Some(mac) = self.connected_mac()
        {
            phones.push(Phone {
                mac,
                name: self.connected_name(),
            });
        }
        phones
    }

    fn page_count(&self) -> usize {
        self.all_phones().len().div_ceil(MainView::ROWS).max(1)
    }

    fn connected(&self) -> Option<&PhonePeer> {
        self.link.connected.as_ref().filter(|_| self.has_car_play())
    }

    /// False right after the user has ended the session, even though it takes a moment to be over.
    fn has_car_play(&self) -> bool {
        let peer = self.link.connected.as_ref().and_then(|peer| peer.bt_mac);
        self.peer != OverlayPeerState::Unconnected && !(peer.is_some() && peer == self.disconnected)
    }

    fn connected_mac(&self) -> Option<MacAddr6> {
        self.connected()?.bt_mac
    }

    fn connected_name(&self) -> String {
        let paired = self
            .connected_mac()
            .and_then(|mac| self.phones.iter().flatten().find(|phone| phone.mac == mac));
        match (paired, self.connected()) {
            (Some(phone), _) => phone.name.clone(),
            (None, Some(peer)) if !peer.name.is_empty() => peer.name.clone(),
            _ => "iPhone".into(),
        }
    }

    // What the user does

    pub fn on_touch(&mut self, down: bool, x: f32, y: f32, now: Instant) {
        if down {
            let is_first = self.finger.replace((x, y)).is_none();
            if is_first && !self.ignores_taps(now) {
                self.pressed = self.target_at(x, y, now);
            }
            return;
        }

        // Where the finger was last, as some screens report nonsense once it is gone
        let Some((x, y)) = self.finger.take() else {
            return;
        };
        if let Some(pressed) = self.pressed.take()
            && !self.ignores_taps(now)
            && self.target_at(x, y, now) == Some(pressed)
        {
            self.activate(pressed, now);
        }
    }

    /// A button or knob of the car was pressed. Returns false if that is not for the app.
    pub fn on_button(&mut self, now: Instant) -> bool {
        if self.pairing.is_none() || !self.is_visible() || self.page == Page::Rebooting {
            return false;
        }
        if !self.ignores_taps(now) {
            self.accept_pairing(now);
        }
        true
    }

    fn target_at(&self, x: f32, y: f32, now: Instant) -> Option<Target> {
        target_at(&self.view(now)?, self.car.width, self.car.height, x, y)
    }

    fn ignores_taps(&self, now: Instant) -> bool {
        self.ignore_taps_until.is_some_and(|until| now < until)
    }

    fn release_finger(&mut self) {
        self.pressed = None;
    }

    fn show(&mut self, page: Page, now: Instant) {
        if matches!(page, Page::ConfirmDelete(_) | Page::ConfirmReboot) {
            self.ignore_taps_until = Some(now + Self::TAP_LOCK);
        }
        self.page = page;
        self.page_since = now;
        self.release_finger();
    }

    fn accept_pairing(&mut self, now: Instant) {
        let Some(prompt) = self.pairing.take() else { return };
        self.actions.push(AppAction::AcceptPairing);
        let name = prompt.name.unwrap_or_else(|| "iPhone".into());
        let page = prompt
            .mac
            .map_or(Page::Main, |mac| Page::Pairing(Phone { mac, name }));
        self.show(page, now);
    }

    fn connect(&mut self, phone: Phone, now: Instant) {
        self.disconnected = None;
        self.actions.push(AppAction::Connect(phone.mac));
        self.show(Page::Connecting(phone), now);
    }

    fn find_phone(&self, mac: MacAddr6) -> Option<Phone> {
        self.all_phones().into_iter().find(|phone| phone.mac == mac)
    }

    fn activate(&mut self, target: Target, now: Instant) {
        // Stays until the user leaves it, or an iPhone shows up
        self.is_open = true;
        match target {
            Target::CarPlay => self.close(),
            Target::CarMenu => {
                self.actions.push(AppAction::OpenCarMenu);
                self.close();
            }
            Target::PairNewPhone => {
                self.actions.push(AppAction::StartPairing);
                self.show(Page::Pair, now);
            }
            Target::Disconnect => {
                self.disconnected = self.connected_mac();
                self.actions.push(AppAction::Disconnect(self.disconnected));
            }
            Target::Reboot => self.show(Page::ConfirmReboot, now),
            Target::Phone(mac) if self.connected_mac() == Some(mac) => self.close(),
            Target::Phone(mac) => {
                if let Some(phone) = self.find_phone(mac) {
                    self.connect(phone, now);
                }
            }
            Target::DeletePhone(mac) => {
                if let Some(phone) = self.find_phone(mac) {
                    self.show(Page::ConfirmDelete(phone), now);
                }
            }
            Target::PreviousPage => self.list_page = self.list_page.saturating_sub(1),
            Target::NextPage => self.list_page = (self.list_page + 1).min(self.page_count() - 1),
            Target::Back | Target::CancelSheet | Target::Welcome => self.show(Page::Main, now),
            Target::AcceptPin => self.accept_pairing(now),
            Target::RejectPin => {
                self.pairing = None;
                self.actions.push(AppAction::RejectPairing);
                self.show(Page::Main, now);
            }
            Target::CancelConnecting => {
                // While it is only being paired, the iPhone that is connected stays
                if let Page::Connecting(phone) = &self.page {
                    self.actions.push(AppAction::Disconnect(Some(phone.mac)));
                    self.disconnected = self.connected_mac();
                }
                self.show(Page::Main, now);
            }
            Target::ConfirmSheet => match self.page.clone() {
                Page::ConfirmDelete(phone) => {
                    if self.connected_mac() == Some(phone.mac) {
                        self.disconnected = Some(phone.mac);
                    }
                    self.actions.push(AppAction::Forget(phone.mac));
                    let mut phones = self.all_phones();
                    phones.retain(|other| other.mac != phone.mac);
                    self.set_phones(phones);
                    self.show(Page::Main, now);
                }
                Page::ConfirmReboot => {
                    self.reboot_at = Some(now + Self::REBOOT_DEADLINE);
                    self.show(Page::Rebooting, now);
                }
                _ => {}
            },
        }
    }
}
