//! Writes an asset pack from the user's own firmware file.

use std::path::{Path, PathBuf};

use crate::firmware::{preload, Firmware};
use crate::mb_manager;
use crate::pack::{check_pack_id, open_lock, restore_moved_packs, AnimationEntry, FontEntry, Manifest, MANIFEST};
use crate::{read_limited, AssetError, AssetPack, Result};

const MAX_FIRMWARE: u64 = 64 * 1024 * 1024;

/// What was written.
#[derive(Debug, Clone)]
pub struct Extracted {
    pub path: PathBuf,
    pub firmware: &'static str,
    pub images: usize,
    pub fonts: usize,
    pub animations: usize,
}

/// Extracts `firmware` to `packs_dir/id`, and the separate preload image if given. From
/// `mb_manager`, ASUS's program or its ZIP file, come pictures the preload image did not
/// give: the wallpapers, and small previews in place of the animations. The pack appears only when it is complete. An existing pack is replaced if `overwrite` is
/// set.
pub fn extract(
    firmware: &Path,
    preload_image: Option<&Path>,
    mb_manager: Option<&Path>,
    packs_dir: &Path,
    id: &str,
    overwrite: bool,
) -> Result<Extracted> {
    check_pack_id(id)?;
    restore_moved_packs(packs_dir);
    let target = packs_dir.join(id);
    if target.exists() {
        if !overwrite {
            return Err(AssetError::Pack(format!("the pack \"{id}\" already exists")));
        }
        // Only ever replace something that is a pack.
        AssetPack::open(&target)?;
    }
    let data = read_limited(firmware, MAX_FIRMWARE)?;
    let firmware = Firmware::identify(&data)?;
    let preload_data = match preload_image {
        Some(path) => Some(read_limited(path, preload::SIZE as u64)?),
        None => None,
    };
    let mut videos = preload_data.as_deref().map(preload::assets).transpose()?.unwrap_or_default();
    let program = mb_manager.map(mb_manager::read_program).transpose()?;
    if let Some(program) = &program {
        for (name, picture) in mb_manager::pictures(program)? {
            if !videos.iter().any(|(n, _)| *n == name) {
                videos.push((name, picture));
            }
        }
    }

    create_dir(packs_dir)?;
    let work = packs_dir.join(format!(".{id}.{}.tmp", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    let written = write_pack(&work, &firmware, &videos).and_then(|manifest| {
        publish(&work, &target, overwrite)?;
        Ok(manifest)
    });
    if written.is_err() {
        let _ = std::fs::remove_dir_all(&work);
    }
    let manifest = written?;
    Ok(Extracted {
        path: target,
        firmware: firmware.version.name,
        images: manifest.images.len(),
        fonts: manifest.fonts.len(),
        animations: manifest.animations.len(),
    })
}

/// Moves the finished pack to its place. A pack that is there is kept until the new one
/// has taken its place, and comes back if that fails.
fn publish(work: &Path, target: &Path, overwrite: bool) -> Result<()> {
    // One program after the other, so that nobody takes the place of a pack that is only set aside,
    // or restores it between the steps. Not every file system can lock.
    let lock = target.parent().and_then(|dir| open_lock(dir).ok());
    let _ = lock.as_ref().map(|file| file.lock());
    // It can have appeared since the extraction began.
    if !target.exists() {
        // Fails if a pack appears just now: a directory with files is never replaced.
        return std::fs::rename(work, target).map_err(|e| io(target, e));
    }
    if !overwrite {
        return Err(AssetError::Pack(format!("{} already exists", target.display())));
    }
    AssetPack::open(target)?;
    if exchange(work, target) {
        let _ = std::fs::remove_dir_all(work);
        return Ok(());
    }
    replace_in_steps(work, target)
}

/// In two steps. `restore_moved_packs` knows the name in between, in case that the first one is
/// the last. The caller has the lock.
fn replace_in_steps(work: &Path, target: &Path) -> Result<()> {
    let old = work.with_extension("old");
    std::fs::rename(target, &old).map_err(|e| io(target, e))?;
    if let Err(e) = std::fs::rename(work, target) {
        return Err(match std::fs::rename(&old, target) {
            Ok(()) => io(target, e),
            Err(_) => AssetError::Pack(format!("{}: {e}; the old pack is in {}", target.display(), old.display())),
        });
    }
    let _ = std::fs::remove_dir_all(&old);
    Ok(())
}

/// Lets two directories change places in a single step, so that the name of the pack always
/// leads to a complete one. False if nothing was done: not every file system can do it.
#[cfg(target_os = "linux")]
fn exchange(a: &Path, b: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let path = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes());
    let (Ok(a), Ok(b)) = (path(a), path(b)) else { return false };
    // SAFETY: both are strings that end with 0 and live until the call returns.
    let result =
        unsafe { libc::renameat2(libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), libc::RENAME_EXCHANGE) };
    result == 0
}

