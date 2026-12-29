//! The screens. They are laid out for 1264x640, and use the extra room of displays with another shape.
//!
//! Drawing a screen also tells where its buttons are, so both can't disagree.

use catplay_fb::{Backdrop, Color, Fill, Glow, Rect, RenderError, Renderer, SavedRegion, TextAlign, TextStyle};
use macaddr::MacAddr6;

use super::{
    ConnectPhase, KeyLayer, MainView, PhoneDetail, PhoneRow, PhoneRowStatus, RenameView, Screen, Shift, Target, UiState,
    assets::{self, BOLD, Icon, MEDIUM, REGULAR, SEMIBOLD},
    theme::{DAY, DISABLED, NIGHT, Theme},
};

const DESIGN_WIDTH: f32 = 1264.0;
const DESIGN_HEIGHT: f32 = 640.0;

const MARGIN: f32 = 32.0;
const HEADER: f32 = 124.0;
const GAP: f32 = 14.0;
/// Height of a row on the main screen
const ROW: f32 = 121.0;
const CORNER: f32 = 30.0;
/// Size of the round back button
const BACK: f32 = 76.0;
const KEY_GAP: f32 = 12.0;
/// From the edge of the keyboard to its keys
const KEY_INSET: f32 = 17.0;

/// Returns the button at a position on the display.
pub fn target_at(state: &UiState, width: u32, height: u32, x: f32, y: f32) -> Option<Target> {
    targets(state, width, height)
        .into_iter()
        .rev()
        .find(|(_, rect)| rect.contains(x, y))
        .map(|(target, _)| target)
}

/// Returns all buttons that can be used, in pixels of the display.
pub fn targets(state: &UiState, width: u32, height: u32) -> Vec<(Target, Rect)> {
    let mut ui = Ui::new(None, state, width, height);
    ui.screen(state);
    ui.targets
}

/// Draws everything. Returns what can go on from there with [Live::update], if there is something.
pub fn draw(renderer: &mut Renderer, state: &UiState, width: u32, height: u32) -> Result<Option<Live>, RenderError> {
    let mut ui = Ui::new(Some(renderer), state, width, height);
    ui.screen(state);
    ui.error.map_or(Ok(ui.live), Err)
}

/// Parts of a screen that change often, so that the rest can be left alone
pub enum Live {
    Spinner(Spinner),
    Keyboard(Keyboard),
}

impl Live {
    /// Goes from the state that is shown to the next. Returns false if that takes drawing everything.
    pub fn update(&self, renderer: &mut Renderer, shown: &UiState, next: &UiState, width: u32, height: u32) -> Result<bool, RenderError> {
        match self {
            Self::Spinner(spinner) if shown.differs_only_in_tick(next) => {
                spinner.turn(renderer, next.tick);
                Ok(true)
            }
            Self::Spinner(_) => Ok(false),
            Self::Keyboard(keyboard) => keyboard.update(renderer, shown, next, width, height),
        }
    }
}

/// What is below the name field and below the keys of [Screen::RenamePhone].
pub struct Keyboard {
    bar: SavedRegion,
    panel: SavedRegion,
}

impl Keyboard {
    fn update(&self, renderer: &mut Renderer, shown: &UiState, next: &UiState, width: u32, height: u32) -> Result<bool, RenderError> {
        let (Screen::RenamePhone(old), Screen::RenamePhone(new)) = (&shown.screen, &next.screen) else {
            return Ok(false);
        };
        if (shown.night, shown.right_hand_drive) != (next.night, next.right_hand_drive) {
            return Ok(false);
        }

        let mut ui = Ui::new(Some(renderer), next, width, height);
        let pressed_in_bar = |state: &UiState| {
            state
                .pressed
                .filter(|target| matches!(target, Target::Back | Target::ClearText))
        };
        if (&old.text, &old.bluetooth_name, pressed_in_bar(shown)) != (&new.text, &new.bluetooth_name, pressed_in_bar(next)) {
            ui.draw(|renderer| {
                renderer.restore_region(&self.bar);
                Ok(())
            });
            ui.name_field(new);
        }

        let (old, new) = (ui.keys(old, shown.pressed), ui.keys(new, next.pressed));
        let is_same_layout = old.len() == new.len() && old.iter().zip(&new).all(|(old, new)| old.rect == new.rect);
        if !is_same_layout {
            ui.draw(|renderer| {
                renderer.restore_region(&self.panel);
                Ok(())
            });
        }
        for (i, key) in new.iter().enumerate() {
            if is_same_layout {
                if old[i] == *key {
                    continue;
                }
                let rect = ui.snap(key.rect);
                ui.draw(|renderer| {
                    renderer.restore_part(&self.panel, rect);
                    Ok(())
                });
            }
            ui.key(key);
        }
        ui.error.map_or(Ok(true), Err)
    }
}

pub struct Spinner {
    x: f32,
    y: f32,
    radius: f32,
    color: Color,
    below: SavedRegion,
}

impl Spinner {
    const SPOKES: u8 = 8;

    fn new(renderer: &Renderer, x: f32, y: f32, radius: f32, color: Color) -> Self {
        let reach = radius * 1.1 + 1.0;
        Self {
            x,
            y,
            radius,
            color,
            below: renderer.save_region(Rect::new(x, y, 0.0, 0.0).outset(reach)),
        }
    }

    fn turn(&self, renderer: &mut Renderer, tick: u8) {
        renderer.restore_region(&self.below);
        for spoke in 0..Self::SPOKES {
            let angle = (f32::from(spoke) / f32::from(Self::SPOKES) - 0.25) * std::f32::consts::TAU;
            let age = (tick % Self::SPOKES + Self::SPOKES - spoke) % Self::SPOKES;
            let at = |distance: f32| {
                (
                    self.x + angle.cos() * self.radius * distance,
                    self.y + angle.sin() * self.radius * distance,
                )
            };
            renderer.draw_line(at(0.5), at(1.0), self.radius * 0.2, self.color.alpha(0.92 - f32::from(age) * 0.1));
        }
    }
}

