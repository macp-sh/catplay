use std::time::{Duration, Instant};

use catplay_carplay_rx_gadget::{PhonePeer, PhoneStatus};
use macaddr::MacAddr6;

use super::{AppAction, CarTraits, OverlayPeerState, PairingPrompt, Phone, PhoneApp};
use crate::ui::{ConnectPhase, MainView, PhoneRowStatus, Screen, Target, targets};

fn mac(last: u8) -> MacAddr6 {
    MacAddr6::new(2, 0, 0, 0, 0, last)
}

fn peer(last: u8) -> PhonePeer {
    PhonePeer {
        bt_mac: Some(mac(last)),
        wifi_mac: None,
        name: format!("Session {last}"),
    }
}

/// The app in a car, with a finger and a clock
struct User {
    app: PhoneApp,
    now: Instant,
}

impl User {
    fn new(phones: u8) -> Self {
        Self::in_car(phones, true)
    }

    fn in_car(phones: u8, right_hand_drive: bool) -> Self {
        let now = Instant::now();
        let car = CarTraits {
            width: 1264,
            height: 640,
            right_hand_drive,
            menu: "Car Menu".into(),
        };
        let mut app = PhoneApp::new(car, "CatDongle".into(), true, now);
        app.set_phones(
            (1..=phones)
                .map(|i| Phone {
                    mac: mac(i),
                    name: format!("Phone {i}"),
                })
                .collect(),
        );
        Self { app, now }
    }

    /// The first of the iPhones is connected and shows CarPlay.
    fn driving(phones: u8) -> Self {
        let mut user = Self::new(phones);
        user.connect(1);
        assert_eq!(user.app.view(user.now), None);
        user
    }

    fn connect(&mut self, last: u8) {
        self.link(Some(last), None, false);
        self.app
            .set_peer_state(OverlayPeerState::ConnectedWithoutScreen);
        self.app.set_peer_state(OverlayPeerState::Connected);
    }

    fn link(&mut self, connected: Option<u8>, target: Option<u8>, target_answered: bool) {
        let link = PhoneStatus {
            connected: connected.map(peer),
            target: target.map(mac),
            target_answered,
        };
        self.app.set_link(link, self.now);
    }

    fn leave(&mut self) {
        self.link(None, None, false);
        self.app.set_peer_state(OverlayPeerState::Unconnected);
    }

    fn wait(&mut self, ms: u64) {
        self.now += Duration::from_millis(ms);
    }

    fn screen(&self) -> Screen {
        self.app.view(self.now).expect("CarPlay is shown").screen
    }

    fn main(&self) -> MainView {
        match self.screen() {
            Screen::Main(main) => main,
            other => panic!("not on the main screen: {other:?}"),
        }
    }

    fn center(&self, target: Target) -> (f32, f32) {
        let state = self.app.view(self.now).expect("CarPlay is shown");
        let (_, rect) = targets(&state, 1264, 640)
            .into_iter()
            .find(|(other, _)| *other == target)
            .unwrap_or_else(|| panic!("no {target:?} in {state:?}"));
        (rect.x + rect.w / 2.0, rect.y + rect.h / 2.0)
    }

    fn press(&mut self, target: Target) {
        let (x, y) = self.center(target);
        self.app.on_touch(true, x, y, self.now);
    }

    /// Screens may report anything once the finger is gone.
    fn release(&mut self) {
        self.app.on_touch(false, 0.0, 0.0, self.now);
    }

    fn tap(&mut self, target: Target) -> Vec<AppAction> {
        self.press(target);
        self.wait(50);
        self.release();
        self.actions()
    }

    fn actions(&mut self) -> Vec<AppAction> {
        self.app.take_actions(self.now)
    }

    fn ask_to_pair(&mut self, last: u8) {
        let prompt = PairingPrompt {
            mac: Some(mac(last)),
            name: Some("Guest iPhone".into()),
            passkey: 482917,
        };
        self.app.set_pairing(Some(prompt), self.now);
    }
}

