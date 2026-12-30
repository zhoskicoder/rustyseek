use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr::null_mut;

use windows_sys::Win32::Storage::FileSystem as fs;
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery, STORAGE_PROPERTY_ID, StorageDeviceProperty, StorageDeviceSeekPenaltyProperty,
};

pub(crate) const SHARE_ALL: u32 = fs::FILE_SHARE_READ | fs::FILE_SHARE_WRITE | fs::FILE_SHARE_DELETE;

/// How a drive is connected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bus {
    Usb,
    Nvme,
    Sata,
    SdCard,
    Virtual,
    Other,
}

/// The hardware behind a volume. Available without administrator rights.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Device {
    pub bus: Option<Bus>,
    /// Whether moving between places on the drive takes time, as on a hard disk.
    pub seeks: Option<bool>,
}

impl Device {
    pub(crate) fn query(volume: &str) -> Self {
        // Asking for no access at all is enough for these queries.
        let Ok(device) = OpenOptions::new().access_mode(0).share_mode(SHARE_ALL).open(device_path(volume)) else {
            return Self::default();
        };
        Self {
            bus: property::<1024>(&device, StorageDeviceProperty).and_then(|d| field(&d, 28)).map(|bus| match bus as i32 {
                fs::BusTypeUsb => Bus::Usb,
                fs::BusTypeNvme => Bus::Nvme,
                fs::BusTypeSata | fs::BusTypeAta => Bus::Sata,
                fs::BusTypeSd | fs::BusTypeMmc => Bus::SdCard,
                fs::BusTypeVirtual | fs::BusTypeFileBackedVirtual | fs::BusTypeSpaces => Bus::Virtual,
                _ => Bus::Other,
            }),
            seeks: property::<12>(&device, StorageDeviceSeekPenaltyProperty).map(|d| d[8] != 0),
        }
    }
}

/// Opens a volume for reading its raw contents. Needs administrator rights. Reads bypass the
/// file cache, so offset, length and buffer address must be multiples of the sector size.
pub fn open_volume(volume: &str) -> io::Result<File> {
    OpenOptions::new().read(true).share_mode(SHARE_ALL).custom_flags(fs::FILE_FLAG_NO_BUFFERING).open(device_path(volume))
}

/// Opens a folder without the right to do anything with it. That is enough to be told when Windows
/// wants its drive back.
pub fn open_folder(path: impl AsRef<Path>) -> io::Result<File> {
    OpenOptions::new().access_mode(fs::FILE_READ_ATTRIBUTES).share_mode(SHARE_ALL).custom_flags(fs::FILE_FLAG_BACKUP_SEMANTICS).open(path)
}

/// Opens a file or folder to read its [permissions](crate::Permissions). A junction is meant itself,
/// not the place it leads to.
pub fn open_for_permissions(path: impl AsRef<Path>) -> io::Result<File> {
    let flags = fs::FILE_FLAG_BACKUP_SEMANTICS | fs::FILE_FLAG_OPEN_REPARSE_POINT;
    OpenOptions::new().access_mode(fs::READ_CONTROL).share_mode(SHARE_ALL).custom_flags(flags).open(path)
}

/// `\\?\Volume{...}\` and `C:\` name the root folder; without the final backslash, and with the
/// device prefix, they name the volume itself.
pub(crate) fn device_path(volume: &str) -> String {
    let name = volume.trim_end_matches('\\');
    if name.starts_with(r"\\") { name.into() } else { format!(r"\\.\{name}") }
}

fn property<const N: usize>(device: &File, id: STORAGE_PROPERTY_ID) -> Option<[u8; N]> {
    // STORAGE_PROPERTY_QUERY: property, query type, and one byte of parameters, padded.
    let mut query = [0; 12];
    query[..4].copy_from_slice(&id.to_le_bytes());
    query[4..8].copy_from_slice(&PropertyStandardQuery.to_le_bytes());
    let mut output = [0; N];
    let written = control(device, IOCTL_STORAGE_QUERY_PROPERTY, &query, &mut output).ok()?;
    (written >= 9).then_some(output)
}

fn field(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}

/// Sends a request to a device driver and returns the number of bytes received.
///
/// Private to this crate because it is only sound for requests whose buffers are plain data; a
/// request that expects addresses inside its input could make the driver write anywhere.
pub(crate) fn control(device: &File, code: u32, input: &[u8], output: &mut [u8]) -> io::Result<usize> {
    let mut written = 0;
    // SAFETY: the handle is open and not overlapped, so the call finishes before returning. Both
    // buffers are valid for the lengths given. The requests sent by this crate exchange plain
    // data. Windows checks the buffers itself and refuses one that is not aligned as it needs.
    let ok = unsafe {
        DeviceIoControl(
            device.as_raw_handle(),
            code,
            input.as_ptr().cast(),
            input.len() as u32,
            output.as_mut_ptr().cast(),
            output.len() as u32,
            &mut written,
            null_mut(),
        )
    };
    super::check(ok)?;
    Ok(written as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_names() {
        assert_eq!(device_path(r"C:\"), r"\\.\C:");
        assert_eq!(device_path(r"\\?\Volume{1}\"), r"\\?\Volume{1}");
    }

    #[test]
    fn the_system_drive_can_be_described_without_admin_rights() {
        let device = Device::query(r"C:\");
        assert!(device.bus.is_some() && device.seeks.is_some(), "{device:?}");
        assert_eq!(Device::query(r"\\?\Volume{00000000-0000-0000-0000-000000000000}\"), Device::default());
    }
}
