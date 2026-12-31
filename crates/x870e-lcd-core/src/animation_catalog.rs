//! Remembers the uploaded animations on this computer: the panel can neither tell their names nor
//! send them back, and the preview needs the files.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::catalog::config_dir;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AnimationEntry {
    pub title: String,
    pub file_size_bytes: usize,
}

#[derive(Debug, Clone, Default)]
pub struct AnimationCatalog {
    pub slots: BTreeMap<u8, AnimationEntry>,
    dir: PathBuf,
}

impl AnimationCatalog {
    pub fn load() -> Self {
        Self::load_from(&config_dir().join("animations"))
    }

    pub fn load_from(dir: &Path) -> Self {
        let slots = fs::read(dir.join("list.json")).ok();
        let slots = slots.and_then(|json| serde_json::from_slice(&json).ok()).unwrap_or_default();
        Self { slots, dir: dir.into() }
    }

    /// The copy of an uploaded animation
    pub fn path(&self, slot: u8) -> PathBuf {
        self.dir.join(format!("slot_{slot}.avi"))
    }

    pub fn add(&mut self, slot: u8, title: &str, data: &[u8]) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        // An error in between, such as a full disk, must not damage the old copy.
        let part = self.path(slot).with_extension(format!("avi.{}.tmp", std::process::id()));
        if let Err(e) = fs::write(&part, data).and_then(|()| fs::rename(&part, self.path(slot))) {
            let _ = fs::remove_file(&part);
            return Err(e);
        }
        self.slots.insert(slot, AnimationEntry { title: title.into(), file_size_bytes: data.len() });
        self.save()
    }

    pub fn remove(&mut self, slot: u8) -> io::Result<()> {
        if self.slots.remove(&slot).is_some() {
            let _ = fs::remove_file(self.path(slot));
            self.save()?;
        }
        Ok(())
    }

    fn save(&self) -> io::Result<()> {
        let part = self.dir.join("list.json.tmp");
        fs::write(&part, serde_json::to_vec_pretty(&self.slots)?)?;
        fs::rename(part, self.dir.join("list.json"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_are_kept_and_removed() {
        let dir = std::env::temp_dir().join(format!("x870e-lcd-animations-{}", std::process::id()));
        let mut catalog = AnimationCatalog::load_from(&dir);
        assert!(catalog.slots.is_empty());
        catalog.add(7, "waves.avi", b"data").unwrap();
        let mut again = AnimationCatalog::load_from(&dir);
        assert_eq!(again.slots, catalog.slots);
        assert_eq!(fs::read(again.path(7)).unwrap(), b"data");
        // The new copy cannot be written: the old one stays as it is.
        let part = dir.join(format!("slot_7.avi.{}.tmp", std::process::id()));
        fs::create_dir(&part).unwrap();
        assert!(again.add(7, "new.avi", b"new").is_err());
        assert_eq!((fs::read(again.path(7)).unwrap(), &again.slots), (b"data".to_vec(), &catalog.slots));
        fs::remove_dir(&part).unwrap();
        again.add(7, "new.avi", b"new").unwrap();
        assert_eq!(fs::read(again.path(7)).unwrap(), b"new");
        again.remove(7).unwrap();
        assert!(!again.path(7).exists() && AnimationCatalog::load_from(&dir).slots.is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }
}
