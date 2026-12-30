//! Asset packs on disk. The format is described in `docs/asset-packs.md`.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use image::RgbaImage;
use serde::{Deserialize, Serialize};

use crate::font::FontFile;
use crate::roles::FontRole;
use crate::animation::{file_id, FileId};
use crate::{decode_image, open_file, read_limited, read_open, Animation, AssetError, BitmapFont, Result};

pub const MANIFEST: &str = "pack.json";
pub const FORMAT: &str = "x870e-lcd-assets";
pub const FORMAT_VERSION: u32 = 1;

const MAX_MANIFEST: u64 = 4 * 1024 * 1024;
const MAX_IMAGE: u64 = 64 * 1024 * 1024;
const MAX_FONT: u64 = 32 * 1024 * 1024;
const MAX_ANIMATION: u64 = 512 * 1024 * 1024;
const MAX_ENTRIES: usize = 1000;

/// The contents of `pack.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Always [`FORMAT`].
    pub format: String,
    /// Always [`FORMAT_VERSION`].
    pub version: u32,
    /// Name shown to the user.
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub author: String,
    /// Where the pack comes from, for example the firmware version.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
    #[serde(default)]
    pub images: BTreeMap<String, String>,
    #[serde(default)]
    pub fonts: BTreeMap<String, FontEntry>,
    #[serde(default)]
    pub animations: BTreeMap<String, AnimationEntry>,
    #[serde(default)]
    pub colors: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum FontEntry {
    /// The JSON form of [`FontFile`].
    Bitmap { file: String },
    /// A TTF or OTF file.
    Outline { file: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum AnimationEntry {
    /// AVI file with MJPEG frames.
    Avi { file: String },
    Gif { file: String },
    /// Directory of PNG or JPEG files, shown in the order of their names.
    Frames { dir: String, fps: f32 },
}

impl Manifest {
    pub fn new(name: &str) -> Self {
        Self {
            format: FORMAT.to_string(),
            version: FORMAT_VERSION,
            name: name.to_string(),
            author: String::new(),
            source: String::new(),
            images: BTreeMap::new(),
            fonts: BTreeMap::new(),
            animations: BTreeMap::new(),
            colors: BTreeMap::new(),
        }
    }
}

/// An opened pack: a checked manifest and its directory. Files are read when asked for.
#[derive(Debug, Clone)]
pub struct AssetPack {
    root: PathBuf,
    /// The directory that the manifest is from
    id: FileId,
    pub manifest: Manifest,
}

impl AssetPack {
    pub fn open(dir: &Path) -> Result<Self> {
        let io = |source| AssetError::Io { path: dir.to_path_buf(), source };
        let root = dir.canonicalize().map_err(io)?;
        let id = file_id(&root.metadata().map_err(io)?);
        let data = read_limited(&root.join(MANIFEST), MAX_MANIFEST)?;
        let bad = |text: String| Err(AssetError::Manifest(text));

        // Look at the version first: a newer one may have fields this one does not know.
        #[derive(Deserialize)]
        struct Head {
            format: String,
            version: u32,
        }
        let parse_error = |e: serde_json::Error| AssetError::Manifest(e.to_string());
        let head: Head = serde_json::from_slice(&data).map_err(parse_error)?;
        if head.format != FORMAT {
            return bad(format!("format \"{}\" instead of \"{FORMAT}\"", head.format));
        }
        if head.version != FORMAT_VERSION {
            let version = head.version;
            return bad(format!("version {version}; this program reads version {FORMAT_VERSION}"));
        }
        let manifest: Manifest = serde_json::from_slice(&data).map_err(parse_error)?;
        let count = manifest.images.len() + manifest.fonts.len() + manifest.animations.len();
        if count > MAX_ENTRIES {
            return bad(format!("{count} entries, the limit is {MAX_ENTRIES}"));
        }
        let pack = Self { root, id, manifest };
        pack.check_same()?;
        for path in pack.paths() {
            check_relative(path)?;
        }
        for (name, color) in &pack.manifest.colors {
            if parse_color(color).is_none() {
                return bad(format!("color {name}: \"{color}\" is not #RRGGBB"));
            }
        }
        Ok(pack)
    }

    pub fn dir(&self) -> &Path {
        &self.root
    }

    fn paths(&self) -> impl Iterator<Item = &String> {
        let fonts = self.manifest.fonts.values().map(|f| match f {
            FontEntry::Bitmap { file } | FontEntry::Outline { file } => file,
        });
        let animations = self.manifest.animations.values().map(|a| match a {
            AnimationEntry::Avi { file } | AnimationEntry::Gif { file } => file,
            AnimationEntry::Frames { dir, .. } => dir,
        });
        self.manifest.images.values().chain(fonts).chain(animations)
    }

    /// Full path of a file of the pack. Links are followed first, so that one cannot lead
    /// out of the pack.
    fn path(&self, relative: &str) -> Result<PathBuf> {
        check_relative(relative)?;
        let path = self.root.join(relative);
        let path = path.canonicalize().map_err(|source| AssetError::Io { path, source })?;
        if !path.starts_with(&self.root) {
            return Err(AssetError::UnsafePath(relative.to_string()));
        }
        Ok(path)
    }

    /// An error if another pack has taken this one's place: its files do not belong to the manifest.
    fn check_same(&self) -> Result<()> {
        match self.root.metadata() {
            Ok(meta) if file_id(&meta) == self.id => Ok(()),
            _ => Err(AssetError::Pack("the pack was replaced or removed: load it again".into())),
        }
    }

    /// Whether what was opened is of this pack. The path can have changed since it was checked.
    fn check_opened(&self, file: &std::fs::File, relative: &str) -> Result<()> {
        self.check_same()?;
        #[cfg(target_os = "linux")]
        self.check_inside(std::fs::read_link(opened_path(file)), relative)?;
        #[cfg(not(target_os = "linux"))]
        let _ = (file, relative);
        Ok(())
    }

    /// `path`: where the open file is. If nobody can tell, it is not used.
    #[cfg(target_os = "linux")]
    fn check_inside(&self, path: std::io::Result<PathBuf>, relative: &str) -> Result<()> {
        match path {
            Ok(path) if path.starts_with(&self.root) => Ok(()),
            Ok(_) => Err(AssetError::UnsafePath(relative.to_string())),
            Err(e) => {
                let text = format!("cannot tell whether \"{relative}\" is inside of the pack, /proc is needed: {e}");
                Err(AssetError::Pack(text))
            }
        }
    }

    fn read(&self, relative: &str, limit: u64) -> Result<Vec<u8>> {
        let path = self.path(relative)?;
        let file = open_file(&path)?;
        self.check_opened(&file, relative)?;
        read_open(file, &path, limit)
    }

    fn frames(&self, relative: &str, fps: f32) -> Result<Animation> {
        let path = self.path(relative)?;
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut options = std::fs::OpenOptions::new();
            options.read(true).custom_flags(libc::O_DIRECTORY | libc::O_NONBLOCK);
            let dir = options.open(&path).map_err(|source| AssetError::Io { path: path.clone(), source })?;
            self.check_opened(&dir, relative)?;
            Animation::from_listing(&opened_path(&dir), &path, fps)
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.check_same()?;
            Animation::from_dir(&path, fps)
        }
    }

    pub fn image(&self, name: &str) -> Result<Option<RgbaImage>> {
        let Some(file) = self.manifest.images.get(name) else { return Ok(None) };
        let data = self.read(file, MAX_IMAGE)?;
        Ok(Some(decode_image(&data)?.to_rgba8()))
    }

    pub fn font(&self, role: &FontRole) -> Result<Option<BitmapFont>> {
        match self.manifest.fonts.get(role.name) {
            None => Ok(None),
            Some(FontEntry::Bitmap { file }) => self.bitmap_font(file).map(Some),
            Some(FontEntry::Outline { file }) => {
                let data = self.read(file, MAX_FONT)?;
                BitmapFont::from_outline(&data, role, false).map(Some)
            }
        }
    }

    fn bitmap_font(&self, file: &str) -> Result<BitmapFont> {
        let data = self.read(file, MAX_FONT)?;
        let font: FontFile =
            serde_json::from_slice(&data).map_err(|e| AssetError::Font(e.to_string()))?;
        let atlas = decode_image(&self.read(&font.atlas, MAX_IMAGE)?)?;
        BitmapFont::from_file(&font, &atlas)
    }

    pub fn animation(&self, name: &str) -> Result<Option<Animation>> {
        Ok(Some(match self.manifest.animations.get(name) {
            None => return Ok(None),
            Some(AnimationEntry::Avi { file }) => {
                Animation::from_avi(self.read(file, MAX_ANIMATION)?)?
            }
            Some(AnimationEntry::Gif { file }) => {
                Animation::from_gif(&self.read(file, MAX_ANIMATION)?)?
            }
            Some(AnimationEntry::Frames { dir, fps }) => self.frames(dir, *fps)?,
        }))
    }

    pub fn color(&self, name: &str) -> Option<[u8; 3]> {
        parse_color(self.manifest.colors.get(name)?)
    }

    /// Reads every asset and returns what is wrong with it.
    pub fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        let mut check = |kind: &str, name: &str, error: Option<AssetError>| {
            if let Some(e) = error {
                problems.push(format!("{kind} \"{name}\": {e}"));
            }
        };
        for name in self.manifest.images.keys() {
            check("image", name, self.image(name).err());
        }
        for (name, entry) in &self.manifest.fonts {
            let error = match entry {
                FontEntry::Bitmap { file } => self.bitmap_font(file).err(),
                FontEntry::Outline { .. } => {
                    let role = crate::roles::FONT_ROLES.iter().find(|r| r.name == name);
                    role.and_then(|role| self.font(role).err())
                }
            };
            check("font", name, error);
        }
        for name in self.manifest.animations.keys() {
            let error = match self.animation(name) {
                Ok(Some(animation)) => (0..animation.len()).find_map(|i| animation.frame(i).err()),
                Ok(None) => None,
                Err(e) => Some(e),
            };
            check("animation", name, error);
        }
        problems
    }
}

