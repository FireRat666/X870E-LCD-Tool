//! Decides whether an image may be flashed. Nothing here changes the image: a wrong Sum32
//! is a sign of a damaged file and is never repaired.

use std::ops::Range;

use anyhow::{bail, ensure, Context, Result};
use x870e_lcd_patcher::{identify_firmware, verify_checksum, KnownFirmware, PatchError, EXPECTED_FW_SIZE};

/// The image is linked and flashed to this address; file offset 0 is the vector table.
const IMAGE_BASE: u32 = 0x7000_1000;
/// Stock allows code to run only in the first 4 MB of the memory-mapped flash (0x70000000).
const CODE_END: u32 = 0x7040_0000;
/// Number of 32-bit entries up to the last interrupt that stock handles.
const VECTORS: usize = 172;
/// Entries that are 0 in stock (reserved or unused).
const UNUSED_VECTORS: [usize; 19] = [
    7, 8, 9, 10, 13, 17, 22, 23, 27, 28, 30, 31, 49, 50, 118, 119, 120, 126, 127,
];
/// Entry 1 is the first instruction that runs.
const RESET_VECTOR: usize = 1;
/// The version string, 15 characters and a NUL, directly after the vector table.
const VERSION: Range<usize> = 0x300..0x310;
const VERSION_PREFIX: &str = "ALDR4-S7R7-";
/// RAM in which stock keeps its stack and data: DTCM and AXI SRAM. The external RAM at
/// 0x90000000 is left out on purpose, a stack there is not plausible.
const STACK_RAM: [Range<u32>; 2] = [0x2000_0000..0x2001_0000, 0x2400_0000..0x2407_2000];
/// A stack smaller than this cannot be right.
const MIN_STACK: u32 = 0x400;

/// Text in custom firmware that brings the panel into Update Mode after failed starts.
pub const RECOVERY_MARKER: &[u8] = b"X870E-LCD-RESCUE-2";
/// The marker is kept in a field of this size, filled up with zeros.
const MARKER_FIELD: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Stock,
    Patched,
    Custom { recovery: bool },
}

impl Kind {
    pub fn describe(self) -> &'static str {
        match self {
            Self::Stock => "stock (exactly the official ASUS firmware 0109)",
            Self::Patched => "patched (official 0109 with the streaming patch, nothing else changed)",
            Self::Custom { recovery: true } => "CUSTOM (with recovery marker)",
            Self::Custom { recovery: false } => "CUSTOM WITHOUT RECOVERY MARKER",
        }
    }

    pub fn is_custom(self) -> bool {
        matches!(self, Self::Custom { .. })
    }
}

#[derive(Debug)]
pub struct Image {
    pub name: String,
    pub version: String,
    pub kind: Kind,
    pub data: Vec<u8>,
}

