//! The in-memory index of one volume.
//!
//! Every file and folder is a row in a set of parallel arrays, about 60 bytes per row including
//! its name. Names sit back to back in one table so that a search is a single pass over
//! contiguous memory. A row refers to its folder by *directory number*, a dense numbering of the
//! folders only: renaming or moving a folder touches one row, never its contents.
//!
//! [`crate::edit`] changes an index in place: new rows are added at the end, and rows of deleted
//! files stay behind, empty, until the index is compacted.

use std::collections::{BTreeMap, VecDeque};
use std::hint::black_box;

use rayon::prelude::*;

use crate::edit::Tracker;
use crate::name::{self, SEPARATOR};
use crate::plain::PlainNames;
use crate::skip::SkipMap;
use crate::visible::new_version;

pub type EntryId = u32;
pub type DirId = u32;

/// The volume's root folder is always entry 0 and directory 0. Its name is empty.
pub const ROOT: EntryId = 0;

pub(crate) const NONE: u32 = u32::MAX;

/// Properties of an entry, combined in one byte.
pub mod flag {
    pub const DIR: u8 = 1;
    pub const HIDDEN: u8 = 2;
    pub const SYSTEM: u8 = 4;
    /// A link, junction, cloud placeholder or other special entry.
    pub const REPARSE: u8 = 8;
    /// Deleted since the index was built. Such a row has no name left and is never a result.
    pub const GONE: u8 = 16;
}

/// How an index was filled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// Directly from the NTFS master file table.
    Mft,
    /// By listing every folder.
    Folders,
}

/// The change journal position from which live updates can continue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Journal {
    pub id: u64,
    pub next_usn: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unreadable {
    pub path: String,
    pub reason: String,
    /// NTFS file record number, if that is what could not be read.
    pub record: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeMeta {
    /// Stays the same when the drive letter changes: the volume GUID path where there is one.
    pub id: String,
    /// Where the volume appears, with a trailing backslash: `C:\`.
    pub mount: String,
    pub label: String,
    pub file_system: String,
    /// Given to the medium when it was formatted, or 0 if that is unknown. The `id` can be that of the
    /// slot of a card reader, whatever card is in it.
    pub serial: u32,
    pub source: Source,
    /// Seconds since 1970, taken just before scanning began.
    pub scanned_at: i64,
    /// Whatever happened on the drive before this is in the index: at first the same as
    /// `scanned_at`, and later the last time that live updates had nothing left to do.
    pub current_at: i64,
    pub journal: Option<Journal>,
    pub unreadable: Vec<Unreadable>,
}

impl VolumeMeta {
    /// Describes a volume that is about to be scanned.
    pub fn new(id: impl Into<String>, mount: impl Into<String>, file_system: impl Into<String>, source: Source, scanned_at: i64) -> Self {
        Self {
            id: id.into(),
            mount: mount.into(),
            label: String::new(),
            file_system: file_system.into(),
            serial: 0,
            source,
            scanned_at,
            current_at: scanned_at,
            journal: None,
            unreadable: Vec::new(),
        }
    }

    /// Whether this can be the medium with that serial number and file system. Not everybody reports a
    /// serial number.
    pub fn is_of(&self, serial: u32, file_system: &str) -> bool {
        self.file_system == file_system && (self.serial == serial || self.serial == 0 || serial == 0)
    }
}

/// What an entry inherits from the folders above it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Place {
    pub hidden: bool,
    /// How far results from here move down the list.
    pub penalty: u8,
    /// Folders between here and the drive, or the folder that belongs to a user.
    pub depth: u8,
}

impl Place {
    /// The depth in `C:\Users`. What is in the folder of a user is as near as if it were on a drive of its
    /// own.
    const USERS: u8 = u8::MAX;

    /// The place inside a folder that is itself at `self`.
    pub fn inside(self, flags: u8, folded_name: &[u8]) -> Self {
        let depth = match self.depth {
            0 if folded_name == b"users" => Self::USERS,
            Self::USERS => 0,
            depth => (depth + 1).min(Self::USERS - 1),
        };
        Self { hidden: self.hidden || flags & flag::HIDDEN != 0, penalty: self.penalty.max(folder_penalty(folded_name)), depth }
    }
}

/// File sizes in four bytes each. The few files of 4 GB and more are kept separately. Folders have
/// no size; their directory number is kept here instead.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub(crate) struct Sizes {
    pub small: Vec<u32>,
    pub large: BTreeMap<EntryId, u64>,
}

impl Sizes {
    const LARGE: u32 = u32::MAX;

    pub fn get(&self, entry: usize) -> u64 {
        match self.small[entry] {
            Self::LARGE => self.large.get(&(entry as EntryId)).copied().unwrap_or(u64::from(Self::LARGE)),
            size => u64::from(size),
        }
    }

    pub fn set(&mut self, entry: usize, size: u64) {
        match u32::try_from(size) {
            Ok(small) if small != Self::LARGE => {
                if self.small[entry] == Self::LARGE {
                    self.large.remove(&(entry as EntryId));
                }
                self.small[entry] = small;
            }
            _ => {
                self.small[entry] = Self::LARGE;
                self.large.insert(entry as EntryId, size);
            }
        }
    }

    pub fn push(&mut self, size: u64) {
        self.small.push(0);
        self.set(self.small.len() - 1, size);
    }
}

/// Makes room for `extra` more elements. The arrays of an index are most of the program's memory,
/// so they grow by a sixteenth instead of doubling.
pub(crate) fn make_room<T>(array: &mut Vec<T>, extra: usize) {
    if array.capacity() - array.len() < extra {
        array.reserve_exact(extra.max(array.len() / 16));
    }
}

