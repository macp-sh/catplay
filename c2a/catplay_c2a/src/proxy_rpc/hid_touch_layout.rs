use std::collections::HashMap;

const USAGE_X: u32 = 0x0001_0030;
const USAGE_Y: u32 = 0x0001_0031;
const USAGE_TOUCH_SCREEN: u32 = 0x000D_0004;
const USAGE_TOUCH: u32 = 0x000D_0033;
const USAGE_TIP_SWITCH: u32 = 0x000D_0042;
const USAGE_SCAN_TIME: u32 = 0x000D_0056;

/// The descriptor comes from the car, so bound the work it can ask for.
const MAX_REPORT_BITS: usize = 8 * 1024;

/// Tells which bits of a touchscreen's HID reports only say *where* a finger is.
#[derive(Debug, Default)]
pub(super) struct TouchLayout {
    /// Mask of the bits that are not position (1 = state), by report ID. ID 0 means the device has no report IDs.
    state_masks: HashMap<u8, Vec<u8>>,
    has_ids: bool,
}

#[derive(Clone, Copy, Default)]
struct Globals {
    usage_page: u32,
    report_size: usize,
    report_count: usize,
    report_id: u8,
}

#[derive(Default)]
struct Report {
    bits: usize,
    position: Vec<(usize, usize)>,
    has_contact: bool,
    has_relative: bool,
}

impl TouchLayout {
    /// Returns `None` if the descriptor is malformed or has no touchscreen report that is safe to coalesce.
    pub fn parse(mut desc: &[u8]) -> Option<Self> {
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
                    if !constant && variable && globals.report_size > 0 && collections.last() == Some(&true) {
                        for i in 0..globals.report_count {
                            let start = report.bits + i * globals.report_size;
                            match usages.get(i).or(usages.last()) {
                                Some(&(USAGE_X | USAGE_Y | USAGE_SCAN_TIME)) => {
                                    report.position.push((start, start + globals.report_size));
                                }
                                Some(&(USAGE_TOUCH | USAGE_TIP_SWITCH)) => report.has_contact = true,
                                _ => {}
                            }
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

        let state_masks: HashMap<u8, Vec<u8>> = reports
            .into_iter()
            // Without a contact bit, lifting a finger could look like a move.
            .filter(|(_, r)| r.has_contact && !r.has_relative && !r.position.is_empty())
            .map(|(id, r)| {
                let mut mask = vec![0xFFu8; r.bits.div_ceil(8)];
                for bit in r.position.iter().flat_map(|(start, end)| *start..*end) {
                    mask[bit / 8] &= !(1 << (bit % 8));
                }
                (id, mask)
            })
            .collect();

        (!state_masks.is_empty()).then_some(Self { state_masks, has_ids })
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
    use catplay_hid::{KnobReport, TouchScreenSingleReport, TouchpadOnlyReport};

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
