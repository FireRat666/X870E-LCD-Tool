//! Asset packs for the X870E LCD tool.
//!
//! A pack is a plain directory with a `pack.json` manifest, PNG/JPEG images, bitmap or
//! TTF/OTF fonts and animations (see `docs/asset-packs.md`). [`extract`] makes one from
//! a firmware file the user owns; users can also write their own. [`Skin`] is what the
//! renderers use: the selected pack, with the free built-in font for whatever it lacks.

pub mod animation;
pub mod extract;
pub mod firmware;
pub mod font;
pub mod mb_manager;
pub mod pack;
pub mod roles;
pub mod skin;

pub use animation::Animation;
pub use font::{BitmapFont, Glyph};
pub use pack::{list_packs, packs_dir, AssetPack, PackInfo};
pub use skin::Skin;

use std::path::PathBuf;
use thiserror::Error;

/// Everything that can go wrong with a pack or a firmware file. Bad input is always
/// reported through this type, never by a panic.
#[derive(Debug, Error)]
pub enum AssetError {
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{0} is too large ({1} bytes, the limit is {2})")]
    TooLarge(String, u64, u64),
    #[error("invalid path \"{0}\": it must stay inside the pack directory")]
    UnsafePath(String),
    #[error("invalid manifest: {0}")]
    Manifest(String),
    #[error("invalid image: {0}")]
    Image(String),
    #[error("invalid font: {0}")]
    Font(String),
    #[error("invalid animation: {0}")]
    Animation(String),
    #[error("invalid firmware file: {0}")]
    Firmware(String),
    #[error("unknown firmware version {found} (known: {known}); nothing was extracted")]
    UnknownFirmware { found: String, known: String },
    #[error("{0}")]
    Pack(String),
}

pub type Result<T> = std::result::Result<T, AssetError>;

/// Reads a file of at most `limit` bytes.
pub(crate) fn read_limited(path: &std::path::Path, limit: u64) -> Result<Vec<u8>> {
    read_open(open_file(path)?, path, limit)
}

/// Opens a regular file. A pipe in its place is an error, not a wait for its other end.
pub(crate) fn open_file(path: &std::path::Path) -> Result<std::fs::File> {
    let io = |source| AssetError::Io { path: path.to_path_buf(), source };
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    let file = options.open(path).map_err(io)?;
    if !file.metadata().map_err(io)?.is_file() {
        return Err(io(std::io::Error::other("not a regular file")));
    }
    Ok(file)
}

/// The same for an open file. `path` is only for the errors.
pub(crate) fn read_open(file: std::fs::File, path: &std::path::Path, limit: u64) -> Result<Vec<u8>> {
    use std::io::Read;
    let io = |source| AssetError::Io { path: path.to_path_buf(), source };
    let len = file.metadata().map_err(io)?.len();
    let mut data = Vec::new();
    // `take` also covers special files and files that grow while they are read.
    file.take(limit + 1).read_to_end(&mut data).map_err(io)?;
    if data.len() as u64 > limit {
        let name = path.display().to_string();
        return Err(AssetError::TooLarge(name, len.max(data.len() as u64), limit));
    }
    Ok(data)
}

/// Decodes an image with limits on its size, so that a small file cannot ask for
/// gigabytes of memory.
pub(crate) fn decode_image(data: &[u8]) -> Result<image::DynamicImage> {
    let error = |e: String| AssetError::Image(e);
    let mut reader = image::ImageReader::new(std::io::Cursor::new(data))
        .with_guessed_format()
        .map_err(|e| error(e.to_string()))?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    reader.decode().map_err(|e| error(e.to_string()))
}