struct Ui<'a> {
    /// Without it, only the buttons are found.
    renderer: Option<&'a mut Renderer>,
    theme: &'static Theme,
    right_hand_drive: bool,
    pressed: Option<Target>,
    tick: u8,
    /// Pixels per unit of the design
    scale: f32,
    /// Size of the display in units of the design. One of them is that of the design, the other one is not smaller.
    width: f32,
    height: f32,

    targets: Vec<(Target, Rect)>,
    live: Option<Live>,
    error: Option<RenderError>,
}

#[derive(PartialEq)]
struct Key {
    target: Target,
    rect: Rect,
    face: KeyFace,
    is_pressed: bool,
}

#[derive(PartialEq)]
enum KeyFace {
    Character(char),
    Word(&'static str),
    Shift(Shift),
    Backspace,
}

#[derive(Clone, Copy)]
struct Text {
    font: &'static str,
    size: f32,
    color: Color,
    align: TextAlign,
    max_width: Option<f32>,
}

impl Text {
    const fn new(font: &'static str, size: f32, color: Color) -> Self {
        Self {
            font,
            size,
            color,
            align: TextAlign::Left,
            max_width: None,
        }
    }

    const fn centered(self) -> Self {
        Self {
            align: TextAlign::Center,
            ..self
        }
    }

    const fn right(self) -> Self {
        Self {
            align: TextAlign::Right,
            ..self
        }
    }

    const fn max_width(self, width: f32) -> Self {
        Self {
            max_width: Some(width),
            ..self
        }
    }
}

struct Capsule<'a> {
    target: Target,
    rect: Rect,
    label: &'a str,
    size: f32,
    /// Glass if there is none
    color: Option<Color>,
    text: Color,
    back: bool,
    enabled: bool,
}

impl<'a> Ui<'a> {
    fn new(renderer: Option<&'a mut Renderer>, state: &UiState, width: u32, height: u32) -> Self {
        let (width, height) = (width as f32, height as f32);
        let scale = (width / DESIGN_WIDTH).min(height / DESIGN_HEIGHT);
        // The car shows the first frame from the cache, whatever the time of day
        let is_welcome = matches!(state.screen, Screen::WaitingForConnection { .. });
        Self {
            renderer,
            theme: if state.night || is_welcome { &NIGHT } else { &DAY },
            right_hand_drive: state.right_hand_drive,
            pressed: state.pressed,
            tick: state.tick,
            scale,
            width: width / scale,
            height: height / scale,
            targets: Vec::new(),
            live: None,
            error: None,
        }
    }

    fn screen(&mut self, state: &UiState) {
        self.backdrop();
        match &state.screen {
            Screen::WaitingForConnection { bt_name } => self.waiting(bt_name.as_deref()),
            Screen::Main(main) => self.main(main),
            Screen::Pair { bt_name } => self.pair(bt_name),
            Screen::Pin { device, passkey } => self.pin(device, *passkey),
            Screen::Connecting {
                device,
                phase,
                user_initiated,
            } => self.connecting(device, *phase, *user_initiated),
            Screen::PhoneDetail(phone) => self.phone_detail(phone),
            Screen::RenamePhone(view) => self.rename(view),
            Screen::ConfirmDelete {
                behind,
                device,
                is_connected,
            } => {
                self.phone_detail(behind);
                let message = match is_connected {
                    true => ["CarPlay will stop now. To use this phone", "here again, you will need to pair it."],
                    false => ["To use this phone here again, you will", "need to pair it with a new code."],
                };
                self.sheet(&format!("Delete {device}?"), message, "Delete");
            }
            Screen::ConfirmReboot { behind } => {
                self.main(behind);
                let message = ["CarPlay will stop until CatPlay is back.", "Your paired phones are kept."];
                self.sheet("Reboot CatPlay?", message, "Reboot");
            }
            Screen::Rebooting => self.rebooting(),
        }
    }

    // Screens

    fn waiting(&mut self, bt_name: Option<&str>) {
        let (center, top) = (self.width / 2.0, self.extra_height() / 2.0);
        self.app_icon(center - 64.0, top + 150.0, 128.0);
        self.text("CatPlay", center, top + 362.0, Text::new(BOLD, 52.0, self.theme.text).centered());
        let secondary = Text::new(REGULAR, 28.0, self.theme.secondary)
            .centered()
            .max_width(self.width - 2.0 * MARGIN);
        self.text("Waiting for iPhone…", center, top + 412.0, secondary);
        if let Some(bt_name) = bt_name {
            self.text(&how_to_pair(bt_name), center, top + 492.0, secondary);
            self.target(Target::Welcome, Rect::new(0.0, 0.0, self.width, self.height), true);
        }
    }

