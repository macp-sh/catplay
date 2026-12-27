//! Client of hostapd's control interface.
//!
//! Commands: https://w1.fi/wpa_supplicant/devel/hostapd_ctrl_iface_page.html

use std::{
    collections::HashSet,
    fs, io,
    os::unix::net::UnixDatagram,
    path::{Path, PathBuf},
    process,
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

use log::{debug, warn};
use macaddr::MacAddr6;

/// One connection to hostapd. Calls block, normally for well under a millisecond.
pub struct HostapdCtrl {
    socket: UnixDatagram,
    local: PathBuf,
}

impl HostapdCtrl {
    pub const DIR: &str = "/var/run/hostapd";
    const TIMEOUT: Duration = Duration::from_millis(500);

    /// `ctrl` is the socket of one interface, such as `/var/run/hostapd/wlan0`.
    pub fn connect(ctrl: &Path) -> io::Result<Self> {
        static SEQ: AtomicU32 = AtomicU32::new(0);

        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let local = PathBuf::from(format!("/tmp/catplay_hostapd_{}_{seq}.sock", process::id()));
        // Left behind by a process that was killed and had the same pid
        let _ = fs::remove_file(&local);

        let client = Self {
            socket: UnixDatagram::bind(&local)?,
            local,
        };
        client.socket.connect(ctrl)?;
        client.socket.set_read_timeout(Some(Self::TIMEOUT))?;
        client.socket.set_write_timeout(Some(Self::TIMEOUT))?;
        Ok(client)
    }

    fn request(&self, command: &str) -> io::Result<String> {
        self.socket.send(command.as_bytes())?;
        let mut reply = [0; 4096];
        let len = self.socket.recv(&mut reply)?;
        let reply = String::from_utf8_lossy(&reply[..len]).into_owned();
        debug!("hostapd: {command} -> {reply:?}");
        Ok(reply)
    }

    /// Stations that are associated right now.
    pub fn stations(&self) -> io::Result<Vec<MacAddr6>> {
        let mut seen = HashSet::new();
        let mut stations = Vec::new();
        let mut reply = self.request("STA-FIRST")?;

        // An empty reply ends the list, FAIL means that the station has left in the meantime
        while let Some(mac) = reply
            .lines()
            .next()
            .and_then(|line| line.parse::<MacAddr6>().ok())
        {
            if !seen.insert(mac) {
                break;
            }
            let associated = reply
                .lines()
                .any(|line| line.starts_with("flags=") && line.contains("[ASSOC]"));
            if associated {
                stations.push(mac);
            }
            reply = self.request(&format!("STA-NEXT {mac}"))?;
        }
        Ok(stations)
    }

    /// hostapd also answers FAIL when it has changed its list but the driver has no list of its own,
    /// so a refusal says nothing about whether the station is on the list.
    fn command(&self, command: &str) -> io::Result<()> {
        let reply = self.request(command)?;
        if reply.trim_end() != "OK" {
            warn!("hostapd refused {command}: {}", reply.trim_end());
        }
        Ok(())
    }
}

impl Drop for HostapdCtrl {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.local);
    }
}

/// Keeps stations off the Wi-Fi until it is dropped.
///
/// hostapd remembers its deny list even when this process dies, so the stations are also noted in a
/// file that [Self::lift_stale] reads after a restart.
pub struct StationBan {
    ctrl: PathBuf,
    stations: Vec<MacAddr6>,
}

impl StationBan {
    const LIFT_ATTEMPTS: usize = 3;

    /// Denies the stations access and disconnects them.
    pub fn new(ctrl: &Path, stations: Vec<MacAddr6>) -> io::Result<Self> {
        let client = HostapdCtrl::connect(ctrl)?;
        let noted: String = stations.iter().map(|mac| format!("{mac}\n")).collect();
        fs::write(Self::note_path(ctrl), noted)?;

        // Exists before the first command, so that whatever fails or is cancelled from here on is undone
        let ban = Self {
            ctrl: ctrl.into(),
            stations,
        };
        for mac in &ban.stations {
            client.command(&format!("DENY_ACL ADD_MAC {mac}"))?;
            client.command(&format!("DEAUTHENTICATE {mac} reason=3"))?;
        }
        Ok(ban)
    }

