//! The contents of the tabs, except that of the user's own animations.

use eframe::egui::{self, pos2, Color32, ComboBox, RichText, Sense, Slider, Stroke, Ui, Vec2};

use x870e_lcd_assets::pack::check_pack_id;
use x870e_lcd_assets::roles::{self, FONT_ROLES};
use x870e_lcd_assets::{extract::extract, list_packs, packs_dir};
use x870e_lcd_core::{HwLayout, SensorMetric, CUSTOM_SLOT_COUNT};

use crate::app::{layout_name, App, GalleryImage, View};
use crate::crop::scaling;
use crate::style::{self, button, hint, note, primary_button, row, section};
use crate::worker::{color_image, Command, WindowEvent};

const CARD: Vec2 = Vec2::new(90.0, 160.0);

fn theme_name(theme: u8) -> String {
    match theme {
        3 => "Theme 3 (own layout)".to_string(),
        4 => "Theme 4 (BIOS Flashback video)".to_string(),
        n => format!("Theme {n}"),
    }
}

impl App {
    pub fn display_tab(&mut self, ui: &mut Ui) {
        let blocked = self.blocked();

        section(ui, "Power and backlight", |ui| {
            row(ui, "Screen", |ui| {
                if button(ui, "Turn on", blocked) {
                    self.turn_on();
                }
                if button(ui, "Turn off", blocked) {
                    self.show(View::Off);
                }
            });
            row(ui, "Brightness", |ui| {
                let slider = Slider::new(&mut self.brightness, 0..=100).suffix("%");
                let response = ui.add_enabled(blocked.is_none(), slider);
                // Sent once the slider is released: the panel saves each change to its flash.
                if response.drag_stopped() || response.changed() && !response.dragged() {
                    self.send_brightness();
                }
            });
            row(ui, "Brightness presets", |ui| {
                for percent in [25, 50, 75, 100] {
                    let preset = egui::Button::new(format!("{percent}%")).selected(self.brightness == percent);
                    if ui.add_enabled(blocked.is_none(), preset).clicked() {
                        self.brightness = percent;
                        self.send_brightness();
                    }
                }
            });
            let mut standby = self.standby;
            let text = "Keep the screen on while the PC sleeps or is off";
            if ui.add_enabled(blocked.is_none(), egui::Checkbox::new(&mut standby, text)).changed() {
                self.standby = standby;
                self.send(Command::DisplayOptions { brightness: None, standby: Some(standby) });
            }
            hint(ui, "The panel then plays built-in animation 0 on standby power. It saves these settings.");
        });

        section(ui, "What the panel shows", |ui| {
            row(ui, "Hardware monitor", |ui| {
                self.layout_controls(ui, "display");
                if button(ui, "Show on panel", blocked) {
                    self.show(self.monitor_view());
                }
            });
            row(ui, "Factory wallpaper", |ui| {
                let before = self.wallpaper;
                choice(ui, "wallpaper", &mut self.wallpaper, 0..=5, |n| format!("Wallpaper {n}"));
                if self.wallpaper != before {
                    self.look_at(View::Wallpaper(self.wallpaper));
                }
                if button(ui, "Show on panel", blocked) {
                    self.show(View::Wallpaper(self.wallpaper));
                }
            });
            row(ui, "Built-in animation", |ui| {
                let before = self.animation;
                choice(ui, "animation", &mut self.animation, 0..=1, |n| format!("Animation {n}"));
                if self.animation != before {
                    self.look_at(View::Animation(self.animation));
                }
                if button(ui, "Show on panel", blocked) {
                    self.show(View::Animation(self.animation));
                }
            });
            row(ui, "Custom image", |ui| {
                let before = self.slot;
                self.slot_choice(ui, "display_slot");
                if self.slot != before {
                    self.look_at(View::Slot(self.slot));
                }
                if button(ui, "Show on panel", blocked) {
                    self.show(View::Slot(self.slot));
                }
            });
        });

        section(ui, "Temperature warning", |ui| {
            row(ui, "Warn", |ui| {
                ui.checkbox(&mut self.warning_enabled, "when the CPU or GPU reaches");
                ComboBox::from_id_salt("warning_limit")
                    .selected_text(format!("{} °C", self.warning_limit))
                    .width(80.0)
                    .show_ui(ui, |ui| {
                        for t in [75, 80, 85, 90, 95, 100] {
                            ui.selectable_value(&mut self.warning_limit, t, format!("{t} °C"));
                        }
                    });
            });
            hint(ui, "The first sensor of the hardware monitor then shows TEMP WARN and the higher temperature. \
                      This needs the live updates to be on.");
            let temperature = |t: Option<f32>| t.map_or("not available".into(), |t| format!("{t:.1} °C"));
            let text = format!(
                "Now: CPU {}, GPU {}",
                temperature(self.sensors.cpu_temp_c),
                temperature(self.sensors.gpu_temp_c)
            );
            note(ui, text, if self.is_overheated() { style::ERROR } else { style::GREEN });
        });
    }

