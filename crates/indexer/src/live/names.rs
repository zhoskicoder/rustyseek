//! Brings an index up to date with news about paths, which is all that Windows offers for drives
//! without a change journal.
//!
//! What has been removed or renamed is taken out of the index in the order of the news. Everything
//! else only tells where to look: what is there now replaces what the index knew, and a folder that
//! the index does not have is read with everything in it. So it does no harm that the drive is
//! already further on than the news, because there will be more of them.
//!
//! Windows may report a path by the short 8.3 names of files and folders, which the index does not
//! know. The long name can be looked up as long as the short one exists, but by then it can belong
//! to something else. So whatever was taken out by a short name is looked at again.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use rayon::ThreadPool;
use rustyseek_core::time::filetime_to_unix;
use rustyseek_core::{DirId, Editor, EntryId, Facts, Refused, VolumeIndex, VolumeMeta, flag, name};
use rustyseek_win::{Action, Found, News};

use super::{Happened, Log, Shared};
use crate::Progress;
use crate::folders::{flags_of, may_enter, scan_with};

/// News or entries dealt with before searches get a turn.
const SLICE: usize = 1_000;
/// From this many paths in one folder on, listing the folder is quicker than asking for each.
const MANY: usize = 32;
/// New folders are read by this many threads.
const THREADS: usize = 4;
const BACKSLASH: u8 = b'\\';

/// A path below the root of the drive, as WTF-8 with backslashes.
type Relative = Vec<u8>;