/// The arrays that are saved to disk. Everything else is derived from them.
#[derive(Clone, Default)]
pub(crate) struct Table {
    /// Names in lower case as WTF-8, each followed by [`SEPARATOR`]; a separator also precedes the
    /// first. While the index is being built, names have their original spelling.
    pub names: Vec<u8>,
    /// One bit per byte of `names`: which characters are capitals on disk. See [`name::fold`].
    pub capitals: Vec<u64>,
    /// Where each name begins, plus one final element: the length of `names`.
    pub name_start: Vec<u32>,
    pub parent: Vec<DirId>,
    pub size: Sizes,
    /// Last modification, seconds since 1970.
    pub modified: Vec<u32>,
    pub flags: Vec<u8>,
    /// NTFS file record number. Empty when the source is a folder scan.
    pub record: Vec<u32>,
    pub dir_entry: Vec<EntryId>,
    /// NTFS security ID of each folder. Empty when the source is a folder scan.
    pub dir_security: Vec<u32>,
}

/// Folders to which something has happened lately. Whoever remembers how many there had been the last time
/// can find out which ones are new.
#[derive(Clone, Debug, Default)]
pub struct Lately {
    count: u64,
    last: VecDeque<DirId>,
}

impl Lately {
    /// Older ones are forgotten.
    const MOST: usize = 4096;

    pub(crate) fn push(&mut self, folder: DirId) {
        if self.last.len() == Self::MOST {
            self.last.pop_front();
        }
        self.last.push_back(folder);
        self.count += 1;
    }

    /// How many there have been so far.
    pub fn count(&self) -> u64 {
        self.count
    }

    /// Those that came after the first `count`. `None` if some of them have been forgotten.
    pub fn since(&self, count: u64) -> Option<Vec<DirId>> {
        let new = usize::try_from(self.count.checked_sub(count)?).ok()?;
        Some(self.last.iter().skip(self.last.len().checked_sub(new)?).copied().collect())
    }
}

#[derive(Clone)]
pub struct VolumeIndex {
    pub meta: VolumeMeta,
    pub(crate) table: Table,
    pub(crate) skip: SkipMap,
    pub(crate) plain: PlainNames,
    pub(crate) places: Vec<Place>,
    /// The mount point in lower case without the final backslash: `c:`.
    pub(crate) root_name: Vec<u8>,
    /// Rows and directory numbers of deleted files and folders.
    pub(crate) gone: usize,
    pub(crate) gone_dirs: usize,
    /// Present while the index follows changes.
    pub(crate) tracker: Option<Tracker>,
    pub(crate) folders_version: u64,
    pub(crate) rows_version: u64,
    pub(crate) moved: Lately,
    pub(crate) doubted: Lately,
}

/// See [`VolumeIndex::wake`].
pub(crate) fn wake<T: Copy + Sync>(all: &[T]) {
    /// Pages for one thread at a time.
    const PART: usize = 64;
    let page = 4096 / size_of::<T>();
    all.par_chunks(PART * page).for_each(|part| part.iter().step_by(page).for_each(|one| _ = black_box(*one)));
}

