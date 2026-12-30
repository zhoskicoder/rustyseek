//! What Windows says about single entries of a folder, and the news from watching one.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, INVALID_HANDLE_VALUE, STATUS_PENDING};
use windows_sys::Win32::Storage::FileSystem::{self as fs, FILE_ATTRIBUTE_REPARSE_POINT, FindClose, FindFirstFileW, WIN32_FIND_DATAW};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

use crate::device::{SHARE_ALL, open_folder};
use crate::events::Event;

/// One entry of a folder, as a listing of the folder would show it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// The name as it is spelled on the disk, in UTF-16.
    pub name: Vec<u16>,
    pub attributes: u32,
    pub size: u64,
    /// Windows file time.
    pub modified: u64,
    /// A symbolic link or a junction, which only leads to another place.
    pub is_link: bool,
}

/// Looks up a path without opening the file itself. `None` if there is no such file.
pub fn find(path: &Path) -> io::Result<Option<Found>> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // Placeholders would match other files.
    let last = wide.iter().rposition(|unit| *unit == b'\\' as u16).map_or(0, |at| at + 1);
    if String::from_utf16_lossy(&wide[last..]).contains(['*', '?']) || wide[..wide.len() - 1].contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut data = WIN32_FIND_DATAW::default();
    // SAFETY: the path is null-terminated and the result is writable.
    let search = unsafe { FindFirstFileW(wide.as_ptr(), &mut data) };
    if search == INVALID_HANDLE_VALUE {
        let error = io::Error::last_os_error();
        return if matches!(error.raw_os_error(), Some(2 | 3)) { Ok(None) } else { Err(error) };
    }
    // SAFETY: the search was opened above and is not used again.
    unsafe { FindClose(search) };
    let end = data.cFileName.iter().position(|unit| *unit == 0).unwrap_or(data.cFileName.len());
    let both = |high: u32, low: u32| u64::from(high) << 32 | u64::from(low);
    // This bit of the tag says that something else is meant. There is only a tag with that attribute.
    let is_link = data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 && data.dwReserved0 & 0x2000_0000 != 0;
    Ok(Some(Found {
        name: data.cFileName[..end].to_vec(),
        attributes: data.dwFileAttributes,
        size: both(data.nFileSizeHigh, data.nFileSizeLow),
        modified: both(data.ftLastWriteTime.dwHighDateTime, data.ftLastWriteTime.dwLowDateTime),
        is_link,
    }))
}

/// Whether two paths lead to the same folder. If Windows cannot tell, they do not.
pub fn is_same_folder(one: &Path, other: &Path) -> bool {
    let number = |path: &Path| {
        let folder = open_folder(path).ok()?;
        let mut data = fs::BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the folder stays open during the call and the result is writable.
        let is_known = unsafe { fs::GetFileInformationByHandle(folder.as_raw_handle(), &mut data) } != 0;
        let number = (data.dwVolumeSerialNumber, data.nFileIndexHigh, data.nFileIndexLow);
        (is_known && (number.1, number.2) != (0, 0)).then_some(number)
    };
    number(one).is_some_and(|one| number(other) == Some(one))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Added,
    Removed,
    Modified,
    /// Always followed by [`Action::RenamedTo`].
    RenamedFrom,
    RenamedTo,
}

/// Something that happened inside a watched folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct News {
    pub action: Action,
    /// Relative to the watched folder, in UTF-16. Parts of it can be spelled with other capitals
    /// than on the disk, or be short 8.3 names.
    pub path: Vec<u16>,
}

