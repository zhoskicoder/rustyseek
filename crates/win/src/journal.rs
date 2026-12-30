//! The change journal of an NTFS volume, and the current state of single files.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::ptr::null;

use windows_sys::Wdk::Storage::FileSystem::{FileHardLinkInformation, NtQueryInformationFile};
use windows_sys::Win32::Foundation::{INVALID_HANDLE_VALUE, RtlNtStatusToDosError, STATUS_BUFFER_OVERFLOW, STATUS_SUCCESS};
use windows_sys::Win32::Storage::FileSystem as fs;
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
use windows_sys::Win32::System::Ioctl::{
    FSCTL_GET_NTFS_FILE_RECORD, FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_UNPRIVILEGED_USN_JOURNAL, FSCTL_READ_USN_JOURNAL,
};

use crate::Permissions;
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

/// Opens a file or folder to ask about it, but not to read it. `None` if it is gone. `volume` can be
/// anything open on the same volume, and `reference` is the record number together with its sequence
/// number.
///
/// Opening a folder by its number does not keep anybody from renaming the folders around it, as
/// opening it by its path would.
fn open_by_number(volume: &File, reference: u64, access: u32) -> io::Result<Option<File>> {
    let file = fs::FILE_ID_DESCRIPTOR {
        dwSize: size_of::<fs::FILE_ID_DESCRIPTOR>() as u32,
        Type: fs::FileIdType,
        Anonymous: fs::FILE_ID_DESCRIPTOR_0 { FileId: reference as i64 },
    };
    // A junction is meant itself, not the place it leads to.
    let flags = fs::FILE_FLAG_BACKUP_SEMANTICS | fs::FILE_FLAG_OPEN_REPARSE_POINT;
    // SAFETY: the volume is open, the descriptor is complete and states its size, and the security
    // attributes may be null.
    let handle = unsafe { fs::OpenFileById(volume.as_raw_handle(), &file, access, SHARE_ALL, null(), flags) };
    if handle == INVALID_HANDLE_VALUE {
        let error = io::Error::last_os_error();
        return if matches!(error.raw_os_error(), Some(2 | 87)) { Ok(None) } else { Err(error) };
    }
    // SAFETY: the call succeeded, so this is an open handle that nobody else owns.
    Ok(Some(unsafe { File::from_raw_handle(handle) }))
}

/// When an entry was last added to a folder or removed from it, as a Windows file time. `None` if
/// the folder is gone. See [`open_by_number`] for `volume` and `reference`.
///
/// NTFS keeps that date in memory. It can take very long until it is in the folder's record, which
/// happens when somebody closes the folder.
pub fn folder_date(volume: &File, reference: u64) -> io::Result<Option<u64>> {
    let Some(folder) = open_by_number(volume, reference, fs::FILE_READ_ATTRIBUTES)? else { return Ok(None) };
    folder.metadata().map(|data| Some(data.last_write_time()))
}

/// The permissions of a folder. `None` if it is gone. See [`open_by_number`] for `volume` and
/// `reference`.
pub fn folder_permissions(volume: &File, reference: u64) -> io::Result<Option<Permissions>> {
    open_by_number(volume, reference, fs::READ_CONTROL)?.map(|folder| Permissions::of(&folder)).transpose()
}

/// The size of a file, and the folder and name of each of its hard links.
#[derive(Debug, PartialEq, Eq)]
pub struct Links {
    pub size: u64,
    /// The number of the folder together with its sequence number, and the name in UTF-16. Short 8.3
    /// names are not among them.
    pub names: Vec<(u64, Vec<u16>)>,
}

/// Asks NTFS for the size and the names of a file as they are now. `None` if the file is gone. See
/// [`open_by_number`] for `volume` and `reference`.
pub fn links(volume: &File, reference: u64) -> io::Result<Option<Links>> {
    /// A file can have 1,024 names, and each needs 530 bytes at most.
    const MOST: usize = 1 << 20;
    let Some(file) = open_by_number(volume, reference, fs::FILE_READ_ATTRIBUTES)? else { return Ok(None) };
    let mut buffer = vec![0_u64; 512];
    loop {
        let room = size_of_val(&buffer[..]);
        let mut result = IO_STATUS_BLOCK::default();
        // SAFETY: the file is open, `result` and the buffer may be written to, and the size of the
        // buffer is passed. The call has ended when it returns, because the file was not opened for
        // overlapped requests.
        let status = unsafe {
            NtQueryInformationFile(file.as_raw_handle(), &mut result, buffer.as_mut_ptr().cast(), room as u32, FileHardLinkInformation)
        };
        match status {
            STATUS_SUCCESS => break,
            // There can be more names than a moment ago, so it may take several attempts.
            STATUS_BUFFER_OVERFLOW if room < MOST => buffer = vec![0; buffer.len() * 4],
            // SAFETY: any number may be passed.
            _ => return Err(io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) } as i32)),
        }
    }
    let names = parse_links(bytemuck::cast_slice(&buffer)).ok_or(io::ErrorKind::InvalidData)?;
    Ok(Some(Links { size: file.metadata()?.file_size(), names }))
}