    fn main(&mut self, main: &MainView) {
        self.title("CatPlay");
        let car_play = Rect::new(self.width - 248.0, 24.0, 216.0, 76.0);
        self.capsule(Capsule {
            back: true,
            enabled: main.connected.is_some(),
            ..Capsule::glass(Target::CarPlay, self.mirror(car_play), "CarPlay", 28.0, self.theme)
        });
        let car_menu = Rect::new(self.width - 452.0, 24.0, 188.0, 76.0);
        self.capsule(Capsule::glass(
            Target::CarMenu,
            self.mirror(car_menu),
            &main.car_menu,
            28.0,
            self.theme,
        ));

        // Taller displays get taller rows, and are filled from the middle once those are tall enough
        const ROWS: f32 = MainView::ROWS as f32;
        let row = ROW + (self.extra_height() / ROWS).min(ROW / 2.0);
        let top = HEADER + (self.extra_height() - (row - ROW) * ROWS) / 2.0;
        let actions = Rect::new(MARGIN, top, 376.0 + self.extra_width() / 3.0, row);
        let list_x = actions.x + actions.w + 48.0;
        let list = Rect::new(list_x, top, self.width - list_x - MARGIN, ROWS * row);

        // Rebooting is a group of its own at the bottom, away from what is needed more often
        let subtitle = main.connected.as_deref().unwrap_or("No phone connected");
        for (slot, group, target, icon, label, subtitle, enabled) in [
            (0, (true, false), Target::PairNewPhone, Icon::PLUS, "Pair New Phone", None, true),
            (
                1,
                (false, true),
                Target::Disconnect,
                Icon::DISCONNECT,
                "Disconnect",
                Some(subtitle),
                main.connected.is_some(),
            ),
            (3, (true, true), Target::Reboot, Icon::REBOOT, "Reboot CatPlay", None, true),
        ] {
            let rect = self.mirror(Rect::new(actions.x, top + slot as f32 * row, actions.w, row));
            self.action(target, rect, group, icon, label, subtitle, enabled);
        }

        if main.phones.is_empty() {
            self.no_phones(self.mirror(list));
        }
        let is_paged = main.pages > 1;
        let row_width = if is_paged { list.w - 78.0 - GAP } else { list.w };
        for (i, phone) in main.phones.iter().enumerate() {
            let rect = self.mirror(Rect::new(list.x, top + i as f32 * row, row_width, row));
            self.phone(phone, main.phones.get(i + 1), rect, i == 0);
        }
        if is_paged {
            self.pager(main, Rect::new(list.x + list.w - 78.0, top, 78.0, list.h));
        }
    }

    /// Fills a row of a group. `(is_first, is_last)` tells which of its corners are round.
    fn group_row(&mut self, rect: Rect, (is_first, is_last): (bool, bool), color: Color) {
        let radius = |is_round| if is_round { CORNER } else { 0.0 };
        let (top, bottom) = (radius(is_first), radius(is_last));
        self.tile(rect, [top, top, bottom, bottom], color);
    }

    /// Separates a row from the next one, from `x` on.
    fn divider(&mut self, rect: Rect, x: f32) {
        let line = self.scale.round().max(1.0) / self.scale;
        let rect = Rect::new(x, rect.y + rect.h - line, rect.x + rect.w - x, line);
        self.tile(rect, [0.0; 4], self.theme.chip);
    }

    #[allow(clippy::too_many_arguments)]
    fn action(&mut self, target: Target, rect: Rect, group: (bool, bool), icon: Icon, label: &str, subtitle: Option<&str>, enabled: bool) {
        let pressed = self.target(target, rect, enabled);
        self.group_row(rect, group, if pressed { self.theme.tile_pressed } else { self.theme.tile });
        // Beside a highlight it would look like a part of that, and make its edge uneven
        let is_beside_pressed = matches!(self.pressed, Some(Target::PairNewPhone | Target::Disconnect));
        if !group.1 && !is_beside_pressed {
            self.divider(rect, rect.x + 96.0);
        }
        self.fade(enabled);
        let middle = rect.y + rect.h / 2.0;
        self.icon(icon, rect.x + 28.0, middle - 22.0, 44.0, self.theme.text);

        let title = Text::new(SEMIBOLD, 30.0, self.theme.text).max_width(rect.w - 120.0);
        let baseline = if subtitle.is_some() { middle - 5.0 } else { middle + 11.0 };
        self.text(label, rect.x + 96.0, baseline, title);
        if let Some(subtitle) = subtitle {
            let style = Text::new(REGULAR, 24.0, self.theme.secondary).max_width(rect.w - 120.0);
            self.text(subtitle, rect.x + 96.0, middle + 29.0, style);
        }
        self.fade(true);
    }

    fn no_phones(&mut self, rect: Rect) {
        self.tile(rect, [CORNER; 4], self.theme.tile);
        let (center, middle) = (rect.x + rect.w / 2.0, rect.y + rect.h / 2.0);
        let title = Text::new(BOLD, 36.0, self.theme.text).centered();
        self.text("No Paired Phones", center, middle - 4.0, title);
        let hint = Text::new(REGULAR, 26.0, self.theme.secondary).centered();
        self.text("Pair a phone to use CarPlay in this car.", center, middle + 38.0, hint);
    }