pub struct Updater {
    root: PathBuf,
    /// Paths to look at, by their lower-case form. This order puts folders before their contents.
    touched: BTreeMap<Vec<u8>, Relative>,
    /// Folders in which something was removed by a short name, and those names.
    unclear: BTreeMap<Vec<u8>, (Relative, Vec<Vec<u8>>)>,
    /// The old path of something that is being renamed.
    renamed_from: Option<String>,
    /// Old paths by the lower-case form of the new ones, to describe what has happened.
    renamed: BTreeMap<Vec<u8>, String>,
    /// For reading new folders.
    pool: Option<ThreadPool>,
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

fn is_inside(path: &[u8], folder: &[u8]) -> bool {
    folder.is_empty() || path.strip_prefix(folder).is_some_and(|rest| rest.first() == Some(&BACKSLASH))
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
    /// `root` is the folder that the index begins with.
    pub fn new(root: PathBuf) -> Self {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(THREADS).build().ok();
        Self { root, touched: BTreeMap::new(), unclear: BTreeMap::new(), renamed_from: None, renamed: BTreeMap::new(), pool }
    }

    /// Whether everything noted so far has been dealt with.
    pub fn is_settled(&self) -> bool {
        self.touched.is_empty() && self.unclear.is_empty()
    }

    fn touch(&mut self, path: Relative) {
        self.touched.insert(folded(&path), path);
    }

    /// Takes out of the index what is no longer there, and notes where to look for the rest.
    pub fn note(&mut self, index: &Shared, news: &[News], log: &mut Log) {
        let mut long_folders = HashMap::new();
        for slice in news.chunks(SLICE) {
            // Finding out long names can take a while, so it happens before searches are held up.
            let paths: Vec<Reported> = slice.iter().map(|item| self.with_long_names(item, &mut long_folders)).collect();
            index.write(|index| {
                let mut editor = index.edit();
                for (item, path) in slice.iter().zip(paths) {
                    match item.action {
                        Action::Added | Action::Modified => self.touch(path.long),
                        Action::Removed => {
                            if let Some(entry) = self.take_out(&mut editor, path) {
                                log.removed(&editor, entry);
                                remove(&mut editor, entry);
                            }
                        }
                        Action::RenamedFrom => {
                            self.renamed_from = self.take_out(&mut editor, path).map(|entry| {
                                let old = super::path(&editor, entry);
                                remove(&mut editor, entry);
                                old
                            });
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
    }

    /// Finds what is to be removed. If it was only noted so far, it is enough to forget that.
    fn take_out(&mut self, editor: &mut Editor, path: Reported) -> Option<EntryId> {
        self.touched.remove(&folded(&path.long));
        let entry = find(editor, &path.long);
        let (folder, name) = split(&path.long);
        if entry.is_none() && can_be_short(name) {
            let (_, names) = self.unclear.entry(folded(folder)).or_insert_with(|| (folder.to_vec(), Vec::new()));
            names.push(name.to_vec());
        }
        if path.is_guess {
            self.touch(path.long);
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
        self.root.join(OsString::from_wide(&name::to_utf16(path)))
    }

    /// Looks at everything noted so far and changes the index accordingly.
    pub fn update(&mut self, index: &Shared, log: &mut Log) -> Result<(), Refused> {
        while !self.is_settled() {
            let new_folders = self.look_at_touched(index, log)?;
            for path in new_folders {
                self.add_contents(index, &path, log)?;
            }
            for (folder, names) in std::mem::take(&mut self.unclear).into_values() {
                self.compare(index, &folder, &names, log);
            }
        }
        // Whatever is left was not there any more.
        for from in std::mem::take(&mut self.renamed).into_values() {
            log.removed += 1;
            log.lines.iter_mut().for_each(|lines| lines.push(Happened::Removed(from.clone())));
        }
        Ok(())
    }

    /// Returns folders that are new in the index, so that their contents have to be added as well.
    fn look_at_touched(&mut self, index: &Shared, log: &mut Log) -> Result<Vec<Relative>, Refused> {
        let mut by_folder: BTreeMap<Vec<u8>, Vec<Relative>> = BTreeMap::new();
        for path in std::mem::take(&mut self.touched).into_values().filter(|path| !path.is_empty()) {
            by_folder.entry(folded(split(&path).0)).or_default().push(path);
        }
        let mut new_folders: Vec<(Vec<u8>, Relative)> = Vec::new();
        for (key, paths) in by_folder {
            // Reading the new folder will show everything in it.
            if new_folders.iter().any(|(new, _)| key == *new || is_inside(&key, new)) {
                continue;
            }
            let folder = split(&paths[0]).0.to_vec();
            if index.read(|index| find_folder(index, &folder).is_none()) {
                // It has gone again, or it is new although nobody has said so.
                self.touch(folder);
                continue;
            }
            for slice in self.look(&folder, &paths).chunks(SLICE) {
                index.write(|index| {
                    let mut editor = index.edit();
                    let Some(folder) = find_folder(&editor, &folder) else { return Ok(()) };
                    slice.iter().try_for_each(|(path, look)| {
                        let is_new_folder = self.apply(&mut editor, folder, path, look, log)?;
                        new_folders.extend(is_new_folder.then(|| (folded(path), path.clone())));
                        Ok::<_, Refused>(())
                    })
                })?;
            }
        }
        Ok(new_folders.into_iter().map(|(_, path)| path).collect())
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

    /// Returns whether this is a folder that the index did not have, so that its contents have to
    /// be added as well.
    fn apply(&mut self, editor: &mut Editor, folder: DirId, path: &[u8], look: &Look, log: &mut Log) -> Result<bool, Refused> {
        let mut entry = editor.find_name(folder, split(path).1);
        let found = match look {
            Look::Is(found) => found,
            Look::Unknown => return Ok(false),
            Look::Missing => {
                if let Some(entry) = entry {
                    log.removed(editor, entry);
                    remove(editor, entry);
                }
                return Ok(false);
            }
        };
        let (name, facts) = (wtf8(&found.name), facts(found));
        if let Some(other) = entry.filter(|entry| (editor.flags(*entry) ^ facts.flags) & flag::DIR != 0) {
            log.removed(editor, other);
            remove(editor, other);
            entry = None;
        }
        if let Some(entry) = entry {
            let before = log.before(editor, entry);
            let entry = editor.relocate(entry, folder, &name)?;
            editor.set_facts(entry, facts);
            log.changed(editor, before, entry, false);
            return Ok(false);
        }
        let entry = editor.insert(folder, &name, None, facts)?;
        match self.renamed.remove(&folded(path)) {
            Some(from) => log.moved(editor, from, entry),
            None => log.added(editor, entry),
        }
        Ok(may_enter(found.attributes, found.is_link))
    }

    /// Reads a folder that is new in the index, with everything below it.
    fn add_contents(&self, index: &Shared, path: &[u8], log: &mut Log) -> Result<(), Refused> {
        let meta = index.read(|index| VolumeMeta { unreadable: Vec::new(), ..index.meta.clone() });
        let contents = scan_with(self.pool.as_ref(), self.full(path), meta, &Progress::default());
        if let Some(top) = index.read(|index| find_folder(index, path)) {
            graft(index, top, &contents, log)?;
            index.write(|index| index.meta.unreadable.extend(contents.meta.unreadable.iter().cloned()));
        }
        Ok(())
    }

    /// Something in a folder has been removed by a short name. Removes from the index what the
    /// folder does not contain any more. What was removed can also have been a folder whose name is
    /// in use again, so folders that could be meant are read again.
    fn compare(&mut self, index: &Shared, folder: &[u8], short: &[Vec<u8>], log: &mut Log) {
        let Ok(listed) = list(&self.full(folder)) else { return };
        let removed: Vec<EntryId> = index.read(|index| {
            let Some(dir) = find_folder(index, folder) else { return Vec::new() };
            let is_removed = |entry: &EntryId| {
                let name = index.name(*entry);
                let is_meant = || index.is_dir(*entry) && short.iter().any(|short| can_stand_for(short, &name));
                !listed.contains_key(&folded(&name)) || is_meant()
            };
            index.entries().filter(|entry| index.parent_dir(*entry) == dir && is_removed(entry)).collect()
        });
        index.write(|index| {
            let mut editor = index.edit();
            for entry in removed {
                let mut path = folder.to_vec();
                push(&mut path, &editor.name(entry));
                self.touch(path);
                log.removed(&editor, entry);
                remove(&mut editor, entry);
            }
        });
    }
}

/// Removes a file, or a folder with everything in it.
fn remove(editor: &mut Editor, entry: EntryId) {
    if editor.is_dir(entry) && !editor.meta.unreadable.is_empty() {
        let folder = super::path(editor, entry);
        let is_inside = |path: &str| path.strip_prefix(&*folder).is_some_and(|rest| rest.is_empty() || rest.starts_with('\\'));
        editor.forget_unreadable(|item| is_inside(&item.path));
    }
    editor.remove(entry);
}

/// Adds all of `contents` to a folder of the index.
fn graft(index: &Shared, top: DirId, contents: &VolumeIndex, log: &mut Log) -> Result<(), Refused> {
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
                    let new = editor.insert(folder, &contents.name(entry), None, Facts { size, modified, flags, security: 0 })?;
                    log.added(&editor, new);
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
    use rustyseek_core::index::Key;
    use rustyseek_core::{Builder, NewEntry, Skip, Source, Track};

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
            Self { index: Shared::new(index), updater: Updater::new(folder.clone()), folder }
        }

        fn tell(&mut self, news: &[(Action, &str)]) {
            let news: Vec<News> = news.iter().map(|(action, path)| News { action: *action, path: path.encode_utf16().collect() }).collect();
            self.updater.note(&self.index, &news, &mut Log::detailed());
            self.updater.update(&self.index, &mut Log::detailed()).unwrap();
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
        graft(&volume, top, &contents, &mut log).unwrap();
        let mut paths: Vec<String> =
            volume.read(|index| index.entries().map(|entry| name::display(&index.path(entry)).into_owned()).collect());
        paths.sort();
        let below = ["a", r"a\b", r"a\b\c", r"a\b\c\deepest", r"a\b\in b", r"a\empty", "file"].map(|path| format!(r"X:\here\{path}"));
        let expected: Vec<String> = [r"X:\here".to_string()].into_iter().chain(below).chain([r"X:\other".to_string()]).collect();
        assert_eq!(paths, expected);
        assert_eq!(log.added, 7);
    }
}
