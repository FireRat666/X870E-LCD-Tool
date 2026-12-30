//! Packs with small assets made here: nothing of ASUS is needed or used.

use std::path::{Path, PathBuf};

use image::{Rgba, RgbaImage};
use x870e_lcd_assets::pack::{check_pack_id, check_relative, parse_color, select_pack, selected_pack};
use x870e_lcd_assets::roles::{self, FONT_ROLES, LABEL_SMALL, VALUE_LARGE};
use x870e_lcd_assets::{list_packs, AssetPack, BitmapFont, Glyph, Skin};

/// A directory that is removed at the end of the test.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("x870e-assets-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn write(&self, name: &str, data: impl AsRef<[u8]>) {
        let path = self.0.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }
    fn png(&self, name: &str, color: [u8; 4]) {
        std::fs::create_dir_all(self.0.join(name).parent().unwrap()).unwrap();
        RgbaImage::from_pixel(8, 4, Rgba(color)).save(self.0.join(name)).unwrap();
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open_error(dir: &Path) -> String {
    AssetPack::open(dir).unwrap_err().to_string()
}

fn manifest(rest: &str) -> String {
    format!(r#"{{"format": "x870e-lcd-assets", "version": 1, "name": "test"{rest}}}"#)
}

#[test]
fn a_pack_of_the_users_own() {
    let packs = Dir::new("own");
    let dir = &packs;
    dir.png("mine/images/icon.png", [1, 2, 3, 255]);
    dir.png("mine/frames/01.png", [10, 0, 0, 255]);
    dir.png("mine/frames/02.png", [20, 0, 0, 255]);
    dir.write("mine/font.ttf", epaint_default_fonts::UBUNTU_LIGHT);
    dir.write(
        "mine/pack.json",
        manifest(
            r##", "images": {"warning-icon": "images/icon.png"},
              "fonts": {"value-large": {"type": "outline", "file": "font.ttf"}},
              "animations": {"theme-2": {"type": "frames", "dir": "frames", "fps": 10}},
              "colors": {"label": "#00FF80"}"##,
        ),
    );
    dir.write("broken/pack.json", "{");
    dir.write("not-a-pack/readme.txt", "");

    let list = list_packs(&dir.0);
    let ids: Vec<_> = list.iter().map(|p| (p.id.as_str(), p.manifest.is_ok())).collect();
    assert_eq!(ids, [("broken", false), ("mine", true)]);

    let pack = AssetPack::open(&dir.0.join("mine")).unwrap();
    assert_eq!(pack.problems(), Vec::<String>::new());
    let skin = Skin::from_pack(&pack);
    assert_eq!(skin.colors.label, [0, 255, 128]);
    assert_eq!(skin.colors.value, [255; 3]);
    assert_eq!(skin.image(roles::WARNING_ICON).unwrap().get_pixel(0, 0).0, [1, 2, 3, 255]);
    let animation = skin.animation("theme-2").unwrap();
    assert_eq!((animation.len(), animation.frame(1).unwrap().get_pixel(0, 0)[0]), (2, 20));
    assert!(skin.is_from_pack("value-large") && !skin.is_from_pack("label-small"));
    assert!(skin.missing().contains(&"wallpaper-0".to_string()));
    // the missing font is the built-in one
    assert!(skin.font(&LABEL_SMALL).unwrap().glyphs.contains_key(&('A' as u32)));
}

#[test]
fn built_in_fonts_have_the_metrics_of_the_firmware() {
    let skin = Skin::built_in();
    for role in &FONT_ROLES {
        let font = skin.font(role).unwrap();
        let (e, zero) = (&font.glyphs[&('E' as u32)], &font.glyphs[&('0' as u32)]);
        assert!(e.height.abs_diff(role.cap_height) <= 1, "{}: {}", role.name, e.height);
        assert!(zero.advance.abs_diff(role.digit_advance as i32) <= 2, "{}", role.name);
        assert!(font.glyphs.contains_key(&0x2103) && font.glyphs.contains_key(&0x3393));
        assert_eq!(font.glyph(0x4E00).unwrap().0, '?' as u32);
    }
}

#[test]
fn bitmap_fonts_survive_the_round_trip() {
    let glyph = |width, height, advance| Glyph {
        width,
        height,
        top: 5,
        left: -1,
        advance,
        coverage: (0..width * height).map(|i| (i * 37 % 256) as u8).collect(),
    };
    let mut font = BitmapFont { height: 20, baseline: 15, fallback: 63, ..Default::default() };
    font.glyphs.insert(32, Glyph { advance: 4, ..Default::default() });
    // wide enough for several rows of the atlas
    for code in 63..100 {
        font.glyphs.insert(code, glyph(100 + code, 3 + code % 7, 9));
    }
    font.kerning.insert((65, 66), -3);
    let (file, atlas) = font.to_file("fonts/f.png");
    let mut file = file;
    let atlas = image::DynamicImage::ImageLuma8(atlas);
    assert_eq!(BitmapFont::from_file(&file, &atlas).unwrap(), font);
    assert_eq!(font.text_width(&[65, 66, 0x4E00]), 9 - 3 + 9 + 9);

    let half = font.scaled(1, 2);
    assert_eq!((half.height, half.baseline, half.glyphs[&70].width), (10, 8, 85));
    assert_eq!(half.glyphs[&70].coverage.len(), 85 * half.glyphs[&70].height as usize);

    file.glyphs[3].x = u32::MAX;
    assert!(BitmapFont::from_file(&file, &atlas).is_err());
    file.glyphs[3].x = 0;
    file.glyphs[3].w = 5000;
    assert!(BitmapFont::from_file(&file, &atlas).is_err());
}

#[test]
fn bad_packs_are_refused() {
    let dir = Dir::new("bad");
    assert!(AssetPack::open(&dir.0).is_err());
    let check = |text: &str, expected: &str| {
        dir.write("pack.json", text);
        let e = open_error(&dir.0);
        assert!(e.contains(expected), "{e}");
    };
    check(r#"{"format": "zip", "version": 1}"#, "format \"zip\"");
    check(r#"{"format": "x870e-lcd-assets", "version": 2, "new": 1}"#, "version 2");
    check(&manifest(r#", "imagse": {}"#), "imagse");
    check(&manifest(r#", "colors": {"label": "red"}"#), "#RRGGBB");
    for path in ["../secret.png", "/etc/passwd", "a/../../b", "", "..", "c:\\\\x", "./x"] {
        check(&manifest(&format!(r#", "images": {{"divider": "{path}"}}"#)), "invalid path");
    }
}

#[test]
fn a_pack_cannot_reach_other_files() {
    let dir = Dir::new("escape");
    dir.png("secret.png", [9; 4]);
    dir.png("secret/1.png", [9; 4]);
    dir.write("pack/font.json", r#"{"height": 9, "baseline": 8, "fallback": 63,
        "atlas": "../secret.png", "glyphs": []}"#);
    dir.write("pack/huge.png", b"\x89PNG\r\n\x1a\n");
    dir.write("pack/pack.json", manifest(
        r#", "images": {"divider": "link.png", "wallpaper-1": "none.png", "wallpaper-2": "huge.png"},
           "fonts": {"value-large": {"type": "bitmap", "file": "font.json"},
                     "label-small": {"type": "outline", "file": "huge.png"}},
           "animations": {"theme-1": {"type": "frames", "dir": "frames", "fps": 0},
                          "theme-2": {"type": "gif", "file": "huge.png"}}"#,
    ));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(dir.0.join("secret.png"), dir.0.join("pack/link.png")).unwrap();
        std::os::unix::fs::symlink(dir.0.join("secret"), dir.0.join("pack/frames")).unwrap();
    }
    let pack = AssetPack::open(&dir.0.join("pack")).unwrap();
    assert_eq!(pack.problems().len(), 7, "{:#?}", pack.problems());
    // a bad pack still gives a usable skin
    let skin = Skin::from_pack(&pack);
    assert!(skin.used().is_empty() && skin.problems.len() == 7);
    assert!(!skin.font(&VALUE_LARGE).unwrap().glyphs.is_empty());
}

#[test]
fn frames_that_cannot_be_decoded_are_found() {
    let dir = Dir::new("frames");
    dir.write("first/1.png", "no picture");
    dir.png("second/1.png", [9; 4]);
    dir.write("second/2.png", "no picture");
    dir.write("pack.json", manifest(
        r#", "animations": {"theme-1": {"type": "frames", "dir": "first", "fps": 10},
                            "theme-2": {"type": "frames", "dir": "second", "fps": 10}}"#,
    ));
    let pack = AssetPack::open(&dir.0).unwrap();
    assert_eq!(pack.problems().len(), 2, "{:#?}", pack.problems());
    let skin = Skin::from_pack(&pack);
    assert!(skin.animation("theme-1").is_none() && !skin.is_from_pack("theme-1"));
    assert!(skin.animation("theme-2").is_some());
    assert_eq!(skin.problems.len(), 1);
}

#[test]
fn a_font_cannot_ask_for_gigabytes() {
    let dir = Dir::new("font-size");
    RgbaImage::new(1024, 1024).save(dir.0.join("atlas.png")).unwrap();
    let glyphs: Vec<_> = (0..100)
        .map(|c| format!(r#"{{"code": {c}, "x": 0, "y": 0, "w": 1024, "h": 1024, "top": 0, "left": 0, "advance": 1}}"#))
        .collect();
    let glyphs = glyphs.join(",");
    dir.write("font.json", format!(
        r#"{{"height": 9, "baseline": 8, "fallback": 63, "atlas": "atlas.png", "glyphs": [{glyphs}]}}"#
    ));
    dir.write("pack.json", manifest(r#", "fonts": {"value-large": {"type": "bitmap", "file": "font.json"}}"#));
    let pack = AssetPack::open(&dir.0).unwrap();
    assert!(pack.problems()[0].contains("limit"));
    assert!(Skin::from_pack(&pack).problems[0].contains("limit"));
}

#[test]
fn names_paths_and_colors() {
    assert!(check_relative("images/a.png").is_ok());
    for id in ["", ".hidden", "a/b", "..", "ä", &"x".repeat(65)] {
        assert!(check_pack_id(id).is_err(), "{id}");
    }
    assert!(check_pack_id("ALDR4-S7R7-0109").is_ok());
    assert_eq!(parse_color("#E52553"), Some([229, 37, 83]));
    for color in ["E52553", "#E5255", "#+1+1+1", "#äää"] {
        assert_eq!(parse_color(color), None);
    }
}

#[test]
fn the_selection_is_remembered() {
    let dir = Dir::new("selection");
    let packs = dir.0.join("data/packs");
    assert_eq!(selected_pack(&packs), None);
    select_pack(&packs, Some("mine")).unwrap();
    assert_eq!(selected_pack(&packs).as_deref(), Some("mine"));
    assert!(select_pack(&packs, Some("../x")).is_err());
    // The new choice cannot be written: the old one stays.
    let part = dir.0.join(format!("data/selected-pack.{}.part", std::process::id()));
    std::fs::create_dir(&part).unwrap();
    assert!(select_pack(&packs, Some("other")).is_err());
    assert_eq!(selected_pack(&packs).as_deref(), Some("mine"));
    std::fs::remove_dir(&part).unwrap();
    select_pack(&packs, None).unwrap();
    assert_eq!(std::fs::read_dir(dir.0.join("data")).unwrap().count(), 1, "nothing is left over");
    assert_eq!(selected_pack(&packs), None);
    dir.write("data/selected-pack", "../x");
    assert_eq!(selected_pack(&packs), None);
}
