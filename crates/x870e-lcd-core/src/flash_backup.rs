//! Copies the panel's preload image (videos and wallpapers) to a file. This needs a custom
//! firmware with the command for it. The command can only read, and nothing here writes to
//! the panel's flash.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::device::LcdError;
use crate::jpeg_stream::{request, PanelLink, ReplyStatus, Report};
use crate::protocol::new_packet;

const CMD_FLASH_READ: u8 = 0x7d;
const PRELOAD_REGION: u8 = 0;
pub const PRELOAD_SIZE: u32 = 0x0380_0000;
/// The most the firmware sends for one request
const BLOCK: usize = 0x1_0000;
const ATTEMPTS: u32 = 6;
const DATA_TIMEOUT: Duration = Duration::from_millis(1000);

fn packet_flash_read(offset: u32, length: u32) -> Report {
    let mut packet = new_packet();
    packet[1] = CMD_FLASH_READ;
    packet[2] = PRELOAD_REGION;
    packet[3..7].copy_from_slice(&offset.to_le_bytes());
    packet[7..11].copy_from_slice(&length.to_le_bytes());
    packet
}

struct Reply {
    status: ReplyStatus,
    region_size: u32,
    length: u32,
}

fn ask(link: &mut dyn PanelLink, offset: u32, length: u32) -> Result<Option<Reply>, LcdError> {
    let reply = request(link, &packet_flash_read(offset, length), |r| r[2] == 1 || r[3] == PRELOAD_REGION)?;
    Ok(reply.map(|r| Reply {
        status: ReplyStatus::from_byte(r[2]),
        region_size: u32::from_le_bytes([r[4], r[5], r[6], r[7]]),
        length: u32::from_le_bytes([r[8], r[9], r[10], r[11]]),
    }))
}

/// Reads and discards what is left of a transfer.
fn drain_bulk(link: &mut dyn PanelLink) -> Result<(), LcdError> {
    let mut rest = vec![0; BLOCK];
    // One transfer is at most one block; the bound is for a device that never stops.
    for _ in 0..256 {
        if link.read_bulk(&mut rest, Duration::from_millis(100))? == 0 {
            break;
        }
    }
    Ok(())
}

fn read_block(link: &mut dyn PanelLink, offset: u32, block: &mut [u8]) -> Result<(), LcdError> {
    let mut problem = "it does not answer";
    for _ in 0..ATTEMPTS {
        match ask(link, offset, block.len() as u32)? {
            Some(r) if r.status == ReplyStatus::Ok && r.length as usize == block.len() => {
                let mut read = 0;
                while read < block.len() {
                    match link.read_bulk(&mut block[read..], DATA_TIMEOUT)? {
                        0 => break,
                        n => read += n,
                    }
                }
                if read == block.len() {
                    return Ok(());
                }
                problem = "its data stopped";
            }
            Some(r) if r.status == ReplyStatus::Busy => problem = "it is still busy with another transfer",
            Some(r) if r.status == ReplyStatus::NotStarted => problem = "it could not start the transfer",
            // The same request would be refused again.
            Some(r) if r.status == ReplyStatus::Refused => {
                return Err(LcdError::Panel(format!("the panel refused to read the flash at 0x{offset:07x}")))
            }
            Some(_) => problem = "its answer does not fit",
            None => {}
        }
        drain_bulk(link)?;
    }
    Err(LcdError::Panel(format!("could not read the flash at 0x{offset:07x}: {problem}")))
}

/// Whether the last word is the sum of all others
fn sum32_fits(file: &mut File) -> Result<bool, LcdError> {
    file.seek(SeekFrom::Start(0))?;
    let mut left = file.metadata()?.len();
    let (mut sum, mut last) = (0u32, 0u32);
    let mut block = vec![0; BLOCK];
    while left > 0 {
        let part = &mut block[..left.min(BLOCK as u64) as usize];
        file.read_exact(part)?;
        for word in part.chunks_exact(4) {
            sum = sum.wrapping_add(last);
            last = u32::from_le_bytes([word[0], word[1], word[2], word[3]]);
        }
        left -= part.len() as u64;
    }
    Ok(sum == last)
}

/// The first git repository `path` would be in. ASUS's files must not get into one.
fn repository_of(path: &Path) -> Option<PathBuf> {
    let absolute = std::path::absolute(path).ok()?;
    // The nearest directory that exists, so that links are followed
    let parent = absolute.ancestors().skip(1).find_map(|p| p.canonicalize().ok())?;
    parent.ancestors().find(|p| p.join(".git").exists()).map(Path::to_path_buf)
}

