//! Fills an index from a drive.
//!
//! NTFS volumes are read through the MFT, which needs administrator rights and takes seconds.
//! Everything else, and NTFS without those rights, is read by listing every folder.
#![forbid(unsafe_code)]

mod buffer;
pub mod folders;
pub mod mft;

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustyseek_core::{Journal, Source, VolumeIndex, VolumeMeta};
use rustyseek_win::{Volume, explain};

pub use buffer::Unbuffered;

/// Counters that another thread can read while a scan is running.
#[derive(Debug, Default)]
pub struct Progress {
    done: AtomicU64,
    total: AtomicU64,
    entries: AtomicU64,
}

impl Progress {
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
    let details = volume.details.as_ref().map_err(Clone::clone)?;
    let mount = volume.mounts.first().ok_or("it has no drive letter")?;
    let started = Instant::now();
    let meta = VolumeMeta {
        id: volume.id.clone(),
        mount: mount.clone(),
        label: details.label.clone(),
        file_system: details.file_system.clone(),
        source: Source::Mft,
        scanned_at: unix_now(),
        journal: None,
        unreadable: Vec::new(),
    };
    let mut fallback = None;
    if details.file_system == "NTFS" && !folders_only {
        match scan_ntfs(volume, meta.clone(), progress) {
            Ok(index) => return Ok(Outcome { index, elapsed: started.elapsed(), fallback }),
            Err(why) => fallback = Some(why),
        }
    }
    let threads = if volume.device.seeks == Some(true) { 4 } else { folders::default_threads() };
    let index = folders::scan(mount, meta, threads, progress);
    Ok(Outcome { index, elapsed: started.elapsed(), fallback })
}

fn scan_ntfs(volume: &Volume, mut meta: VolumeMeta, progress: &Progress) -> Result<VolumeIndex, String> {
    let open = || rustyseek_win::open_volume(&volume.id).map(Unbuffered);
    let first = open().map_err(|error| match error.kind() {
        std::io::ErrorKind::PermissionDenied => "reading the file table needs administrator rights".to_string(),
        _ => explain(&error),
    })?;
    // Noted before reading, so that live updates can replay whatever changes meanwhile.
    meta.journal = rustyseek_win::journal_position(&first.0).ok().map(|j| Journal { id: j.id, next_usn: j.next_usn });
    let settings = mft::Settings::for_drive(volume.device.seeks);
    mft::scan(open, meta, settings, progress).map_err(|error| match &error {
        rustyseek_ntfs::Error::Io(io) => explain(io),
        other => other.to_string(),
    })
}

pub fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}
