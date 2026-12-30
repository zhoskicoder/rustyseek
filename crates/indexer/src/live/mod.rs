//! Keeping indexes up to date while the drives change.
//!
//! [`Monitor`] runs one thread for each drive. NTFS drives are followed through their change
//! journal ([`journal`] and [`records`]), all others by watching their folders ([`watch`] and
//! [`names`]).

#[cfg(test)]
mod fake;
pub(crate) mod journal;
mod monitor;
pub mod names;
pub mod records;
pub(crate) mod watch;

use std::io;
use std::path::PathBuf;
use std::sync::atomic::{
    AtomicBool, AtomicI64, AtomicU64,
    Ordering::{Relaxed, SeqCst},
};
use std::sync::{Arc, Condvar, Mutex, PoisonError, RwLock, RwLockReadGuard};
use std::time::{Duration, Instant};

use rustyseek_core::{Editor, EntryId, VolumeIndex, name, store};
use rustyseek_win::{Event, Hurry, wait};

pub use monitor::{Drive, Drives, Monitor, Phase, Settings};

/// The index of one drive, shared by the searches that read it and the one thread that keeps it up
/// to date.
pub struct Shared {
    index: RwLock<VolumeIndex>,
    /// See [`VolumeMeta::current_at`](rustyseek_core::VolumeMeta::current_at).
    current_at: AtomicI64,
    /// Whether the file on disk has all of it.
    is_saved: AtomicBool,
    /// The longest time a change has kept searches waiting, in microseconds.
    longest_change: AtomicU64,
    /// How often something has been changed.
    changes: AtomicU64,
}

impl Shared {
    pub fn new(index: VolumeIndex) -> Self {
        Self {
            current_at: AtomicI64::new(index.meta.current_at),
            index: RwLock::new(index),
            is_saved: AtomicBool::new(false),
            longest_change: AtomicU64::new(0),
            changes: AtomicU64::new(0),
        }
    }

    /// The index alone, for a use that comes after all changes.
    fn into_inner(self) -> VolumeIndex {
        let mut index = self.index.into_inner().unwrap_or_else(PoisonError::into_inner);
        index.meta.current_at = self.current_at.into_inner();
        index
    }

    /// For searching. Changes wait until the guard is dropped.
    pub fn lock(&self) -> RwLockReadGuard<'_, VolumeIndex> {
        self.index.read().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn read<T>(&self, action: impl FnOnce(&VolumeIndex) -> T) -> T {
        action(&self.lock())
    }

    /// `action` should be brief, because searches wait for it.
    fn write<T>(&self, action: impl FnOnce(&mut VolumeIndex) -> T) -> T {
        // Or they would also wait until other programs leave a processor to this thread.
        let _hurry = Hurry::start();
        let mut index = self.index.write().unwrap_or_else(PoisonError::into_inner);
        self.set_saved(false);
        let started = Instant::now();
        let result = action(&mut index);
        self.longest_change.fetch_max(started.elapsed().as_micros() as u64, Relaxed);
        self.changes.fetch_add(1, Relaxed);
        result
    }

    /// Grows whenever something may have changed.
    pub fn changes(&self) -> u64 {
        self.changes.load(Relaxed)
    }

    /// Puts another index in place of this one.
    fn replace(&self, index: VolumeIndex) {
        self.current_at.store(index.meta.current_at, Relaxed);
        // The old one is dropped after the lock has been released.
        drop(self.write(|current| std::mem::replace(current, index)));
    }

    /// Gets rid of the rows of deleted files if there are many. This happens in a copy, so that
    /// searches can go on. Nothing is lost, because only the calling thread changes the index.
    fn tidy(&self) {
        if self.read(VolumeIndex::needs_compacting) {
            let mut copy = self.read(VolumeIndex::clone);
            copy.meta.current_at = self.current_at();
            copy.compact();
            self.replace(copy);
        }
    }

    /// Whatever happened on the drive before this is in the index. Seconds since 1970.
    pub fn current_at(&self) -> i64 {
        self.current_at.load(Relaxed)
    }

    /// Everything that had happened when somebody last looked, at this time, is in the index now.
    fn has_all_until(&self, time: i64) {
        self.current_at.fetch_max(time, Relaxed);
    }

    fn set_saved(&self, is_saved: bool) {
        self.is_saved.store(is_saved, Relaxed);
    }

    /// The longest time that searches had to wait for a change since this was last asked.
    pub fn take_longest_change(&self) -> Duration {
        Duration::from_micros(self.longest_change.swap(0, Relaxed))
    }
}

/// Tells others when everything that has happened on a drive until now is in its index. The index is always
/// a little behind, and what somebody finds at a path can be something else than what the index has there.
///
/// Only drives whose folders are watched tell.
pub struct CatchUp {
    /// Set when somebody asks.
    asked: Event,
    /// How often somebody has asked.
    moment: AtomicU64,
    /// Everything that had happened when somebody asked for this time is in the index.
    reached: Mutex<u64>,
    changed: Condvar,
}

