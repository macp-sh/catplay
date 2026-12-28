//! What typing does to the name of an iPhone. It follows the keyboard of iOS.

use std::time::{Duration, Instant};

use super::Phone;
use crate::ui::{KeyLayer, RenameView, Shift};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameEditor {
    phone: Phone,
    text: String,
    layer: KeyLayer,
    shift: Shift,
    shift_tapped_at: Option<Instant>,
}

impl NameEditor {
    const DOUBLE_TAP: Duration = Duration::from_millis(350);

    /// Starts out empty unless the user has renamed the iPhone before.
    pub fn new(phone: Phone) -> Self {
        let text = phone.alias.as_deref().unwrap_or_default();
        let mut editor = Self {
            text: text.chars().take(RenameView::MAX_LENGTH).collect(),
            phone,
            layer: KeyLayer::Letters,
            shift: Shift::Off,
            shift_tapped_at: None,
        };
        editor.capitalize();
        editor
    }

    pub fn phone(&self) -> &Phone {
        &self.phone
    }

    pub fn view(&self) -> RenameView {
        RenameView {
            text: self.text.clone(),
            bluetooth_name: self.phone.bluetooth_name.clone(),
            layer: self.layer,
            shift: self.shift,
        }
    }

    /// The name to be kept, or `None` if the iPhone goes by its own.
    pub fn alias(&self) -> Option<String> {
        let name = self.text.trim();
        let is_own = name.is_empty() || self.phone.bluetooth_name.as_deref() == Some(name);
        (!is_own).then(|| name.into())
    }

    pub fn type_key(&mut self, key: char) {
        self.shift_tapped_at = None;
        let is_useless_space = key == ' ' && (self.text.is_empty() || self.text.ends_with(' '));
        if !is_useless_space && self.text.chars().count() < RenameView::MAX_LENGTH {
            let is_upper = self.layer == KeyLayer::Letters && self.shift != Shift::Off;
            self.text
                .push(if is_upper { key.to_ascii_uppercase() } else { key });
        }
        if matches!(key, ' ' | '\'') {
            self.layer = KeyLayer::Letters;
        }
        self.capitalize();
    }

    pub fn erase(&mut self) {
        self.text.pop();
        self.capitalize();
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.capitalize();
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn tap_shift(&mut self, now: Instant) {
        let is_double = self
            .shift_tapped_at
            .replace(now)
            .is_some_and(|last| now.saturating_duration_since(last) < Self::DOUBLE_TAP);
        self.shift = match self.shift {
            Shift::Locked => Shift::Off,
            _ if is_double => Shift::Locked,
            Shift::On => Shift::Off,
            Shift::Off => Shift::On,
        };
    }

    pub fn show_layer(&mut self, layer: KeyLayer) {
        self.layer = layer;
    }

    /// Names and the words in them begin with a capital letter.
    fn capitalize(&mut self) {
        if self.shift != Shift::Locked {
            let is_start = self.text.is_empty() || self.text.ends_with(' ');
            self.shift = if is_start { Shift::On } else { Shift::Off };
        }
    }
}
