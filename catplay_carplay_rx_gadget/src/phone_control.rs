//! Lets the user decide which iPhone is connected.

use std::{
    collections::{HashSet, VecDeque},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use catplay_util::notify::Notify;
use log::{info, warn};
use macaddr::MacAddr6;

/// Shared between the user interface, the server that iPhones connect to and [CarPlayWirelessGadget](crate::CarPlayWirelessGadget).
///
/// iPhones are told apart by their Bluetooth address.
#[derive(Clone, Default)]
pub struct PhoneControl {
    state: Arc<Mutex<State>>,
    changed: Notify,
}

#[derive(Default)]
struct State {
    commands: VecDeque<PhoneCommand>,
    target: Option<Target>,
    /// iPhones that the user has disconnected. They may only come back when asked to.
    dismissed: HashSet<MacAddr6>,
    /// Nobody is called or invited until the user picks an iPhone.
    paused: bool,
    session: Option<PhoneSession>,
    last_session_id: u64,
}

/// The iPhone that the user is waiting for. No other one may connect meanwhile.
#[derive(Clone, Copy)]
struct Target {
    mac: MacAddr6,
    /// It has answered over Bluetooth.
    has_answered: bool,
    gives_up_at: Instant,
}

/// What [CarPlayWirelessGadget](crate::CarPlayWirelessGadget) has to do. [PhoneControl] itself already follows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PhoneCommand {
    Connect(MacAddr6),
    /// Ends the session and stops calling. The address is that of an iPhone to be cut off, even without a session.
    Disconnect(Option<MacAddr6>),
    Forget(MacAddr6),
    /// Goes back to connecting by itself.
    Resume,
}

/// The iPhone of the current CarPlay session
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhonePeer {
    pub bt_mac: Option<MacAddr6>,
    pub wifi_mac: Option<MacAddr6>,
    pub name: String,
}

struct PhoneSession {
    id: u64,
    peer: PhonePeer,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PhoneStatus {
    pub connected: Option<PhonePeer>,
    /// The iPhone that the user is waiting for
    pub target: Option<MacAddr6>,
    pub target_answered: bool,
}

/// The iPhone counts as connected for as long as this exists.
pub struct PhoneSessionGuard {
    control: PhoneControl,
    id: u64,
}

impl Drop for PhoneSessionGuard {
    fn drop(&mut self) {
        let mut state = self.control.lock();
        // The next session may have started already
        if state
            .session
            .as_ref()
            .is_some_and(|session| session.id == self.id)
        {
            state.session = None;
        }
    }
}

impl PhoneControl {
    /// How long to wait for the next sign of life of an iPhone that the user has picked. It may be off or far away.
    const PATIENCE: Duration = Duration::from_secs(60);

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn command(&self, state: &mut State, command: PhoneCommand) {
        info!("User decision: {command:?}");
        state.commands.push_back(command);
        self.changed.notify();
    }

    pub fn status(&self) -> PhoneStatus {
        let state = self.lock();
        PhoneStatus {
            connected: state.session.as_ref().map(|session| session.peer.clone()),
            target: state.target.map(|target| target.mac),
            target_answered: state.target.is_some_and(|target| target.has_answered),
        }
    }

    /// Switches to this iPhone. The one that is connected now is dismissed.
    pub fn connect(&self, mac: MacAddr6) {
        let mut state = self.lock();
        let connected = state.connected_mac();
        // Unless it was just disconnected, and the end of its session is still on its way
        if connected == Some(mac) && !state.dismissed.contains(&mac) {
            return;
        }
        state.dismissed.clear();
        state.dismissed.extend(connected);
        state.dismissed.remove(&mac);
        state.paused = false;
        state.target = Some(Target {
            mac,
            has_answered: false,
            gives_up_at: Instant::now() + Self::PATIENCE,
        });
        self.command(&mut state, PhoneCommand::Connect(mac));
    }

    /// Ends the session, and stops waiting for this iPhone. None is called or invited until [Self::connect] or [Self::resume].
    pub fn disconnect(&self, mac: Option<MacAddr6>) {
        let mut state = self.lock();
        let target = state.target.take().map(|target| target.mac);
        let macs = [state.connected_mac(), mac.or(target)];
        state.dismissed.extend(macs.iter().flatten());
        state.paused = true;
        self.command(&mut state, PhoneCommand::Disconnect(macs[1]));
    }

