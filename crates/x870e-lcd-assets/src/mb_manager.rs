//! Finds the panel's wallpapers and small previews of its animations in ASUS's "MB Manager",
//! which the user downloads from ASUS: in the ZIP file as it is, or in the installed
//! `ASUS MB Manager.exe`. Nothing is run, and no other program is needed.
//!
//! The ZIP holds an InstallShield setup: `data1.hdr` lists the files, `data2.cab` contains
//! them. The program keeps its pictures unchanged, each after its path and its size.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use flate2::read::DeflateDecoder;

use crate::{AssetError, Result};

const PROGRAM: &str = "ASUS MB Manager.exe";
/// Largest part that is read into memory
const MAX_PART: u64 = 512 * 1024 * 1024;
const MAX_PICTURE: u64 = 64 * 1024 * 1024;

/// The pictures of the X870E Extreme: name in the pack, name in the program
const PICTURES: [(&str, &str); 11] = [
    ("wallpaper-0", "bg_img/x870_01.png"),
    ("wallpaper-1", "bg_img/x870_02.png"),
    ("wallpaper-2", "bg_img/x870_03.png"),
    ("wallpaper-3", "bg_img/x870_04.png"),
    ("wallpaper-4", "bg_img/x870_05.png"),
    ("wallpaper-5", "bg_img/x870_06.png"),
    ("animation-0", "bg_anim/x870_launch1.gif"),
    ("animation-1", "bg_anim/x870_launch2.gif"),
    ("theme-0", "x870_hw_1.gif"),
    ("theme-1", "x870_hw_2.gif"),
    ("theme-2", "x870_hw_3.gif"),
];

fn bad<T>(text: impl std::fmt::Display) -> Result<T> {
    Err(AssetError::Firmware(format!("MB Manager: {text}")))
}

fn bytes(data: &[u8], at: u64, len: u64) -> Result<&[u8]> {
    let part = at.checked_add(len).and_then(|end| data.get(usize::try_from(at).ok()?..usize::try_from(end).ok()?));
    part.map_or_else(|| bad("the file is damaged"), Ok)
}

/// A little-endian number of `len` bytes, at most 8
fn number(data: &[u8], at: u64, len: u64) -> Result<u64> {
    Ok(bytes(data, at, len)?.iter().rev().fold(0, |n, b| n << 8 | u64::from(*b)))
}

/// Reads the program from the ZIP file, or the program itself.
pub fn read_program(path: &Path) -> Result<Vec<u8>> {
    let io = |source| AssetError::Io { path: path.to_path_buf(), source };
    let mut file = File::open(path).map_err(io)?;
    let size = file.metadata().map_err(io)?.len();
    let mut start = Vec::new();
    file.by_ref().take(4).read_to_end(&mut start).map_err(io)?;
    if start.starts_with(b"MZ") {
        return read_part(&mut file, 0, size);
    }
    if start != b"PK\x03\x04" {
        return bad("neither ASUS's ZIP file nor the program");
    }
    let entries = zip_entries(&mut file, size)?;
    let mut read = |name: &str| match entries.iter().find(|e| e.name.rsplit('/').next() == Some(name)) {
        Some(entry) => read_entry(&mut file, entry),
        None => bad(format!("{name} is not in the ZIP file")),
    };
    let header = read("data1.hdr")?;
    let program = cab_file(&header, PROGRAM)?;
    let cabinet = read(&format!("data{}.cab", program.volume))?;
    unpack(&cabinet, &program)
}

fn read_part(file: &mut File, at: u64, len: u64) -> Result<Vec<u8>> {
    if len > MAX_PART {
        return Err(AssetError::TooLarge(PROGRAM.into(), len, MAX_PART));
    }
    let mut data = Vec::new();
    let read = file.seek(SeekFrom::Start(at)).and_then(|_| file.take(len).read_to_end(&mut data));
    match read {
        Ok(n) if n as u64 == len => Ok(data),
        Ok(_) => bad("the file is not complete"),
        Err(e) => bad(e),
    }
}

struct ZipEntry {
    name: String,
    deflated: bool,
    packed: u64,
    size: u64,
    header: u64,
}

fn zip_entries(file: &mut File, size: u64) -> Result<Vec<ZipEntry>> {
    // The end record is followed by a comment of at most 64 KB.
    let tail_start = size.saturating_sub(22 + 0xffff);
    let tail = read_part(file, tail_start, size - tail_start)?;
    let Some(end) = tail.windows(4).rposition(|w| w == b"PK\x05\x06") else {
        return bad("the ZIP file is not complete");
    };
    let end = end as u64;
    let directory = read_part(file, number(&tail, end + 16, 4)?, number(&tail, end + 12, 4)?)?;
    let mut entries = Vec::new();
    let mut at = 0;
    while at < directory.len() as u64 {
        if bytes(&directory, at, 4)? != b"PK\x01\x02" {
            return bad("the ZIP file is damaged");
        }
        let field = |offset, len| number(&directory, at + offset, len);
        let name = field(28, 2)?;
        entries.push(ZipEntry {
            name: String::from_utf8_lossy(bytes(&directory, at + 46, name)?).into_owned(),
            deflated: match field(10, 2)? {
                0 => false,
                8 => true,
                _ => return bad("unknown compression in the ZIP file"),
            },
            packed: field(20, 4)?,
            size: field(24, 4)?,
            header: field(42, 4)?,
        });
        at += 46 + name + field(30, 2)? + field(32, 2)?;
    }
    Ok(entries)
}

