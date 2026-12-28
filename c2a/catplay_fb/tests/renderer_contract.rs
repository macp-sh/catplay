use catplay_fb::{Backdrop, Canvas, Color, Fill, Glow, PathStyle, Rect, RenderError, Renderer, TextAlign, TextStyle};

const FONTS: [(&str, &[u8]); 4] = [
    ("regular", include_bytes!("../../catplay_c2a/assets/fonts/Inter-Regular.ttf")),
    ("medium", include_bytes!("../../catplay_c2a/assets/fonts/Inter-Medium.ttf")),
    ("semibold", include_bytes!("../../catplay_c2a/assets/fonts/Inter-Semibold.ttf")),
    ("bold", include_bytes!("../../catplay_c2a/assets/fonts/Inter-Bold.ttf")),
];

fn renderer(width: i32, height: i32) -> Renderer {
    let mut renderer = Renderer::new(width, height);
    for (id, data) in FONTS {
        renderer.load_font(id, data).unwrap();
    }
    renderer.framebuffer().fill(0x000000FF);
    renderer
}

fn style(font: &'static str, size: f32) -> TextStyle {
    TextStyle {
        font,
        size,
        color: Color::WHITE,
        align: TextAlign::Left,
        max_width: None,
    }
}

/// First and last column, and first and last row, that something was drawn to.
fn drawn(renderer: &mut Renderer) -> (usize, usize, usize, usize) {
    let fb = renderer.framebuffer();
    let width = fb.width as usize;
    let lit: Vec<_> = fb
        .rgba()
        .chunks_exact(4)
        .enumerate()
        .filter(|(_, p)| p[0] > 40)
        .map(|(i, _)| (i % width, i / width))
        .collect();
    let columns = lit.iter().map(|p| p.0);
    let rows = lit.iter().map(|p| p.1);
    (
        columns.clone().min().unwrap(),
        columns.max().unwrap(),
        rows.clone().min().unwrap(),
        rows.max().unwrap(),
    )
}

fn ink(renderer: &mut Renderer) -> u64 {
    renderer
        .framebuffer()
        .rgba()
        .chunks_exact(4)
        .map(|p| u64::from(p[0]))
        .sum()
}

#[test]
fn text_size_is_that_of_the_em_square() {
    let mut renderer = renderer(200, 120);
    renderer
        .draw_text("H", 20.0, 100.0, &style("bold", 100.0))
        .unwrap();
    let (_, _, top, bottom) = drawn(&mut renderer);
    // Capitals of Inter are 0.727 em high
    assert_eq!(bottom, 99, "stands on the baseline");
    assert!((72..=74).contains(&(bottom + 1 - top)), "{top}..={bottom}");
}

#[test]
fn heavier_fonts_have_more_ink() {
    let ink: Vec<_> = FONTS
        .iter()
        .map(|(id, _)| {
            let mut renderer = renderer(300, 60);
            renderer
                .draw_text("CatPlay", 5.0, 45.0, &style(id, 40.0))
                .unwrap();
            ink(&mut renderer)
        })
        .collect();
    assert!(ink.is_sorted_by(|a, b| a < b), "{ink:?}");
}

#[test]
fn kerning_pulls_pairs_together() {
    let mut renderer = renderer(1, 1);
    let mut width = |text| renderer.measure_text(text, &style("bold", 100.0)).unwrap();
    assert!(width("AV") < width("A") + width("V") - 2.0);
    assert!((width("HH") - 2.0 * width("H")).abs() < 0.01);
}

#[test]
fn long_text_ends_in_an_ellipsis_within_its_width() {
    let mut renderer = renderer(400, 60);
    let long = "Bartholomew's very long iPhone name";
    let limited = TextStyle {
        max_width: Some(200.0),
        ..style("semibold", 32.0)
    };
    renderer.draw_text(long, 10.0, 40.0, &limited).unwrap();
    let (left, right, ..) = drawn(&mut renderer);
    assert!(left >= 10 && right <= 210 && right > 180, "{left}..={right}");
    // The dots are on the baseline at the very end
    let fb = renderer.framebuffer();
    let below_x_height = (right - 20..=right).any(|x| fb.rgba_u32()[28 * 400 + x] & 0xFF > 40);
    assert!(!below_x_height, "no ellipsis at the end");

    let mut fits = Renderer::new(400, 60);
    fits.load_font("semibold", FONTS[2].1).unwrap();
    let wide = fits
        .measure_text("iPhone", &style("semibold", 32.0))
        .unwrap();
    assert!(wide < 200.0);
}