    /// The iPhone itself, and on the driver's side the button that leads to [Self::phone_detail].
    fn phone(&mut self, phone: &PhoneRow, next: Option<&PhoneRow>, rect: Rect, is_first: bool) {
        const INFO: f32 = 112.0;

        let theme = self.theme;
        let is_connected = phone.status == PhoneRowStatus::Connected;
        let color = |pressed| match (pressed, is_connected) {
            (true, _) => theme.tile_pressed,
            (false, true) => theme.tile_active,
            (false, false) => theme.tile,
        };
        let radius = |is_round| if is_round { CORNER } else { 0.0 };
        let (top, bottom) = (radius(is_first), radius(next.is_none()));
        let (left, right) = ([top, 0.0, 0.0, bottom], [0.0, top, bottom, 0.0]);
        let ((row_x, row_corners), (info_x, info_corners)) = match self.right_hand_drive {
            true => ((rect.x, left), (rect.x + rect.w - INFO, right)),
            false => ((rect.x + INFO, right), (rect.x, left)),
        };
        let middle = rect.y + rect.h / 2.0;

        let row = Rect::new(row_x, rect.y, rect.w - INFO, rect.h);
        let pressed = self.target(Target::Phone(phone.mac), row, true);
        self.tile(row, row_corners, color(pressed));
        let info = Rect::new(info_x, rect.y, INFO, rect.h);
        let pressed = self.target(Target::PhoneInfo(phone.mac), info, true);
        self.tile(info, info_corners, color(pressed));
        if let Some(next) = next {
            // Beside a highlight it would look like a part of that, and make its edge uneven
            let pressed = self.pressed;
            let is_plain = |target: fn(MacAddr6) -> Target| {
                [phone, next]
                    .iter()
                    .all(|phone| phone.status != PhoneRowStatus::Connected && pressed != Some(target(phone.mac)))
            };
            if is_plain(Target::Phone) {
                self.divider(row, row.x + 96.0);
            }
            if self.right_hand_drive && is_plain(Target::PhoneInfo) {
                self.divider(info, info.x);
            }
        }

        let center = info.x + INFO / 2.0;
        self.icon(Icon::INFO, center - 24.0, middle - 24.0, 48.0, theme.text);
        self.circle(center, middle - 8.6, 2.5, theme.text);

        self.icon(Icon::PHONE, row.x + 24.0, middle - 26.0, 52.0, theme.text);
        let end = if is_connected { 80.0 } else { 20.0 };
        let name = Text::new(SEMIBOLD, 32.0, theme.text).max_width(row.w - 96.0 - end);
        self.text(&phone.name, row.x + 96.0, middle - 5.0, name);
        let (status, color) = match phone.status {
            PhoneRowStatus::Connected => ("Connected", theme.green),
            PhoneRowStatus::Disconnected => ("Disconnected", theme.secondary),
            PhoneRowStatus::Paired => ("Paired", theme.secondary),
        };
        self.text(status, row.x + 96.0, middle + 30.0, Text::new(REGULAR, 25.0, color));
        if is_connected {
            let right = row.x + row.w - if self.right_hand_drive { 0.0 } else { 24.0 };
            self.circle(right - 32.0, middle, 24.0, theme.green);
            self.icon(Icon::CHECK, right - 50.0, middle - 18.0, 36.0, theme.check);
        }
    }

    fn pager(&mut self, main: &MainView, rect: Rect) {
        let height = (rect.h - GAP) / 2.0;
        for (target, icon, y, enabled) in [
            (Target::PreviousPage, Icon::UP, rect.y, main.page > 0),
            (Target::NextPage, Icon::DOWN, rect.y + height + GAP, main.page + 1 < main.pages),
        ] {
            let rect = self.mirror(Rect::new(rect.x, y, rect.w, height));
            let pressed = self.target(target, rect, enabled);
            self.fade(enabled);
            self.tile(rect, [CORNER; 4], if pressed { self.theme.tile_pressed } else { self.theme.tile });
            self.icon(icon, rect.x + 18.0, y + height / 2.0 - 21.0, 42.0, self.theme.text);
            self.fade(true);
        }
    }

    fn phone_detail(&mut self, phone: &PhoneDetail) {
        const ROW: f32 = 100.0;
        const BASELINE: f32 = 61.0;

        let theme = self.theme;
        self.back_button();
        let title = Text::new(BOLD, 36.0, theme.text)
            .centered()
            .max_width(self.width - 2.0 * (MARGIN + BACK + GAP));
        self.text(&phone.name, self.width / 2.0, 75.0, title);

        let row = |y| Rect::new(MARGIN, y, self.width - 2.0 * MARGIN, ROW);
        let (name, delete) = (row(HEADER), row(HEADER + 160.0));
        let (left, right) = (name.x + 32.0, name.x + name.w - 70.0);

        let pressed = self.target(Target::RenamePhone, name, true);
        self.group_row(name, (true, true), if pressed { theme.tile_pressed } else { theme.tile });
        self.text("Name", left, name.y + BASELINE, Text::new(SEMIBOLD, 32.0, theme.text));
        let value = Text::new(REGULAR, 32.0, theme.secondary)
            .right()
            .max_width(name.w - 260.0);
        self.text(&phone.name, right, name.y + BASELINE, value);
        self.icon(Icon::FORWARD, right + 10.0, name.y + ROW / 2.0 - 17.0, 34.0, theme.secondary);
        if let Some(bluetooth_name) = &phone.bluetooth_name {
            let caption = Text::new(REGULAR, 25.0, theme.secondary).max_width(name.w - 64.0);
            self.text(&format!("Bluetooth name: {bluetooth_name}"), left, name.y + ROW + 36.0, caption);
        }

        let pressed = self.target(Target::DeletePhone, delete, true);
        self.group_row(delete, (true, true), if pressed { theme.tile_pressed } else { theme.tile });
        self.text("Delete Phone", left, delete.y + BASELINE, Text::new(SEMIBOLD, 32.0, theme.red));
    }

    /// Laid out like CarPlay's own search screen. Only the buttons at the top change sides with the driver.
    fn rename(&mut self, view: &RenameView) {
        let panel = self.key_panel();
        // Ends above the edge of the panel
        let bar = self.save(Rect::new(0.0, 0.0, self.width, panel.y - 4.0));
        self.name_field(view);
        self.glass(panel, 45.0, self.theme.glass);
        let below_keys = self.save(panel);
        for key in self.keys(view, self.pressed) {
            // A tap between two keys goes to the nearer one
            self.target(key.target, key.rect.outset(KEY_GAP / 2.0), true);
            self.key(&key);
        }
        if let (Some(bar), Some(panel)) = (bar, below_keys) {
            self.live = Some(Live::Keyboard(Keyboard { bar, panel }));
        }
    }