impl VolumeIndex {
    /// Checks the table and computes everything derived from it.
    pub(crate) fn from_table(meta: VolumeMeta, mut table: Table) -> Result<Self, &'static str> {
        table.check()?;
        table.number_dirs()?;
        let is_gone = |flags: &&u8| **flags & flag::GONE != 0;
        let gone = table.flags.iter().filter(is_gone).count();
        let gone_dirs = table.flags.iter().filter(is_gone).filter(|flags| **flags & flag::DIR != 0).count();
        // Later on, the rows of such files would be moved to a folder that is not there any more.
        let is_lost = |(flags, parent): (&u8, &DirId)| {
            *flags & flag::GONE == 0 && table.flags[table.dir_entry[*parent as usize] as usize] & flag::GONE != 0
        };
        if gone_dirs > 0 && table.flags.iter().zip(&table.parent).any(is_lost) {
            return Err("files are in a folder that has been deleted");
        }
        let root_name = name::folded(meta.mount.trim_end_matches('\\'));
        let skip = SkipMap::new(&table.names, &table.name_start);
        let plain = PlainNames::new(&table.names, &table.name_start);
        let (folders_version, rows_version) = (new_version(), new_version());
        let (moved, doubted) = Default::default();
        let mut this = Self {
            meta,
            table,
            skip,
            plain,
            places: Vec::new(),
            root_name,
            gone,
            gone_dirs,
            tracker: None,
            folders_version,
            rows_version,
            moved,
            doubted,
        };
        this.places = this.derive_places()?;
        Ok(this)
    }

    /// Files and folders, including the root folder.
    pub fn len(&self) -> usize {
        self.table.flags.len() - self.gone
    }

    pub fn is_empty(&self) -> bool {
        self.len() <= 1
    }

    /// Folders, including the root folder.
    pub fn dir_count(&self) -> usize {
        self.table.dir_entry.len() - self.gone_dirs
    }

    /// All rows, including those of deleted files. Every [`EntryId`] is below this.
    pub fn rows(&self) -> usize {
        self.table.flags.len()
    }

    /// All directory numbers, including those of deleted folders. Every [`DirId`] is below this.
    pub fn dir_rows(&self) -> usize {
        self.table.dir_entry.len()
    }

    /// Changes whenever somebody may have to be shown more or less than before, because a folder has
    /// been moved or has other permissions, or folders have other numbers. New folders do not count.
    /// No two indexes ever have the same.
    pub fn folders_version(&self) -> u64 {
        self.folders_version
    }

    /// Changes whenever entries get other numbers. No two indexes ever have the same.
    pub fn rows_version(&self) -> u64 {
        self.rows_version
    }

    /// Folders that have got another path, or in which everything has been looked at again. Begins anew with
    /// each [`rows_version`](Self::rows_version), like the numbers of the folders.
    pub fn moved(&self) -> &Lately {
        &self.moved
    }

    /// Folders that may have got other permissions, on drives where the index does not know them. Begins anew
    /// like [`moved`](Self::moved).
    pub fn doubted(&self) -> &Lately {
        &self.doubted
    }

    /// Every file and folder except the root folder.
    pub fn entries(&self) -> impl Iterator<Item = EntryId> + '_ {
        (1..self.rows() as EntryId).filter(|entry| !self.is_gone(*entry))
    }

    /// Whether an entry has been removed. Its number stays unused until the index is compacted.
    pub fn is_gone(&self, entry: EntryId) -> bool {
        self.flags(entry) & flag::GONE != 0
    }

    /// The name exactly as on disk, as WTF-8.
    pub fn name(&self, entry: EntryId) -> Vec<u8> {
        let mut out = Vec::new();
        self.push_name(entry, &mut out);
        out
    }

    fn push_name(&self, entry: EntryId, out: &mut Vec<u8>) {
        let start = self.table.name_start[entry as usize] as usize;
        name::restore(out, self.folded_name(entry), |at| self.is_capital(start + at));
    }

    pub(crate) fn folded_name(&self, entry: EntryId) -> &[u8] {
        self.table.folded_name(entry)
    }

    /// The name in lower case and without accents.
    pub(crate) fn plain_name(&self, entry: EntryId) -> &[u8] {
        self.plain.get(entry).unwrap_or_else(|| self.folded_name(entry))
    }

    /// Whether the character at this position of the name table is a capital on disk.
    pub(crate) fn is_capital(&self, position: usize) -> bool {
        self.table.capitals[position / 64] >> (position % 64) & 1 != 0
    }

    pub fn flags(&self, entry: EntryId) -> u8 {
        self.table.flags[entry as usize]
    }

    pub fn is_dir(&self, entry: EntryId) -> bool {
        self.flags(entry) & flag::DIR != 0
    }

    /// Size in bytes; zero for folders.
    pub fn size(&self, entry: EntryId) -> u64 {
        if self.is_dir(entry) { 0 } else { self.table.size.get(entry as usize) }
    }

    /// The directory number of a folder; `None` for a file.
    pub fn dir_of(&self, entry: EntryId) -> Option<DirId> {
        self.is_dir(entry).then(|| self.table.size.small[entry as usize])
    }

    /// The directory number of the folder that contains `entry`.
    pub fn parent_dir(&self, entry: EntryId) -> DirId {
        self.table.parent[entry as usize]
    }

    /// The entry of the folder with a certain directory number.
    pub fn folder(&self, dir: DirId) -> EntryId {
        self.table.dir_entry[dir as usize]
    }

    /// Whether a folder is, or is inside, another one.
    pub fn is_inside(&self, folder: DirId, other: DirId) -> bool {
        let mut at = folder;
        while at != other && at != 0 {
            at = self.parent_dir(self.folder(at));
        }
        at == other
    }

    /// The NTFS file record number, if the index was read from the file table.
    pub fn record(&self, entry: EntryId) -> Option<u32> {
        self.table.record.get(entry as usize).copied().filter(|record| *record != NONE)
    }

    /// The NTFS security ID of a folder, if the index was read from the file table.
    pub fn security(&self, dir: DirId) -> Option<u32> {
        self.table.dir_security.get(dir as usize).copied()
    }

    /// Last modification in seconds since 1970.
    pub fn modified(&self, entry: EntryId) -> u32 {
        self.table.modified[entry as usize]
    }

    /// The folder that contains `entry`. The root contains itself.
    pub fn parent(&self, entry: EntryId) -> EntryId {
        self.table.dir_entry[self.table.parent[entry as usize] as usize]
    }

    pub(crate) fn place(&self, entry: EntryId) -> Place {
        self.places[self.table.parent[entry as usize] as usize]
    }

    /// Whether the "hide hidden and system files" setting covers this entry: it is hidden, is
    /// inside a hidden folder, or is a system file. A folder that merely has the system
    /// attribute stays visible, because Windows sets it on ordinary folders with a custom icon.
    pub fn is_hidden(&self, entry: EntryId) -> bool {
        let flags = self.flags(entry);
        flags & flag::HIDDEN != 0 || flags & (flag::SYSTEM | flag::DIR) == flag::SYSTEM || self.place(entry).hidden
    }

    /// Follows a drive that has been given another letter.
    pub fn set_mount(&mut self, mount: String) {
        self.root_name = name::folded(mount.trim_end_matches('\\'));
        self.meta.mount = mount;
    }

    /// The full path as WTF-8, suitable for [`name::to_utf16`].
    pub fn path(&self, entry: EntryId) -> Vec<u8> {
        self.path_within(entry, usize::MAX).unwrap_or_default()
    }

    /// The same, or `None` if it is longer than this many bytes. NTFS does not limit how deep folders can be
    /// inside each other, so a path can have millions.
    pub fn path_within(&self, entry: EntryId, most: usize) -> Option<Vec<u8>> {
        let mut chain = Vec::with_capacity(16);
        let (mut at, mut length) = (entry, self.meta.mount.len());
        while at != ROOT {
            chain.push(at);
            length += self.folded_name(at).len() + 1;
            if length > most {
                return None;
            }
            at = self.parent(at);
        }
        let mut path = self.meta.mount.as_bytes().to_vec();
        for (i, part) in chain.iter().rev().enumerate() {
            if i > 0 {
                path.push(b'\\');
            }
            self.push_name(*part, &mut path);
        }
        Some(path)
    }

    /// Groups every entry under its folder.
    pub fn children(&self) -> Children {
        let mut start = vec![0u32; self.table.dir_entry.len() + 1];
        for entry in self.entries() {
            start[self.parent_dir(entry) as usize + 1] += 1;
        }
        for i in 1..start.len() {
            start[i] += start[i - 1];
        }
        let mut next = start.clone();
        let mut entries = vec![0; self.len() - 1];
        for entry in self.entries() {
            let slot = &mut next[self.parent_dir(entry) as usize];
            entries[*slot as usize] = entry;
            *slot += 1;
        }
        Children { start, entries }
    }

    /// Bytes of memory held by this index.
    pub fn heap_bytes(&self) -> usize {
        fn bytes<T>(v: &Vec<T>) -> usize {
            v.capacity() * size_of::<T>()
        }
        let t = &self.table;
        bytes(&t.names)
            + bytes(&t.capitals)
            + bytes(&t.name_start)
            + bytes(&t.parent)
            + bytes(&t.size.small)
            + t.size.large.len() * 24
            + bytes(&t.modified)
            + bytes(&t.flags)
            + bytes(&t.record)
            + bytes(&t.dir_entry)
            + bytes(&t.dir_security)
            + bytes(&self.places)
            + self.skip.heap_bytes()
            + self.plain.heap_bytes()
            + self.tracker.as_ref().map_or(0, Tracker::heap_bytes)
    }

    pub fn name_bytes(&self) -> usize {
        self.table.names.len()
    }

    /// Reads a little from each page of memory that searches use. If nobody has searched for hours and other programs
    /// needed the memory, Windows has moved some of it to the disk. This brings it back before somebody waits for
    /// it. If all of it is there, that takes a fraction of a millisecond.
    pub fn wake(&self) {
        let t = &self.table;
        wake(&t.names);
        wake(&t.capitals);
        wake(&t.name_start);
        wake(&t.parent);
        wake(&t.size.small);
        wake(&t.modified);
        wake(&t.flags);
        wake(&t.dir_entry);
        wake(&self.places);
        self.skip.wake();
        self.plain.wake();
    }

    pub(crate) fn derive_places(&self) -> Result<Vec<Place>, &'static str> {
        let dirs = &self.table.dir_entry;
        let mut places: Vec<Option<Place>> = vec![None; dirs.len()];
        // Windows marks the root folder of a system drive hidden; that must not hide the drive.
        places[0] = Some(Place::default());
        let mut chain = Vec::new();
        for start in 0..dirs.len() {
            let mut dir = start;
            let mut place = loop {
                if let Some(known) = places[dir] {
                    break known;
                }
                chain.push(dir);
                if chain.len() > dirs.len() {
                    return Err("folders contain each other");
                }
                dir = self.table.parent[dirs[dir] as usize] as usize;
            };
            while let Some(dir) = chain.pop() {
                place = place.inside(self.flags(dirs[dir]), self.folded_name(dirs[dir]));
                places[dir] = Some(place);
            }
        }
        Ok(places.into_iter().flatten().collect())
    }
}