#[test]
fn starts_waiting_and_offers_the_paired_iphones_once_known() {
    let now = Instant::now();
    let mut app = PhoneApp::new(CarTraits::default(), "CatDongle".into(), false, now);
    let state = app.view(now).unwrap();
    assert_eq!(state.screen, Screen::WaitingForConnection { bt_name: None });
    assert!(state.night, "the cached picture is a dark one");

    app.set_phones(vec![]);
    let bt_name = Some("CatDongle".to_string());
    assert_eq!(app.view(now).unwrap().screen, Screen::WaitingForConnection { bt_name });

    let user = User::new(2);
    assert_eq!(user.main().phones.len(), 2);
    assert_eq!(user.main().connected, None);
}

#[test]
fn waiting_screen_leads_to_the_app_even_without_paired_iphones() {
    let mut user = User::new(0);
    user.tap(Target::Welcome);
    assert!(user.main().phones.is_empty());
    user.center(Target::CarMenu);
}

#[test]
fn icon_opens_the_app_and_back_button_returns_to_carplay() {
    let mut user = User::driving(3);
    user.app.open(user.now);
    let main = user.main();
    assert_eq!(main.connected.as_deref(), Some("Phone 1"));
    assert_eq!(
        main.phones
            .iter()
            .map(|phone| phone.status)
            .collect::<Vec<_>>(),
        [PhoneRowStatus::Connected, PhoneRowStatus::Paired, PhoneRowStatus::Paired]
    );

    assert_eq!(user.tap(Target::CarPlay), []);
    assert_eq!(user.app.view(user.now), None);

    user.app.open(user.now);
    assert_eq!(user.tap(Target::Phone(mac(1))), [], "the connected one");
    assert_eq!(user.app.view(user.now), None);
}

#[test]
fn car_menu_is_opened_by_the_car_and_leaves_the_app() {
    let mut user = User::driving(1);
    user.app.open(user.now);
    assert_eq!(user.tap(Target::CarMenu), [AppAction::OpenCarMenu]);
    assert_eq!(user.app.view(user.now), None);
}

#[test]
fn app_stays_open_while_the_iphone_restarts_its_video() {
    let mut user = User::driving(1);
    user.app.open(user.now);
    user.app
        .set_peer_state(OverlayPeerState::ConnectedWithoutScreen);
    user.app.set_peer_state(OverlayPeerState::Connected);
    user.main();
}

#[test]
fn tap_counts_when_it_ends_where_it_began() {
    let mut user = User::new(2);
    user.press(Target::Phone(mac(2)));
    assert_eq!(user.app.view(user.now).unwrap().pressed, Some(Target::Phone(mac(2))));

    // Slides over to another button
    let (x, y) = user.center(Target::PairNewPhone);
    user.app.on_touch(true, x, y, user.now);
    assert_eq!(user.actions(), []);
    user.release();
    assert_eq!(user.actions(), []);
    assert_eq!(user.app.view(user.now).unwrap().pressed, None);

    // Slides away and comes back
    user.press(Target::Phone(mac(2)));
    user.app.on_touch(true, 640.0, 5.0, user.now);
    user.press(Target::Phone(mac(2)));
    user.release();
    assert_eq!(user.actions(), [AppAction::Connect(mac(2))]);

    // Sliding onto a button is not pressing it
    let mut user = User::new(2);
    user.app.on_touch(true, 640.0, 5.0, user.now);
    user.press(Target::Phone(mac(2)));
    user.release();
    assert_eq!(user.actions(), []);
    user.release();
}

#[test]
fn switching_shows_its_progress_and_ends_in_carplay() {
    let mut user = User::driving(3);
    user.app.open(user.now);
    assert_eq!(user.tap(Target::Phone(mac(2))), [AppAction::Connect(mac(2))]);
    let phase = |user: &User| match user.screen() {
        Screen::Connecting {
            device,
            phase,
            user_initiated: true,
        } => {
            assert_eq!(device, "Phone 2");
            phase
        }
        other => panic!("{other:?}"),
    };

    // The first one is still there for a moment
    user.link(Some(1), Some(2), false);
    assert_eq!(phase(&user), ConnectPhase::Bluetooth);
    user.app.set_peer_state(OverlayPeerState::Unconnected);
    user.link(None, Some(2), false);
    assert_eq!(phase(&user), ConnectPhase::Bluetooth);
    user.link(None, Some(2), true);
    assert_eq!(phase(&user), ConnectPhase::Wifi);
    user.link(Some(2), None, false);
    user.app
        .set_peer_state(OverlayPeerState::ConnectedWithoutScreen);
    assert_eq!(phase(&user), ConnectPhase::CarPlay);
    user.app.set_peer_state(OverlayPeerState::Connected);
    assert_eq!(user.app.view(user.now), None);

    user.app.open(user.now);
    assert_eq!(user.main().connected.as_deref(), Some("Phone 2"));
}