impl CatchUp {
    fn new() -> io::Result<Self> {
        Ok(Self { asked: Event::new()?, moment: AtomicU64::new(0), reached: Mutex::new(0), changed: Condvar::new() })
    }

    /// A number for this moment.
    pub fn now(&self) -> u64 {
        let moment = self.moment.fetch_add(1, SeqCst) + 1;
        self.asked.set();
        moment
    }

    /// Whether the index has everything that had happened at that moment. Waits for it, but not longer than
    /// `limit`.
    pub fn has_reached(&self, moment: u64, limit: Duration) -> bool {
        let reached = self.reached.lock().unwrap_or_else(PoisonError::into_inner);
        let is_behind = |reached: &mut u64| *reached < moment;
        *self.changed.wait_timeout_while(reached, limit, is_behind).unwrap_or_else(PoisonError::into_inner).0 >= moment
    }

    /// The last moment that somebody has asked for.
    fn last(&self) -> u64 {
        self.asked.reset();
        self.moment.load(SeqCst)
    }

    fn set_reached(&self, moment: u64) {
        let mut reached = self.reached.lock().unwrap_or_else(PoisonError::into_inner);
        *reached = moment.max(*reached);
        self.changed.notify_all();
    }
}

/// Something that changed in the index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Happened {
    Added(String),
    Changed(String),
    Moved(String, String),
    Removed(String),
}

/// Counts changes, and describes them if somebody wants to know.
#[derive(Clone, Debug, Default)]
pub struct Log {
    pub added: u64,
    pub changed: u64,
    pub removed: u64,
    /// Descriptions cost time and are collected only if this is present.
    pub lines: Option<Vec<Happened>>,
}

/// An entry before a change.
struct Before {
    path: Option<String>,
    row: (EntryId, u32, u64, u32, u8),
}

fn path(index: &VolumeIndex, entry: EntryId) -> String {
    name::display(&index.path(entry)).into_owned()
}

fn row(index: &VolumeIndex, entry: EntryId) -> (EntryId, u32, u64, u32, u8) {
    (entry, index.parent_dir(entry), index.size(entry), index.modified(entry), index.flags(entry))
}

impl Log {
    /// A log that also describes the changes.
    pub fn detailed() -> Self {
        Self { lines: Some(Vec::new()), ..Self::default() }
    }

    pub fn is_empty(&self) -> bool {
        self.added + self.changed + self.removed == 0
    }

    fn added(&mut self, editor: &Editor, entry: EntryId) {
        self.added += 1;
        if let Some(lines) = &mut self.lines {
            lines.push(Happened::Added(path(editor, entry)));
        }
    }

    /// Something was removed earlier and has now turned up at a new place.
    fn moved(&mut self, editor: &Editor, from: String, entry: EntryId) {
        self.changed += 1;
        if let Some(lines) = &mut self.lines {
            lines.push(Happened::Moved(from, path(editor, entry)));
        }
    }

    fn removed(&mut self, editor: &Editor, entry: EntryId) {
        self.removed += 1;
        if let Some(lines) = &mut self.lines {
            lines.push(Happened::Removed(path(editor, entry)));
        }
    }

    /// To be called before a change, for [`changed`](Self::changed).
    fn before(&self, editor: &Editor, entry: EntryId) -> Before {
        Before { path: self.lines.is_some().then(|| path(editor, entry)), row: row(editor, entry) }
    }

    /// `is_other` tells that the row now belongs to another file.
    fn changed(&mut self, editor: &Editor, before: Before, entry: EntryId, is_other: bool) {
        if before.row == row(editor, entry) {
            return;
        }
        let new = || path(editor, entry);
        if is_other {
            self.removed += 1;
            self.added += 1;
            if let (Some(lines), Some(old)) = (&mut self.lines, before.path) {
                lines.extend([Happened::Removed(old), Happened::Added(new())]);
            }
            return;
        }
        self.changed += 1;
        if let (Some(lines), Some(old)) = (&mut self.lines, before.path) {
            let new = new();
            lines.push(if old == new { Happened::Changed(new) } else { Happened::Moved(old, new) });
        }
    }
}

/// Something worth telling about a drive.
#[derive(Clone, Debug)]
pub enum Notice {
    /// The index saved last time can be searched, but may be out of date.
    Loaded {
        entries: usize,
        elapsed: Duration,
    },
    /// The drive is being scanned, for this reason.
    Scanning(String),
    Scanned {
        entries: usize,
        elapsed: Duration,
    },
    /// The index has everything that has happened so far.
    Current {
        entries: usize,
    },
    /// The index has changed.
    Changed {
        log: Log,
        elapsed: Duration,
    },
    Saved {
        bytes: u64,
        elapsed: Duration,
    },
    /// Windows wants to eject, lock or format the drive, and nothing on it is in use here any more.
    Released,
    /// The drive is no longer connected.
    Gone,
    /// The drive cannot be followed at the moment.
    Trouble(String),
}