/// Entries grouped by folder; see [`VolumeIndex::children`].
pub struct Children {
    start: Vec<u32>,
    entries: Vec<EntryId>,
}

impl Children {
    pub fn of(&self, folder: DirId) -> &[EntryId] {
        &self.entries[self.start[folder as usize] as usize..self.start[folder as usize + 1] as usize]
    }
}

/// System internals and tool caches hold most of the files on a PC but are rarely what somebody
/// is looking for, so matches inside them are listed lower.
fn folder_penalty(folded_name: &[u8]) -> u8 {
    match folded_name {
        b"$recycle.bin"
        | b"system volume information"
        | b"$windows.~bt"
        | b"windows.old"
        | b"winsxs"
        | b"servicing"
        | b"softwaredistribution"
        | b"node_modules"
        | b".git"
        | b"__pycache__" => 200,
        b"windows" | b"appdata" | b"programdata" | b"temp" | b"tmp" | b"cache" | b".cache" | b".cargo" | b".rustup" | b".nuget"
        | b".gradle" | b".npm" | b"site-packages" => 120,
        b"program files" | b"program files (x86)" => 60,
        _ => 0,
    }
}

/// The name that covers `position` in a table of names, searching forward from `from`.
pub(crate) fn name_at(starts: &[u32], position: usize, from: usize) -> usize {
    let (mut low, mut step) = (from, 1);
    while low + step < starts.len() && starts[low + step] as usize <= position {
        low += step;
        step *= 2;
    }
    let high = (low + step).min(starts.len());
    low + starts[low..high].partition_point(|start| *start as usize <= position) - 1
}

impl Table {
    pub fn folded_name(&self, entry: EntryId) -> &[u8] {
        let at = entry as usize;
        &self.names[self.name_start[at] as usize..self.name_start[at + 1] as usize - 1]
    }