fn read_entry(file: &mut File, entry: &ZipEntry) -> Result<Vec<u8>> {
    let header = read_part(file, entry.header, 30)?;
    let start = entry.header + 30 + number(&header, 26, 2)? + number(&header, 28, 2)?;
    let packed = read_part(file, start, entry.packed)?;
    if !entry.deflated {
        return Ok(packed);
    }
    if entry.size > MAX_PART {
        return Err(AssetError::TooLarge(entry.name.clone(), entry.size, MAX_PART));
    }
    let mut data = Vec::new();
    inflate(&packed, entry.size, &mut data)?;
    if data.len() as u64 != entry.size {
        return bad(format!("{} is damaged", entry.name));
    }
    Ok(data)
}

/// Appends at most `limit` unpacked bytes.
fn inflate(packed: &[u8], limit: u64, data: &mut Vec<u8>) -> Result<()> {
    match DeflateDecoder::new(packed).take(limit).read_to_end(data) {
        Ok(_) => Ok(()),
        Err(e) => bad(format!("damaged data: {e}")),
    }
}

/// A file in an InstallShield cabinet
struct CabFile {
    size: u64,
    packed: u64,
    offset: u64,
    volume: u64,
}

/// Looks `name` up in the header of an InstallShield setup (version 6 or later).
fn cab_file(header: &[u8], name: &str) -> Result<CabFile> {
    const DESCRIPTOR: u64 = 0x57;
    if !header.starts_with(b"ISc(") {
        return bad("data1.hdr is not an InstallShield header");
    }
    let descriptor = number(header, 12, 4)?;
    let table = descriptor + number(header, descriptor + 0x0c, 4)?;
    let files = table + number(header, descriptor + 0x2c, 4)?;
    let wanted: Vec<u8> = name.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
    for i in 0..number(header, descriptor + 0x28, 4)? {
        let at = files + i * DESCRIPTOR;
        let name_at = table + number(header, at + 0x3a, 4)?;
        if bytes(header, name_at, wanted.len() as u64).is_ok_and(|n| n == wanted) {
            if number(header, at, 2)? != 4 {
                return bad("the program is stored in an unknown way");
            }
            return Ok(CabFile {
                size: number(header, at + 2, 8)?,
                packed: number(header, at + 10, 8)?,
                offset: number(header, at + 18, 8)?,
                volume: number(header, at + 0x55, 2)?,
            });
        }
    }
    bad(format!("{name} is not in the setup"))
}

/// Unpacks a file: blocks of deflated data, each after its length
fn unpack(cabinet: &[u8], file: &CabFile) -> Result<Vec<u8>> {
    if file.size > MAX_PART {
        return Err(AssetError::TooLarge(PROGRAM.into(), file.size, MAX_PART));
    }
    let packed = bytes(cabinet, file.offset, file.packed)?;
    let mut data = Vec::new();
    let mut at = 0;
    while at < packed.len() as u64 {
        let len = number(packed, at, 2)?;
        let left = file.size - data.len() as u64;
        inflate(bytes(packed, at + 2, len)?, left, &mut data)?;
        at += 2 + len;
    }
    if data.len() as u64 != file.size {
        return bad("the program is not complete");
    }
    Ok(data)
}

/// The pictures in the program: PNG files and GIF animations
pub fn pictures(program: &[u8]) -> Result<Vec<(&'static str, &[u8])>> {
    let mut found = Vec::new();
    for (name, path) in PICTURES {
        let magic: &[u8] = if path.ends_with(".png") { b"\x89PNG\r\n\x1a\n" } else { b"GIF89a" };
        // The path also appears in the program's text, where no picture follows.
        let picture = positions(program, path.as_bytes()).find_map(|at| {
            let start = (at + path.len()) as u64;
            let len = number(program, start, 8).ok().filter(|len| *len <= MAX_PICTURE)?;
            bytes(program, start + 8, len).ok().filter(|data| data.starts_with(magic))
        });
        if let Some(picture) = picture {
            found.push((name, picture));
        }
    }
    if found.is_empty() {
        return bad("no pictures for the X870E Extreme were found. This version is not known");
    }
    Ok(found)
}