    /// Lifts the ban of a process that did not get to do so itself.
    pub fn lift_stale(ctrl: &Path) {
        let Ok(noted) = fs::read_to_string(Self::note_path(ctrl)) else {
            return;
        };
        let stations = noted.lines().filter_map(|mac| mac.parse().ok()).collect();
        warn!("Lifting the Wi-Fi ban left behind for {stations:?}");
        drop(Self {
            ctrl: ctrl.into(),
            stations,
        });
    }

    fn note_path(ctrl: &Path) -> PathBuf {
        let name = ctrl.to_string_lossy().replace('/', "_");
        PathBuf::from(format!("/tmp/catplay_hostapd_ban{name}"))
    }

    fn lift(&self) -> io::Result<()> {
        let client = HostapdCtrl::connect(&self.ctrl)?;
        for mac in &self.stations {
            client.command(&format!("DENY_ACL DEL_MAC {mac}"))?;
        }
        Ok(())
    }
}

impl Drop for StationBan {
    fn drop(&mut self) {
        for attempt in 1..=Self::LIFT_ATTEMPTS {
            match self.lift() {
                Ok(()) => {
                    let _ = fs::remove_file(Self::note_path(&self.ctrl));
                    return;
                }
                Err(err) => warn!("Could not lift the Wi-Fi ban of {:?} (attempt {attempt}): {err}", self.stations),
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::{
        sync::{Arc, Mutex},
        thread::{self, JoinHandle},
    };

    #[derive(Default)]
    pub struct State {
        pub stations: Vec<MacAddr6>,
        pub denied: Vec<MacAddr6>,
        pub commands: Vec<String>,
        /// Answers FAIL to everything that changes something, after having changed it
        pub refuses: bool,
    }

    /// Answers like hostapd: https://android.googlesource.com/platform/external/wpa_supplicant_8/+/refs/heads/main/hostapd/ctrl_iface.c
    pub struct FakeHostapd {
        pub ctrl: PathBuf,
        pub state: Arc<Mutex<State>>,
        thread: Option<JoinHandle<()>>,
    }

    impl FakeHostapd {
        pub fn start(stations: &[MacAddr6]) -> Self {
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let ctrl = std::env::temp_dir().join(format!("fake-hostapd-{}-{seq}", process::id()));
            let _ = fs::remove_file(&ctrl);

            let socket = UnixDatagram::bind(&ctrl).unwrap();
            let state = Arc::new(Mutex::new(State {
                stations: stations.into(),
                ..Default::default()
            }));
            let shared = state.clone();
            let thread = thread::spawn(move || {
                let mut buf = [0; 256];
                loop {
                    let (len, from) = socket.recv_from(&mut buf).unwrap();
                    let command = std::str::from_utf8(&buf[..len]).unwrap();
                    if command == "TERMINATE" {
                        return;
                    }
                    let reply = shared.lock().unwrap().reply(command);
                    let _ = socket.send_to(reply.as_bytes(), from.as_pathname().unwrap());
                }
            });
            Self {
                ctrl,
                state,
                thread: Some(thread),
            }
        }

        pub fn commands(&self) -> Vec<String> {
            self.state.lock().unwrap().commands.clone()
        }

        pub fn denied(&self) -> Vec<MacAddr6> {
            self.state.lock().unwrap().denied.clone()
        }
    }

    impl Drop for FakeHostapd {
        fn drop(&mut self) {
            let client = UnixDatagram::unbound().unwrap();
            client.send_to(b"TERMINATE", &self.ctrl).unwrap();
            let _ = self.thread.take().unwrap().join();
            let _ = fs::remove_file(&self.ctrl);
        }
    }

    impl State {
        fn describe(&self, index: usize) -> String {
            self.stations.get(index).map_or_else(String::new, |mac| {
                format!("{}\nflags=[AUTH][ASSOC][AUTHORIZED]\naid=1\n", mac.to_string().to_lowercase())
            })
        }

        fn reply(&mut self, command: &str) -> String {
            self.commands.push(command.into());
            let mac = || {
                command
                    .split(' ')
                    .find_map(|word| word.parse::<MacAddr6>().ok())
                    .expect("no MAC address")
            };

            match command.split(' ').next().unwrap() {
                "STA-FIRST" => return self.describe(0),
                "STA-NEXT" => {
                    return match self.stations.iter().position(|sta| *sta == mac()) {
                        Some(index) => self.describe(index + 1),
                        None => "FAIL\n".into(),
                    };
                }
                "DENY_ACL" if command.contains("ADD_MAC") => self.denied.push(mac()),
                "DENY_ACL" if command.contains("DEL_MAC") => self.denied.retain(|sta| *sta != mac()),
                "DEAUTHENTICATE" => self.stations.retain(|sta| *sta != mac()),
                _ => return "UNKNOWN COMMAND\n".into(),
            }
            if self.refuses { "FAIL\n".into() } else { "OK\n".into() }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{fake::FakeHostapd, *};

    const PHONE: MacAddr6 = MacAddr6::new(0x5a, 1, 2, 3, 4, 5);
    const LAPTOP: MacAddr6 = MacAddr6::new(0x5a, 9, 8, 7, 6, 5);

    #[test]
    fn lists_associated_stations() {
        let hostapd = FakeHostapd::start(&[PHONE, LAPTOP]);
        let client = HostapdCtrl::connect(&hostapd.ctrl).unwrap();
        assert_eq!(client.stations().unwrap(), [PHONE, LAPTOP]);
        assert_eq!(
            hostapd.commands(),
            ["STA-FIRST".into(), format!("STA-NEXT {PHONE}"), format!("STA-NEXT {LAPTOP}")]
        );

        hostapd.state.lock().unwrap().stations.clear();
        assert!(client.stations().unwrap().is_empty());
    }

    #[test]
    fn client_socket_is_removed() {
        let hostapd = FakeHostapd::start(&[]);
        let client = HostapdCtrl::connect(&hostapd.ctrl).unwrap();
        let local = client.local.clone();
        assert!(local.exists());
        drop(client);
        assert!(!local.exists());
    }

    #[test]
    fn missing_hostapd_is_reported_as_not_found() {
        let err = HostapdCtrl::connect(Path::new("/nonexistent/wlan0"))
            .err()
            .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn ban_lasts_until_it_is_dropped() {
        let hostapd = FakeHostapd::start(&[PHONE, LAPTOP]);
        let ban = StationBan::new(&hostapd.ctrl, vec![PHONE]).unwrap();
        assert_eq!(hostapd.denied(), [PHONE]);
        assert_eq!(hostapd.state.lock().unwrap().stations, [LAPTOP]);

        drop(ban);
        assert!(hostapd.denied().is_empty());
        assert_eq!(
            hostapd.commands(),
            [
                format!("DENY_ACL ADD_MAC {PHONE}"),
                format!("DEAUTHENTICATE {PHONE} reason=3"),
                format!("DENY_ACL DEL_MAC {PHONE}"),
            ]
        );
        assert!(!StationBan::note_path(&hostapd.ctrl).exists());
    }

    #[test]
    fn ban_is_lifted_even_if_hostapd_refused_it() {
        let hostapd = FakeHostapd::start(&[PHONE]);
        hostapd.state.lock().unwrap().refuses = true;
        drop(StationBan::new(&hostapd.ctrl, vec![PHONE]).unwrap());
        assert!(hostapd.denied().is_empty());
    }

    #[test]
    fn ban_of_a_killed_process_is_lifted_after_a_restart() {
        let hostapd = FakeHostapd::start(&[PHONE]);
        std::mem::forget(StationBan::new(&hostapd.ctrl, vec![PHONE]).unwrap());
        assert_eq!(hostapd.denied(), [PHONE]);

        StationBan::lift_stale(&hostapd.ctrl);
        assert!(hostapd.denied().is_empty());

        let commands = hostapd.commands().len();
        StationBan::lift_stale(&hostapd.ctrl);
        assert_eq!(hostapd.commands().len(), commands, "nothing is left to lift");
    }
}
