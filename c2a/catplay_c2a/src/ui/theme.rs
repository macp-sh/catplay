use catplay_fb::Color;

#[derive(Debug)]
pub struct Theme {
    /// Top and bottom of the backdrop, and the two lights on it
    pub backdrop: [Color; 2],
    pub glows: [Color; 2],
    pub text: Color,
    pub secondary: Color,
    pub tile: Color,
    pub tile_active: Color,
    pub tile_pressed: Color,
    pub chip: Color,
    pub glass: Color,
    pub glass_pressed: Color,
    pub sheet: Color,
    /// Dark line around glass
    pub edge: Color,
    /// Light along the inside of the edge of glass, at its top, middle and bottom
    pub specular: [Color; 3],
    /// Covers what is behind a sheet
    pub dim: Color,
    pub green: Color,
    /// On top of [Self::green]
    pub check: Color,
    pub red: Color,
    pub red_button: Color,
    pub blue: Color,
    /// A button that is neither the main nor a dangerous one
    pub plain_button: Color,
    pub spinner: Color,
}

/// Opacity of what can't be used right now
pub const DISABLED: f32 = 0.38;

const fn rgba(hex: u32, alpha: f32) -> Color {
    Color::rgb(hex).alpha(alpha)
}

pub const NIGHT: Theme = Theme {
    backdrop: [Color::rgb(0x2C2D3A), Color::rgb(0x191A22)],
    glows: [rgba(0x567AB0, 0.36), rgba(0x7C709E, 0.20)],
    text: Color::WHITE,
    secondary: rgba(0xEBECF5, 0.72),
    tile: rgba(0xFFFFFF, 0.10),
    tile_active: rgba(0xFFFFFF, 0.19),
    tile_pressed: rgba(0xFFFFFF, 0.30),
    chip: rgba(0xFFFFFF, 0.14),
    glass: rgba(0x12131B, 0.62),
    glass_pressed: rgba(0x787C92, 0.60),
    sheet: Color::rgb(0x33343F),
    edge: rgba(0x000000, 0.50),
    specular: [rgba(0xFFFFFF, 0.46), rgba(0xFFFFFF, 0.07), rgba(0xFFFFFF, 0.20)],
    dim: rgba(0x08080C, 0.62),
    green: Color::rgb(0x30D158),
    check: Color::rgb(0x0D2113),
    red: Color::rgb(0xFF5A50),
    red_button: Color::rgb(0xD9302A),
    blue: Color::rgb(0x0B74E8),
    plain_button: Color::rgb(0x565866),
    spinner: Color::WHITE,
};

pub const DAY: Theme = Theme {
    backdrop: [Color::rgb(0xEEF0F6), Color::rgb(0xCFD6E6)],
    glows: [rgba(0x96B8EC, 0.55), rgba(0xD6C8EC, 0.55)],
    text: Color::rgb(0x15161B),
    secondary: rgba(0x222532, 0.78),
    tile: rgba(0xFFFFFF, 0.60),
    tile_active: rgba(0xFFFFFF, 0.96),
    tile_pressed: rgba(0xB0BAD0, 0.90),
    chip: rgba(0x1E2438, 0.10),
    glass: rgba(0xFFFFFF, 0.80),
    glass_pressed: rgba(0xB0BAD0, 0.95),
    sheet: Color::rgb(0xF7F8FB),
    edge: rgba(0x283048, 0.24),
    specular: [rgba(0xFFFFFF, 1.0), rgba(0xFFFFFF, 0.35), rgba(0xFFFFFF, 0.75)],
    dim: rgba(0x282E42, 0.46),
    green: Color::rgb(0x1D8F3C),
    check: Color::WHITE,
    red: Color::rgb(0xD02A22),
    red_button: Color::rgb(0xD02A22),
    blue: Color::rgb(0x0B6BD8),
    plain_button: Color::rgb(0xDCDFE8),
    spinner: Color::rgb(0x1E212E),
};
