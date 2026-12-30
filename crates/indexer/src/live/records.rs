//! Brings the index of an NTFS volume up to date with its change journal.
//!
//! The journal only tells where to look. What a file is like now is read from NTFS and replaces
//! what the index knew, so it does not matter whether changes are looked at late, together with
//! others, or twice.
//!
//! The volume keeps changing while that happens. Files are read at slightly different moments, and
//! what they say may not fit together: a folder can seem to be inside itself, or a file inside a
//! folder that is no longer there. Such files stay as they are in the index and are looked at again
//! with the next update. Two rules make sure that nothing is lost. A folder is only removed from the
//! index when it is empty, because whatever the index still has inside may have been moved out. And
//! the journal counts as read only when nothing is left to be looked at again.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;
use std::time::{Duration, Instant};

use rustyseek_core::time::filetime_to_unix;
use rustyseek_core::{DirId, Editor, EntryId, Facts, Refused, Unreadable, VolumeIndex, flag};
use rustyseek_ntfs::journal::{Change, reason};
use rustyseek_ntfs::record::Reference;
use rustyseek_win::is_away;

use super::{Log, Shared};
use crate::mft::{DELETED, EXTEND_RECORD, Found, ROOT_RECORD, Records, State, key, look_up};

/// How many attempts to bring a file up to date there are at least before giving up.
const ATTEMPTS: u8 = 20;
/// The time between the first two. It doubles after each one, up to
const PAUSE: Duration = Duration::from_millis(20);
const LONGEST_PAUSE: Duration = Duration::from_secs(1);
/// NTFS hands out the records of a file as it has them in memory. But a list of these records that
/// has outgrown them can only be read from the disk, where NTFS writes it some time later. If that is
/// in the way, a file is not given up before this time has passed since the last change,
const LAG: Duration = Duration::from_secs(30);
/// or this many times as long since the first attempt.
const MOST_LAGS: u32 = 4;
/// How long an update goes on reading files. It leaves the rest to the next one, so that a slow or
/// failing disk keeps nobody from ending the program or ejecting the drive.
const READING: Duration = Duration::from_secs(1);
/// Files dealt with before searches get a turn.
const SLICE: usize = 1_000;
/// The date of a folder is checked when nothing has happened inside for this long,
const QUIET: Duration = Duration::from_secs(2);
/// or this long after the first change if they do not end.
const PATIENCE: Duration = Duration::from_secs(10);
/// How often to see which folders that applies to.
const ROUND: Duration = Duration::from_millis(500);

/// The files named in a part of the journal.
#[derive(Default)]
pub struct Changes {
    files: HashMap<u32, Mention>,
    /// Folders in which names were added or removed. That changes their date without an entry in
    /// the journal.
    folders: HashMap<u32, Reference>,
}

struct Mention {
    /// The first one in this part. If the file has another one now, the number has been reused.
    sequence: u16,
    /// Whether the last thing that happened was that the file was deleted.
    is_deleted: bool,
}

impl Changes {
    pub fn add(&mut self, change: &Change) {
        let file = key(change.file);
        let is_deleted = change.reason & reason::FILE_DELETE != 0;
        self.files.entry(file.number).or_insert(Mention { sequence: file.sequence, is_deleted }).is_deleted = is_deleted;
        if change.reason & reason::NAMES != 0 {
            self.folders.insert(key(change.parent).number, change.parent);
        }
    }

    #[cfg(test)]
    pub fn mentions(&self, number: u32) -> bool {
        self.files.contains_key(&number)
    }

    /// How many files were named.
    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

pub struct Updater<R> {
    records: R,
    /// Files that are not up to date yet and have to be looked at again.
    again: BTreeMap<u32, Again>,
    /// Files that seem to be up to date, but may have been read before that was on the disk.
    unsure: BTreeMap<u32, Unsure>,
    /// See [`READING`], [`PAUSE`] and [`LAG`].
    reading: Duration,
    pause: Duration,
    lag: Duration,
    /// Folders whose date has to be checked, and which of them it is time for.
    dates: BTreeMap<u32, Unchecked>,
    due: Vec<u32>,
    next_round: Option<Instant>,
    /// Up to here, everything in the journal has been dealt with, except for `again` and `dates`.
    position: Option<i64>,
    /// A place in the journal before everything that `dates` is about.
    first_date: Option<i64>,
}

/// What has happened so far to bring a file up to date.
#[derive(Clone, Copy, Debug)]
struct Again {
    /// How often it was read without success, or did not fit together with others.
    attempts: u8,
    /// Whether there was time to read it at all.
    was_read: bool,
    /// When this began, and when the file was last mentioned in the journal.
    first: Instant,
    last: Instant,
    /// When it is time for the next attempt.
    next: Instant,
}

impl Again {
    fn new(now: Instant) -> Self {
        Self { attempts: 0, was_read: false, first: now, last: now, next: now }
    }
}

/// A file that is looked at once more when the disk has caught up, see [`LAG`].
#[derive(Clone, Copy, Debug)]
struct Unsure {
    next: Instant,
    /// A place in the journal before the change that led to this.
    position: i64,
    /// If it has changed since then, when that happened last, and a place before the first of these
    /// changes.
    since: Option<(Instant, i64)>,
}

/// A folder in which names were added or removed.
struct Unchecked {
    folder: Reference,
    /// When the first and the last of these changes were taken in.
    first: Instant,
    last: Instant,
    /// A place in the journal before the first of them.
    position: i64,
    attempts: u8,
}

impl<R: Records> Updater<R> {
    pub fn new(records: R) -> Self {
        Self {
            records,
            again: BTreeMap::new(),
            unsure: BTreeMap::new(),
            reading: READING,
            pause: PAUSE,
            lag: LAG,
            dates: BTreeMap::new(),
            due: Vec::new(),
            next_round: None,
            position: None,
            first_date: None,
        }
    }

    /// Looks again at everything a scan could not read or place, because it may just have been
    /// changing at that moment.
    pub fn check_unreadable(&mut self, index: &Shared) {
        let numbers = |index: &VolumeIndex| index.meta.unreadable.iter().filter_map(|item| item.record).collect::<Vec<_>>();
        let new = Again::new(Instant::now());
        self.again.extend(index.read(numbers).into_iter().map(|number| (number, new)));
    }

    /// Whether some files are not up to date yet.
    pub fn is_unsettled(&self) -> bool {
        !self.again.is_empty()
    }

    /// Whether there is something to do even without new changes.
    pub fn is_due(&self) -> bool {
        let now = Instant::now();
        self.again.values().map(|again| again.next).chain(self.unsure.values().map(|file| file.next)).any(|next| next <= now)
    }

    /// Completes a scan: takes in what has happened since it began, so that the index is not a
    /// mixture of different moments. `next` returns some of the changes since then, where to go on
    /// after them, and whether there are more. If it fails, only what the scan could not read or
    /// place is looked at again.
    ///
    /// This ends as soon as nothing is left to be done and returns the time up to which the index has
    /// everything. That is unknown if `next` failed, or if `limit` or `is_stopped` ended it earlier.
    /// Somebody is waiting for this, so whatever cannot be read is given up sooner than usual.
    pub fn catch_up(
        mut self,
        index: &Shared,
        mut next: impl FnMut() -> io::Result<(Changes, i64, bool)>,
        limit: Duration,
        is_stopped: impl Fn() -> bool,
    ) -> Option<i64> {
        /// Files that were just changing need a moment,
        const MOMENT: Duration = Duration::from_millis(20);
        /// but if nothing else is left, not more than this.
        const PATIENCE: Duration = Duration::from_millis(if cfg!(test) { 500 } else { 5_000 });
        /// For the dates of folders.
        const LAST_STEP: Duration = Duration::from_secs(1);
        let began = Instant::now();
        let mut waits_since = None;
        let mut log = Log::default();
        let mut position = index.read(|index| index.meta.journal.map_or(0, |journal| journal.next_usn));
        let mut has_all = true;
        self.check_unreadable(index);
        let looked_at = loop {
            if is_stopped() || began.elapsed() >= limit {
                return None;
            }
            let looked_at = crate::unix_now();
            let news = if self.has_unread() { Ok((Changes::default(), position, true)) } else { next() };
            let (changes, after, has_more) = match news {
                Ok(news) => news,
                // Nothing on the drive can be read any more, however long this waits.
                Err(error) if is_away(&error) => return None,
                Err(_) => {
                    has_all = false;
                    (Changes::default(), position, false)
                }
            };
            position = after;
            if !changes.is_empty() || self.is_due() {
                self.update(index, changes, position, &mut log).ok()?;
            }
            if has_more || self.has_unread() {
                continue;
            }
            if !self.is_unsettled() {
                break looked_at;
            }
            if waits_since.get_or_insert_with(Instant::now).elapsed() >= PATIENCE {
                self.give_up(index);
                break looked_at;
            }
            std::thread::sleep(MOMENT);
        };
        self.check_dates(index, None, LAST_STEP, &mut log);
        has_all.then_some(looked_at)
    }