/// All positions of `text`
fn positions<'a>(data: &'a [u8], text: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
    let first = text[0];
    data.iter()
        .enumerate()
        .filter(move |(at, byte)| **byte == first && data[*at..].starts_with(text))
        .map(|(at, _)| at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::DeflateEncoder, Compression};
    use std::io::Write;

    fn deflate(data: &[u8]) -> Vec<u8> {
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    /// A made-up program with a wallpaper and an animation
    fn program() -> Vec<u8> {
        let mut d = b"MZ code \"bg_img/x870_01.png\" and more code to look at".to_vec();
        for (path, data) in [
            ("static/bg_img/x870_01.png", &b"\x89PNG\r\n\x1a\nwallpaper"[..]),
            ("static/bg_anim/x870_launch2.gif", b"GIF89a animation"),
        ] {
            d.extend((path.len() as u64).to_le_bytes());
            d.extend(path.as_bytes());
            d.extend((data.len() as u64).to_le_bytes());
            d.extend(data);
        }
        d
    }

    fn setup(program: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let mut cabinet = vec![0; 512];
        for block in program.chunks(50) {
            let packed = deflate(block);
            cabinet.extend((packed.len() as u16).to_le_bytes());
            cabinet.extend(packed);
        }
        let mut header = vec![0u8; 0x400];
        let mut put = |at: usize, b: &[u8]| header[at..at + b.len()].copy_from_slice(b);
        put(0, b"ISc(");
        put(12, &0x200u32.to_le_bytes());
        put(0x20c, &0x40u32.to_le_bytes());
        put(0x228, &2u32.to_le_bytes());
        put(0x22c, &0x10u32.to_le_bytes());
        let second = 0x250 + 0x57;
        put(second, &4u16.to_le_bytes());
        put(second + 2, &(program.len() as u64).to_le_bytes());
        put(second + 10, &(cabinet.len() as u64 - 512).to_le_bytes());
        put(second + 18, &512u64.to_le_bytes());
        put(second + 0x3a, &0x100u32.to_le_bytes());
        put(second + 0x55, &2u16.to_le_bytes());
        put(0x340, &PROGRAM.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>());
        (header, cabinet)
    }

    fn zip(files: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let (mut d, mut directory) = (Vec::new(), Vec::new());
        for (name, data, packed) in files {
            let body = if *packed { deflate(data) } else { data.to_vec() };
            let mut common = vec![20, 0, 0, 0, if *packed { 8 } else { 0 }, 0];
            common.extend([0; 8]);
            common.extend((body.len() as u32).to_le_bytes());
            common.extend((data.len() as u32).to_le_bytes());
            common.extend((name.len() as u16).to_le_bytes());
            common.extend([0; 2]);
            directory.extend(b"PK\x01\x02\x14\x00");
            directory.extend(&common);
            directory.extend([0; 10]);
            directory.extend((d.len() as u32).to_le_bytes());
            directory.extend(name.as_bytes());
            d.extend(b"PK\x03\x04");
            d.extend(&common);
            d.extend(name.as_bytes());
            d.extend(body);
        }
        let start = d.len() as u32;
        d.extend(&directory);
        d.extend(b"PK\x05\x06\0\0\0\0");
        d.extend([files.len() as u8, 0, files.len() as u8, 0]);
        d.extend((directory.len() as u32).to_le_bytes());
        d.extend(start.to_le_bytes());
        d.extend([0, 0]);
        d
    }

    fn read(name: &str, data: &[u8]) -> Result<Vec<u8>> {
        let path = std::env::temp_dir().join(format!("x870e-mbm-{}-{name}", std::process::id()));
        std::fs::write(&path, data).unwrap();
        let result = read_program(&path);
        std::fs::remove_file(&path).unwrap();
        result
    }

    #[test]
    fn pictures_are_found_in_the_download_and_in_the_program() {
        let program = program();
        let (header, cabinet) = setup(&program);
        let download = zip(&[("App/data1.hdr", &header, true), ("App/data2.cab", &cabinet, false)]);
        assert!(read("download", &download).unwrap() == program);
        assert!(read("program", &program).unwrap() == program);
        let found = pictures(&program).unwrap();
        assert_eq!(found[0], ("wallpaper-0", &b"\x89PNG\r\n\x1a\nwallpaper"[..]));
        assert_eq!(found[1], ("animation-1", &b"GIF89a animation"[..]));
        assert_eq!(found.len(), 2);
    }

    #[test]
    fn damaged_files_are_errors() {
        let program = program();
        let (header, cabinet) = setup(&program);
        let download = zip(&[("data1.hdr", &header, true), ("data2.cab", &cabinet, true)]);
        for length in (0..download.len() - 2).step_by(7) {
            assert!(read("short", &download[..length]).is_err(), "{length}");
        }
        // Any other damage may go unnoticed, but it must not panic.
        for at in 0..download.len() {
            let mut damaged = download.clone();
            damaged[at] ^= 0xff;
            let _ = read("damaged", &damaged).map(|p| pictures(&p).is_ok());
        }
        assert!(pictures(b"MZ other program").is_err());
        assert!(read("other", &zip(&[("readme.txt", b"hello", true)])).is_err());
    }
}
