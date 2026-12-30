use std::io;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_NO_MORE_FILES, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    FindFirstVolumeW, FindNextVolumeW, FindVolumeClose, GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
    GetVolumeNameForVolumeMountPointW, GetVolumePathNamesForVolumeNameW, QueryDosDeviceW,
};
use windows_sys::Win32::System::Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SetThreadErrorMode};

use crate::device::Device;
use crate::{check, from_wide, wide};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Fixed,
    Removable,
    Network,
    Optical,
    RamDisk,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Volume {
    /// `\\?\Volume{...}\`, which stays the same when the drive letter changes. Network drives and
    /// volumes unknown to the mount manager have only their root path, such as `Z:\`.
    pub id: String,
    /// Drive letters and folders where the volume appears, drive letters first. Can be empty.
    pub mounts: Vec<String>,
    pub kind: Kind,
    pub device: Device,
    /// The reason if the volume cannot be used: no medium, locked, or not formatted.
    pub details: Result<Details, String>,
}

impl Volume {
    /// The drive letter, or whatever else its paths begin with.
    pub fn mount(&self) -> &str {
        self.mounts.first().map_or("", |mount| mount)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Details {
    pub label: String,
    /// `NTFS`, `FAT32`, `exFAT`, `ReFS`, ...
    pub file_system: String,
    /// Given when the medium was formatted.
    pub serial: u32,
    pub size: u64,
    pub free: u64,
}

/// What Windows knows about a volume without touching the drive, so that finding this out cannot
/// wake it up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    /// See [`Volume::id`].
    pub id: String,
    /// See [`Volume::mounts`].
    pub mounts: Vec<String>,
    pub kind: Kind,
}

/// Lists every volume Windows knows about, including those without a drive letter, and network
/// drives. Drive letters made with `subst` are left out; their files belong to another volume.
pub fn places() -> io::Result<Vec<Place>> {
    let place = |id: String, mounts| Place { kind: kind(&id), id, mounts };
    let mut all: Vec<Place> = volume_ids()?
        .into_iter()
        .map(|id| {
            let mounts = mount_points(&id).unwrap_or_default();
            place(id, mounts)
        })
        .collect();
    // SAFETY: takes no arguments.
    let letters = unsafe { GetLogicalDrives() };
    for letter in (0..26u8).filter(|n| letters & 1 << n != 0).map(|n| (b'A' + n) as char) {
        let root = format!("{letter}:\\");
        let known = all.iter().flat_map(|place| &place.mounts).any(|m| m.eq_ignore_ascii_case(&root));
        if !known && !is_substitute(letter) {
            let kind = kind(&root);
            // A server might have to answer that.
            let id = if kind == Kind::Network { None } else { volume_at(&root) };
            add_letter(&mut all, Place { id: id.unwrap_or(root.clone()), mounts: vec![root], kind });
        }
    }
    all.sort_by_key(|place| (place.mounts.is_empty(), place.mounts.first().cloned()));
    Ok(all)
}

/// A volume can have been given its letter after it was listed, or have appeared after that.
fn add_letter(all: &mut Vec<Place>, new: Place) {
    match all.iter_mut().find(|place| place.id == new.id) {
        Some(place) => place.mounts.splice(..0, new.mounts).for_each(drop),
        None => all.push(new),
    }
}

/// The `\\?\Volume{...}\` that a drive letter belongs to, if the mount manager knows it.
fn volume_at(root: &str) -> Option<String> {
    let (root, mut id) = (wide(root), [0; 64]);
    // SAFETY: the path is null-terminated and the buffer is writable for the length given.
    let ok = unsafe { GetVolumeNameForVolumeMountPointW(root.as_ptr(), id.as_mut_ptr(), id.len() as u32) };
    (ok != 0).then(|| from_wide(&id))
}

/// As [`places`], with everything there is to know about each volume.
pub fn volumes() -> io::Result<Vec<Volume>> {
    Ok(places()?.into_iter().map(Place::examine).collect())
}

impl Place {
    /// Asks the file system, which can take a minute if it is on a server that cannot be reached.
    pub fn details(&self) -> Result<Details, String> {
        let _quiet = QuietErrors::new();
        details(&wide(&self.id)).map_err(|error| crate::explain(&error))
    }

    /// As [`details`](Self::details), and asks the device as well.
    pub fn examine(self) -> Volume {
        let _quiet = QuietErrors::new();
        let device = if self.kind == Kind::Network { Device::default() } else { Device::query(&self.id) };
        let details = self.details();
        Volume { id: self.id, mounts: self.mounts, kind: self.kind, device, details }
    }
}

fn volume_ids() -> io::Result<Vec<String>> {
    struct Search(HANDLE);
    impl Drop for Search {
        fn drop(&mut self) {
            // SAFETY: the handle comes from FindFirstVolumeW and is closed only here.
            unsafe { FindVolumeClose(self.0) };
        }
    }

    // `\\?\Volume{...}\` with its terminator takes 50 characters.
    let mut name = [0; 64];
    // SAFETY: the buffer is writable for the length given.
    let handle = unsafe { FindFirstVolumeW(name.as_mut_ptr(), name.len() as u32) };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let search = Search(handle);
    let mut ids = Vec::new();
    loop {
        ids.push(from_wide(&name));
        // SAFETY: the search is open and the buffer is writable for the length given.
        if unsafe { FindNextVolumeW(search.0, name.as_mut_ptr(), name.len() as u32) } == 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) { Ok(ids) } else { Err(error) };
        }
    }
}

