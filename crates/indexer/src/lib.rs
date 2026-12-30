//! Fills an index from a drive.
//!
//! NTFS volumes are read through the MFT, which needs administrator rights and takes seconds.
//! Everything else, and NTFS without those rights, is read by listing every folder.
#![forbid(unsafe_code)]

mod buffer;
pub mod folders;
pub mod live;
pub mod mft;
pub mod security;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustyseek_core::{Source, VolumeIndex, VolumeMeta};
use rustyseek_ntfs::mft::Mft;
use rustyseek_win::{Event, Volume, explain};

pub use buffer::Unbuffered;

/// Counters that another thread can read while a scan is running.
#[derive(Default)]
pub struct Progress {
    done: AtomicU64,
    total: AtomicU64,
    entries: AtomicU64,
    stop: Vec<Arc<Event>>,
}

impl Progress {
    /// For a scan that gives up as soon as one of these events is set.
    pub fn until(stop: Vec<Arc<Event>>) -> Self {
        Self { stop, ..Self::default() }
    }

    /// Whether the scan has been told to give up. Its result is incomplete then.
    pub fn is_stopped(&self) -> bool {
        self.stop.iter().any(|event| event.is_set())
    }

    /// Files and folders found so far.
    pub fn entries(&self) -> u64 {
        self.entries.load(Relaxed)
    }

    /// How much of the work is done, from 0 to 1. Unknown during a folder scan.
    pub fn fraction(&self) -> Option<f64> {
        let total = self.total.load(Relaxed);
        (total > 0).then(|| self.done.load(Relaxed) as f64 / total as f64)
    }
}

pub struct Outcome {
    pub index: VolumeIndex,
    pub elapsed: Duration,
    /// Why an NTFS volume was not read through its MFT.
    pub fallback: Option<String>,
}

/// Indexes one volume. `folders_only` skips the MFT even where it is available.
pub fn index_volume(volume: &Volume, folders_only: bool, progress: &Progress) -> Result<Outcome, String> {
    let started = Instant::now();
    let mut fallback = None;
    if volume.details.as_ref().is_ok_and(|details| details.file_system == "NTFS") && !folders_only {
        match scan_ntfs(volume, false, progress) {
            Ok(index) => {
                let index = live::journal::complete(&volume.id, index, progress);
                // If the drive has gone away meanwhile, whatever was still to be done has failed.
                read_table_start(volume)?;
                return Ok(Outcome { index, elapsed: started.elapsed(), fallback });
            }
            Err(why) => fallback = Some(why),
        }
    }
    let index = scan_folders(volume, progress)?;
    Ok(Outcome { index, elapsed: started.elapsed(), fallback })
}

fn meta(volume: &Volume) -> Result<VolumeMeta, String> {
    let details = volume.details.as_ref().map_err(Clone::clone)?;
    Ok(VolumeMeta {
        label: details.label.clone(),
        serial: details.serial,
        ..VolumeMeta::new(
            volume.id.clone(),
            volume.mounts.first().ok_or("it has no drive letter")?.clone(),
            details.file_system.clone(),
            Source::Mft,
            unix_now(),
        )
    })
}

fn scan_folders(volume: &Volume, progress: &Progress) -> Result<VolumeIndex, String> {
    let meta = meta(volume)?;
    let mount = meta.mount.clone();
    let threads = if volume.device.seeks == Some(true) { 4 } else { folders::default_threads() };
    let root = rustyseek_win::open_folder(folders::verbatim(&mount)).map_err(|error| explain(&error))?;
    let index = folders::scan(&mount, meta, threads, progress);
    // A drive that has gone away looks like one full of folders that cannot be read. If it has come back
    // meanwhile, only some of them are missing, but what was open before does not work any more.
    root.metadata().map_err(|error| explain(&error))?;
    std::fs::read_dir(folders::verbatim(&mount)).map_err(|error| explain(&error))?;
    Ok(index)
}

/// Makes sure that an NTFS drive is still there.
fn read_table_start(volume: &Volume) -> Result<(), String> {
    let raw = rustyseek_win::open_volume(&volume.id).map(Unbuffered).map_err(|error| explain(&error))?;
    Mft::locate(&raw).map(drop).map_err(|error| describe(&error))
}

fn describe(error: &rustyseek_ntfs::Error) -> String {
    match error {
        rustyseek_ntfs::Error::Io(error) => explain(error),
        other => other.to_string(),
    }
}