    /// Rejects a table whose arrays disagree, so that the rest of the code can index freely.
    fn check(&self) -> Result<(), &'static str> {
        let count = self.flags.len();
        let dirs = self.dir_entry.len();
        let same_length = self.parent.len() == count && self.size.small.len() == count && self.modified.len() == count;
        if count == 0
            || !same_length
            || self.name_start.len() != count + 1
            || self.capitals.len() != self.names.len().div_ceil(64)
            || !(self.record.is_empty() || self.record.len() == count)
            || !(self.dir_security.is_empty() || self.dir_security.len() == dirs)
        {
            return Err("columns have different lengths");
        }
        if self.name_start[0] != 1
            || self.name_start[count] as usize != self.names.len()
            || !self.name_start.windows(2).all(|w| w[0] < w[1])
            || !self.name_start.iter().all(|start| self.names[*start as usize - 1] == SEPARATOR)
        {
            return Err("name offsets are out of order");
        }
        if self.dir_entry.first() != Some(&ROOT)
            || self.parent[0] != 0
            || !self.parent.iter().all(|dir| (*dir as usize) < dirs)
            || !self.dir_entry.iter().all(|e| self.flags.get(*e as usize).is_some_and(|f| f & flag::DIR != 0))
        {
            return Err("folder references are out of range");
        }
        if self.flags[0] & flag::GONE != 0 {
            return Err("the root folder is missing");
        }
        Ok(())
    }

    /// Writes down the directory number of every folder in place of its size.
    fn number_dirs(&mut self) -> Result<(), &'static str> {
        const DAMAGED: &str = "folders are numbered wrongly";
        for (dir, entry) in self.dir_entry.iter().enumerate() {
            self.size.small[*entry as usize] = dir as DirId;
        }
        let numbered = self.dir_entry.iter().enumerate().all(|(dir, entry)| self.size.small[*entry as usize] == dir as DirId);
        let folders = self.flags.iter().filter(|flags| **flags & flag::DIR != 0).count();
        if numbered && folders == self.dir_entry.len() { Ok(()) } else { Err(DAMAGED) }
    }

    /// Closes the gaps left by rows marked [`flag::GONE`], moving the others down in place. Returns
    /// the new number of each folder.
    pub fn squeeze(&mut self) -> Vec<DirId> {
        let mut new_dir = vec![NONE; self.dir_entry.len()];
        let mut dirs = 0;
        for dir in 0..self.dir_entry.len() {
            if self.flags[self.dir_entry[dir] as usize] & flag::GONE == 0 {
                new_dir[dir] = dirs as DirId;
                if !self.dir_security.is_empty() {
                    self.dir_security[dirs] = self.dir_security[dir];
                }
                dirs += 1;
            }
        }
        let mut large = BTreeMap::new();
        let (mut kept, mut end) = (0usize, 1usize);
        for row in 0..self.flags.len() {
            let name = self.name_start[row] as usize..self.name_start[row + 1] as usize;
            if self.flags[row] & flag::GONE != 0 {
                continue;
            }
            self.name_start[kept] = end as u32;
            self.names.copy_within(name.clone(), end);
            if !self.capitals.is_empty() {
                move_bits(&mut self.capitals, name.start, end, name.len());
            }
            end += name.len();
            self.parent[kept] = new_dir[self.parent[row] as usize];
            self.size.small[kept] = self.size.small[row];
            if self.flags[row] & flag::DIR != 0 {
                let dir = new_dir[self.size.small[row] as usize];
                self.size.small[kept] = dir;
                self.dir_entry[dir as usize] = kept as EntryId;
            } else if let Some(size) = self.size.large.get(&(row as EntryId)) {
                large.insert(kept as EntryId, *size);
            }
            self.modified[kept] = self.modified[row];
            self.flags[kept] = self.flags[row];
            if !self.record.is_empty() {
                self.record[kept] = self.record[row];
            }
            kept += 1;
        }
        self.name_start[kept] = end as u32;
        self.names.truncate(end);
        if !self.capitals.is_empty() {
            self.capitals.truncate(end.div_ceil(64));
            let unused = end.next_multiple_of(64) - end;
            if unused > 0 {
                self.capitals[end / 64] &= u64::MAX >> unused;
            }
        }
        self.name_start.truncate(kept + 1);
        self.parent.truncate(kept);
        self.size.small.truncate(kept);
        self.size.large = large;
        self.modified.truncate(kept);
        self.flags.truncate(kept);
        self.record.truncate(kept);
        self.dir_entry.truncate(dirs);
        self.dir_security.truncate(dirs);
        new_dir
    }

    fn shrink(&mut self) {
        self.names.shrink_to_fit();
        self.name_start.shrink_to_fit();
        self.parent.shrink_to_fit();
        self.size.small.shrink_to_fit();
        self.modified.shrink_to_fit();
        self.flags.shrink_to_fit();
        self.record.shrink_to_fit();
        self.dir_entry.shrink_to_fit();
        self.dir_security.shrink_to_fit();
    }
}

/// Moves a run of bits towards the beginning.
fn move_bits(bits: &mut [u64], from: usize, to: usize, count: usize) {
    let mut done = 0;
    while done < count {
        let step = (count - done).min(64 - (to + done) % 64);
        let (word, shift) = ((from + done) / 64, (from + done) % 64);
        let mut value = bits[word] >> shift;
        if shift + step > 64 {
            value |= bits[word + 1] << (64 - shift);
        }
        write_bits(bits, to + done, step, value);
        done += step;
    }
}

/// Writes up to 64 bits that all belong to the same word.
pub(crate) fn write_bits(bits: &mut [u64], at: usize, count: usize, value: u64) {
    debug_assert!(count > 0 && at % 64 + count <= 64);
    let mask = (u64::MAX >> (64 - count)) << (at % 64);
    let word = &mut bits[at / 64];
    *word = *word & !mask | value << (at % 64) & mask;
}

/// Names a folder while the index is being built: its NTFS record number and sequence number, or
/// a running number during a folder scan. A reference whose sequence number no longer matches
/// points at a folder that has been deleted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    pub number: u32,
    pub sequence: u16,
}

