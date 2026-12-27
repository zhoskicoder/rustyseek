//! The change journal of an NTFS volume, and the current state of single files.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::ptr::null;

use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Storage::FileSystem as fs;
use windows_sys::Win32::System::Ioctl::{
    FSCTL_GET_NTFS_FILE_RECORD, FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_UNPRIVILEGED_USN_JOURNAL, FSCTL_READ_USN_JOURNAL,
};

use crate::device::{SHARE_ALL, control, device_path};

/// What a volume's change journal currently holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JournalInfo {
    /// Changes when the journal is deleted and created again.
    pub id: u64,
    /// Older entries have been overwritten.
    pub first_usn: i64,
    /// Where the next entry will be.
    pub next_usn: i64,
    /// Roughly how many bytes of entries are kept.
    pub max_size: u64,
}

/// Reads the change journal of a volume.
///
/// Windows also offers to wait until there is a new entry. RustySeek does not use that, because it
/// is not dependable. A [`FolderWatch`](crate::FolderWatch) on the root folder can tell when to
/// read instead.
pub struct Journal {
    volume: File,
    /// The control code for reading, which depends on the rights of the user.
    code: u32,
    /// The kinds of changes to return.
    reasons: u32,
}

impl Journal {
    /// With administrator rights, or for whatever else may read the volume, the entries are
    /// complete. For everybody else Windows leaves out the names but still says which files
    /// changed.
    pub fn open(volume: &str, reasons: u32) -> io::Result<Self> {
        let open = |access: u32| OpenOptions::new().access_mode(access).share_mode(SHARE_ALL).open(device_path(volume));
        let (volume, code) = match open(fs::FILE_GENERIC_READ) {
            Ok(volume) => (volume, FSCTL_READ_USN_JOURNAL),
            Err(_) => (open(fs::FILE_TRAVERSE | fs::SYNCHRONIZE)?, FSCTL_READ_UNPRIVILEGED_USN_JOURNAL),
        };
        info(&volume)?;
        Ok(Self { volume, code, reasons })
    }

    /// Fails if the volume keeps no journal.
    pub fn info(&self) -> io::Result<JournalInfo> {
        info(&self.volume)
    }

    /// Reads entries from position `start` until the buffer is full or there are no more. Returns
    /// the position after them and the number of bytes used; the first 8 are not part of the
    /// entries. `start` must be the beginning of an entry, a page, or the end.
    pub fn read(&self, id: u64, start: i64, buffer: &mut [u64]) -> io::Result<(i64, usize)> {
        // READ_USN_JOURNAL_DATA_V0: start, reasons, whether to return only final entries, timeout,
        // bytes to wait for, and the journal's identity.
        let request = [start as u64, self.reasons.into(), 0, 0, id].map(u64::to_le_bytes);
        let length = control(&self.volume, self.code, request.as_flattened(), bytemuck::cast_slice_mut(buffer))?;
        if length < 8 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok((i64::from_le(buffer[0] as i64), length))
    }
}

fn info(volume: &File) -> io::Result<JournalInfo> {
    let mut data = [0; 56];
    if control(volume, FSCTL_QUERY_USN_JOURNAL, &[], &mut data)? < data.len() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let number = |at: usize| u64::from_le_bytes(std::array::from_fn(|i| data[at + i]));
    Ok(JournalInfo { id: number(0), first_usn: number(8) as i64, next_usn: number(16) as i64, max_size: number(40) })
}

/// The state of the change journal of an open volume. Fails if it keeps none.
pub fn journal_info(volume: &File) -> io::Result<JournalInfo> {
    info(volume)
}

