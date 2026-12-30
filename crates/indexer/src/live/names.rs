//! Brings an index up to date with news about paths, which is all that Windows offers for drives
//! without a change journal.
//!
//! What has been removed or renamed is taken out of the index in the order of the news. Everything
//! else only tells where to look: what is there now replaces what the index knew, and a folder that
//! the index does not have is read with everything in it. So it does no harm that the drive is
//! already further on than the news, because there will be more of them.
//!
//! Windows refuses to rename a folder, or to use it exclusively, while somebody else has anything in
//! it open. Many programs make a folder, fill it and rename it at once. So nobody looks into a folder
//! that is new at its place before it has calmed down. If it was at another place before, the index
//! shows what was in it there, until it knows better.
//!
//! If something gets another name in the same folder, Windows reports the old one and the new one
//! together. If it goes to another folder, it is removed here and added there, and that can be read
//! in two parts. So what is in a folder is kept for a moment when the folder is said to be gone.
//!
//! A folder that is not there any more has usually been renamed, and the news about that follow at
//! once. But not always: a ReFS drive says nothing if a program removes a folder by the handle with
//! which it has listed what is in it, as all programs do that use the standard library of Rust. So a
//! folder is looked at when it was not found, or when something in it was removed, but not before
//! things have calmed down. If nobody has said by then where it is, it has gone.
//!
//! ReFS also says nothing about something that is deleted while somebody else has it open, and that
//! can be the virus scanner. But it reports the folder around it as soon as anybody has opened that. So
//! on such a drive, folders in which something has happened are compared with the index.
//!
//! Windows may report a path by the short 8.3 names of files and folders, which the index does not
//! know. The long name can be looked up as long as the short one exists, but by then it can belong
//! to something else. So whatever was taken out by a short name is looked at again.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rayon::ThreadPool;
use rustyseek_core::time::filetime_to_unix;
use rustyseek_core::{DirId, Editor, EntryId, Facts, Refused, VolumeIndex, VolumeMeta, flag, name};
use rustyseek_win::{Action, Event, Found, News};

use super::{Happened, Log, Shared};
use crate::Progress;
use crate::folders::{flags_of, inside, may_enter, scan_with};

/// News or entries dealt with before searches get a turn.
const SLICE: usize = 1_000;
/// From this many paths in one folder on, listing the folder is quicker than asking for each.
const MANY: usize = 32;
/// New folders are read by this many threads.
const THREADS: usize = 4;
/// A new folder is read when nothing has happened in it for this long,
const CALM: Duration = Duration::from_millis(if cfg!(test) { 200 } else { 1_000 });
/// or this long after it has turned up if things do not calm down.
const PATIENCE: Duration = Duration::from_secs(10);
/// How long a folder is kept that has been removed, because it may turn up at another place. Mostly
/// that is reported in less than a millisecond, but on a busy FAT32 drive it took up to 122.
const GRACE: Duration = Duration::from_millis(200);
const BACKSLASH: u8 = b'\\';

/// A path below the root of the drive, as WTF-8 with backslashes.
type Relative = Vec<u8>;

pub struct Updater {
    root: PathBuf,
    /// Paths to look at, by their lower-case form. This order puts folders before their contents.
    touched: BTreeMap<Vec<u8>, Relative>,
    /// Folders in the index that have to be read, because what is in them is not known or not certain.
    /// By their lower-case form. None of them is inside another one.
    unread: BTreeMap<Vec<u8>, Unread>,
    /// Folders that may have gone, or lost something, although nobody has said so. By their lower-case
    /// form.
    doubtful: BTreeMap<Vec<u8>, Doubtful>,
    /// Whether Windows does not report everything that happens on this drive.
    pub(super) has_silent_changes: bool,
    /// See [`CALM`] and [`GRACE`].
    pub(super) calm: Duration,
    grace: Duration,
    /// Folders in which something was removed by a short name, and those names.
    unclear: BTreeMap<Vec<u8>, (Relative, Vec<Vec<u8>>)>,
    /// Something that has just gone from its place, until it is known where to.
    leaving: Option<Leaving>,
    /// The old path of something that is being renamed, but not in the index any more.
    renamed_from: Option<String>,
    /// Old paths by the lower-case form of the new ones, to describe what has happened.
    renamed: BTreeMap<Vec<u8>, String>,
    /// For reading new folders.
    pool: Option<ThreadPool>,
    /// Reading ends at once when one of these is set.
    stop: Vec<Arc<Event>>,
}

/// A folder that has to be read.
struct Unread {
    path: Relative,
    /// The index has its contents, but some of it can be out of date.
    is_known: bool,
    /// When it turned up, and when something last happened in it.
    first: Instant,
    last: Instant,
}

/// See [`Updater::doubtful`].
struct Doubtful {
    path: Relative,
    /// When this came up, and when it did so last.
    first: Instant,
    last: Instant,
}

/// See [`Updater::leaving`].
struct Leaving {
    path: Relative,
    /// Otherwise it has been removed, and may turn up in another folder.
    is_renamed: bool,
    /// Whoever deletes a folder has to empty it first. So one that is full has gone somewhere else.
    is_full: bool,
    since: Instant,
}

/// A path from the news, by long names as far as they are known.
struct Reported {
    long: Relative,
    /// The folder was reported by a short name, which could belong to another folder by now.
    is_guess: bool,
}

/// What was found at a path.
enum Look {
    Is(Found),
    Missing,
    /// It could not be looked at, so the index keeps what it has.
    Unknown,
}

fn folded(path: &[u8]) -> Vec<u8> {
    let mut folded = path.to_vec();
    name::fold(&mut folded);
    folded
}

/// Whether Windows could have made up this name for programs that need short ones, as in
/// `PROGRA~1` or `LETTER~2.DOC`.
fn can_be_short(name: &[u8]) -> bool {
    let (base, extension) = name.split_at(name.iter().rposition(|byte| *byte == b'.').unwrap_or(name.len()));
    let Some(tilde) = base.iter().rposition(|byte| *byte == b'~') else { return false };
    let number = &base[tilde + 1..];
    let length = |text: &[u8]| text.iter().filter(|byte| **byte & 0xC0 != 0x80).count();
    // With the dot, an extension has up to four characters.
    !number.is_empty() && number.iter().all(u8::is_ascii_digit) && length(base) <= 8 && length(extension) <= 4
}

/// Whether something with this long name could have had this short one. Goes by the first letter,
/// because the rest can be a checksum.
fn can_stand_for(short: &[u8], long: &[u8]) -> bool {
    let first = long.iter().find(|byte| !b" .".contains(byte));
    let Some(first) = first.filter(|first| first.is_ascii_alphanumeric()) else { return true };
    short.first().is_some_and(|short| short.eq_ignore_ascii_case(first))
}

/// The folder and the name.
fn split(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|byte| *byte == BACKSLASH) {
        Some(at) => (&path[..at], &path[at + 1..]),
        None => (&[], path),
    }
}

fn push(path: &mut Relative, name: &[u8]) {
    if !path.is_empty() {
        path.push(BACKSLASH);
    }
    path.extend(name);
}

fn join(folder: &[u8], name: &[u8]) -> Relative {
    let mut path = folder.to_vec();
    push(&mut path, name);
    path
}

/// The path itself and all folders around it, but not the root of the drive.
fn upwards(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::successors(Some(path), |path| Some(split(path).0).filter(|parent| !parent.is_empty()))
}

fn wtf8(units: &[u16]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(units.len());
    name::push_utf16(&mut bytes, units.iter().copied());
    bytes
}

fn facts(found: &Found) -> Facts {
    let flags = flags_of(found.attributes);
    let size = if flags & flag::DIR != 0 { 0 } else { found.size };
    Facts { size, modified: filetime_to_unix(found.modified), flags, security: 0 }
}

/// The folder at a path, if the index has it.
fn find_folder(index: &VolumeIndex, path: &[u8]) -> Option<DirId> {
    if path.is_empty() {
        return Some(0);
    }
    path.split(|byte| *byte == BACKSLASH).try_fold(0, |folder, part| index.find_name(folder, part).and_then(|entry| index.dir_of(entry)))
}

fn find(index: &VolumeIndex, path: &[u8]) -> Option<EntryId> {
    let (parent, last) = split(path);
    index.find_name(find_folder(index, parent)?, last)
}

impl Updater {
    /// `root` is the folder that the index begins with. When one of the events is set, a new folder
    /// is not read to the end.
    pub fn new(root: PathBuf, stop: Vec<Arc<Event>>) -> Self {
        Self {
            root,
            touched: BTreeMap::new(),
            unread: BTreeMap::new(),
            doubtful: BTreeMap::new(),
            has_silent_changes: false,
            calm: CALM,
            grace: GRACE,
            unclear: BTreeMap::new(),
            leaving: None,
            renamed_from: None,
            renamed: BTreeMap::new(),
            pool: rayon::ThreadPoolBuilder::new().num_threads(THREADS).build().ok(),
            stop,
        }
    }

    /// Whether everything noted so far has been dealt with.
    pub fn is_settled(&self) -> bool {
        self.has_looked() && self.unread.is_empty() && self.leaving.is_none()
    }

    /// The same without new folders that have not been read yet.
    fn has_looked(&self) -> bool {
        self.touched.is_empty() && self.unclear.is_empty()
    }