#[test]
fn switching_can_be_cancelled() {
    let mut user = User::new(2);
    user.tap(Target::Phone(mac(2)));
    assert_eq!(user.tap(Target::CancelConnecting), [AppAction::Disconnect(Some(mac(2)))]);
    assert_eq!(user.main().phones.len(), 2);
}

#[test]
fn iphone_that_connects_by_itself_is_announced() {
    let mut user = User::new(1);
    user.link(Some(1), None, false);
    user.app
        .set_peer_state(OverlayPeerState::ConnectedWithoutScreen);
    let expected = Screen::Connecting {
        device: "Phone 1".into(),
        phase: ConnectPhase::CarPlay,
        user_initiated: false,
    };
    assert_eq!(user.screen(), expected);
    assert!(!user.app.is_visible(), "touches are for the iPhone");
    user.app.set_peer_state(OverlayPeerState::Connected);
    assert_eq!(user.app.view(user.now), None);

    // Its video may pause later on, such as while the car shows its own menu
    user.app
        .set_peer_state(OverlayPeerState::ConnectedWithoutScreen);
    assert_eq!(user.app.view(user.now), None);
}

#[test]
fn disconnecting_stays_in_the_app() {
    let mut user = User::driving(2);
    user.app.open(user.now);
    assert_eq!(user.tap(Target::Disconnect), [AppAction::Disconnect(Some(mac(1)))]);

    // At once, and also when the session is over
    for _ in 0..2 {
        let main = user.main();
        assert_eq!(main.connected, None);
        assert_eq!(main.phones[0].status, PhoneRowStatus::Disconnected);
        assert_eq!(main.phones[1].status, PhoneRowStatus::Paired);
        user.leave();
    }
    assert_eq!(user.tap(Target::Phone(mac(1))), [AppAction::Connect(mac(1))]);
    user.connect(1);
    user.app.open(user.now);
    assert_eq!(user.main().phones[0].status, PhoneRowStatus::Connected);
}

#[test]
fn deleting_asks_first_and_ignores_a_bump() {
    let mut user = User::driving(2);
    user.app.open(user.now);
    assert_eq!(user.tap(Target::DeletePhone(mac(1))), []);
    let is_sheet = |user: &User| matches!(user.screen(), Screen::ConfirmDelete { is_connected: true, device, .. } if device == "Phone 1");
    assert!(is_sheet(&user));

    // Within 400 ms neither a tap nor one that ends later counts
    user.wait(300);
    assert_eq!(user.tap(Target::ConfirmSheet), []);
    user.press(Target::ConfirmSheet);
    user.wait(100);
    user.release();
    assert_eq!(user.actions(), []);
    assert!(is_sheet(&user));

    assert_eq!(user.tap(Target::CancelSheet), []);
    assert_eq!(user.main().phones.len(), 2);

    user.tap(Target::DeletePhone(mac(1)));
    user.wait(400);
    assert_eq!(user.tap(Target::ConfirmSheet), [AppAction::Forget(mac(1))]);
    let main = user.main();
    assert_eq!(main.connected, None);
    assert_eq!(
        main.phones
            .iter()
            .map(|phone| phone.mac)
            .collect::<Vec<_>>(),
        [mac(2)]
    );
}

#[test]
fn deleting_the_last_iphone_leaves_an_empty_list() {
    let mut user = User::new(1);
    user.tap(Target::DeletePhone(mac(1)));
    user.wait(400);
    user.tap(Target::ConfirmSheet);
    assert!(user.main().phones.is_empty());
}