    /// Whether the last update left files that it had no time for. The next one should follow at once,
    /// and more changes can wait until these are done.
    pub fn has_unread(&self) -> bool {
        self.again.values().any(|again| !again.was_read)
    }

    /// Where to go on in the journal should the program end now. Whatever is not finished yet
    /// comes up again then, which does no harm.
    fn store_position(&self, index: &mut VolumeIndex) {
        if self.again.is_empty()
            && let (Some(journal), Some(position)) = (&mut index.meta.journal, self.position)
        {
            let unsure = self.unsure.values().map(|file| file.position).min();
            journal.next_usn = [self.first_date, unsure].into_iter().flatten().min().unwrap_or(position);
        }
    }

    /// Lists everything that is not up to date as unreadable.
    fn give_up(&mut self, index: &Shared) {
        let numbers: Vec<u32> = std::mem::take(&mut self.again).into_keys().collect();
        index.write(|index| {
            numbers.into_iter().for_each(|number| report(index, number, "it kept changing or could not be read".into()));
            self.store_position(index);
        });
    }

    /// Brings the dates of folders up to date in which names were added or removed. NTFS writes
    /// such a date into the folder's record when somebody closes the folder, which can be much
    /// later, and the journal does not mention it. So Windows is asked, but not while things are
    /// still happening in the folder. Without `now`, all are asked for, whatever has happened.
    ///
    /// This stops after `limit` and returns whether there is more to do.
    pub fn check_dates(&mut self, index: &Shared, now: Option<Instant>, limit: Duration, log: &mut Log) -> bool {
        let began = Instant::now();
        if self.due.is_empty() || now.is_none() {
            if let Some(now) = now {
                if self.next_round.is_some_and(|next| now < next) {
                    return false;
                }
                self.next_round = Some(now + ROUND);
            }
            let is_due = |folder: &Unchecked| now.is_none_or(|now| now >= folder.last + QUIET || now >= folder.first + PATIENCE);
            self.due = self.dates.iter().filter(|(_, folder)| is_due(folder)).map(|(number, _)| *number).rev().collect();
            if self.due.is_empty() {
                return false;
            }
        }
        let mut dates = Vec::new();
        while let Some(number) = self.due.pop() {
            let Some(folder) = self.dates.remove(&number) else { continue };
            match self.records.folder_date(folder.folder) {
                Ok(Some(date)) => dates.push((number, filetime_to_unix(date))),
                Ok(None) => {}
                Err(_) if folder.attempts < ATTEMPTS => {
                    self.dates.insert(number, Unchecked { attempts: folder.attempts + 1, ..folder });
                }
                Err(_) => {}
            }
            if began.elapsed() >= limit {
                break;
            }
        }
        let find = |index: &VolumeIndex, number| match number {
            ROOT_RECORD => Some(0),
            _ => index.find_folder(number).map(|dir| index.folder(dir)),
        };
        index.read(|index| dates.retain(|(number, date)| find(index, *number).is_some_and(|entry| index.modified(entry) != *date)));
        for slice in dates.chunks(SLICE) {
            index.write(|index| {
                let mut editor = index.edit();
                for (number, date) in slice {
                    if let Some(entry) = find(&editor, *number) {
                        let before = log.before(&editor, entry);
                        editor.set_modified(entry, *date);
                        log.changed(&editor, before, entry, false);
                    }
                }
            });
        }
        if self.due.is_empty() {
            self.first_date = self.dates.values().map(|folder| folder.position).min();
            index.write(|index| self.store_position(index));
        }
        !self.due.is_empty()
    }

    /// Applies changes to an index that is tracked by record number. `position` is where to go on
    /// in the journal. It is stored in the index once nothing is left to be done.
    pub fn update(&mut self, index: &Shared, changes: Changes, position: i64, log: &mut Log) -> Result<(), Refused> {
        let now = Instant::now();
        let start = self.position.or_else(|| index.read(|index| Some(index.meta.journal?.next_usn))).unwrap_or(position);
        for (number, folder) in &changes.folders {
            let new = Unchecked { folder: *folder, first: now, last: now, position: start, attempts: 0 };
            let unchecked = self.dates.entry(*number).or_insert(new);
            (unchecked.folder, unchecked.last) = (*folder, now);
            self.first_date.get_or_insert(start);
        }
        self.position = Some(position);

        let again = std::mem::take(&mut self.again);
        let mut work = Work::default();
        let mut wanted: BTreeSet<u32> = changes.folders.keys().copied().collect();
        wanted.extend(again.iter().filter(|(_, again)| again.next <= now).map(|(number, _)| *number));
        // The disk has caught up with what these were like, unless they have changed since then.
        let second_look: Vec<(u32, Unsure)> =
            self.unsure.iter().filter(|(_, file)| file.next <= now).map(|(number, file)| (*number, *file)).collect();
        for (number, file) in second_look {
            wanted.insert(number);
            self.unsure.remove(&number);
            if let Some((last, position)) = file.since {
                self.unsure.insert(number, Unsure { next: last + self.lag, position, since: None });
            }
        }
        for (number, mention) in &changes.files {
            // If the number is in use again, the journal will come to that.
            if mention.is_deleted {
                wanted.remove(number);
                work.gone.insert(*number);
            } else {
                wanted.insert(*number);
            }
        }
        // In ascending order, because neighbours are close together on the disk. But whatever was tried
        // before comes last: a failing disk can take its time with it, and what does not fit together may
        // do so once all the others have been read.
        let before = |number: &u32| {
            let before = again.get(number).copied().unwrap_or(Again::new(now));
            if changes.files.contains_key(number) { Again { last: now, ..before } } else { before }
        };
        let mut order: Vec<u32> = wanted.into_iter().collect();
        order.sort_by_key(|number| (before(number).was_read, before(number).attempts));
        for number in order {
            // At least one is read each time, so that this gets somewhere on any disk.
            if work.states.len() + work.postponed.len() == 0 || now.elapsed() < self.reading {
                work.read(&mut self.records, number, index);
            } else if !work.is_known(number) {
                work.unread.insert(number);
            }
        }

        // Whatever it was not time for stays.
        self.again.extend(again.keys().filter(|number| !work.is_known(**number)).map(|number| (*number, before(number))));
        let Work { states, gone, postponed, unread } = work;
        self.again.extend(unread.into_iter().map(|number| (number, before(&number))));
        for (number, _) in states.iter().filter(|(_, state)| state.is_from_disk) {
            if changes.files.contains_key(number) || again.contains_key(number) {
                let new = Unsure { next: now + self.lag, position: start, since: None };
                match self.unsure.entry(*number) {
                    Entry::Vacant(place) => drop(place.insert(new)),
                    Entry::Occupied(mut file) => {
                        let since = file.get().since.map_or(start, |(_, first)| first);
                        file.get_mut().since = Some((now, since));
                    }
                }
            }
        }
        let is_dir = |number: &&u32| states[*number].is_dir();
        let mut folders: Vec<u32> = states.keys().filter(is_dir).copied().collect();
        let mut files: Vec<u32> = states.keys().filter(|number| !is_dir(number)).copied().collect();
        folders.sort_unstable();
        files.sort_unstable();
        let (placed, condemned) = (HashMap::new(), Vec::new());
        let mut placer = Placer { states: &states, changes: &changes, placed, condemned, postponed, log };
        for slice in folders.chunks(SLICE) {
            index.write(|index| {
                let mut editor = index.edit();
                slice.iter().try_for_each(|number| placer.folder(&mut editor, *number).map(|_| ()))
            })?;
        }
        for slice in files.chunks(SLICE) {
            index.write(|index| {
                let mut editor = index.edit();
                slice.iter().try_for_each(|number| placer.put_file(&mut editor, &states[number]))
            })?;
        }
        for slice in gone.iter().copied().collect::<Vec<_>>().chunks(SLICE) {
            index.write(|index| {
                let mut editor = index.edit();
                slice.iter().for_each(|number| placer.remove(&mut editor, *number));
            });
        }
        let is_last = |number: u32| {
            let Again { attempts, first, last, .. } = before(&number);
            attempts + 1 >= ATTEMPTS && (now >= last + self.lag || now >= first + self.lag * MOST_LAGS)
        };
        placer.remove_folders(index, is_last);

        // What could not be done now is tried again for a while and then reported.
        let postponed = placer.postponed;
        let mut given_up = Vec::new();
        for (number, why) in &postponed {
            if is_last(*number) {
                given_up.push((*number, why));
                continue;
            }
            let mut after = Again { was_read: true, ..before(number) };
            // If there was another reason to look at it, that does not count.
            if after.next <= now {
                let pause = self.pause * (1 << after.attempts.min(6));
                after.attempts = (after.attempts + 1).min(ATTEMPTS - 1);
                after.next = now + pause.min(LONGEST_PAUSE);
            }
            self.again.insert(*number, after);
        }
        index.write(|index| {
            self.store_position(index);
            let is_settled = |number: &u32| (states.contains_key(number) || gone.contains(number)) && !postponed.contains_key(number);
            index.meta.unreadable.retain(|item| !item.record.is_some_and(|number| is_settled(&number)));
            given_up.into_iter().for_each(|(number, why)| report(index, number, why.clone()));
        });
        Ok(())
    }
}

/// Adds a file to the list of what could not be read, unless it is there already.
fn report(index: &mut VolumeIndex, number: u32, reason: String) {
    if !index.meta.unreadable.iter().any(|item| item.record == Some(number)) {
        let path = format!("{} file record {number}", index.meta.mount);
        index.meta.unreadable.push(Unreadable { path, reason, record: Some(number) });
    }
}

/// What has been found out about files during an update. Each number is in one of these.
#[derive(Default)]
struct Work {
    states: HashMap<u32, State>,
    /// Numbers that no file has now.
    gone: BTreeSet<u32>,
    /// Files that cannot be brought up to date at the moment, and why.
    postponed: BTreeMap<u32, String>,
    /// Files that there was no time for.
    unread: BTreeSet<u32>,
}

impl Work {
    /// Reads a file, and the folders around it that the index does not have.
    fn read(&mut self, records: &mut impl Records, number: u32, index: &Shared) {
        let mut next = vec![number];
        while let Some(number) = next.pop() {
            if self.is_known(number) {
                continue;
            }
            match look_up(records, number) {
                Ok(Found::File(state)) => {
                    let folders = state.names.iter().map(|(folder, _)| folder.number);
                    let is_missing = |number: &u32| !matches!(*number, ROOT_RECORD | EXTEND_RECORD) && !self.is_known(*number);
                    let missing: Vec<u32> = folders.filter(is_missing).collect();
                    if !missing.is_empty() {
                        index.read(|index| next.extend(missing.iter().filter(|number| index.find_folder(**number).is_none())));
                    }
                    self.states.insert(number, state);
                }
                Ok(Found::Nothing) => drop(self.gone.insert(number)),
                // Only a scan that could not read the record comes up with its number.
                Ok(Found::PartOf(file)) => {
                    self.gone.insert(number);
                    next.push(file);
                }
                Err(error) => drop(self.postponed.insert(number, error.to_string())),
            }
        }
    }