    /// Disconnects this iPhone, and no longer calls it by itself.
    pub fn forget(&self, mac: MacAddr6) {
        let mut state = self.lock();
        if state.connected_mac() == Some(mac) || state.is_target(Some(mac)) {
            state.target = None;
            state.paused = true;
        }
        state.dismissed.insert(mac);
        self.command(&mut state, PhoneCommand::Forget(mac));
    }

    /// To be called when a car connects: what the user has decided in the last one no longer counts.
    pub fn resume(&self) {
        self.start_over(&mut self.lock());
    }

    /// Lets everybody in again, and goes back to the iPhone that was connected last.
    fn start_over(&self, state: &mut State) {
        state.dismissed.clear();
        let was_waiting = state.target.take().is_some();
        if std::mem::take(&mut state.paused) || was_waiting {
            self.command(state, PhoneCommand::Resume);
        }
    }

    /// Gives up on an iPhone that the user has picked but that doesn't come. To be called regularly.
    pub(crate) fn expire(&self, now: Instant) {
        let mut state = self.lock();
        if let Some(target) = state.target
            && target.gives_up_at <= now
        {
            warn!("iPhone {} did not connect, letting others in again", target.mac);
            self.start_over(&mut state);
        }
    }

    /// Whether this iPhone may connect. One that doesn't say who it is can't be told from a dismissed one.
    pub fn admits(&self, mac: Option<MacAddr6>) -> bool {
        let state = self.lock();
        match (mac, state.target) {
            (Some(mac), Some(target)) => mac == target.mac,
            (Some(mac), None) => !state.dismissed.contains(&mac),
            (None, target) => target.is_none() && state.dismissed.is_empty(),
        }
    }

    pub fn begin_session(&self, peer: PhonePeer) -> PhoneSessionGuard {
        let mut state = self.lock();
        info!("CarPlay session with {peer:?}");
        if state.is_target(peer.bt_mac) {
            state.target = None;
        }
        // It is picked now, whether by the user or by itself
        state.paused = false;
        state.last_session_id += 1;
        let id = state.last_session_id;
        state.session = Some(PhoneSession { id, peer });
        PhoneSessionGuard { control: self.clone(), id }
    }

    pub(crate) fn is_paused(&self) -> bool {
        self.lock().paused
    }

    pub(crate) fn on_bluetooth_answer(&self, mac: MacAddr6) {
        let mut state = self.lock();
        if let Some(target) = state.target.as_mut().filter(|target| target.mac == mac) {
            target.has_answered = true;
            target.gives_up_at = Instant::now() + Self::PATIENCE;
        }
    }

    pub(crate) fn take_command(&self) -> Option<PhoneCommand> {
        self.lock().commands.pop_front()
    }

    /// Wakes up when there is a command.
    pub(crate) fn changed(&self) -> Notify {
        self.changed.clone()
    }
}

impl State {
    fn is_target(&self, mac: Option<MacAddr6>) -> bool {
        self.target.is_some_and(|target| Some(target.mac) == mac)
    }