#[test]
fn reboot_waits_for_its_picture() {
    let mut user = User::driving(1);
    user.app.open(user.now);
    user.tap(Target::Reboot);
    assert!(matches!(user.screen(), Screen::ConfirmReboot { .. }));
    assert_eq!(user.tap(Target::ConfirmSheet), [], "too early");
    user.wait(400);
    assert_eq!(user.tap(Target::ConfirmSheet), []);
    assert_eq!(user.screen(), Screen::Rebooting);

    user.wait(100);
    user.app.on_shown(user.now);
    user.wait(649);
    // Shown again, such as when the spinner turns
    user.app.on_shown(user.now);
    assert_eq!(user.actions(), []);
    user.leave();
    assert_eq!(user.screen(), Screen::Rebooting);
    user.wait(1);
    assert_eq!(user.actions(), [AppAction::Reboot]);
    user.wait(5000);
    assert_eq!(user.actions(), [], "only once");

    user.app.on_reboot_failed(user.now);
    user.main();
}

#[test]
fn reboot_does_not_depend_on_the_car() {
    let mut user = User::new(1);
    user.tap(Target::Reboot);
    user.wait(400);
    user.tap(Target::ConfirmSheet);
    user.wait(2900);
    assert_eq!(user.actions(), []);
    assert!(user.app.next_change(user.now).unwrap() <= user.now + Duration::from_millis(250));
    user.wait(100);
    assert_eq!(user.actions(), [AppAction::Reboot]);
}

#[test]
fn pairing_accepts_with_a_tap_or_a_button_of_the_car() {
    for with_button in [false, true] {
        let mut user = User::new(1);
        assert_eq!(user.tap(Target::PairNewPhone), [AppAction::StartPairing]);
        let bt_name = "CatDongle".to_string();
        assert_eq!(user.screen(), Screen::Pair { bt_name });
        assert!(!user.app.on_button(user.now), "nothing to accept");

        user.ask_to_pair(9);
        let prompt = Screen::Pin {
            device: "Guest iPhone".into(),
            passkey: 482917,
        };
        assert_eq!(user.screen(), prompt);
        assert!(user.app.on_button(user.now));
        assert_eq!(user.actions(), [], "too early to be meant for the prompt");
        user.wait(400);

        let actions = match with_button {
            true => {
                assert!(user.app.on_button(user.now));
                user.actions()
            }
            false => user.tap(Target::AcceptPin),
        };
        assert_eq!(actions, [AppAction::AcceptPairing]);
        assert_eq!(phase(&user), ConnectPhase::Pairing);

        // Only now is it worth ending the session of another one
        user.app.on_pairing_done(true, user.now);
        assert_eq!(user.actions(), [AppAction::Connect(mac(9))]);
        user.link(None, Some(9), false);
        assert_eq!(phase(&user), ConnectPhase::Bluetooth);
        user.connect(9);
        assert_eq!(user.app.view(user.now), None);
    }
}

fn phase(user: &User) -> ConnectPhase {
    match user.screen() {
        Screen::Connecting { phase, .. } => phase,
        other => panic!("{other:?}"),
    }
}

#[test]
fn failed_pairing_leaves_the_connected_iphone_alone() {
    // Refused on the iPhone, or no longer wanted here
    for is_refused in [true, false] {
        let mut user = User::driving(1);
        user.app.open(user.now);
        user.tap(Target::PairNewPhone);
        user.ask_to_pair(9);
        user.wait(400);
        assert_eq!(user.tap(Target::AcceptPin), [AppAction::AcceptPairing]);
        user.link(Some(1), None, false);
        assert_eq!(phase(&user), ConnectPhase::Pairing);

        match is_refused {
            true => user.app.on_pairing_done(false, user.now),
            false => {
                assert_eq!(user.tap(Target::CancelConnecting), []);
                user.app.on_pairing_done(true, user.now);
            }
        }
        assert_eq!(user.actions(), []);
        assert_eq!(user.main().connected.as_deref(), Some("Phone 1"));
    }
}