    /// Layout and theme of the hardware monitor; the preview follows them.
    pub fn layout_controls(&mut self, ui: &mut Ui, id: &str) {
        let before = self.monitor_view();
        ComboBox::from_id_salt((id, "layout"))
            .selected_text(layout_name(self.layout))
            .width(100.0)
            .show_ui(ui, |ui| {
                for layout in [HwLayout::Single, HwLayout::Dual, HwLayout::Triple, HwLayout::Multi] {
                    ui.selectable_value(&mut self.layout, layout, layout_name(layout));
                }
            });
        let mut theme = self.theme();
        let fixed = self.layout == HwLayout::Multi;
        let response = ui.add_enabled_ui(!fixed, |ui| {
            choice(ui, (id, "theme"), &mut theme, 0..=4, theme_name);
        });
        if fixed {
            response.response.on_hover_text("Only theme 3 has room for five sensors");
        } else {
            self.free_theme = theme;
        }
        if self.monitor_view() != before {
            self.look_at(self.monitor_view());
        }
    }

    pub fn monitor_tab(&mut self, ui: &mut Ui) {
        // This tab is about one view: show it as soon as something is used here.
        let blocked = self.blocked();
        section(ui, "Layout", |ui| {
            row(ui, "Sensors and theme", |ui| {
                self.layout_controls(ui, "monitor");
                if button(ui, "Show on panel", blocked) {
                    self.show(self.monitor_view());
                }
            });
            if self.view != self.monitor_view() && button(ui, "Show in the preview", None) {
                self.look_at(self.monitor_view());
            }
            hint(ui, "A theme is a background video of the panel. Theme 3 also places the sensors in the middle \
                      and the corners.");
        });

        section(ui, "Sensors", |ui| {
            let places: &[&str] = match (self.theme(), self.layout) {
                (3, _) => &["Middle", "Top left", "Bottom right", "Bottom left", "Top right"],
                (_, HwLayout::Dual) => &["Top", "Bottom"],
                (_, HwLayout::Triple) => &["Middle", "Top", "Bottom"],
                _ => &["Middle"],
            };
            for (slot, place) in places.iter().enumerate().take(self.layout.slot_count()) {
                row(ui, place, |ui| {
                    ComboBox::from_id_salt(("metric", slot))
                        .selected_text(self.metrics[slot].display_name())
                        .width(190.0)
                        .show_ui(ui, |ui| {
                            for metric in SensorMetric::all() {
                                ui.selectable_value(&mut self.metrics[slot], *metric, metric.display_name());
                            }
                        });
                    let (label, value) = self.metrics[slot].format(&self.sensors);
                    ui.label(RichText::new(format!("{label}  {}", style::plain_units(&value))).monospace().color(style::DIM));
                });
            }
        });

        section(ui, "Live updates", |ui| {
            ui.horizontal(|ui| {
                if self.live {
                    if button(ui, "Stop updates", None) {
                        self.set_live(false);
                    }
                    ui.spinner();
                    note(ui, "Sending the values every 0.8 seconds", style::GREEN);
                } else if primary_button(ui, "Start updates", blocked) {
                    self.show(self.monitor_view());
                    self.set_live(true);
                }
            });
            hint(ui, "The panel keeps the last values when the updates stop or this window is closed. The \
                      command \"x870e-lcd monitor\" can update it in the background.");
        });
    }