    fn name_field(&mut self, view: &RenameView) {
        const EDGE: f32 = 16.0;
        const HEIGHT: f32 = 84.0;
        const CANCEL: f32 = 180.0;

        let theme = self.theme;
        let cancel = self.mirror(Rect::new(self.width - EDGE - CANCEL, EDGE, CANCEL, HEIGHT));
        self.capsule(Capsule::glass(Target::Back, cancel, "Cancel", 28.0, theme));

        let field = self.mirror(Rect::new(EDGE, EDGE, self.width - 3.0 * EDGE - CANCEL, HEIGHT));
        self.glass(field, HEIGHT / 2.0, theme.glass);
        let clear = Rect::new(field.x + field.w - HEIGHT, field.y, HEIGHT, HEIGHT);
        let (x, middle) = (field.x + 34.0, field.y + HEIGHT / 2.0);
        let room = clear.x - x - 12.0;
        let style = Text::new(MEDIUM, 34.0, theme.text);
        let mut caret = x;
        if view.text.is_empty() {
            if let Some(name) = &view.bluetooth_name {
                let placeholder = Text::new(REGULAR, 34.0, theme.text.alpha(0.42)).max_width(room);
                self.text(name, x + 8.0, middle + 12.0, placeholder);
            }
        } else {
            let text = self.end_of(&view.text, style, room);
            self.text(&text, x, middle + 12.0, style);
            caret += self.measure(&text, style) + 3.0;
            let pressed = self.target(Target::ClearText, clear.outset(8.0), true);
            let center = clear.x + HEIGHT / 2.0;
            self.circle(center, middle, 21.0, if pressed { theme.tile_pressed } else { theme.tile_active });
            self.icon(Icon::CLEAR, center - 15.0, middle - 15.0, 30.0, theme.text);
        }
        self.tile(Rect::new(caret, field.y + 21.0, 3.0, HEIGHT - 42.0), [1.5; 4], theme.blue);

        self.text("Rename Phone", 42.0, 139.0, Text::new(SEMIBOLD, 26.0, theme.text));
        let hint = match &view.bluetooth_name {
            _ if view.text.chars().count() >= RenameView::MAX_LENGTH => {
                format!("Names can have up to {} characters.", RenameView::MAX_LENGTH)
            }
            _ if view.text.trim().is_empty() => "Leave empty to use the Bluetooth name.".into(),
            Some(name) => format!("Bluetooth name: {name}"),
            None => return,
        };
        let style = Text::new(REGULAR, 24.0, theme.secondary)
            .right()
            .max_width(self.width - 364.0);
        self.text(&hint, self.width - 42.0, 139.0, style);
    }

    fn key_panel(&self) -> Rect {
        let key = 99.0 + (self.extra_height() / 4.0).min(50.0);
        let height = 4.0 * key + 3.0 * KEY_GAP + 2.0 * KEY_INSET;
        Rect::new(16.0, self.height - 16.0 - height, self.width - 32.0, height)
    }

    /// The keys of a layer, on a grid of ten columns.
    fn keys(&self, view: &RenameView, pressed: Option<Target>) -> Vec<Key> {
        let panel = self.key_panel();
        let pitch = (panel.w - 2.0 * KEY_INSET + KEY_GAP) / 10.0;
        let line = (panel.h - 2.0 * KEY_INSET + KEY_GAP) / 4.0;
        let key = |target, face, row: usize, column: f32, columns: f32| Key {
            target,
            rect: Rect::new(
                panel.x + KEY_INSET + column * pitch,
                panel.y + KEY_INSET + row as f32 * line,
                columns * pitch - KEY_GAP,
                line - KEY_GAP,
            ),
            face,
            is_pressed: pressed == Some(target),
        };

        let is_upper = view.layer == KeyLayer::Letters && view.shift != Shift::Off;
        let mut keys = Vec::new();
        for (row, characters) in view.layer.rows().into_iter().enumerate() {
            let count = characters.chars().count() as f32;
            // The keys of the last row share what the two beside them leave
            let width = if row == 2 { 7.0 / count } else { 1.0 };
            let start = (10.0 - count * width) / 2.0;
            for (i, character) in characters.chars().enumerate() {
                let shown = if is_upper { character.to_ascii_uppercase() } else { character };
                let column = start + i as f32 * width;
                keys.push(key(Target::Key(character), KeyFace::Character(shown), row, column, width));
            }
        }
        let switch = |layer, label| (Target::KeyLayer(layer), KeyFace::Word(label));
        let (beside, other) = match view.layer {
            KeyLayer::Letters => ((Target::Shift, KeyFace::Shift(view.shift)), switch(KeyLayer::Numbers, "123")),
            KeyLayer::Numbers => (switch(KeyLayer::Symbols, "#+="), switch(KeyLayer::Letters, "ABC")),
            KeyLayer::Symbols => (switch(KeyLayer::Numbers, "123"), switch(KeyLayer::Letters, "ABC")),
        };
        keys.push(key(beside.0, beside.1, 2, 0.0, 1.5));
        keys.push(key(Target::Backspace, KeyFace::Backspace, 2, 8.5, 1.5));
        keys.push(key(other.0, other.1, 3, 0.0, 2.0));
        keys.push(key(Target::Key(' '), KeyFace::Word("space"), 3, 2.0, 6.0));
        keys.push(key(Target::SaveName, KeyFace::Word("done"), 3, 8.0, 2.0));
        keys
    }

