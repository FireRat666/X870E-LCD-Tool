//! What the renderers draw with: a pack, completed with the free built-in assets.

use std::collections::BTreeMap;

use image::RgbaImage;

use crate::firmware::Colors;
use crate::roles::{self, FontRole, FONT_ROLES};
use crate::{Animation, AssetPack, BitmapFont};

/// Free font (Hack, MIT/Bitstream Vera licence) that the GUI library ships as well.
const BUILT_IN_FONT: &[u8] = epaint_default_fonts::HACK_REGULAR;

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
        Self::load(None)
    }

    pub fn from_pack(pack: &AssetPack) -> Self {
        Self::load(Some(pack))
    }

    fn load(pack: Option<&AssetPack>) -> Self {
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
            let found = match pack.map(|p| p.font(role)) {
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
                match pack.image(&name) {
                    Ok(Some(image)) => found = skin.images.insert(name.clone(), image).is_none(),
                    Ok(None) => {}
                    Err(e) => skin.problems.push(format!("image \"{name}\": {e}")),
                }
                // Frames are decoded when they are drawn: see first whether that works.
                let animation = pack.animation(&name).and_then(|a| match a {
                    Some(a) => a.frame(0).map(|_| Some(a)),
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