/// `is_followed` tells that the index is of no use without a position in the change journal.
fn scan_ntfs(volume: &Volume, is_followed: bool, progress: &Progress) -> Result<VolumeIndex, String> {
    let mut meta = meta(volume)?;
    let open = || rustyseek_win::open_volume(&volume.id).map(Unbuffered);
    drop(open().map_err(|error| match error.kind() {
        std::io::ErrorKind::PermissionDenied => "reading the file table needs administrator rights".to_string(),
        _ => explain(&error),
    })?);
    // Noted before reading, so that live updates can replay whatever changes meanwhile.
    meta.journal = match live::journal::position_for_scan(&volume.id) {
        Err(error) if is_followed => return Err(format!("its change journal cannot be read: {}", explain(&error))),
        position => position.ok(),
    };
    let settings = mft::Settings::for_drive(volume.device.seeks);
    mft::scan(open, meta, settings, progress).map_err(|error| describe(&error))
}

pub fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Windows file time: tenths of a microsecond since 1601.
fn file_time_now() -> u64 {
    let since_1970 = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    116_444_736_000_000_000 + (since_1970.as_nanos() / 100) as u64
}

/// The ending of saved indexes.
pub const EXTENSION: &str = "rsk";

/// Where the index of a volume is saved: a name made of the volume's GUID or root path, reduced to
/// characters that are safe in a file name.
pub fn file_for(folder: &Path, volume_id: &str) -> PathBuf {
    let id = volume_id.trim_start_matches(r"\\?\Volume").trim_matches(['{', '}', '\\']);
    let name: String =
        id.trim_end_matches(['}', '\\']).chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
    folder.join(name).with_extension(EXTENSION)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_files_are_named_after_the_volume() {
        let folder = Path::new("X");
        assert_eq!(
            file_for(folder, r"\\?\Volume{5d42e16b-0000-0000-0000-100800000000}\"),
            folder.join("5d42e16b-0000-0000-0000-100800000000.rsk")
        );
        assert_eq!(file_for(folder, r"Z:\"), folder.join("Z_.rsk"));
        assert_eq!(file_for(folder, r"\\server\share\..\x\"), folder.join("server_share____x.rsk"));
    }

    #[test]
    fn file_time() {
        assert_eq!(rustyseek_core::time::filetime_to_unix(file_time_now()) as i64, unix_now());
    }

    /// A folder that poses as a drive.
    fn stick(folder: &Path) -> Volume {
        Volume {
            id: "stick".into(),
            mounts: vec![format!("{}\\", folder.display())],
            kind: rustyseek_win::Kind::Removable,
            device: rustyseek_win::Device::default(),
            details: Ok(rustyseek_win::Details { file_system: "exFAT".into(), ..Default::default() }),
        }
    }

    /// Unplugged since the drives were listed, or while its file table was being read.
    #[test]
    fn a_drive_whose_root_cannot_be_listed_does_not_give_an_empty_index() {
        let gone = std::env::temp_dir().join(format!("rustyseek-gone-{}", std::process::id()));
        if let Ok(outcome) = index_volume(&stick(&gone), false, &Progress::default()) {
            let index = outcome.index;
            panic!("success with {} files; its only complaint: {:?}", index.len() - 1, index.meta.unreadable);
        }
    }

    #[test]
    fn a_drive_that_goes_away_while_it_is_listed_does_not_give_a_partial_index() {
        let folder = std::env::temp_dir().join(format!("rustyseek-pulled-{}", std::process::id()));
        let (files, drive) = (folder.join("files"), folder.join("drive"));
        for i in 0..1_000 {
            std::fs::create_dir_all(files.join(i.to_string()).join("inside")).unwrap();
        }
        // A junction can be taken away at any time, like a drive.
        let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).args([&drive, &files]).output().unwrap();
        assert!(made.status.success());
        let progress = Progress::default();
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                let began = Instant::now();
                while progress.entries() == 0 && began.elapsed() < Duration::from_secs(10) {
                    std::hint::spin_loop();
                }
                std::fs::remove_dir(&drive).unwrap();
            });
            index_volume(&stick(&drive), false, &progress)
        });
        let _ = std::fs::remove_dir_all(&folder);
        if let Ok(Outcome { index, .. }) = result {
            assert_eq!(index.len() - 1, 2_000, "success, although {} folders could not be listed", index.meta.unreadable.len());
        }
    }
}