impl Image {
    pub fn summary(&self) -> String {
        format!(
            "Image:   {}\nVersion: {}\nKind:    {}",
            self.name,
            self.version,
            self.kind.describe()
        )
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Policy {
    pub allow_custom: bool,
    pub allow_no_recovery: bool,
}

/// Checks an image against the policy. On success the bytes are exactly those of the file.
pub fn check(name: &str, data: Vec<u8>, policy: Policy) -> Result<Image> {
    check_with(name, data, policy, identify_firmware)
}

fn check_with(
    name: &str,
    data: Vec<u8>,
    policy: Policy,
    identify: impl Fn(&[u8]) -> Result<KnownFirmware, PatchError>,
) -> Result<Image> {
    ensure!(
        data.len() == EXPECTED_FW_SIZE,
        "Wrong file size: {} bytes, but firmware for this panel has exactly {EXPECTED_FW_SIZE} bytes. \
         The file is incomplete, or it is not firmware for this panel",
        data.len()
    );
    verify_checksum(&data).context(
        "The file is DAMAGED: its Sum32 does not fit its content. It is not repaired, because \
         nobody knows which bytes are wrong. Get a new copy of the file",
    )?;

    let kind = match identify(&data) {
        Ok(KnownFirmware::Stock) => Kind::Stock,
        Ok(KnownFirmware::StreamingPatched) => Kind::Patched,
        Err(e) if !policy.allow_custom => bail!(
            "{e}.\nThe file is damaged or modified and is not flashed: the panel might not start \
             again. If this is custom firmware on purpose, use --allow-custom"
        ),
        Err(_) => Kind::Custom {
            recovery: check_custom(&data)?,
        },
    };
    if kind == (Kind::Custom { recovery: false }) && !policy.allow_no_recovery {
        bail!(
            "This custom image has no recovery marker (\"{}\"). If it does not start, nothing brings \
             the panel back into Update Mode, and the motherboard may have to go back to ASUS.\n\
             Use an image with the rescue feature. To flash this one all the same, add \
             --no-recovery-i-accept-the-risk",
            String::from_utf8_lossy(RECOVERY_MARKER)
        );
    }

    Ok(Image {
        name: name.to_string(),
        version: version(&data)?,
        kind,
        data,
    })
}

/// Finds images which surely cannot start. Returns whether the recovery marker is there.
fn check_custom(data: &[u8]) -> Result<bool> {
    let word = |offset: usize| u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap());

    let sp = word(0);
    ensure!(
        sp % 8 == 0
            && STACK_RAM.iter().any(|ram| (ram.start + MIN_STACK..=ram.end).contains(&sp)),
        "This image cannot start: the initial stack pointer 0x{sp:08x} is not in the RAM of the panel"
    );

    for index in 1..VECTORS {
        let handler = word(index * 4);
        if handler == 0 && UNUSED_VECTORS.contains(&index) {
            continue;
        }
        let what = if index == RESET_VECTOR {
            "reset handler".to_string()
        } else {
            format!("handler {index}")
        };
        ensure!(
            handler & 1 == 1,
            "This image cannot start: the {what} 0x{handler:08x} is not a Thumb address (even)"
        );
        let address = handler & !1;
        ensure!(
            (IMAGE_BASE + VERSION.end as u32..=CODE_END - 8).contains(&address),
            "This image cannot start: the {what} 0x{handler:08x} is outside the code region"
        );
        let code = &data[(address - IMAGE_BASE) as usize..][..8];
        ensure!(
            code.iter().any(|&b| b != 0xff) && code.iter().any(|&b| b != 0),
            "This image cannot start: there is no code at the {what} 0x{handler:08x}, only erased or empty bytes"
        );
    }

    version(data)?;
    Ok(has_recovery_marker(data))
}

/// Reads the version at the place where stock has it.
fn version(data: &[u8]) -> Result<String> {
    let field = &data[VERSION];
    let text = &field[..field.len() - 1];
    ensure!(
        field.ends_with(&[0])
            && text.starts_with(VERSION_PREFIX.as_bytes())
            && text.iter().all(|&b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
        "There is no version string like \"{VERSION_PREFIX}0109\" at offset 0x{:x}: this is not firmware for this panel",
        VERSION.start
    );
    Ok(String::from_utf8_lossy(text).into_owned())
}

/// Looks for the marker, which must be completely in the code region: 4-byte aligned, filled up with zeros to 24 bytes.
fn has_recovery_marker(data: &[u8]) -> bool {
    let mut field = [0u8; MARKER_FIELD];
    field[..RECOVERY_MARKER.len()].copy_from_slice(RECOVERY_MARKER);
    let code = &data[VERSION.end..(CODE_END - IMAGE_BASE) as usize];
    code.windows(MARKER_FIELD).step_by(4).any(|window| window == field)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use x870e_lcd_patcher::calculate_sum32;

    const CUSTOM: Policy = Policy { allow_custom: true, allow_no_recovery: false };
    const RISK: Policy = Policy { allow_custom: true, allow_no_recovery: true };
    const MARKER_AT: usize = 0x2_0000;

    pub fn fix_sum(data: &mut [u8]) {
        let sum = calculate_sum32(data).unwrap();
        let last = data.len() - 4;
        data[last..].copy_from_slice(&sum.to_le_bytes());
    }

    fn put(data: &mut [u8], offset: usize, word: u32) {
        data[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
    }

    /// An image which passes every check for custom firmware.
    pub fn custom_image() -> Vec<u8> {
        let mut data = vec![0xffu8; EXPECTED_FW_SIZE];
        data[..0x300].fill(0);
        put(&mut data, 0, 0x2001_0000);
        for index in (1..VECTORS).filter(|i| !UNUSED_VECTORS.contains(i)) {
            put(&mut data, index * 4, 0x7000_2001);
        }
        data[0x300..0x310].copy_from_slice(b"ALDR4-S7R7-C109\0");
        data[0x1000..0x1008].copy_from_slice(&[0x0d, 0x48, 0x85, 0x46, 0x07, 0xf0, 0x62, 0xff]);
        data[MARKER_AT..MARKER_AT + 24].copy_from_slice(b"X870E-LCD-RESCUE-2\0\0\0\0\0\0");
        fix_sum(&mut data);
        data
    }

    fn error(data: &[u8], policy: Policy) -> String {
        format!("{:#}", check("x.bin", data.to_vec(), policy).unwrap_err())
    }

    /// Applies a change, corrects the Sum32 and returns why the image is refused.
    fn refused(change: impl Fn(&mut Vec<u8>)) -> String {
        let mut data = custom_image();
        change(&mut data);
        fix_sum(&mut data);
        // Accepting the missing recovery must not switch off any other check
        error(&data, RISK)
    }

    #[test]
    fn known_images_need_no_option_and_stay_unchanged() {
        let data = custom_image();
        for (known, kind) in [
            (KnownFirmware::Stock, Kind::Stock),
            (KnownFirmware::StreamingPatched, Kind::Patched),
        ] {
            let image = check_with("x.bin", data.clone(), Policy::default(), |_| Ok(known)).unwrap();
            assert_eq!(image.kind, kind);
            assert_eq!(image.data, data);
        }
    }

    #[test]
    fn unknown_image_needs_allow_custom() {
        let data = custom_image();
        assert!(error(&data, Policy::default()).contains("--allow-custom"));
        // The risk option alone does not allow it either
        let only_risk = Policy { allow_custom: false, allow_no_recovery: true };
        assert!(error(&data, only_risk).contains("--allow-custom"));
        let image = check("x.bin", data, CUSTOM).unwrap();
        assert_eq!(image.kind, Kind::Custom { recovery: true });
        assert_eq!(image.version, "ALDR4-S7R7-C109");
    }

    #[test]
    fn wrong_sum_is_refused_and_not_repaired() {
        let mut data = custom_image();
        data[0x5_0000] ^= 1;
        for policy in [Policy::default(), CUSTOM, RISK] {
            assert!(error(&data, policy).contains("DAMAGED"));
        }
    }

    #[test]
    fn wrong_size_is_refused() {
        let data = custom_image();
        assert!(error(&data[..data.len() - 4096], RISK).contains("size"));
        assert!(error(&[], RISK).contains("size"));
        let mut long = data;
        long.extend([0; 4096]);
        assert!(error(&long, RISK).contains("size"));
    }

    #[test]
    fn stack_pointer_must_be_in_ram() {
        for sp in [0, 0xffff_ffff, 0x2000_0000, 0x2001_0008, 0x2000_fffc, 0x7000_1000, 0x9000_1000] {
            assert!(refused(|d| put(d, 0, sp)).contains("stack pointer"), "0x{sp:08x}");
        }
        let mut data = custom_image();
        put(&mut data, 0, 0x2407_2000);
        fix_sum(&mut data);
        assert!(check("x.bin", data, CUSTOM).is_ok());
    }

    #[test]
    fn handlers_must_be_odd_and_in_the_code_region() {
        for index in [1, 3, 11, 171] {
            assert!(refused(|d| put(d, index * 4, 0x7000_2000)).contains("even"));
            assert!(refused(|d| put(d, index * 4, 0)).contains("even"));
            for address in [0xffff_ffff, 0x7000_0001, 0x7000_1001, 0x7000_1301, 0x7040_0001, 0x0800_0001] {
                assert!(refused(|d| put(d, index * 4, address)).contains("outside"), "0x{address:08x}");
            }
        }
        // An unused entry may stay empty, but may not be wrong
        assert!(refused(|d| put(d, 7 * 4, 0x1234_5679)).contains("handler 7"));
    }

    #[test]
    fn a_handler_may_be_the_last_code() {
        let at = |address: u32| {
            let mut data = custom_image();
            let end = (CODE_END - IMAGE_BASE) as usize;
            data[end - 8..end].fill(0x11);
            put(&mut data, 7 * 4, address + 1);
            check_custom(&data)
        };
        assert!(at(CODE_END - 8).is_ok());
        assert!(at(CODE_END - 6).is_err());
    }

    #[test]
    fn handlers_must_not_point_to_erased_bytes() {
        assert!(refused(|d| put(d, 4, 0x7000_3001)).contains("reset handler"));
        assert!(refused(|d| d[0x1000..0x1008].fill(0)).contains("reset handler"));
        assert!(refused(|d| put(d, 12, 0x7000_3001)).contains("handler 3"));
    }

    #[test]
    fn version_must_be_at_its_place() {
        assert!(refused(|d| d[0x300..0x310].fill(0xff)).contains("version"));
        assert!(refused(|d| d[0x30f] = b'X').contains("version"));
        assert!(refused(|d| d[0x30c] = 0x1b).contains("version"));
        // Everything moved by 4 KB, as in a full dump of the flash
        assert!(refused(|d| {
            d.rotate_right(0x1000);
        })
        .contains("cannot start"));
    }

    #[test]
    fn recovery_marker_is_required() {
        let without = |change: &dyn Fn(&mut Vec<u8>)| {
            let mut data = custom_image();
            data[MARKER_AT..MARKER_AT + 24].fill(0xff);
            change(&mut data);
            fix_sum(&mut data);
            data
        };
        let data = without(&|_| ());
        assert!(error(&data, CUSTOM).contains("--no-recovery-i-accept-the-risk"));
        let image = check("x.bin", data, RISK).unwrap();
        assert_eq!(image.kind, Kind::Custom { recovery: false });

        let marker = b"X870E-LCD-RESCUE-2\0\0\0\0\0\0";
        let end = (CODE_END - IMAGE_BASE) as usize;
        // Not aligned; outside the code region; another version of the rescue feature
        for data in [
            without(&|d| d[0x2_0001..0x2_0019].copy_from_slice(marker)),
            without(&|d| d[0x50_0000..0x50_0018].copy_from_slice(marker)),
            // Begins in the code region, but ends behind it
            without(&|d| d[end - 20..end + 4].copy_from_slice(marker)),
            without(&|d| d[0x2_0000..0x2_0018].copy_from_slice(b"X870E-LCD-RESCUE-1\0\0\0\0\0\0")),
            without(&|d| d[0x2_0000..0x2_0018].copy_from_slice(b"X870E-LCD-RESCUE-20\0\0\0\0\0")),
        ] {
            assert!(error(&data, CUSTOM).contains("recovery marker"));
        }
        // Any other aligned place in the code is good
        let data = without(&|d| d[0x4_0004..0x4_001c].copy_from_slice(marker));
        assert!(check("x.bin", data, CUSTOM).is_ok());
    }

    /// Runs only when X870E_STOCK_FIRMWARE names the official file.
    #[test]
    fn real_stock_image_if_available() {
        let Some(path) = std::env::var_os("X870E_STOCK_FIRMWARE") else {
            return;
        };
        let stock = std::fs::read(path).unwrap();
        let image = check("x.bin", stock.clone(), Policy::default()).unwrap();
        assert_eq!((image.kind, image.version.as_str()), (Kind::Stock, "ALDR4-S7R7-0109"));
        assert!(image.data == stock);
        // Stock passes the checks for custom images, but has no recovery
        assert!(!check_custom(&stock).unwrap());

        let mut patched = stock.clone();
        x870e_lcd_patcher::apply_streaming_patch(&mut patched).unwrap();
        assert_eq!(check("x.bin", patched.clone(), Policy::default()).unwrap().kind, Kind::Patched);

        // Damaged, with a Sum32 that was made to fit
        for mut data in [stock, patched] {
            data[0x6_0000] ^= 0x10;
            fix_sum(&mut data);
            assert!(error(&data, Policy::default()).contains("damaged"));
            assert!(error(&data, CUSTOM).contains("recovery marker"));
        }
    }
}
