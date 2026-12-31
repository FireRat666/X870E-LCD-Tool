//! Draws what the panel shows, from the positions, fonts, colours and text rules of its
//! firmware. With an asset pack extracted from the firmware the text and the icons are the
//! panel's own; without one a free font stands in at the same places and sizes.

pub mod layout;

use std::sync::Arc;
use std::time::Duration;

use image::imageops::FilterType;
use image::{DynamicImage, Rgb, RgbImage, RgbaImage};

use layout::{Align, Field, SlotText, Text};
use x870e_lcd_assets::roles::{self, LABEL_SMALL};
use x870e_lcd_assets::{Animation, BitmapFont, Skin};
use x870e_lcd_core::{HwLayout, PANEL_HEIGHT, PANEL_WIDTH};

/// The user's own animation or picture
#[derive(Debug, Clone)]
pub enum Own {
    Movie(Arc<Animation>),
    Picture(Arc<RgbImage>),
}

impl PartialEq for Own {
    /// Whether it is the same object: comparing the contents would take too long.
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Movie(a), Self::Movie(b)) => Arc::ptr_eq(a, b),
            (Self::Picture(a), Self::Picture(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

/// A screen of the panel.
#[derive(Debug, Clone, PartialEq)]
pub enum Screen {
    Monitor {
        layout: HwLayout,
        theme: u8,
        /// Label and value of each slot, as sent to the panel.
        slots: Vec<(String, String)>,
        /// In place of the theme's video, with the custom firmware
        background: Option<Own>,
    },
    /// An uploaded animation full screen, with the custom firmware
    Own(Own),
    Warning {
        title: String,
        value: String,
    },
    /// Built-in image.
    Wallpaper(u8),
    /// Built-in animation.
    Animation(u8),
    /// A picture the tool knows, such as an uploaded one.
    Picture(Arc<RgbImage>),
    /// Something the tool cannot show, with the text to put in its place.
    Unknown(String),
    Off,
}

pub struct Preview {
    pub image: RgbImage,
    /// In what the picture differs from the panel, and text that does not fit.
    pub notes: Vec<String>,
}

/// Draws a screen as it is `elapsed` after it appeared.
pub fn render(screen: &Screen, skin: &Skin, elapsed: Duration) -> Preview {
    let mut canvas = Canvas {
        image: RgbImage::new(PANEL_WIDTH, PANEL_HEIGHT),
        notes: Vec::new(),
        skin,
    };
    match screen {
        Screen::Off => {}
        Screen::Picture(picture) => canvas.background(picture.as_ref().clone()),
        Screen::Own(own) => canvas.own_background(own, elapsed),
        Screen::Unknown(text) => canvas.placeholder(text),
        Screen::Wallpaper(index) => {
            let name = roles::wallpaper(*index);
            if !canvas.asset_background(&name, elapsed) {
                canvas.placeholder(&format!("WALLPAPER {index}"));
                canvas.notes.push("The built-in wallpapers are stored in the panel only.".into());
            }
        }
        Screen::Animation(index) => {
            let name = roles::animation(*index);
            if !canvas.asset_background(&name, elapsed) {
                canvas.placeholder(&format!("ANIMATION {index}"));
                canvas.notes.push("The built-in animations are stored in the panel only.".into());
            }
        }
        Screen::Monitor { layout, theme, slots, background } => {
            if let Some(own) = background {
                canvas.own_background(own, elapsed);
            }
            // setupVideo: the video of the theme; theme 4 shares the warning screen's
            if background.is_none() && !canvas.asset_background(&roles::theme(*theme), elapsed) {
                let note = format!("The background video of theme {theme} is stored in the panel only.");
                canvas.notes.push(note);
            }
            canvas.fields(&layout::monitor_fields(*layout, *theme), slots);
        }
        Screen::Warning { title, value } => {
            let found = canvas.asset_background(roles::WARNING_BACKGROUND, elapsed)
                || canvas.asset_background(&roles::theme(4), elapsed);
            if !found {
                canvas.notes.push("The background video is stored in the panel only.".into());
            }
            canvas.icon(roles::WARNING_ICON, layout::WARNING_ICON_AT);
            canvas.icon(roles::DIVIDER, layout::DIVIDER_AT);
            canvas.fields(&layout::WARNING, &[(title.clone(), value.clone())]);
        }
    }
    Preview { image: canvas.image, notes: canvas.notes }
}

/// Factor for the pixel values of an sRGB picture that looks like the panel at a backlight
/// setting. The backlight is on for `percent` of the time (Backlight_SetPercent,
/// src/hw/panel_fsm.c:178), so the light is proportional to it.
pub fn backlight_factor(percent: u8) -> f32 {
    (f32::from(percent.min(100)) / 100.0).powf(1.0 / 2.2)
}

struct Canvas<'a> {
    image: RgbImage,
    notes: Vec<String>,
    skin: &'a Skin,
}

impl Canvas<'_> {
    /// Fills the screen, cutting off what does not have its shape.
    fn background(&mut self, image: RgbImage) {
        self.image = if image.dimensions() == (PANEL_WIDTH, PANEL_HEIGHT) {
            image
        } else {
            DynamicImage::ImageRgb8(image)
                .resize_to_fill(PANEL_WIDTH, PANEL_HEIGHT, FilterType::Triangle)
                .to_rgb8()
        };
    }

    fn own_background(&mut self, own: &Own, elapsed: Duration) {
        match own {
            Own::Picture(picture) => self.background(picture.as_ref().clone()),
            Own::Movie(movie) => match movie.frame(movie.index_at(elapsed)) {
                Ok(frame) => self.background(frame),
                Err(e) => self.notes.push(format!("Your animation: {e}")),
            },
        }
    }

    /// Uses the animation or the image of that name, if the pack has one.
    fn asset_background(&mut self, name: &str, elapsed: Duration) -> bool {
        if let Some(animation) = self.skin.animation(name) {
            match animation.frame(animation.index_at(elapsed)) {
                Ok(frame) => {
                    self.background(frame);
                    return true;
                }
                Err(e) => self.notes.push(format!("Animation \"{name}\": {e}")),
            }
        }
        if let Some(image) = self.skin.image(name) {
            self.background(DynamicImage::ImageRgba8(image.clone()).to_rgb8());
            return true;
        }
        false
    }

    /// A plain frame and a text, which nobody can take for the real screen.
    fn placeholder(&mut self, text: &str) {
        let (w, h) = (PANEL_WIDTH, PANEL_HEIGHT);
        self.image = RgbImage::from_fn(w, h, |x, y| {
            let edge = x < 6 || y < 6 || x >= w - 6 || y >= h - 6;
            Rgb(if edge { [52, 52, 66] } else { [20, 20, 28] })
        });
        let Some(font) = self.skin.font(&LABEL_SMALL) else { return };
        let mut y = h as i32 / 2 - 60;
        for line in text.lines() {
            let line: Vec<u32> = line.chars().map(u32::from).collect();
            let rect = layout::Rect { x: 10, y, w: w as i32 - 20, h: 70 };
            draw_text(&mut self.image, font, &line, rect, Align::Center, [150, 150, 165]);
            y += 70;
        }
    }

    fn icon(&mut self, name: &str, at: (i32, i32)) {
        match self.skin.image(name) {
            Some(icon) => draw_image(&mut self.image, icon, at),
            None => {
                draw_stand_in(&mut self.image, name, at);
                self.notes.push(format!("\"{name}\" is a stand-in, not the panel's picture."));
            }
        }
    }

    fn fields(&mut self, fields: &[Field], slots: &[(String, String)]) {
        if fields.iter().any(|f| !self.skin.is_from_pack(f.font.name)) {
            self.notes.push("The text is drawn with a free font of the same size.".into());
        }
        let texts: Vec<SlotText> =
            slots.iter().map(|(label, value)| SlotText::from_host(label, value)).collect();
        for field in fields {
            let (slot, is_value) = match field.text {
                Text::Label(slot) => (slot, false),
                Text::Value(slot) => (slot, true),
            };
            // A slot that never got a text is empty.
            let (Some(text), Some(sent)) = (texts.get(slot), slots.get(slot)) else { continue };
            let (text, sent) =
                if is_value { (&text.value, &sent.1) } else { (&text.label, &sent.0) };
            let Some(font) = self.skin.font(&field.font) else { continue };
            let color = field.color.rgb(&self.skin.colors);
            let width = draw_text(&mut self.image, font, text, field.rect, field.align, color);
            if text.len() < sent.chars().count() {
                let kept: String = text.iter().filter_map(|&c| char::from_u32(c)).collect();
                self.notes.push(format!("Slot {slot}: the panel cuts \"{sent}\" to \"{kept}\"."));
            }
            if width > field.rect.w {
                self.notes.push(format!("Slot {slot}: \"{sent}\" is wider than its field."));
            }
        }
    }
}