    fn key(&mut self, key: &Key) {
        let theme = self.theme;
        let is_lit = matches!(key.face, KeyFace::Shift(Shift::On | Shift::Locked));
        let (fill, ink, press) = match key.target {
            _ if is_lit => (theme.text.alpha(0.9), theme.backdrop[1], Some(Color::rgb(0).alpha(0.18))),
            Target::SaveName => (theme.blue, Color::WHITE, Some(Color::WHITE.alpha(0.22))),
            _ if key.is_pressed => (theme.tile_pressed, theme.text, None),
            _ => (theme.tile_active, theme.text, None),
        };
        self.tile(key.rect, [28.0; 4], fill);
        if let Some(press) = press.filter(|_| key.is_pressed) {
            self.tile(key.rect, [28.0; 4], press);
        }

        let (center, middle) = (key.rect.x + key.rect.w / 2.0, key.rect.y + key.rect.h / 2.0);
        match key.face {
            KeyFace::Character(character) => {
                // Marks that are hardly more than a dot are drawn larger, or they are lost at arm's length
                let (font, size, baseline) = match character {
                    '\'' | '"' => (SEMIBOLD, 50.0, 24.0),
                    '.' | ',' | '•' => (SEMIBOLD, 50.0, 12.0),
                    '_' => (SEMIBOLD, 44.0, 6.0),
                    '-' | ':' | ';' | '~' => (SEMIBOLD, 44.0, 14.0),
                    _ => (MEDIUM, 38.0, 13.0),
                };
                let text = character.encode_utf8(&mut [0; 4]).to_string();
                self.text(&text, center, middle + baseline, Text::new(font, size, ink).centered());
            }
            KeyFace::Word(word) => {
                let font = if key.target == Target::SaveName { SEMIBOLD } else { MEDIUM };
                self.text(word, center, middle + 10.0, Text::new(font, 30.0, ink).centered());
            }
            KeyFace::Shift(shift) => {
                let (x, y) = (center - 22.0, middle - 23.0);
                if shift != Shift::Off {
                    self.icon(Icon::SHIFT_FILLED, x, y, 44.0, ink);
                }
                self.icon(Icon::SHIFT, x, y, 44.0, ink);
                if shift == Shift::Locked {
                    self.icon(Icon::CAPS_LOCK, x, y, 44.0, ink);
                }
            }
            KeyFace::Backspace => self.icon(Icon::BACKSPACE, center - 23.0, middle - 23.0, 46.0, ink),
        }
    }

    fn sheet(&mut self, title: &str, message: [&str; 2], confirm: &str) {
        let theme = self.theme;
        self.tile(Rect::new(0.0, 0.0, self.width, self.height), [0.0; 4], theme.dim);
        self.targets.clear();

        let sheet = Rect::new((self.width - 720.0) / 2.0, 166.0 + self.extra_height() / 2.0, 720.0, 348.0);
        self.glass(sheet, 48.0, theme.sheet);
        let center = self.width / 2.0;
        let title_style = Text::new(BOLD, 38.0, theme.text)
            .centered()
            .max_width(sheet.w - 80.0);
        self.text(title, center, sheet.y + 78.0, title_style);
        for (i, line) in message.into_iter().enumerate() {
            let style = Text::new(REGULAR, 27.0, theme.secondary).centered();
            self.text(line, center, sheet.y + 128.0 + i as f32 * 36.0, style);
        }

        let button = |x: f32| Rect::new(sheet.x + x, sheet.y + sheet.h - 128.0, 316.0, 96.0);
        self.capsule(Capsule {
            color: Some(theme.plain_button),
            ..Capsule::glass(Target::CancelSheet, self.mirror(button(32.0)), "Cancel", 31.0, theme)
        });
        self.capsule(Capsule {
            color: Some(theme.red_button),
            text: Color::WHITE,
            ..Capsule::glass(Target::ConfirmSheet, self.mirror(button(372.0)), confirm, 31.0, theme)
        });
    }

    /// Returns the top of the content.
    fn pairing_card(&mut self) -> f32 {
        self.title("Pair New Phone");
        let card = Rect::new(MARGIN, HEADER, self.width - 2.0 * MARGIN, self.height - HEADER - MARGIN);
        self.tile(card, [36.0; 4], self.theme.tile);
        card.y + self.extra_height() / 2.0
    }

    fn pair(&mut self, bt_name: &str) {
        let theme = self.theme;
        let y = self.pairing_card();
        self.back_button();

        let center = self.width / 2.0;
        let max_width = self.width - 4.0 * MARGIN;
        self.circle(center, y + 90.0, 48.0, theme.blue);
        self.icon(Icon::BLUETOOTH, center - 29.0, y + 61.0, 58.0, Color::WHITE);
        let caption = Text::new(REGULAR, 28.0, theme.secondary).centered();
        self.text("Discoverable as", center, y + 188.0, caption);
        let name = Text::new(BOLD, 72.0, theme.text)
            .centered()
            .max_width(max_width);
        self.text(bt_name, center, y + 262.0, name);
        let hint = Text::new(REGULAR, 28.0, theme.text)
            .centered()
            .max_width(max_width);
        self.text(&how_to_pair(bt_name), center, y + 322.0, hint);
        self.progress("Waiting for a phone", 26.0, 17.0, y + 416.0);
    }

    fn pin(&mut self, device: &str, passkey: u32) {
        const BUTTON: f32 = 400.0;

        let theme = self.theme;
        let y = self.pairing_card();
        let center = self.width / 2.0;
        let title = Text::new(SEMIBOLD, 36.0, theme.text)
            .centered()
            .max_width(self.width - 4.0 * MARGIN);
        self.text(&format!("{device} wants to pair"), center, y + 84.0, title);
        let digits = Text::new(BOLD, 116.0, theme.text).centered();
        self.text(&format_passkey(passkey), center, y + 214.0, digits);
        let hint = Text::new(REGULAR, 28.0, theme.secondary).centered();
        self.text("Check that the iPhone shows the same code.", center, y + 276.0, hint);

        let button = |x: f32| Rect::new(x, y + 340.0, BUTTON, 104.0);
        self.capsule(Capsule {
            color: Some(theme.plain_button),
            ..Capsule::glass(
                Target::RejectPin,
                self.mirror(button(center - BUTTON - 12.0)),
                "Cancel",
                32.0,
                theme,
            )
        });
        self.capsule(Capsule {
            color: Some(theme.blue),
            text: Color::WHITE,
            ..Capsule::glass(
                Target::AcceptPin,
                self.mirror(button(center + 12.0)),
                "Accept & Connect",
                32.0,
                theme,
            )
        });
    }

