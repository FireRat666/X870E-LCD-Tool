//! The window to choose the part of a picture that goes to the panel.

use std::sync::Arc;

use eframe::egui::{self, pos2, vec2, Color32, Pos2, Rect, RichText, Sense, Slider, Stroke, Vec2};
use image::{DynamicImage, RgbImage};

use x870e_lcd_core::{
    calculate_crop_rect, crop_and_scale, encode_to_jpeg, process_image, FitMode, CUSTOM_SLOT_COUNT,
};

use crate::app::App;
use crate::style;
use crate::worker::{color_image, Events, WindowEvent};

const CANVAS: Vec2 = Vec2::new(460.0, 340.0);
/// Distance from a corner at which the mouse takes hold of it.
const GRIP: f32 = 16.0;
const MIN_SCALE: f32 = 0.08;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Drag {
    Move,
    /// Resize by a corner; the signs say which way makes the frame larger.
    Resize(f32, f32),
}

#[derive(Clone, Copy, PartialEq)]
struct Framing {
    fit: FitMode,
    center: (f32, f32),
    scale: f32,
    quality: u8,
}

impl Framing {
    fn apply(&self, image: &DynamicImage) -> RgbImage {
        match self.fit {
            FitMode::Cover => crop_and_scale(image, self.center, self.scale),
            fit => process_image(image, fit),
        }
    }
}

pub struct CropWindow {
    name: String,
    pub slot: u8,
    image: Arc<DynamicImage>,
    source: egui::TextureHandle,
    framing: Framing,
    drag: Option<Drag>,
    preview: Option<egui::TextureHandle>,
    kilobytes: usize,
    /// The framing the last preview was asked for, and whether it is still being made.
    asked: Option<Framing>,
    running: bool,
}

enum Action {
    Close,
    Upload,
}

impl CropWindow {
    pub fn new(
        ctx: &egui::Context,
        name: String,
        slot: u8,
        image: Arc<DynamicImage>,
        shown: egui::ColorImage,
        quality: u8,
    ) -> Self {
        Self {
            name,
            slot,
            image,
            source: ctx.load_texture("crop_source", shown, Default::default()),
            framing: Framing { fit: FitMode::Cover, center: (0.5, 0.5), scale: 1.0, quality },
            drag: None,
            preview: None,
            kilobytes: 0,
            asked: None,
            running: false,
        }
    }

    /// Ignores a preview that a window which is closed now has asked for.
    pub fn set_preview(&mut self, ctx: &egui::Context, of: &Arc<DynamicImage>, image: egui::ColorImage, kilobytes: usize) {
        if !Arc::ptr_eq(of, &self.image) {
            return;
        }
        self.running = false;
        self.kilobytes = kilobytes;
        self.preview = Some(ctx.load_texture("crop_preview", image, Default::default()));
    }

    /// Makes the preview on another thread, one at a time.
    fn update_preview(&mut self, events: &Events) {
        if self.running || self.asked == Some(self.framing) {
            return;
        }
        self.running = true;
        self.asked = Some(self.framing);
        let (image, framing) = (self.image.clone(), self.framing);
        events.run(move || {
            let picture = framing.apply(&image);
            let bytes = encode_to_jpeg(&picture, framing.quality).map_or(0, |jpeg| jpeg.len());
            let small = image::imageops::thumbnail(&picture, 360, 640);
            WindowEvent::CropPreview { of: image, image: color_image(&small), kilobytes: bytes.div_ceil(1024) }
        });
    }