    /// Whether everything that has gone from its place according to the news so far has also gone from there in
    /// the index.
    pub fn knows_all_places(&self) -> bool {
        self.has_looked() && self.leaving.is_none()
    }

    /// Whether all folders that turned up before this moment have been read.
    pub fn has_read_until(&self, moment: Instant) -> bool {
        self.unread.values().all(|folder| folder.first > moment)
    }

    /// How long until there is something to do even without more news.
    pub fn rest(&self) -> Option<Duration> {
        let unread = self.unread.values().map(|folder| (folder.first, folder.last));
        let doubtful = self.doubtful.values().map(|folder| (folder.first, folder.last));
        let calm = unread.chain(doubtful).map(|(first, last)| self.calm_at(first, last));
        let next = calm.chain(self.leaving.as_ref().map(|leaving| leaving.since + self.grace)).min();
        next.map(|at| at.saturating_duration_since(Instant::now()))
    }

    /// When a folder may be looked at in which something has happened from `first` to `last`.
    fn calm_at(&self, first: Instant, last: Instant) -> Instant {
        (last + self.calm).min(first + PATIENCE)
    }

    fn touch(&mut self, path: Relative) {
        self.touched.insert(folded(&path), path);
    }

    /// If a path is in a folder that has to be read, lets that wait again and returns `true`.
    fn disturb(&mut self, path: &[u8]) -> bool {
        if self.unread.is_empty() {
            return false;
        }
        let path = folded(path);
        let around = upwards(split(&path).0).find(|folder| self.unread.contains_key(*folder));
        let folder = around.and_then(|folder| self.unread.get_mut(folder));
        folder.map(|folder| folder.last = Instant::now()).is_some()
    }

    /// Whether nobody may look into a folder yet, because it is new or in a new one.
    fn is_new(&self, folder: &[u8]) -> bool {
        upwards(folder).any(|folder| self.unread.get(folder).is_some_and(|folder| !folder.is_known))
    }

    /// Notes that a folder has to be read with everything in it.
    fn read_later(&mut self, path: &[u8], is_known: bool) {
        if self.disturb(path) {
            return;
        }
        let (now, key) = (Instant::now(), folded(path));
        self.forget_unread_below(&key);
        let folder = self.unread.entry(key).or_insert_with(|| Unread { path: path.to_vec(), is_known, first: now, last: now });
        folder.last = now;
        folder.is_known &= is_known;
    }

    /// Notes that a folder may have gone, or lost something. The one that everything is in is always
    /// there.
    fn doubt(&mut self, folder: &[u8]) {
        if !folder.is_empty() || self.has_silent_changes {
            let now = Instant::now();
            let new = || Doubtful { path: folder.to_vec(), first: now, last: now };
            self.doubtful.entry(folded(folder)).or_insert_with(new).last = now;
        }
    }

    fn forget_unread_below(&mut self, folder: &[u8]) {
        let [first, end] = [BACKSLASH, BACKSLASH + 1].map(|byte| [folder, &[byte]].concat());
        let below: Vec<Vec<u8>> = self.unread.range(first..end).map(|(key, _)| key.clone()).collect();
        below.iter().for_each(|key| drop(self.unread.remove(key)));
    }

    /// Forgets which folders have to be read or could not be read, here and in everything below.
    fn forget_folders(&mut self, editor: &mut Editor, entry: EntryId, path: &[u8]) {
        if editor.is_dir(entry) && !self.unread.is_empty() {
            let folder = folded(path);
            self.forget_unread_below(&folder);
            self.unread.remove(&folder);
        }
        if editor.is_dir(entry) && !editor.meta.unreadable.is_empty() {
            let folder = super::path(editor, entry);
            let is_inside = |path: &str| path.strip_prefix(&*folder).is_some_and(|rest| rest.is_empty() || rest.starts_with('\\'));
            editor.forget_unreadable(|item| is_inside(&item.path));
        }
    }

    /// Removes a file, or a folder with everything in it.
    fn remove(&mut self, editor: &mut Editor, entry: EntryId, path: &[u8]) {
        self.forget_folders(editor, entry, path);
        editor.remove(entry);
    }

    /// Nobody has said where it has gone.
    fn leave(&mut self, editor: &mut Editor, leaving: &Leaving, log: &mut Log) {
        if leaving.is_renamed {
            // ReFS only reports the old name if nothing but the capitals have changed. If the new one
            // is just late, something else can already have the old one.
            self.touch(leaving.path.clone());
            if leaving.is_full {
                self.read_later(&leaving.path, true);
            }
        } else {
            self.take_away(editor, leaving, log);
        }
    }

    fn take_away(&mut self, editor: &mut Editor, leaving: &Leaving, log: &mut Log) {
        let Some(entry) = find(editor, &leaving.path) else { return };
        if leaving.is_renamed {
            self.renamed_from = Some(super::path(editor, entry));
        } else {
            log.removed(editor, entry);
        }
        self.remove(editor, entry, &leaving.path);
    }

    /// Moves something to another place in the index, with everything in it. Returns `false` if it
    /// does not fit there.
    fn bring(&mut self, editor: &mut Editor, leaving: &Leaving, to: &[u8], log: &mut Log) -> bool {
        let (folder, name) = split(to);
        let (Some(entry), Some(dir)) = (find(editor, &leaving.path), find_folder(editor, folder)) else { return false };
        // What is there can be further on than the news. And under a short name it would stay for ever.
        if can_be_short(name) || editor.find_name(dir, name).is_some_and(|other| other != entry) {
            return false;
        }
        let before = log.before(editor, entry);
        let is_known = !self.is_new(&folded(&leaving.path));
        self.forget_folders(editor, entry, &leaving.path);
        let Ok(entry) = editor.relocate(entry, dir, name) else { return false };
        log.changed(editor, before, entry, false);
        // If nobody has looked into it so far, it can be a link.
        if editor.is_dir(entry) && (editor.flags(entry) & flag::REPARSE == 0 || !is_empty(editor, entry)) {
            self.read_later(to, is_known);
        }
        self.touch(to.to_vec());
        true
    }

    /// Takes out of the index what is no longer there, and notes where to look for the rest.
    pub fn note(&mut self, index: &Shared, news: &[News], log: &mut Log) {
        let mut long_folders = HashMap::new();
        for slice in news.chunks(SLICE) {
            // Finding out long names can take a while, so it happens before searches are held up.
            let paths: Vec<Reported> = slice.iter().map(|item| self.with_long_names(item, &mut long_folders)).collect();
            let is_reason = |action| action == Action::Removed || self.has_silent_changes && action != Action::Modified;
            let changed = slice.iter().zip(&paths).filter(|(item, _)| is_reason(item.action));
            let mut folders: Vec<&[u8]> = changed.map(|(_, path)| split(&path.long).0).collect();
            folders.dedup();
            folders.into_iter().for_each(|folder| self.doubt(folder));
            index.write(|index| {
                let mut editor = index.edit();
                for (item, path) in slice.iter().zip(paths) {
                    self.disturb(&path.long);
                    if let Some(leaving) = self.leaving.take() {
                        if leaving.turns_up(item.action, &path) {
                            if !path.is_guess && self.bring(&mut editor, &leaving, &path.long, log) {
                                continue;
                            }
                            self.take_away(&mut editor, &leaving, log);
                        } else if leaving.waits_after(item.action, &path) {
                            self.leaving = Some(leaving);
                        } else {
                            self.leave(&mut editor, &leaving, log);
                        }
                    }
                    match item.action {
                        Action::Added | Action::Modified => self.touch(path.long),
                        Action::Removed | Action::RenamedFrom => {
                            let is_renamed = item.action == Action::RenamedFrom;
                            self.renamed_from = None;
                            let entry = self.take_out(&editor, &path);
                            if entry.is_some() || is_renamed {
                                let is_full = entry.is_some_and(|entry| !is_empty(&editor, entry));
                                let leaving = Leaving { path: path.long, is_renamed, is_full, since: Instant::now() };
                                match path.is_guess {
                                    true => self.take_away(&mut editor, &leaving, log),
                                    false => self.leaving = Some(leaving),
                                }
                            }
                        }
                        Action::RenamedTo => {
                            if let Some(from) = self.renamed_from.take() {
                                self.renamed.insert(folded(&path.long), from);
                            }
                            self.touch(path.long);
                        }
                    }
                }
            });
        }
        // It could take any time until there are more news. Only what is in a folder is worth a wait.
        let has_left = |leaving: &mut Leaving| !leaving.is_full || leaving.since.elapsed() >= self.grace;
        if let Some(leaving) = self.leaving.take_if(has_left) {
            index.write(|index| self.leave(&mut index.edit(), &leaving, log));
        }
    }

    /// Finds what is to be removed. If it was only noted so far, it is enough to forget that.
    fn take_out(&mut self, editor: &Editor, path: &Reported) -> Option<EntryId> {
        self.touched.remove(&folded(&path.long));
        let entry = find(editor, &path.long);
        let (folder, name) = split(&path.long);
        if entry.is_none() && can_be_short(name) {
            let (_, names) = self.unclear.entry(folded(folder)).or_insert_with(|| (folder.to_vec(), Vec::new()));
            names.push(name.to_vec());
        }
        if path.is_guess {
            self.touch(path.long.clone());
        }
        entry
    }