pub struct NewEntry<'a> {
    pub name: &'a [u8],
    pub parent: Key,
    /// For folders, how their contents refer to them. For files, only the number is kept.
    pub key: Key,
    pub size: u64,
    pub modified: u32,
    pub flags: u8,
    /// NTFS security ID; kept for folders only.
    pub security: u32,
}

/// Collects entries in any order and turns them into a [`VolumeIndex`].
pub struct Builder {
    table: Table,
    parent_sequence: Vec<u16>,
    dir_sequence: Vec<u16>,
}

/// The index addresses at most 2^32 entries and 4 GB of names per volume.
#[derive(Debug, PartialEq, Eq)]
pub struct Full;

/// Folders that are not to be in the index, by the numbers of their keys.
#[derive(Clone, Copy, Debug, Default)]
pub struct Skip {
    /// Left out with everything below it.
    pub folder: Option<u32>,
    /// Folders in here have been deleted, and only empty folders can be deleted. Whatever seems to
    /// be inside one of them has been moved out at the last moment, and counts as lost.
    pub trash: Option<u32>,
}

impl Builder {
    pub fn new(root: Key) -> Self {
        let mut this = Self { table: Table::default(), parent_sequence: Vec::new(), dir_sequence: Vec::new() };
        this.table.names.push(SEPARATOR);
        this.table.name_start.push(1);
        this.push(NewEntry { name: b"", parent: root, key: root, size: 0, modified: 0, flags: flag::DIR, security: 0 })
            .expect("an empty builder has room");
        this
    }

    /// Makes room for `entries` more entries without over-allocating.
    pub fn reserve(&mut self, entries: usize) {
        let t = &mut self.table;
        t.name_start.reserve_exact(entries);
        t.parent.reserve_exact(entries);
        t.size.small.reserve_exact(entries);
        t.modified.reserve_exact(entries);
        t.flags.reserve_exact(entries);
        t.record.reserve_exact(entries);
        self.parent_sequence.reserve_exact(entries);
    }

    pub fn push(&mut self, new: NewEntry<'_>) -> Result<EntryId, Full> {
        let t = &mut self.table;
        let end = t.names.len() + new.name.len() + 1;
        let entry = u32::try_from(t.flags.len()).ok().filter(|e| *e < NONE - 1).ok_or(Full)?;
        let end = u32::try_from(end).map_err(|_| Full)?;
        if t.names.capacity() < end as usize {
            // Grow by an eighth instead of doubling; this is the largest array.
            let extra = (t.names.len() / 8).max(new.name.len() + 1).max(1 << 16);
            t.names.reserve_exact(extra);
        }
        let start = t.names.len();
        t.names.extend_from_slice(new.name);
        // Only a damaged disk can produce a separator inside a name.
        t.names[start..].iter_mut().filter(|b| **b == SEPARATOR).for_each(|b| *b = b'?');
        t.names.push(SEPARATOR);
        t.name_start.push(end);
        t.parent.push(new.parent.number);
        self.parent_sequence.push(new.parent.sequence);
        t.size.push(new.size);
        t.modified.push(new.modified);
        t.flags.push(new.flags);
        t.record.push(new.key.number);
        if new.flags & flag::DIR != 0 {
            t.dir_entry.push(entry);
            t.dir_security.push(new.security);
            self.dir_sequence.push(new.key.sequence);
        }
        Ok(entry)
    }

    pub fn len(&self) -> usize {
        self.table.flags.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() <= 1
    }

    pub fn set_size(&mut self, entry: EntryId, size: u64) {
        self.table.size.set(entry as usize, size);
    }

    /// Fills in what is known about the root folder once its own record has been read.
    pub fn set_root(&mut self, modified: u32, security: u32) {
        self.table.modified[0] = modified;
        self.table.dir_security[0] = security;
    }

    /// Connects entries to their folders. Entries whose folder does not exist are left out and
    /// returned.
    pub fn finish(mut self, meta: VolumeMeta, skip: Skip) -> (VolumeIndex, Vec<Lost>) {
        let lost = self.connect(skip);
        if meta.source == Source::Folders {
            self.table.record = Vec::new();
            self.table.dir_security = Vec::new();
        }
        self.table.capitals = name::fold(&mut self.table.names);
        self.table.shrink();
        drop((self.parent_sequence, self.dir_sequence));
        let index = VolumeIndex::from_table(meta, self.table).expect("the builder produces consistent tables");
        (index, lost)
    }