fn refuse_repository(target: &Path) -> Result<(), LcdError> {
    match repository_of(target) {
        None => Ok(()),
        Some(repository) => Err(LcdError::Panel(format!(
            "{} is in the git repository {}. The image belongs to ASUS and must not be published: choose another place",
            target.display(),
            repository.display()
        ))),
    }
}

/// Renames a file, but never replaces one: that is a single step, so none can appear in between.
fn rename_new(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes());
        let (old, new) = (path(from)?, path(to)?);
        // SAFETY: both are strings that end with 0 and live until the call returns.
        let result = unsafe {
            libc::renameat2(libc::AT_FDCWD, old.as_ptr(), libc::AT_FDCWD, new.as_ptr(), libc::RENAME_NOREPLACE)
        };
        if result == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        // Some file systems do not know the flag.
        if !matches!(error.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS)) {
            return Err(error);
        }
    }
    // A link is not made either when the name is taken.
    std::fs::hard_link(from, to)?;
    std::fs::remove_file(from)
}

/// What [`backup_preload`] reports
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// Continues a copy that already has this many bytes.
    Resumed(u32),
    Read { done: u32, total: u32 },
    /// Read again and compared: what an earlier call has left, or everything because the
    /// checksum was wrong
    Comparing { done: u32, total: u32 },
}

/// Opens the unfinished copy, or creates it. Only a plain file with a single name is taken: the
/// copy is written over what is there, and that must not be another file.
fn open_part(path: &Path) -> Result<File, LcdError> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let refused = |what: &str| LcdError::Panel(format!("{} is {what}. Remove it first", path.display()));
    if path.is_symlink() {
        return Err(refused("a link"));
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(refused("not a file"));
    }
    #[cfg(unix)]
    if std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
        return Err(refused("a file with more than one name (hard links)"));
    }
    Ok(file)
}

/// Copies the preload image to `target` and checks its checksum. After an error the next
/// call continues where this one stopped.
pub fn backup_preload(
    link: &mut dyn PanelLink,
    target: &Path,
    progress: &mut dyn FnMut(Progress),
) -> Result<(), LcdError> {
    backup(link, target, PRELOAD_SIZE, progress)
}

fn backup(
    link: &mut dyn PanelLink,
    target: &Path,
    size: u32,
    progress: &mut dyn FnMut(Progress),
) -> Result<(), LcdError> {
    if target.exists() {
        return Err(LcdError::Panel(format!("{} already exists", target.display())));
    }
    refuse_repository(target)?;

    match ask(link, 0, 0)? {
        None => return Err(LcdError::Panel("no answer".into())),
        Some(r) if r.status == ReplyStatus::Unknown => {
            return Err(LcdError::Panel(
                "this firmware cannot send its flash. Only the custom firmware built with FLASH_READ=1 can; \
                 the stock and the patched firmware have no command for it"
                    .into(),
            ))
        }
        Some(r) if r.status != ReplyStatus::Ok || r.region_size != size => {
            return Err(LcdError::Panel(format!(
                "unexpected answer: an image of {} bytes instead of {size}",
                r.region_size
            )))
        }
        Some(_) => {}
    }

    if let Some(directory) = target.parent() {
        std::fs::create_dir_all(directory)?;
    }
    // Again: only now is it certain where a path with links or ".." leads.
    refuse_repository(target)?;
    let mut name = target.as_os_str().to_owned();
    name.push(".part");
    let part = PathBuf::from(name);
    let mut file = open_part(&part)?;
    drain_bulk(link)?;

    let mut block = vec![0; BLOCK];
    let mut second = vec![0; BLOCK];
    let mut done = (file.metadata()?.len().min(size.into()) as usize / BLOCK * BLOCK) as u32;
    if done > 0 {
        // The same panel and the same image?
        let last = done - BLOCK as u32;
        file.seek(SeekFrom::Start(last.into()))?;
        file.read_exact(&mut block)?;
        read_block(link, last, &mut second)?;
        if block != second {
            return Err(LcdError::Panel(format!(
                "{} does not fit this panel. Delete it to start again",
                part.display()
            )));
        }
        progress(Progress::Resumed(done));
    }
    let resumed = done;
    file.set_len(done.into())?;
    file.seek(SeekFrom::Start(done.into()))?;
    while done < size {
        let block = &mut block[..BLOCK.min((size - done) as usize)];
        read_block(link, done, block)?;
        file.write_all(block)?;
        done += block.len() as u32;
        progress(Progress::Read { done, total: size });
    }

    // One equal block and the checksum do not prove that the rest came from this image.
    compare(link, &mut file, resumed, progress)?;
    if !sum32_fits(&mut file)? {
        compare(link, &mut file, size, progress)?;
        if !sum32_fits(&mut file)? {
            return Err(LcdError::Panel(format!(
                "the checksum is wrong although the image reads the same twice. The copy is in {}",
                part.display()
            )));
        }
    }
    file.sync_all()?;
    drop(file);
    rename_new(&part, target).map_err(|e| {
        LcdError::Panel(format!("the copy is complete, but it stays in {}: {}: {e}", part.display(), target.display()))
    })
}