/// Reads FILE_LINKS_INFORMATION: the bytes needed for all, the number of entries, and the entries.
/// Each has the distance to the next one, the folder, the length of the name, and the name.
fn parse_links(bytes: &[u8]) -> Option<Vec<(u64, Vec<u16>)>> {
    const FIRST: usize = 8;
    let number = |at: usize| Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    let mut names = Vec::new();
    let mut at = FIRST;
    for left in (0..number(4)?).rev() {
        let folder = u64::from_le_bytes(bytes.get(at + 8..at + 16)?.try_into().ok()?);
        let length = number(at + 16)? as usize * 2;
        let name = bytes.get(at + 20..)?.get(..length)?;
        names.push((folder, name.as_chunks().0.iter().map(|unit| u16::from_le_bytes(*unit)).collect()));
        let next = number(at)? as usize;
        if left > 0 && next == 0 {
            return None;
        }
        at = at.checked_add(next)?;
    }
    Some(names)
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
    fn all_names_of_a_file() {
        let root = crate::open_folder(r"C:\").unwrap();
        let folder = std::env::temp_dir().join(format!("rustyseek-links-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let [one, other] = ["one", "другая"].map(|name| folder.join(name));
        [&one, &other].iter().for_each(|folder| std::fs::create_dir_all(folder).unwrap());
        // Long enough to get a short name, too.
        let first = one.join("the name it had at first.txt");
        std::fs::write(&first, vec![b'1'; 5_000]).unwrap();
        let (file, [one_number, other_number]) = (reference(&first), [&one, &other].map(|folder| reference(folder)));
        let name = |folder: u64, name: &str| (folder, name.encode_utf16().collect::<Vec<u16>>());
        let mut expected = vec![name(one_number, "the name it had at first.txt")];
        assert_eq!(links(&root, file).unwrap(), Some(Links { size: 5_000, names: expected.clone() }));
        // Nobody closes the file in between, so the size is not in the folder yet.
        let mut open = OpenOptions::new().append(true).open(&first).unwrap();
        std::io::Write::write_all(&mut open, b"more").unwrap();
        for number in 0..1_000 {
            let new = format!("ещё одно имя {number}");
            std::fs::hard_link(&first, other.join(&new)).unwrap();
            expected.push(name(other_number, &new));
        }
        let mut found = links(&root, file).unwrap().unwrap();
        found.names.sort();
        expected.sort();
        assert!(found.size == 5_004 && found.names == expected, "{} bytes, {} names", found.size, found.names.len());
        drop(open);

        // This keeps nobody from renaming the folders around it, nor from removing the file.
        let held = open_by_number(&root, file, fs::FILE_READ_ATTRIBUTES).unwrap().unwrap();
        std::fs::rename(&one, folder.join("renamed")).unwrap();
        std::fs::remove_dir_all(&folder).unwrap();
        drop(held);
        assert_eq!(links(&root, file).unwrap(), None);
    }

    #[test]
    fn what_windows_says_about_names_is_checked() {
        let entry = |next: u32, folder: u64, length: u32, name: &[u16]| {
            let name = name.iter().flat_map(|unit| unit.to_le_bytes());
            [&next.to_le_bytes()[..], &[0; 4], &folder.to_le_bytes(), &length.to_le_bytes()]
                .concat()
                .into_iter()
                .chain(name)
                .collect::<Vec<u8>>()
        };
        let list = |count: u32, entries: &[Vec<u8>]| [&0_u32.to_le_bytes()[..], &count.to_le_bytes(), &entries.concat()].concat();
        let two = [entry(24, 5, 2, &[65, 66]), entry(0, 6, 1, &[67])];
        assert_eq!(parse_links(&list(2, &two)), Some(vec![(5, vec![65, 66]), (6, vec![67])]));
        assert_eq!(parse_links(&list(0, &[])), Some(vec![]));
        // More entries or longer names than there are.
        assert_eq!(parse_links(&list(3, &two)), None);
        assert_eq!(parse_links(&list(1, &[entry(0, 5, 3, &[65, 66])])), None);
        assert_eq!(parse_links(&list(1, &[entry(0, 5, u32::MAX, &[65, 66])])), None);
        assert_eq!(parse_links(&list(2, &[entry(u32::MAX, 5, 1, &[65])])), None);
        assert_eq!(parse_links(&[0; 7]), None);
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
