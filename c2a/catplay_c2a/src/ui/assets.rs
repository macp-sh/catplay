use catplay_fb::{PathStyle, RenderError, Renderer, drawable_text};

include!(concat!(env!("OUT_DIR"), "/ui_font_info.rs"));

pub const REGULAR: &str = "regular";
pub const MEDIUM: &str = "medium";
pub const SEMIBOLD: &str = "semibold";
pub const BOLD: &str = "bold";

const FONTS: [(&str, &[u8]); 4] = [
    (REGULAR, include_bytes!(concat!(env!("OUT_DIR"), "/ui-regular.ttf"))),
    (MEDIUM, include_bytes!(concat!(env!("OUT_DIR"), "/ui-medium.ttf"))),
    (SEMIBOLD, include_bytes!(concat!(env!("OUT_DIR"), "/ui-semibold.ttf"))),
    (BOLD, include_bytes!(concat!(env!("OUT_DIR"), "/ui-bold.ttf"))),
];

const ICON_64: &[u8] = include_bytes!("../../assets/catplay-ios-icon-64.png");
pub const ICON_120: &[u8] = include_bytes!("../../assets/catplay-ios-icon-120.png");
pub const ICON_180: &[u8] = include_bytes!("../../assets/catplay-ios-icon-180.png");
pub const ICON_256: &[u8] = include_bytes!("../../assets/catplay-ios-icon-256.png");

/// CatPlay's icon by its size, smallest first
const APP_ICONS: [(u32, &str, &[u8]); 4] = [
    (64, "icon-64", ICON_64),
    (120, "icon-120", ICON_120),
    (180, "icon-180", ICON_180),
    (256, "icon-256", ICON_256),
];

pub fn load_fonts(renderer: &mut Renderer) -> Result<(), RenderError> {
    FONTS
        .iter()
        .try_for_each(|(id, data)| renderer.load_font(id, data))
}

#[cfg(test)]
pub fn font_files() -> impl Iterator<Item = &'static [u8]> {
    FONTS.iter().map(|(_, data)| *data)
}

/// Leaves out what the font can't draw, such as emoji. Returns `None` if nothing is left.
pub fn display_name(name: &str) -> Option<String> {
    let (_, font) = FONTS[0];
    drawable_text(font, name).filter(|name| !name.is_empty())
}

/// Loads the image that is best for drawing CatPlay's icon at this size.
pub fn load_app_icon(renderer: &mut Renderer, size: u32) -> Result<&'static str, RenderError> {
    let (_, id, data) = APP_ICONS
        .iter()
        .find(|(available, ..)| *available >= size)
        .unwrap_or(&APP_ICONS[APP_ICONS.len() - 1]);
    renderer.load_image(id, data)?;
    Ok(id)
}

/// Path data for a square of [Icon::UNITS]
#[derive(Clone, Copy)]
pub struct Icon {
    pub path: &'static str,
    pub style: PathStyle,
}

impl Icon {
    pub const UNITS: f32 = 24.0;

    const fn line(path: &'static str, width: f32) -> Self {
        Self {
            path,
            style: PathStyle::Stroke(width),
        }
    }

    const fn solid(path: &'static str) -> Self {
        Self {
            path,
            style: PathStyle::Fill,
        }
    }

    const PHONE_PATH: &'static str = "M8 2.8h8a2 2 0 0 1 2 2v14.4a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2V4.8a2 2 0 0 1 2-2zM10.4 5.4h3.2";

    pub const PHONE: Self = Self::line(Self::PHONE_PATH, 1.6);
    pub const PHONE_LARGE: Self = Self::line(Self::PHONE_PATH, 1.2);
    pub const PLUS: Self = Self::line("M12 4.5v15M4.5 12h15", 1.8);
    pub const DISCONNECT: Self = Self::line(
        "M9.2 14.8l5.6-5.6M10.6 6.6l1.8-1.8a4.8 4.8 0 0 1 6.8 6.8l-1.8 1.8M13.4 17.4l-1.8 1.8a4.8 4.8 0 0 1-6.8-6.8l1.8-1.8M4.6 4.6l14.8 14.8",
        1.8,
    );
    pub const REBOOT: Self = Self::line("M19.2 12a7.2 7.2 0 1 1-2.3-5.3M17.6 2.9v4.3h-4.3", 1.8);
    pub const BACK: Self = Self::line("M14.8 5l-7 7 7 7", 2.4);
    pub const UP: Self = Self::line("M5 15l7-7 7 7", 2.4);
    pub const DOWN: Self = Self::line("M5 9l7 7 7-7", 2.4);
    pub const CHECK: Self = Self::line("M6.4 12.6l3.7 3.7 7.6-8.4", 2.6);
    pub const FORWARD: Self = Self::line("M9.2 5l7 7-7 7", 2.4);
    /// Without the dot, which is too small for a line
    pub const INFO: Self = Self::line("M12 2.8a9.2 9.2 0 1 0 0 18.4a9.2 9.2 0 1 0 0-18.4zM12 11v5.6", 1.7);
    pub const CLEAR: Self = Self::line("M7.5 7.5l9 9M16.5 7.5l-9 9", 2.4);
    pub const BACKSPACE: Self = Self::line(
        "M9 5.5h10.2a1.8 1.8 0 0 1 1.8 1.8v9.4a1.8 1.8 0 0 1-1.8 1.8H9L3 12zM11.6 9.4l5.2 5.2M16.8 9.4l-5.2 5.2",
        1.8,
    );
    const SHIFT_PATH: &'static str = "M12 4.2l7.6 7.8h-4v6.6h-7.2V12h-4z";
    pub const SHIFT: Self = Self::line(Self::SHIFT_PATH, 1.8);
    pub const SHIFT_FILLED: Self = Self::solid(Self::SHIFT_PATH);
    pub const CAPS_LOCK: Self = Self::line("M8.4 21.6h7.2", 2.2);
    pub const BLUETOOTH: Self = Self::solid(
        "M17.71 7.71L12 2h-1v7.59L6.41 5 5 6.41 10.59 12 5 17.59 6.41 19 11 14.41V22h1l5.71-5.71-4.3-4.29 4.3-4.29zM13 5.83l1.88 1.88L13 9.59V5.83zm1.88 10.46L13 18.17v-3.76l1.88 1.88z",
    );
}
