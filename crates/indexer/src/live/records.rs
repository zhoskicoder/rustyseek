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

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use rustyseek_core::time::filetime_to_unix;
use rustyseek_core::{DirId, Editor, EntryId, Facts, Refused, Unreadable, VolumeIndex, flag};
use rustyseek_ntfs::journal::{Change, reason};
use rustyseek_ntfs::record::Reference;

use super::{Log, Shared};
use crate::mft::{DELETED, EXTEND_RECORD, ROOT_RECORD, Records, State, key, look_up};

/// How many updates try to bring a file up to date before giving up.
const ATTEMPTS: u8 = 20;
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
    /// Files to look at again with the next update, and how many attempts there have been.
    again: BTreeMap<u32, u8>,
    /// Folders whose date has to be checked, and which of them it is time for.
    dates: BTreeMap<u32, Unchecked>,
    due: Vec<u32>,
    next_round: Option<Instant>,
    /// Up to here, everything in the journal has been dealt with, except for `again` and `dates`.
    position: Option<i64>,
    /// A place in the journal before everything that `dates` is about.
    first_date: Option<i64>,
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
        let (again, dates, due) = (BTreeMap::new(), BTreeMap::new(), Vec::new());
        Self { records, again, dates, due, next_round: None, position: None, first_date: None }
    }

    /// Looks again at everything a scan could not read or place, because it may just have been
    /// changing at that moment.
    pub fn check_unreadable(&mut self, index: &Shared) {
        index.read(|index| self.again.extend(index.meta.unreadable.iter().filter_map(|item| Some((item.record?, 0)))));
    }

    /// Whether some files are not up to date yet and another update should follow, even without
    /// new changes.
    pub fn is_unsettled(&self) -> bool {
        !self.again.is_empty()
    }

    /// Where to go on in the journal should the program end now. Whatever is not finished yet
    /// comes up again then, which does no harm.
    fn store_position(&self, index: &mut VolumeIndex) {
        if self.again.is_empty()
            && let (Some(journal), Some(position)) = (&mut index.meta.journal, self.position)
        {
            journal.next_usn = self.first_date.unwrap_or(position);
        }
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

        let attempts = std::mem::take(&mut self.again);
        let mut work = Work::default();
        let mut wanted: BTreeSet<u32> = attempts.keys().chain(changes.folders.keys()).copied().collect();
        for (number, mention) in &changes.files {
            // If the number is in use again, the journal will come to that.
            if mention.is_deleted {
                wanted.remove(number);
                work.gone.insert(*number);
            } else {
                wanted.insert(*number);
            }
        }
        // In ascending order, because neighbours are close together on the disk.
        while !wanted.is_empty() {
            wanted.iter().for_each(|number| work.read(&mut self.records, *number));
            wanted = index.read(|index| work.missing(index));
        }

        let Work { states, gone, postponed } = work;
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
        let is_last = |number: u32| attempts.get(&number).is_some_and(|made| made + 1 >= ATTEMPTS);
        placer.remove_folders(index, is_last);

        // What could not be done now is tried again a few times and then reported.
        let postponed = placer.postponed;
        let mut failed = Vec::new();
        for (number, why) in &postponed {
            match attempts.get(number).map_or(1, |made| made + 1) {
                made if made < ATTEMPTS => drop(self.again.insert(*number, made)),
                _ => failed.push((*number, why)),
            }
        }
        index.write(|index| {
            self.store_position(index);
            let is_settled = |number: &u32| (states.contains_key(number) || gone.contains(number)) && !postponed.contains_key(number);
            index.meta.unreadable.retain(|item| !item.record.is_some_and(|number| is_settled(&number)));
            for (number, why) in failed {
                if !index.meta.unreadable.iter().any(|item| item.record == Some(number)) {
                    let path = format!("{} file record {number}", index.meta.mount);
                    index.meta.unreadable.push(Unreadable { path, reason: why.clone(), record: Some(number) });
                }
            }
        });
        Ok(())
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
}

impl Work {
    fn read(&mut self, records: &mut impl Records, number: u32) {
        match look_up(records, number) {
            Ok(Some(state)) => drop(self.states.insert(number, state)),
            Ok(None) => drop(self.gone.insert(number)),
            Err(error) => drop(self.postponed.insert(number, error.to_string())),
        }
    }