    /// Looks up the long names of a path. The one that something had before it was removed or
    /// renamed cannot be looked up any more. `folders` remembers the long names of folders.
    fn with_long_names(&self, item: &News, folders: &mut HashMap<Relative, Relative>) -> Reported {
        let path = wtf8(&item.path);
        if !path.contains(&b'~') {
            return Reported { long: path, is_guess: false };
        }
        let (folder, name) = split(&path);
        let mut long = match folders.get(folder) {
            Some(long) => long.clone(),
            None => {
                let mut long = Relative::new();
                if !folder.is_empty() {
                    folder.split(|byte| *byte == BACKSLASH).for_each(|name| self.push_long_name(&mut long, name));
                }
                folders.insert(folder.to_vec(), long.clone());
                long
            }
        };
        let is_guess = long != folder;
        match item.action {
            Action::Removed | Action::RenamedFrom => push(&mut long, name),
            _ => self.push_long_name(&mut long, name),
        }
        Reported { long, is_guess }
    }

    /// Adds a name to a path; the long one if this is a short one.
    fn push_long_name(&self, path: &mut Relative, name: &[u8]) {
        let folder = path.len();
        push(path, name);
        if can_be_short(name)
            && let Ok(Some(found)) = rustyseek_win::find(&self.full(path))
        {
            path.truncate(folder);
            push(path, &wtf8(&found.name));
        }
    }

    fn full(&self, path: &[u8]) -> PathBuf {
        if path.is_empty() {
            return self.root.clone();
        }
        inside(&self.root, OsString::from_wide(&name::to_utf16(path)))
    }

    /// Looks at everything noted so far and changes the index accordingly. New folders are read as
    /// soon as they have calmed down.
    pub fn update(&mut self, index: &Shared, log: &mut Log) -> Result<(), Refused> {
        self.look_at_news(index, log)?;
        let now = Instant::now();
        let is_due = |folder: &&Unread| self.calm_at(folder.first, folder.last) <= now;
        let due: Vec<Relative> = self.unread.values().filter(is_due).map(|folder| folder.path.clone()).collect();
        for paths in due.chunks(SLICE) {
            let Some(contents) = self.read(index, paths) else { break };
            self.replace_contents(index, contents, log)?;
        }
        self.look_at_doubtful(index, log);
        // That can lead to more.
        self.look_at_news(index, log)?;
        // Whatever is left was not there any more.
        for from in std::mem::take(&mut self.renamed).into_values() {
            log.removed += 1;
            log.lines.iter_mut().for_each(|lines| lines.push(Happened::Removed(from.clone())));
        }
        Ok(())
    }

    fn look_at_news(&mut self, index: &Shared, log: &mut Log) -> Result<(), Refused> {
        while !self.has_looked() {
            self.look_at_touched(index, log)?;
            for (key, (folder, names)) in std::mem::take(&mut self.unclear) {
                if !self.is_new(&key) {
                    self.compare(index, &folder, &names, log);
                }
            }
        }
        Ok(())
    }

    /// Looks at the paths noted so far. Some can lead to others.
    fn look_at_touched(&mut self, index: &Shared, log: &mut Log) -> Result<(), Refused> {
        let mut by_folder: BTreeMap<Vec<u8>, Vec<Relative>> = BTreeMap::new();
        for path in std::mem::take(&mut self.touched).into_values().filter(|path| !path.is_empty()) {
            by_folder.entry(folded(split(&path).0)).or_default().push(path);
        }
        for (key, paths) in by_folder {
            if self.is_new(&key) {
                continue;
            }
            let folder = split(&paths[0]).0.to_vec();
            if index.read(|index| find_folder(index, &folder).is_none()) {
                // It has gone again, or it is new although nobody has said so.
                self.touch(folder);
                continue;
            }
            let mut looks = self.look(&folder, &paths);
            if looks.iter().any(|(_, look)| matches!(look, Look::Missing)) {
                // If the folder itself is at another place now, everything in it is there, too. And on a
                // drive that has gone away, nothing is found any more. That does not mean that all of it
                // has been deleted.
                let has_gone = !folder.is_empty() && self.is_missing(&folder);
                if has_gone {
                    self.doubt(&folder);
                }
                if has_gone || !self.has_drive() {
                    looks.retain(|(_, look)| !matches!(look, Look::Missing));
                }
            }
            for slice in looks.chunks(SLICE) {
                index.write(|index| {
                    let mut editor = index.edit();
                    let Some(folder) = find_folder(&editor, &folder) else { return Ok(()) };
                    slice.iter().try_for_each(|(path, look)| self.apply(&mut editor, folder, path, look, log))
                })?;
            }
        }
        Ok(())
    }

    /// Takes folders out of the index that have gone, although nobody has said so, and notes what is
    /// different in the others.
    fn look_at_doubtful(&mut self, index: &Shared, log: &mut Log) {
        let now = Instant::now();
        let is_due = |folder: &Doubtful| self.calm_at(folder.first, folder.last) <= now;
        let due: Vec<Vec<u8>> = self.doubtful.iter().filter(|(_, folder)| is_due(folder)).map(|(key, _)| key.clone()).collect();
        let mut left = Vec::new();
        for key in due {
            let Some(Doubtful { path, .. }) = self.doubtful.remove(&key) else { continue };
            // Most have gone long ago, together with the folders around them.
            if index.read(|index| find_folder(index, &path).is_none()) {
                continue;
            }
            // The folders around it can have gone in the same way.
            let is_missing = |folder: &&[u8]| !folder.is_empty() && self.is_missing(folder);
            let gone = upwards(&path).take_while(is_missing).last();
            if gone.is_none() && self.has_silent_changes && !self.is_new(&key) {
                left.push(path);
            } else if let Some(gone) = gone
                && self.has_drive()
            {
                index.write(|index| {
                    let mut editor = index.edit();
                    if let Some(entry) = find(&editor, gone) {
                        log.removed(&editor, entry);
                        self.remove(&mut editor, entry, gone);
                    }
                });
            }
        }
        self.compare_names(index, &left);
    }

    /// Compares what is in some folders with the index. Whatever only one of them has is to be looked at.
    fn compare_names(&mut self, index: &Shared, folders: &[Relative]) {
        let mut different = Vec::new();
        // The folders of which the index has more than the drive.
        let mut fuller = HashMap::new();
        for path in folders {
            let Ok(listed) = list(&self.full(path)) else { continue };
            let with_more = index.read(|index| {
                let folder = find_folder(index, path)?;
                let is_known = |found: &&Found| index.find_name(folder, &wtf8(&found.name)).is_some();
                let (known, new): (Vec<&Found>, Vec<&Found>) = listed.values().partition(is_known);
                different.extend(new.iter().map(|found| join(path, &wtf8(&found.name))));
                let has_more = !new.is_empty();
                if known.len() < index.child_count(folder) as usize {
                    fuller.insert(folder, (path, listed));
                }
                has_more.then_some(folder)
            });
            // As for a folder that is read again.
            with_more.into_iter().for_each(|folder| index.write(|index| index.edit().look_again(folder)));
        }
        if !fuller.is_empty() {
            // This goes through the whole index, so it is done for all of them together.
            let only_known = |index: &VolumeIndex, entry| {
                let ((path, listed), name) = (fuller.get(&index.parent_dir(entry))?, index.name(entry));
                (!listed.contains_key(&folded(&name))).then(|| join(path, &name))
            };
            different.extend(index.read(|index| index.entries().filter_map(|entry| only_known(index, entry)).collect::<Vec<_>>()));
        }
        different.into_iter().for_each(|path| self.touch(path));
    }

    fn is_missing(&self, path: &[u8]) -> bool {
        matches!(rustyseek_win::find(&self.full(path)), Ok(None))
    }

    /// Whether the drive is still there.
    fn has_drive(&self) -> bool {
        fs::read_dir(&self.root).is_ok()
    }

    /// Finds out what is at these paths, which are all in the same folder. Returns the paths with
    /// the real names.
    fn look(&self, folder: &[u8], paths: &[Relative]) -> Vec<(Relative, Look)> {
        let listed = if paths.len() >= MANY { list(&self.full(folder)).ok() } else { None };
        let look = |path: &Relative| match &listed {
            Some(listed) => listed.get(&folded(split(path).1)).map_or(Look::Missing, |found| Look::Is(found.clone())),
            None => match rustyseek_win::find(&self.full(path)) {
                Ok(Some(found)) => Look::Is(found),
                Ok(None) => Look::Missing,
                Err(_) => Look::Unknown,
            },
        };
        let by_its_name = |path: &Relative| match look(path) {
            // It can have been found by a short name, which must not get into the index.
            Look::Is(found) => {
                let mut path = folder.to_vec();
                push(&mut path, &wtf8(&found.name));
                (path, Look::Is(found))
            }
            look => (path.clone(), look),
        };
        paths.iter().map(by_its_name).collect()
    }