/// Takes apart what Windows reports.
fn parse(mut bytes: &[u8]) -> Vec<News> {
    let field = |bytes: &[u8], at: usize| Some(u32::from_le_bytes(*bytes.get(at..)?.first_chunk()?));
    let mut all = Vec::new();
    // FILE_NOTIFY_INFORMATION: distance to the next one, action, length of the name, name.
    while let (Some(next), Some(action), Some(length)) = (field(bytes, 0), field(bytes, 4), field(bytes, 8)) {
        let action = match action {
            1 => Some(Action::Added),
            2 => Some(Action::Removed),
            3 => Some(Action::Modified),
            4 => Some(Action::RenamedFrom),
            5 => Some(Action::RenamedTo),
            _ => None,
        };
        if let (Some(action), Some(name)) = (action, bytes.get(12..12 + length as usize)) {
            let (units, _) = name.as_chunks::<2>();
            all.push(News { action, path: units.iter().map(|unit| u16::from_le_bytes(*unit)).collect() });
        }
        match bytes.get(next as usize..) {
            Some(rest) if next > 0 => bytes = rest,
            _ => break,
        }
    }
    all
}

/// Asks Windows, again and again, what has happened inside a folder at any depth.
pub struct FolderWatch {
    folder: File,
    event: Event,
    /// One element. This and the buffer are vectors so that they stay in place on the heap. Windows
    /// writes to both, so they are neither touched nor freed while a request is pending.
    state: Vec<OVERLAPPED>,
    buffer: Vec<u64>,
    is_pending: bool,
}

impl FolderWatch {
    /// `room` is how many bytes of news Windows keeps while nobody is asking.
    pub fn new(folder: &Path, room: usize) -> io::Result<Self> {
        let folder = OpenOptions::new()
            .access_mode(fs::FILE_LIST_DIRECTORY | fs::SYNCHRONIZE)
            .share_mode(SHARE_ALL)
            .custom_flags(fs::FILE_FLAG_BACKUP_SEMANTICS | fs::FILE_FLAG_OVERLAPPED)
            .open(folder)?;
        Ok(Self { folder, event: Event::new()?, state: vec![OVERLAPPED::default()], buffer: vec![0; room.div_ceil(8)], is_pending: false })
    }

    /// Asks for news. Windows also collects what happens between two such requests, beginning with
    /// the first one.
    pub fn ask(&mut self) -> io::Result<()> {
        const CHANGES: u32 = fs::FILE_NOTIFY_CHANGE_FILE_NAME
            | fs::FILE_NOTIFY_CHANGE_DIR_NAME
            | fs::FILE_NOTIFY_CHANGE_ATTRIBUTES
            | fs::FILE_NOTIFY_CHANGE_SIZE
            | fs::FILE_NOTIFY_CHANGE_LAST_WRITE
            // Somebody may be allowed to look into a folder now.
            | fs::FILE_NOTIFY_CHANGE_SECURITY;
        assert!(!self.is_pending, "the previous request has not finished");
        self.event.reset();
        self.state[0] = OVERLAPPED { hEvent: self.event.as_raw_handle(), ..OVERLAPPED::default() };
        // SAFETY: the folder is open for overlapped use. `state` and `buffer` are on the heap and
        // stay untouched until the request has finished: a second one is refused above, and `drop`
        // cancels and waits. The number of bytes is that of the buffer, which is aligned for this
        // call. The count of bytes returned must be null for overlapped requests.
        let ok = unsafe {
            fs::ReadDirectoryChangesW(
                self.folder.as_raw_handle(),
                self.buffer.as_mut_ptr().cast(),
                (self.buffer.len() * 8) as u32,
                1,
                CHANGES,
                null_mut(),
                self.state.as_mut_ptr(),
                None,
            )
        };
        let error = io::Error::last_os_error();
        self.is_pending = ok != 0 || error.raw_os_error() == Some(ERROR_IO_PENDING as i32);
        if self.is_pending { Ok(()) } else { Err(error) }
    }

    /// Set when there are news.
    pub fn event(&self) -> &Event {
        &self.event
    }