/// Asks NTFS for a file record as it is now, which can be newer than what is on the disk.
/// `volume` comes from [`crate::open_volume`]. Returns the record's place in the buffer, or `None`
/// if the number is not in use.
pub fn read_file_record(volume: &File, number: u32, buffer: &mut [u8]) -> io::Result<Option<std::ops::Range<usize>>> {
    /// NTFS_FILE_RECORD_OUTPUT_BUFFER: number, length, and then the record itself.
    const HEADER: usize = 12;
    let length = control(volume, FSCTL_GET_NTFS_FILE_RECORD, &u64::from(number).to_le_bytes(), buffer)?;
    let field = |at: usize| u32::from_le_bytes(std::array::from_fn(|i| buffer[at + i]));
    if length < HEADER {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let end = HEADER + field(8) as usize;
    if end > buffer.len() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    // For an unused number Windows returns the nearest used one below it.
    Ok((field(0) == number).then_some(HEADER..end))
}

/// When an entry was last added to a folder or removed from it, as a Windows file time. `None` if
/// the folder is gone. `volume` can be anything open on the same volume, and `reference` is the
/// folder's record number together with its sequence number.
///
/// NTFS keeps that date in memory. It can take very long until it is in the folder's record, which
/// happens when somebody closes the folder. Opening a folder by its number does not keep anybody
/// from renaming the folders around it, as opening it by its path would.
pub fn folder_date(volume: &File, reference: u64) -> io::Result<Option<u64>> {
    let folder = fs::FILE_ID_DESCRIPTOR {
        dwSize: size_of::<fs::FILE_ID_DESCRIPTOR>() as u32,
        Type: fs::FileIdType,
        Anonymous: fs::FILE_ID_DESCRIPTOR_0 { FileId: reference as i64 },
    };
    // A junction is meant itself, not the place it leads to.
    let flags = fs::FILE_FLAG_BACKUP_SEMANTICS | fs::FILE_FLAG_OPEN_REPARSE_POINT;
    // SAFETY: the volume is open, the descriptor is complete and states its size, and the security
    // attributes may be null.
    let handle = unsafe { fs::OpenFileById(volume.as_raw_handle(), &folder, fs::FILE_READ_ATTRIBUTES, SHARE_ALL, null(), flags) };
    if handle == INVALID_HANDLE_VALUE {
        let error = io::Error::last_os_error();
        return if matches!(error.raw_os_error(), Some(2 | 87)) { Ok(None) } else { Err(error) };
    }
    // SAFETY: the call succeeded, so this is an open handle that nobody else owns.
    let folder = unsafe { File::from_raw_handle(handle) };
    folder.metadata().map(|data| Some(data.last_write_time()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::{Duration, Instant};

    const EVERYTHING: u32 = u32::MAX;

    /// The file's record number and sequence, from Windows' own tool.
    fn reference(path: &std::path::Path) -> u64 {
        let output = Command::new("fsutil").args(["file", "queryfileid"]).arg(path).output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        let digits = text.split("0x").nth(1).unwrap_or_else(|| panic!("no number in {text}")).trim();
        u128::from_str_radix(digits, 16).unwrap() as u64
    }

    #[test]
    fn a_new_file_appears_in_the_journal_of_the_system_drive() {
        let journal = Journal::open(r"C:\", EVERYTHING).unwrap();
        let before = journal.info().unwrap();
        assert!(before.first_usn < before.next_usn && before.max_size > 0);
        let path = std::env::temp_dir().join(format!("rustyseek-journal-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, b"1").unwrap();
        let reference = reference(&path);
        std::fs::remove_file(&path).unwrap();

        // Until the deletion shows up, along with whatever else is going on.
        let mut buffer = vec![0u64; 1 << 13];
        let (mut at, mut seen) = (before.next_usn, Vec::new());
        let started = Instant::now();
        while !seen.last().is_some_and(|reason| reason & 0x200 != 0) {
            assert!(started.elapsed() < Duration::from_secs(10), "{seen:x?}");
            let (next, length) = journal.read(before.id, at, &mut buffer).unwrap();
            assert!(next >= at);
            at = next;
            let bytes: &[u8] = &bytemuck::cast_slice(&buffer)[8..length];
            let mut line = 0;
            while line < bytes.len() {
                let field = |at: usize| u32::from_le_bytes(std::array::from_fn(|i| bytes[line + at + i]));
                if u64::from(field(12)) << 32 | u64::from(field(8)) == reference {
                    seen.push(field(40));
                }
                line += field(0) as usize;
            }
        }
        // Created first, closed with some contents later.
        assert_eq!(seen[0], 0x100, "{seen:x?}");
        assert!(seen.iter().any(|reason| reason & 0x8000_0102 == 0x8000_0102), "{seen:x?}");
    }

    #[test]
    fn the_date_of_a_folder_is_that_of_the_last_change_inside() {
        let root = crate::open_folder(r"C:\").unwrap();
        let folder = std::env::temp_dir().join(format!("rustyseek-date-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir(&folder).unwrap();
        let reference = reference(&folder);
        let first = folder_date(&root, reference).unwrap().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        std::fs::write(folder.join("new"), b"1").unwrap();
        let created = std::fs::metadata(folder.join("new")).unwrap().creation_time();
        let second = folder_date(&root, reference).unwrap().unwrap();
        assert!(first < created && second >= created, "{first} {created} {second}");
        std::fs::remove_dir_all(&folder).unwrap();
        assert_eq!(folder_date(&root, reference).unwrap(), None);
    }

    #[test]
    fn a_position_that_is_no_longer_there_is_an_error() {
        let journal = Journal::open(r"C:\", EVERYTHING).unwrap();
        let info = journal.info().unwrap();
        let mut buffer = vec![0u64; 1 << 10];
        assert_eq!(journal.read(info.id, 8, &mut buffer).unwrap_err().raw_os_error(), Some(1181));
        assert_eq!(journal.read(info.id + 1, info.next_usn, &mut buffer).unwrap_err().raw_os_error(), Some(87));
        // The beginning of any page will do.
        let page = (info.next_usn - 100_000) & !4095;
        assert!(journal.read(info.id, page, &mut buffer).unwrap().1 > 8);
    }
}
