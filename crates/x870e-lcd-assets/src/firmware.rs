//! Reads fonts and images out of a firmware file of the LCD controller.
//!
//! Nothing is guessed: a file is only read when its version string, size and the SHA-256
//! of its asset area are those of an entry of [`VERSIONS`]. File names in the comments are
//! those of the firmware's reconstructed source.

use std::collections::{BTreeMap, HashMap};

use image::RgbaImage;
use sha2::{Digest, Sha256};

use crate::font::{BitmapFont, Glyph};
use crate::{AssetError, Result};

/// Where the parts of one firmware version are. All `u32` places are run-time addresses.
pub struct FirmwareVersion {
    pub name: &'static str,
    pub size: usize,
    /// Address of the first byte of the file.
    pub base: u32,
    /// The area that holds all assets, and its SHA-256. The streaming patches change code
    /// only, so a patched file is recognised too.
    assets: (u32, u32),
    assets_sha256: &'static str,
    /// TouchGFX's `bitmap_database` (generated/images/src/BitmapDatabase.cpp).
    bitmap_database: u32,
    images: &'static [&'static str],
    fonts: &'static [FontPlace],
    /// Colours of the text, set in code (the ViewBase.cpp of the hwinfo screens).
    pub colors: Colors,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Colors {
    pub label: [u8; 3],
    pub value: [u8; 3],
    /// The centre label of theme 3.
    pub title: [u8; 3],
}

/// The arguments of one `GeneratedFont` constructor (generated/fonts/src/Table_*.cpp).
struct FontPlace {
    name: &'static str,
    glyphs: u32,
    count: u16,
    /// Pointers to the pixels, one per 2048 characters.
    pages: u32,
    kerning: Option<(u32, u16)>,
    height: u32,
    baseline: u32,
}

const fn font(
    name: &'static str,
    (height, baseline): (u32, u32),
    (glyphs, count): (u32, u16),
    pages: u32,
    kerning: Option<(u32, u16)>,
) -> FontPlace {
    FontPlace { name, glyphs, count, pages, kerning, height, baseline }
}

/// Character drawn for a missing one, the same in all fonts.
const FALLBACK_CHAR: u32 = 0x3F;

/// Bytes the version string has to start at (`.version_header`, linker.ld).
const VERSION_OFFSET: usize = 0x300;

pub static VERSIONS: &[FirmwareVersion] = &[FirmwareVersion {
    name: "ALDR4-S7R7-0109",
    size: 0x7F_F000,
    base: 0x7000_1000,
    assets: (0x7005_2DAC, 0x7071_2FC8),
    assets_sha256: "ba5a7889d044bfc8d3262b55d6f05fe9f52c4a2e3862e7af06f7ae8025e90fb5",
    bitmap_database: 0x7004_F54C,
    images: &[
        "image-00", "image-01", "image-02", "image-03", "image-04", "image-05",
        // Screen_HwInfo_WarningViewBase: images 6 and 9
        "warning-icon", "image-07", "image-08", "divider",
        "image-10", "image-11", "image-12", "image-13", "image-14",
    ],
    fonts: &[
        font("value-medium", (122, 110), (0x701C_4B48, 107), 0x7005_3658, Some((0x7005_2DAC, 78))),
        font("value-large", (144, 130), (0x701C_5124, 107), 0x7005_3674, Some((0x7005_2EE4, 78))),
        font("value-small", (89, 80), (0x701C_5700, 107), 0x7005_3690, Some((0x7005_301C, 78))),
        font("digits-03", (301, 300), (0x701C_5CDC, 11), 0x7005_36AC, None),
        font("digits-04", (96, 96), (0x701C_5D78, 11), 0x7005_36B0, None),
        font("digits-05", (301, 300), (0x701C_5E14, 11), 0x7005_36B4, None),
        font("label-small", (60, 50), (0x701C_5EB0, 108), 0x7005_36B8, Some((0x7005_3160, 79))),
        font("label-medium", (84, 70), (0x701C_6498, 108), 0x7005_36D4, Some((0x7005_329C, 79))),
        font("text-08", (95, 80), (0x701C_6A80, 108), 0x7005_36F0, Some((0x7005_33D8, 79))),
        font("label-large", (101, 85), (0x701C_7068, 108), 0x7005_370C, Some((0x7005_3514, 79))),
        font("text-10", (57, 48), (0x701C_7650, 95), 0x7005_3728, None),
        font("text-11", (84, 70), (0x701C_7B84, 95), 0x7005_372C, None),
    ],
    colors: Colors { label: [229, 37, 83], value: [255, 255, 255], title: [217, 217, 217] },
}];