    /// The news asked for. Waits for them if necessary. If there were more than Windows could keep,
    /// all of them are lost and the list is empty.
    pub fn news(&mut self) -> io::Result<Vec<News>> {
        const TOO_MANY: i32 = 1022;
        match self.finish() {
            Ok(length) => Ok(parse(&bytemuck::cast_slice(&self.buffer)[..length])),
            Err(error) if error.raw_os_error() == Some(TOO_MANY) => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    fn finish(&mut self) -> io::Result<usize> {
        if !self.is_pending {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let mut written = 0;
        // SAFETY: `state` belongs to a request on this folder, and the count is writable.
        let ok = unsafe { GetOverlappedResult(self.folder.as_raw_handle(), self.state.as_mut_ptr(), &mut written, 1) };
        let error = io::Error::last_os_error();
        // Only in this state could Windows still write to the buffer.
        self.is_pending = ok == 0 && self.state[0].Internal == STATUS_PENDING as usize;
        if ok == 0 { Err(error) } else { Ok(written as usize) }
    }
}

impl Drop for FolderWatch {
    fn drop(&mut self) {
        if self.is_pending {
            // SAFETY: the folder is open and `state` belongs to a request made on it.
            unsafe { CancelIoEx(self.folder.as_raw_handle(), self.state.as_mut_ptr()) };
            let _ = self.finish();
        }
        if self.is_pending {
            // Waiting failed, which should be impossible. Losing the memory is harmless; letting
            // Windows write to memory in use by something else is not.
            std::mem::forget((std::mem::take(&mut self.state), std::mem::take(&mut self.buffer)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;
    use std::time::{Duration, Instant};

    struct Folder(std::path::PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("rustyseek-win-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_same_folder_by_other_paths() {
        let folder = Folder::new("same");
        let [one, other, link] = ["one", "other", "link"].map(|name| folder.0.join(name));
        fs::create_dir(&one).unwrap();
        fs::create_dir(&other).unwrap();
        assert!(Command::new("cmd").args(["/c", "mklink", "/J"]).args([&link, &one]).output().unwrap().status.success());
        assert!(is_same_folder(&one, &one) && is_same_folder(&one, &link) && is_same_folder(&one, &folder.0.join("ONE")));
        assert!(!is_same_folder(&one, &other) && !is_same_folder(&other, &link) && !is_same_folder(&one, &folder.0));
        let gone = folder.0.join("gone");
        assert!(!is_same_folder(&gone, &gone) && !is_same_folder(&one, &gone));
        fs::remove_dir(&link).unwrap();
    }

    #[test]
    fn looking_up_one_path() {
        let folder = Folder::new("find");
        fs::write(folder.0.join("Отчёт.PDF"), [0; 321]).unwrap();
        let found = find(&folder.0.join("отчёт.pdf")).unwrap().unwrap();
        assert_eq!(String::from_utf16(&found.name).unwrap(), "Отчёт.PDF");
        assert_eq!((found.size, found.attributes & 0x10), (321, 0));
        assert!(found.modified > 133_000_000_000_000_000);
        assert_eq!(find(&folder.0).unwrap().unwrap().attributes & 0x10, 0x10);
        let [link, target] = [folder.0.join("link"), folder.0.clone()];
        assert!(Command::new("cmd").args(["/c", "mklink", "/J"]).args([&link, &target]).output().unwrap().status.success());
        assert_eq!([&link, &target].map(|path| find(path).unwrap().unwrap().is_link), [true, false]);
        assert_eq!(find(&folder.0.join("missing")).unwrap(), None);
        assert_eq!(find(&folder.0.join("missing").join("too")).unwrap(), None);
        assert!(find(&folder.0.join("*")).is_err());
    }

    /// The next news, as text.
    fn take(watch: &mut FolderWatch) -> Vec<(Action, String)> {
        assert_eq!(crate::wait(&[watch.event()], Some(Duration::from_secs(10))).unwrap(), Some(0));
        let news = watch.news().unwrap().into_iter().map(|news| (news.action, String::from_utf16(&news.path).unwrap())).collect();
        watch.ask().unwrap();
        news
    }

    #[test]
    fn news_from_a_real_folder() {
        let folder = Folder::new("news");
        let mut watch = FolderWatch::new(&folder.0, 1 << 16).unwrap();
        watch.ask().unwrap();
        fs::create_dir(folder.0.join("sub")).unwrap();
        fs::write(folder.0.join("sub").join("новый.txt"), b"1").unwrap();
        fs::rename(folder.0.join("sub").join("новый.txt"), folder.0.join("sub").join("b.txt")).unwrap();
        fs::remove_file(folder.0.join("sub").join("b.txt")).unwrap();
        let mut all = Vec::new();
        while !all.iter().any(|(action, _)| *action == Action::Removed) {
            all.extend(take(&mut watch));
        }
        all.retain(|(action, _)| *action != Action::Modified);
        let expected = [
            (Action::Added, "sub"),
            (Action::Added, r"sub\новый.txt"),
            (Action::RenamedFrom, r"sub\новый.txt"),
            (Action::RenamedTo, r"sub\b.txt"),
            (Action::Removed, r"sub\b.txt"),
        ];
        assert_eq!(all, expected.map(|(action, path)| (action, path.to_string())));
    }

    /// Windows delivers the news while the other program is running.
    #[test]
    fn news_of_what_another_program_does() {
        let folder = Folder::new("others");
        let mut watch = FolderWatch::new(&folder.0, 1 << 16).unwrap();
        watch.ask().unwrap();
        for number in 0..10 {
            let name = format!("made by another program {number}");
            assert!(
                Command::new("fsutil").args(["file", "createnew"]).arg(folder.0.join(&name)).arg("5").output().unwrap().status.success()
            );
            let mut all = Vec::new();
            while !all.contains(&(Action::Added, name.clone())) {
                all.extend(take(&mut watch));
            }
        }
    }

    #[test]
    fn a_whole_drive_can_be_watched() {
        let c = crate::places().unwrap().into_iter().find(|place| place.mounts.iter().any(|mount| mount == r"C:\")).unwrap();
        let folder = Folder::new("drive");
        // Too small for a single path, but enough to know that something has happened.
        for room in [1 << 16, 8] {
            let mut watch = FolderWatch::new(Path::new(&c.id), room).unwrap();
            watch.ask().unwrap();
            let name = format!("made in the drive {room}");
            fs::write(folder.0.join(&name), b"1").unwrap();
            let is_here = |(action, path): &(Action, String)| *action == Action::Added && path.ends_with(&name);
            while !take(&mut watch).iter().any(is_here) && room > 8 {}
        }
    }

    #[test]
    fn too_much_news_gives_an_empty_result() {
        let folder = Folder::new("overflow");
        let mut watch = FolderWatch::new(&folder.0, 4096).unwrap();
        watch.ask().unwrap();
        for i in 0..200 {
            fs::write(folder.0.join(format!("a rather long name to fill the buffer {i}")), b"").unwrap();
        }
        // The first result holds the first file; everything after that did not fit.
        assert!(!watch.news().unwrap().is_empty());
        watch.ask().unwrap();
        assert!(watch.news().unwrap().is_empty());
    }

    #[test]
    fn a_watch_can_end_while_it_waits() {
        let folder = Folder::new("unfinished");
        for _ in 0..50 {
            FolderWatch::new(&folder.0, 1 << 16).unwrap().ask().unwrap();
        }
        let started = Instant::now();
        let mut watch = FolderWatch::new(&folder.0, 1 << 16).unwrap();
        // Nobody has asked.
        assert!(watch.news().is_err());
        drop(watch);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn damaged_news_never_panics() {
        for bytes in [&[][..], &[0; 11], &[0xFF; 40], &[12, 0, 0, 0, 1, 0, 0, 0, 200, 0, 0, 0]] {
            assert!(parse(bytes).is_empty());
        }
    }
}