/// A path that leads to the open file, whatever has happened to its name
#[cfg(target_os = "linux")]
fn opened_path(file: &std::fs::File) -> PathBuf {
    use std::os::fd::AsRawFd;
    format!("/proc/self/fd/{}", file.as_raw_fd()).into()
}

/// Accepts only plain relative paths: no root, no "..", no drive or backslash.
pub fn check_relative(path: &str) -> Result<()> {
    let plain = !path.is_empty()
        && path.len() <= 512
        && !path.contains(['\\', ':', '\0'])
        && Path::new(path).components().all(|c| matches!(c, Component::Normal(_)));
    plain.then_some(()).ok_or_else(|| AssetError::UnsafePath(path.to_string()))
}

pub fn parse_color(text: &str) -> Option<[u8; 3]> {
    let hex = text.strip_prefix('#').filter(|h| h.len() == 6 && h.is_ascii())?;
    let part = |i: usize| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok();
    // from_str_radix takes "+1"
    hex.bytes().all(|b| b.is_ascii_hexdigit()).then_some([part(0)?, part(2)?, part(4)?])
}

/// `$XDG_DATA_HOME/x870e-lcd/packs`: one directory per pack.
pub fn packs_dir() -> PathBuf {
    let set = |name| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    set("XDG_DATA_HOME")
        .or_else(|| set("HOME").map(|home| home.join(".local/share")))
        .unwrap_or_else(std::env::temp_dir)
        .join("x870e-lcd")
        .join("packs")
}