/// How following a drive ended.
enum End {
    /// Somebody asked for it.
    Stopped,
    /// Windows wants to eject, lock or format the drive.
    Released,
    /// Changes are missing, so the drive has to be scanned again.
    Behind(String),
    /// Something went wrong that may be over later.
    Failed(String),
}

/// What the thread that follows a drive has to do with besides the drive.
struct Context<'a> {
    stop: &'a Arc<Event>,
    release: Option<Arc<Event>>,
    /// Set when the drive has another label, and what to do then.
    relabeled: Option<(&'a Event, &'a dyn Fn())>,
    catch_up: &'a CatchUp,
    /// Where to save the index.
    file: Option<PathBuf>,
    is_detailed: bool,
    set_phase: &'a dyn Fn(Phase),
    notify: &'a dyn Fn(Notice),
}

impl Context<'_> {
    fn interruptions(&self) -> Vec<&Event> {
        let relabeled = self.relabeled.map(|(event, _)| event);
        [&**self.stop].into_iter().chain(self.release.as_deref()).chain(relabeled).collect()
    }

    /// What ends something that goes on without this.
    fn until(&self) -> Vec<Arc<Event>> {
        [self.stop].into_iter().chain(&self.release).cloned().collect()
    }

    /// Waits for a while. If somebody wants the thread to end meanwhile, returns that at once.
    fn interruption(&self, limit: Duration) -> Option<End> {
        let began = Instant::now();
        loop {
            match wait(&self.interruptions(), Some(limit.saturating_sub(began.elapsed()))) {
                Ok(None) => return None,
                Ok(Some(0)) => return Some(End::Stopped),
                Ok(Some(1)) if self.release.is_some() => return Some(End::Released),
                Ok(Some(_)) => {
                    if let Some((event, renew)) = self.relabeled {
                        event.reset();
                        renew();
                    }
                }
                Err(error) => return Some(End::Failed(error.to_string())),
            }
        }
    }

    fn log(&self) -> Log {
        if self.is_detailed { Log::detailed() } else { Log::default() }
    }

    fn report(&self, log: Log, elapsed: Duration) {
        if !log.is_empty() {
            (self.notify)(Notice::Changed { log, elapsed });
        }
    }

    /// Everything that has happened so far is in the index.
    fn is_current(&self, index: &Shared) {
        (self.set_phase)(Phase::Current);
        (self.notify)(Notice::Current { entries: index.read(|index| index.len() - 1) });
    }

    /// Only the thread that changes the index calls this, so nothing changes meanwhile.
    fn save(&self, index: &Shared) {
        let Some(file) = self.file.as_ref().filter(|_| !index.is_saved.load(Relaxed)) else { return };
        let started = Instant::now();
        index.write(|inner| inner.meta.current_at = index.current_at());
        match index.read(|index| store::save(index, file)) {
            Ok(bytes) => {
                index.set_saved(true);
                (self.notify)(Notice::Saved { bytes, elapsed: started.elapsed() });
            }
            Err(error) => (self.notify)(Notice::Trouble(format!("the index could not be saved: {}", rustyseek_win::explain(&error)))),
        }
    }
}

/// Leaves time between updates, because changes come in groups and taking them together saves work.
/// After a quiet time, the first few do not have to wait.
struct Pace {
    next: Instant,
}

impl Pace {
    /// Rest this many times as long as the last update took: a tenth of one core at most.
    const SHARE: u32 = 9;
    const LEAST: Duration = Duration::from_millis(10);
    const MOST: Duration = Duration::from_millis(200);
    /// A quiet time counts as rest for later, up to this.
    const CREDIT: Duration = Duration::from_millis(50);

    fn new() -> Self {
        Self { next: Instant::now() }
    }

    fn updated(&mut self, took: Duration) {
        let now = Instant::now();
        let begin = now.checked_sub(Self::CREDIT).map_or(now, |earliest| self.next.max(earliest));
        // Rests do not add up if somebody does not take them.
        self.next = (begin + (took * Self::SHARE).max(Self::LEAST)).min(now + Self::MOST);
    }

    fn rest(&self) -> Duration {
        self.next.saturating_duration_since(Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_steady_change_is_slowed_down() {
        const QUICK: Duration = Duration::from_micros(100);
        let mut pace = Pace::new();
        std::thread::sleep(Pace::CREDIT);
        for _ in 0..4 {
            pace.updated(QUICK);
            assert_eq!(pace.rest(), Duration::ZERO);
        }
        (0..6).for_each(|_| pace.updated(QUICK));
        assert!(pace.rest() > Pace::LEAST * 3, "{:?}", pace.rest());
        // Much work at once leaves much time for others, but not forever.
        let mut pace = Pace::new();
        pace.updated(Duration::from_millis(15));
        assert!(pace.rest() > Duration::from_millis(100));
        let mut pace = Pace::new();
        pace.updated(Duration::from_secs(9));
        assert!(pace.rest() <= Pace::MOST);
        (0..100).for_each(|_| pace.updated(Duration::from_millis(15)));
        assert!(pace.rest() <= Pace::MOST);
    }
}