    fn slot_choice(&mut self, ui: &mut Ui, id: &str) {
        let catalog = &self.catalog;
        choice(ui, id, &mut self.slot, 0..=CUSTOM_SLOT_COUNT - 1, |n| match catalog.slots.get(&n) {
            Some(entry) => format!("Slot {n}: {}", shorten(&entry.title, 20)),
            None => format!("Slot {n}"),
        });
    }

    pub fn images_tab(&mut self, ui: &mut Ui) {
        let blocked = self.blocked();
        section(ui, "Factory wallpapers", |ui| {
            self.other_model_note(ui);
            ui.horizontal_wrapped(|ui| {
                for n in 0..=5 {
                    let name = roles::wallpaper(n);
                    let texture = self.asset_thumbnail(ui.ctx(), &name);
                    let clicked = card(ui, texture.as_ref(), &format!("Wallpaper {n}"), "", self.on_panel == Some(View::Wallpaper(n)));
                    if clicked.on_hover_text("Click to show it on the panel").clicked() {
                        self.wallpaper = n;
                        self.show_if_possible(View::Wallpaper(n));
                    }
                }
            });
            if !self.skin.used().iter().any(|n| n.starts_with("wallpaper")) {
                hint(ui, "The pictures are only in the panel. They can be shown here with the preload image or ASUS MB Manager (see Assets).");
            }
        });

        let used = self.catalog.slots.keys().filter(|&&s| s < CUSTOM_SLOT_COUNT).count();
        section(ui, &format!("Custom images ({used} of {CUSTOM_SLOT_COUNT} slots used)"), |ui| {
            let free = self.catalog.next_free_slot();
            ui.horizontal_wrapped(|ui| {
                let slots: Vec<_> = self.catalog.slots.values().cloned().collect();
                for entry in slots {
                    let slot = entry.slot;
                    let texture = self.thumbnail(ui.ctx(), slot);
                    let detail = format!("Slot {slot}, {} KB", entry.file_size_bytes.div_ceil(1024));
                    let active = self.on_panel == Some(View::Slot(slot));
                    let response = card(ui, texture.as_ref(), &shorten(&entry.title, 12), &detail, active);
                    let exists = slot < CUSTOM_SLOT_COUNT;
                    // The cross is on top of the card, so it has to be asked first.
                    if cross(ui, response.rect) {
                        self.delete_confirm = Some(slot);
                    } else if exists && response.clicked() {
                        self.slot = slot;
                        self.show_if_possible(View::Slot(slot));
                    }
                    response.on_hover_text(if exists {
                        format!("{}\nClick to show it on the panel", entry.original_filename)
                    } else {
                        format!("The panel has no slot {slot}, so this image was never stored there. Remove it from the list.")
                    });
                }
                let text = free.map_or("all slots used".to_string(), |s| format!("to slot {s}"));
                let add = card(ui, None, "+ Add image", &text, false);
                if add.on_hover_text("Choose a picture, or drop one on this window").clicked() {
                    match free {
                        Some(slot) => self.pick_image(slot),
                        None => self.fail("All slots are used. Erase an image, or replace one with the slot tools below."),
                    }
                }
            });
            ui.add_space(4.0);
            ui.checkbox(&mut self.advanced, "Slot tools");
            hint(ui, "The list is kept on this computer. Images uploaded with other programs are not in it.");
        });

        if self.advanced {
            section(ui, "Slot tools", |ui| {
                row(ui, "Slot", |ui| {
                    self.slot_choice(ui, "tools_slot");
                    if button(ui, "Erase slot", blocked) {
                        self.delete_confirm = Some(self.slot);
                    }
                });
                row(ui, "Picture", |ui| {
                    if button(ui, "Choose...", None) {
                        self.pick_image(self.slot);
                    }
                    if let Some(path) = self.image_path.clone() {
                        if button(ui, "Crop...", None) {
                            self.open_image(path.clone(), self.slot);
                        }
                        ui.label(path.file_name().unwrap_or_default().to_string_lossy());
                    }
                });
                row(ui, "Scaling", |ui| scaling(ui, &mut self.fit));
                row(ui, "JPEG quality", |ui| {
                    ui.add(Slider::new(&mut self.quality, 50..=100).suffix("%"));
                });
                let reason = blocked.or(self.image_path.is_none().then_some("Choose a picture first"));
                if primary_button(ui, &format!("Upload to slot {}", self.slot), reason) {
                    if let Some(path) = self.image_path.clone() {
                        self.upload_file(path);
                    }
                }
                if self.catalog.is_occupied(self.slot) {
                    note(ui, "This replaces the image in the slot.", style::AMBER);
                }
            });
        }
    }