fn mount_points(id: &str) -> io::Result<Vec<String>> {
    let id = wide(id);
    let mut buffer = vec![0u16; 512];
    loop {
        let mut needed = 0;
        // SAFETY: `id` is null-terminated and the buffer is writable for the length given.
        let ok = unsafe { GetVolumePathNamesForVolumeNameW(id.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32, &mut needed) };
        match check(ok) {
            Ok(()) => break,
            Err(error) if error.raw_os_error() == Some(ERROR_MORE_DATA as i32) && needed as usize > buffer.len() => {
                buffer.resize(needed as usize, 0);
            }
            Err(error) => return Err(error),
        }
    }
    // Several null-terminated strings, ended by an empty one.
    let mut mounts: Vec<String> = buffer.split(|u| *u == 0).take_while(|m| !m.is_empty()).map(from_wide).collect();
    mounts.sort_by_key(|m| m.len());
    Ok(mounts)
}

fn kind(id: &str) -> Kind {
    let root = wide(id);
    // SAFETY: the path is null-terminated.
    match unsafe { GetDriveTypeW(root.as_ptr()) } {
        2 => Kind::Removable,
        3 => Kind::Fixed,
        4 => Kind::Network,
        5 => Kind::Optical,
        6 => Kind::RamDisk,
        _ => Kind::Unknown,
    }
}

fn details(root: &[u16]) -> io::Result<Details> {
    let mut label = [0; 261];
    let mut file_system = [0; 261];
    let mut serial = 0;
    // SAFETY: the path is null-terminated, both buffers are writable for the lengths given, and
    // the results that are not wanted may be null.
    check(unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            label.as_mut_ptr(),
            label.len() as u32,
            &mut serial,
            null_mut(),
            null_mut(),
            file_system.as_mut_ptr(),
            file_system.len() as u32,
        )
    })?;
    let (mut size, mut free) = (0, 0);
    // SAFETY: the path is null-terminated and both results are writable; the first may be null.
    check(unsafe { GetDiskFreeSpaceExW(root.as_ptr(), null_mut(), &mut size, &mut free) })?;
    Ok(Details { label: from_wide(&label), file_system: from_wide(&file_system), serial, size, free })
}

/// Whether a drive letter is an alias for a folder, made with `subst`.
fn is_substitute(letter: char) -> bool {
    let name = wide(&format!("{letter}:"));
    let mut target = [0; 512];
    // SAFETY: the name is null-terminated and the buffer is writable for the length given.
    let length = unsafe { QueryDosDeviceW(name.as_ptr(), target.as_mut_ptr(), target.len() as u32) };
    length != 0 && from_wide(&target).starts_with(r"\??\")
}

/// Stops Windows from showing "there is no disk in the drive" while an empty card reader is
/// examined.
struct QuietErrors(u32);

impl QuietErrors {
    fn new() -> Self {
        let mut previous = 0;
        // SAFETY: the result is writable. The setting affects this thread only.
        unsafe { SetThreadErrorMode(SEM_FAILCRITICALERRORS, &mut previous) };
        Self(previous)
    }
}

impl Drop for QuietErrors {
    fn drop(&mut self) {
        // SAFETY: restores the mode returned by the call in `new`; the previous mode may be null.
        unsafe { SetThreadErrorMode(self.0, null_mut()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Otherwise it would be another drive for a moment, with an index of its own.
    #[test]
    fn a_letter_that_appears_during_the_list_belongs_to_its_volume() {
        let c = places().unwrap().into_iter().find(|place| place.mounts.iter().any(|mount| mount == r"C:\")).unwrap();
        assert_eq!(volume_at(r"C:\"), Some(c.id.clone()));
        assert_eq!(volume_at(r"C:\no such folder\"), None);
        let drive = |mounts: &[&str]| Place { mounts: mounts.iter().map(|mount| mount.to_string()).collect(), ..c.clone() };
        let mut all = vec![drive(&[r"D:\folder\"])];
        add_letter(&mut all, drive(&[r"E:\"]));
        assert_eq!(all, [drive(&[r"E:\", r"D:\folder\"])]);
        add_letter(&mut all, Place { id: r"Z:\".into(), ..drive(&[r"Z:\"]) });
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn the_system_drive_is_found() {
        let all = volumes().unwrap();
        let c = all.iter().find(|v| v.mounts.iter().any(|m| m == "C:\\")).expect("Windows runs from C: on test machines");
        assert_eq!(c.kind, Kind::Fixed);
        assert!(c.id.starts_with(r"\\?\Volume{"), "{}", c.id);
        let details = c.details.as_ref().unwrap();
        assert_eq!(details.file_system, "NTFS");
        assert!(details.size > details.free && details.free > 0);
    }
}
