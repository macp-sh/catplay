use std::collections::HashMap;

const PAGE_BUTTON: u32 = 0x09;
const PAGE_TELEPHONY: u32 = 0x0B;
const PAGE_CONSUMER: u32 = 0x0C;
const USAGE_X: u32 = 0x0001_0030;
const USAGE_Y: u32 = 0x0001_0031;
const USAGE_TOUCH_SCREEN: u32 = 0x000D_0004;
const USAGE_TOUCH: u32 = 0x000D_0033;
const USAGE_TIP_SWITCH: u32 = 0x000D_0042;
const USAGE_SCAN_TIME: u32 = 0x000D_0056;

/// The descriptor comes from the car, so bound the work it can ask for.
const MAX_REPORT_BITS: usize = 8 * 1024;

/// Knows where a touchscreen's HID reports say *whether* and *where* a finger touches it.
#[derive(Debug, Default)]
pub(super) struct TouchLayout {
    /// Mask of the bits that are not position (1 = state), by report ID. ID 0 means the device has no report IDs.
    ///
    /// Only contains reports that are safe to coalesce.
    state_masks: HashMap<u8, Vec<u8>>,
    /// Mask of the bits that tell whether each of the fingers is down, by report ID
    touch_masks: HashMap<u8, Vec<u8>>,
    /// Where to find the first finger, by report ID
    contacts: HashMap<u8, Contact>,
    has_ids: bool,
}

/// The first finger, in pixels of the screen
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct TouchSample {
    pub down: bool,
    pub x: f32,
    pub y: f32,
}

#[derive(Debug, Clone, Copy)]
struct Contact {
    touch: Field,
    x: Field,
    y: Field,
}

/// A number in a report
#[derive(Debug, Clone, Copy)]
struct Field {
    start: usize,
    size: usize,
    min: i64,
    max: i64,
}

impl Field {
    fn read(&self, data: &[u8]) -> Option<i64> {
        let value = (0..self.size).try_fold(0i64, |value, i| {
            let bit = self.start + i;
            let byte = data.get(bit / 8)?;
            Some(value | i64::from(byte >> (bit % 8) & 1) << i)
        })?;
        let is_negative = self.min < 0 && value >> (self.size - 1) & 1 == 1;
        Some(if is_negative { value - (1 << self.size) } else { value })
    }

    /// Scales the value to `0..=length`.
    fn position(&self, data: &[u8], length: u32) -> Option<f32> {
        let value = self.read(data)?.clamp(self.min, self.max);
        Some((value - self.min) as f32 / (self.max - self.min) as f32 * length as f32)
    }
}

#[derive(Clone, Copy, Default)]
struct Globals {
    usage_page: u32,
    report_size: usize,
    report_count: usize,
    report_id: u8,
    /// As they are in the descriptor, with the size of their data in bytes
    logical_min: (u32, usize),
    logical_max: (u32, usize),
}

impl Globals {
    /// The limits are signed, but descriptors with a maximum such as 0xFFFF in two bytes mean it unsigned.
    fn logical_range(&self) -> (i64, i64) {
        let signed = |(value, size): (u32, usize)| match size {
            1 => i64::from(value as i8),
            2 => i64::from(value as i16),
            _ => i64::from(value as i32),
        };
        let (min, max) = (signed(self.logical_min), signed(self.logical_max));
        if min >= 0 && max < min {
            (min, i64::from(self.logical_max.0))
        } else {
            (min, max)
        }
    }

    fn field(&self, start: usize) -> Option<Field> {
        let (min, max) = self.logical_range();
        (min < max).then_some(Field {
            start,
            size: self.report_size,
            min,
            max,
        })
    }
}

#[derive(Default)]
struct Report {
    bits: usize,
    position: Vec<(usize, usize)>,
    contacts: Vec<(usize, usize)>,
    buttons: Vec<(usize, usize)>,
    has_relative: bool,
    touch: Option<Field>,
    x: Option<Field>,
    y: Option<Field>,
}

/// What a device can report
struct Reports {
    by_id: HashMap<u8, Report>,
    /// Whether reports start with their ID. If not, there is only one, with ID 0.
    has_ids: bool,
}

