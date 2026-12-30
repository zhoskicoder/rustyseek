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
mod identity;
mod install;
mod journal;
mod pipe;
mod process;
mod registry;
mod security;
mod service;
mod volumes;

use std::io;

pub use clock::WindowsZone;
pub use device::{Bus, Device, open_folder, open_for_permissions, open_volume};
pub use drives::{DriveWatch, ReleaseWatch};
pub use events::{Event, wait};
pub use folders::{Action, FolderWatch, Found, News, find, is_same_folder};
pub use identity::{Permissions, Token, signed_in_users, use_privileges};
pub use install::{
    Known, Process, correct_environment, delete_at_restart, known_folder, only_system_libraries, running_copies, start_as_user,
};
pub use journal::{Journal, JournalInfo, Links, folder_date, folder_permissions, journal_info, links, read_file_record};
pub use pipe::{Connection, PipeServer, connect};
pub use process::{Hurry, Memory, before_exit, cpu_time, is_elevated, memory};
pub use registry::{Hive, Key, remove_key};
pub use security::{check_private_dir, create_private_dir};
pub use service::{
    ServiceSpec, Signals, ask_service_to_start, disable_service, install_service, is_service_running, remove_service, run_service,
    start_service, stop_service,
};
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

/// Whether an error says that the drive is not there, at least at the moment. Then nothing on it can
/// be read, unlike with a damaged place on a disk.
pub fn is_away(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(2 | 3 | 5 | 6 | 15 | 20 | 21 | 34 | 55 | 433 | 1006 | 1110 | 1112 | 1165 | 1167 | 1617))
}

/// A short English description of an error, whatever the display language of Windows.
///
/// ```
/// use std::io::Error;
/// use rustyseek_win::{explain, is_away};
///
/// let [removed, damaged] = [433, 23].map(Error::from_raw_os_error);
/// assert_eq!((explain(&removed).as_str(), is_away(&removed)), ("the drive has been removed", true));
/// assert_eq!((explain(&damaged).as_str(), is_away(&damaged)), ("unreadable sector (CRC error)", false));
/// ```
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
        Some(55 | 433 | 1167 | 1617) => "the drive has been removed",
        Some(1005) => "no recognised file system",
        Some(1006) => "the drive has been removed or formatted",
        Some(1110) => "the medium has been changed",
        Some(1112) => "there is no medium in the drive",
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
