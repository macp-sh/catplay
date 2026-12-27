//! Tells the dongle's status page what is connected.
//!
//! carlinkit_otalib's web server (catplay-firmware, src/web/status.rs) reads the file.

use std::{fs, io, process, sync::Mutex};

use log::warn;

const PATH: &str = "/run/catplay.status";

/// Counts instead of flags: on a reconnect the new session can start before the old one is dropped.
static CONNECTED: Connected = Mutex::new([0; 2]);

type Connected = Mutex<[usize; 2]>;

#[derive(Clone, Copy)]
pub enum Peer {
    Car,
    Iphone,
}

/// The peer counts as connected for as long as this exists.
pub struct ConnectedGuard {
    peer: Peer,
    connected: &'static Connected,
}

impl ConnectedGuard {
    pub fn new(peer: Peer) -> Self {
        Self::counted_in(&CONNECTED, peer)
    }

    fn counted_in(connected: &'static Connected, peer: Peer) -> Self {
        update(connected, |connected| connected[peer as usize] += 1);
        Self { peer, connected }
    }
}

impl Drop for ConnectedGuard {
    fn drop(&mut self) {
        update(self.connected, |connected| connected[self.peer as usize] -= 1);
    }
}

/// Reports that CarPlay is running, with nothing connected yet.
pub fn publish() {
    update(&CONNECTED, |_| {});
}

fn update(connected: &Connected, change: impl FnOnce(&mut [usize; 2])) {
    let mut connected = connected.lock().unwrap();
    change(&mut connected);
    if let Err(err) = write(&render(process::id(), &connected)) {
        warn!("Failed to update {PATH}: {err}");
    }
}

fn render(pid: u32, [car, iphone]: &[usize; 2]) -> String {
    format!("pid={pid}\ncar={}\niphone={}\n", u8::from(*car > 0), u8::from(*iphone > 0))
}

/// Swaps the file in whole, so the reader never sees half of it.
fn write(text: &str) -> io::Result<()> {
    let tmp = format!("{PATH}.tmp");
    fs::write(&tmp, text)?;
    fs::rename(tmp, PATH)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_what_the_status_page_parses() {
        assert_eq!(render(12, &[1, 0]), "pid=12\ncar=1\niphone=0\n");
    }

    #[test]
    fn overlapping_sessions_stay_connected() {
        // Other tests start sessions of their own meanwhile
        static CONNECTED: Connected = Mutex::new([0; 2]);

        let old = ConnectedGuard::counted_in(&CONNECTED, Peer::Car);
        let new = ConnectedGuard::counted_in(&CONNECTED, Peer::Car);
        drop(old);
        assert_eq!(CONNECTED.lock().unwrap()[Peer::Car as usize], 1);
        drop(new);
        assert_eq!(CONNECTED.lock().unwrap()[Peer::Car as usize], 0);
    }
}
