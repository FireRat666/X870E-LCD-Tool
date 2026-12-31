//! What the renderers draw with: a pack, completed with the free built-in assets.

use std::collections::BTreeMap;

use image::RgbaImage;

use crate::firmware::Colors;
use crate::roles::{self, FontRole, FONT_ROLES};
use crate::{Animation, AssetError, AssetPack, BitmapFont, Result};

/// Free font (Hack, MIT/Bitstream Vera licence) that the GUI library ships as well.
const BUILT_IN_FONT: &[u8] = epaint_default_fonts::HACK_REGULAR;

/// Most memory for everything that is kept of a pack. ASUS's own assets need about 100 MB.
const MAX_MEMORY: u64 = 512 * 1024 * 1024;

/// Counts what is kept. An asset that does not fit any more is an error.
struct Budget(u64);

impl Budget {
    fn take(&mut self, bytes: u64) -> Result<()> {
        self.0 = self.0.checked_sub(bytes).ok_or_else(|| {
            AssetError::Pack(format!("the pack needs more than {} MB of memory", MAX_MEMORY >> 20))
        })?;
        Ok(())
    }
}

pub struct Skin {
    /// Name of the pack, if one is used.
    pub pack: Option<String>,
    pub colors: Colors,
    fonts: BTreeMap<&'static str, BitmapFont>,
    images: BTreeMap<String, RgbaImage>,
    animations: BTreeMap<String, Animation>,
    from_pack: Vec<String>,
    missing: Vec<String>,
    /// Assets of the pack that could not be read.
    pub problems: Vec<String>,
}

impl Skin {
    /// The built-in assets only.
    pub fn built_in() -> Self {
        Self::load(None, MAX_MEMORY)
    }

    pub fn from_pack(pack: &AssetPack) -> Self {
        Self::load(Some(pack), MAX_MEMORY)
    }

    fn load(pack: Option<&AssetPack>, memory: u64) -> Self {
        let mut budget = Budget(memory);
        let mut skin = Self {
            pack: pack.map(|p| p.manifest.name.clone()),
            colors: Colors { label: [229, 37, 83], value: [255; 3], title: [217; 3] },
            fonts: BTreeMap::new(),
            images: BTreeMap::new(),
            animations: BTreeMap::new(),
            from_pack: Vec::new(),
            missing: Vec::new(),
            problems: Vec::new(),
        };
        for role in &FONT_ROLES {
            let font = pack.map(|p| {
                let font = p.font(role)?;
                let pixels = font.iter().flat_map(|f| f.glyphs.values()).map(|g| g.coverage.len() as u64);
                budget.take(pixels.sum())?;
                Ok::<_, AssetError>(font)
            });
            let found = match font {
                Some(Ok(font)) => font,
                Some(Err(e)) => {
                    skin.problems.push(format!("font \"{}\": {e}", role.name));
                    None
                }
                None => None,
            };
            skin.note(role.name, found.is_some());
            let font = found.or_else(|| BitmapFont::from_outline(BUILT_IN_FONT, role, true).ok());
            skin.fonts.insert(role.name, font.unwrap_or_default());
        }
        let mut names = vec![roles::WARNING_ICON.to_string(), roles::DIVIDER.to_string()];
        let mut backgrounds = vec![roles::WARNING_BACKGROUND.into(), roles::DASHBOARD_BACKGROUND.into()];
        backgrounds.extend((0..=4).map(roles::theme));
        backgrounds.extend((0..=1).map(roles::animation));
        backgrounds.extend((0..=5).map(roles::wallpaper));
        names.extend(backgrounds.iter().cloned());
        for name in names {
            let mut found = false;
            if let Some(pack) = pack {
                let image = pack.image(&name).and_then(|image| {
                    budget.take(image.as_ref().map_or(0, |i| i.len() as u64))?;
                    Ok(image)
                });
                match image {
                    Ok(Some(image)) => found = skin.images.insert(name.clone(), image).is_none(),
                    Ok(None) => {}
                    Err(e) => skin.problems.push(format!("image \"{name}\": {e}")),
                }
                // Frames are decoded when they are drawn: see first whether that works.
                let animation = pack.animation(&name).and_then(|a| match a {
                    Some(a) => {
                        a.frame(0)?;
                        budget.take(a.memory())?;
                        Ok(Some(a))
                    }
                    None => Ok(None),
                });
                match animation {
                    Ok(Some(a)) => found = skin.animations.insert(name.clone(), a).is_none() || found,
                    Ok(None) => {}
                    Err(e) => skin.problems.push(format!("animation \"{name}\": {e}")),
                }
            }
            skin.note(&name, found);
        }
        if let Some(pack) = pack {
            let pick = |name, default| pack.color(name).unwrap_or(default);
            skin.colors = Colors {
                label: pick("label", skin.colors.label),
                value: pick("value", skin.colors.value),
                title: pick("title", skin.colors.title),
            };
        }
        skin
    }

    fn note(&mut self, name: &str, found: bool) {
        if found { &mut self.from_pack } else { &mut self.missing }.push(name.to_string());
    }

    pub fn font(&self, role: &FontRole) -> Option<&BitmapFont> {
        self.fonts.get(role.name)
    }

    pub fn image(&self, name: &str) -> Option<&RgbaImage> {
        self.images.get(name)
    }

    pub fn animation(&self, name: &str) -> Option<&Animation> {
        self.animations.get(name)
    }

    /// True if the pack has this asset, false if the built-in one stands in.
    pub fn is_from_pack(&self, name: &str) -> bool {
        self.from_pack.iter().any(|n| n == name)
    }

    /// Names of the assets taken from the pack.
    pub fn used(&self) -> &[String] {
        &self.from_pack
    }

    /// Names of the assets the pack does not have.
    pub fn missing(&self) -> &[String] {
        &self.missing
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pack_that_needs_too_much_memory_is_used_in_part() {
        let dir = std::env::temp_dir().join(format!("x870e-budget-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        RgbaImage::new(100, 10).save(dir.join("a.png")).unwrap();
        let file = std::fs::File::create(dir.join("a.gif")).unwrap();
        let mut gif = image::codecs::gif::GifEncoder::new(file);
        gif.encode_frame(image::Frame::new(RgbaImage::new(100, 10))).unwrap();
        drop(gif);
        let manifest = r#"{"format": "x870e-lcd-assets", "version": 1, "name": "t",
            "images": {"dashboard": "a.png", "theme-0": "a.png", "theme-1": "a.png"},
            "animations": {"theme-2": {"type": "gif", "file": "a.gif"}, "theme-3": {"type": "gif", "file": "a.gif"}}}"#;
        std::fs::write(dir.join("pack.json"), manifest).unwrap();
        let pack = AssetPack::open(&dir).unwrap();
        assert!(Skin::from_pack(&pack).problems.is_empty());
        // Two pictures of 4000 bytes and one frame of 3000
        let skin = Skin::load(Some(&pack), 11_500);
        assert_eq!(skin.problems.len(), 2, "{:?}", skin.problems);
        assert!(skin.problems.iter().all(|p| p.contains("memory")));
        assert_eq!(skin.used().len(), 3);
        assert!(skin.is_from_pack("dashboard") && !skin.is_from_pack("theme-1") && !skin.is_from_pack("theme-3"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