impl Reports {
    /// Returns `None` if the descriptor is malformed.
    fn parse(mut desc: &[u8]) -> Option<Self> {
        let mut globals = Globals::default();
        let mut stack = Vec::new();
        let mut usages: Vec<u32> = Vec::new();
        let mut usage_min = None;
        let mut collections: Vec<bool> = Vec::new();
        let mut reports: HashMap<u8, Report> = HashMap::new();
        let mut has_ids = false;

        while let Some((&prefix, rest)) = desc.split_first() {
            // Long items are reserved by the HID specification and unused in practice.
            if prefix == 0xFE {
                return None;
            }

            let size = [0, 1, 2, 4][(prefix & 0x03) as usize];
            let data = rest.get(..size)?;
            desc = &rest[size..];
            let value = data
                .iter()
                .rev()
                .fold(0u32, |acc, byte| (acc << 8) | u32::from(*byte));

            // A 4-byte usage carries its own usage page.
            let usage = if size == 4 { value } else { (globals.usage_page << 16) | value };

            match prefix & 0xFC {
                // Global items
                0x04 => globals.usage_page = value,
                0x14 => globals.logical_min = (value, size),
                0x24 => globals.logical_max = (value, size),
                0x74 => globals.report_size = value as usize,
                0x94 => globals.report_count = value as usize,
                0x84 => {
                    globals.report_id = u8::try_from(value).ok().filter(|id| *id != 0)?;
                    has_ids = true;
                }
                0xA4 => stack.push(globals),
                0xB4 => globals = stack.pop()?,

                // Local items
                0x08 => usages.push(usage),
                0x18 => usage_min = Some(usage),
                0x28 => {
                    let min = usage_min.take()?;
                    if usage < min || (usage - min) as usize > MAX_REPORT_BITS {
                        return None;
                    }
                    usages.extend(min..=usage);
                }

                // Main items
                0xA0 => {
                    let is_application = value == 0x01;
                    let inherited = collections.last().copied().unwrap_or(false);
                    collections.push(inherited || (is_application && usages.last() == Some(&USAGE_TOUCH_SCREEN)));
                    usages.clear();
                    usage_min = None;
                }
                0xC0 => {
                    collections.pop()?;
                    usages.clear();
                    usage_min = None;
                }
                0x80 => {
                    let report = reports.entry(globals.report_id).or_default();
                    let (constant, variable, relative) = (value & 0x01 != 0, value & 0x02 != 0, value & 0x04 != 0);
                    let total = globals.report_size.checked_mul(globals.report_count)?;
                    if total > MAX_REPORT_BITS || report.bits + total > MAX_REPORT_BITS {
                        return None;
                    }

                    if !constant {
                        report.has_relative |= relative;
                    }
                    let is_button = |usage: &u32| matches!(usage >> 16, PAGE_BUTTON | PAGE_TELEPHONY | PAGE_CONSUMER);
                    if !constant && usages.iter().any(is_button) {
                        report.buttons.push((report.bits, report.bits + total));
                    }
                    if !constant && variable && (1..=32).contains(&globals.report_size) && collections.last() == Some(&true) {
                        for i in 0..globals.report_count {
                            let start = report.bits + i * globals.report_size;
                            let usage = usages.get(i).or(usages.last()).copied();
                            match usage {
                                Some(USAGE_X | USAGE_Y | USAGE_SCAN_TIME) => {
                                    report.position.push((start, start + globals.report_size));
                                }
                                Some(USAGE_TOUCH | USAGE_TIP_SWITCH) => {
                                    report.contacts.push((start, start + globals.report_size));
                                }
                                _ => {}
                            }
                            // The first finger comes first
                            let field = match usage {
                                Some(USAGE_TOUCH | USAGE_TIP_SWITCH) => &mut report.touch,
                                Some(USAGE_X) => &mut report.x,
                                Some(USAGE_Y) => &mut report.y,
                                _ => continue,
                            };
                            *field = field.or(match usage {
                                Some(USAGE_TOUCH | USAGE_TIP_SWITCH) => Some(Field {
                                    start,
                                    size: globals.report_size,
                                    min: 0,
                                    max: 1,
                                }),
                                _ => globals.field(start),
                            });
                        }
                    }

                    report.bits += total;
                    usages.clear();
                    usage_min = None;
                }
                0x90 | 0xB0 => {
                    usages.clear();
                    usage_min = None;
                }
                _ => {}
            }
        }

        Some(Self { by_id: reports, has_ids })
    }
}