    fn connecting(&mut self, device: &str, phase: ConnectPhase, user_initiated: bool) {
        let theme = self.theme;
        let (center, top) = (self.width / 2.0, self.extra_height() / 2.0);
        self.icon(Icon::PHONE_LARGE, center - 52.0, top + 78.0, 104.0, theme.text);
        let caption = Text::new(REGULAR, 30.0, theme.secondary).centered();
        let title = if user_initiated { "Switching to" } else { "Connecting to" };
        self.text(title, center, top + 238.0, caption);
        let name = Text::new(BOLD, 66.0, theme.text)
            .centered()
            .max_width(self.width - 164.0);
        self.text(device, center, top + 312.0, name);
        let phase = match phase {
            ConnectPhase::Pairing => "Pairing",
            ConnectPhase::Bluetooth => "Connecting",
            ConnectPhase::Wifi => "Joining Wi-Fi",
            ConnectPhase::CarPlay => "Starting CarPlay",
        };
        self.progress(phase, 30.0, 19.0, top + 391.0);
        if user_initiated {
            let rect = Rect::new(center - 150.0, top + 474.0, 300.0, 92.0);
            self.capsule(Capsule::glass(Target::CancelConnecting, rect, "Cancel", 30.0, theme));
        }
    }

    fn rebooting(&mut self) {
        let (center, top) = (self.width / 2.0, self.extra_height() / 2.0);
        self.app_icon(center - 64.0, top + 150.0, 128.0);
        let title = Text::new(BOLD, 52.0, self.theme.text).centered();
        self.text("Rebooting CatPlay", center, top + 362.0, title);
        let message = Text::new(REGULAR, 28.0, self.theme.secondary).centered();
        self.text("CarPlay will come back by itself.", center, top + 412.0, message);
        self.spinner(center, top + 486.0, 26.0);
    }

    // Parts of screens

    fn title(&mut self, title: &str) {
        let style = Text::new(BOLD, 36.0, self.theme.text);
        let rect = Rect::new(MARGIN, 30.0, 82.0 + self.measure(title, style), 64.0);
        let x = self.mirror(rect).x;
        self.app_icon(x, 30.0, 64.0);
        self.text(title, x + 82.0, 75.0, style);
    }

    /// Leads to the screen before, from the driver's side.
    fn back_button(&mut self) {
        let rect = self.mirror(Rect::new(self.width - MARGIN - BACK, 24.0, BACK, BACK));
        let pressed = self.target(Target::Back, rect.outset(12.0), true);
        self.glass(rect, BACK / 2.0, if pressed { self.theme.glass_pressed } else { self.theme.glass });
        self.icon(Icon::BACK, rect.x + 19.0, rect.y + 19.0, 38.0, self.theme.text);
    }

    fn capsule(&mut self, capsule: Capsule) {
        const CHEVRON: f32 = 34.0;

        let Capsule { target, rect, size, .. } = capsule;
        let pressed = self.target(target, rect, capsule.enabled);
        self.fade(capsule.enabled);
        let glass = if pressed { self.theme.glass_pressed } else { self.theme.glass };
        self.glass(rect, rect.h / 2.0, capsule.color.unwrap_or(glass));
        if pressed && capsule.color.is_some() {
            self.tile(rect, [rect.h / 2.0; 4], Color::WHITE.alpha(0.22));
        }

        let style = Text::new(SEMIBOLD, size, capsule.text);
        let indent = if capsule.back { CHEVRON } else { 0.0 };
        let x = rect.x + (rect.w - self.measure(capsule.label, style) - indent) / 2.0;
        let middle = rect.y + rect.h / 2.0;
        if capsule.back {
            self.icon(Icon::BACK, x - 8.0, middle - 17.0, CHEVRON, capsule.text);
        }
        self.text(capsule.label, x + indent, middle + size * 0.355, style);
        self.fade(true);
    }

    fn glass(&mut self, rect: Rect, radius: f32, fill: Color) {
        let theme = self.theme;
        self.tile(rect, [radius; 4], fill);
        let (rect, radius, line) = (self.snap(rect), radius * self.scale, self.scale.round().max(1.0));
        let [top, middle, bottom] = theme.specular;
        self.draw(|renderer| {
            renderer.stroke_round_rect(rect.outset(line), [radius + line; 4], line, &Fill::Solid(theme.edge));
            let light = [(0.0, top), (0.5, middle), (1.0, bottom)];
            renderer.stroke_round_rect(rect, [radius; 4], line, &Fill::Vertical(&light));
            Ok(())
        });
    }

    /// A spinner with a label, centered as a pair.
    fn progress(&mut self, label: &str, size: f32, radius: f32, baseline: f32) {
        let style = Text::new(REGULAR, size, self.theme.secondary).centered();
        let (center, width) = (self.width / 2.0, self.measure(label, style));
        self.spinner(center - width / 2.0 - radius + 5.0, baseline - size * 0.355, radius);
        self.text(label, center + radius + 1.0, baseline, style);
    }

    fn spinner(&mut self, x: f32, y: f32, radius: f32) {
        let (x, y, radius) = (x * self.scale, y * self.scale, radius * self.scale);
        let (tick, color) = (self.tick, self.theme.spinner);
        if let Some(renderer) = self.renderer.as_mut() {
            let spinner = Spinner::new(renderer, x, y, radius, color);
            spinner.turn(renderer, tick);
            self.live = Some(Live::Spinner(spinner));
        }
    }

