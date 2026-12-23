//! Colours and small building blocks, so that all parts of the window look the same.

use eframe::egui::{self, Color32, RichText, Ui, Vec2};

pub const RED: Color32 = Color32::from_rgb(220, 20, 60);
pub const GREEN: Color32 = Color32::from_rgb(70, 200, 90);
pub const AMBER: Color32 = Color32::from_rgb(255, 180, 80);
pub const ERROR: Color32 = Color32::from_rgb(255, 95, 95);
pub const DIM: Color32 = Color32::from_rgb(150, 150, 168);
pub const PANEL: Color32 = Color32::from_rgb(18, 18, 26);
pub const CARD: Color32 = Color32::from_rgb(22, 22, 32);
pub const EDGE: Color32 = Color32::from_rgb(50, 50, 66);

/// Width of the names in front of the controls, so that these line up.
const NAME_WIDTH: f32 = 130.0;

pub fn apply(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.override_text_color = Some(Color32::from_rgb(235, 235, 235));
    visuals.widgets.active.bg_fill = RED;
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(180, 20, 50);
    visuals.selection.bg_fill = RED;
    ctx.set_visuals(visuals);
    // One height for all controls, so that they line up in a row
    ctx.style_mut(|style| style.spacing.interact_size.y = 24.0);
}

/// The box of a section.
fn section_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(CARD)
        .stroke(egui::Stroke::new(1.0_f32, EDGE))
        .inner_margin(egui::Margin::symmetric(14, 10))
        .corner_radius(6.0)
}

/// A titled box around controls that belong together.
pub fn section<R>(ui: &mut Ui, title: &str, content: impl FnOnce(&mut Ui) -> R) -> R {
    let result = section_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new(title.to_uppercase()).size(11.0).monospace().color(DIM));
        ui.add_space(6.0);
        content(ui)
    });
    ui.add_space(8.0);
    result.inner
}

/// A line with a name and its controls, which wrap in a narrow window.
pub fn row<R>(ui: &mut Ui, name: &str, content: impl FnOnce(&mut Ui) -> R) -> R {
    let result = ui.horizontal_wrapped(|ui| {
        let size = Vec2::new(NAME_WIDTH, ui.spacing().interact_size.y);
        ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.set_min_width(NAME_WIDTH);
            ui.label(RichText::new(name).color(Color32::from_rgb(190, 190, 208)));
        });
        content(ui)
    });
    ui.add_space(4.0);
    result.inner
}

/// Replaces the unit symbols of the panel's fonts, which the font of the window lacks.
pub fn plain_units(value: &str) -> String {
    value.replace('\u{2103}', " °C").replace('\u{3393}', " GHz")
}

/// A coloured dot and a word.
pub fn status(ui: &mut Ui, text: &str, color: Color32) {
    ui.label(RichText::new(text).color(color).strong());
    let (dot, _) = ui.allocate_exact_size(Vec2::splat(10.0), egui::Sense::hover());
    ui.painter().circle_filled(dot.center(), 4.0, color);
}

/// Small explanation below a control.
pub fn hint(ui: &mut Ui, text: impl Into<String>) {
    ui.label(RichText::new(text).size(11.0).color(DIM));
}

pub fn note(ui: &mut Ui, text: impl Into<String>, color: Color32) {
    ui.label(RichText::new(text).size(11.0).color(color));
}

/// A button that says why it is disabled.
pub fn button(ui: &mut Ui, text: &str, blocked: Option<&str>) -> bool {
    let button = egui::Button::new(text).min_size(Vec2::new(64.0, 24.0));
    add_button(ui, button, blocked)
}

/// The main action of a group.
pub fn primary_button(ui: &mut Ui, text: &str, blocked: Option<&str>) -> bool {
    let text = RichText::new(text).strong().color(Color32::WHITE);
    let button = egui::Button::new(text).fill(RED).min_size(Vec2::new(64.0, 26.0));
    add_button(ui, button, blocked)
}

fn add_button(ui: &mut Ui, button: egui::Button, blocked: Option<&str>) -> bool {
    let response = ui.add_enabled(blocked.is_none(), button);
    match blocked {
        Some(reason) => response.on_disabled_hover_text(reason).clicked(),
        None => response.clicked(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies that section frame styling creates expected visual properties.
    #[test]
    fn test_section_frame_style() {
        let frame = section_frame();
        assert_eq!(frame.fill, CARD);
        assert_eq!(frame.stroke.color, EDGE);
        assert_eq!(frame.stroke.width, 1.0);
    }
}
