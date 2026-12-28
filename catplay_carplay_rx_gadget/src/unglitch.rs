//! Recovers iPhones that accept invites but never connect.
//!
//! This happens when an iPhone joins the Wi-Fi before its Bluetooth iAP2 session has completed. Taking the
//! Wi-Fi away for a moment and then calling the iPhone over Bluetooth brings it back the proper way.

use std::{
    fs, io,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use catplay_carplay::carplay_rx::sink::{AcceptedInvites, AirPlayServerShared};
use catplay_util::{AbortOnDropHandle, sleep, spawn, spawn_blocking};
use log::{info, warn};
use macaddr::MacAddr6;

use crate::hostapd::{HostapdCtrl, StationBan};

#[derive(Debug, Clone)]
pub struct UnglitchConfig {
    /// Control socket of hostapd for the Wi-Fi interface. Nothing is done if it does not exist.
    pub hostapd: PathBuf,
    /// Accepted invites without a connection that make an iPhone count as glitched, ...
    pub min_invites: usize,
    /// ... if this much time has passed since the first of them.
    pub grace: Duration,
    /// How long the iPhone is kept off the Wi-Fi. iOS needs a moment to notice that the network is gone.
    pub hold: Duration,
    /// Time between two attempts. Doubles with every attempt up to `max_cooldown`, because an iPhone on which
    /// CarPlay was turned off looks just the same.
    pub cooldown: Duration,
    pub max_cooldown: Duration,
}

impl UnglitchConfig {
    pub fn for_iface(iface: &str) -> Self {
        Self {
            hostapd: Path::new(HostapdCtrl::DIR).join(iface),
            min_invites: 2,
            grace: Duration::from_secs(6),
            hold: Duration::from_secs(3),
            cooldown: Duration::from_secs(30),
            max_cooldown: Duration::from_secs(600),
        }
    }
}

#[derive(Default)]
struct GlitchDetector {
    attempts: u32,
    not_before: Option<Instant>,
}

impl GlitchDetector {
    /// True if the iPhone should be unglitched now. Starts the cooldown.
    fn check(&mut self, cfg: &UnglitchConfig, invites: &AcceptedInvites, now: Instant) -> bool {
        if invites.count < cfg.min_invites || now.saturating_duration_since(invites.first) < cfg.grace {
            return false;
        }
        if self.not_before.is_some_and(|not_before| now < not_before) {
            return false;
        }

        let cooldown = cfg
            .cooldown
            .saturating_mul(1 << self.attempts.min(16))
            .min(cfg.max_cooldown);
        self.attempts += 1;
        self.not_before = Some(now + cooldown);
        true
    }
}

pub(crate) struct Unglitcher {
    cfg: UnglitchConfig,
    detector: GlitchDetector,
    current: Option<(AcceptedInvites, AbortOnDropHandle<bool>)>,
}

impl Unglitcher {
    pub fn new(cfg: UnglitchConfig) -> Self {
        Self {
            cfg,
            detector: Default::default(),
            current: None,
        }
    }

    pub fn config(&self) -> &UnglitchConfig {
        &self.cfg
    }

    /// Lifts a ban that an earlier process has left behind.
    pub async fn recover(&self) {
        let hostapd = self.cfg.hostapd.clone();
        let _ = spawn_blocking(move || StationBan::lift_stale(&hostapd)).await;
    }

    /// To be called regularly while inviting without a session. Returns the iPhone once it was taken off the
    /// Wi-Fi and may come back, which is the time to call it over Bluetooth.
    pub async fn reconcile(
        &mut self,
        invites: Option<AcceptedInvites>,
        shared: &AirPlayServerShared,
        now: Instant,
    ) -> Option<AcceptedInvites> {
        if let Some((_, task)) = &self.current {
            if !task.is_finished() {
                return None;
            }
            let (peer, task) = self.current.take()?;
            return task.await.unwrap_or(false).then_some(peer);
        }

        let invites = invites?;
        if self.detector.check(&self.cfg, &invites, now) {
            warn!(
                "iPhone {:?} accepted {} invites in {:?} without connecting, taking it off the Wi-Fi",
                invites.bt_mac,
                invites.count,
                now.saturating_duration_since(invites.first)
            );
            let task = spawn(take_off_wifi(self.cfg.clone(), invites.addrs.clone(), shared.clone()));
            self.current = Some((invites, task));
        }
        None
    }

    /// Stops a running attempt. The iPhone may use the Wi-Fi again once this returns.
    pub async fn cancel(&mut self) {
        if let Some((_, task)) = self.current.take() {
            task.abort();
            let _ = task.await;
        }
    }

    /// An iPhone has connected, so the next glitch is a new one.
    pub fn on_session(&mut self) {
        self.detector = Default::default();
    }
}

/// Returns true if stations were taken off the Wi-Fi. They are allowed back in when this returns or is dropped.
async fn take_off_wifi(cfg: UnglitchConfig, addrs: Vec<SocketAddr>, shared: AirPlayServerShared) -> bool {
    let hostapd = cfg.hostapd.clone();
    let ban = spawn_blocking(move || {
        StationBan::lift_stale(&hostapd);
        let stations = HostapdCtrl::connect(&hostapd)?.stations()?;
        let arp = fs::read_to_string("/proc/net/arp").unwrap_or_default();
        let stuck = select_stations(&stations, &addrs, &arp);
        if stuck.is_empty() {
            warn!("None of the stations {stations:?} is known to be {addrs:?}");
            return Ok(None);
        }
        if shared.borrow().is_some() {
            info!("Not touching the Wi-Fi, a session has started");
            return Ok(None);
        }
        StationBan::new(&hostapd, stuck).map(Some)
    })
    .await;

    match ban {
        Ok(Ok(Some(ban))) => {
            sleep(cfg.hold).await;
            let _ = spawn_blocking(move || drop(ban)).await;
            true
        }
        Ok(Ok(None)) => false,
        Ok(Err(err)) if err.kind() == io::ErrorKind::NotFound => {
            warn!("Can't unglitch the iPhone, there is no {:?}", cfg.hostapd);
            false
        }
        Ok(Err(err)) => {
            warn!("Failed to take the iPhone off the Wi-Fi: {err}");
            false
        }
        Err(err) => {
            warn!("Unglitching has panicked: {err}");
            false
        }
    }
}

/// Makes an iPhone leave our Wi-Fi, where it has no internet, once its session was ended on purpose.
pub(crate) async fn send_away(cfg: UnglitchConfig, station: MacAddr6) {
    /// Time for the end of the session to reach the iPhone
    const DELAY: Duration = Duration::from_millis(500);

    sleep(DELAY).await;
    let hostapd = cfg.hostapd.clone();
    let ban = spawn_blocking(move || {
        let is_here = HostapdCtrl::connect(&hostapd)?
            .stations()?
            .contains(&station);
        is_here
            .then(|| StationBan::new(&hostapd, vec![station]))
            .transpose()
    })
    .await;
    match ban {
        Ok(Ok(Some(ban))) => {
            sleep(cfg.hold).await;
            let _ = spawn_blocking(move || drop(ban)).await;
        }
        Ok(Ok(None)) => {}
        Ok(Err(err)) => warn!("Can't take {station} off the Wi-Fi: {err}"),
        Err(err) => warn!("Taking {station} off the Wi-Fi has panicked: {err}"),
    }
}

/// Finds the stations behind the addresses. A single station needs no lookup, it must be the iPhone.
fn select_stations(stations: &[MacAddr6], addrs: &[SocketAddr], arp: &str) -> Vec<MacAddr6> {
    if stations.len() <= 1 {
        return stations.into();
    }

    // IP address, HW type, flags, HW address, mask, device
    let neighbours: Vec<_> = arp
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let ip: IpAddr = fields.next()?.parse().ok()?;
            let mac: MacAddr6 = fields.nth(2)?.parse().ok()?;
            Some((ip, mac))
        })
        .collect();
    stations
        .iter()
        .copied()
        .filter(|station| {
            neighbours
                .iter()
                .any(|(ip, mac)| mac == station && addrs.iter().any(|addr| addr.ip() == *ip))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hostapd::fake::FakeHostapd;

    const PHONE: MacAddr6 = MacAddr6::new(0x5a, 1, 2, 3, 4, 5);
    const LAPTOP: MacAddr6 = MacAddr6::new(0x5a, 9, 8, 7, 6, 5);

    fn config(hostapd: &Path) -> UnglitchConfig {
        UnglitchConfig {
            hostapd: hostapd.into(),
            hold: Duration::from_millis(300),
            ..UnglitchConfig::for_iface("wlan0")
        }
    }

    fn invites(count: usize, first: Instant) -> AcceptedInvites {
        AcceptedInvites {
            bt_mac: Some(MacAddr6::new(1, 2, 3, 4, 5, 6)),
            addrs: vec!["192.168.43.20:7000".parse().unwrap()],
            count,
            first,
            last: first,
        }
    }

    #[test]
    fn needs_several_invites_over_the_grace_period() {
        let cfg = UnglitchConfig::for_iface("wlan0");
        let mut detector = GlitchDetector::default();
        let start = Instant::now();
        let after = |secs| start + Duration::from_secs(secs);

        assert!(!detector.check(&cfg, &invites(1, start), after(60)));
        assert!(!detector.check(&cfg, &invites(5, start), after(5)));
        assert!(detector.check(&cfg, &invites(2, start), after(6)));
    }

    #[test]
    fn cooldown_grows_until_a_session_starts() {
        let mut unglitcher = Unglitcher::new(UnglitchConfig::for_iface("wlan0"));
        let start = Instant::now();
        let attempts = |unglitcher: &mut Unglitcher, from: u64, to: u64| -> Vec<u64> {
            (from..to)
                .filter(|secs| {
                    unglitcher
                        .detector
                        .check(&unglitcher.cfg, &invites(9, start), start + Duration::from_secs(*secs))
                })
                .collect()
        };

        assert_eq!(
            attempts(&mut unglitcher, 0, 2200),
            [6, 36, 96, 216, 456, 936, 1536, 2136],
            "doubles from 30 s up to 10 min"
        );
        unglitcher.on_session();
        assert_eq!(attempts(&mut unglitcher, 2200, 2240), [2200, 2230]);
    }

    #[test]
    fn picks_the_iphone_among_several_stations() {
        let arp = "IP address       HW type     Flags       HW address            Mask     Device\n\
                   192.168.43.20    0x1         0x2         5a:01:02:03:04:05     *        wlan0\n\
                   192.168.43.21    0x1         0x2         5a:09:08:07:06:05     *        wlan0\n";
        let phone = ["[fe80::1%2]:7000".parse().unwrap(), "192.168.43.20:7000".parse().unwrap()];
        let unknown = ["192.168.43.99:7000".parse().unwrap()];

        assert_eq!(select_stations(&[LAPTOP, PHONE], &phone, arp), [PHONE]);
        assert!(select_stations(&[LAPTOP, PHONE], &unknown, arp).is_empty());
        assert_eq!(select_stations(&[PHONE], &unknown, ""), [PHONE]);
        assert!(select_stations(&[], &phone, arp).is_empty());
    }

    async fn start(unglitcher: &mut Unglitcher, shared: &AirPlayServerShared) {
        let now = Instant::now();
        let invites = invites(2, now - Duration::from_secs(7));
        assert!(
            unglitcher
                .reconcile(Some(invites), shared, now)
                .await
                .is_none()
        );
        assert!(unglitcher.current.is_some());
    }

    #[tokio::test]
    async fn takes_the_iphone_off_the_wifi_for_a_moment() {
        let hostapd = FakeHostapd::start(&[PHONE]);
        let mut unglitcher = Unglitcher::new(config(&hostapd.ctrl));
        let shared = AirPlayServerShared::new();
        let begin = Instant::now();
        start(&mut unglitcher, &shared).await;

        sleep(Duration::from_millis(100)).await;
        assert_eq!(hostapd.denied(), [PHONE]);

        let peer = loop {
            if let Some(peer) = unglitcher.reconcile(None, &shared, Instant::now()).await {
                break peer;
            }
            sleep(Duration::from_millis(5)).await;
        };
        assert!(begin.elapsed() >= Duration::from_millis(300));
        assert_eq!(peer.bt_mac, Some(MacAddr6::new(1, 2, 3, 4, 5, 6)));
        assert_eq!(
            hostapd.commands(),
            [
                "STA-FIRST".into(),
                format!("STA-NEXT {PHONE}"),
                format!("DENY_ACL ADD_MAC {PHONE}"),
                format!("DEAUTHENTICATE {PHONE} reason=3"),
                format!("DENY_ACL DEL_MAC {PHONE}"),
            ]
        );
    }

    #[tokio::test]
    async fn cancelling_lets_the_iphone_back_in() {
        let hostapd = FakeHostapd::start(&[PHONE]);
        let mut unglitcher = Unglitcher::new(config(&hostapd.ctrl));
        start(&mut unglitcher, &AirPlayServerShared::new()).await;
        sleep(Duration::from_millis(100)).await;
        assert_eq!(hostapd.denied(), [PHONE]);

        unglitcher.cancel().await;
        assert!(hostapd.denied().is_empty());
    }

    #[test]
    fn stopping_the_runtime_lets_the_iphone_back_in() {
        let hostapd = FakeHostapd::start(&[PHONE]);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut unglitcher = Unglitcher::new(config(&hostapd.ctrl));
        runtime.block_on(async {
            start(&mut unglitcher, &AirPlayServerShared::new()).await;
            sleep(Duration::from_millis(100)).await;
        });
        assert_eq!(hostapd.denied(), [PHONE]);

        drop(runtime);
        assert!(hostapd.denied().is_empty());
    }

    #[tokio::test]
    async fn does_nothing_without_hostapd() {
        let mut unglitcher = Unglitcher::new(config(Path::new("/nonexistent/wlan0")));
        let shared = AirPlayServerShared::new();
        start(&mut unglitcher, &shared).await;
        while unglitcher.current.is_some() {
            assert!(
                unglitcher
                    .reconcile(None, &shared, Instant::now())
                    .await
                    .is_none()
            );
            sleep(Duration::from_millis(5)).await;
        }
    }
}