fn blend(under: &mut Rgb<u8>, color: [u8; 3], alpha: u8) {
    let alpha = u32::from(alpha);
    for (under, over) in under.0.iter_mut().zip(color) {
        *under = ((u32::from(over) * alpha + u32::from(*under) * (255 - alpha) + 127) / 255) as u8;
    }
}

/// Draws one line of text as LCD::drawStringLTR does (touchgfx_lib/LCD.cpp:691) and returns
/// its width.
pub fn draw_text(
    image: &mut RgbImage,
    font: &BitmapFont,
    text: &[u32],
    rect: layout::Rect,
    align: Align,
    color: [u8; 3],
) -> i32 {
    let width = font.text_width(text);
    let offset = match align {
        Align::Left => 0,
        Align::Center => (rect.w - width) / 2,
        Align::Right => rect.w - width,
    };
    let right = (rect.x + rect.w).min(image.width() as i32);
    let bottom = (rect.y + rect.h).min(image.height() as i32);
    font.layout(text, |x, glyph| {
        let left = rect.x + offset + x + glyph.left;
        let top = rect.y + font.baseline as i32 - glyph.top;
        for (i, &alpha) in glyph.coverage.iter().enumerate() {
            let i = i as u32;
            let (x, y) = (left + (i % glyph.width) as i32, top + (i / glyph.width) as i32);
            let inside = x >= rect.x.max(0) && x < right && y >= rect.y.max(0) && y < bottom;
            if alpha != 0 && inside {
                blend(image.get_pixel_mut(x as u32, y as u32), color, alpha);
            }
        }
    })
}