    fn connect(&mut self, skip: Skip) -> Vec<Lost> {
        #[derive(Clone, Copy, PartialEq)]
        enum State {
            Unknown,
            Visiting,
            Attached,
            Lost,
            Skipped,
            /// [`Skip::trash`]
            Trash,
            /// Directly inside that.
            Deleted,
        }
        let t = &mut self.table;
        let numbers = t.dir_entry.iter().map(|e| t.record[*e as usize]);
        let mut dir_of = vec![NONE; numbers.clone().max().unwrap_or(0) as usize + 1];
        for (dir, number) in numbers.enumerate() {
            dir_of[number as usize] = dir as DirId;
        }
        let find = |number: u32| dir_of.get(number as usize).copied().filter(|dir| *dir != NONE);

        t.parent[0] = 0;
        for (parent, sequence) in t.parent.iter_mut().zip(&self.parent_sequence).skip(1) {
            *parent = find(*parent).filter(|dir| self.dir_sequence[*dir as usize] == *sequence).unwrap_or(NONE);
        }

        // Follow each folder up to one whose state is known, then mark the whole chain.
        let mut state = vec![State::Unknown; t.dir_entry.len()];
        for (number, skipped) in [(skip.folder, State::Skipped), (skip.trash, State::Trash)] {
            if let Some(dir) = number.and_then(find) {
                state[dir as usize] = skipped;
            }
        }
        state[0] = State::Attached;
        let mut chain = Vec::new();
        for start in 0..state.len() {
            let mut dir = start;
            let mut outcome = loop {
                match state[dir] {
                    State::Unknown => {
                        state[dir] = State::Visiting;
                        chain.push(dir);
                        match t.parent[t.dir_entry[dir] as usize] {
                            NONE => break State::Lost,
                            parent => dir = parent as usize,
                        }
                    }
                    // Folders that contain each other exist only on damaged disks.
                    State::Visiting => break State::Lost,
                    known => break known,
                }
            };
            while let Some(dir) = chain.pop() {
                outcome = match outcome {
                    State::Trash => State::Deleted,
                    State::Deleted => State::Lost,
                    other => other,
                };
                state[dir] = outcome;
            }
        }

        if state.iter().all(|s| *s == State::Attached) && !t.parent.contains(&NONE) {
            return Vec::new();
        }

        t.number_dirs().expect("the builder numbers every folder once");
        let mut lost = Vec::new();
        for entry in 0..t.flags.len() {
            let parent_state = match t.parent[entry] {
                NONE => State::Lost,
                dir => state[dir as usize],
            };
            let own_state = if t.flags[entry] & flag::DIR != 0 { state[t.size.small[entry] as usize] } else { State::Attached };
            if matches!(parent_state, State::Lost | State::Deleted) {
                lost.push(Lost { record: t.record[entry], name: name::display(t.folded_name(entry as EntryId)).into_owned() });
            }
            if parent_state != State::Attached || own_state != State::Attached {
                t.flags[entry] |= flag::GONE;
            }
        }
        t.squeeze();
        lost
    }
}