/// Directory names a pack can have, so that a name is never a path.
pub fn check_pack_id(id: &str) -> Result<()> {
    let ok = (1..=64).contains(&id.len())
        && !id.starts_with('.')
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    let text = format!("\"{id}\" cannot be a pack name: use letters, digits, '.', '_' and '-'");
    ok.then_some(()).ok_or(AssetError::Pack(text))
}

/// Gives packs their names back that were set aside while they were replaced, if that was
/// interrupted: `.NAME.PROCESS.old`. One whose name is taken stays as it is. Does nothing
/// while a program is replacing a pack: that one still needs what it set aside.
pub fn restore_moved_packs(packs_dir: &Path) {
    let mut lock = None;
    let mut entries: Vec<_> = std::fs::read_dir(packs_dir).into_iter().flatten().flatten().collect();
    // The newest first, should there be several of one name
    entries.sort_by_cached_key(|e| std::cmp::Reverse(e.metadata().and_then(|m| m.modified()).ok()));
    for entry in entries {
        let name = entry.file_name();
        let id = name.to_str().and_then(|n| n.strip_prefix('.')?.strip_suffix(".old")?.rsplit_once('.'));
        let Some((id, process)) = id else { continue };
        if lock.is_none() {
            let file = open_lock(packs_dir);
            if file.as_ref().is_ok_and(|f| matches!(f.try_lock(), Err(std::fs::TryLockError::WouldBlock))) {
                return;
            }
            // Held until the end, if there is one
            lock = Some(file);
        }
        let target = packs_dir.join(id);
        let ours = process.parse::<u32>().is_ok() && check_pack_id(id).is_ok();
        if ours && !target.exists() && AssetPack::open(&entry.path()).is_ok() {
            // Never replaces a pack: a directory with files is not overwritten.
            let _ = std::fs::rename(entry.path(), target);
        }
    }
}

/// The file that is locked while a pack is set aside
pub(crate) fn open_lock(packs_dir: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new().write(true).create(true).truncate(false).open(packs_dir.join(".lock"))
}

/// File next to the packs that holds the name of the selected one.
fn selection_file(packs_dir: &Path) -> PathBuf {
    packs_dir.with_file_name("selected-pack")
}