#[test]
fn iphone_that_does_not_come_is_given_up_on() {
    let mut user = User::new(2);
    user.tap(Target::Phone(mac(2)));
    user.link(None, Some(2), false);
    assert_eq!(phase(&user), ConnectPhase::Bluetooth);
    user.link(None, None, false);
    user.main();
}

#[test]
fn pairing_can_be_rejected_or_left() {
    let mut user = User::new(1);
    user.tap(Target::PairNewPhone);
    user.ask_to_pair(9);
    user.wait(400);
    assert_eq!(user.tap(Target::RejectPin), [AppAction::RejectPairing]);
    user.main();

    user.tap(Target::PairNewPhone);
    // The iPhone gives up
    user.ask_to_pair(9);
    user.app.set_pairing(None, user.now);
    assert!(matches!(user.screen(), Screen::Pair { .. }));
    user.wait(400);
    user.tap(Target::Back);
    user.main();
}

#[test]
fn pairing_prompt_does_not_interrupt_carplay_but_stays_once_shown() {
    let mut user = User::driving(1);
    user.ask_to_pair(9);
    assert_eq!(user.app.view(user.now), None);
    assert!(!user.app.on_button(user.now), "the button is for the iPhone");
    user.app.open(user.now);
    assert!(matches!(user.screen(), Screen::Pin { .. }));

    let mut user = User::new(1);
    user.ask_to_pair(9);
    user.connect(1);
    assert!(matches!(user.screen(), Screen::Pin { .. }));
}

#[test]
fn more_than_three_iphones_are_paged() {
    let mut user = User::new(7);
    let shown = |user: &User| -> Vec<_> {
        user.main()
            .phones
            .iter()
            .map(|phone| phone.name.clone())
            .collect()
    };
    assert_eq!((user.main().page, user.main().pages), (0, 3));
    assert_eq!(shown(&user), ["Phone 1", "Phone 2", "Phone 3"]);
    user.tap(Target::NextPage);
    user.tap(Target::NextPage);
    assert_eq!(shown(&user), ["Phone 7"]);

    // The page goes away with its last iPhone
    user.tap(Target::DeletePhone(mac(7)));
    user.wait(400);
    user.tap(Target::ConfirmSheet);
    assert_eq!(shown(&user), ["Phone 4", "Phone 5", "Phone 6"]);
    user.tap(Target::PreviousPage);
    assert_eq!(shown(&user), ["Phone 1", "Phone 2", "Phone 3"]);
}

#[test]
fn works_on_either_side_and_follows_the_light() {
    for right_hand_drive in [true, false] {
        let mut user = User::in_car(2, right_hand_drive);
        assert_eq!(user.app.view(user.now).unwrap().right_hand_drive, right_hand_drive);
        assert_eq!(user.tap(Target::Phone(mac(2))), [AppAction::Connect(mac(2))]);
        user.tap(Target::CancelConnecting);
        for night in [false, true] {
            user.app.set_night(night);
            assert_eq!(user.app.view(user.now).unwrap().night, night);
        }
    }
}

#[test]
fn spinner_turns_four_times_a_second_and_only_where_there_is_one() {
    let mut user = User::new(1);
    assert_eq!(user.app.next_change(user.now), None);
    user.tap(Target::PairNewPhone);
    let start = user.now;
    let ticks: Vec<_> = (0..10)
        .map(|_| {
            let tick = user.app.view(user.now).unwrap().tick;
            user.now = user.app.next_change(user.now).unwrap();
            tick
        })
        .collect();
    assert_eq!(ticks, [0, 1, 2, 3, 4, 5, 6, 7, 0, 1]);
    assert_eq!(user.now - start, Duration::from_millis(2500));
}

#[test]
fn first_tap_works_after_closing_under_a_finger() {
    let mut user = User::new(2);
    user.tap(Target::Phone(mac(2)));
    user.press(Target::CancelConnecting);
    // Closes the app, which doesn't hear of the finger any more
    user.connect(2);
    assert_eq!(user.app.view(user.now), None);
    user.wait(60_000);
    user.app.open(user.now);
    user.tap(Target::CarPlay);
    assert_eq!(user.app.view(user.now), None);
}
