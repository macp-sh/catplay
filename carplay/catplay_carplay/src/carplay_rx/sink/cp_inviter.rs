use std::{
    io,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use catplay_bonjour::{Bonjour, BonjourEntryHandle, BonjourType};
use catplay_util::{AbortOnDropHandle, sleep, spawn};
use log::debug;
use macaddr::MacAddr6;
use tokio::select;

use crate::ctrl::{CarPlayCtrlBonjourEntry, CarPlayCtrlClient};

/// Invites that an iPhone has accepted in a row without connecting to us.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedInvites {
    /// Bluetooth address of the iPhone. Unrelated to its address on the Wi-Fi.
    pub bt_mac: Option<MacAddr6>,
    pub addrs: Vec<SocketAddr>,
    pub count: usize,
    pub first: Instant,
    pub last: Instant,
}

/// Notes which invites were accepted and whether a connection came of it.
#[derive(Clone, Default)]
pub struct InviteMonitor(Arc<Mutex<InviteMonitorState>>);

#[derive(Default)]
struct InviteMonitorState {
    accepted: Option<AcceptedInvites>,
    last_connection: Option<Instant>,
}

impl InviteMonitor {
    /// After a longer pause the iPhone may have been away, so counting starts over.
    const MAX_PAUSE: Duration = Duration::from_secs(10);
    /// Time for a new connection to turn into a session. Pairing can take several seconds.
    const CONNECTION_GRACE: Duration = Duration::from_secs(15);

    pub fn accepted(&self, now: Instant) -> Option<AcceptedInvites> {
        self.0
            .lock()
            .unwrap()
            .accepted
            .clone()
            .filter(|accepted| now.saturating_duration_since(accepted.last) <= Self::MAX_PAUSE)
    }

    pub fn on_accepted(&self, bt_mac: Option<MacAddr6>, addrs: &[SocketAddr], now: Instant) {
        let mut state = self.0.lock().unwrap();
        if state
            .last_connection
            .is_some_and(|connection| now.saturating_duration_since(connection) < Self::CONNECTION_GRACE)
        {
            return;
        }

        match state.accepted.as_mut() {
            Some(accepted) if accepted.bt_mac == bt_mac && now.saturating_duration_since(accepted.last) <= Self::MAX_PAUSE => {
                accepted.addrs = addrs.into();
                accepted.count += 1;
                accepted.last = now;
            }
            _ => {
                state.accepted = Some(AcceptedInvites {
                    bt_mac,
                    addrs: addrs.into(),
                    count: 1,
                    first: now,
                    last: now,
                });
            }
        }
    }

    pub fn on_connection(&self, now: Instant) {
        *self.0.lock().unwrap() = InviteMonitorState {
            accepted: None,
            last_connection: Some(now),
        };
    }

    pub fn reset(&self) {
        self.0.lock().unwrap().accepted = None;
    }
}

/// Decides by its Bluetooth address whether to invite an iPhone.
pub type InviteFilter = Arc<dyn Fn(Option<MacAddr6>) -> bool + Send + Sync>;

/// Keeps sending CarPlay invites to iPhones, until the struct is dropped.
pub struct CarPlayInviter {
    _bonjour: Bonjour,
    _entry: BonjourEntryHandle,
    _mac_addr: MacAddr6,
    _task: AbortOnDropHandle<()>,
}

impl CarPlayInviter {
    pub fn new(
        iface: &str,
        mac_addr: MacAddr6,
        entry: BonjourEntryHandle,
        monitor: InviteMonitor,
        filter: InviteFilter,
    ) -> io::Result<Self> {
        let bonjour = Bonjour::with_iface(iface, BonjourType::Ipv6AndIpv4)?;
        Ok(Self::with_bonjour(&bonjour, mac_addr, entry, monitor, filter))
    }

    pub fn with_bonjour(
        bonjour: &Bonjour,
        mac_addr: MacAddr6,
        entry: BonjourEntryHandle,
        monitor: InviteMonitor,
        filter: InviteFilter,
    ) -> Self {
        let task = spawn(Self::work(bonjour.clone(), mac_addr, entry.clone(), monitor, filter));

        Self {
            _bonjour: bonjour.clone(),
            _task: task,
            _mac_addr: mac_addr,
            _entry: entry,
        }
    }