#[test]
fn text_is_aligned_by_its_width() {
    let columns = |align| {
        let mut renderer = renderer(400, 60);
        renderer
            .draw_text(
                "HIH",
                200.0,
                40.0,
                &TextStyle {
                    align,
                    ..style("bold", 40.0)
                },
            )
            .unwrap();
        let (left, right, ..) = drawn(&mut renderer);
        (left, right)
    };
    assert!(columns(TextAlign::Left).0 >= 200);
    assert!(columns(TextAlign::Right).1 <= 200);
    let (left, right) = columns(TextAlign::Center);
    assert!((left + right).abs_diff(400) <= 2, "{left}..={right}");
}

#[test]
fn characters_missing_from_the_font_are_left_out() {
    let mut renderer = renderer(1, 1);
    let mut width = |text| renderer.measure_text(text, &style("bold", 40.0)).unwrap();
    assert_eq!(width("Mac\u{1F680}"), width("Mac"));
    assert_eq!(width("\u{4F60}\u{597D}"), 0.0);
}

#[test]
fn opacity_fades_shapes_and_text() {
    let mut renderer = renderer(100, 40);
    renderer.set_opacity(0.5);
    renderer.fill_round_rect(Rect::new(0.0, 0.0, 20.0, 20.0), [0.0; 4], &Fill::Solid(Color::WHITE));
    renderer
        .draw_text("H", 40.0, 35.0, &style("bold", 40.0))
        .unwrap();
    let brightest = renderer
        .framebuffer()
        .rgba()
        .chunks_exact(4)
        .map(|p| p[0])
        .max()
        .unwrap();
    assert!(brightest.abs_diff(128) <= 1, "{brightest}");
}

fn backdrop(x: f32) -> Backdrop {
    let glow = Glow {
        x,
        y: 20.0,
        radius: 30.0,
        color: Color::WHITE.alpha(0.5),
    };
    Backdrop {
        top: Color::rgb(0x2C2D3A),
        bottom: Color::rgb(0x191A22),
        glows: [glow, glow],
    }
}

#[test]
fn backdrop_covers_everything_and_follows_changes() {
    let mut renderer = renderer(80, 40);
    let mut frame = |x| {
        renderer.fill_circle(40.0, 20.0, 10.0, Color::rgb(0xFF0000));
        renderer.draw_backdrop(&backdrop(x));
        renderer.framebuffer().rgba().to_vec()
    };
    let first = frame(10.0);
    assert_eq!(frame(10.0), first, "the cached copy was drawn on");
    let other = frame(70.0);
    assert_ne!(other, first);
    assert_eq!(frame(10.0), first);
}

#[test]
fn restored_region_undoes_what_was_drawn_in_it() {
    let mut renderer = renderer(60, 60);
    renderer.draw_backdrop(&backdrop(30.0));
    let before = renderer.framebuffer().rgba().to_vec();
    for rect in [Rect::new(10.5, 10.5, 20.0, 20.0), Rect::new(45.0, 45.0, 40.0, 40.0)] {
        let saved = renderer.save_region(rect);
        renderer.fill_round_rect(rect, [4.0; 4], &Fill::Solid(Color::WHITE));
        assert_ne!(renderer.framebuffer().rgba(), before);
        renderer.restore_region(&saved);
        assert_eq!(renderer.framebuffer().rgba(), before);
    }
}

#[test]
fn unreadable_path_and_unknown_assets_are_errors() {
    let mut renderer = renderer(10, 10);
    let path = renderer.draw_path("nonsense", 24.0, (0.0, 0.0), 10.0, PathStyle::Fill, Color::WHITE);
    assert!(matches!(path, Err(RenderError::InvalidPath("nonsense"))));
    assert!(
        renderer
            .draw_text("x", 0.0, 0.0, &style("missing", 10.0))
            .is_err()
    );
    assert!(renderer.draw_image("missing", 0, 0, 10, 0.0).is_err());
}
