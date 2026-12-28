use std::fmt::{Display, Formatter};

use macaddr::MacAddr6;

use super::assets::UI_FONT_FAMILY;

/// Everything that decides what CatPlay's screen looks like.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct UiState {
    pub night: bool,
    /// Puts the main buttons on the driver's side.
    pub right_hand_drive: bool,
    /// The button that is held down
    pub pressed: Option<Target>,
    /// Position of the spinner, 0 to 7
    pub tick: u8,
    pub screen: Screen,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Screen {
    /// `bt_name` is what to look for on the iPhone, once it is known that none is paired.
    WaitingForConnection {
        bt_name: Option<String>,
    },
    Main(MainView),
    Pair {
        bt_name: String,
    },
    Pin {
        device: String,
        passkey: u32,
    },
    Connecting {
        device: String,
        phase: ConnectPhase,
        /// Whether the user has asked for it, and may change their mind
        user_initiated: bool,
    },
    ConfirmDelete {
        behind: MainView,
        device: String,
        is_connected: bool,
    },
    ConfirmReboot {
        behind: MainView,
    },
    Rebooting,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ConnectPhase {
    /// Accepted here, but not on the iPhone yet
    Pairing,
    Bluetooth,
    Wifi,
    CarPlay,
}

#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct MainView {
    /// Name of the car's own menu
    pub car_menu: String,
    /// Name of the connected iPhone
    pub connected: Option<String>,
    /// Those on the current page, up to [MainView::ROWS]
    pub phones: Vec<PhoneRow>,
    pub page: usize,
    pub pages: usize,
    pub footer: Footer,
}

impl MainView {
    pub const ROWS: usize = 3;
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PhoneRow {
    pub mac: MacAddr6,
    pub name: String,
    pub status: PhoneRowStatus,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PhoneRowStatus {
    Connected,
    /// By the user
    Disconnected,
    Paired,
}

/// Whatever isn't known is left out.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Footer {
    pub wifi: Option<String>,
    pub celsius: Option<i32>,
    pub free_mb: Option<u32>,
}

/// What can be tapped
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Target {
    CarPlay,
    CarMenu,
    PairNewPhone,
    Disconnect,
    Reboot,
    Phone(MacAddr6),
    DeletePhone(MacAddr6),
    PreviousPage,
    NextPage,
    Back,
    AcceptPin,
    RejectPin,
    CancelConnecting,
    CancelSheet,
    ConfirmSheet,
    /// The whole waiting screen
    Welcome,
}

impl UiState {
    const CACHE_VERSION: &str = "ui-v2";

    pub fn cache_file_name(&self) -> Option<&'static str> {
        matches!(self.screen, Screen::WaitingForConnection { bt_name: None }).then_some("catplay_welcome.h264")
    }

    pub fn cache_hash(&self) -> String {
        format!("{}:{UI_FONT_FAMILY}:{self}", Self::CACHE_VERSION)
    }

    pub fn has_spinner(&self) -> bool {
        matches!(self.screen, Screen::Pair { .. } | Screen::Connecting { .. } | Screen::Rebooting)
    }

    /// True if the only difference is how far the spinner has turned.
    pub fn differs_only_in_tick(&self, other: &Self) -> bool {
        self.tick != other.tick
            && *self
                == Self {
                    tick: self.tick,
                    ..other.clone()
                }
    }
}

impl Display for UiState {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