    fn app_icon(&mut self, x: f32, y: f32, size: f32) {
        let rect = self.snap(Rect::new(x, y, size, size));
        let radius = rect.w * 27.0 / 120.0;
        let line = self.scale.round().max(1.0);
        self.draw(|renderer| {
            let id = assets::load_app_icon(renderer, rect.w as u32)?;
            renderer.draw_image(id, rect.x as i32, rect.y as i32, rect.w as u32, radius)?;
            let light = [(0.0, 0.45), (0.35, 0.06), (0.8, 0.05), (1.0, 0.24)].map(|(at, alpha)| (at, Color::WHITE.alpha(alpha)));
            renderer.stroke_round_rect(rect, [radius; 4], line, &Fill::Vertical(&light));
            Ok(())
        });
    }

    // Drawing in units of the design

    fn extra_width(&self) -> f32 {
        self.width - DESIGN_WIDTH
    }

    fn extra_height(&self) -> f32 {
        self.height - DESIGN_HEIGHT
    }

    /// Swaps the sides in cars with the driver on the left.
    fn mirror(&self, rect: Rect) -> Rect {
        match self.right_hand_drive {
            true => rect,
            false => Rect {
                x: self.width - rect.x - rect.w,
                ..rect
            },
        }
    }

    /// Converts to whole pixels of the display, which makes straight edges sharp.
    fn snap(&self, rect: Rect) -> Rect {
        let (x, y) = ((rect.x * self.scale).round(), (rect.y * self.scale).round());
        let (right, bottom) = (((rect.x + rect.w) * self.scale).round(), ((rect.y + rect.h) * self.scale).round());
        Rect::new(x, y, right - x, bottom - y)
    }

    /// Adds a button. Returns true if it is held down.
    fn target(&mut self, target: Target, rect: Rect, enabled: bool) -> bool {
        if enabled {
            self.targets.push((target, self.snap(rect)));
        }
        enabled && self.pressed == Some(target)
    }

    fn draw(&mut self, draw: impl FnOnce(&mut Renderer) -> Result<(), RenderError>) {
        if let Some(renderer) = self.renderer.as_mut()
            && let Err(err) = draw(renderer)
        {
            self.error.get_or_insert(err);
        }
    }

    fn fade(&mut self, enabled: bool) {
        self.draw(|renderer| {
            renderer.set_opacity(if enabled { 1.0 } else { DISABLED });
            Ok(())
        });
    }

    fn backdrop(&mut self) {
        let theme = self.theme;
        let light = |x: f32, y: f32, radius: f32, color: Color| Glow {
            x: self.mirror(Rect::new(x, y, 0.0, 0.0)).x * self.scale,
            y: y * self.scale,
            radius: radius * self.scale,
            color,
        };
        let backdrop = Backdrop {
            top: theme.backdrop[0],
            bottom: theme.backdrop[1],
            glows: [
                light(self.width - 84.0, self.height - 80.0, 620.0, theme.glows[0]),
                light(240.0, -40.0, 560.0, theme.glows[1]),
            ],
        };
        self.draw(|renderer| {
            renderer.draw_backdrop(&backdrop);
            Ok(())
        });
    }

    fn tile(&mut self, rect: Rect, radii: [f32; 4], color: Color) {
        let (rect, scale) = (self.snap(rect), self.scale);
        self.draw(|renderer| {
            renderer.fill_round_rect(rect, radii.map(|r| r * scale), &Fill::Solid(color));
            Ok(())
        });
    }

    fn circle(&mut self, x: f32, y: f32, radius: f32, color: Color) {
        let scale = self.scale;
        self.draw(|renderer| {
            renderer.fill_circle(x * scale, y * scale, radius * scale, color);
            Ok(())
        });
    }

    fn icon(&mut self, icon: Icon, x: f32, y: f32, size: f32, color: Color) {
        let scale = self.scale;
        self.draw(|renderer| renderer.draw_path(icon.path, Icon::UNITS, (x * scale, y * scale), size * scale, icon.style, color));
    }

    fn style(&self, text: Text) -> TextStyle {
        TextStyle {
            font: text.font,
            size: text.size * self.scale,
            color: text.color,
            align: text.align,
            max_width: text.max_width.map(|width| width * self.scale),
        }
    }

    fn text(&mut self, text: &str, x: f32, baseline: f32, style: Text) {
        let (scale, style) = (self.scale, self.style(style));
        self.draw(|renderer| renderer.draw_text(text, x * scale, baseline * scale, &style));
    }

    /// Returns the end of a text that is too wide, as that is where it is being typed.
    fn end_of(&mut self, text: &str, style: Text, max_width: f32) -> String {
        if self.measure(text, style) <= max_width {
            return text.into();
        }
        text.char_indices()
            .skip(1)
            .map(|(i, _)| format!("…{}", &text[i..]))
            .find(|end| self.measure(end, style) <= max_width)
            .unwrap_or_default()
    }

    /// Remembers what is drawn there so far.
    fn save(&self, rect: Rect) -> Option<SavedRegion> {
        let rect = self.snap(rect);
        self.renderer
            .as_ref()
            .map(|renderer| renderer.save_region(rect))
    }

    /// Buttons must not depend on this, as it is 0 while they are looked for.
    fn measure(&mut self, text: &str, style: Text) -> f32 {
        let (scale, style) = (self.scale, self.style(style));
        let mut width = 0.0;
        self.draw(|renderer| {
            width = renderer.measure_text(text, &style)? / scale;
            Ok(())
        });
        width
    }
}

impl<'a> Capsule<'a> {
    fn glass(target: Target, rect: Rect, label: &'a str, size: f32, theme: &Theme) -> Self {
        Self {
            target,
            rect,
            label,
            size,
            color: None,
            text: theme.text,
            back: false,
            enabled: true,
        }
    }
}

fn how_to_pair(bt_name: &str) -> String {
    format!("On the iPhone, open Settings, then Bluetooth, and choose {bt_name}.")
}

/// Bluetooth passkeys have six digits, which iPhones show in two groups.
pub(super) fn format_passkey(passkey: u32) -> String {
    format!("{:03} {:03}", passkey / 1000 % 1000, passkey % 1000)
}
