//! The text fields of the panel's screens, copied from the sources of its firmware
//! (version 0109, src/touchgfx).

use x870e_lcd_assets::firmware::Colors;
use x870e_lcd_assets::roles::*;
use x870e_lcd_core::protocol::packet_telemetry;
use x870e_lcd_core::HwLayout;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    Label,
    Value,
    /// Label in the centre of theme 3.
    Title,
}

impl Color {
    pub fn rgb(self, colors: &Colors) -> [u8; 3] {
        match self {
            Color::Label => colors.label,
            Color::Value => colors.value,
            Color::Title => colors.title,
        }
    }
}

/// Text of a field: the label or the value of a slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Text {
    Label(usize),
    Value(usize),
}

/// A `TextArea`. It draws one line that starts at its top and is clipped to its rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Field {
    pub text: Text,
    pub rect: Rect,
    pub font: FontRole,
    pub align: Align,
    pub color: Color,
}

const fn field(
    text: Text,
    (x, y, w, h): (i32, i32, i32, i32),
    font: FontRole,
    align: Align,
    color: Color,
) -> Field {
    Field { text, rect: Rect { x, y, w, h }, font, align, color }
}

use Align::{Center, Left, Right};
use Text::{Label, Value};

/// Themes other than 3: Screen_HwInfo_GeneralView::setupLayout
/// (gui/src/screen_hwinfo_general_screen/Screen_HwInfo_GeneralView.cpp:42). Fonts and
/// alignment are those of T_WILDCARD_13 to 16 (texts/src/TypedTextDatabase.cpp).
const SINGLE: [Field; 2] = [
    field(Label(0), (20, 502, 670, 105), LABEL_LARGE, Left, Color::Label),
    field(Value(0), (15, 579, 670, 140), VALUE_LARGE, Left, Color::Value),
];
const DUAL: [Field; 4] = [
    field(Label(0), (20, 319, 670, 105), LABEL_LARGE, Left, Color::Label),
    field(Label(1), (20, 686, 670, 105), LABEL_LARGE, Left, Color::Label),
    field(Value(0), (15, 396, 670, 140), VALUE_LARGE, Left, Color::Value),
    field(Value(1), (15, 763, 670, 140), VALUE_LARGE, Left, Color::Value),
];
/// Slot 0 is the large one in the middle, slot 1 is above and slot 2 below it.
const TRIPLE: [Field; 6] = [
    field(Label(0), (20, 502, 670, 105), LABEL_LARGE, Left, Color::Label),
    field(Label(1), (20, 165, 670, 86), LABEL_MEDIUM, Left, Color::Label),
    field(Label(2), (20, 859, 670, 86), LABEL_MEDIUM, Left, Color::Label),
    field(Value(0), (15, 579, 670, 140), VALUE_LARGE, Left, Color::Value),
    field(Value(1), (15, 243, 670, 120), VALUE_MEDIUM, Left, Color::Value),
    field(Value(2), (15, 937, 670, 120), VALUE_MEDIUM, Left, Color::Value),
];

/// Theme 3 has a screen of its own ("Style4", Screen_HwInfo_Style4ViewBase.cpp): slot 0 in
/// the middle, slots 1 to 4 at the top left, bottom right, bottom left and top right.
const THEME_3: [Field; 10] = [
    field(Label(0), (110, 520, 500, 90), LABEL_MEDIUM, Center, Color::Title),
    field(Label(1), (22, 242, 337, 60), LABEL_SMALL, Left, Color::Label),
    field(Label(2), (361, 975, 337, 60), LABEL_SMALL, Right, Color::Label),
    field(Label(3), (22, 975, 337, 60), LABEL_SMALL, Left, Color::Label),
    field(Label(4), (361, 242, 337, 60), LABEL_SMALL, Right, Color::Label),
    field(Value(0), (90, 578, 520, 200), VALUE_MEDIUM, Center, Color::Value),
    field(Value(1), (18, 102, 342, 150), VALUE_SMALL, Left, Color::Value),
    field(Value(2), (356, 1025, 342, 150), VALUE_SMALL, Right, Color::Value),
    field(Value(3), (18, 1025, 342, 150), VALUE_SMALL, Left, Color::Value),
    field(Value(4), (356, 102, 342, 150), VALUE_SMALL, Right, Color::Value),
];