    /// Puts what was found at a path into the index. If that is a new folder, it is read later.
    fn apply(&mut self, editor: &mut Editor, folder: DirId, path: &[u8], look: &Look, log: &mut Log) -> Result<(), Refused> {
        let mut entry = editor.find_name(folder, split(path).1);
        let found = match look {
            Look::Is(found) => found,
            Look::Unknown => return Ok(()),
            Look::Missing => {
                match entry {
                    // It may have been renamed a moment ago. Everything in it goes along when that is reported.
                    Some(entry) if editor.is_dir(entry) => self.doubt(path),
                    Some(entry) => {
                        log.removed(editor, entry);
                        self.remove(editor, entry, path);
                    }
                    None => {}
                }
                return Ok(());
            }
        };
        let (name, facts) = (wtf8(&found.name), facts(found));
        let has_contents = may_enter(found.attributes, found.is_link);
        // Links are made by turning a folder into one. If it was read in between, the index has what is
        // behind the link.
        let is_another =
            |entry: &EntryId| (editor.flags(*entry) ^ facts.flags) & flag::DIR != 0 || !has_contents && !is_empty(editor, *entry);
        if let Some(other) = entry.filter(is_another) {
            log.removed(editor, other);
            self.remove(editor, other, path);
            entry = None;
        }
        let lacks_contents = if let Some(entry) = entry {
            // It can have been a link, or in the cloud only.
            let was_special = (editor.flags(entry) | facts.flags) & flag::REPARSE != 0 && is_empty(editor, entry);
            let before = log.before(editor, entry);
            let entry = editor.relocate(entry, folder, &name)?;
            editor.set_facts(entry, facts);
            log.changed(editor, before, entry, false);
            // Windows does not say what has changed.
            editor.dir_of(entry).into_iter().for_each(|folder| editor.doubt_permissions(folder));
            // Somebody can also have been given access to it.
            was_special || has_contents && is_unreadable(editor, entry)
        } else {
            let entry = editor.insert(folder, &name, None, facts)?;
            match self.renamed.remove(&folded(path)) {
                Some(from) => log.moved(editor, from, entry),
                None => log.added(editor, entry),
            }
            true
        };
        if has_contents && lacks_contents {
            self.read_later(path, false);
        } else if has_contents && self.has_silent_changes {
            self.doubt(path);
        } else if !has_contents && !self.unread.is_empty() {
            // It was an ordinary folder when it was looked at before, and is a link now.
            self.unread.remove(&folded(path));
        }
        Ok(())
    }

    /// Reads folders with everything below them. Returns `None` if somebody has put an end to it, or
    /// if the drive has gone away.
    fn read<'a>(&mut self, index: &Shared, paths: &'a [Relative]) -> Option<Vec<(&'a Relative, VolumeIndex)>> {
        let meta = index.read(|index| VolumeMeta { unreadable: Vec::new(), ..index.meta.clone() });
        let progress = Progress::until(self.stop.clone());
        let mut read = Vec::new();
        for path in paths {
            let full = self.full(path);
            let is_folder = rustyseek_win::find(&full).map(|found| found.is_some_and(|it| may_enter(it.attributes, it.is_link)));
            if matches!(is_folder, Ok(false)) {
                // It has gone again, or has become a link. There should be news about that.
                self.unread.remove(&folded(path));
                self.doubt(path);
                continue;
            }
            read.push((path, scan_with(self.pool.as_ref(), full, meta.clone(), &progress)));
            if progress.is_stopped() {
                return None;
            }
        }
        let is_complete = read.iter().all(|(_, contents)| contents.meta.unreadable.is_empty());
        (is_complete || self.has_drive()).then_some(read)
    }

    /// Makes folders of the index contain what was read from the drive.
    fn replace_contents(&mut self, index: &Shared, read: Vec<(&Relative, VolumeIndex)>, log: &mut Log) -> Result<(), Refused> {
        // What is in these folders already and has not been found on the drive so far. This goes through
        // the whole index, so it is done for all of them together.
        let mut old: HashSet<EntryId> = index.read(|index| {
            let folders = read.iter().filter_map(|(path, _)| find_folder(index, path)).filter(|folder| index.child_count(*folder) > 0);
            index.entries_inside(&folders.collect::<Vec<_>>()).into_iter().collect()
        });
        for (path, contents) in &read {
            let top = index.write(|index| {
                let mut editor = index.edit();
                let top = find(&editor, path)?;
                self.forget_folders(&mut editor, top, path);
                let top = editor.dir_of(top)?;
                // Something else can be there now, although there have been no news about that yet.
                editor.look_again(top);
                Some(top)
            });
            self.unread.remove(&folded(path));
            if let Some(top) = top {
                graft(index, top, contents, &mut old, log)?;
                index.write(|index| index.meta.unreadable.extend(contents.meta.unreadable.iter().cloned()));
            }
        }
        // Whatever is in a folder goes together with it.
        let goes = |index: &VolumeIndex, entry: &EntryId| !index.is_gone(*entry) && !old.contains(&index.parent(*entry));
        let left: Vec<EntryId> = index.read(|index| old.iter().filter(|entry| goes(index, entry)).copied().collect());
        for slice in left.chunks(SLICE) {
            index.write(|index| {
                let mut editor = index.edit();
                for entry in slice {
                    log.removed(&editor, *entry);
                    editor.remove(*entry);
                }
            });
        }
        Ok(())
    }

    /// Something in a folder has been removed by a short name. Removes from the index what the
    /// folder does not contain any more. What was removed can also have been a folder whose name is
    /// in use again, so folders that could be meant are read again.
    fn compare(&mut self, index: &Shared, folder: &[u8], short: &[Vec<u8>], log: &mut Log) {
        let Ok(listed) = list(&self.full(folder)) else { return };
        // This goes through the whole index, so searches go on meanwhile.
        let inside: Vec<EntryId> = index.read(|index| {
            let dir = find_folder(index, folder);
            index.entries().filter(|entry| Some(index.parent_dir(*entry)) == dir).collect()
        });
        index.write(|index| {
            let mut editor = index.edit();
            for entry in inside {
                let name = editor.name(entry);
                let mut path = folder.to_vec();
                push(&mut path, &name);
                if !listed.contains_key(&folded(&name)) {
                    log.removed(&editor, entry);
                    self.remove(&mut editor, entry, &path);
                } else if editor.is_dir(entry) && short.iter().any(|short| can_stand_for(short, &name)) {
                    self.read_later(&path, true);
                    self.touch(path);
                }
            }
        });
    }
}

impl Leaving {
    /// Whether this is the news about where it has gone. If not, no harm is done, because a folder is
    /// read again at its new place.
    fn turns_up(&self, action: Action, at: &Reported) -> bool {
        let has_same_name = || folded(split(&self.path).1) == folded(split(&at.long).1);
        match action {
            Action::RenamedTo => self.is_renamed,
            Action::Added => !self.is_renamed && (self.is_full || has_same_name()),
            _ => false,
        }
    }

    /// Whether it can still turn up after this news.
    fn waits_after(&self, action: Action, at: &Reported) -> bool {
        match action {
            Action::Modified => true,
            // If only the capitals change, NTFS says first that it was removed. What comes next is about
            // the same thing.
            Action::RenamedFrom => !self.is_renamed && folded(&self.path) == folded(&at.long),
            _ => false,
        }
    }
}

/// Whether nothing is known to be in a folder. Also true for files.
fn is_empty(index: &VolumeIndex, entry: EntryId) -> bool {
    index.dir_of(entry).is_none_or(|folder| index.child_count(folder) == 0)
}

/// Whether the contents of a folder could not be read.
fn is_unreadable(index: &VolumeIndex, folder: EntryId) -> bool {
    !index.meta.unreadable.is_empty() && {
        let path = super::path(index, folder);
        index.meta.unreadable.iter().any(|item| item.path == path)
    }
}

/// Adds all of `contents` to a folder of the index. What is there already is taken out of `old`.
fn graft(index: &Shared, top: DirId, contents: &VolumeIndex, old: &mut HashSet<EntryId>, log: &mut Log) -> Result<(), Refused> {
    let is_empty = index.read(|index| index.child_count(top) == 0);
    let mut placed: Vec<Option<DirId>> = vec![None; contents.dir_count()];
    placed[0] = Some(top);
    let entries: Vec<EntryId> = contents.entries().collect();
    for slice in entries.chunks(SLICE) {
        index.write(|index| {
            let mut editor = index.edit();
            for entry in slice {
                // Several threads read folders, so the contents of one can come before the folder
                // itself. In that case the folder goes first.
                let mut waiting = vec![*entry];
                while let Some(entry) = waiting.last().copied() {
                    let dir = contents.dir_of(entry);
                    if dir.is_some_and(|dir| placed[dir as usize].is_some()) {
                        waiting.pop();
                        continue;
                    }
                    let parent = contents.parent_dir(entry);
                    let Some(folder) = placed[parent as usize] else {
                        waiting.push(contents.folder(parent));
                        continue;
                    };
                    let (size, modified, flags) = (contents.size(entry), contents.modified(entry), contents.flags(entry));
                    let (name, facts) = (contents.name(entry), Facts { size, modified, flags, security: 0 });
                    let same = if is_empty { None } else { editor.find_name(folder, &name).filter(|entry| old.remove(entry)) };
                    let new = match same {
                        Some(same) if editor.is_dir(same) == dir.is_some() => {
                            let before = log.before(&editor, same);
                            let same = editor.relocate(same, folder, &name)?;
                            editor.set_facts(same, facts);
                            log.changed(&editor, before, same, false);
                            same
                        }
                        other => {
                            if let Some(other) = other {
                                log.removed(&editor, other);
                                editor.remove(other);
                            }
                            let new = editor.insert(folder, &name, None, facts)?;
                            log.added(&editor, new);
                            new
                        }
                    };
                    if let Some(dir) = dir {
                        placed[dir as usize] = editor.dir_of(new);
                    }
                    waiting.pop();
                }
            }
            Ok::<_, Refused>(())
        })?;
    }
    Ok(())
}