/// Reads the first `size` bytes again. A block that differs is read a third time to decide.
fn compare(
    link: &mut dyn PanelLink,
    file: &mut File,
    size: u32,
    progress: &mut dyn FnMut(Progress),
) -> Result<(), LcdError> {
    let (mut old, mut new, mut third) = (vec![0; BLOCK], vec![0; BLOCK], vec![0; BLOCK]);
    let mut done = 0;
    while done < size {
        let length = BLOCK.min((size - done) as usize);
        let (old, new, third) = (&mut old[..length], &mut new[..length], &mut third[..length]);
        file.seek(SeekFrom::Start(done.into()))?;
        file.read_exact(old)?;
        read_block(link, done, new)?;
        if old != new {
            read_block(link, done, third)?;
            if third == new {
                file.seek(SeekFrom::Start(done.into()))?;
                file.write_all(new)?;
            } else if third != old {
                return Err(LcdError::Panel(format!("the flash at 0x{done:07x} reads differently each time")));
            }
        }
        done += length as u32;
        progress(Progress::Comparing { done, total: size });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jpeg_stream::ReportLink;
    use std::collections::VecDeque;

    const SIZE: usize = 5 * BLOCK + 512;

    /// The firmware's command, with faults by the number of the transfer
    struct Panel {
        flash: Vec<u8>,
        supported: bool,
        reports: VecDeque<Report>,
        sending: VecDeque<u8>,
        transfers: u32,
        /// Requests for data (counted from 0) that get this status
        refuse: fn(u32) -> u8,
        requests: u32,
        /// The data of these transfers stops for longer than the time-out
        pauses: Vec<u32>,
        paused: bool,
        flipped: Vec<u32>,
        unplugged_at: Option<u32>,
        requested: Vec<u32>,
    }

    impl Panel {
        fn new() -> Self {
            let mut flash: Vec<u8> = (0..SIZE as u32).map(|i| (i * 7 + i / 251) as u8).collect();
            let words = flash.chunks_exact(4).take(SIZE / 4 - 1);
            let sum = words.fold(0u32, |s, w| s.wrapping_add(u32::from_le_bytes(w.try_into().unwrap())));
            flash[SIZE - 4..].copy_from_slice(&sum.to_le_bytes());
            Self {
                flash,
                supported: true,
                reports: VecDeque::new(),
                sending: VecDeque::new(),
                refuse: |_| 0,
                requests: 0,
                transfers: 0,
                pauses: vec![],
                paused: false,
                flipped: vec![],
                unplugged_at: None,
                requested: vec![],
            }
        }
    }

    impl ReportLink for Panel {
        fn write_report(&mut self, r: &Report) -> Result<(), LcdError> {
            assert_eq!(r[..3], [0xec, 0x7d, 0], "only reads of region 0 are ever sent");
            let mut reply = [0; 65];
            reply[..2].copy_from_slice(&r[..2]);
            let offset = u32::from_le_bytes(r[3..7].try_into().unwrap()) as usize;
            let length = u32::from_le_bytes(r[7..11].try_into().unwrap()) as usize;
            assert!(length <= BLOCK);
            if !self.supported {
                reply[2] = 1;
            } else {
                reply[4..8].copy_from_slice(&(SIZE as u32).to_le_bytes());
                if offset + length > SIZE {
                    reply[2] = 2;
                } else if length > 0 && !self.sending.is_empty() {
                    reply[2] = 3;
                } else if length > 0 && (self.refuse)(self.requests) != 0 {
                    reply[2] = (self.refuse)(self.requests);
                    self.requests += 1;
                } else if length > 0 {
                    self.requests += 1;
                    reply[8..12].copy_from_slice(&r[7..11]);
                    self.requested.push(offset as u32);
                    self.sending.extend(&self.flash[offset..offset + length]);
                    if self.flipped.contains(&self.transfers) {
                        self.sending[100] ^= 4;
                    }
                    self.paused = self.pauses.contains(&self.transfers);
                    self.transfers += 1;
                }
            }
            self.reports.push_back(reply);
            Ok(())
        }

        fn read_report(&mut self, _: Duration) -> Result<Option<Report>, LcdError> {
            Ok(self.reports.pop_front())
        }
    }

    impl PanelLink for Panel {
        fn write_bulk(&mut self, _: &[u8], _: Duration) -> Result<usize, LcdError> {
            panic!("a backup never writes data to the panel")
        }

        fn read_bulk(&mut self, data: &mut [u8], _: Duration) -> Result<usize, LcdError> {
            if self.unplugged_at.is_some_and(|n| self.transfers >= n) {
                return Err(LcdError::Usb(rusb::Error::NoDevice));
            }
            if self.paused && self.sending.len() < BLOCK {
                self.paused = false;
                return Ok(0);
            }
            let n = data.len().min(self.sending.len()).min(20_000);
            self.sending.drain(..n).zip(data).for_each(|(b, d)| *d = b);
            Ok(n)
        }
    }

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("x870e-backup-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            Self(dir)
        }
        fn file(&self) -> PathBuf {
            self.0.join("sub/preload.bin")
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn run(panel: &mut Panel, file: &Path) -> (Result<(), LcdError>, Vec<Progress>) {
        let mut steps = vec![];
        let result = backup(panel, file, SIZE as u32, &mut |p| steps.push(p));
        (result, steps)
    }

    #[test]
    fn copies_everything_despite_pauses() {
        let (dir, mut panel) = (Dir::new("copy"), Panel::new());
        panel.pauses = vec![0, 3];
        let (result, steps) = run(&mut panel, &dir.file());
        result.unwrap();
        assert!(std::fs::read(dir.file()).unwrap() == panel.flash);
        assert_eq!(steps.last(), Some(&Progress::Read { done: SIZE as u32, total: SIZE as u32 }));
        assert_eq!(panel.transfers, 8, "two of six blocks were read again");
        let error = run(&mut panel, &dir.file()).0.unwrap_err().to_string();
        assert!(error.contains("already exists"));
    }

    #[test]
    fn a_transfer_that_does_not_start_is_tried_again_and_a_bad_request_not() {
        let (dir, mut panel) = (Dir::new("status4"), Panel::new());
        panel.refuse = |n| if n % 3 == 1 { 4 } else { 0 };
        run(&mut panel, &dir.file()).0.unwrap();
        assert!(std::fs::read(dir.file()).unwrap() == panel.flash);

        let (dir, mut panel) = (Dir::new("status2"), Panel::new());
        panel.refuse = |n| if n == 2 { 2 } else { 0 };
        let error = run(&mut panel, &dir.file()).0.unwrap_err().to_string();
        assert!(error.contains("refused"), "{error}");
        assert_eq!(panel.requests, 3, "not asked again");

        let (dir, mut panel) = (Dir::new("status4s"), Panel::new());
        panel.refuse = |_| 4;
        let error = run(&mut panel, &dir.file()).0.unwrap_err().to_string();
        assert!(error.contains("could not start"), "{error}");
        assert_eq!(panel.requests, ATTEMPTS);
    }

    #[test]
    fn continues_after_an_error() {
        let (dir, mut panel) = (Dir::new("resume"), Panel::new());
        panel.unplugged_at = Some(4);
        assert!(run(&mut panel, &dir.file()).0.is_err());
        assert!(!dir.file().exists());

        let mut panel = Panel::new();
        let (result, steps) = run(&mut panel, &dir.file());
        result.unwrap();
        assert_eq!(steps[0], Progress::Resumed(3 * BLOCK as u32));
        assert_eq!(panel.requested[..2], [2 * BLOCK as u32, 3 * BLOCK as u32]);
        assert!(std::fs::read(dir.file()).unwrap() == panel.flash);
        assert_eq!(steps.last(), Some(&Progress::Comparing { done: 3 * BLOCK as u32, total: 3 * BLOCK as u32 }));
        assert_eq!(panel.transfers, 1 + 3 + 3, "the last block, the missing ones, and the old ones again");
    }

    #[test]
    fn blocks_of_an_older_image_are_not_kept() {
        let (dir, mut panel) = (Dir::new("mixed"), Panel::new());
        panel.unplugged_at = Some(4);
        assert!(run(&mut panel, &dir.file()).0.is_err());
        // Two words changed places: the checksum is the same, and so is the last block.
        let mut panel = Panel::new();
        let (first, second) = panel.flash.split_at_mut(BLOCK);
        assert_ne!(first[..4], second[4..8]);
        first[..4].swap_with_slice(&mut second[4..8]);
        run(&mut panel, &dir.file()).0.unwrap();
        assert!(std::fs::read(dir.file()).unwrap() == panel.flash);
    }

    #[cfg(unix)]
    #[test]
    fn an_unfinished_copy_that_is_a_link_is_refused() {
        let dir = Dir::new("links");
        std::fs::create_dir_all(dir.0.join("sub")).unwrap();
        let (mine, part) = (dir.0.join("mine"), dir.0.join("sub/preload.bin.part"));
        std::fs::write(&mine, "mine").unwrap();
        for (link, words) in [
            (std::os::unix::fs::symlink as fn(_, _) -> _, "a link"),
            (|a: &PathBuf, b: &PathBuf| std::fs::hard_link(a, b), "hard links"),
        ] {
            link(&mine, &part).unwrap();
            let error = run(&mut Panel::new(), &dir.file()).0.unwrap_err().to_string();
            assert!(error.contains(words), "{error}");
            assert_eq!(std::fs::read(&mine).unwrap(), b"mine");
            std::fs::remove_file(&part).unwrap();
        }
    }

    #[test]
    fn a_copy_of_another_panel_is_not_continued() {
        let (dir, mut panel) = (Dir::new("other"), Panel::new());
        panel.unplugged_at = Some(3);
        assert!(run(&mut panel, &dir.file()).0.is_err());
        let mut panel = Panel::new();
        panel.flash.iter_mut().for_each(|b| *b ^= 1);
        let error = run(&mut panel, &dir.file()).0.unwrap_err().to_string();
        assert!(error.contains("does not fit"), "{error}");
    }

    #[test]
    fn a_wrong_byte_is_found_and_corrected() {
        let (dir, mut panel) = (Dir::new("flip"), Panel::new());
        panel.flipped = vec![2, 10];
        let (result, steps) = run(&mut panel, &dir.file());
        result.unwrap();
        assert!(matches!(steps.last(), Some(Progress::Comparing { .. })));
        assert!(std::fs::read(dir.file()).unwrap() == panel.flash);

        // An image that is wrong in the flash itself
        let (dir, mut panel) = (Dir::new("bad"), Panel::new());
        panel.flash[5] ^= 1;
        let error = run(&mut panel, &dir.file()).0.unwrap_err().to_string();
        assert!(error.contains("checksum"), "{error}");
        assert!(!dir.file().exists());
    }

    #[test]
    fn other_firmware_and_repositories_are_refused() {
        let (dir, mut panel) = (Dir::new("stock"), Panel::new());
        panel.supported = false;
        let error = run(&mut panel, &dir.file()).0.unwrap_err().to_string();
        assert!(error.contains("FLASH_READ=1"), "{error}");
        assert!(!dir.0.exists(), "nothing is created");

        std::fs::create_dir_all(dir.0.join(".git")).unwrap();
        let error = run(&mut Panel::new(), &dir.file()).0.unwrap_err().to_string();
        assert!(error.contains("git repository"), "{error}");
    }

    #[test]
    fn a_path_that_only_later_leads_into_a_repository_is_refused() {
        let dir = Dir::new("dots");
        std::fs::create_dir_all(dir.0.join("repo/.git")).unwrap();
        let file = dir.0.join("new/../repo/preload.bin");
        let error = run(&mut Panel::new(), &file).0.unwrap_err().to_string();
        assert!(error.contains("git repository"), "{error}");
        assert_eq!(std::fs::read_dir(dir.0.join("repo")).unwrap().count(), 1, "nothing is written there");
    }

    #[test]
    fn a_file_that_appears_during_the_copy_is_kept() {
        let (dir, mut panel) = (Dir::new("appears"), Panel::new());
        let file = dir.file();
        let error = backup(&mut panel, &file, SIZE as u32, &mut |_| std::fs::write(&file, "mine").unwrap());
        let error = error.unwrap_err().to_string();
        assert!(error.contains("preload.bin.part"), "{error}");
        assert_eq!(std::fs::read(&file).unwrap(), b"mine");
        assert!(std::fs::read(dir.0.join("sub/preload.bin.part")).unwrap() == panel.flash);
    }

    #[test]
    fn the_request_has_the_documented_form() {
        let packet = packet_flash_read(0x0123_4567, 0x1_0000);
        assert_eq!(packet[..11], [0xec, 0x7d, 0, 0x67, 0x45, 0x23, 0x01, 0, 0, 1, 0]);
    }
}