    /// Previews a view, and shows it on the panel if that is there.
    fn show_if_possible(&mut self, view: View) {
        match self.blocked() {
            None => self.show(view),
            Some(_) => self.look_at(view),
        }
    }

    pub fn thumbnail(&mut self, ctx: &egui::Context, slot: u8) -> Option<egui::TextureHandle> {
        let path = self.catalog.thumbnail_path(slot);
        // The files belong to the real panel, not to the demo.
        let demo_picture = self.demo.then(|| self.pictures.get(&slot).cloned().flatten());
        let load = || {
            let image = match demo_picture {
                Some(picture) => image::imageops::thumbnail(&*picture?, 72, 128),
                None => image::open(path).ok()?.to_rgb8(),
            };
            Some(ctx.load_texture(format!("thumb_{slot}"), color_image(&image), Default::default()))
        };
        self.thumbnails.entry(slot).or_insert_with(load).clone()
    }

    /// Small picture of an image of the pack.
    fn asset_thumbnail(&self, ctx: &egui::Context, name: &str) -> Option<egui::TextureHandle> {
        let image = self.skin.image(name)?;
        // Made again when the pack changes
        let id = egui::Id::new((name, std::sync::Arc::as_ptr(&self.skin)));
        if let Some(texture) = ctx.data(|d| d.get_temp::<egui::TextureHandle>(id)) {
            return Some(texture);
        }
        let small = image::imageops::thumbnail(image, 80, 142);
        let small = image::DynamicImage::ImageRgba8(small).to_rgb8();
        let texture = ctx.load_texture(name, color_image(&small), Default::default());
        ctx.data_mut(|d| d.insert_temp(id, texture.clone()));
        Some(texture)
    }

    pub fn delete_window(&mut self, ctx: &egui::Context) {
        let Some(slot) = self.delete_confirm else { return };
        let exists = slot < CUSTOM_SLOT_COUNT;
        let title = self.catalog.slots.get(&slot).map(|e| e.title.clone());
        egui::Window::new(if exists { "Erase image" } else { "Remove from the list" })
            .id(egui::Id::new("erase"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_max_width(380.0);
                let name = title.map_or(format!("Slot {slot}"), |t| format!("Slot {slot} (\"{t}\")"));
                ui.label(if exists {
                    format!("{name} will be erased from the panel. This cannot be undone.")
                } else {
                    format!("{name} is not on the panel. Remove the entry?")
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if exists {
                        if primary_button(ui, "Erase", self.blocked()) {
                            self.delete_confirm = None;
                            self.erase(slot);
                        }
                    } else if primary_button(ui, "Remove", None) {
                        self.delete_confirm = None;
                        if let Err(e) = self.catalog.remove_slot(slot) {
                            self.fail(format!("The list of images cannot be saved: {e}"));
                        }
                    }
                    if button(ui, "Cancel", None) {
                        self.delete_confirm = None;
                    }
                });
            });
    }

