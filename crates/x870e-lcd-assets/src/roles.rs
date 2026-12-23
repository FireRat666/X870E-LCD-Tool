//! Names of the assets the renderers look up, and the metrics of the fonts.

/// What a font is used for. Fonts are drawn on a line of `height` pixels with the
/// baseline `baseline` pixels below its top, as in the firmware.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FontRole {
    pub name: &'static str,
    pub height: u32,
    pub baseline: u32,
    /// Height of a capital letter.
    pub cap_height: u32,
    /// Advance of the digit 0.
    pub digit_advance: u32,
}

/// The metrics of the six fonts of the hardware monitor and warning screens. They are the
/// numbers of the firmware's getFont_*() constructors and of the `E` and `0` glyphs
/// (generated/fonts/src/Table_font*.cpp).
pub const VALUE_LARGE: FontRole = role("value-large", 144, 130, 91, 116);
pub const VALUE_MEDIUM: FontRole = role("value-medium", 122, 110, 77, 99);
pub const VALUE_SMALL: FontRole = role("value-small", 89, 80, 56, 72);
pub const LABEL_LARGE: FontRole = role("label-large", 101, 85, 62, 47);
pub const LABEL_MEDIUM: FontRole = role("label-medium", 84, 70, 51, 39);
pub const LABEL_SMALL: FontRole = role("label-small", 60, 50, 36, 28);

pub const FONT_ROLES: [FontRole; 6] = [
    VALUE_LARGE,
    VALUE_MEDIUM,
    VALUE_SMALL,
    LABEL_LARGE,
    LABEL_MEDIUM,
    LABEL_SMALL,
];

const fn role(
    name: &'static str,
    height: u32,
    baseline: u32,
    cap_height: u32,
    digit_advance: u32,
) -> FontRole {
    FontRole { name, height, baseline, cap_height, digit_advance }
}

/// Icon and rule of the warning screen.
pub const WARNING_ICON: &str = "warning-icon";
pub const DIVIDER: &str = "divider";

/// Background of a hardware monitor theme: an animation, or else an image.
pub fn theme(style: u8) -> String {
    format!("theme-{style}")
}

/// Background of the warning screen.
pub const WARNING_BACKGROUND: &str = "warning";
/// Background of the streamed dashboard (x870e-lcd-stream).
pub const DASHBOARD_BACKGROUND: &str = "dashboard";

/// Built-in image `index` (0..=5).
pub fn wallpaper(index: u8) -> String {
    format!("wallpaper-{index}")
}

/// Built-in animation `index` (0..=1).
pub fn animation(index: u8) -> String {
    format!("animation-{index}")
}
