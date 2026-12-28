//! The screens. They are laid out for 1264x640, and use the extra room of displays with another shape.
//!
//! Drawing a screen also tells where its buttons are, so both can't disagree.

use catplay_fb::{Backdrop, Color, Fill, Glow, Rect, RenderError, Renderer, SavedRegion, TextAlign, TextStyle};

use super::{
    ConnectPhase, MainView, PhoneRow, PhoneRowStatus, Screen, Target, UiState,
    assets::{self, BOLD, Icon, REGULAR, SEMIBOLD},
    theme::{DAY, DISABLED, NIGHT, Theme},
};

const DESIGN_WIDTH: f32 = 1264.0;
const DESIGN_HEIGHT: f32 = 640.0;

const MARGIN: f32 = 32.0;
const HEADER: f32 = 124.0;
const GAP: f32 = 14.0;
const ROW: f32 = 124.0;
const CORNER: f32 = 30.0;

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

/// Draws everything. Returns the spinner, if there is one, to go on with [Spinner::turn].
pub fn draw(renderer: &mut Renderer, state: &UiState, width: u32, height: u32) -> Result<Option<Spinner>, RenderError> {
    let mut ui = Ui::new(Some(renderer), state, width, height);
    ui.screen(state);
    ui.error.map_or(Ok(ui.spinner), Err)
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

    pub fn turn(&self, renderer: &mut Renderer, tick: u8) {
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
    spinner: Option<Spinner>,
    error: Option<RenderError>,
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
            spinner: None,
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
            Screen::ConfirmDelete {
                behind,
                device,
                is_connected,
            } => {
                self.main(behind);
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
        let row = ROW + (self.extra_height() / 3.0).min(ROW / 2.0);
        let top = HEADER + (self.extra_height() - (row - ROW) * 3.0) / 2.0;
        let actions = Rect::new(MARGIN, top, 376.0 + self.extra_width() / 3.0, row);
        let list_x = actions.x + actions.w + 48.0;
        let list = Rect::new(list_x, top, self.width - list_x - MARGIN, 3.0 * row + 2.0 * GAP);

        let subtitle = main.connected.as_deref().unwrap_or("No phone connected");
        for (i, (target, icon, label, subtitle, enabled)) in [
            (Target::PairNewPhone, Icon::PLUS, "Pair New Phone", None, true),
            (
                Target::Disconnect,
                Icon::DISCONNECT,
                "Disconnect",
                Some(subtitle),
                main.connected.is_some(),
            ),
            (Target::Reboot, Icon::REBOOT, "Reboot CatPlay", None, true),
        ]
        .into_iter()
        .enumerate()
        {
            let rect = Rect::new(actions.x, top + i as f32 * (row + GAP), actions.w, row);
            self.action(target, self.mirror(rect), icon, label, subtitle, enabled);
        }

        if main.phones.is_empty() {
            self.no_phones(self.mirror(list));
        }
        let is_paged = main.pages > 1;
        let row_width = if is_paged { list.w - 78.0 - GAP } else { list.w };
        for (i, phone) in main.phones.iter().enumerate() {
            self.phone(phone, Rect::new(list.x, top + i as f32 * (row + GAP), row_width, row));
        }
        if is_paged {
            self.pager(main, Rect::new(list.x + list.w - 78.0, top, 78.0, list.h));
        }
        self.footer(main);
    }

    fn action(&mut self, target: Target, rect: Rect, icon: Icon, label: &str, subtitle: Option<&str>, enabled: bool) {
        let pressed = self.target(target, rect, enabled);
        self.fade(enabled);
        self.tile(rect, [CORNER; 4], if pressed { self.theme.tile_pressed } else { self.theme.tile });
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

    fn phone(&mut self, phone: &PhoneRow, rect: Rect) {
        const BIN: f32 = 108.0;
        const SPLIT: f32 = 6.0;
        const INNER: f32 = 8.0;

        let theme = self.theme;
        let is_connected = phone.status == PhoneRowStatus::Connected;
        let color = |pressed| match (pressed, is_connected) {
            (true, _) => theme.tile_pressed,
            (false, true) => theme.tile_active,
            (false, false) => theme.tile,
        };
        let (left, right) = ([CORNER, INNER, INNER, CORNER], [INNER, CORNER, CORNER, INNER]);
        let (outer, inner) = if self.right_hand_drive { (left, right) } else { (right, left) };
        let middle = rect.y + rect.h / 2.0;

        let bin = self.mirror(Rect::new(rect.x, rect.y, BIN, rect.h));
        let pressed = self.target(Target::DeletePhone(phone.mac), bin, true);
        self.tile(bin, outer, color(pressed));
        self.icon(Icon::TRASH, bin.x + 32.0, middle - 22.0, 44.0, theme.red);

        let row = self.mirror(Rect::new(rect.x + BIN + SPLIT, rect.y, rect.w - BIN - SPLIT, rect.h));
        let pressed = self.target(Target::Phone(phone.mac), row, true);
        self.tile(row, inner, color(pressed));
        self.icon(Icon::PHONE, row.x + 24.0, middle - 26.0, 52.0, theme.text);

        let end = if is_connected { 100.0 } else { 170.0 };
        let name = Text::new(SEMIBOLD, 32.0, theme.text).max_width(row.w - 96.0 - end);
        self.text(&phone.name, row.x + 96.0, middle - 5.0, name);
        let (status, color) = match phone.status {
            PhoneRowStatus::Connected => ("Connected", theme.green),
            PhoneRowStatus::Disconnected => ("Disconnected", theme.secondary),
            PhoneRowStatus::Paired => ("Paired", theme.secondary),
        };
        self.text(status, row.x + 96.0, middle + 30.0, Text::new(REGULAR, 25.0, color));

        let right = row.x + row.w;
        if is_connected {
            self.circle(right - 54.0, middle, 24.0, theme.green);
            self.icon(Icon::CHECK, right - 72.0, middle - 18.0, 36.0, theme.check);
        } else {
            self.tile(Rect::new(right - 150.0, middle - 29.0, 122.0, 58.0), [29.0; 4], theme.chip);
            let label = Text::new(SEMIBOLD, 25.0, theme.text).centered();
            self.text("Switch", right - 89.0, middle + 9.0, label);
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

    fn footer(&mut self, main: &MainView) {
        const ICON: f32 = 34.0;
        const BETWEEN: f32 = 36.0;

        let footer = &main.footer;
        let items: Vec<_> = [
            (Icon::WIFI, footer.wifi.clone()),
            (Icon::TEMPERATURE, footer.celsius.map(|celsius| format!("{celsius} °C"))),
            (Icon::MEMORY, footer.free_mb.map(|mb| format!("{mb} MB free"))),
        ]
        .into_iter()
        .filter_map(|(icon, text)| Some((icon, text?)))
        .collect();

        let style = Text::new(REGULAR, 23.0, self.theme.secondary);
        let widths: Vec<_> = items
            .iter()
            .map(|(_, text)| ICON + self.measure(text, style))
            .collect();
        let total = widths.iter().map(|width| width + BETWEEN).sum::<f32>() - BETWEEN;
        let mut x = self.mirror(Rect::new(36.0, 0.0, total, 0.0)).x;
        for ((icon, text), width) in items.iter().zip(widths) {
            self.icon(*icon, x, self.height - 71.0, 26.0, self.theme.secondary);
            self.text(text, x + ICON, self.height - 50.0, style);
            x += width + BETWEEN;
        }
    }

    fn sheet(&mut self, title: &str, message: [&str; 2], confirm: &str) {
        let theme = self.theme;
        self.tile(Rect::new(0.0, 0.0, self.width, self.height), [0.0; 4], theme.dim);
        self.targets.clear();

        let sheet = Rect::new((self.width - 720.0) / 2.0, 134.0 + self.extra_height() / 2.0, 720.0, 348.0);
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
        let back = Rect::new(self.width - 212.0, 24.0, 180.0, 76.0);
        self.capsule(Capsule {
            back: true,
            ..Capsule::glass(Target::Back, self.mirror(back), "Back", 28.0, theme)
        });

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
            self.spinner = Some(spinner);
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