fn draw_image(image: &mut RgbImage, icon: &RgbaImage, (left, top): (i32, i32)) {
    for (x, y, pixel) in icon.enumerate_pixels() {
        let (Ok(x), Ok(y)) = (u32::try_from(left + x as i32), u32::try_from(top + y as i32)) else {
            continue;
        };
        if let Some(under) = image.get_pixel_mut_checked(x, y) {
            let [r, g, b, a] = pixel.0;
            blend(under, [r, g, b], a);
        }
    }
}

/// Simple shapes of the size of the warning screen's two images.
fn draw_stand_in(image: &mut RgbImage, name: &str, (left, top): (i32, i32)) {
    let (w, h) = if name == roles::DIVIDER { (621, 10) } else { (129, 129) };
    let shape = RgbaImage::from_fn(w, h, |x, y| {
        let inside = if name == roles::DIVIDER {
            x % 15 < 3 && (3..7).contains(&y)
        } else {
            // the outline of a triangle with an exclamation mark
            let half = (x as i32 - 64).abs();
            let y = y as i32 - 12;
            let triangle = |inset: i32| half * 17 / 10 < y - 2 * inset && y < 104 - inset;
            let mark = half < 4 && ((42..76).contains(&y) || (82..90).contains(&y));
            triangle(0) && !triangle(5) || mark
        };
        image::Rgba([255, 255, 255, if inside { 255 } else { 0 }])
    });
    draw_image(image, &shape, (left, top));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slots() -> Vec<(String, String)> {
        (0..5).map(|i| (format!("L{i}"), format!("E{i}"))).collect()
    }

    /// Smallest rectangle with pixels of that colour.
    fn bounds(image: &RgbImage, color: [u8; 3]) -> Option<(u32, u32, u32, u32)> {
        let hits = image.enumerate_pixels().filter(|(_, _, p)| p.0 == color);
        hits.fold(None, |b, (x, y, _)| {
            let (l, t, r, d) = b.unwrap_or((x, y, x, y));
            Some((l.min(x), t.min(y), r.max(x), d.max(y)))
        })
    }

    #[test]
    fn text_stands_on_the_baseline_of_the_firmware() {
        let skin = Skin::built_in();
        let screen = Screen::Monitor { layout: HwLayout::Single, theme: 1, slots: slots(), background: None };
        let image = render(&screen, &skin, Duration::ZERO).image;
        assert_eq!(image.dimensions(), (720, 1280));
        let (left, top, _, bottom) = bounds(&image, [255, 255, 255]).unwrap();
        // area at y 579, baseline 130, capitals of 91
        assert!(bottom.abs_diff(579 + 130) <= 3 && top.abs_diff(579 + 130 - 91) <= 4);
        assert!((15..40).contains(&left));
        let (_, _, _, bottom) = bounds(&image, [229, 37, 83]).unwrap();
        assert!(bottom.abs_diff(502 + 85) <= 3);
    }

    #[test]
    fn an_own_animation_plays_behind_the_texts() {
        let skin = Skin::built_in();
        let frames = [[0, 0, 250], [0, 250, 0]].map(|color| {
            x870e_lcd_core::encode_to_jpeg(&RgbImage::from_pixel(720, 1280, Rgb(color)), 90).unwrap()
        });
        let avi = x870e_lcd_core::animation_file::build_avi(&frames, 100_000);
        let movie = Own::Movie(Arc::new(Animation::from_avi(avi).unwrap()));
        let draw = |ms, background| {
            let screen = Screen::Monitor { layout: HwLayout::Single, theme: 1, slots: slots(), background };
            render(&screen, &skin, Duration::from_millis(ms)).image
        };
        let near = |p: &Rgb<u8>, color: [u8; 3]| p.0.iter().zip(color).all(|(a, b)| a.abs_diff(b) < 8);
        let (first, second) = (draw(50, Some(movie.clone())), draw(150, Some(movie.clone())));
        assert!(near(first.get_pixel(5, 5), [0, 0, 250]) && near(second.get_pixel(5, 5), [0, 250, 0]));
        assert!(near(draw(250, Some(movie)).get_pixel(5, 5), [0, 0, 250]));
        // The white texts are at the same places as without it.
        assert_eq!(bounds(&first, [255; 3]), bounds(&draw(0, None), [255; 3]));
    }

    #[test]
    fn every_screen_renders_and_text_stays_in_its_field() {
        let skin = Skin::built_in();
        let long = vec![("WWWWWWWWWWWWWWWWW".to_string(), "WWWWWWWWWWWWWWW".to_string()); 5];
        for layout in [HwLayout::Single, HwLayout::Dual, HwLayout::Triple, HwLayout::Multi] {
            for theme in 0..=4 {
                let screen = Screen::Monitor { layout, theme, slots: long.clone(), background: None };
                let preview = render(&screen, &skin, Duration::ZERO);
                let fields = layout::monitor_fields(layout, theme);
                for (x, y, pixel) in preview.image.enumerate_pixels() {
                    let (x, y) = (x as i32, y as i32);
                    let inside = fields.iter().any(|f| {
                        let r = f.rect;
                        x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h
                    });
                    assert!(inside || pixel.0 == [0; 3], "{layout:?} {theme}: {x},{y}");
                }
                assert!(preview.notes.iter().any(|n| n.contains("cuts")));
            }
        }
        let warning = Screen::Warning { title: "T".into(), value: "1".into() };
        let unknown = Screen::Unknown("a\nb".into());
        for screen in [warning, Screen::Wallpaper(9), Screen::Animation(9), unknown] {
            let image = render(&screen, &skin, Duration::MAX).image;
            assert!(image.pixels().any(|p| p.0 != [0; 3]));
        }
        let off = render(&Screen::Off, &skin, Duration::ZERO).image;
        assert!(off.pixels().all(|p| p.0 == [0; 3]));
    }

    #[test]
    fn backlight() {
        assert_eq!(backlight_factor(0), 0.0);
        assert_eq!(backlight_factor(100), 1.0);
        assert!((backlight_factor(50) - 0.73).abs() < 0.01);
    }
}