    async fn work(bonjour: Bonjour, mac_addr: MacAddr6, entry: BonjourEntryHandle, monitor: InviteMonitor, filter: InviteFilter) {
        const TIMEOUT: Duration = Duration::from_secs(3);
        const MAX_ATTEMPTS: usize = 5;
        const RETRY_DELAY: Duration = Duration::from_millis(1000);

        // Note that some OEMs in Wi-Fi mode perform their own "stack ranking" if there are multiple phones in the network before inviting ?

        debug!("Watching for clients");
        let mut recv = bonjour.watch::<CarPlayCtrlBonjourEntry>();

        // Possibly sleep here after watch is started to differentiate between 1 vs >1 phones on first iteration?

        loop {
            let b = recv.borrow().clone();
            // Note that id is guaranteed to be a Bluetooth ID of the phone
            let mut phones = b
                .iter()
                .map(|phone| (phone, phone.1.entry.data.id.parse().ok()));
            // Forcefully select the first phone that may connect
            let phone = phones.find(|(_, bt_mac)| filter(*bt_mac));

            if let Some((phone, bt_mac)) = phone {
                // For some reason, iPhone often loses or discards our initial Bonjour advertisement
                // and then invites get accepted but never result in any connections.
                // This is easily reproducible if Wi-Fi connects before Bluetooth does,
                // and restarting Wi-Fi on iPhone's side results in immediate connection...

                // To fix it, we force advertisement before inviting.
                entry.reannounce();

                let client = CarPlayCtrlClient::new(&phone.1.entry);
                let hostname = &phone.1.entry.meta.hostname;

                for i in 0..MAX_ATTEMPTS {
                    debug!("Inviting client(attempt {}/{}): {:?}", i + 1, MAX_ATTEMPTS, hostname);
                    select! {
                        result = client.connect(&mac_addr, TIMEOUT) => {
                            match result {
                                Ok(_) => {
                                    debug!("Invite accepted by {}", hostname);
                                    monitor.on_accepted(bt_mac, &phone.1.entry.meta.addrs, Instant::now());
                                    break
                                },
                                Err(err) => {
                                    debug!("Invite rejected by {}: {err:?}", hostname)
                                }
                            }
                        }

                        Ok(_) = recv.changed() => {
                            debug!("Interrupting, because a change was detected");
                        }
                    }
                }
            } else {
                monitor.reset();
            }

            select! {
                _ = sleep(RETRY_DELAY) => {}
                Ok(_) = recv.changed() => {
                    debug!("Interrupting, because a change was detected");
                }
            }
        }
    }
}

impl Drop for CarPlayInviter {
    fn drop(&mut self) {
        debug!("Dropped CarPlayInviter!");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PHONE: Option<MacAddr6> = Some(MacAddr6::new(1, 2, 3, 4, 5, 6));
    const OTHER: Option<MacAddr6> = Some(MacAddr6::new(6, 5, 4, 3, 2, 1));

    #[test]
    fn counts_invites_of_one_iphone_in_a_row() {
        let monitor = InviteMonitor::default();
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let count = |secs| {
            monitor
                .accepted(at(secs))
                .map(|accepted| (accepted.count, accepted.first))
        };

        assert_eq!(count(0), None);
        monitor.on_accepted(PHONE, &[], at(0));
        monitor.on_accepted(PHONE, &[], at(1));
        monitor.on_accepted(PHONE, &[], at(6));
        assert_eq!(count(6), Some((3, at(0))));
        assert_eq!(count(17), None, "too long ago");

        monitor.on_accepted(PHONE, &[], at(17));
        assert_eq!(count(17), Some((1, at(17))), "the iPhone was away");
        monitor.on_accepted(OTHER, &[], at(18));
        assert_eq!(count(18), Some((1, at(18))), "another iPhone");
        monitor.reset();
        assert_eq!(count(18), None);
    }

    #[test]
    fn connection_gets_time_to_become_a_session() {
        let monitor = InviteMonitor::default();
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);

        monitor.on_accepted(PHONE, &[], at(0));
        monitor.on_connection(at(1));
        assert_eq!(monitor.accepted(at(1)), None);
        monitor.on_accepted(PHONE, &[], at(14));
        assert_eq!(monitor.accepted(at(14)), None);
        monitor.on_accepted(PHONE, &[], at(16));
        assert_eq!(monitor.accepted(at(16)).unwrap().count, 1);
    }
}