/// A recognised firmware file.
pub struct Firmware<'a> {
    pub version: &'static FirmwareVersion,
    data: &'a [u8],
}

impl<'a> Firmware<'a> {
    pub fn identify(data: &'a [u8]) -> Result<Self> {
        Self::identify_in(data, VERSIONS)
    }

    fn identify_in(data: &'a [u8], versions: &'static [FirmwareVersion]) -> Result<Self> {
        let string = data.get(VERSION_OFFSET..VERSION_OFFSET + 15).unwrap_or(&[]);
        for version in versions {
            if string != version.name.as_bytes() || data.len() != version.size {
                continue;
            }
            let firmware = Self { version, data };
            let (start, end) = version.assets;
            let hash = Sha256::digest(firmware.bytes(start, end.saturating_sub(start) as usize)?);
            let hash: String = hash.iter().map(|b| format!("{b:02x}")).collect();
            if hash == version.assets_sha256 {
                return Ok(firmware);
            }
            let name = version.name;
            return Err(AssetError::Firmware(format!(
                "it calls itself {name}, but its images and fonts are not those of {name} (a \
                 custom or damaged file)"
            )));
        }
        let printable = !string.is_empty() && string.iter().all(|b| b.is_ascii_graphic());
        let found = if printable {
            format!("\"{}\" ({} bytes)", String::from_utf8_lossy(string), data.len())
        } else {
            format!("(no version string, {} bytes)", data.len())
        };
        let known = versions.iter().map(|v| v.name).collect::<Vec<_>>().join(", ");
        Err(AssetError::UnknownFirmware { found, known })
    }