/// Splits a report into its ID and the rest.
fn split_id(has_ids: bool, report: &[u8]) -> Option<(u8, &[u8])> {
    match has_ids {
        true => report.split_first().map(|(id, data)| (*id, data)),
        false => Some((0, report)),
    }
}

/// Sets the bits of these ranges.
fn mask(bits: usize, ranges: &[(usize, usize)]) -> Vec<u8> {
    let mut mask = vec![0; bits.div_ceil(8)];
    for bit in ranges.iter().flat_map(|(start, end)| *start..*end) {
        mask[bit / 8] |= 1 << (bit % 8);
    }
    mask
}

/// Knows which bits of a device's reports are buttons, as opposed to a knob that is turned or a stick that is moved.
#[derive(Debug)]
pub(super) struct ButtonLayout {
    masks: HashMap<u8, Vec<u8>>,
    has_ids: bool,
}

impl ButtonLayout {
    /// Returns `None` if the descriptor is malformed or the device has no buttons.
    pub fn parse(desc: &[u8]) -> Option<Self> {
        let Reports { by_id, has_ids } = Reports::parse(desc)?;
        let masks: HashMap<_, _> = by_id
            .into_iter()
            .filter(|(_, report)| !report.buttons.is_empty())
            .map(|(id, report)| (id, mask(report.bits, &report.buttons)))
            .collect();
        (!masks.is_empty()).then_some(Self { masks, has_ids })
    }

    /// True if any button is held down.
    pub fn is_pressed(&self, report: &[u8]) -> bool {
        let Some((id, data)) = split_id(self.has_ids, report) else {
            return false;
        };
        self.masks
            .get(&id)
            .is_some_and(|mask| data.iter().zip(mask).any(|(byte, mask)| byte & mask != 0))
    }
}

impl TouchLayout {
    /// Returns `None` if the descriptor is malformed or not that of a touchscreen.
    pub fn parse(desc: &[u8]) -> Option<Self> {
        let Reports { by_id: reports, has_ids } = Reports::parse(desc)?;
        let contacts: HashMap<u8, Contact> = reports
            .iter()
            .filter_map(|(id, report)| {
                let contact = Contact {
                    touch: report.touch?,
                    x: report.x?,
                    y: report.y?,
                };
                Some((*id, contact))
            })
            .collect();
        let touch_masks = reports
            .iter()
            .filter(|(_, report)| !report.contacts.is_empty())
            .map(|(id, report)| (*id, mask(report.bits, &report.contacts)))
            .collect();
        let state_masks: HashMap<u8, Vec<u8>> = reports
            .into_iter()
            // Without a contact bit, lifting a finger could look like a move.
            .filter(|(_, r)| !r.contacts.is_empty() && !r.has_relative && !r.position.is_empty())
            .map(|(id, r)| {
                let position = mask(r.bits, &r.position);
                (id, position.into_iter().map(|byte| !byte).collect())
            })
            .collect();

        (!state_masks.is_empty() || !contacts.is_empty()).then_some(Self {
            state_masks,
            touch_masks,
            contacts,
            has_ids,
        })
    }

    /// Returns the report that lifts all fingers of this one, or `None` if there are none.
    pub fn lifted(&self, report: &[u8]) -> Option<Vec<u8>> {
        let (id, data) = split_id(self.has_ids, report)?;
        let mask = self.touch_masks.get(&id)?;
        let is_touched = data.iter().zip(mask).any(|(byte, mask)| byte & mask != 0);
        is_touched.then(|| {
            let mut lifted = report.to_vec();
            for (byte, mask) in lifted[report.len() - data.len()..].iter_mut().zip(mask) {
                *byte &= !mask;
            }
            lifted
        })
    }

