//! The real drives.

use std::path::PathBuf;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use rustyseek_core::{Catalog, VolumeIndex};
use rustyseek_indexer::live::{Drives, Monitor, Notice, Phase, Settings};
use rustyseek_win::{Kind, Known, Place, create_private_dir, is_elevated, known_folder, places};
use rustyseek_wire::{Drive, State};

use crate::talk::Source;
use crate::viewer::Files;

/// The drives to follow: these, or all if there are none.
struct Wanted(Vec<String>);

impl Drives for Wanted {
    fn list(&self) -> std::io::Result<Vec<Place>> {
        let is_wanted = |place: &Place| {
            // The service cannot sign in to a server as the user, and nothing on a disc ever changes place.
            let is_possible = !place.mounts.is_empty() && !matches!(place.kind, Kind::Network | Kind::Optical);
            is_possible
                && (self.0.is_empty() || place.mounts.iter().any(|mount| self.0.iter().any(|wanted| wanted.eq_ignore_ascii_case(mount))))
        };
        Ok(places()?.into_iter().filter(is_wanted).collect())
    }
}

/// Follows the drives until it is stopped.
pub struct Live(Arc<Shared>);

pub struct Shared(RwLock<Monitor>);

/// Where indexes are kept. They contain the names of everybody's files, so with administrator rights the
/// folder is one that only administrators can open. Without them there is only what the user can see anyway.
fn folder() -> Result<PathBuf, String> {
    let is_elevated = is_elevated();
    let missing = "Windows does not say where data belongs";
    let base = if is_elevated { known_folder(Known::ProgramData).ok() } else { std::env::var_os("LOCALAPPDATA").map(PathBuf::from) };
    let folder = base.ok_or(missing)?.join("RustySeek");
    let made = if is_elevated { create_private_dir(&folder) } else { std::fs::create_dir_all(&folder) };
    made.map_err(|error| format!("cannot use {}: {error}", folder.display()))?;
    Ok(folder)
}

impl Live {
    pub fn start(mounts: Vec<String>, say: impl Fn(&str) + Send + Sync + 'static) -> Result<Self, String> {
        // Without a place for its files it still works, but has to read the drives each time it starts.
        let folder = folder().inspect_err(|why| say(why)).ok();
        let settings = Settings { drives: Box::new(Wanted(mounts)), folder, folders_only: false, is_detailed: false };
        let monitor = Monitor::start(settings, move |mount, notice| {
            if let Some(text) = describe(notice) {
                say(&format!("{mount}  {text}"));
            }
        });
        Ok(Self(Arc::new(Shared(RwLock::new(monitor.map_err(|error| format!("cannot follow the drives: {error}"))?)))))
    }

    pub fn shared(&self) -> Arc<Shared> {
        self.0.clone()
    }

    /// Saves all indexes.
    pub fn stop(&mut self) {
        self.0.0.write().unwrap_or_else(PoisonError::into_inner).stop();
    }
}

fn describe(notice: Notice) -> Option<String> {
    Some(match notice {
        Notice::Loaded { entries, elapsed } => format!("{entries} files and folders loaded in {:.2} s", elapsed.as_secs_f64()),
        Notice::Scanning(why) => format!("being scanned, because {why}"),
        Notice::Scanned { entries, elapsed } => format!("{entries} files and folders scanned in {:.1} s", elapsed.as_secs_f64()),
        Notice::Current { entries } => format!("up to date with {entries} files and folders"),
        Notice::Saved { bytes, .. } => format!("saved, {} MB", bytes >> 20),
        Notice::Released => "closed, because Windows wants to eject, lock or format it".into(),
        Notice::Gone => "gone".into(),
        Notice::Trouble(why) => format!("trouble: {why}"),
        Notice::Changed { .. } => return None,
    })
}

impl Files for Shared {
    fn with(&self, action: &mut dyn FnMut(&Catalog<&VolumeIndex>)) {
        self.0.read().unwrap_or_else(PoisonError::into_inner).search(action);
    }

    fn now(&self, volume: &str) -> u64 {
        self.drive(volume).map_or(0, |drive| drive.catch_up().now())
    }

    fn has_reached(&self, volume: &str, moment: u64, limit: Duration) -> bool {
        self.drive(volume).is_some_and(|drive| moment > 0 && drive.catch_up().has_reached(moment, limit))
    }
}

impl Shared {
    fn drive(&self, volume: &str) -> Option<Arc<rustyseek_indexer::live::Drive>> {
        let drives = self.0.read().unwrap_or_else(PoisonError::into_inner).drives();
        drives.into_iter().find(|drive| drive.volume.id == volume)
    }
}

impl Source for Shared {
    fn drives(&self) -> Vec<Drive> {
        let drives = self.0.read().unwrap_or_else(PoisonError::into_inner).drives();
        let describe = |drive: &Arc<rustyseek_indexer::live::Drive>| {
            let phase = drive.phase();
            let details = drive.volume.details.as_ref().ok();
            let known = drive.index().map(|index| index.read(|index| (index.meta.label.clone(), index.meta.unreadable.len() as u32)));
            let found = if let Phase::Scanning(progress) = &phase { progress.entries() } else { 0 };
            let (label, unreadable) = known.unwrap_or_else(|| (details.map_or(String::new(), |details| details.label.clone()), 0));
            Drive {
                mount: drive.mount().into(),
                label,
                file_system: details.map_or(String::new(), |details| details.file_system.clone()),
                state: match phase {
                    Phase::Starting => State::Starting,
                    Phase::Scanning(progress) => State::Scanning(progress.fraction().map(|share| (share * 100.0) as u8)),
                    Phase::CatchingUp => State::CatchingUp,
                    Phase::Current => State::Current,
                    Phase::Trouble(why) => State::Trouble(why),
                    Phase::Ended => State::Trouble("it is no longer followed".into()),
                },
                entries: found,
                unreadable,
            }
        };
        drives.iter().map(describe).collect()
    }

    fn changes(&self) -> u64 {
        let drives = self.0.read().unwrap_or_else(PoisonError::into_inner).drives();
        // A drive that has come or gone is a change too. Its first index makes a large difference.
        drives.iter().map(|drive| (1 << 32) + drive.index().map_or(0, |index| (1 << 40) + index.changes())).sum()
    }
}
