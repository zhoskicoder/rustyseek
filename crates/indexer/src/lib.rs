//! Fills an index from a drive.
//!
//! NTFS volumes are read through the MFT, which needs administrator rights and takes seconds.
//! Everything else, and NTFS without those rights, is read by listing every folder.
#![forbid(unsafe_code)]

mod buffer;
pub mod folders;
pub mod live;
pub mod mft;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustyseek_core::{Source, VolumeIndex, VolumeMeta};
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
        match scan_ntfs(volume, progress) {
            Ok(index) => return Ok(Outcome { index, elapsed: started.elapsed(), fallback }),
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
    Ok(folders::scan(&mount, meta, threads, progress))
}

fn scan_ntfs(volume: &Volume, progress: &Progress) -> Result<VolumeIndex, String> {
    let mut meta = meta(volume)?;
    let open = || rustyseek_win::open_volume(&volume.id).map(Unbuffered);
    drop(open().map_err(|error| match error.kind() {
        std::io::ErrorKind::PermissionDenied => "reading the file table needs administrator rights".to_string(),
        _ => explain(&error),
    })?);
    // Noted before reading, so that live updates can replay whatever changes meanwhile.
    meta.journal = live::journal::position_for_scan(&volume.id).ok();
    let settings = mft::Settings::for_drive(volume.device.seeks);
    mft::scan(open, meta, settings, progress).map_err(|error| match &error {
        rustyseek_ntfs::Error::Io(io) => explain(io),
        other => other.to_string(),
    })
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
}