    fn is_known(&self, number: u32) -> bool {
        self.states.contains_key(&number) || self.gone.contains(&number) || self.postponed.contains_key(&number)
    }
}

/// Where in the index a folder is.
#[derive(Clone, Copy)]
enum Placed {
    At(DirId),
    /// Inside `$Extend`, which is not indexed.
    Internal,
    /// `$Extend\$Deleted`, where NTFS keeps what is deleted while in use.
    Deleted,
    /// It is not certain at the moment.
    Unknown,
}

/// Puts files where they belong.
struct Placer<'a> {
    states: &'a HashMap<u32, State>,
    changes: &'a Changes,
    placed: HashMap<u32, Placed>,
    /// Folders to remove once everything that moved elsewhere has done so.
    condemned: Vec<EntryId>,
    postponed: BTreeMap<u32, String>,
    log: &'a mut Log,
}

fn rows(editor: &Editor, number: u32) -> Vec<EntryId> {
    editor.find_record(number).filter(|entry| *entry != 0).collect()
}

impl Placer<'_> {
    /// Brings a folder up to date, and those above it first.
    fn folder(&mut self, editor: &mut Editor, number: u32) -> Result<Placed, Refused> {
        let states = self.states;
        let mut chain = Vec::new();
        let mut at = number;
        let mut place = loop {
            if let Some(known) = self.placed.get(&at) {
                break *known;
            }
            let state = states.get(&at);
            if at == ROOT_RECORD {
                if let Some(state) = state {
                    // Windows marks the root folder of a system drive hidden, which means nothing.
                    editor.set_facts(0, Facts { flags: flag::DIR, ..state.facts });
                }
                break Placed::At(0);
            }
            if at == EXTEND_RECORD {
                break Placed::Internal;
            }
            match state {
                Some(state) if state.is_dir() && !state.names.is_empty() => {
                    // Should it come up again on the way, it stays where it is.
                    self.placed.insert(at, Placed::Unknown);
                    chain.push(at);
                    at = state.names[0].0.number;
                }
                // Whatever is said to be inside is somewhere else by now.
                Some(_) => break Placed::Unknown,
                None => break editor.find_folder(at).map_or(Placed::Unknown, Placed::At),
            }
        };
        while let Some(number) = chain.pop() {
            place = self.put_folder(editor, &states[&number], place)?;
            self.placed.insert(number, place);
        }
        Ok(place)
    }

    fn put_folder(&mut self, editor: &mut Editor, state: &State, parent: Placed) -> Result<Placed, Refused> {
        let number = state.key.number;
        // The number can have belonged to a file before.
        for entry in rows(editor, number).into_iter().filter(|entry| !editor.is_dir(*entry)).collect::<Vec<_>>() {
            self.log.removed(editor, entry);
            editor.remove(entry);
        }
        let dir = editor.find_folder(number);
        let parent = match parent {
            Placed::At(parent) => parent,
            Placed::Internal => {
                self.condemned.extend(dir.map(|dir| editor.folder(dir)));
                return Ok(if state.names[0].1 == DELETED { Placed::Deleted } else { Placed::Internal });
            }
            Placed::Deleted => {
                self.condemned.extend(dir.map(|dir| editor.folder(dir)));
                // Only an empty folder can be deleted, so whatever is said to be inside is not.
                return Ok(Placed::Unknown);
            }
            Placed::Unknown => {
                self.postpone(number);
                return Ok(dir.map_or(Placed::Unknown, Placed::At));
            }
        };
        let name = &state.names[0].1;
        let Some(dir) = dir else {
            let entry = editor.insert(parent, name, Some(number), state.facts)?;
            self.log.added(editor, entry);
            return Ok(editor.dir_of(entry).map_or(Placed::Unknown, Placed::At));
        };
        match self.change(editor, editor.folder(dir), parent, name, state) {
            Err(Refused::InsideItself) => self.postpone(number),
            result => result?,
        }
        Ok(Placed::At(dir))
    }

    fn put_file(&mut self, editor: &mut Editor, state: &State) -> Result<(), Refused> {
        let mut names: Vec<(DirId, &[u8])> = Vec::with_capacity(state.names.len());
        for (parent, name) in &state.names {
            match self.folder(editor, parent.number)? {
                Placed::At(folder) => names.push((folder, name)),
                Placed::Internal | Placed::Deleted => {}
                Placed::Unknown => {
                    self.postpone(state.key.number);
                    return Ok(());
                }
            }
        }
        // The number can have belonged to a folder before.
        let (folders, mut old): (Vec<_>, Vec<_>) = rows(editor, state.key.number).into_iter().partition(|entry| editor.is_dir(*entry));
        self.condemned.extend(folders);
        // Names that stay as they are come first, so that none of them is taken for another one.
        let mut pairs = Vec::with_capacity(old.len());
        old.retain(|entry| {
            let same = |(folder, name): &(DirId, &[u8])| editor.parent_dir(*entry) == *folder && editor.name(*entry) == *name;
            let found = names.iter().position(same);
            pairs.extend(found.map(|at| (*entry, names.swap_remove(at))));
            found.is_none()
        });
        let renamed = old.len().min(names.len());
        pairs.extend(old.drain(..renamed).zip(names.drain(..renamed)));
        for (entry, (folder, name)) in pairs {
            self.change(editor, entry, folder, name, state)?;
        }
        for entry in old {
            self.log.removed(editor, entry);
            editor.remove(entry);
        }
        for (folder, name) in names {
            let entry = editor.insert(folder, name, Some(state.key.number), state.facts)?;
            self.log.added(editor, entry);
        }
        Ok(())
    }

    /// Updates a row, which can have belonged to another file with the same number.
    fn change(&mut self, editor: &mut Editor, entry: EntryId, folder: DirId, name: &[u8], state: &State) -> Result<(), Refused> {
        let before = self.log.before(editor, entry);
        let entry = editor.relocate(entry, folder, name)?;
        editor.set_facts(entry, state.facts);
        let is_reused = self.changes.files.get(&state.key.number).is_some_and(|mention| mention.sequence != state.key.sequence);
        self.log.changed(editor, before, entry, is_reused);
        Ok(())
    }

    fn postpone(&mut self, number: u32) {
        self.postponed.entry(number).or_insert_with(|| "its folder kept changing or could not be read".into());
    }

    /// Removes a file that no longer exists. Folders are only noted.
    fn remove(&mut self, editor: &mut Editor, number: u32) {
        for entry in rows(editor, number) {
            if editor.is_dir(entry) {
                self.condemned.push(entry);
            } else {
                self.log.removed(editor, entry);
                editor.remove(entry);
            }
        }
    }

    /// Removes the folders noted before if they are empty by now, or if this is the last attempt.
    fn remove_folders(&mut self, index: &Shared, is_last: impl Fn(u32) -> bool) {
        let mut left: HashSet<EntryId> = self.condemned.iter().copied().collect();
        let mut next = std::mem::take(&mut self.condemned);
        while !next.is_empty() {
            index.write(|index| {
                let mut editor = index.edit();
                for _ in 0..SLICE {
                    let Some(entry) = next.pop() else { break };
                    // It can have gone together with the folder around it.
                    if editor.is_gone(entry) {
                        left.remove(&entry);
                        continue;
                    }
                    let is_empty = editor.dir_of(entry).is_some_and(|dir| editor.child_count(dir) == 0);
                    let is_due = is_empty || editor.record(entry).is_some_and(&is_last);
                    if is_due && left.remove(&entry) {
                        let parent = editor.parent(entry);
                        self.log.removed(&editor, entry);
                        editor.remove(entry);
                        // The folder around it may have waited for this.
                        next.extend(left.get(&parent));
                    }
                }
            });
        }
        index.read(|index| {
            for number in left.iter().filter(|entry| !index.is_gone(**entry)).filter_map(|entry| index.record(*entry)) {
                self.postponed.entry(number).or_insert_with(|| "something inside it kept changing or could not be read".into());
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use rayon::prelude::*;
    use rustyseek_core::index::Key;
    use rustyseek_core::synth::Random;
    use rustyseek_core::{Builder, Journal, NewEntry, Skip, Source, Track, VolumeMeta, name};
    use rustyseek_ntfs::Error;
    use rustyseek_ntfs::image::{Layout, RecordWriter, file_name, list_entry, standard_information};
    use rustyseek_ntfs::record::{ATTRIBUTE_LIST, DATA, FILE_NAME, Reference, STANDARD_INFORMATION};
    use rustyseek_ntfs::runs::Run;
    use rustyseek_win::Links;

    use super::*;
    use crate::Progress;
    use crate::live::fake::{Live, Volume, check_log};
    use crate::mft::{Settings, scan};

    fn index_of(image: &Vec<u8>, next_usn: i64) -> VolumeIndex {
        let meta = VolumeMeta { journal: Some(Journal { id: 1, next_usn }), ..VolumeMeta::new("test", "X:\\", "NTFS", Source::Mft, 0) };
        let mut index = scan(|| Ok(image), meta, Settings { workers: 2, chunk: 64 << 10 }, &Progress::default()).unwrap();
        index.track(Track::Records);
        index
    }

    fn path(index: &VolumeIndex, entry: EntryId) -> String {
        name::display(&index.path(entry)).into_owned()
    }

    fn listing(index: &VolumeIndex) -> Vec<String> {
        let mut lines = vec![format!("X:\\ {} {}", index.modified(0), index.security(0).unwrap())];
        for entry in index.entries() {
            let (modified, flags) = (index.modified(entry), index.flags(entry));
            let last = match index.dir_of(entry) {
                Some(dir) => index.security(dir).unwrap().to_string(),
                None => format!("{} bytes", index.size(entry)),
            };
            lines.push(format!("{} {modified} {flags} {last}", path(index, entry)));
        }
        lines.sort();
        lines
    }

    struct Trial {
        seed: u64,
        /// See [`Live`].
        changes: usize,
        failures: usize,
        /// Now and then the program ends unexpectedly and goes on with what it saved earlier.
        crashes: bool,
        /// See [`Volume::is_lazy`].
        is_lazy: bool,
    }

    impl Trial {
        /// Follows a volume for a while and compares the result with the volume.
        fn run(&self) -> (u32, usize) {
            let Self { seed, changes, failures, crashes, is_lazy } = self;
            let context = format!("seed {seed}, changes {changes}, failures {failures}, crashes {crashes}, lazy {is_lazy}");
            let volume = RefCell::new(Volume::new(self.seed));
            (0..400).for_each(|_| volume.borrow_mut().change());
            volume.borrow_mut().settle();
            volume.borrow_mut().is_lazy = self.is_lazy;
            let mut position = volume.borrow().journal.len();
            let mut saved = None;
            let mut live = Live::new(&volume, self.changes, 0, self.seed);
            let index = Shared::new(index_of(&live.image(), position as i64));
            live.failures = self.failures;
            // Some updates have hardly any time for reading.
            let reading = if self.seed % 3 == 1 { Duration::from_micros(self.seed % 50) } else { READING };
            // How many seconds it takes the disk to catch up is up to this test.
            let lag = if self.is_lazy { Duration::from_secs(3_600) } else { Duration::ZERO };
            let new_updater = |live| Updater { reading, pause: Duration::ZERO, lag, ..Updater::new(live) };
            let mut updater = new_updater(live);
            updater.check_unreadable(&index);

            let mut random = Random::new(self.seed + 1);
            // Comparing the log with the index takes most of the time.
            let checks_log = self.seed < 1_000 || self.seed.is_multiple_of(20);
            let paths = || -> HashSet<String> {
                if !checks_log {
                    return HashSet::new();
                }
                index.read(|index| index.entries().map(|entry| path(index, entry)).collect())
            };
            let feed = |updater: &mut Updater<Live>, position: &mut usize, end: usize| {
                let mut changes = Changes::default();
                volume.borrow().journal[*position..end].iter().for_each(|change| changes.add(change));
                let before = paths();
                let mut log = Log::detailed();
                updater.update(&index, changes, end as i64, &mut log).unwrap();
                *position = end;
                if checks_log {
                    check_log(&log.lines.unwrap(), &before, &paths());
                }
            };
            for _ in 0..60 {
                (0..random.below(25)).for_each(|_| volume.borrow_mut().change());
                if self.crashes && random.below(5) == 0 {
                    saved = Some(index.read(VolumeIndex::clone));
                }
                if self.crashes
                    && random.below(5) == 0
                    && let Some(saved) = saved.take()
                {
                    position = saved.meta.journal.unwrap().next_usn as usize;
                    index.write(|index| *index = saved);
                    updater = new_updater(updater.records);
                }
                let end = position + random.below(volume.borrow().journal.len() - position + 1);
                feed(&mut updater, &mut position, end);
                if self.is_lazy && random.below(4) == 0 {
                    volume.borrow_mut().write_lists();
                    updater.unsure.values_mut().for_each(Unsure::is_written);
                }
                if random.below(3) == 0 {
                    // As if the last changes had happened up to three seconds ago.
                    let now = Instant::now() + Duration::from_millis(random.below(3_000) as u64);
                    updater.next_round = None;
                    // Sometimes only one folder, and more changes before the next.
                    let limit = [Duration::ZERO, Duration::from_micros(40), PATIENCE][random.below(3)];
                    updater.check_dates(&index, Some(now), limit, &mut Log::default());
                }
                if random.below(12) == 0 {
                    index.write(VolumeIndex::compact);
                }
            }
            // The volume comes to rest.
            (updater.records.changes, updater.records.failures) = (0, 0);
            let end = volume.borrow().journal.len();
            feed(&mut updater, &mut position, end);
            while updater.has_unread() {
                feed(&mut updater, &mut position, end);
            }
            let is_calm = self.changes == 0 && self.failures == 0 && reading == READING && !self.is_lazy;
            assert!(!is_calm || !updater.is_unsettled(), "{context}: more work than necessary");
            updater.reading = READING;
            volume.borrow_mut().write_lists();
            for _ in 0..ATTEMPTS {
                updater.unsure.values_mut().for_each(Unsure::is_written);
                if updater.is_due() {
                    feed(&mut updater, &mut position, end);
                }
            }
            assert!(!updater.is_unsettled() && updater.unsure.is_empty(), "{context}: {:?}", updater.again);
            while !updater.dates.is_empty() {
                updater.check_dates(&index, None, Duration::from_micros(50), &mut Log::default());
            }
            let index = index.lock();
            assert_eq!(index.meta.journal.unwrap().next_usn, end as i64, "{context}");
            assert_eq!(index.meta.unreadable, [], "{context}");
            let (is, should) = (listing(&index), volume.borrow().listing());
            for line in is.iter().filter(|line| !should.contains(line)) {
                println!("wrong:   {line}");
            }
            for line in should.iter().filter(|line| !is.contains(line)) {
                println!("missing: {line}");
            }
            assert!(is == should, "{context}: the index differs from the volume");
            (updater.records.reads, end)
        }
    }

    impl Unsure {
        /// By now, the disk has everything that has happened so far.
        fn is_written(&mut self) {
            (self.next, self.since) = (Instant::now(), None);
        }
    }

    /// What NTFS says about a few files. Numbers that are not in here belong to no file.
    #[derive(Default)]
    struct Table {
        records: BTreeMap<u32, Vec<u8>>,
        broken: Option<u32>,
        /// Clusters as they are on the disk, which can be older than the records.
        disk: BTreeMap<u64, Vec<u8>>,
        /// How long each read takes.
        delay: Duration,
        /// Dates of folders in seconds since 1970, and which folders were asked for theirs.
        dates: BTreeMap<u32, u64>,
        asked: Vec<u32>,
        /// The records that were read, in this order.
        read: Vec<u32>,
        /// The names in the root folder that Windows gives away, and the sizes.
        links: BTreeMap<u32, (u64, Vec<&'static str>)>,
    }

    impl Table {
        fn put(&mut self, number: u32, folder: u32, name: &str, is_dir: bool) {
            let parent = Reference { number: folder.into(), sequence: 1 };
            let mut record = RecordWriter::new(Layout::default().record_size, number, 1, true, is_dir, None);
            record.resident(STANDARD_INFORMATION, None, &standard_information(0, 0, 256));
            record.resident(FILE_NAME, None, &file_name(parent, name, 1));
            self.records.insert(number, record.finish());
        }
    }

    impl Records for Table {
        fn record(&mut self, number: u32) -> Result<Option<Vec<u8>>, Error> {
            std::thread::sleep(self.delay);
            self.read.push(number);
            if self.broken == Some(number) { Err(Error::Damaged("a test")) } else { Ok(self.records.get(&number).cloned()) }
        }

        fn clusters(&mut self, run: Run, _: usize) -> Result<Vec<u8>, Error> {
            self.disk.get(&run.start.unwrap()).cloned().ok_or(Error::Damaged("not in this test"))
        }

        fn folder_date(&mut self, folder: Reference) -> Result<Option<u64>, Error> {
            let number = folder.number as u32;
            self.asked.push(number);
            if self.broken == Some(number) {
                return Err(Error::Damaged("a test"));
            }
            Ok(self.dates.get(&number).map(|seconds| 116_444_736_000_000_000 + seconds * 10_000_000))
        }

        fn links(&mut self, file: Reference) -> Option<Links> {
            let root = Reference { number: ROOT_RECORD.into(), sequence: 1 }.to_raw();
            let (size, names) = self.links.get(&(file.number as u32))?;
            Some(Links { size: *size, names: names.iter().map(|name| (root, name.encode_utf16().collect())).collect() })
        }
    }

    struct Small {
        index: Shared,
        updater: Updater<Table>,
    }

    impl Small {
        /// Rows are number, folder, name, and whether it is a folder. NTFS says the same at first.
        fn new(rows: &[(u32, u32, &str, bool)]) -> Self {
            let mut builder = Builder::new(Key { number: ROOT_RECORD, sequence: 1 });
            let mut table = Table::default();
            for (number, folder, name, is_dir) in rows {
                table.put(*number, *folder, name, *is_dir);
                let [key, parent] = [*number, *folder].map(|number| Key { number, sequence: 1 });
                let flags = if *is_dir { flag::DIR } else { 0 };
                builder.push(NewEntry { name: name.as_bytes(), parent, key, size: 0, modified: 0, flags, security: 256 }).unwrap();
            }
            let meta = VolumeMeta { journal: Some(Journal { id: 1, next_usn: 0 }), ..VolumeMeta::new("", "X:\\", "NTFS", Source::Mft, 0) };
            let mut index = builder.finish(meta, Skip::default()).0;
            index.track(Track::Records);
            // Nobody waits here, neither between attempts nor for a disk.
            let updater = Updater { pause: Duration::ZERO, lag: Duration::ZERO, ..Updater::new(table) };
            Self { index: Shared::new(index), updater }
        }

        fn update(&mut self, reason: u32, files: &[u32]) {
            let mut changes = Changes::default();
            let [root, reference] = [ROOT_RECORD, 0].map(|number| Reference { number: number.into(), sequence: 1 });
            for number in files {
                changes.add(&Change { file: Reference { number: (*number).into(), ..reference }, parent: root, usn: 0, time: 0, reason });
            }
            self.updater.update(&self.index, changes, 1, &mut Log::default()).unwrap();
        }

        fn paths(&self) -> Vec<String> {
            let mut paths: Vec<String> =
                self.index.read(|index| index.entries().map(|entry| path(index, entry)[3..].to_string()).collect());
            paths.sort();
            paths
        }

        fn unreadable(&self) -> Vec<Option<u32>> {
            self.index.read(|index| index.meta.unreadable.iter().map(|item| item.record).collect())
        }
    }

    #[test]
    fn the_date_of_a_folder_is_asked_for_when_it_is_quiet() {
        let mut test = Small::new(&[(30, ROOT_RECORD, "a", true), (31, 30, "b", false)]);
        let position = |test: &Small| test.index.read(|index| index.meta.journal.unwrap().next_usn);
        let dates = |test: &Small| test.index.read(|index| [0, 1].map(|entry| index.modified(entry)));
        test.updater.records.dates = [(ROOT_RECORD, 1_000), (30, 2_000)].into();
        test.update(reason::FILE_CREATE, &[30]);
        let began = test.updater.dates[&ROOT_RECORD].last;
        let check = |test: &mut Small, after: Duration| {
            let mut log = Log::default();
            assert!(!test.updater.check_dates(&test.index, Some(began + after), PATIENCE, &mut log));
            log.changed
        };
        assert_eq!((check(&mut test, QUIET / 2), &test.updater.records.asked[..]), (0, &[][..]));
        // Until then, the journal counts as not read.
        assert_eq!((position(&test), dates(&test)), (0, [0, 0]));
        // Something else happens in the root folder, again and again.
        test.updater.dates.get_mut(&ROOT_RECORD).unwrap().last = began + PATIENCE;
        assert_eq!(check(&mut test, PATIENCE - ROUND), 0);
        assert_eq!((check(&mut test, PATIENCE), position(&test), dates(&test)), (1, 1, [1_000, 0]));

        // A folder that cannot be opened keeps the date it has. One that cannot be read at the
        // moment is asked for again.
        let folder = Reference { number: 30, sequence: 1 };
        let unchecked = Unchecked { folder, first: began, last: began, position: 0, attempts: 0 };
        test.updater.dates.insert(30, unchecked);
        test.updater.first_date = Some(0);
        test.updater.records.broken = Some(30);
        assert_eq!((check(&mut test, PATIENCE * 2), position(&test)), (0, 0));
        test.updater.records.broken = None;
        assert_eq!((check(&mut test, PATIENCE * 3), position(&test), dates(&test)), (1, 1, [1_000, 2_000]));
        test.updater.records.dates.clear();
        test.update(reason::FILE_CREATE, &[31]);
        assert!(!test.updater.check_dates(&test.index, None, PATIENCE, &mut Log::default()));
        assert_eq!((position(&test), dates(&test)), (1, [1_000, 2_000]));
        assert!(test.updater.dates.is_empty());
    }

    #[test]
    fn dates_are_asked_for_in_small_steps() {
        let mut test = Small::new(&[(30, ROOT_RECORD, "a", true), (31, ROOT_RECORD, "b", true), (32, ROOT_RECORD, "c", true)]);
        test.updater.position = Some(5);
        test.updater.records.dates = [(30, 1_000), (31, 2_000), (32, 3_000)].into();
        let now = Instant::now();
        for (number, position) in [(30, 3), (31, 4), (32, 5)] {
            let folder = Reference { number: number.into(), sequence: 1 };
            test.updater.dates.insert(number, Unchecked { folder, first: now, last: now, position, attempts: 0 });
        }
        test.updater.first_date = Some(3);
        let mut step = |after| {
            let is_more = test.updater.check_dates(&test.index, Some(now + after), Duration::ZERO, &mut Log::default());
            (is_more, test.index.read(|index| (index.meta.journal.unwrap().next_usn, [1, 2, 3].map(|entry| index.modified(entry)))))
        };
        assert_eq!(step(QUIET / 2), (false, (0, [0, 0, 0])));
        assert_eq!(step(QUIET), (true, (0, [1_000, 0, 0])));
        // The next steps do not have to wait for the next round.
        assert_eq!(step(QUIET), (true, (0, [1_000, 2_000, 0])));
        assert_eq!(step(QUIET), (false, (5, [1_000, 2_000, 3_000])));
    }

    #[test]
    fn folders_that_seem_to_be_inside_each_other_are_looked_at_again() {
        let mut test = Small::new(&[(30, ROOT_RECORD, "a", true), (31, ROOT_RECORD, "b", true), (32, 31, "file", false)]);
        // One was read before a move, the other one after it.
        test.updater.records.put(30, 31, "a", true);
        test.updater.records.put(31, 30, "b", true);
        test.update(reason::RENAME_NEW_NAME, &[30, 31, 32]);
        // Both cannot be true, so one of them waits.
        assert!(test.updater.is_unsettled());
        assert_eq!(test.paths(), ["b", r"b\a", r"b\file"]);
        // The journal comes to the move that was missing.
        test.updater.records.put(30, ROOT_RECORD, "a", true);
        test.update(reason::RENAME_NEW_NAME, &[30]);
        assert!(!test.updater.is_unsettled());
        assert_eq!(test.paths(), ["a", r"a\b", r"a\b\file"]);
    }

    #[test]
    fn a_file_that_cannot_be_read_is_given_up_after_a_while() {
        let mut test = Small::new(&[(30, ROOT_RECORD, "a", false)]);
        test.updater.records.put(30, ROOT_RECORD, "new name", false);
        test.updater.records.broken = Some(30);
        test.update(reason::RENAME_NEW_NAME, &[30]);
        for _ in 1..ATTEMPTS {
            assert!(test.updater.is_unsettled() && test.unreadable().is_empty());
            assert_eq!(test.index.read(|index| index.meta.journal.unwrap().next_usn), 0);
            test.update(0, &[]);
        }
        assert!(!test.updater.is_unsettled());
        assert_eq!((test.paths(), test.unreadable()), (vec!["a".to_string()], vec![Some(30)]));
        // Until something happens to it again.
        test.updater.records.broken = None;
        test.update(reason::DATA_EXTEND, &[30]);
        assert_eq!((test.paths(), test.unreadable()), (vec!["new name".to_string()], vec![]));
    }

    const CLUSTER: u64 = 77;

    /// The records of a file with more names than fit into one of them. The first name is `a`.
    fn put_with_many_names(table: &mut Table, names: &[&str]) {
        let [root, file] = [ROOT_RECORD, 30].map(|number| Reference { number: number.into(), sequence: 1 });
        // The first record has no room for the other names, for the contents, and for the list of all that.
        let list = 32 * (1 + names.len() as u64 + 1);
        let mut record = RecordWriter::new(Layout::default().record_size, 30, 1, true, false, None);
        record.resident(STANDARD_INFORMATION, None, &standard_information(0, 0, 256));
        record.non_resident(ATTRIBUTE_LIST, 0, list, &[Run { start: Some(CLUSTER), clusters: 1 }]);
        record.resident(FILE_NAME, None, &file_name(root, "a", 1));
        let new = |number| RecordWriter::new(Layout::default().record_size, number, 1, true, false, Some(file));
        // Two names in each of the other records.
        for (number, names) in (32..).zip(names.chunks(2)) {
            let mut others = new(number);
            names.iter().for_each(|name| others.resident(FILE_NAME, None, &file_name(root, name, 1)));
            table.records.insert(number, others.finish());
        }
        let mut contents = new(31);
        contents.non_resident(DATA, 0, 5_000, &[Run { start: Some(9), clusters: 2 }]);
        table.records.extend([(30, record.finish()), (31, contents.finish())]);
    }

    /// The disk catches up with so many further names. Behind the new list, something is left of the old one.
    fn write_list(table: &mut Table, names: u32) {
        let others = (0..names).map(|number| (FILE_NAME, 32 + number / 2));
        let list = [(FILE_NAME, 30)].into_iter().chain(others).chain([(DATA, 31)]);
        let list: Vec<u8> = list.flat_map(|(kind, number)| list_entry(kind, 0, number.into(), 1)).collect();
        table.disk.entry(CLUSTER).or_insert_with(|| vec![0; 4096])[..list.len()].copy_from_slice(&list);
    }

    impl Small {
        fn sizes(&self) -> HashSet<u64> {
            self.index.read(|index| index.entries().map(|entry| index.size(entry)).collect())
        }
    }

    /// Here, one of three names has just been removed. The old list, which is still on the disk, is
    /// longer than the new one, so its end is cut off.
    #[test]
    fn a_file_keeps_its_size_when_one_of_its_many_names_is_removed() {
        let mut test = Small::new(&[(30, ROOT_RECORD, "a", false)]);
        put_with_many_names(&mut test.updater.records, &["b", "c"]);
        write_list(&mut test.updater.records, 2);
        test.update(reason::HARD_LINK_CHANGE, &[30]);
        assert_eq!((test.paths(), test.sizes()), (["a", "b", "c"].map(String::from).into(), [5_000].into()));

        put_with_many_names(&mut test.updater.records, &["b"]);
        test.update(reason::HARD_LINK_CHANGE, &[30]);
        assert_eq!(test.sizes(), [5_000].into());
        write_list(&mut test.updater.records, 1);
        while test.updater.is_unsettled() {
            test.update(0, &[]);
        }
        assert_eq!((test.paths(), test.sizes()), (["a", "b"].map(String::from).into(), [5_000].into()));
    }

    /// While a drive is busy, updates follow each other every 10 to 20 milliseconds, so many attempts
    /// are over long before Windows has written the list to the disk.
    #[test]
    fn a_file_is_not_given_up_before_the_disk_can_have_caught_up() {
        let mut test = Small::new(&[(30, ROOT_RECORD, "a", false)]);
        (test.updater.pause, test.updater.lag) = (PAUSE, LAG);
        // The file has just outgrown its record, so there is nothing on the disk yet.
        put_with_many_names(&mut test.updater.records, &["b"]);
        test.updater.records.disk.insert(CLUSTER, vec![0; 4096]);
        let started = Instant::now();
        test.update(reason::HARD_LINK_CHANGE, &[30]);
        // Other files change meanwhile.
        (0..ATTEMPTS).for_each(|_| test.update(reason::DATA_EXTEND, &[40]));
        assert!(started.elapsed() < Duration::from_secs(1) && test.updater.is_unsettled());

        write_list(&mut test.updater.records, 1);
        while !test.updater.is_due() {
            std::thread::sleep(Duration::from_millis(1));
        }
        test.update(reason::DATA_EXTEND, &[40]);
        assert_eq!((test.paths(), test.unreadable()), (["a", "b"].map(String::from).into(), vec![]));
        assert!(!test.updater.is_unsettled());
    }

    #[test]
    fn a_file_is_given_up_some_time_after_its_last_change() {
        const LAG: Duration = Duration::from_millis(100);
        let test = |lag| {
            let mut test = Small::new(&[(30, ROOT_RECORD, "a", false)]);
            test.updater.lag = lag;
            test.updater.records.broken = Some(30);
            test
        };
        // Many attempts are no reason by themselves.
        let mut calm = test(Duration::from_secs(3_600));
        (0..2 * ATTEMPTS).for_each(|_| calm.update(reason::DATA_EXTEND, &[30]));
        assert!(calm.updater.is_unsettled() && calm.unreadable().is_empty());
        // It changes twice, and then nothing happens to it any more.
        let mut calm = test(LAG);
        let first_change = Instant::now();
        calm.update(reason::DATA_EXTEND, &[30]);
        std::thread::sleep(LAG / 2);
        let last_change = Instant::now();
        calm.update(reason::DATA_EXTEND, &[30]);
        while calm.updater.is_unsettled() {
            calm.update(0, &[]);
        }
        // On a busy PC this can take so long that the rule below applies.
        let took = (first_change.elapsed(), last_change.elapsed());
        assert!(took.1 >= LAG || took.0 >= LAG * MOST_LAGS, "{took:?}");
        assert_eq!(calm.unreadable(), [Some(30)]);
        // It changes all the time. The place in the journal cannot wait for ever.
        let mut busy = test(LAG);
        let started = Instant::now();
        while busy.unreadable().is_empty() {
            busy.update(reason::DATA_EXTEND, &[30]);
        }
        assert!(started.elapsed() >= LAG * MOST_LAGS, "{:?}", started.elapsed());
    }

    /// Windows knows the names long before they are on the disk.
    #[test]
    fn many_names_are_found_at_once() {
        let mut test = Small::new(&[(30, ROOT_RECORD, "a", false)]);
        test.updater.lag = LAG;
        put_with_many_names(&mut test.updater.records, &["b", "c", "d"]);
        test.updater.records.disk.insert(CLUSTER, vec![0; 4096]);
        test.updater.records.links.insert(30, (7_000, vec!["a", "b", "c", "ж"]));
        test.update(reason::HARD_LINK_CHANGE, &[30]);
        assert_eq!((test.paths(), test.sizes()), (["a", "b", "c", "ж"].map(String::from).into(), [7_000].into()));
        assert!(!test.updater.is_unsettled() && test.updater.unsure.is_empty());
    }

    /// The list on the disk can be old, and fit together with the records all the same.
    #[test]
    fn a_name_that_is_not_on_the_list_yet_is_found_a_little_later() {
        let mut test = Small::new(&[(30, ROOT_RECORD, "a", false)]);
        let position = |test: &Small| test.index.read(|index| index.meta.journal.unwrap().next_usn);
        // What is on the disk is a list from when the file had these names. In the meantime it had one less,
        // and the list was written: its last lines are still there twice.
        put_with_many_names(&mut test.updater.records, &["b", "c"]);
        write_list(&mut test.updater.records, 3);
        write_list(&mut test.updater.records, 2);
        put_with_many_names(&mut test.updater.records, &["b", "c", "d"]);
        // Long enough for a PC that is busy with other tests.
        test.updater.lag = Duration::from_millis(500);
        test.update(reason::HARD_LINK_CHANGE, &[30]);
        assert_eq!((test.paths(), test.unreadable()), (["a", "b", "c"].map(String::from).into(), vec![]));
        assert!(!test.updater.is_unsettled() && !test.updater.is_due());
        // Should the program end now, this comes up again, although the date of the folder is settled.
        assert!(!test.updater.check_dates(&test.index, None, PATIENCE, &mut Log::default()));
        assert_eq!((test.updater.first_date, position(&test)), (None, 0));

        // It is mentioned again before the disk has caught up, so one look is not enough.
        std::thread::sleep(Duration::from_millis(50));
        test.update(reason::DATA_EXTEND, &[30]);
        let mut looks = 0;
        while !test.updater.unsure.is_empty() {
            std::thread::sleep(Duration::from_millis(1));
            if test.updater.is_due() {
                looks += 1;
                if looks == 2 {
                    write_list(&mut test.updater.records, 3);
                }
                test.update(0, &[]);
            }
        }
        assert_eq!((looks, test.paths(), position(&test)), (2, ["a", "b", "c", "d"].map(String::from).into(), 1));
    }

    /// Folders are dealt with a thousand at a time. The outer one of two that cannot be emptied goes
    /// with the first thousand and takes the inner one along, whose turn comes later.
    #[test]
    fn a_folder_that_went_with_the_one_around_it_is_not_removed_again() {
        const OUTER: u32 = 5_000;
        let others: Vec<(u32, String)> = (100..1_100).map(|number| (number, format!("other {number}"))).collect();
        let mut rows = vec![(OUTER, ROOT_RECORD, "outer", true), (30, OUTER, "inner", true), (31, 30, "file", false)];
        rows.extend(others.iter().map(|(number, name)| (*number, ROOT_RECORD, name.as_str(), true)));
        let mut test = Small::new(&rows);
        test.updater.records.records.clear();
        test.updater.records.broken = Some(31);
        test.update(reason::DATA_EXTEND, &[31]);
        test.update(reason::FILE_DELETE, &[30, OUTER]);
        while test.updater.again.get(&OUTER).is_some_and(|again| again.attempts + 1 < ATTEMPTS) {
            test.update(0, &[]);
        }
        // Many other folders are deleted at that moment.
        let numbers: Vec<u32> = others.iter().map(|(number, _)| *number).collect();
        test.update(reason::FILE_DELETE, &numbers);
        assert_eq!(test.paths(), [""; 0]);
    }

    #[test]
    fn a_slow_disk_is_read_a_little_at_a_time() {
        let mut test = Small::new(&[(30, ROOT_RECORD, "folder", true)]);
        let files = 100..140;
        files.clone().for_each(|number| test.updater.records.put(number, 31, &format!("{number}"), false));
        test.updater.records.put(31, 30, "new folder", true);
        test.updater.records.broken = Some(100);
        // Long enough for a PC that is busy with other tests.
        (test.updater.records.delay, test.updater.reading) = (Duration::from_millis(15), Duration::from_millis(150));
        let numbers: Vec<u32> = files.clone().collect();
        test.update(reason::FILE_CREATE, &numbers);
        // The first files are there, together with the folder they are in.
        let found = test.paths().len();
        assert!((3..=22).contains(&found), "{found}: {:?}", test.paths());
        assert!(test.updater.has_unread() && test.updater.records.read.len() <= 22);
        let mut updates = 1;
        while test.updater.has_unread() {
            test.update(0, &[]);
            updates += 1;
        }
        assert!((3..=40).contains(&updates), "{updates}");
        // All others come before another attempt with the one that failed, for which there may be no time left.
        assert_eq!(test.paths().len(), 2 + files.len() - 1);
        test.update(0, &[]);
        let read = &test.updater.records.read;
        let again = (0..read.len()).filter(|at| read[*at] == 100).nth(1).unwrap();
        assert!(again >= files.len(), "{again}: {read:?}");
        assert_eq!(test.updater.again.keys().collect::<Vec<_>>(), [&100]);

        // Even without any time, there is some progress.
        test.updater.reading = Duration::ZERO;
        test.updater.records.broken = None;
        test.update(reason::FILE_CREATE, &[100, 101, 102]);
        while test.updater.is_unsettled() {
            test.update(0, &[]);
        }
        assert_eq!(test.paths().len(), 2 + files.len());
    }

    #[test]
    fn what_was_moved_out_of_a_deleted_folder_stays_however_long_it_takes() {
        let mut test = Small::new(&[(30, ROOT_RECORD, "old", true), (200, 30, "moved", true), (201, 200, "inside", false)]);
        // One file at a time, and the folder that was moved comes last.
        test.updater.reading = Duration::ZERO;
        let files: Vec<u32> = (100..100 + 3 * u32::from(ATTEMPTS)).chain([200]).collect();
        files.iter().for_each(|number| test.updater.records.put(*number, ROOT_RECORD, &format!("{number}"), *number == 200));
        test.updater.records.records.remove(&30);
        test.update(reason::RENAME_NEW_NAME, &files);
        test.update(reason::FILE_DELETE, &[30]);
        assert!(test.paths().contains(&r"old\moved\inside".to_string()));
        while test.updater.is_unsettled() {
            test.update(0, &[]);
        }
        // The journal does not mention what is inside the folder.
        assert!(test.paths().contains(&r"200\inside".to_string()), "{:?}", test.paths());
        assert_eq!((test.paths().len(), test.unreadable()), (files.len() + 1, vec![]));
    }

    #[test]
    fn what_a_scan_could_not_read_is_looked_at_again() {
        let mut test = Small::new(&[(30, ROOT_RECORD, "a", false)]);
        test.updater.records.put(31, ROOT_RECORD, "b", false);
        test.index.write(|index| {
            index.meta.unreadable = [None, Some(31)].map(|record| Unreadable { path: String::new(), reason: String::new(), record }).into();
        });
        test.updater.check_unreadable(&test.index);
        test.update(0, &[]);
        assert_eq!((test.paths(), test.unreadable()), (vec!["a".to_string(), "b".to_string()], vec![None]));
    }

    #[test]
    fn a_deleted_tree_is_gone_at_once() {
        // The outer folders have the higher numbers.
        let mut test = Small::new(&[(33, ROOT_RECORD, "a", true), (32, 33, "b", true), (31, 32, "c", true), (30, 31, "file", false)]);
        test.updater.records.records.clear();
        test.update(reason::FILE_DELETE, &[30, 31, 32, 33]);
        assert_eq!(test.paths(), [""; 0]);
        assert!(!test.updater.is_unsettled());
    }

    #[test]
    fn a_calm_volume_is_followed() {
        for seed in 0..60 {
            Trial { seed, changes: 0, failures: 0, crashes: false, is_lazy: seed % 3 == 2 }.run();
        }
    }

    /// What `rsk index` does: one scan, and then the journal once.
    #[test]
    fn a_single_scan_is_exact_even_if_the_volume_changes_meanwhile() {
        let (mut wrong, mut lost) = (0, 0);
        for seed in 0..200 {
            let volume = RefCell::new(Volume::new(seed));
            (0..400).for_each(|_| volume.borrow_mut().change());
            volume.borrow_mut().settle();
            let mut position = volume.borrow().journal.len();
            let mut live = Live::new(&volume, 3 + seed as usize % 20, 0, seed);
            let index = Shared::new(index_of(&live.image(), position as i64));
            wrong += u32::from(index.read(listing) != volume.borrow().listing());
            lost += u32::from(index.read(|index| !index.meta.unreadable.is_empty()));
            // Things go on changing for a while, also while the journal is read.
            let mut looks = 0;
            let next = || {
                looks += 1;
                if looks < 4 {
                    (0..5).for_each(|_| volume.borrow_mut().change());
                }
                let mut changes = Changes::default();
                let end = volume.borrow().journal.len().min(position + 40);
                volume.borrow().journal[position..end].iter().for_each(|change| changes.add(change));
                position = end;
                Ok((changes, end as i64, end < volume.borrow().journal.len()))
            };
            live.changes = 0;
            let time = Updater::new(live).catch_up(&index, next, Duration::from_secs(60), || false);
            assert!(time.is_some(), "seed {seed}");
            let index = index.lock();
            assert_eq!(index.meta.unreadable, [], "seed {seed}");
            assert_eq!(listing(&index), volume.borrow().listing(), "seed {seed}");
            // Files with a long list of parts come up again, in case that was not on the disk yet.
            assert!(index.meta.journal.unwrap().next_usn <= volume.borrow().journal.len() as i64);
        }
        // What this is about: files that are out of date or missing, and others whose folder is.
        assert!(wrong > 150 && lost > 20, "only {wrong} scans were wrong and {lost} lost files, so this tests little");
    }

    #[test]
    fn catching_up_after_a_scan_does_not_take_for_ever() {
        let lost = |number| Unreadable { path: "before".into(), reason: String::new(), record: Some(number) };
        let test = || {
            let mut test = Small::new(&[(30, ROOT_RECORD, "a", false)]);
            test.updater.records.put(32, ROOT_RECORD, "b", false);
            test.updater.records.broken = Some(31);
            test.index.write(|index| index.meta.unreadable = [31, 32].map(lost).into());
            test
        };
        let nothing_new = || Ok((Changes::default(), 7, false));
        let unreadable = |index: &Shared| index.read(|index| index.meta.unreadable.clone());
        let position = |index: &Shared| index.read(|index| index.meta.journal.unwrap().next_usn);

        // What stays unreadable is given up soon, and everything else is there.
        let Small { index, updater } = test();
        let started = Instant::now();
        assert!(updater.catch_up(&index, nothing_new, Duration::from_secs(60), || false).is_some());
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        assert_eq!((unreadable(&index), index.read(VolumeIndex::len), position(&index)), (vec![lost(31)], 3, 7));

        // Without enough time, or without a journal, nothing is claimed that is not so.
        for (limit, is_stopped) in [(Duration::ZERO, false), (Duration::from_secs(60), true)] {
            let Small { index, updater } = test();
            assert_eq!(updater.catch_up(&index, nothing_new, limit, || is_stopped), None);
            assert_eq!((unreadable(&index), position(&index)), (vec![lost(31), lost(32)], 0));
        }
        let Small { index, updater } = test();
        let gap = || Err(std::io::Error::from_raw_os_error(1181));
        assert_eq!(updater.catch_up(&index, gap, Duration::from_secs(60), || false), None);
        assert_eq!(position(&index), 0);

        // The drive is pulled out.
        let Small { index, updater } = test();
        let (started, gone) = (Instant::now(), || Err(std::io::Error::from_raw_os_error(1167)));
        assert_eq!(updater.catch_up(&index, gone, Duration::from_secs(60), || false), None);
        assert!(started.elapsed() < Duration::from_millis(250), "{:?}", started.elapsed());
    }

    #[test]
    fn a_volume_that_changes_while_it_is_read_is_followed() {
        for seed in 0..300 {
            Trial { seed, changes: 4 + seed as usize % 40, failures: 0, crashes: false, is_lazy: seed % 2 == 0 }.run();
        }
    }

    #[test]
    #[ignore = "takes about a minute"]
    fn thousands_of_volumes_are_followed() {
        // Another number gives other volumes.
        let first = std::env::var("RUSTYSEEK_SEED").map_or(1_000, |seed| seed.parse().unwrap());
        (first..first + 30_000).into_par_iter().for_each(|seed| {
            let (changes, failures) = (3 + seed as usize % 50, [0, 15][seed as usize % 2]);
            Trial { seed, changes, failures, crashes: seed % 3 == 0, is_lazy: seed % 4 >= 2 }.run();
        });
    }

    #[test]
    fn a_crash_costs_nothing() {
        for seed in 0..200 {
            Trial { seed, changes: 10 + seed as usize % 20, failures: 0, crashes: true, is_lazy: seed % 2 == 0 }.run();
        }
    }

    #[test]
    fn reads_that_fail_are_made_up_for() {
        for seed in 0..200 {
            Trial { seed, changes: 10 + seed as usize % 20, failures: 25, crashes: seed % 2 == 0, is_lazy: seed % 4 >= 2 }.run();
        }
    }

    /// A record that only holds a part of a file says nothing by itself. The file has to be looked at.
    #[test]
    fn a_part_that_a_scan_could_not_read_is_looked_at_again() {
        use rustyseek_ntfs::image::{ImageWriter, ROOT};

        let mut base = RecordWriter::new(1024, 30, 1, true, false, None);
        base.resident(STANDARD_INFORMATION, None, &standard_information(0, 0, 256));
        base.resident(ATTRIBUTE_LIST, None, &[list_entry(FILE_NAME, 0, 30, 1), list_entry(DATA, 0, 31, 1)].concat());
        base.resident(FILE_NAME, None, &file_name(ROOT, "big.iso", 1));
        let mut part = RecordWriter::new(1024, 31, 1, true, false, Some(Reference { number: 30, sequence: 1 }));
        part.non_resident(DATA, 0, 5_000_000, &[Run { start: Some(50), clusters: 1_221 }]);
        let (base, part) = (base.finish(), part.finish());

        // During the scan, the part is only half written.
        let mut writer = ImageWriter::new(std::io::Cursor::new(Vec::new()), 64, Layout::default()).unwrap();
        writer.put(30, &base).unwrap();
        writer.put(31, &[&part[..1022], &[0, 0]].concat()).unwrap();
        let index = Shared::new(index_of(&writer.finish().unwrap().into_inner(), 0));
        let state = |index: &Shared| {
            index.read(|index| {
                let files: Vec<_> = index.entries().map(|entry| (path(index, entry), index.size(entry))).collect();
                (files, index.meta.unreadable.iter().map(|item| item.record).collect::<Vec<_>>())
            })
        };
        assert!(state(&index).1.contains(&Some(31)), "{:?}", state(&index));

        // A moment later, it is complete.
        let table = Table { records: [(30, base), (31, part)].into(), ..Table::default() };
        let mut updater = Updater { pause: Duration::ZERO, ..Updater::new(table) };
        updater.check_unreadable(&index);
        for _ in 0..ATTEMPTS {
            updater.update(&index, Changes::default(), 0, &mut Log::default()).unwrap();
        }
        assert_eq!(state(&index), (vec![("X:\\big.iso".to_string(), 5_000_000)], vec![]));
    }
}