/// The contents of a folder by their names in lower case.
fn list(folder: &Path) -> io::Result<BTreeMap<Vec<u8>, Found>> {
    let mut all = BTreeMap::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        // Part of the listing; this does not look at the file itself.
        let data = entry.metadata()?;
        let name: Vec<u16> = entry.file_name().encode_wide().collect();
        let (attributes, size, modified, is_link) = (data.file_attributes(), data.file_size(), data.last_write_time(), data.is_symlink());
        all.insert(folded(&wtf8(&name)), Found { name, attributes, size, modified, is_link });
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use rustyseek_core::index::Key;
    use rustyseek_core::{Builder, NewEntry, Skip, Source, Track, Unreadable};

    use super::*;

    const TOP: Key = Key { number: 0, sequence: 0 };

    fn index(rows: &[(&str, u32, u32)]) -> VolumeIndex {
        let mut builder = Builder::new(TOP);
        for (name, parent, number) in rows {
            let key = Key { number: *number, sequence: 0 };
            let flags = if *number > 0 { flag::DIR } else { 0 };
            let parent = Key { number: *parent, sequence: 0 };
            builder.push(NewEntry { name: name.as_bytes(), parent, key, size: 7, modified: 1, flags, security: 0 }).unwrap();
        }
        let meta = VolumeMeta::new("test", "X:\\", "exFAT", Source::Folders, 0);
        builder.finish(meta, Skip::default()).0
    }

    /// A real folder, and an index that is told about it.
    struct Test {
        folder: PathBuf,
        index: Shared,
        updater: Updater,
    }

    impl Test {
        /// Paths of folders end with a backslash. The index can say something else.
        fn new(name: &str, on_disk: &[&str], in_index: &[(&str, u32, u32)]) -> Self {
            let folder = std::env::temp_dir().join(format!("rustyseek-names-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&folder);
            for path in on_disk {
                let (inside, file) = split(path.as_bytes());
                fs::create_dir_all(folder.join(str::from_utf8(inside).unwrap())).unwrap();
                if !file.is_empty() {
                    fs::write(folder.join(path), b"1").unwrap();
                }
            }
            let mut index = index(in_index);
            index.track(Track::Names);
            let updater = Updater { calm: Duration::ZERO, grace: Duration::ZERO, ..Updater::new(folder.clone(), Vec::new()) };
            Self { index: Shared::new(index), updater, folder }
        }

        /// Turns a folder into a link to another one.
        fn link(&self, name: &str, target: &str) {
            let [link, target] = [name, target].map(|name| self.folder.join(name));
            fs::remove_dir(&link).unwrap();
            assert!(Command::new("cmd").args(["/c", "mklink", "/J"]).args([&link, &target]).output().unwrap().status.success());
        }

        fn tell(&mut self, news: &[(Action, &str)]) {
            self.tell_and_log(news);
        }

        /// Does not wait any longer until folders are read or looked at, if their paths begin like this.
        fn read_now(&mut self, begin: &str) -> Vec<Happened> {
            let is_meant = |key: &Vec<u8>| key.starts_with(begin.as_bytes());
            let unread = self.updater.unread.iter_mut().filter(|(key, _)| is_meant(key)).map(|(_, folder)| &mut folder.first);
            let doubtful = self.updater.doubtful.iter_mut().filter(|(key, _)| is_meant(key)).map(|(_, folder)| &mut folder.first);
            unread.chain(doubtful).for_each(|first| *first -= PATIENCE);
            self.tell_and_log(&[])
        }

        /// The lower-case paths of the folders that have not been read yet.
        fn unread(&self) -> Vec<String> {
            self.updater.unread.keys().map(|key| String::from_utf8(key.clone()).unwrap()).collect()
        }

        /// Takes away the right to list a folder, or gives it back.
        fn lock(&self, folder: &str, is_locked: bool) {
            let user = std::env::var("USERNAME").unwrap();
            let change = if is_locked { ["/deny".into(), format!("{user}:(RD)")] } else { ["/remove:d".into(), user] };
            let folder = if folder.is_empty() { self.folder.clone() } else { self.folder.join(folder) };
            assert!(Command::new("icacls").arg(folder).args(change).output().unwrap().status.success());
        }

        /// As `tell`. Returns what is written in the log, except for new dates and sizes, in any order.
        fn tell_and_log(&mut self, news: &[(Action, &str)]) -> Vec<Happened> {
            let mut log = Log::detailed();
            let news: Vec<News> = news.iter().map(|(action, path)| News { action: *action, path: path.encode_utf16().collect() }).collect();
            self.updater.note(&self.index, &news, &mut log);
            self.updater.update(&self.index, &mut log).unwrap();
            let mut lines = log.lines.unwrap();
            lines.retain(|line| !matches!(line, Happened::Changed(_)));
            lines.sort_by_key(|line| format!("{line:?}"));
            lines
        }

        fn paths(&self) -> Vec<String> {
            let path = |index: &VolumeIndex, entry| name::display(&index.path(entry))[3..].to_string();
            let mut paths: Vec<String> = self.index.read(|index| index.entries().map(|entry| path(index, entry)).collect());
            paths.sort();
            paths
        }
    }

    impl Drop for Test {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.folder);
        }
    }

    #[test]
    fn what_is_on_the_disk_counts_and_not_what_the_news_say() {
        let on_disk = [r"new\inner\file", r"was a file\inside", "was a folder"];
        let in_index = [("was a file", 0, 0), ("was a folder", 0, 1), ("old", 1, 0), ("gone", 0, 0), ("silent", 0, 0)];
        let mut test = Test::new("hint", &on_disk, &in_index);
        // Nobody has mentioned the two new folders, nor that anything was removed.
        test.tell(&[
            (Action::Added, r"new\inner\file"),
            (Action::Modified, "was a file"),
            (Action::Modified, "was a folder"),
            (Action::Modified, "gone"),
            (Action::Added, "never there"),
        ]);
        let expected = ["new", r"new\inner", r"new\inner\file", "silent", "was a file", r"was a file\inside", "was a folder"];
        assert_eq!(test.paths(), expected);
    }

    /// Windows hands over the first half of the news about a rename as soon as somebody waits for news.
    #[test]
    fn a_name_that_is_in_use_again_before_the_new_one_is_reported() {
        let mut test = Test::new("late half", &[r"place\new", r"moved\old"], &[("place", 0, 1), ("old", 1, 0)]);
        test.tell(&[(Action::RenamedFrom, "place")]);
        test.tell(&[(Action::RenamedTo, "moved"), (Action::Added, "place"), (Action::Added, r"place\new")]);
        assert_eq!(test.paths(), ["moved", r"moved\old", "place", r"place\new"]);
    }

    /// The new folder is already there when the first news is dealt with, but its own news has not
    /// arrived yet.
    #[test]
    fn a_folder_that_was_replaced_by_its_short_name_is_read_anew() {
        let on_disk = [r"another long name\new", r"another long name, kept\", r"moved\old"];
        let in_index = [("another long name", 0, 1), ("old", 1, 0), ("another long name, kept", 0, 2), ("gone long ago", 0, 0)];
        let mut test = Test::new("replaced", &on_disk, &in_index);
        test.tell(&[(Action::RenamedFrom, "ANOTHE~1"), (Action::RenamedTo, "moved")]);
        test.tell(&[(Action::Added, "another long name"), (Action::Added, r"another long name\new")]);
        let expected = ["another long name", "another long name, kept", r"another long name\new", "moved", r"moved\old"];
        assert_eq!(test.paths(), expected);
    }

    /// The first folder with this short name is gone. The index has the second one already,
    /// because it has read the folder around them after all of this had happened.
    #[test]
    fn a_short_name_that_belongs_to_another_folder_by_now_does_no_harm() {
        let mut test = Test::new("reused", &[r"a folder, the second one\file"], &[("a folder, the second one", 0, 1), ("file", 1, 0)]);
        if rustyseek_win::find(&test.folder.join("AFOLDE~1")).unwrap().is_none() {
            println!("not tested, because this drive has no short names");
            return;
        }
        test.tell(&[(Action::Removed, r"AFOLDE~1\file")]);
        assert_eq!(test.paths(), ["a folder, the second one", r"a folder, the second one\file"]);
    }

    /// Windows refuses to rename a folder while anything inside it is open.
    #[test]
    fn a_new_folder_is_read_when_it_has_calmed_down() {
        let mut test = Test::new("calm", &[r"new\inner\file"], &[]);
        let long = Duration::from_secs(3_600);
        test.updater.calm = long;
        test.tell(&[(Action::Added, "new")]);
        assert_eq!((test.paths(), test.updater.is_settled()), (vec!["new".into()], false));
        // Whatever happens inside puts it off. It is not needed to know that these are there.
        let before = test.updater.unread[&b"new"[..]].last;
        test.tell(&[(Action::Added, r"new\inner"), (Action::Added, r"NEW\inner\file"), (Action::Removed, r"new\gone")]);
        assert!(test.updater.unread[&b"new"[..]].last > before);
        assert_eq!((test.paths(), test.updater.unread.len()), (vec!["new".to_string()], 1));
        assert!(test.updater.rest().is_some_and(|rest| rest > Duration::from_secs(5) && rest <= PATIENCE));

        // It gets another name, and is read by that one, but not any sooner.
        fs::rename(test.folder.join("new"), test.folder.join("named")).unwrap();
        test.tell(&[(Action::RenamedFrom, "new"), (Action::RenamedTo, "named"), (Action::Modified, r"named\inner")]);
        assert_eq!((test.paths(), test.unread()), (vec!["named".to_string()], vec!["named".to_string()]));
        test.updater.calm = Duration::ZERO;
        test.tell(&[]);
        assert_eq!(test.paths(), ["named", r"named\inner", r"named\inner\file"]);
        assert!(test.updater.is_settled() && test.updater.rest().is_none());

        // If things never calm down, it is read all the same.
        test.updater.calm = long;
        fs::rename(test.folder.join("named"), test.folder.join("busy")).unwrap();
        test.tell(&[(Action::RenamedFrom, "named"), (Action::RenamedTo, "busy")]);
        let moment = Instant::now();
        assert!(!test.updater.has_read_until(moment));
        test.updater.unread.values_mut().for_each(|folder| folder.first -= PATIENCE);
        test.tell(&[(Action::Modified, r"busy\inner\file")]);
        assert_eq!(test.paths(), ["busy", r"busy\inner", r"busy\inner\file"]);
        assert!(test.updater.has_read_until(moment));
    }

    /// The contents of a folder can be searched all the time while it is renamed or moved.
    #[test]
    fn what_is_in_a_folder_goes_along_with_it() {
        let in_index = [("photos", 0, 1), ("beach", 1, 2), ("sun.jpg", 2, 0), ("other", 0, 3), ("notes", 0, 0)];
        let mut test = Test::new("along", &[r"holiday\beach\sun.jpg", r"holiday\new.jpg", r"other\", "notes"], &in_index);
        test.updater.calm = Duration::from_secs(3_600);
        let x = |path: &str| format!(r"X:\{path}");
        let log = test.tell_and_log(&[(Action::RenamedFrom, "photos"), (Action::RenamedTo, "holiday")]);
        assert_eq!(log, [Happened::Moved(x("photos"), x("holiday"))]);
        assert_eq!(test.paths(), ["holiday", r"holiday\beach", r"holiday\beach\sun.jpg", "notes", "other"]);
        // In another folder it is removed and added. Something else can happen to have the same name.
        fs::rename(test.folder.join("holiday"), test.folder.join(r"other\Holiday")).unwrap();
        fs::remove_file(test.folder.join("notes")).unwrap();
        fs::create_dir_all(test.folder.join(r"other\notes\more")).unwrap();
        let news = ["holiday", r"other\Holiday", "notes", r"other\notes"];
        let news: Vec<(Action, &str)> = [Action::Removed, Action::Added].into_iter().cycle().zip(news).collect();
        let log = test.tell_and_log(&news);
        assert!(log.contains(&Happened::Moved(x("holiday"), x(r"other\Holiday"))), "{log:?}");
        let moved = ["other", r"other\Holiday", r"other\Holiday\beach", r"other\Holiday\beach\sun.jpg", r"other\notes"];
        assert_eq!(test.paths(), moved);

        // When it is read, only the differences count.
        fs::rename(test.folder.join(r"other\Holiday\beach\sun.jpg"), test.folder.join(r"other\Holiday\beach\SUN.jpg")).unwrap();
        fs::create_dir(test.folder.join(r"other\Holiday\beach\inside")).unwrap();
        let expected = [
            Happened::Added(x(r"other\Holiday\beach\inside")),
            Happened::Added(x(r"other\Holiday\new.jpg")),
            Happened::Added(x(r"other\notes\more")),
            Happened::Moved(x(r"other\Holiday\beach\sun.jpg"), x(r"other\Holiday\beach\SUN.jpg")),
        ];
        assert_eq!(test.read_now(""), expected);
        assert!(test.updater.is_settled());

        // Something is gone when it is read, together with what was in it, and a file has become a folder.
        fs::remove_dir_all(test.folder.join(r"other\Holiday\beach")).unwrap();
        fs::remove_file(test.folder.join(r"other\Holiday\new.jpg")).unwrap();
        fs::create_dir(test.folder.join(r"other\Holiday\new.jpg")).unwrap();
        test.updater.read_later(br"other\holiday", true);
        let [beach, new] = [r"other\Holiday\beach", r"other\Holiday\new.jpg"].map(x);
        assert_eq!(test.read_now(""), [Happened::Added(new.clone()), Happened::Removed(beach), Happened::Removed(new)]);
        assert_eq!(test.paths(), ["other", r"other\Holiday", r"other\Holiday\new.jpg", r"other\notes", r"other\notes\more"]);
    }

    /// That a folder is to be read again keeps nobody from finding what happens in there meanwhile.
    #[test]
    fn news_about_a_moved_folder_do_not_wait() {
        let on_disk = [r"moved\stays", r"moved\sub\added", r"moved\sub\deep\file", r"new\brought\inside", r"new\other"];
        let in_index = [("old", 0, 1), ("stays", 1, 0), ("goes", 1, 0), ("sub", 1, 2), ("brought", 0, 3), ("inside", 3, 0)];
        let mut test = Test::new("no-wait", &on_disk, &in_index);
        test.updater.calm = Duration::from_secs(3_600);
        test.tell(&[(Action::RenamedFrom, "old"), (Action::RenamedTo, "moved")]);
        test.tell(&[(Action::Removed, r"moved\goes"), (Action::Added, r"moved\sub\added"), (Action::Added, r"moved\sub\deep")]);
        let mut expected = vec!["brought", r"brought\inside", "moved", r"moved\stays", r"moved\sub", r"moved\sub\added", r"moved\sub\deep"];
        assert_eq!((test.paths(), test.unread()), (expected.iter().map(ToString::to_string).collect(), vec!["moved".to_string()]));
        // What is brought into a new folder is known, but nothing else in there.
        test.tell(&[(Action::Added, "new"), (Action::Added, r"new\other")]);
        test.tell(&[(Action::Removed, "brought"), (Action::Added, r"new\brought")]);
        expected.drain(..2);
        expected.extend(["new", r"new\brought", r"new\brought\inside"]);
        assert_eq!((test.paths(), test.unread()), (expected.iter().map(ToString::to_string).collect(), vec!["moved".into(), "new".into()]));
        test.read_now("");
        expected.extend([r"moved\sub\deep\file", r"new\other"]);
        expected.sort();
        assert_eq!(test.paths(), expected);
    }

    /// The index can be further on than the news. What a name belongs to now is there only once.
    #[test]
    fn what_was_moved_does_not_come_on_top_of_something_else() {
        let in_index = [("a", 0, 1), ("old", 1, 0), ("b", 0, 2), ("new", 2, 0), ("B", 1, 0)];
        let mut test = Test::new("on-top", &[r"b\new"], &in_index);
        test.tell(&[(Action::RenamedFrom, "a"), (Action::RenamedTo, "b")]);
        assert_eq!(test.paths(), ["b", r"b\new"]);
        // Its own name is not in the way when only the capitals change.
        fs::rename(test.folder.join("b"), test.folder.join("B")).unwrap();
        test.updater.calm = Duration::from_secs(3_600);
        test.tell(&[(Action::RenamedFrom, "b"), (Action::RenamedTo, "B")]);
        assert_eq!(test.paths(), ["B", r"B\new"]);
        // Something is deleted, and something else is new by chance at the same time.
        fs::remove_dir_all(test.folder.join("B")).unwrap();
        fs::create_dir(test.folder.join("c")).unwrap();
        test.tell(&[(Action::Removed, r"B\new"), (Action::Removed, "B"), (Action::Added, "c")]);
        assert_eq!(test.paths(), ["c"]);
        // A folder that is not empty has gone to another place, but this is a file.
        test.index.write(|index| {
            let mut editor = index.edit();
            let folder = find_folder(&editor, b"c").unwrap();
            editor.insert(folder, b"inside", None, Facts::default()).unwrap();
        });
        fs::write(test.folder.join("d"), b"1").unwrap();
        test.tell(&[(Action::Removed, "c"), (Action::Added, "d")]);
        assert_eq!((test.paths(), test.unread()), (vec!["d".to_string()], vec![]));
        assert!(test.index.read(|index| index.entries().all(|entry| !index.is_dir(entry))));
    }

    /// Windows reports it as removed and added, or as removed and renamed.
    #[test]
    fn the_news_about_a_moved_folder_can_come_in_two_parts() {
        let in_index = [("a", 0, 1), ("full", 1, 2), ("file", 2, 0), ("b", 0, 3), ("gone", 1, 4), ("file", 4, 0)];
        let mut test = Test::new("parts", &[r"a\", r"b\other name\file"], &in_index);
        let long = Duration::from_secs(3_600);
        (test.updater.calm, test.updater.grace) = (long, long);
        let x = |path: &str| format!(r"X:\{path}");
        assert_eq!(test.tell_and_log(&[(Action::Modified, "a"), (Action::Removed, r"a\full")]), []);
        assert_eq!(test.paths(), ["a", r"a\full", r"a\full\file", r"a\gone", r"a\gone\file", "b"]);
        assert!(!test.updater.is_settled() && test.updater.rest().is_some());
        // What else happens does not matter.
        let log = test.tell_and_log(&[(Action::Modified, "a"), (Action::Added, r"b\other name")]);
        assert_eq!(log, [Happened::Moved(x(r"a\full"), x(r"b\other name"))]);
        assert_eq!(test.paths(), ["a", r"a\gone", r"a\gone\file", "b", r"b\other name", r"b\other name\file"]);

        // Only the capitals change.
        fs::rename(test.folder.join(r"b\other name"), test.folder.join(r"b\OTHER Name")).unwrap();
        assert_eq!(test.tell_and_log(&[(Action::Removed, r"b\other name")]), []);
        let log = test.tell_and_log(&[(Action::RenamedFrom, r"b\other name"), (Action::RenamedTo, r"b\OTHER Name")]);
        assert_eq!(log, [Happened::Moved(x(r"b\other name"), x(r"b\OTHER Name"))]);
        assert_eq!(test.paths()[4..], [r"b\OTHER Name", r"b\OTHER Name\file"]);

        // Nobody says any more about this one.
        assert_eq!(test.tell_and_log(&[(Action::Removed, r"a\gone")]), []);
        test.updater.grace = Duration::ZERO;
        assert_eq!(test.tell_and_log(&[]), [Happened::Removed(x(r"a\gone"))]);
        assert_eq!(test.paths(), ["a", "b", r"b\OTHER Name", r"b\OTHER Name\file"]);
    }

    /// ReFS reports half of it if only the capitals change, and that only when something else happens.
    #[test]
    fn a_folder_with_other_capitals_is_still_there() {
        let mut test = Test::new("capitals", &[r"Photos\sun.jpg", "NOTES"], &[("photos", 0, 1), ("sun.jpg", 1, 0), ("notes", 0, 0)]);
        test.updater.calm = Duration::from_secs(3_600);
        let news = [(Action::RenamedFrom, "photos"), (Action::Modified, "notes"), (Action::RenamedFrom, "notes")];
        let expected =
            [("notes", "NOTES"), ("photos", "Photos")].map(|(old, new)| Happened::Moved(format!(r"X:\{old}"), format!(r"X:\{new}")));
        assert_eq!(test.tell_and_log(&news), expected);
        assert_eq!(test.paths(), ["NOTES", "Photos", r"Photos\sun.jpg"]);
        // They were not in the index yet when that happened.
        for (old, new) in [("photos", "PHOTOS"), ("notes", "Notes")] {
            test.tell(&[(Action::Removed, old)]);
            fs::rename(test.folder.join(old), test.folder.join(new)).unwrap();
            test.tell(&[(Action::Added, old), (Action::RenamedFrom, old), (Action::Added, "something else")]);
        }
        test.read_now("");
        assert_eq!(test.paths(), ["Notes", "PHOTOS", r"PHOTOS\sun.jpg"]);
        // They really have other names, and the news about that are lost.
        fs::rename(test.folder.join("PHOTOS"), test.folder.join("other")).unwrap();
        fs::remove_file(test.folder.join("Notes")).unwrap();
        test.tell(&[(Action::RenamedFrom, "PHOTOS"), (Action::RenamedFrom, "Notes")]);
        assert_eq!(test.paths(), ["PHOTOS", r"PHOTOS\sun.jpg"]);
        assert_eq!(test.read_now(""), [Happened::Removed(r"X:\PHOTOS".into())]);
    }

    /// There will be news about where it has gone. Until then nobody has to miss anything.
    #[test]
    fn a_folder_that_has_moved_on_before_it_is_read_keeps_its_contents() {
        let mut test = Test::new("moved-on", &[r"two\a.txt"], &[("one", 0, 1), ("a.txt", 1, 0)]);
        test.updater.calm = Duration::from_secs(3_600);
        test.tell(&[(Action::RenamedFrom, "one"), (Action::RenamedTo, "two")]);
        fs::rename(test.folder.join("two"), test.folder.join("three")).unwrap();
        assert_eq!(test.read_now(""), []);
        assert_eq!(test.paths(), ["two", r"two\a.txt"]);
        test.tell(&[(Action::RenamedFrom, "two"), (Action::RenamedTo, "three")]);
        assert_eq!(test.paths(), ["three", r"three\a.txt"]);
        test.index.read(|index| assert!(index.meta.unreadable.is_empty()));
    }

    /// A folder is reported as changed and renamed before anybody has looked at it.
    /// ReFS says nothing about something that is deleted while somebody has it open.
    #[test]
    fn folders_are_compared_with_a_drive_that_does_not_report_everything() {
        let on_disk = [r"a\one", r"a\new", r"a\sub\two", r"b\three"];
        let [a, sub, old, b] = [1, 2, 3, 4];
        let in_index = [
            [("a", 0, a), ("one", a, 0), ("gone", a, 0), ("sub", a, sub)],
            [("two", sub, 0), ("left", sub, 0), ("old", a, old), ("inside", old, 0)],
            [("b", 0, b), ("three", b, 0), ("gone", b, 0), ("top", 0, 0)],
        ];
        let test = |is_silent| {
            let mut test = Test::new("silent-changes", &on_disk, &in_index.concat());
            (test.updater.has_silent_changes, test.updater.calm) = (is_silent, Duration::from_secs(3_600));
            test.tell(&[(Action::Modified, "a"), (Action::Modified, r"b\three")]);
            test
        };
        // Otherwise it is enough to look at what has been reported.
        let before = test(false);
        assert_eq!((before.paths().len(), before.updater.rest()), (12, None));

        // Things have to calm down first. Then the folder that was reported is looked at.
        let mut test = test(true);
        assert_eq!(test.paths(), before.paths());
        assert_eq!(test.read_now(""), [Happened::Added(r"X:\a\new".into()), Happened::Removed(r"X:\a\gone".into())]);
        assert_eq!(test.read_now(""), [Happened::Removed(r"X:\a\old".into())]);
        let left = ["a", r"a\new", r"a\one", r"a\sub", r"a\sub\left", r"a\sub\two", "b", r"b\gone", r"b\three", "top"];
        assert_eq!((test.paths(), test.updater.rest()), (left.map(String::from).to_vec(), None));
        // So are the folders around everything that comes or goes.
        for (action, path, gone) in [
            (Action::Removed, r"b\five", r"X:\b\gone"),
            (Action::Added, r"a\sub\two", r"X:\a\sub\left"),
            (Action::RenamedFrom, "six", r"X:\top"),
        ] {
            assert_eq!(test.tell_and_log(&[(action, path)]), []);
            assert_eq!(test.read_now(""), [Happened::Removed(gone.into())]);
        }
        assert_eq!((test.read_now(""), test.updater.rest()), (vec![], None));
        assert_eq!(test.paths(), ["a", r"a\new", r"a\one", r"a\sub", r"a\sub\two", "b", r"b\three"]);
        // The drive is pulled out. That is no reason to forget what is on it.
        ["", "a"].iter().for_each(|folder| test.updater.doubt(folder.as_bytes()));
        fs::remove_dir_all(&test.folder).unwrap();
        assert_eq!((test.read_now(""), test.paths().len()), (vec![], 7));
    }

    #[test]
    fn a_folder_that_is_not_found_keeps_its_contents_until_it_turns_up() {
        let in_index = [("old", 0, 1), ("sub", 1, 2), ("a.txt", 2, 0), ("b.txt", 1, 0)];
        let mut test = Test::new("not-found", &[r"new\sub\a.txt", r"new\b.txt"], &in_index);
        test.updater.calm = Duration::from_secs(3_600);
        let news = ["old", r"old\sub", r"old\sub\a.txt", r"old\b.txt"].map(|path| (Action::Modified, path));
        assert_eq!(test.tell_and_log(&news), []);
        assert_eq!(test.paths(), ["old", r"old\b.txt", r"old\sub", r"old\sub\a.txt"]);
        let log = test.tell_and_log(&[(Action::RenamedFrom, "old"), (Action::RenamedTo, "new")]);
        assert_eq!(log, [Happened::Moved(r"X:\old".into(), r"X:\new".into())]);
        assert_eq!((test.read_now(""), test.updater.doubtful.len()), (vec![], 0));
        assert_eq!(test.paths(), ["new", r"new\b.txt", r"new\sub", r"new\sub\a.txt"]);
    }

    /// ReFS reports only the files when a program written in Rust removes a folder.
    #[test]
    fn a_folder_that_goes_without_any_news_is_noticed() {
        let in_index = [("a", 0, 1), ("b", 1, 2), ("c", 2, 3), ("file", 3, 0), ("empty", 2, 4), ("other", 1, 5), ("file", 5, 0)];
        let mut test = Test::new("silent", &[r"a\other\"], &in_index);
        test.updater.calm = Duration::from_secs(3_600);
        test.tell(&[(Action::Removed, r"a\b\c\file"), (Action::Removed, r"a\other\file")]);
        // The news about the folders could still arrive.
        assert_eq!(test.paths(), ["a", r"a\b", r"a\b\c", r"a\b\empty", r"a\other"]);
        assert!(test.updater.is_settled() && test.updater.rest().is_some_and(|rest| rest <= PATIENCE));
        assert_eq!(test.read_now(""), [Happened::Removed(r"X:\a\b".into())]);
        assert_eq!((test.paths(), test.updater.rest()), (vec!["a".to_string(), r"a\other".into()], None));

        // It goes before it was read.
        test.updater.read_later(br"a\other", false);
        fs::remove_dir(test.folder.join(r"a\other")).unwrap();
        assert_eq!((test.read_now(""), test.unread()), (vec![], vec![]));
        assert_eq!(test.read_now(""), [Happened::Removed(r"X:\a\other".into())]);
        // The drive is pulled out. That is no reason to forget what is on it.
        test.updater.doubt(b"a");
        fs::remove_dir_all(&test.folder).unwrap();
        assert_eq!((test.read_now(""), test.paths()), (vec![], vec!["a".to_string()]));
    }

    #[test]
    fn a_folder_around_an_unread_one_is_enough() {
        let mut test = Test::new("around", &[r"a\b\c\d.txt"], &[("a", 0, 1), ("b", 1, 2), ("c", 2, 3)]);
        test.updater.calm = Duration::from_secs(3_600);
        [r"a\B", r"A\b\c", "x", r"a\b"].iter().for_each(|path| test.updater.read_later(path.as_bytes(), true));
        assert_eq!(test.unread(), [r"a\b", "x"]);
        test.updater.read_later(b"A", true);
        assert_eq!(test.unread(), ["a", "x"]);
        test.read_now("");
        assert_eq!(test.paths(), ["a", r"a\b", r"a\b\c", r"a\b\c\d.txt"]);
        assert!(test.updater.is_settled());
    }

    /// Everything that could not be read any more would count as deleted.
    #[test]
    fn a_drive_that_goes_away_while_a_folder_is_read_does_not_lose_it() {
        let mut test = Test::new("away", &[r"photos\new.jpg", r"photos\locked\"], &[("photos", 0, 1), ("beach.jpg", 1, 0)]);
        test.updater.read_later(b"photos", true);
        // Folders can still be opened then, but not all of them can be read.
        ["", r"photos\locked"].iter().for_each(|folder| test.lock(folder, true));
        test.tell(&[]);
        assert_eq!((test.paths(), test.unread()), (vec!["photos".to_string(), r"photos\beach.jpg".into()], vec!["photos".to_string()]));
        test.lock("", false);
        test.tell(&[]);
        test.lock(r"photos\locked", false);
        assert_eq!(test.paths(), ["photos", r"photos\locked", r"photos\new.jpg"]);
        assert_eq!(test.index.read(|index| index.meta.unreadable.len()), 1);
    }

    #[test]
    fn a_folder_that_is_gone_before_it_was_read_is_forgotten() {
        let mut test = Test::new("early", &[r"one\two\three\", r"other\"], &[]);
        test.updater.calm = Duration::from_secs(3_600);
        test.tell(&[(Action::Added, "one"), (Action::Added, "other")]);
        // One of them is read, and something new is inside.
        test.read_now("one");
        fs::create_dir(test.folder.join(r"one\two\new")).unwrap();
        test.tell(&[(Action::Added, r"one\two\new")]);
        assert_eq!(test.unread(), [r"one\two\new", "other"]);
        // The folder around it goes, and nobody has said so.
        fs::remove_dir_all(test.folder.join("one")).unwrap();
        test.read_now("one");
        assert_eq!((test.paths().len(), test.unread()), (5, vec!["other".to_string()]));
        test.read_now("one");
        assert_eq!((test.paths(), test.unread()), (vec!["other".to_string()], vec!["other".to_string()]));
        fs::remove_dir(test.folder.join("other")).unwrap();
        test.tell(&[(Action::Removed, "other")]);
        assert!(test.paths().is_empty() && test.updater.is_settled());
    }

    /// `mklink /J`, npm and pnpm make a folder first and turn it into a link after that.
    #[test]
    fn what_is_behind_a_link_is_not_taken_for_its_contents() {
        // One was read when it had just become a link.
        let in_index = [("target", 0, 1), ("file", 1, 0), ("read", 0, 2), ("file", 2, 0)];
        let mut test = Test::new("link", &[r"target\file", r"link\", r"early\", r"read\"], &in_index);
        test.updater.calm = Duration::from_secs(3_600);
        // The others still are ordinary folders when they are looked at, but not when they are to be read.
        test.tell(&[(Action::Added, "link"), (Action::Added, "early")]);
        ["link", "early", "read"].iter().for_each(|name| test.link(name, "target"));
        test.read_now("link");
        assert_eq!(test.paths(), ["early", "link", "read", r"read\file", "target", r"target\file"]);
        // Windows reports that they have become links.
        test.tell(&["link", "early", "read"].map(|name| (Action::Modified, name)));
        assert!(test.updater.is_settled());
        assert_eq!(test.paths(), ["early", "link", "read", "target", r"target\file"]);

        // One of them gets another name, but cannot be looked at. Whatever it is, it is no folder to be read.
        test.updater.root.push("*");
        test.tell(&[(Action::RenamedFrom, "early"), (Action::RenamedTo, "late")]);
        test.updater.root.pop();
        assert!(test.updater.is_settled());
        assert_eq!(test.paths(), ["late", "link", "read", "target", r"target\file"]);

        // And back.
        fs::remove_dir(test.folder.join("link")).unwrap();
        fs::create_dir_all(test.folder.join(r"link\inside")).unwrap();
        test.tell(&[(Action::Modified, "link")]);
        test.read_now("link");
        assert_eq!(test.paths(), ["late", "link", r"link\inside", "read", "target", r"target\file"]);
    }

    /// Reading a folder can fail in the middle, and later somebody is given access to it.
    #[test]
    fn a_folder_that_was_read_in_part_is_not_listed_twice() {
        let mut test = Test::new("half", &[r"half\one", r"half\two", r"half\deep\three"], &[("half", 0, 1), ("one", 1, 0)]);
        let unreadable = |path: &str| Unreadable { path: path.into(), reason: String::new(), record: None };
        test.index.write(|index| index.meta.unreadable = [r"X:\half", r"X:\half way"].map(unreadable).into());
        test.tell(&[(Action::Modified, "half")]);
        assert_eq!(test.paths(), ["half", r"half\deep", r"half\deep\three", r"half\one", r"half\two"]);
        assert_eq!(test.index.read(|index| index.meta.unreadable.clone()), [unreadable(r"X:\half way")]);
    }

    /// Programs still write to a stick when it is pulled out. Then nothing is found there any more,
    /// but that does not mean that all of it has been deleted.
    #[test]
    fn a_drive_that_is_gone_is_not_taken_for_an_empty_one() {
        let mut test = Test::new("gone", &[r"photos\beach.jpg"], &[("photos", 0, 1), ("beach.jpg", 1, 0)]);
        fs::remove_dir_all(&test.folder).unwrap();
        // The last news from before.
        test.tell(&[(Action::Added, r"photos\new.jpg"), (Action::Modified, "photos")]);
        assert_eq!(test.paths(), ["photos", r"photos\beach.jpg"]);
    }

    /// Windows does not wait for longer than four seconds, see `ReleaseWatch`, but reading a folder
    /// can take minutes on a slow drive.
    #[test]
    fn nobody_waits_for_a_new_folder_to_be_read() {
        let mut test = Test::new("wanted", &[r"new\file"], &[]);
        let wanted = Arc::new(Event::new().unwrap());
        test.updater.stop = vec![wanted.clone()];
        wanted.set();
        test.tell(&[(Action::Added, "new")]);
        assert_eq!((test.paths(), test.updater.is_settled()), (vec!["new".to_string()], false));
        wanted.reset();
        test.tell(&[]);
        assert_eq!((test.paths(), test.updater.is_settled()), (vec!["new".to_string(), r"new\file".to_string()], true));
    }

    #[test]
    fn what_can_be_a_short_name() {
        for name in ["PROGRA~1", "progr~12", "LETTER~2.DOC", "AB12CD~1.T", "НОВАЯП~1", "A~1"] {
            assert!(can_be_short(name.as_bytes()), "{name}");
        }
        for name in
            ["", "~", "~1x", "Program Files", "~$letter.doc", "history~RF3a1b2c.TMP", "PROGRAMS~1", "LETTER~2.DOCX", "notes~", "a.b~1"]
        {
            assert!(!can_be_short(name.as_bytes()), "{name}");
        }
    }

    #[test]
    fn what_a_short_name_can_stand_for() {
        for (short, long) in
            [("PROGRA~1", "Program Files"), ("progr~12", "Projects"), ("GITIGN~1", ".gitignore"), ("_~1", "+x"), ("ELEVE~1", "élève")]
        {
            assert!(can_stand_for(short.as_bytes(), long.as_bytes()), "{short} {long}");
        }
        assert!(!can_stand_for(b"PROGRA~1", b"Users"));
    }

    #[test]
    fn a_new_folder_is_complete_in_whatever_order_it_was_read() {
        let mut volume = index(&[("here", 0, 1), ("other", 0, 2)]);
        volume.track(Track::Names);
        let top = find_folder(&volume, b"here").unwrap();
        let volume = Shared::new(volume);
        let contents = index(&[("deepest", 3, 0), ("c", 2, 3), ("in b", 2, 0), ("b", 1, 2), ("a", 0, 1), ("empty", 1, 4), ("file", 0, 0)]);
        let mut log = Log::detailed();
        graft(&volume, top, &contents, &mut HashSet::new(), &mut log).unwrap();
        let mut paths: Vec<String> =
            volume.read(|index| index.entries().map(|entry| name::display(&index.path(entry)).into_owned()).collect());
        paths.sort();
        let below = ["a", r"a\b", r"a\b\c", r"a\b\c\deepest", r"a\b\in b", r"a\empty", "file"].map(|path| format!(r"X:\here\{path}"));
        let expected: Vec<String> = [r"X:\here".to_string()].into_iter().chain(below).chain([r"X:\other".to_string()]).collect();
        assert_eq!(paths, expected);
        assert_eq!(log.added, 7);
    }
}