    /// `len` bytes at a run-time address.
    fn bytes(&self, address: u32, len: usize) -> Result<&'a [u8]> {
        address
            .checked_sub(self.version.base)
            .map(|start| start as usize)
            .and_then(|start| self.data.get(start..start.checked_add(len)?))
            .ok_or_else(|| AssetError::Firmware(format!("nothing at {address:#010x} (+{len})")))
    }

    fn u16(&self, address: u32) -> Result<u16> {
        let b = self.bytes(address, 2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(&self, address: u32) -> Result<u32> {
        let b = self.bytes(address, 4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// All images of the bitmap database with their names.
    pub fn images(&self) -> Result<Vec<(&'static str, RgbaImage)>> {
        let database = self.version.bitmap_database;
        let names = self.version.images.iter().zip(0u32..);
        names.map(|(&name, i)| Ok((name, self.image(database + i * 20)?))).collect()
    }

    /// One `touchgfx::Bitmap::BitmapData` (touchgfx/Bitmap.hpp).
    fn image(&self, entry: u32) -> Result<RgbaImage> {
        let pixels = self.u32(entry)?;
        let (width, height) = (self.u16(entry + 8)?, self.u16(entry + 10)?);
        // The format shares its two halfwords with the size of the opaque part.
        let format = (self.u16(entry + 16)? >> 13) << 3 | self.u16(entry + 18)? >> 13;
        let count = usize::from(width) * usize::from(height);
        // All images of the known versions are uncompressed ARGB8888. Refuse others instead
        // of guessing how they are stored.
        if format != 2 {
            let text = format!("the image format {format} of TouchGFX is not supported");
            return Err(AssetError::Firmware(text));
        }
        let data = self.bytes(pixels, count * 4)?;
        let rgba = data.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
        RgbaImage::from_raw(width.into(), height.into(), rgba)
            .ok_or_else(|| AssetError::Firmware("image with a wrong size".to_string()))
    }

    /// All fonts with their names.
    pub fn fonts(&self) -> Result<Vec<(&'static str, BitmapFont)>> {
        self.version.fonts.iter().map(|f| Ok((f.name, self.font(f)?))).collect()
    }

    fn font(&self, place: &FontPlace) -> Result<BitmapFont> {
        let mut glyphs = BTreeMap::new();
        let mut kerning = HashMap::new();
        for i in 0..u32::from(place.count) {
            // GlyphNode (touchgfx/Font.hpp:40), 14 bytes
            let n = self.bytes(place.glyphs + i * 14, 14)?;
            let offset = u32::from_le_bytes([n[0], n[1], n[2], n[3]]);
            let code = u16::from_le_bytes([n[4], n[5]]);
            let flags = i32::from(n[13]);
            // `flags` holds the ninth bits (GLYPH_DATA_*, touchgfx/Font.hpp:29).
            let width = i32::from(n[6]) | (flags & 0x08) << 5;
            let height = i32::from(n[7]) | (flags & 0x10) << 4;
            let mut top = i32::from(n[8]) | (flags & 0x20) << 3;
            if flags & 0x40 != 0 {
                top -= 512;
            }
            let advance = i32::from(n[10]) | (flags & 0x80) << 1;
            // GeneratedFont::getPixelData: a pointer per page plus the offset
            let page = self.u32(place.pages + u32::from(code / 2048) * 4)?;
            // 4 bits per pixel, low half first, each row in whole bytes
            let (width, height) = (width as u32, height as u32);
            let stride = width.div_ceil(2) as usize;
            let coverage = if width == 0 || height == 0 {
                Vec::new()
            } else {
                let data = self.bytes(page.wrapping_add(offset), stride * height as usize)?;
                let pixel = |row: &[u8], x: usize| (row[x / 2] >> (x % 2 * 4) & 15) * 17;
                data.chunks_exact(stride)
                    .flat_map(|row| (0..width as usize).map(move |x| pixel(row, x)))
                    .collect()
            };
            let left = i32::from(n[9] as i8);
            let glyph = Glyph { width, height, top, left, advance, coverage };
            glyphs.insert(u32::from(code), glyph);

            // GeneratedFont::getKerning: the pairs that end with this glyph
            if let Some((table, len)) = place.kerning {
                let first = u32::from(n[11]) | (flags as u32 & 7) << 8;
                for k in first..first + u32::from(n[12]) {
                    if k >= u32::from(len) {
                        return Err(AssetError::Firmware("kerning table out of range".into()));
                    }
                    let pair = self.bytes(table + k * 4, 4)?;
                    let previous = u16::from_le_bytes([pair[0], pair[1]]);
                    let key = (u32::from(previous), u32::from(code));
                    kerning.insert(key, i32::from(pair[2] as i8));
                }
            }
        }
        let (height, baseline) = (place.height, place.baseline);
        Ok(BitmapFont { height, baseline, fallback: FALLBACK_CHAR, glyphs, kerning })
    }
}

/// The panel's second image: the "preload" image at 0x70800000 with the background videos,
/// the built-in animations and the wallpapers. It is flashed separately and is not part of
/// the firmware file (src/core/preload_image.h).
pub mod preload {
    use super::*;

    const BASE: u32 = 0x7080_0000;
    pub const SIZE: usize = 0x0380_0000;
    const FORMAT: u32 = 2;
    const HEADER: usize = 0x80;

    /// The parts of the image for the X870E Extreme (USB product 1c83), by position.
    const ASSETS: [&str; 13] = [
        "animation-0",
        "animation-1",
        // Screen_HwInfo_GeneralView::setupVideo: assets[style + 2]
        "theme-0",
        "theme-1",
        "theme-2",
        "theme-3",
        // PRELOAD_FLASHBACK_VIDEO: the warning screen's, and theme 4 (= assets[4 + 2])
        "theme-4",
        // PRELOAD_JPEG_FIRST + image
        "wallpaper-0",
        "wallpaper-1",
        "wallpaper-2",
        "wallpaper-3",
        "wallpaper-4",
        "wallpaper-5",
    ];

    /// Checks the image and returns its videos (AVI) and pictures (JPEG).
    pub fn assets(data: &[u8]) -> Result<Vec<(&'static str, &[u8])>> {
        let error = |text: &str| Err(AssetError::Firmware(format!("preload image: {text}")));
        if data.len() != SIZE {
            return error(&format!("{} bytes instead of {SIZE}", data.len()));
        }
        let word = |at: usize| u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
        if word(0x40) != FORMAT {
            return error("unknown format");
        }
        // Image_VerifySum32 (src/usb/usb_commands.c): the last word is the sum of the others
        let sum = (0..SIZE - 4).step_by(4).fold(0u32, |sum, at| sum.wrapping_add(word(at)));
        if sum != word(SIZE - 4) {
            return error("wrong checksum");
        }
        let mut found = Vec::new();
        for (i, name) in ASSETS.into_iter().enumerate() {
            let (start, len) = (word(HEADER + i * 8), word(HEADER + i * 8 + 4) as usize);
            let part = start
                .checked_sub(BASE)
                .and_then(|start| data.get(start as usize..(start as usize).checked_add(len)?));
            match part {
                Some(part) if !part.is_empty() => found.push((name, part)),
                _ => return error(&format!("{name} is outside of the image")),
            }
        }
        Ok(found)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn unknown_files_are_refused() {
        for data in [vec![], vec![0u8; 100], vec![0xFF; 0x7F_F000]] {
            assert!(matches!(Firmware::identify(&data), Err(AssetError::UnknownFirmware { .. })));
        }
        // the right name and size do not make it the right file
        let mut data = vec![0u8; 0x7F_F000];
        data[0x300..0x30F].copy_from_slice(b"ALDR4-S7R7-0109");
        assert!(matches!(Firmware::identify(&data), Err(AssetError::Firmware(_))));
        data[0x30E] = b'8';
        let e = Firmware::identify(&data).err().unwrap().to_string();
        assert!(e.contains("ALDR4-S7R7-0108"), "{e}");
    }

    /// A made-up firmware with one 2x2 image and a font of two glyphs, all at base 0x1000.
    fn synthetic() -> (Vec<u8>, FirmwareVersion) {
        let mut d = vec![0u8; 0x400];
        let mut put = |at: usize, b: &[u8]| d[at..at + b.len()].copy_from_slice(b);
        // image entry at 0: ARGB8888 pixels at 0x40
        put(0, &0x1040u32.to_le_bytes());
        put(8, &[2, 0, 2, 0]);
        put(18, &(2u16 << 13).to_le_bytes());
        put(0x40, &[3, 2, 1, 4, 0, 0, 255, 255, 0, 255, 0, 255, 255, 0, 0, 0]);
        // glyphs 'A' (3x2) and 'V' (1x1, after 'A' with kerning -2) at 0x80
        put(0x80, &[0, 0, 0, 0, 0x41, 0, 3, 2, 2, 0xFF, 4, 0, 0, 0]);
        put(0x8E, &[4, 0, 0, 0, 0x56, 0, 1, 1, 1, 0, 2, 0, 1, 0x80]);
        put(0xA0, &0x10B0u32.to_le_bytes());
        put(0xB0, &[0xF0, 0x01, 0x0F, 0x02, 0x08]);
        put(0xC0, &[0x41, 0, 0xFE, 0]);
        let fonts: &'static [FontPlace] =
            Box::leak(Box::new([font("f", (10, 8), (0x1080, 2), 0x10A0, Some((0x10C0, 1)))]));
        let version = FirmwareVersion {
            name: "synthetic",
            size: d.len(),
            base: 0x1000,
            assets: (0x1000, 0x1400),
            assets_sha256: "",
            bitmap_database: 0x1000,
            images: &["i"],
            fonts,
            colors: Colors { label: [1; 3], value: [2; 3], title: [3; 3] },
        };
        (d, version)
    }

    #[test]
    fn decodes_images_and_fonts() {
        let (data, version) = synthetic();
        let version: &'static FirmwareVersion = Box::leak(Box::new(version));
        let firmware = Firmware { version, data: &data };
        let images = firmware.images().unwrap();
        assert_eq!(images[0].1.get_pixel(0, 0).0, [1, 2, 3, 4]);
        assert_eq!(images[0].1.get_pixel(1, 0).0, [255, 0, 0, 255]);
        let fonts = firmware.fonts().unwrap();
        let font = &fonts[0].1;
        let a = &font.glyphs[&0x41];
        assert_eq!((a.left, a.top, a.advance), (-1, 2, 4));
        assert_eq!(a.coverage, [0, 255, 17, 255, 0, 34]);
        // the flag 0x80 is the ninth bit of the advance
        assert_eq!(font.glyphs[&0x56].advance, 258);
        assert_eq!(font.text_width(&[0x41, 0x56]), 4 - 2 + 258);

        // pointers that leave the file are errors
        for len in 0..data.len() {
            let firmware = Firmware { version, data: &data[..len] };
            let _ = (firmware.images(), firmware.fonts());
        }
    }

    #[test]
    fn preload_image_is_checked() {
        assert!(preload::assets(&[0; 64]).is_err());
        let mut data = vec![0u8; preload::SIZE];
        data[0x40] = 2;
        for i in 0..13 {
            let at = 0x80 + i * 8;
            data[at..at + 4].copy_from_slice(&(0x7080_0100u32 + i as u32).to_le_bytes());
            data[at + 4] = 1;
        }
        let end = data.len() - 4;
        let sum = data[..end].chunks_exact(4).fold(0u32, |s, w| s.wrapping_add(u32::from_le_bytes([w[0], w[1], w[2], w[3]])));
        data[end..].copy_from_slice(&sum.to_le_bytes());
        assert_eq!(preload::assets(&data).unwrap().len(), 13);
        data[0x84 + 3] = 0x7F;
        data[end + 3] = data[end + 3].wrapping_add(0x7F);
        assert!(preload::assets(&data).unwrap_err().to_string().contains("animation-0"));
    }
}