/// Screen_HwInfo_WarningViewBase.cpp. The images are drawn first, at these places.
pub const WARNING: [Field; 2] = [
    field(Value(0), (34, 386, 652, 130), VALUE_LARGE, Center, Color::Value),
    field(Label(0), (34, 308, 652, 102), LABEL_LARGE, Center, Color::Label),
];
pub const WARNING_ICON_AT: (i32, i32) = (296, 659);
pub const DIVIDER_AT: (i32, i32) = (50, 582);

/// The text fields of a hardware monitor page, in drawing order.
pub fn monitor_fields(layout: HwLayout, theme: u8) -> Vec<Field> {
    // Model::tick (gui/src/model/Model.cpp): style 3 goes to the Style4 screen, which shows
    // the title row and as many of the corners as the page has rows.
    if theme == 3 {
        let rows = layout as usize;
        let shown = |f: &&Field| match f.text {
            Label(slot) | Value(slot) => slot <= rows,
        };
        return THEME_3.iter().filter(shown).copied().collect();
    }
    match layout {
        HwLayout::Triple => TRIPLE.to_vec(),
        HwLayout::Dual => DUAL.to_vec(),
        // The general screen has no layout for five slots: it falls back to one.
        HwLayout::Single | HwLayout::Multi => SINGLE.to_vec(),
    }
}

/// Label and value of a slot as the panel stores them, in code points.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SlotText {
    pub label: Vec<u32>,
    pub value: Vec<u32>,
}

impl SlotText {
    /// Follows a label and a value through the packet the tool sends and the limits of the
    /// firmware: HwMon_UpdateTelemetrySlot (src/usb/usb_streaming.c:171) keeps 17 bytes of
    /// the label and 11 bytes of the value.
    pub fn from_host(label: &str, value: &str) -> Self {
        let packet = packet_telemetry(0, label, value);
        Self {
            label: from_utf8(c_string(&packet[3..], 17)),
            value: from_utf8(c_string(&packet[21..], 11)),
        }
    }
}

/// strlcpy with room for `max` characters.
fn c_string(bytes: &[u8], max: usize) -> &[u8] {
    let bytes = &bytes[..bytes.len().min(max)];
    &bytes[..bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len())]
}

/// Unicode::fromUTF8 (touchgfx_lib/Unicode.cpp:747): bytes that are not part of a whole
/// character of up to three bytes are left out. So is a character the limit cut in two.
fn from_utf8(mut s: &[u8]) -> Vec<u32> {
    let mut out = Vec::new();
    while let Some(&first) = s.first() {
        let next = |i: usize| s.get(i).filter(|&b| b & 0xC0 == 0x80).map(|b| u32::from(b & 0x3F));
        let first = u32::from(first);
        let (code, len) = match (first, next(1), next(2)) {
            (0..=0x7F, _, _) => (Some(first), 1),
            (0xC0..=0xDF, Some(a), _) => (Some((first & 0x1F) << 6 | a), 2),
            (0xE0..=0xEF, Some(a), Some(b)) => (Some((first & 0xF) << 12 | a << 6 | b), 3),
            _ => (None, 1),
        };
        out.extend(code);
        s = &s[len..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn string(s: &str) -> Vec<u32> {
        s.chars().map(u32::from).collect()
    }

    #[test]
    fn text_limits_of_the_firmware() {
        let text = SlotText::from_host("12345678901234567890", "Ryzen 9 9950X3D");
        assert_eq!(text.label, string("12345678901234567"));
        assert_eq!(text.value, string("Ryzen 9 995"));
        // the three bytes of the unit fit just so, or not at all
        assert_eq!(SlotText::from_host("", "12345.78\u{2103}").value, string("12345.78\u{2103}"));
        assert_eq!(SlotText::from_host("", "12345.789\u{2103}").value, string("12345.789"));
        assert_eq!(SlotText::from_host("", "\u{1F600}1").value, string("1"));
    }

    #[test]
    fn fields_of_each_layout() {
        for theme in 0..=4 {
            let counts = [HwLayout::Single, HwLayout::Dual, HwLayout::Triple, HwLayout::Multi]
                .map(|l| monitor_fields(l, theme).len());
            assert_eq!(counts, if theme == 3 { [2, 4, 6, 10] } else { [2, 4, 6, 2] });
        }
        for field in monitor_fields(HwLayout::Multi, 3) {
            let r = field.rect;
            assert!(r.x >= 0 && r.x + r.w <= 720 && r.y >= 0 && r.y + r.h <= 1280);
        }
    }
}