    pub fn assets_tab(&mut self, ui: &mut Ui) {
        section(ui, "Asset pack", |ui| {
            self.other_model_note(ui);
            hint(ui, "Fonts, images and animations for the preview and for the dashboard of x870e-lcd-stream. \
                      They do not change the panel itself.");
            ui.add_space(4.0);
            row(ui, "Use", |ui| {
                let selected = match &self.pack {
                    Some(id) => id.clone(),
                    None => "Built in (free)".to_string(),
                };
                let mut choice = None;
                ComboBox::from_id_salt("pack").selected_text(selected).width(200.0).show_ui(ui, |ui| {
                    if ui.selectable_label(self.pack.is_none(), "Built in (free)").clicked() {
                        choice = Some(None);
                    }
                    for pack in &self.packs {
                        let active = self.pack.as_ref() == Some(&pack.id);
                        let label = egui::SelectableLabel::new(active, &pack.id);
                        let response = ui.add_enabled(pack.manifest.is_ok(), label);
                        let response = match &pack.manifest {
                            Ok(manifest) => response.on_hover_text(&manifest.name),
                            Err(error) => response.on_disabled_hover_text(error),
                        };
                        if response.clicked() {
                            choice = Some(Some(pack.id.clone()));
                        }
                    }
                });
                if let Some(id) = choice {
                    self.select_pack(id);
                }
                if button(ui, "Refresh", None) {
                    self.packs = list_packs(&self.packs_dir);
                    // Files of the selected pack may have changed as well
                    self.load_pack(self.pack.clone());
                }
                if self.skin_loading {
                    ui.spinner();
                }
            });
            hint(ui, format!("Packs are in {}. docs/asset-packs.md says how to make your own.", packs_dir().display()));
        });

        section(ui, "What is used", |ui| {
            let fonts: Vec<String> = FONT_ROLES.iter().map(|r| r.name.to_string()).collect();
            self.source_row(ui, "Fonts", &fonts, "free font of the same size");
            let icons = [roles::WARNING_ICON, roles::DIVIDER].map(String::from);
            self.source_row(ui, "Warning icons", &icons, "simple shapes");
            row(ui, "Warning screen", |ui| {
                if button(ui, "Show in the preview", None) {
                    self.look_at(View::Warning);
                }
            });
            self.source_row(ui, "Theme backgrounds", &(0..=4).map(roles::theme).collect::<Vec<_>>(), "black");
            self.source_row(ui, "Animations", &(0..=1).map(roles::animation).collect::<Vec<_>>(), "not shown");
            self.source_row(ui, "Wallpapers", &(0..=5).map(roles::wallpaper).collect::<Vec<_>>(), "not shown");
            self.source_row(ui, "Stream dashboard", &[roles::DASHBOARD_BACKGROUND.into()], "plain background");
            for problem in &self.skin.problems {
                note(ui, problem, style::ERROR);
            }
        });

        if self.pack.is_some() {
            section(ui, &format!("Images in the pack ({})", self.gallery.len()), |ui| self.gallery(ui));
        }

        section(ui, "Extract from your firmware", |ui| {
            row(ui, "Firmware file", |ui| {
                file_choice(ui, self.firmware_path.as_deref(), || {
                    self.events.run(|| pick("Firmware", &["bin"], WindowEvent::FirmwarePicked));
                });
            });
            hint(ui, "The X870E Extreme's, for example ALDR4-S7R7-0109.bin (8 MB). It has the panel's fonts and icons, but no videos \
                      or wallpapers.");
            row(ui, "Preload image", |ui| {
                file_choice(ui, self.preload_path.as_deref(), || {
                    self.events.run(|| pick("Preload image", &["bin"], WindowEvent::PreloadPicked));
                });
                if self.preload_path.is_some() && button(ui, "Remove", None) {
                    self.preload_path = None;
                }
                let blocked = if self.demo { Some("Not in the demo") } else { self.blocked() };
                if button(ui, "Copy from the panel...", blocked) {
                    self.events.run(pick_preload_target);
                }
            });
            hint(ui, "Optional: the separate 56 MB image with the animations, wallpapers and theme backgrounds. \
                      The custom firmware (built with FLASH_READ=1) can copy it from the panel to a new file. This only reads.");
            row(ui, "ASUS MB Manager", |ui| {
                file_choice(ui, self.mb_manager_path.as_deref(), || {
                    self.events.run(|| pick("MB Manager", &["zip", "exe"], WindowEvent::MbManagerPicked));
                });
                if self.mb_manager_path.is_some() && button(ui, "Remove", None) {
                    self.mb_manager_path = None;
                }
            });
            hint(ui, "Optional: MB_ModelApp_*.zip as downloaded from ASUS, or the installed program. It has the wallpapers and \
                      small previews of the animations, for use without a preload image. The program is not run.");
            row(ui, "Name of the pack", |ui| {
                ui.add(egui::TextEdit::singleline(&mut self.pack_name).desired_width(200.0));
            });
            let exists = self.packs.iter().any(|p| p.id == self.pack_name);
            if exists {
                ui.checkbox(&mut self.pack_overwrite, "Replace the pack of this name");
            }
            let name_error = check_pack_id(&self.pack_name).err().map(|e| e.to_string());
            let blocked = if self.extracting {
                Some("The extraction is running")
            } else if self.firmware_path.is_none() {
                Some("Choose a firmware file first")
            } else if name_error.is_some() {
                name_error.as_deref()
            } else if exists && !self.pack_overwrite {
                Some("A pack of this name exists: choose another name or replace it")
            } else {
                None
            };
            ui.horizontal(|ui| {
                if primary_button(ui, "Extract", blocked) {
                    self.start_extraction();
                }
                if self.extracting {
                    ui.spinner();
                }
                // Not only when the mouse is over the button
                if let Some(reason) = blocked {
                    note(ui, reason, style::AMBER);
                }
            });
            hint(ui, "The extracted assets belong to ASUS. They stay on this computer; do not share them.");
        });
    }