    fn canvas(&mut self, ui: &mut egui::Ui) {
        let (w, h) = (self.image.width().max(1) as f32, self.image.height().max(1) as f32);
        let size = vec2(w, h) * (CANVAS.x / w).min(CANVAS.y / h);
        let (canvas, response) = ui.allocate_exact_size(size, Sense::click_and_drag());
        let painter = ui.painter_at(canvas.expand(4.0));
        let uv = Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0));
        painter.image(self.source.id(), canvas, uv, Color32::WHITE);

        if self.framing.fit != FitMode::Cover {
            let text = match self.framing.fit {
                FitMode::Stretch => "Stretched to 720 x 1280",
                _ => "The whole picture, with black bars",
            };
            let font = egui::FontId::proportional(14.0);
            let at = canvas.center() + vec2(1.0, 1.0);
            painter.text(at, egui::Align2::CENTER_CENTER, text, font.clone(), Color32::BLACK);
            painter.text(canvas.center(), egui::Align2::CENTER_CENTER, text, font, Color32::WHITE);
            return;
        }

        self.handle_mouse(ui, &response, canvas);
        let frame = self.frame(canvas);
        let dim = Color32::from_rgba_unmultiplied(0, 0, 0, 170);
        let (c, f) = (canvas, frame);
        for part in [
            Rect::from_min_max(c.min, pos2(c.max.x, f.min.y)),
            Rect::from_min_max(pos2(c.min.x, f.max.y), c.max),
            Rect::from_min_max(pos2(c.min.x, f.min.y), pos2(f.min.x, f.max.y)),
            Rect::from_min_max(pos2(f.max.x, f.min.y), pos2(c.max.x, f.max.y)),
        ] {
            painter.rect_filled(part, 0.0, dim);
        }
        let (dark, light) = (Stroke::new(2.0_f32, Color32::from_gray(20)), Stroke::new(2.0_f32, Color32::WHITE));
        painter.rect_stroke(f, 0.0, dark, egui::StrokeKind::Middle);
        let outline = [f.left_top(), f.right_top(), f.right_bottom(), f.left_bottom(), f.left_top()];
        painter.extend(egui::Shape::dashed_line(&outline, light, 6.0, 5.0));
        let corner = Stroke::new(3.0_f32, style::RED);
        for (at, dx, dy) in corners(f) {
            painter.line_segment([at, at - vec2(14.0 * dx, 0.0)], corner);
            painter.line_segment([at, at - vec2(0.0, 14.0 * dy)], corner);
        }
    }

    /// The chosen part on the canvas.
    fn frame(&self, canvas: Rect) -> Rect {
        let (x0, y0, x1, y1) = self.crop_rect();
        let at = |x, y| canvas.min + vec2(x * canvas.width(), y * canvas.height());
        Rect::from_min_max(at(x0, y0), at(x1, y1))
    }

    fn crop_rect(&self) -> (f32, f32, f32, f32) {
        let (w, h) = (self.image.width(), self.image.height());
        calculate_crop_rect(w, h, self.framing.center, self.framing.scale)
    }

    fn handle_mouse(&mut self, ui: &egui::Ui, response: &egui::Response, canvas: Rect) {
        let frame = self.frame(canvas);
        let grip = |at: Pos2| {
            let corner = corners(frame).into_iter().find(|(c, ..)| c.distance(at) < GRIP);
            match corner {
                Some((_, dx, dy)) => Some(Drag::Resize(dx, dy)),
                None => frame.contains(at).then_some(Drag::Move),
            }
        };
        let framing = &mut self.framing;
        if let Some(at) = response.hover_pos() {
            match self.drag.or_else(|| grip(at)) {
                Some(Drag::Resize(x, y)) if x == y => ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeNwSe),
                Some(Drag::Resize(..)) => ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeNeSw),
                Some(Drag::Move) if response.dragged() => ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing),
                Some(Drag::Move) => ui.ctx().set_cursor_icon(egui::CursorIcon::Grab),
                None => {}
            }
            let scroll = ui.input(|i| i.raw_scroll_delta.y);
            if scroll != 0.0 {
                framing.scale = (framing.scale + scroll * 0.002).clamp(MIN_SCALE, 1.0);
            }
        }
        if response.drag_started() {
            // The place where the button went down, not where the drag was noticed
            self.drag = ui.input(|i| i.pointer.press_origin()).and_then(grip);
        }
        if response.dragged() {
            let delta = response.drag_delta();
            match self.drag {
                Some(Drag::Move) => {
                    framing.center.0 += delta.x / canvas.width();
                    framing.center.1 += delta.y / canvas.height();
                }
                Some(Drag::Resize(x, y)) => {
                    let change = (delta.x * x + delta.y * y) * 0.5 / canvas.width().min(canvas.height());
                    framing.scale = (framing.scale + change).clamp(MIN_SCALE, 1.0);
                }
                None => {}
            }
        }
        if response.drag_stopped() {
            self.drag = None;
        }
        // The frame stops at the edges of the picture. Take over its real centre, or it
        // would stick there until the mouse has moved all the way back.
        let (x0, y0, x1, y1) = self.crop_rect();
        self.framing.center = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
    }

    fn contents(&mut self, ui: &mut egui::Ui, occupied: bool, blocked: Option<&str>) -> Option<Action> {
        let mut action = None;
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                ui.set_width(CANVAS.x);
                style::hint(ui, "Drag the frame to move it. Drag a corner or turn the wheel to resize it.");
                ui.add_space(4.0);
                self.canvas(ui);
                ui.add_space(6.0);
                let framing = &mut self.framing;
                style::row(ui, "Scaling", |ui| scaling(ui, &mut framing.fit));
                style::row(ui, "Size of the frame", |ui| {
                    let cover = framing.fit == FitMode::Cover;
                    // The slider rounds its value and calls that a change, which would undo small steps of
                    // the mouse. With a rounded one only the user makes a change.
                    let mut percent = (framing.scale * 100.0).round();
                    let slider = Slider::new(&mut percent, MIN_SCALE * 100.0..=100.0).suffix("%").fixed_decimals(0);
                    if ui.add_enabled(cover, slider).changed() {
                        framing.scale = percent / 100.0;
                    }
                    if style::button(ui, "Reset", (!cover).then_some("Only for Cover")) {
                        (framing.center, framing.scale) = ((0.5, 0.5), 1.0);
                    }
                });
                style::row(ui, "JPEG quality", |ui| {
                    ui.add(Slider::new(&mut framing.quality, 50..=100).suffix("%"));
                });
                style::row(ui, "Upload to slot", |ui| {
                    ui.add(egui::DragValue::new(&mut self.slot).range(0..=CUSTOM_SLOT_COUNT - 1));
                    if occupied {
                        style::note(ui, "Replaces the image in this slot", style::AMBER);
                    } else {
                        style::note(ui, "Free", style::GREEN);
                    }
                });
            });
            // no separator: a vertical one takes all the height and hides the buttons
            ui.add_space(12.0);
            ui.vertical(|ui| {
                ui.label(RichText::new("On the panel").strong());
                let (rect, _) = ui.allocate_exact_size(vec2(200.0, 200.0 * 16.0 / 9.0), Sense::hover());
                ui.painter().rect_filled(rect, 0.0, Color32::BLACK);
                if let Some(preview) = &self.preview {
                    let uv = Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0));
                    ui.painter().image(preview.id(), rect, uv, Color32::WHITE);
                }
                let edge = Stroke::new(1.0_f32, style::EDGE);
                ui.painter().rect_stroke(rect, 0.0, edge, egui::StrokeKind::Outside);
                ui.set_max_width(210.0);
                style::hint(ui, format!("{} x {} pixels", self.image.width(), self.image.height()));
                style::hint(ui, format!("Upload size: about {} KB", self.kilobytes));
            });
        });
        ui.separator();
        ui.horizontal(|ui| {
            if style::primary_button(ui, &format!("Upload to slot {}", self.slot), blocked) {
                action = Some(Action::Upload);
            }
            if style::button(ui, "Cancel", None) {
                action = Some(Action::Close);
            }
        });
        action
    }
}