    fn connected_mac(&self) -> Option<MacAddr6> {
        self.session.as_ref()?.peer.bt_mac
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: MacAddr6 = MacAddr6::new(0xA, 0, 0, 0, 0, 1);
    const B: MacAddr6 = MacAddr6::new(0xB, 0, 0, 0, 0, 2);
    const C: MacAddr6 = MacAddr6::new(0xC, 0, 0, 0, 0, 3);

    fn peer(mac: MacAddr6) -> PhonePeer {
        PhonePeer {
            bt_mac: Some(mac),
            wifi_mac: None,
            name: "iPhone".into(),
        }
    }

    fn admitted(control: &PhoneControl) -> Vec<MacAddr6> {
        [A, B, C]
            .into_iter()
            .filter(|mac| control.admits(Some(*mac)))
            .collect()
    }

    #[test]
    fn everyone_may_connect_until_the_user_decides() {
        let control = PhoneControl::default();
        assert_eq!(admitted(&control), [A, B, C]);
        assert!(control.admits(None));
        assert!(!control.is_paused());
        assert_eq!(control.take_command(), None);
    }

    #[test]
    fn switching_lets_in_the_new_iphone_only_and_keeps_the_old_one_out() {
        let control = PhoneControl::default();
        let session = control.begin_session(peer(A));
        control.connect(B);
        assert_eq!(control.take_command(), Some(PhoneCommand::Connect(B)));
        assert_eq!(admitted(&control), [B]);
        assert!(!control.admits(None));
        drop(session);

        control.on_bluetooth_answer(A);
        assert!(!control.status().target_answered);
        control.on_bluetooth_answer(B);
        assert!(control.status().target_answered);

        let session = control.begin_session(peer(B));
        let status = control.status();
        assert_eq!((status.target, status.connected), (None, Some(peer(B))));
        drop(session);
        assert_eq!(control.status().connected, None);
        assert_eq!(
            admitted(&control),
            [B, C],
            "the one switched away from must not fight for the screen"
        );
    }

    #[test]
    fn disconnected_iphone_stays_away_until_it_is_picked_or_the_car_restarts() {
        for restart in [false, true] {
            let control = PhoneControl::default();
            let _session = control.begin_session(peer(A));
            control.disconnect(Some(A));
            assert_eq!(control.take_command(), Some(PhoneCommand::Disconnect(Some(A))));
            assert!(control.is_paused());
            assert_eq!(admitted(&control), [B, C]);

            match restart {
                true => control.resume(),
                false => control.connect(A),
            }
            assert!(!control.is_paused());
            assert!(control.admits(Some(A)));
        }
    }

    #[test]
    fn cancelling_keeps_the_target_out_as_well() {
        let control = PhoneControl::default();
        control.connect(B);
        control.disconnect(None);
        assert_eq!(control.take_command(), Some(PhoneCommand::Connect(B)));
        assert_eq!(control.take_command(), Some(PhoneCommand::Disconnect(Some(B))));
        assert_eq!(control.status(), PhoneStatus::default());
        assert_eq!(admitted(&control), [A, C]);
    }

    #[test]
    fn forgetting_another_iphone_leaves_the_connected_one_alone() {
        let control = PhoneControl::default();
        let _session = control.begin_session(peer(A));
        control.forget(B);
        assert!(!control.is_paused());
        assert_eq!(admitted(&control), [A, C]);
        control.forget(A);
        assert!(control.is_paused());
    }

    #[test]
    fn resuming_does_nothing_unless_paused() {
        let control = PhoneControl::default();
        control.resume();
        assert_eq!(control.take_command(), None);
    }

    #[test]
    fn end_of_an_old_session_does_not_hide_the_new_one() {
        let control = PhoneControl::default();
        let old = control.begin_session(peer(A));
        let _new = control.begin_session(peer(B));
        drop(old);
        assert_eq!(control.status().connected, Some(peer(B)));
    }

    #[test]
    fn new_car_session_lets_everybody_in_again() {
        let control = PhoneControl::default();
        // Never answers
        control.connect(B);
        control.resume();
        assert_eq!(admitted(&control), [A, B, C]);
        assert_eq!(control.take_command(), Some(PhoneCommand::Connect(B)));
        assert_eq!(control.take_command(), Some(PhoneCommand::Resume));
    }

    #[test]
    fn missing_iphone_is_given_up_on() {
        let control = PhoneControl::default();
        let start = Instant::now();
        let session = control.begin_session(peer(A));
        control.connect(B);
        drop(session);
        control.take_command();

        control.expire(start + Duration::from_secs(59));
        assert_eq!(admitted(&control), [B]);
        assert_eq!(control.take_command(), None);
        control.expire(start + Duration::from_secs(61));
        assert_eq!(admitted(&control), [A, B, C], "the one before may come back");
        assert_eq!(control.status(), PhoneStatus::default());
        assert_eq!(control.take_command(), Some(PhoneCommand::Resume));
        control.expire(start + Duration::from_secs(600));
        assert_eq!(control.take_command(), None);
    }
}