    /// Returns `None` if the report is not about the first finger, or incomplete.
    pub fn decode_touch(&self, report: &[u8], screen_w: u32, screen_h: u32) -> Option<TouchSample> {
        let (id, data) = split_id(self.has_ids, report)?;
        let contact = self.contacts.get(&id)?;
        Some(TouchSample {
            down: contact.touch.read(data)? != 0,
            x: contact.x.position(data, screen_w)?,
            y: contact.y.position(data, screen_h)?,
        })
    }

    /// True if both reports describe the same contacts and buttons, so they differ at most in position.
    pub fn same_state(&self, a: &[u8], b: &[u8]) -> bool {
        let (id, a, b) = if self.has_ids {
            match (a.split_first(), b.split_first()) {
                (Some((id_a, a)), Some((id_b, b))) if id_a == id_b => (*id_a, a, b),
                _ => return false,
            }
        } else {
            (0, a, b)
        };

        let Some(mask) = self.state_masks.get(&id) else { return false };

        a.len() == mask.len()
            && b.len() == mask.len()
            && a.iter()
                .zip(b)
                .zip(mask)
                .all(|((a, b), mask)| (a ^ b) & mask == 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use catplay_hid::{
        KnobReport, MediaButton, MediaButtonsReport, TouchScreenSingleCancelReport, TouchScreenSingleReport, TouchpadOnlyReport,
    };

    /// Two contacts, each with a tip switch, contact ID, X and Y, using report ID 1.
    fn multi_touch_descriptor() -> Vec<u8> {
        let finger = [
            0x05, 0x0D, 0x09, 0x22, 0xA1, 0x02, // Finger collection
            0x09, 0x42, 0x75, 0x01, 0x95, 0x01, 0x81, 0x02, // Tip switch
            0x95, 0x07, 0x81, 0x03, // Padding
            0x09, 0x51, 0x75, 0x08, 0x95, 0x01, 0x81, 0x02, // Contact ID
            0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x75, 0x10, 0x95, 0x02, 0x81, 0x02, // X, Y
            0xC0,
        ];
        let mut desc = vec![0x05, 0x0D, 0x09, 0x04, 0xA1, 0x01, 0x85, 0x01];
        desc.extend(finger);
        desc.extend(finger);
        desc.push(0xC0);
        desc
    }

    #[test]
    fn single_touch_ignores_position_only() {
        let layout = TouchLayout::parse(&TouchScreenSingleReport::descriptor(1280, 720)).expect("touchscreen");
        let at = |touch, x, y| TouchScreenSingleReport::new(touch, x, y).to_bytes();

        assert!(layout.same_state(&at(true, 10, 20), &at(true, 1000, 700)));
        assert!(!layout.same_state(&at(true, 10, 20), &at(false, 10, 20)));
        assert!(!layout.same_state(&at(true, 10, 20), &at(true, 10, 20)[..4]));
    }

    #[test]
    fn multi_touch_keeps_contact_changes() {
        let layout = TouchLayout::parse(&multi_touch_descriptor()).expect("touchscreen");
        let base = [1, 1, 7, 10, 0, 20, 0, 1, 8, 30, 0, 40, 0];

        let mut moved = base;
        moved[3] = 99;
        moved[11] = 77;
        assert!(layout.same_state(&base, &moved));

        for (byte, value) in [(0, 2), (1, 0), (2, 9), (7, 0), (8, 9)] {
            let mut changed = base;
            changed[byte] = value;
            assert!(!layout.same_state(&base, &changed), "byte {byte} is not position");
        }
    }

    #[test]
    fn other_devices_are_not_coalesced() {
        assert!(TouchLayout::parse(&KnobReport::descriptor()).is_none());
        assert!(TouchLayout::parse(&TouchpadOnlyReport::descriptor(100, 100, 10, 10)).is_none());
    }

    #[test]
    fn touchscreen_without_contact_bit_is_not_coalesced() {
        let desc = [
            0x05, 0x0D, 0x09, 0x04, 0xA1, 0x01, 0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x75, 0x10, 0x95, 0x02, 0x81, 0x02, 0xC0,
        ];
        assert!(TouchLayout::parse(&desc).is_none());
    }

    fn sample(down: bool, x: f32, y: f32) -> Option<TouchSample> {
        Some(TouchSample { down, x, y })
    }

    /// The touchscreen of the VW MIB2.5 has a descriptor of the same 62 bytes as [TouchScreenSingleReport].
    #[test]
    fn decodes_a_single_touch_in_screen_pixels() {
        let layout = TouchLayout::parse(&TouchScreenSingleReport::descriptor(1264, 640)).unwrap();
        let at = |down, x, y| layout.decode_touch(&TouchScreenSingleReport::new(down, x, y).to_bytes(), 1264, 640);

        assert_eq!(at(true, 0, 0), sample(true, 0.0, 0.0));
        assert_eq!(at(true, 316, 480), sample(true, 316.0, 480.0));
        assert_eq!(at(false, 1264, 640), sample(false, 1264.0, 640.0));
        assert_eq!(at(true, 9999, 9999), sample(true, 1264.0, 640.0), "beyond the maximum");
        assert_eq!(layout.decode_touch(&[1, 0, 0, 0], 1264, 640), None, "too short");
    }

    #[test]
    fn scales_from_the_logical_range() {
        let layout = TouchLayout::parse(&TouchScreenSingleReport::descriptor(4096, 32767)).unwrap();
        let report = TouchScreenSingleReport::new(true, 1024, 32767).to_bytes();
        assert_eq!(layout.decode_touch(&report, 800, 480), sample(true, 200.0, 480.0));

        // 0xFFFF as a signed maximum would be -1
        let layout = TouchLayout::parse(&TouchScreenSingleReport::descriptor(0xFFFF, 0xFFFF)).unwrap();
        let report = TouchScreenSingleReport::new(true, 0xFFFF, 0).to_bytes();
        assert_eq!(layout.decode_touch(&report, 800, 480), sample(true, 800.0, 0.0));
    }

    #[test]
    fn signed_and_unaligned_fields_are_decoded() {
        let desc = [
            0x05, 0x0D, 0x09, 0x04, 0xA1, 0x01, // Touch screen
            0x09, 0x42, 0x25, 0x01, 0x75, 0x01, 0x95, 0x01, 0x81, 0x02, // Tip switch
            0x05, 0x01, 0x09, 0x30, 0x09, 0x31, // X and Y
            0x17, 0x00, 0xFC, 0xFF, 0xFF, // Logical minimum -1024 in four bytes
            0x26, 0x00, 0x04, // Logical maximum 1024
            0x75, 0x0C, 0x95, 0x02, 0x81, 0x02, // 12 bits each
            0x75, 0x07, 0x95, 0x01, 0x81, 0x03, // Padding
            0xC0,
        ];
        let layout = TouchLayout::parse(&desc).unwrap();
        let report = |x: i32, y: i32| (1 | (x as u32 & 0xFFF) << 1 | (y as u32 & 0xFFF) << 13).to_le_bytes();
        assert_eq!(layout.decode_touch(&report(-1024, 1024), 1000, 500), sample(true, 0.0, 500.0));
        assert_eq!(layout.decode_touch(&report(0, -512), 1000, 500), sample(true, 500.0, 125.0));
    }

    #[test]
    fn first_finger_of_a_multi_touch_report_counts() {
        let mut desc = multi_touch_descriptor();
        desc.splice(0..0, [0x15, 0x00, 0x26, 0xE8, 0x03]); // Logical range 0..=1000
        let layout = TouchLayout::parse(&desc).unwrap();
        let mut report = [1, 1, 7, 0xF4, 0x01, 0xE8, 0x03, 1, 8, 0, 0, 0, 0];
        assert_eq!(layout.decode_touch(&report, 1920, 720), sample(true, 960.0, 720.0));
        report[1] = 0;
        assert_eq!(layout.decode_touch(&report, 1920, 720), sample(false, 960.0, 720.0));
        report[0] = 2;
        assert_eq!(layout.decode_touch(&report, 1920, 720), None, "another report");
    }

    #[test]
    fn touchscreen_that_is_not_coalesced_can_still_be_decoded() {
        let layout = TouchLayout::parse(&TouchScreenSingleCancelReport::descriptor(1280, 720)).unwrap();
        let report = TouchScreenSingleCancelReport::new(true, false, 640, 360).to_bytes();
        assert_eq!(layout.decode_touch(&report, 1280, 720), sample(true, 640.0, 360.0));
        assert!(!layout.same_state(&report, &report));
    }

    #[test]
    fn lifting_changes_nothing_but_the_fingers() {
        let layout = TouchLayout::parse(&TouchScreenSingleReport::descriptor(1280, 720)).unwrap();
        let at = |down| TouchScreenSingleReport::new(down, 640, 360).to_bytes();
        assert_eq!(layout.lifted(&at(true)).as_deref(), Some(at(false).as_slice()));
        assert_eq!(layout.lifted(&at(false)), None);

        // Both fingers, but neither the report ID nor the contact IDs
        let layout = TouchLayout::parse(&multi_touch_descriptor()).unwrap();
        let report = |down| [1, down, 7, 10, 0, 20, 0, down, 9, 30, 0, 40, 0];
        assert_eq!(layout.lifted(&report(1)).as_deref(), Some(report(0).as_slice()));
        assert_eq!(layout.lifted(&[2, 1, 1]), None);
        assert_eq!(layout.lifted(&[]), None);
    }

    #[test]
    fn only_buttons_count_as_pressed() {
        let knob = ButtonLayout::parse(&KnobReport::descriptor()).unwrap();
        let is_pressed = |report: KnobReport| knob.is_pressed(&report.to_bytes());
        assert!(is_pressed(KnobReport::new(true, false, false, 0, 0, 0)));
        assert!(is_pressed(KnobReport::new(false, false, true, 0, 0, 0)));
        assert!(!is_pressed(KnobReport::new(false, false, false, 0, 0, 0)));
        assert!(!is_pressed(KnobReport::new(false, false, false, 5, -5, 1)), "turned and moved");

        let media = ButtonLayout::parse(&MediaButtonsReport::descriptor()).unwrap();
        assert!(media.is_pressed(&MediaButtonsReport::new(MediaButton::PlayPause).to_bytes()));
        assert!(!media.is_pressed(&MediaButtonsReport::new(MediaButton::None).to_bytes()));

        assert!(ButtonLayout::parse(&TouchScreenSingleReport::descriptor(1, 1)).is_none());
        assert!(ButtonLayout::parse(&[0xC0]).is_none());
    }

    #[test]
    fn report_id_is_not_a_button() {
        let mut desc = MediaButtonsReport::descriptor().to_vec();
        // Right after the start of the collection
        desc.splice(6..6, [0x85, 0x03]);
        let media = ButtonLayout::parse(&desc).unwrap();
        assert!(media.is_pressed(&[3, 1]));
        assert!(!media.is_pressed(&[3, 0]), "let go");
        assert!(!media.is_pressed(&[4, 1]), "another report");
        assert!(!media.is_pressed(&[]));
    }

    #[test]
    fn position_without_a_range_is_not_decoded() {
        // The descriptor doesn't say how large the values can get
        let layout = TouchLayout::parse(&multi_touch_descriptor()).unwrap();
        assert_eq!(layout.decode_touch(&[1; 13], 100, 100), None);
    }

    #[test]
    fn malformed_descriptors_are_rejected() {
        let valid = multi_touch_descriptor();
        for end in 0..valid.len() {
            let _ = TouchLayout::parse(&valid[..end]);
        }
        assert!(TouchLayout::parse(&[0xC0]).is_none());
        assert!(TouchLayout::parse(&[0xB4]).is_none());
        // Report count of u32::MAX
        assert!(TouchLayout::parse(&[0x75, 0x08, 0x97, 0xFF, 0xFF, 0xFF, 0xFF, 0x81, 0x02]).is_none());
    }
}