/// The corners with the directions that lead out of the frame.
fn corners(f: Rect) -> [(Pos2, f32, f32); 4] {
    [
        (f.left_top(), -1.0, -1.0),
        (f.right_top(), 1.0, -1.0),
        (f.left_bottom(), -1.0, 1.0),
        (f.right_bottom(), 1.0, 1.0),
    ]
}

/// The choice between the ways to fill the screen.
pub fn scaling(ui: &mut egui::Ui, fit: &mut FitMode) {
    ui.radio_value(fit, FitMode::Cover, "Cover").on_hover_text("Fill the screen, cut off the rest");
    ui.radio_value(fit, FitMode::Fit, "Fit").on_hover_text("Show the whole picture with black bars");
    ui.radio_value(fit, FitMode::Stretch, "Stretch").on_hover_text("Fill the screen, change the shape");
}

impl App {
    pub fn crop_window(&mut self, ctx: &egui::Context) {
        let blocked = self.blocked();
        let Some(crop) = &mut self.crop else { return };
        let occupied = self.catalog.is_occupied(crop.slot);
        let mut open = true;
        let mut action = None;
        egui::Window::new(format!("Upload {}", crop.name))
            .id(egui::Id::new("crop"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .vscroll(true)
            .default_height((ctx.screen_rect().height() - 70.0).min(560.0))
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| action = crop.contents(ui, occupied, blocked));
        crop.update_preview(&self.events);
        match action {
            Some(Action::Upload) => {
                if let Some(crop) = self.crop.take() {
                    self.upload_framed(crop);
                }
            }
            Some(Action::Close) => self.crop = None,
            None if !open => self.crop = None,
            None => {}
        }
    }

    fn upload_framed(&mut self, crop: CropWindow) {
        let CropWindow { name, slot, image, framing, .. } = crop;
        self.upload(slot, name, framing.quality, move || Ok(framing.apply(&image)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::Event;
    use x870e_lcd_core::{PANEL_HEIGHT, PANEL_WIDTH};

    /// Verifies that moving and the four corners are told apart.
    #[test]
    fn test_crop_drag_handle_variants() {
        let frame = Rect::from_min_max(Pos2::ZERO, pos2(90.0, 160.0));
        let mut handles = vec![Drag::Move];
        handles.extend(corners(frame).into_iter().map(|(_, dx, dy)| Drag::Resize(dx, dy)));
        assert_eq!(handles.len(), 5);
        for (i, a) in handles.iter().enumerate() {
            for (j, b) in handles.iter().enumerate() {
                assert_eq!(a == b, i == j);
            }
        }
    }

    /// Verifies that each fit mode gives a picture with the dimensions of the panel.
    #[test]
    fn test_crop_generates_panel_sized_picture() {
        let image = DynamicImage::ImageRgb8(RgbImage::new(400, 300));
        for fit in [FitMode::Cover, FitMode::Fit, FitMode::Stretch] {
            let framing = Framing { fit, center: (0.5, 0.5), scale: 1.0, quality: 85 };
            assert_eq!(framing.apply(&image).dimensions(), (PANEL_WIDTH, PANEL_HEIGHT));
        }
    }

    /// Verifies the preview texture and the estimated size of the crop window.
    #[test]
    fn test_crop_window_update_preview() {
        let ctx = egui::Context::default();
        let (events, rx) = Events::new(&ctx);
        let image = Arc::new(DynamicImage::ImageRgb8(RgbImage::new(100, 100)));
        let shown = egui::ColorImage::example();
        let mut crop = CropWindow::new(&ctx, "test.jpg".to_string(), 2, image, shown, 80);

        crop.update_preview(&events);
        assert!(crop.running);
        let Ok(Event::Window(WindowEvent::CropPreview { of, image, kilobytes })) = rx.recv() else {
            panic!("no preview");
        };
        let other = Arc::new(DynamicImage::ImageRgb8(RgbImage::new(100, 100)));
        crop.set_preview(&ctx, &other, image.clone(), 9999);
        assert!(crop.running && crop.preview.is_none(), "that of another window is ignored");
        crop.set_preview(&ctx, &of, image, kilobytes);
        assert!(crop.preview.is_some());
        assert!(!crop.running && crop.asked == Some(crop.framing));
        assert!(crop.kilobytes > 0);
    }

    #[test]
    fn a_corner_follows_a_slow_mouse() {
        let ctx = egui::Context::default();
        let image = Arc::new(DynamicImage::ImageRgb8(RgbImage::new(100, 100)));
        let mut crop = CropWindow::new(&ctx, "a".into(), 0, image, egui::ColorImage::example(), 80);
        let mut draw = |events: Vec<egui::Event>| {
            let input = egui::RawInput { events, ..Default::default() };
            let output = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| crop.contents(ui, false, None));
            });
            (output.platform_output.cursor_icon, crop.framing.scale)
        };
        // The first place from the top at which the cursor tells of a corner is the top left one.
        let places = (0..60).flat_map(|y| (0..60).map(move |x| pos2(x as f32 * 8.0, y as f32 * 8.0)));
        let corner = places.into_iter().find(|at| {
            draw(vec![egui::Event::PointerMoved(*at)]);
            draw(vec![]).0 == egui::CursorIcon::ResizeNwSe
        });
        let corner = corner.expect("a corner");
        let button = |pos, pressed| egui::Event::PointerButton {
            pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default(),
        };
        draw(vec![button(corner, true)]);
        for step in 1..=40 {
            draw(vec![egui::Event::PointerMoved(corner + Vec2::splat(step as f32))]);
        }
        // 40 of the 340 points of the canvas, less those before it counts as a drag
        let (_, scale) = draw(vec![button(corner + Vec2::splat(40.0), false)]);
        assert!((0.87..0.91).contains(&scale), "{scale}");
        assert_eq!(draw(vec![]).1, scale, "it stays there");
    }
}