    /// Folders that files are in now, but that the index does not have.
    fn missing(&self, index: &VolumeIndex) -> BTreeSet<u32> {
        let is_known = |number: &u32| self.states.contains_key(number) || self.gone.contains(number) || self.postponed.contains_key(number);
        let folders = self.states.values().flat_map(|state| &state.names).map(|(folder, _)| folder.number);
        let is_missing = |number: &u32| !is_known(number) && index.find_folder(*number).is_none();
        folders.filter(|number| !matches!(*number, ROOT_RECORD | EXTEND_RECORD) && is_missing(number)).collect()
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
            for number in left.iter().filter_map(|entry| index.record(*entry)) {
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
    use rustyseek_ntfs::image::{Layout, RecordWriter, file_name, standard_information};
    use rustyseek_ntfs::record::{FILE_NAME, Reference, STANDARD_INFORMATION};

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
    }

    impl Trial {
        /// Follows a volume for a while and compares the result with the volume.
        fn run(&self) -> (u32, usize) {
            let context = format!("seed {}, changes {}, failures {}, crashes {}", self.seed, self.changes, self.failures, self.crashes);
            let volume = RefCell::new(Volume::new(self.seed));
            (0..400).for_each(|_| volume.borrow_mut().change());
            volume.borrow_mut().settle();
            let mut position = volume.borrow().journal.len();
            let mut saved = None;
            let mut live = Live::new(&volume, self.changes, 0, self.seed);
            let index = Shared::new(index_of(&live.image(), position as i64));
            live.failures = self.failures;
            let mut updater = Updater::new(live);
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
                    updater = Updater::new(updater.records);
                }
                let end = position + random.below(volume.borrow().journal.len() - position + 1);
                feed(&mut updater, &mut position, end);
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
            let is_calm = self.changes == 0 && self.failures == 0;
            assert!(!is_calm || !updater.is_unsettled(), "{context}: more work than necessary");
            for _ in 0..ATTEMPTS {
                if updater.is_unsettled() {
                    feed(&mut updater, &mut position, end);
                }
            }
            assert!(!updater.is_unsettled(), "{context}: {:?}", updater.again);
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

    /// What NTFS says about a few files. Numbers that are not in here belong to no file.
    #[derive(Default)]
    struct Table {
        records: BTreeMap<u32, Vec<u8>>,
        broken: Option<u32>,
        /// Dates of folders in seconds since 1970, and which folders were asked for theirs.
        dates: BTreeMap<u32, u64>,
        asked: Vec<u32>,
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
            if self.broken == Some(number) { Err(Error::Damaged("a test")) } else { Ok(self.records.get(&number).cloned()) }
        }

        fn clusters(&mut self, _: u64, _: u64) -> Result<Vec<u8>, Error> {
            Err(Error::Damaged("not in this test"))
        }

        fn folder_date(&mut self, folder: Reference) -> Result<Option<u64>, Error> {
            let number = folder.number as u32;
            self.asked.push(number);
            if self.broken == Some(number) {
                return Err(Error::Damaged("a test"));
            }
            Ok(self.dates.get(&number).map(|seconds| 116_444_736_000_000_000 + seconds * 10_000_000))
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
            Self { index: Shared::new(index), updater: Updater::new(table) }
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
            Trial { seed, changes: 0, failures: 0, crashes: false }.run();
        }
    }

    #[test]
    fn a_volume_that_changes_while_it_is_read_is_followed() {
        for seed in 0..300 {
            Trial { seed, changes: 4 + seed as usize % 40, failures: 0, crashes: false }.run();
        }
    }

    #[test]
    #[ignore = "takes about a minute"]
    fn thousands_of_volumes_are_followed() {
        // Another number gives other volumes.
        let first = std::env::var("RUSTYSEEK_SEED").map_or(1_000, |seed| seed.parse().unwrap());
        (first..first + 30_000).into_par_iter().for_each(|seed| {
            let (changes, failures) = (3 + seed as usize % 50, [0, 15][seed as usize % 2]);
            Trial { seed, changes, failures, crashes: seed % 3 == 0 }.run();
        });
    }

    #[test]
    fn a_crash_costs_nothing() {
        for seed in 0..200 {
            Trial { seed, changes: 10 + seed as usize % 20, failures: 0, crashes: true }.run();
        }
    }

    #[test]
    fn reads_that_fail_are_made_up_for() {
        for seed in 0..200 {
            Trial { seed, changes: 10 + seed as usize % 20, failures: 25, crashes: seed % 2 == 0 }.run();
        }
    }
}