/// Name of the pack the user selected, in any of the programs.
pub fn selected_pack(packs_dir: &Path) -> Option<String> {
    let data = read_limited(&selection_file(packs_dir), 256).ok()?;
    let id = String::from_utf8(data).ok()?.trim().to_string();
    check_pack_id(&id).is_ok().then_some(id)
}

/// Remembers the selected pack; `None` for the built-in assets. Other programs see the old choice
/// or the new one, and an error leaves the old one.
pub fn select_pack(packs_dir: &Path, id: Option<&str>) -> Result<()> {
    let file = selection_file(packs_dir);
    let io = |source| AssetError::Io { path: file.clone(), source };
    if let Some(id) = id {
        check_pack_id(id)?;
    }
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).map_err(io)?;
    }
    let part = packs_dir.with_file_name(format!("selected-pack.{}.part", std::process::id()));
    let write = || {
        let mut out = std::fs::File::create(&part)?;
        std::io::Write::write_all(&mut out, id.unwrap_or_default().as_bytes())?;
        out.sync_all()?;
        std::fs::rename(&part, &file)
    };
    write().map_err(|e| {
        let _ = std::fs::remove_file(&part);
        io(e)
    })
}

/// A directory in [`packs_dir`].
#[derive(Debug, Clone)]
pub struct PackInfo {
    /// Name of the directory; selects the pack.
    pub id: String,
    pub path: PathBuf,
    /// The manifest, or why it cannot be used.
    pub manifest: std::result::Result<Manifest, String>,
}

/// All packs of the user, sorted by name.
pub fn list_packs(dir: &Path) -> Vec<PackInfo> {
    restore_moved_packs(dir);
    let mut packs: Vec<PackInfo> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let id = entry.file_name().into_string().ok()?;
            let path = entry.path();
            check_pack_id(&id).ok()?;
            path.join(MANIFEST).is_file().then(|| {
                let manifest = AssetPack::open(&path).map(|p| p.manifest).map_err(|e| e.to_string());
                PackInfo { id, path, manifest }
            })
        })
        .collect();
    packs.sort_by(|a, b| a.id.cmp(&b.id));
    packs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn only_files_of_the_same_pack_are_read() {
        let base = std::env::temp_dir().join(format!("x870e-same-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let make = |name: &str, level: u8| {
            let dir = base.join(name);
            std::fs::create_dir_all(dir.join("frames")).unwrap();
            let picture = image::RgbImage::from_pixel(4, 4, image::Rgb([level; 3]));
            picture.save(dir.join("a.png")).unwrap();
            picture.save(dir.join("frames/0.png")).unwrap();
            let manifest = r#"{"format": "x870e-lcd-assets", "version": 1, "name": "t",
                "images": {"a": "a.png", "link": "link.png", "pipe": "pipe.png"},
                "animations": {"f": {"type": "frames", "dir": "frames", "fps": 10}}}"#;
            std::fs::write(dir.join(MANIFEST), manifest).unwrap();
            dir
        };
        let (dir, other) = (make("p", 10), make("other", 200));
        // A link inside of the pack is fine, also an absolute one.
        std::os::unix::fs::symlink(dir.join("a.png"), dir.join("link.png")).unwrap();
        let pipe = std::ffi::CString::new(dir.join("pipe.png").to_str().unwrap()).unwrap();
        // SAFETY: the string ends with 0 and lives until the call returns.
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        let pack = AssetPack::open(&dir).unwrap();
        assert!(pack.image("a").unwrap().is_some() && pack.image("link").unwrap().is_some());
        assert_eq!(pack.animation("f").unwrap().unwrap().frame(0).unwrap().get_pixel(0, 0)[0], 10);
        // Does not wait for the other end
        assert!(pack.image("pipe").unwrap_err().to_string().contains("not a regular file"));
        // The path led out of the pack after it was checked
        let outside = open_file(&other.join("a.png")).unwrap();
        assert!(matches!(pack.check_opened(&outside, "a.png"), Err(AssetError::UnsafePath(_))));
        // Without /proc
        let unknown = pack.check_inside(Err(std::io::ErrorKind::NotFound.into()), "a.png").unwrap_err();
        assert!(unknown.to_string().contains("cannot tell"));

        std::fs::rename(&dir, base.join("before")).unwrap();
        std::fs::rename(&other, &dir).unwrap();
        assert!(pack.image("a").unwrap_err().to_string().contains("replaced"));
        assert!(pack.animation("f").unwrap_err().to_string().contains("replaced"));
        assert!(AssetPack::open(&dir).unwrap().image("a").is_ok());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