    /// All images of the pack, also those the preview has no use for.
    fn gallery(&self, ui: &mut Ui) {
        if self.gallery.is_empty() {
            hint(ui, "This pack has no images.");
            return;
        }
        ui.horizontal_wrapped(|ui| {
            for image in &self.gallery {
                gallery_card(ui, image, self.skin.is_from_pack(&image.name));
            }
        });
        hint(ui, "This tool draws with the images that have a green name. It has no use for the others.");
    }

    fn start_extraction(&mut self) {
        let Some(firmware) = self.firmware_path.clone() else { return };
        let (preload, name, overwrite) = (self.preload_path.clone(), self.pack_name.clone(), self.pack_overwrite);
        let mb_manager = self.mb_manager_path.clone();
        self.extracting = true;
        self.events.run(move || {
            let result = extract(&firmware, preload.as_deref(), mb_manager.as_deref(), &packs_dir(), &name, overwrite);
            WindowEvent::Extracted(result.map_err(|e| e.to_string()))
        });
    }

    /// Says for a group of assets how many come from the pack and what stands in for them.
    fn source_row(&self, ui: &mut Ui, name: &str, assets: &[String], stand_in: &str) {
        let missing: Vec<&str> =
            assets.iter().filter(|a| !self.skin.is_from_pack(a)).map(String::as_str).collect();
        row(ui, name, |ui| {
            if missing.is_empty() {
                note(ui, "from the pack", style::GREEN);
            } else if missing.len() == assets.len() {
                note(ui, stand_in, style::DIM);
            } else {
                let text = format!("from the pack, except {} ({stand_in})", missing.join(", "));
                note(ui, text, style::AMBER);
            }
        });
    }
}

fn pick(kind: &str, extensions: &[&str], event: fn(std::path::PathBuf) -> WindowEvent) -> WindowEvent {
    let dialog = rfd::FileDialog::new().add_filter(kind, extensions).add_filter("All files", &["*"]);
    dialog.pick_file().map_or(WindowEvent::Nothing(None), event)
}

fn pick_preload_target() -> WindowEvent {
    let dialog = rfd::FileDialog::new().add_filter("Preload image", &["bin"]).set_file_name("preload.bin");
    dialog.save_file().map_or(WindowEvent::Nothing(None), WindowEvent::PreloadTargetPicked)
}

fn file_choice(ui: &mut Ui, path: Option<&std::path::Path>, choose: impl FnOnce()) {
    if button(ui, "Choose...", None) {
        choose();
    }
    match path {
        Some(path) => {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            ui.label(name).on_hover_text(path.display().to_string());
        }
        None => note(ui, "none", style::DIM),
    }
}

/// A list to choose a number from.
pub fn choice(
    ui: &mut Ui,
    id: impl std::hash::Hash,
    value: &mut u8,
    range: std::ops::RangeInclusive<u8>,
    name: impl Fn(u8) -> String,
) {
    ComboBox::from_id_salt(id).selected_text(name(*value)).width(150.0).show_ui(ui, |ui| {
        for n in range {
            ui.selectable_value(value, n, name(n));
        }
    });
}

pub fn shorten(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    text.chars().take(max.saturating_sub(1)).chain(['…']).collect()
}