/// An entry that was left out because its folder does not exist, or no longer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lost {
    /// NTFS file record number.
    pub record: u32,
    pub name: String,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn meta(mount: &str) -> VolumeMeta {
        VolumeMeta { label: "Test".into(), ..VolumeMeta::new(format!("test {mount}"), mount, "NTFS", Source::Mft, 1_700_000_000) }
    }

    pub const ROOT_KEY: Key = Key { number: 5, sequence: 5 };

    pub fn dir(builder: &mut Builder, number: u32, parent: Key, name: &str, flags: u8) -> Key {
        let key = Key { number, sequence: 1 };
        builder
            .push(NewEntry { name: name.as_bytes(), parent, key, size: 0, modified: 10, flags: flags | flag::DIR, security: 7 })
            .unwrap();
        key
    }

    pub fn file(builder: &mut Builder, parent: Key, name: &str, size: u64, modified: u32, flags: u8) {
        let key = Key { number: 1000 + builder.len() as u32, sequence: 1 };
        builder.push(NewEntry { name: name.as_bytes(), parent, key, size, modified, flags, security: 0 }).unwrap();
    }

    pub fn paths(index: &VolumeIndex) -> Vec<String> {
        let mut all: Vec<String> = index.entries().map(|e| String::from_utf8(index.path(e)).unwrap()).collect();
        all.sort();
        all
    }

    #[test]
    fn media_in_the_same_place_are_told_apart() {
        let card = VolumeMeta { serial: 7, file_system: "exFAT".into(), ..meta("E:\\") };
        assert!(card.is_of(7, "exFAT") && !card.is_of(8, "exFAT") && !card.is_of(7, "FAT32"));
        assert!(card.is_of(0, "exFAT") && !card.is_of(0, "FAT32"));
        let unknown = VolumeMeta { serial: 0, ..card };
        assert!(unknown.is_of(7, "exFAT") && !unknown.is_of(7, "FAT32"));
    }

    #[test]
    fn an_index_of_any_size_can_be_woken() {
        for len in [0, 1, 4_095, 4_096, 4_097, 300_000] {
            wake(&vec![7_u8; len]);
            wake(&vec![7_u64; len]);
            wake(&vec![Place::default(); len]);
        }
        let mut b = Builder::new(ROOT_KEY);
        dir(&mut b, 40, ROOT_KEY, "Résumé", 0);
        b.finish(meta("C:\\"), Skip::default()).0.wake();
    }

    #[test]
    fn paths_follow_folders_in_any_order() {
        let mut b = Builder::new(ROOT_KEY);
        // Children arrive before their parents, as they can in an MFT.
        let docs = Key { number: 40, sequence: 1 };
        file(&mut b, docs, "report.pdf", 12, 99, 0);
        let year = Key { number: 50, sequence: 1 };
        file(&mut b, year, "tax.xlsx", 5, 98, 0);
        dir(&mut b, 50, docs, "2024", 0);
        dir(&mut b, 40, ROOT_KEY, "Docs", 0);
        let (index, lost) = b.finish(meta("C:\\"), Skip::default());
        assert!(lost.is_empty());
        assert_eq!(paths(&index), ["C:\\Docs", "C:\\Docs\\2024", "C:\\Docs\\2024\\tax.xlsx", "C:\\Docs\\report.pdf"]);
        assert_eq!(index.path(ROOT), b"C:\\");
        let deepest = index.entries().max_by_key(|entry| index.path(*entry).len()).unwrap();
        let path = index.path(deepest);
        // With one byte to spare for a separator.
        assert_eq!([path.len() + 1, path.len() - 1].map(|most| index.path_within(deepest, most)), [Some(path), None]);
        assert_eq!(index.dir_count(), 3);
    }

    #[test]
    fn stale_references_loops_and_skipped_trees_are_left_out() {
        let mut b = Builder::new(ROOT_KEY);
        let keep = dir(&mut b, 40, ROOT_KEY, "keep", 0);
        file(&mut b, keep, "a.txt", 1, 1, 0);
        let system = dir(&mut b, 11, ROOT_KEY, "$Extend", 0);
        let below = dir(&mut b, 41, system, "$RmMetadata", 0);
        file(&mut b, below, "$Repair", 1, 1, 0);
        let trash = dir(&mut b, 24, system, "$Deleted", 0);
        file(&mut b, trash, "0123", 1, 1, 0);
        let deleted = dir(&mut b, 43, trash, "4567", 0);
        let moved = dir(&mut b, 44, deleted, "moved out", 0);
        file(&mut b, moved, "and what is inside", 1, 1, 0);
        file(&mut b, Key { number: 40, sequence: 9 }, "reused folder.txt", 1, 1, 0);
        file(&mut b, Key { number: 777, sequence: 1 }, "no folder.txt", 1, 1, 0);
        dir(&mut b, 60, Key { number: 61, sequence: 1 }, "loop a", 0);
        dir(&mut b, 61, Key { number: 60, sequence: 1 }, "loop b", 0);
        file(&mut b, Key { number: 61, sequence: 1 }, "in loop.txt", 1, 1, 0);
        file(&mut b, keep, "b.txt", 2, 3, flag::HIDDEN);
        let (index, mut lost) = b.finish(meta("C:\\"), Skip { folder: Some(11), trash: Some(24) });
        lost.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(paths(&index), ["C:\\keep", "C:\\keep\\a.txt", "C:\\keep\\b.txt"]);
        let names: Vec<&str> = lost.iter().map(|lost| lost.name.as_str()).collect();
        assert_eq!(names, ["and what is inside", "in loop.txt", "loop a", "loop b", "moved out", "no folder.txt", "reused folder.txt"]);
        assert_eq!((lost[2].record, lost[3].record, lost[4].record), (60, 61, 44));
        let b = (1..index.len() as u32).find(|e| index.name(*e) == b"b.txt").unwrap();
        assert_eq!((index.size(b), index.modified(b), index.flags(b)), (2, 3, flag::HIDDEN));
    }

    #[test]
    fn hidden_is_inherited_but_the_root_and_system_folders_do_not_hide_everything() {
        let mut b = Builder::new(ROOT_KEY);
        let app_data = dir(&mut b, 40, ROOT_KEY, "AppData", flag::HIDDEN);
        let inner = dir(&mut b, 41, app_data, "Local", 0);
        file(&mut b, inner, "cache.bin", 1, 1, 0);
        let custom_icon = dir(&mut b, 42, ROOT_KEY, "Projects", flag::SYSTEM);
        file(&mut b, custom_icon, "plan.txt", 1, 1, 0);
        file(&mut b, ROOT_KEY, "pagefile.sys", 1, 1, flag::SYSTEM);
        b.table.flags[0] |= flag::HIDDEN | flag::SYSTEM;
        let (index, _) = b.finish(meta("C:\\"), Skip::default());
        let hidden: Vec<String> =
            (1..index.len() as u32).filter(|e| index.is_hidden(*e)).map(|e| String::from_utf8(index.name(e)).unwrap()).collect();
        assert_eq!(hidden, ["AppData", "Local", "cache.bin", "pagefile.sys"]);
    }

    #[test]
    fn children_groups_every_entry_once() {
        let index = crate::synth::volume(5_000, 3);
        let children = index.children();
        let mut seen = vec![false; index.len()];
        for folder in (0..index.len() as u32).filter(|e| index.is_dir(*e)) {
            for child in children.of(index.dir_of(folder).unwrap()) {
                assert_eq!(index.parent(*child), folder);
                assert!(!std::mem::replace(&mut seen[*child as usize], true));
            }
        }
        assert_eq!(seen.iter().filter(|s| **s).count(), index.len() - 1);
    }

    #[test]
    fn entry_lookup_by_position() {
        let index = crate::synth::volume(3_000, 9);
        for entry in (0..index.len()).step_by(7) {
            let start = index.table.name_start[entry] as usize;
            for from in [0, entry / 2, entry] {
                assert_eq!(name_at(&index.table.name_start, start, from), entry);
                assert_eq!(name_at(&index.table.name_start, index.table.name_start[entry + 1] as usize - 1, from), entry);
            }
        }
    }

    #[test]
    fn sizes_of_every_magnitude() {
        let mut sizes = Sizes::default();
        let values = [0, 1, u64::from(u32::MAX) - 1, u64::from(u32::MAX), 1 << 32, u64::MAX];
        values.iter().for_each(|v| sizes.push(*v));
        assert_eq!((0..6).map(|i| sizes.get(i)).collect::<Vec<_>>(), values);
        assert_eq!(sizes.large.len(), 3);
        sizes.set(5, 7);
        sizes.set(0, 1 << 40);
        assert_eq!((sizes.get(5), sizes.get(0), sizes.large.len()), (7, 1 << 40, 3));
    }

    #[test]
    fn a_separator_inside_a_name_is_replaced() {
        let mut b = Builder::new(ROOT_KEY);
        b.push(NewEntry {
            name: b"a\0b",
            parent: ROOT_KEY,
            key: Key { number: 9, sequence: 1 },
            size: 0,
            modified: 0,
            flags: 0,
            security: 0,
        })
        .unwrap();
        let (index, _) = b.finish(meta("C:\\"), Skip::default());
        assert_eq!(index.name(1), b"a?b");
    }
}