#[cfg(not(target_os = "linux"))]
fn exchange(_: &Path, _: &Path) -> bool {
    false
}

fn io(path: &Path, source: std::io::Error) -> AssetError {
    AssetError::Io { path: path.to_path_buf(), source }
}

fn create_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path).map_err(|e| io(path, e))
}

fn write(path: &Path, data: &[u8]) -> Result<()> {
    std::fs::write(path, data).map_err(|e| io(path, e))
}

fn json<T: serde::Serialize>(value: &T) -> Result<Vec<u8>> {
    serde_json::to_vec_pretty(value).map_err(|e| AssetError::Manifest(e.to_string()))
}

fn write_pack(dir: &Path, firmware: &Firmware, videos: &[(&str, &[u8])]) -> Result<Manifest> {
    for part in ["images", "fonts", "animations"] {
        create_dir(&dir.join(part))?;
    }
    let version = firmware.version;
    let mut manifest = Manifest::new(&format!("ASUS firmware {}", version.name));
    manifest.source = format!("extracted from {}; for personal use, do not share", version.name);
    let save = |file: &str, result: image::ImageResult<()>| {
        result.map_err(|e| AssetError::Image(format!("{file}: {e}")))
    };
    for (name, image) in firmware.images()? {
        let file = format!("images/{name}.png");
        save(&file, image.save(dir.join(&file)))?;
        manifest.images.insert(name.to_string(), file);
    }
    for (name, font) in firmware.fonts()? {
        let atlas = format!("fonts/{name}.png");
        let (form, image) = font.to_file(&atlas);
        save(&atlas, image.save(dir.join(&atlas)))?;
        let file = format!("fonts/{name}.json");
        write(&dir.join(&file), &json(&form)?)?;
        manifest.fonts.insert(name.to_string(), FontEntry::Bitmap { file });
    }
    for (name, data) in videos {
        if data.starts_with(b"RIFF") {
            let file = format!("animations/{name}.avi");
            write(&dir.join(&file), data)?;
            manifest.animations.insert(name.to_string(), AnimationEntry::Avi { file });
        } else if data.starts_with(&[0xFF, 0xD8]) {
            let file = format!("images/{name}.jpg");
            write(&dir.join(&file), data)?;
            manifest.images.insert(name.to_string(), file);
        } else if data.starts_with(b"GIF") {
            let file = format!("animations/{name}.gif");
            write(&dir.join(&file), data)?;
            manifest.animations.insert(name.to_string(), AnimationEntry::Gif { file });
        } else if data.starts_with(b"\x89PNG") {
            let file = format!("images/{name}.png");
            write(&dir.join(&file), data)?;
            manifest.images.insert(name.to_string(), file);
        } else {
            let text = format!("preload image: {name} is neither AVI nor JPEG");
            return Err(AssetError::Firmware(text));
        }
    }
    for (name, [r, g, b]) in [
        ("label", version.colors.label),
        ("value", version.colors.value),
        ("title", version.colors.title),
    ] {
        manifest.colors.insert(name.to_string(), format!("#{r:02X}{g:02X}{b:02X}"));
    }
    write(&dir.join(MANIFEST), &json(&manifest)?)?;
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pack_is_replaced_only_when_asked_and_only_by_a_complete_one() {
        let dir = std::env::temp_dir().join(format!("x870e-publish-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pack = |path: &Path, name: &str| {
            create_dir(path).unwrap();
            write(&path.join(MANIFEST), &json(&Manifest::new(name)).unwrap()).unwrap();
        };
        let (work, target) = (dir.join(".p.1.tmp"), dir.join("p"));
        let name = || AssetPack::open(&target).unwrap().manifest.name;
        pack(&target, "old");
        pack(&work, "new");
        assert!(publish(&work, &target, false).is_err());
        assert_eq!(name(), "old");
        // the new pack cannot be moved: the old one comes back
        assert!(publish(&dir.join(".missing.tmp"), &target, true).is_err());
        assert_eq!(name(), "old");
        publish(&work, &target, true).unwrap();
        assert_eq!(name(), "new");
        let left = std::fs::read_dir(&dir).unwrap().flatten().filter(|entry| entry.file_name() != ".lock");
        assert_eq!(left.count(), 1);

        // The program ended between the two steps, once for a pack that is there again
        std::fs::rename(&target, dir.join(".p.77.old")).unwrap();
        pack(&dir.join(".q.r.77.old"), "older");
        pack(&dir.join("q.r"), "newer");
        assert_eq!(crate::list_packs(&dir).len(), 2);
        assert_eq!(name(), "new");
        assert_eq!(AssetPack::open(&dir.join("q.r")).unwrap().manifest.name, "newer");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_pack_set_aside_is_not_restored_while_it_is_being_replaced() {
        let dir = std::env::temp_dir().join(format!("x870e-aside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pack = |name: &str| {
            create_dir(&dir.join(name)).unwrap();
            write(&dir.join(name).join(MANIFEST), &json(&Manifest::new(name)).unwrap()).unwrap();
        };
        pack(".p.1.old");
        let lock = open_lock(&dir).unwrap();
        lock.lock().unwrap();
        assert!(crate::list_packs(&dir).is_empty());
        drop(lock);
        // The program that set it aside is gone
        assert_eq!(crate::list_packs(&dir).len(), 1);

        pack(".p.1.tmp");
        replace_in_steps(&dir.join(".p.1.tmp"), &dir.join("p")).unwrap();
        assert_eq!(AssetPack::open(&dir.join("p")).unwrap().manifest.name, ".p.1.tmp");
        assert!(!dir.join(".p.1.old").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_new_pack_waits_for_the_program_that_set_the_old_one_aside() {
        let dir = std::env::temp_dir().join(format!("x870e-wait-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pack = |name: &str| {
            create_dir(&dir.join(name)).unwrap();
            write(&dir.join(name).join(MANIFEST), &json(&Manifest::new(name)).unwrap()).unwrap();
        };
        pack(".p.1.old");
        pack(".p.2.tmp");
        let lock = open_lock(&dir).unwrap();
        lock.lock().unwrap();
        let (work, target) = (dir.join(".p.2.tmp"), dir.join("p"));
        let other = std::thread::spawn(move || publish(&work, &target, false));
        std::thread::sleep(std::time::Duration::from_millis(200));
        // The first program puts the old pack back: its place must still be free.
        std::fs::rename(dir.join(".p.1.old"), dir.join("p")).unwrap();
        drop(lock);
        assert!(other.join().unwrap().is_err());
        assert_eq!(AssetPack::open(&dir.join("p")).unwrap().manifest.name, ".p.1.old");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_newest_of_several_packs_set_aside_comes_back() {
        let dir = std::env::temp_dir().join(format!("x870e-newest-{}", std::process::id()));
        for newest in [1, 2, 3] {
            let _ = std::fs::remove_dir_all(&dir);
            for process in [1, 2, 3] {
                let path = dir.join(format!(".p.{process}.old"));
                create_dir(&path).unwrap();
                write(&path.join(MANIFEST), &json(&Manifest::new(&process.to_string())).unwrap()).unwrap();
                let age = if process == newest { 10 } else { 1000 };
                let time = std::time::SystemTime::now() - std::time::Duration::from_secs(age);
                std::fs::File::open(&path).unwrap().set_modified(time).unwrap();
            }
            restore_moved_packs(&dir);
            assert_eq!(AssetPack::open(&dir.join("p")).unwrap().manifest.name, newest.to_string());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
