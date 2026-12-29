use std::{
    path::PathBuf,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use catplay_carplay::{clock::MediaClockSession, screen::ScreenFrame};
use catplay_fb::{Canvas, Rect};
use catplay_tracing::logger::setup_test_logger;
use macaddr::MacAddr6;

use super::*;

/// The VW MIB2.5, which the screens are designed for, and displays that are narrower, wider and higher
const DISPLAYS: [(u32, u32); 5] = [(1264, 640), (800, 480), (1920, 720), (1280, 720), (768, 1024)];

fn mac(last: u8) -> MacAddr6 {
    MacAddr6::new(2, 0, 0, 0, 0, last)
}

fn phone(last: u8, name: &str, status: PhoneRowStatus) -> PhoneRow {
    PhoneRow {
        mac: mac(last),
        name: name.into(),
        status,
    }
}

fn main_view() -> MainView {
    MainView {
        car_menu: "Car Menu".into(),
        connected: Some("My iPhone".into()),
        phones: vec![
            phone(1, "My iPhone", PhoneRowStatus::Connected),
            phone(2, "iPhone", PhoneRowStatus::Paired),
            phone(3, "Work iPhone", PhoneRowStatus::Paired),
            phone(4, "Partner's iPhone", PhoneRowStatus::Paired),
        ],
        page: 0,
        pages: 1,
    }
}

/// More iPhones than fit, and names that are too long
fn crowded_view() -> MainView {
    MainView {
        car_menu: "Car Menu".into(),
        connected: None,
        phones: vec![
            phone(
                1,
                "Somebody's extraordinarily long iPhone 27 Pro Max name",
                PhoneRowStatus::Disconnected,
            ),
            phone(2, "Café’s iPhone", PhoneRowStatus::Paired),
        ],
        page: 1,
        pages: 3,
    }
}

fn state(screen: Screen) -> UiState {
    UiState {
        night: true,
        right_hand_drive: true,
        pressed: None,
        tick: 6,
        screen,
    }
}

fn connecting(user_initiated: bool) -> Screen {
    Screen::Connecting {
        device: "Partner's iPhone".into(),
        phase: ConnectPhase::Wifi,
        user_initiated,
    }
}

fn detail(name: &str, bluetooth_name: Option<&str>) -> PhoneDetail {
    PhoneDetail {
        name: name.into(),
        bluetooth_name: bluetooth_name.map(Into::into),
    }
}

fn delete_sheet() -> Screen {
    Screen::ConfirmDelete {
        behind: detail("Work iPhone", Some("iPhone")),
        device: "Work iPhone".into(),
        is_connected: false,
    }
}

fn renaming(text: &str, layer: KeyLayer, shift: Shift) -> Screen {
    Screen::RenamePhone(RenameView {
        text: text.into(),
        bluetooth_name: Some("iPhone".into()),
        layer,
        shift,
    })
}

const LAYERS: [KeyLayer; 3] = [KeyLayer::Letters, KeyLayer::Numbers, KeyLayer::Symbols];

fn screens() -> Vec<(&'static str, Screen)> {
    let bt_name = || "CatDongle".to_string();
    vec![
        ("waiting", Screen::WaitingForConnection { bt_name: None }),
        ("waiting-unpaired", Screen::WaitingForConnection { bt_name: Some(bt_name()) }),
        ("main", Screen::Main(main_view())),
        ("main-crowded", Screen::Main(crowded_view())),
        (
            "main-empty",
            Screen::Main(MainView {
                connected: None,
                phones: vec![],
                ..main_view()
            }),
        ),
        ("pair", Screen::Pair { bt_name: bt_name() }),
        (
            "pin",
            Screen::Pin {
                device: "Guest iPhone".into(),
                passkey: 482917,
            },
        ),
        ("switching", connecting(true)),
        ("connecting", connecting(false)),
        ("detail-renamed", Screen::PhoneDetail(detail("Work iPhone", Some("iPhone")))),
        ("detail-unrenamed", Screen::PhoneDetail(detail("My iPhone", None))),
        (
            "detail-long",
            Screen::PhoneDetail(detail(&"Extraordinarily long name ".repeat(4), Some(&"iPhone ".repeat(20)))),
        ),
        ("rename-abc", renaming("Guest iPhone", KeyLayer::Letters, Shift::Off)),
        ("rename-caps", renaming("GUEST", KeyLayer::Letters, Shift::Locked)),
        ("rename-123", renaming("Guest iPhone 2", KeyLayer::Numbers, Shift::Off)),
        ("rename-sym", renaming("Guest iPhone #2", KeyLayer::Symbols, Shift::Off)),
        ("rename-empty", renaming("", KeyLayer::Letters, Shift::On)),
        ("rename-full", renaming(&"W".repeat(32), KeyLayer::Letters, Shift::Locked)),
        ("confirm-delete", delete_sheet()),
        ("confirm-reboot", Screen::ConfirmReboot { behind: main_view() }),
        ("rebooting", Screen::Rebooting),
    ]
}

/// Every screen for every kind of car
fn states() -> Vec<UiState> {
    let mut states = Vec::new();
    for (_, screen) in screens() {
        for night in [true, false] {
            for right_hand_drive in [true, false] {
                states.push(UiState {
                    night,
                    right_hand_drive,
                    ..state(screen.clone())
                });
            }
        }
    }
    states
}

fn renderer((width, height): (u32, u32)) -> UiRenderer {
    UiRenderer::new(width as i32, height as i32, 30, 160.0, None).unwrap()
}

fn pixels(renderer: &mut UiRenderer, state: &UiState) -> Vec<u8> {
    renderer.update(state.clone()).unwrap();
    renderer.framebuffer().rgba().to_vec()
}

#[test]
fn every_screen_can_be_drawn_on_every_display() {
    for display in DISPLAYS {
        let mut renderer = renderer(display);
        for state in states() {
            let picture = pixels(&mut renderer, &state);
            assert!(picture.chunks_exact(4).all(|p| p[3] == 255), "{state} left holes on {display:?}");
        }
    }
}

#[test]
fn buttons_are_on_the_display_large_enough_and_apart() {
    for (width, height) in DISPLAYS {
        let display = Rect::new(0.0, 0.0, width as f32, height as f32);
        for state in states() {
            let targets = targets(&state, width, height);
            for (i, (target, rect)) in targets.iter().enumerate() {
                let is_inside = rect.x >= 0.0 && rect.y >= 0.0 && rect.x + rect.w <= display.w && rect.y + rect.h <= display.h;
                assert!(is_inside, "{target:?} at {rect:?} on {width}x{height}");
                assert!(rect.w >= 44.0 && rect.h >= 44.0, "{target:?} at {rect:?} on {width}x{height}");
                for (other, at) in &targets[..i] {
                    assert!(!rect.intersects(at), "{target:?} on top of {other:?} on {width}x{height}");
                }
                let center = (rect.x + rect.w / 2.0, rect.y + rect.h / 2.0);
                assert_eq!(target_at(&state, width, height, center.0, center.1), Some(*target));
            }
        }
    }
}

#[test]
fn confirming_is_never_where_the_tap_that_asked_was() {
    let sheets = [
        (
            delete_sheet(),
            Screen::PhoneDetail(detail("Work iPhone", None)),
            Target::DeletePhone,
        ),
        (
            Screen::ConfirmReboot { behind: main_view() },
            Screen::Main(main_view()),
            Target::Reboot,
        ),
    ];
    for (width, height) in DISPLAYS {
        for right_hand_drive in [true, false] {
            let targets_of = |screen: Screen| {
                let state = UiState {
                    right_hand_drive,
                    ..state(screen)
                };
                targets(&state, width, height)
            };
            for (sheet, before, opener) in &sheets {
                let (_, confirm) = targets_of(sheet.clone())
                    .into_iter()
                    .find(|(target, _)| *target == Target::ConfirmSheet)
                    .unwrap();
                let (_, rect) = targets_of(before.clone())
                    .into_iter()
                    .find(|(target, _)| target == opener)
                    .unwrap();
                assert!(!rect.intersects(&confirm), "{opener:?} on {width}x{height}");
            }
        }
    }
}

#[test]
fn unavailable_buttons_can_not_be_tapped() {
    let has = |screen: Screen, wanted: Target| {
        targets(&state(screen), 1264, 640)
            .iter()
            .any(|(target, _)| *target == wanted)
    };
    for target in [Target::CarPlay, Target::Disconnect] {
        assert!(has(Screen::Main(main_view()), target));
        assert!(!has(Screen::Main(crowded_view()), target));
        assert!(!has(delete_sheet(), target), "behind the sheet");
    }
    assert!(!has(Screen::Main(main_view()), Target::NextPage));
    let mut view = crowded_view();
    assert!(has(Screen::Main(view.clone()), Target::PreviousPage) && has(Screen::Main(view.clone()), Target::NextPage));
    view.page = 2;
    assert!(!has(Screen::Main(view), Target::NextPage));
    assert!(has(connecting(true), Target::CancelConnecting));
    assert!(!has(connecting(false), Target::CancelConnecting));
}

/// Left and right edge of a button on the display that the screens are designed for
fn edges(screen: &Screen, right_hand_drive: bool, wanted: Target) -> (f32, f32) {
    let state = UiState {
        right_hand_drive,
        ..state(screen.clone())
    };
    let (_, rect) = targets(&state, 1264, 640)
        .into_iter()
        .find(|(target, _)| *target == wanted)
        .unwrap_or_else(|| panic!("no {wanted:?} in {state}"));
    (rect.x, rect.x + rect.w)
}

#[test]
fn main_buttons_are_on_the_drivers_side() {
    let main = Screen::Main(main_view());
    let paged = Screen::Main(MainView { pages: 2, ..main_view() });
    let pair = Screen::Pair {
        bt_name: "CatDongle".into(),
    };
    let unrenamed = Screen::PhoneDetail(detail("My iPhone", None));
    let rename = renaming("Guest", KeyLayer::Letters, Shift::Off);
    for (screen, target, right_hand) in [
        (&main, Target::CarPlay, (1016.0, 1232.0)),
        (&main, Target::PairNewPhone, (32.0, 408.0)),
        (&main, Target::PhoneInfo(mac(4)), (1120.0, 1232.0)),
        (&main, Target::Phone(mac(4)), (456.0, 1120.0)),
        (&paged, Target::PhoneInfo(mac(1)), (1028.0, 1140.0)),
        (&paged, Target::NextPage, (1154.0, 1232.0)),
        (&pair, Target::Back, (1144.0, 1244.0)),
        (&unrenamed, Target::Back, (1144.0, 1244.0)),
        (&rename, Target::Back, (1068.0, 1248.0)),
    ] {
        assert_eq!(edges(screen, true, target), right_hand, "{target:?}");
        let mirrored = (1264.0 - right_hand.1, 1264.0 - right_hand.0);
        assert_eq!(edges(screen, false, target), mirrored, "{target:?}");
    }
}

#[test]
fn keyboard_is_the_same_on_both_sides() {
    let is_key = |target: &Target| {
        matches!(
            target,
            Target::Key(_) | Target::Backspace | Target::Shift | Target::KeyLayer(_) | Target::SaveName
        )
    };
    for display in DISPLAYS {
        for layer in LAYERS {
            let keys = |right_hand_drive| -> Vec<_> {
                let state = UiState {
                    right_hand_drive,
                    ..state(renaming("Guest", layer, Shift::Off))
                };
                targets(&state, display.0, display.1)
                    .into_iter()
                    .filter(|(target, _)| is_key(target))
                    .collect()
            };
            assert_eq!(keys(true), keys(false));
            let characters: String = layer.rows().concat();
            for character in characters.chars().chain([' ']) {
                assert!(
                    keys(true)
                        .iter()
                        .any(|(target, _)| *target == Target::Key(character))
                );
            }
            assert_eq!(keys(true).len(), characters.chars().count() + 5);
        }
    }
    let rename = renaming("Guest", KeyLayer::Letters, Shift::Off);
    assert!(edges(&rename, false, Target::Key('q')).0 < edges(&rename, false, Target::Key('p')).0);
}

#[test]
fn all_keys_have_a_glyph_in_every_weight() {
    for font in assets::font_files() {
        for layer in LAYERS {
            for row in layer.rows() {
                for text in [row.to_string(), row.to_uppercase()] {
                    assert_eq!(
                        catplay_fb::drawable_text(font, &text).as_deref(),
                        Some(text.as_str()),
                        "{UI_FONT_FAMILY}"
                    );
                }
            }
        }
    }
}

/// Would also notice a glyph that exists but is empty.
#[test]
fn all_keys_show_something() {
    let mut renderer = renderer((1264, 640));
    for (layer, shift) in [
        (KeyLayer::Letters, Shift::Off),
        (KeyLayer::Letters, Shift::On),
        (KeyLayer::Numbers, Shift::Off),
        (KeyLayer::Symbols, Shift::Off),
    ] {
        let state = state(renaming("", layer, shift));
        let picture = pixels(&mut renderer, &state);
        let mut faces = Vec::new();
        for (target, rect) in targets(&state, 1264, 640) {
            if matches!(target, Target::Back) {
                continue;
            }
            let (x, y) = ((rect.x + rect.w / 2.0) as usize, (rect.y + rect.h / 2.0) as usize);
            // The middle of the key, where the light of the backdrop hardly changes
            let face: Vec<bool> = (y - 30..y + 30)
                .flat_map(|y| (x - 40..x + 40).map(move |x| (y * 1264 + x) * 4))
                .map(|i| picture[i].abs_diff(picture[((y - 32) * 1264 + x) * 4]) > 60)
                .collect();
            let ink = face.iter().filter(|is_ink| **is_ink).count();
            assert!((30..3000).contains(&ink), "{target:?} on {layer:?}: {ink} pixels");
            assert!(!faces.contains(&face), "{target:?} on {layer:?} looks like another key");
            faces.push(face);
        }
    }
}

#[test]
fn pressed_button_looks_different_where_it_is() {
    let mut renderer = renderer((1264, 640));
    for (_, screen) in screens() {
        let released = state(screen);
        let before = pixels(&mut renderer, &released);
        for (target, rect) in targets(&released, 1264, 640) {
            if target == Target::Welcome {
                continue;
            }
            let pressed = UiState {
                pressed: Some(target),
                ..released.clone()
            };
            let after = pixels(&mut renderer, &pressed);
            let changed: Vec<_> = (0..1264 * 640)
                .filter(|i| before[i * 4..i * 4 + 4] != after[i * 4..i * 4 + 4])
                .collect();
            assert!(changed.len() > 1000, "{target:?} shows no sign of being pressed");
            // The divider above it goes too
            let rect = rect.outset(1.0);
            assert!(
                changed
                    .iter()
                    .all(|i| rect.contains((i % 1264) as f32, (i / 1264) as f32)),
                "{target:?} changed something else"
            );
        }
    }
}

#[test]
fn highlighted_rows_have_straight_edges() {
    let main = |connected: u8| {
        let mut view = main_view();
        for phone in &mut view.phones {
            phone.status = if phone.mac == mac(connected) {
                PhoneRowStatus::Connected
            } else {
                PhoneRowStatus::Paired
            };
        }
        state(Screen::Main(view))
    };
    let pressed = |target| UiState {
        pressed: Some(target),
        ..main(1)
    };
    let mut renderer = renderer((1264, 640));
    for (state, target) in [
        (main(2), Target::Phone(mac(2))),
        (main(3), Target::Phone(mac(3))),
        (pressed(Target::Phone(mac(3))), Target::Phone(mac(3))),
        (pressed(Target::PhoneInfo(mac(3))), Target::PhoneInfo(mac(3))),
        (pressed(Target::PairNewPhone), Target::PairNewPhone),
        (pressed(Target::Disconnect), Target::Disconnect),
    ] {
        for right_hand_drive in [true, false] {
            let state = UiState {
                right_hand_drive,
                ..state.clone()
            };
            let (_, rect) = targets(&state, 1264, 640)
                .into_iter()
                .find(|(other, _)| *other == target)
                .unwrap();
            let picture = pixels(&mut renderer, &state);
            // Away from the round corners, and from what is beside the action
            let (left, right) = (rect.x as usize + 32, (rect.x + rect.w) as usize - 32);
            let (top, bottom) = (rect.y as usize, (rect.y + rect.h) as usize);
            // The lines on both sides of an edge are as bright as those next to them
            for (line, beside) in [(top - 1, top - 2), (top, top + 1), (bottom - 1, bottom - 2), (bottom, bottom + 1)] {
                for x in left..right {
                    let at = |y: usize| picture[(y * 1264 + x) * 4];
                    assert!(at(line).abs_diff(at(beside)) <= 3, "{target:?} at {x}, {line} in {state}");
                }
            }
        }
    }
}

#[test]
fn night_day_and_sides_all_look_different() {
    let mut renderer = renderer((800, 480));
    let pictures: Vec<_> = states()
        .iter()
        .filter(|state| matches!(state.screen, Screen::Main(_)) && state.pressed.is_none())
        .take(4)
        .map(|state| pixels(&mut renderer, state))
        .collect();
    for (i, picture) in pictures.iter().enumerate() {
        assert!(!pictures[..i].contains(picture));
    }
    let brightness = |picture: &[u8]| picture.iter().map(|c| u64::from(*c)).sum::<u64>() / picture.len() as u64;
    assert!(brightness(&pictures[0]) < 120 && brightness(&pictures[2]) > 200);
}

#[test]
fn turning_the_spinner_is_the_same_as_drawing_everything() {
    for display in [DISPLAYS[0], DISPLAYS[1]] {
        let mut turning = renderer(display);
        let mut drawing = renderer(display);
        for (_, screen) in screens() {
            let at = |tick| UiState {
                tick,
                ..state(screen.clone())
            };
            if !at(0).has_spinner() {
                continue;
            }
            let mut previous = Vec::new();
            for tick in [0, 1, 7] {
                let picture = pixels(&mut turning, &at(tick));
                drawing.redraw(&at(tick));
                assert!(picture == drawing.framebuffer().rgba(), "{} on {display:?}", at(tick));
                assert!(picture != previous);
                previous = picture;
            }
        }
    }
}

#[test]
fn typing_is_the_same_as_drawing_everything() {
    use KeyLayer::*;
    let pressed = |screen, target| UiState {
        pressed: Some(target),
        ..state(screen)
    };
    let steps = [
        state(renaming("", Letters, Shift::On)),
        pressed(renaming("G", Letters, Shift::Off), Target::Key('g')),
        state(renaming("G", Letters, Shift::Off)),
        pressed(renaming("G", Letters, Shift::Off), Target::Back),
        pressed(renaming("G", Letters, Shift::Off), Target::KeyLayer(Numbers)),
        state(renaming("G", Numbers, Shift::Off)),
        pressed(renaming("G2", Numbers, Shift::Off), Target::Key('2')),
        state(renaming("G2", Symbols, Shift::Off)),
        state(renaming("G2", Numbers, Shift::Off)),
        state(renaming(&"W".repeat(32), Letters, Shift::Locked)),
        pressed(renaming(&"W".repeat(32), Letters, Shift::Locked), Target::ClearText),
        state(renaming("", Letters, Shift::Locked)),
        pressed(renaming("", Letters, Shift::Locked), Target::Shift),
        pressed(renaming("", Letters, Shift::Locked), Target::SaveName),
        UiState {
            right_hand_drive: false,
            ..state(renaming("", Letters, Shift::On))
        },
        state(Screen::PhoneDetail(detail("My iPhone", None))),
        state(renaming("", Letters, Shift::On)),
    ];
    for display in DISPLAYS {
        let mut typing = renderer(display);
        let mut drawing = renderer(display);
        for step in &steps {
            let picture = pixels(&mut typing, step);
            drawing.redraw(step);
            assert!(picture == drawing.framebuffer().rgba(), "{step} on {display:?}");
        }
    }
}

#[test]
fn passkey_has_two_groups_of_three_digits() {
    assert_eq!(format_passkey(482917), "482 917");
    assert_eq!(format_passkey(42), "000 042");
    assert_eq!(format_passkey(0), "000 000");
}

#[test]
fn names_keep_what_the_font_can_draw() {
    assert_eq!(display_name("Café’s iPhone 🚀").as_deref(), Some("Café’s iPhone"));
    assert_eq!(display_name("你好"), None);
    let used = "…’°,.?";
    assert_eq!(display_name(used).as_deref(), Some(used));
}

#[test]
fn test_rendered_frame_can_be_serialized_by_transmitter() {
    let mut renderer = renderer((800, 480));
    let frame = renderer
        .render_and_encode_frame(state(connecting(true)), Duration::ZERO)
        .unwrap();

    assert!(!frame.data.is_empty(), "intra must emit the first frame without requiring a flush");

    ScreenFrame::video_proxied(frame, 4, &MediaClockSession::new())
        .expect("renderer output must be accepted by the transmitter NAL serializer");
}

#[test]
fn test_waiting_for_connection_keyframe_cache_cycle() {
    setup_test_logger(true);

    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let persist_dir = std::env::temp_dir().join(format!("catplay-ui-cache-test-{}-{unique}", std::process::id()));
    std::fs::create_dir(&persist_dir).unwrap();
    let cache_file = persist_dir.join("catplay_welcome.h264");

    let waiting = state(Screen::WaitingForConnection { bt_name: None });
    let render = || {
        UiRenderer::new(1264, 640, 60, 168.0, Some(persist_dir.clone()))
            .unwrap()
            .render_and_encode_frame(waiting.clone(), Duration::ZERO)
            .unwrap()
    };
    let fresh = render();
    let written = std::fs::metadata(&cache_file).unwrap().modified().unwrap();
    let cached = render();
    assert_eq!(cached.data, fresh.data);
    assert_eq!(
        std::fs::metadata(&cache_file).unwrap().modified().unwrap(),
        written,
        "the cached picture was not used"
    );

    let _ = std::fs::remove_file(cache_file);
    let _ = std::fs::remove_dir(persist_dir);
}

#[test]
fn cached_picture_depends_on_version_font_and_side() {
    let waiting = state(Screen::WaitingForConnection { bt_name: None });
    assert!(
        waiting
            .cache_hash()
            .starts_with(&format!("ui-v2:{UI_FONT_FAMILY}:"))
    );
    let other_side = UiState {
        right_hand_drive: false,
        ..waiting.clone()
    };
    assert_ne!(waiting.cache_hash(), other_side.cache_hash());
    let cacheable = screens()
        .into_iter()
        .filter(|(_, screen)| state(screen.clone()).cache_file_name().is_some())
        .count();
    assert_eq!(cacheable, 1, "only what looks the same at every start");
}

/// Writes PNGs for people to look at, and H.264 as the car gets it:
/// CATPLAY_RENDER_DIR=/tmp/renders cargo test --release -p catplay_c2a --lib -- --ignored --nocapture export_screens
#[test]
#[ignore = "writes files"]
fn export_screens() {
    let dir = PathBuf::from(std::env::var_os("CATPLAY_RENDER_DIR").expect("CATPLAY_RENDER_DIR is not set"));
    std::fs::create_dir_all(&dir).unwrap();
    println!("UI font family: {UI_FONT_FAMILY}");

    for (width, height) in [(1264, 640), (800, 480), (1920, 720)] {
        let mut renderer = renderer((width, height));
        let suffix = if width == 1264 {
            String::new()
        } else {
            format!("-{width}x{height}")
        };
        for (name, screen) in screens() {
            for (night, right_hand_drive, variant) in [(true, true, "night"), (false, true, "day"), (true, false, "lhd-night")] {
                let state = UiState {
                    night,
                    right_hand_drive,
                    ..state(screen.clone())
                };
                let path = dir.join(format!("{name}-{variant}{suffix}.png"));
                renderer.update(state).unwrap();
                renderer.export_img_to_disk(path.clone()).unwrap();
                if width == 1264 && right_hand_drive {
                    renderer
                        .export_h264_to_disk(path.with_extension("h264"))
                        .unwrap();
                }
            }
        }
    }
}

/// cargo test --release -p catplay_c2a --lib -- --ignored --nocapture bench_screens
#[test]
#[ignore = "benchmark"]
fn bench_screens() {
    const ROUNDS: usize = 101;

    let median = |mut draw: Box<dyn FnMut(usize)>| {
        let mut times: Vec<_> = (0..ROUNDS)
            .map(|round| {
                let start = Instant::now();
                draw(round);
                start.elapsed()
            })
            .collect();
        times.sort();
        times[ROUNDS / 2].as_secs_f64() * 1e3
    };
    println!(
        "{:<18} {:>10} {:>10} {:>10} {:>10}",
        "1264x640, ms", "first", "full", "live", "encode"
    );
    for (name, screen) in screens() {
        let start = Instant::now();
        let mut renderer = renderer((1264, 640));
        renderer.update(state(screen.clone())).unwrap();
        let first = start.elapsed().as_secs_f64() * 1e3;

        let renderer = std::rc::Rc::new(std::cell::RefCell::new(renderer));
        let (full, spinner, encode) = (renderer.clone(), renderer.clone(), renderer);
        let (one, other) = (state(screen.clone()), state(screen));
        let has_spinner = one.has_spinner();
        let is_renaming = matches!(one.screen, Screen::RenamePhone(_));
        let full = median(Box::new(move |_| full.borrow_mut().redraw(&one)));
        // Turning the spinner, or pressing a key and letting go of it
        let live = (has_spinner || is_renaming).then(|| {
            median(Box::new(move |round| {
                let mut next = other.clone();
                match &mut next.screen {
                    Screen::RenamePhone(view) if round % 2 == 0 => {
                        view.text.push('.');
                        next.pressed = Some(Target::Key('.'));
                    }
                    Screen::RenamePhone(_) => {}
                    _ => next.tick = (round % 8) as u8,
                }
                spinner.borrow_mut().update(next).unwrap();
            }))
        });
        let encode = median(Box::new(move |_| drop(encode.borrow_mut().encode().unwrap())));
        let live = live.map_or("-".into(), |ms| format!("{ms:.3}"));
        println!("{name:<18} {first:>10.3} {full:>10.3} {live:>10} {encode:>10.3}");
    }
}
