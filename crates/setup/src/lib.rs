//! Installs RustySeek and removes it again without leaving anything behind.
//!
//! | What | Where |
//! |---|---|
//! | the programs | `C:\Program Files\RustySeek` |
//! | the index, made by the service | `C:\ProgramData\RustySeek` |
//! | a shortcut | the start menu of all users |
//! | the start of the window | `HKLM\Software\Microsoft\Windows\CurrentVersion\Run` |
//! | the entry in the list of installed apps | `HKLM\Software\Microsoft\Windows\CurrentVersion\Uninstall\RustySeek` |
//! | the service | `RustySeek` |
//!
//! What a user has chosen and opened is in their own folder, and only their own window removes it. A program
//! with administrator rights should not delete anything in a place that others can redirect.
#![forbid(unsafe_code)]

mod steps;
mod system;

pub use steps::{Left, Places, install, installed_version, remove};
pub use system::{System, Windows};

/// The service, as it is known to Windows.
pub const SERVICE: &str = "RustySeek";
/// The class of the window, by which its running copy is found.
pub const WINDOW: &str = "RustySeekWindow";
pub const APP: &str = "rustyseek.exe";
pub const SERVICE_PROGRAM: &str = "rustyseek-service.exe";
pub const SETUP: &str = "rustyseek-setup.exe";
/// Those of RustySeek and of the libraries in it.
pub const LICENSES: &str = "LICENSES.txt";