/// A picture with two lines of text.
fn card(ui: &mut Ui, picture: Option<&egui::TextureHandle>, title: &str, detail: &str, active: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(CARD, Sense::click());
    let (fill, edge) = if active {
        (Color32::from_rgb(45, 20, 28), style::RED)
    } else if response.hovered() {
        (Color32::from_rgb(38, 38, 50), Color32::from_rgb(140, 140, 160))
    } else {
        (Color32::from_rgb(26, 26, 36), Color32::from_rgb(60, 60, 75))
    };
    let painter = ui.painter();
    painter.rect_filled(rect, 6.0, fill);
    if let Some(picture) = picture {
        // 9:16, like the screen
        let size = Vec2::new(69.0, 123.0);
        let place = egui::Rect::from_min_size(pos2(rect.center().x - size.x / 2.0, rect.min.y + 5.0), size);
        let uv = egui::Rect::from_min_max(egui::Pos2::ZERO, pos2(1.0, 1.0));
        painter.image(picture.id(), place, uv, Color32::WHITE);
    }
    let line = |y: f32, text: &str, size: f32, color: Color32| {
        let font = egui::FontId::proportional(size);
        painter.text(pos2(rect.center().x, y), egui::Align2::CENTER_CENTER, text, font, color);
    };
    let bottom = if picture.is_some() { rect.max.y - 10.0 } else { rect.center().y + 8.0 };
    line(bottom - 13.0, title, 11.0, Color32::WHITE);
    line(bottom, detail, 9.5, style::DIM);
    let width = if active { 2.0_f32 } else { 1.0_f32 };
    painter.rect_stroke(rect, 6.0, Stroke::new(width, edge), egui::StrokeKind::Inside);
    response
}

/// An image of the pack in its own shape, with its name and size.
fn gallery_card(ui: &mut Ui, image: &GalleryImage, used: bool) {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(124.0, 144.0), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 6.0, Color32::from_rgb(26, 26, 36));
    // Grey, because the images are partly transparent and either white or dark
    let back = egui::Rect::from_min_size(rect.min + Vec2::splat(6.0), Vec2::new(112.0, 102.0));
    painter.rect_filled(back, 3.0, Color32::from_rgb(78, 78, 88));
    let line = |at: egui::Pos2, text: &str, size: f32, color: Color32| {
        painter.text(at, egui::Align2::CENTER_CENTER, text, egui::FontId::proportional(size), color);
    };
    let detail = match &image.picture {
        Ok((texture, [w, h])) => {
            let room = back.shrink(4.0).size();
            let size = texture.size_vec2();
            let size = size * (room.x / size.x).min(room.y / size.y).min(1.0);
            let place = egui::Rect::from_center_size(back.center(), size);
            let uv = egui::Rect::from_min_max(egui::Pos2::ZERO, pos2(1.0, 1.0));
            painter.image(texture.id(), place, uv, Color32::WHITE);
            format!("{w} x {h}")
        }
        Err(_) => {
            line(back.center(), "cannot be read", 11.0, style::ERROR);
            String::new()
        }
    };
    let color = if used { style::GREEN } else { Color32::WHITE };
    line(pos2(rect.center().x, rect.max.y - 24.0), &shorten(&image.name, 18), 11.0, color);
    line(pos2(rect.center().x, rect.max.y - 10.0), &detail, 9.5, style::DIM);
    response.on_hover_text(match &image.picture {
        Ok(_) if used => format!("{}\nUsed by this tool", image.name),
        Ok(_) => format!("{}\nNot used by this tool", image.name),
        Err(error) => format!("{}\n{error}", image.name),
    });
}

/// The button to erase an image, in the corner of its card.
fn cross(ui: &mut Ui, card: egui::Rect) -> bool {
    let rect = egui::Rect::from_min_size(pos2(card.max.x - 23.0, card.min.y + 3.0), Vec2::splat(20.0));
    let response = ui.interact(rect, ui.id().with(("cross", card.min.x as i32, card.min.y as i32)), Sense::click());
    let fill = if response.hovered() { style::RED } else { Color32::from_rgba_unmultiplied(20, 20, 28, 210) };
    ui.painter().rect_filled(rect, 4.0, fill);
    let font = egui::FontId::proportional(11.0);
    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, "✕", font, Color32::WHITE);
    response.on_hover_text("Erase this image").clicked()
}

#[cfg(test)]
mod tests {
    use super::shorten;

    #[test]
    fn long_titles_are_cut_between_characters() {
        assert_eq!(shorten("short", 12), "short");
        assert_eq!(shorten("ääääääääääääää", 5), "ääää…");
        assert_eq!(shorten("exactly12chr", 12), "exactly12chr");
    }
}
