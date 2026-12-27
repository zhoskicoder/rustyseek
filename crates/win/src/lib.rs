//! Safe wrappers around the Windows calls RustySeek needs.
//!
//! This is the only crate in the project that contains `unsafe` code. Every block makes one call
//! and says why that call is sound; `cargo clippy` fails if an explanation is missing. Nothing
//! here writes to a disk except [`create_private_dir`], which creates RustySeek's own data folder.

mod clock;
mod device;
mod drives;
mod events;
mod folders;
mod journal;
mod process;
mod security;
mod volumes;

use std::io;

pub use clock::WindowsZone;
pub use device::{Bus, Device, open_folder, open_volume};
pub use drives::{DriveWatch, ReleaseWatch};
pub use events::{Event, wait};
pub use folders::{Action, FolderWatch, Found, News, find};
pub use journal::{Journal, JournalInfo, folder_date, journal_info, read_file_record};
pub use process::{Memory, before_exit, cpu_time, is_elevated, memory};
pub use security::create_private_dir;
pub use volumes::{Details, Kind, Place, Volume, places, volumes};

/// Null-terminated UTF-16, as Windows expects it.
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// Text up to the first null, or all of it.
fn from_wide(units: &[u16]) -> String {
    let end = units.iter().position(|u| *u == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

/// Turns the result of a call that reports failure as zero into a `Result`.
fn check(result: i32) -> io::Result<()> {
    if result == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// A short English description of an error, whatever the display language of Windows.
pub fn explain(error: &io::Error) -> String {
    let code = error.raw_os_error();
    let known = match code {
        Some(2 | 3) => "not found",
        Some(5) => "access denied",
        Some(19) => "write protected",
        Some(21) => "the drive is not ready",
        Some(23) => "unreadable sector (CRC error)",
        Some(32) => "in use by another program",
        Some(50) => "Windows refuses direct reads of this drive here (error 50)",
        Some(53 | 64 | 67 | 1231) => "the network location cannot be reached",
        Some(1005) => "no recognised file system",
        Some(1117) => "the drive reported an I/O error",
        Some(1178 | 1179) => "it no longer keeps a change journal",
        Some(1181) => "older changes have been overwritten",
        Some(1392) => "damaged folder",
        Some(1920) => "cannot be accessed by Windows",
        Some(-2_144_272_384) => "locked by BitLocker",
        Some(code) => return format!("Windows error {code}"),
        None => return error.to_string(),
    };
    known.into()
}
