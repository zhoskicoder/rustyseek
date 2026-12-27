//! The in-memory index of one volume.
//!
//! Every file and folder is a row in a set of parallel arrays, about 60 bytes per row including
//! its name. Names sit back to back in one table so that a search is a single pass over
//! contiguous memory. A row refers to its folder by *directory number*, a dense numbering of the
//! folders only: renaming or moving a folder touches one row, never its contents.

use std::collections::BTreeMap;

use crate::name::{self, SEPARATOR};
use crate::skip::SkipMap;

pub type EntryId = u32;
pub type DirId = u32;

/// The volume's root folder is always entry 0 and directory 0. Its name is empty.
pub const ROOT: EntryId = 0;

const NONE: u32 = u32::MAX;

/// Properties of an entry, combined in one byte.
pub mod flag {
    pub const DIR: u8 = 1;
    pub const HIDDEN: u8 = 2;
    pub const SYSTEM: u8 = 4;
    /// A link, junction, cloud placeholder or other special entry.
    pub const REPARSE: u8 = 8;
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
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeMeta {
    /// Stays the same when the drive letter changes: the volume GUID path where there is one.
    pub id: String,
    /// Where the volume appears, with a trailing backslash: `C:\`.
    pub mount: String,
    pub label: String,
    pub file_system: String,
    pub source: Source,
    /// Seconds since 1970, taken just before scanning began.
    pub scanned_at: i64,
    pub journal: Option<Journal>,
    pub unreadable: Vec<Unreadable>,
}

/// What an entry inherits from the folders above it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Place {
    pub hidden: bool,
    /// How far results from here move down the list.
    pub penalty: u8,
    pub depth: u8,
}

/// File sizes in four bytes each. The few files of 4 GB and more are kept separately.
#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct Sizes {
    pub small: Vec<u32>,
    pub large: BTreeMap<EntryId, u64>,
}

impl Sizes {
    const LARGE: u32 = u32::MAX;

    fn get(&self, entry: usize) -> u64 {
        match self.small[entry] {
            Self::LARGE => self.large.get(&(entry as EntryId)).copied().unwrap_or(u64::from(Self::LARGE)),
            size => u64::from(size),
        }
    }

    fn set(&mut self, entry: usize, size: u64) {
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

    fn push(&mut self, size: u64) {
        self.small.push(0);
        self.set(self.small.len() - 1, size);
    }
}

/// The arrays that are saved to disk. Everything else is derived from them.
#[derive(Default)]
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

pub struct VolumeIndex {
    pub meta: VolumeMeta,
    pub(crate) table: Table,
    pub(crate) skip: SkipMap,
    pub(crate) places: Vec<Place>,
    /// The mount point in lower case without the final backslash: `c:`.
    pub(crate) root_name: Vec<u8>,
}

impl VolumeIndex {
    /// Checks the table and computes everything derived from it.
    pub(crate) fn from_table(meta: VolumeMeta, table: Table) -> Result<Self, &'static str> {
        table.check()?;
        let root_name = name::folded(meta.mount.trim_end_matches('\\'));
        let skip = SkipMap::new(&table.names, &table.name_start);
        let mut this = Self { meta, table, skip, places: Vec::new(), root_name };
        this.places = this.derive_places()?;
        Ok(this)
    }

    /// Files and folders, including the root folder.
    pub fn len(&self) -> usize {
        self.table.flags.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() <= 1
    }

    pub fn dir_count(&self) -> usize {
        self.table.dir_entry.len()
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
        let at = entry as usize;
        &self.table.names[self.table.name_start[at] as usize..self.table.name_start[at + 1] as usize - 1]
    }

    /// Whether the character at this position of the name table is a capital on disk.
    pub(crate) fn is_capital(&self, position: usize) -> bool {
        self.table.capitals[position / 64] >> (position % 64) & 1 != 0
    }

    /// The entry whose name covers `position` in the name table, searching forward from `from`.
    pub(crate) fn entry_at(&self, position: usize, from: usize) -> usize {
        let starts = &self.table.name_start;
        let (mut low, mut step) = (from, 1);
        while low + step < starts.len() && starts[low + step] as usize <= position {
            low += step;
            step *= 2;
        }
        let high = (low + step).min(starts.len());
        low + starts[low..high].partition_point(|start| *start as usize <= position) - 1
    }

    pub fn flags(&self, entry: EntryId) -> u8 {
        self.table.flags[entry as usize]
    }

    pub fn is_dir(&self, entry: EntryId) -> bool {
        self.flags(entry) & flag::DIR != 0
    }

    /// Size in bytes; zero for folders.
    pub fn size(&self, entry: EntryId) -> u64 {
        self.table.size.get(entry as usize)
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
        let mut chain = Vec::with_capacity(16);
        let mut at = entry;
        while at != ROOT {
            chain.push(at);
            at = self.parent(at);
        }
        let mut path = self.meta.mount.as_bytes().to_vec();
        for (i, part) in chain.iter().rev().enumerate() {
            if i > 0 {
                path.push(b'\\');
            }
            self.push_name(*part, &mut path);
        }
        path
    }

    /// Groups every entry under its folder.
    pub fn children(&self) -> Children {
        let mut start = vec![0u32; self.dir_count() + 1];
        for parent in &self.table.parent[1..] {
            start[*parent as usize + 1] += 1;
        }
        for i in 1..start.len() {
            start[i] += start[i - 1];
        }
        let mut next = start.clone();
        let mut entries = vec![0; self.len() - 1];
        for (i, parent) in self.table.parent[1..].iter().enumerate() {
            let slot = &mut next[*parent as usize];
            entries[*slot as usize] = i as EntryId + 1;
            *slot += 1;
        }
        let dir_of = self.table.dir_entry.iter().enumerate().map(|(dir, entry)| (*entry, dir as DirId)).collect();
        Children { start, entries, dir_of }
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
    }

    pub fn name_bytes(&self) -> usize {
        self.table.names.len()
    }

    fn derive_places(&self) -> Result<Vec<Place>, &'static str> {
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
                let entry = dirs[dir];
                place = Place {
                    hidden: place.hidden || self.flags(entry) & flag::HIDDEN != 0,
                    penalty: place.penalty.max(folder_penalty(self.folded_name(entry))),
                    depth: place.depth.saturating_add(1),
                };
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
    dir_of: std::collections::HashMap<EntryId, DirId>,
}

impl Children {
    pub fn of(&self, folder: EntryId) -> &[EntryId] {
        match self.dir_of.get(&folder) {
            Some(&dir) => &self.entries[self.start[dir as usize] as usize..self.start[dir as usize + 1] as usize],
            None => &[],
        }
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

impl Table {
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
        Ok(())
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

    /// Connects entries to their folders. Folders whose key number is in `skip` are left out
    /// with everything below them. Entries whose folder does not exist are left out as well;
    /// their names are returned.
    pub fn finish(mut self, meta: VolumeMeta, skip: &[u32]) -> (VolumeIndex, Vec<String>) {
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

    fn connect(&mut self, skip: &[u32]) -> Vec<String> {
        #[derive(Clone, Copy, PartialEq)]
        enum State {
            Unknown,
            Visiting,
            Attached,
            Lost,
            Skipped,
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
        for dir in skip.iter().filter_map(|number| find(*number)) {
            state[dir as usize] = State::Skipped;
        }
        state[0] = State::Attached;
        let mut chain = Vec::new();
        for start in 0..state.len() {
            let mut dir = start;
            let outcome = loop {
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
            chain.drain(..).for_each(|dir| state[dir] = outcome);
        }

        let mut own_dir = vec![NONE; 0];
        if state.iter().any(|s| *s != State::Attached) || t.parent.contains(&NONE) {
            own_dir = vec![NONE; t.flags.len()];
            for (dir, entry) in t.dir_entry.iter().enumerate() {
                own_dir[*entry as usize] = dir as DirId;
            }
        }
        if own_dir.is_empty() {
            return Vec::new();
        }

        // Close the gaps left by dropped entries, moving rows down in place.
        let mut lost = Vec::new();
        let mut sizes = Sizes::default();
        let mut new_dir = vec![NONE; state.len()];
        let (mut kept, mut kept_dirs, mut name_end) = (0usize, 0usize, 1usize);
        for entry in 0..t.flags.len() {
            let parent_state = match t.parent[entry] {
                NONE => State::Lost,
                dir => state[dir as usize],
            };
            let own_state = match own_dir[entry] {
                NONE => State::Attached,
                dir => state[dir as usize],
            };
            let name = t.name_start[entry] as usize..t.name_start[entry + 1] as usize;
            if parent_state == State::Lost {
                lost.push(name::display(&t.names[name.start..name.end - 1]).into_owned());
            }
            if parent_state != State::Attached || own_state != State::Attached {
                continue;
            }
            t.name_start[kept] = name_end as u32;
            name_end += name.len();
            t.names.copy_within(name.clone(), name_end - name.len());
            t.parent[kept] = t.parent[entry];
            sizes.push(t.size.get(entry));
            t.modified[kept] = t.modified[entry];
            t.flags[kept] = t.flags[entry];
            t.record[kept] = t.record[entry];
            if own_dir[entry] != NONE {
                new_dir[own_dir[entry] as usize] = kept_dirs as DirId;
                t.dir_entry[kept_dirs] = kept as EntryId;
                t.dir_security[kept_dirs] = t.dir_security[own_dir[entry] as usize];
                kept_dirs += 1;
            }
            kept += 1;
        }
        t.name_start[kept] = name_end as u32;
        t.names.truncate(name_end);
        t.name_start.truncate(kept + 1);
        t.parent.truncate(kept);
        t.size = sizes;
        t.modified.truncate(kept);
        t.flags.truncate(kept);
        t.record.truncate(kept);
        t.dir_entry.truncate(kept_dirs);
        t.dir_security.truncate(kept_dirs);
        t.parent.iter_mut().for_each(|dir| *dir = new_dir[*dir as usize]);
        lost
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn meta(mount: &str) -> VolumeMeta {
        VolumeMeta {
            id: format!("test {mount}"),
            mount: mount.into(),
            label: "Test".into(),
            file_system: "NTFS".into(),
            source: Source::Mft,
            scanned_at: 1_700_000_000,
            journal: None,
            unreadable: Vec::new(),
        }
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
        let mut all: Vec<String> = (1..index.len()).map(|e| String::from_utf8(index.path(e as EntryId)).unwrap()).collect();
        all.sort();
        all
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
        let (index, lost) = b.finish(meta("C:\\"), &[]);
        assert!(lost.is_empty());
        assert_eq!(paths(&index), ["C:\\Docs", "C:\\Docs\\2024", "C:\\Docs\\2024\\tax.xlsx", "C:\\Docs\\report.pdf"]);
        assert_eq!(index.path(ROOT), b"C:\\");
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
        file(&mut b, Key { number: 40, sequence: 9 }, "reused folder.txt", 1, 1, 0);
        file(&mut b, Key { number: 777, sequence: 1 }, "no folder.txt", 1, 1, 0);
        dir(&mut b, 60, Key { number: 61, sequence: 1 }, "loop a", 0);
        dir(&mut b, 61, Key { number: 60, sequence: 1 }, "loop b", 0);
        file(&mut b, Key { number: 61, sequence: 1 }, "in loop.txt", 1, 1, 0);
        file(&mut b, keep, "b.txt", 2, 3, flag::HIDDEN);
        let (index, mut lost) = b.finish(meta("C:\\"), &[11]);
        lost.sort();
        assert_eq!(paths(&index), ["C:\\keep", "C:\\keep\\a.txt", "C:\\keep\\b.txt"]);
        assert_eq!(lost, ["in loop.txt", "loop a", "loop b", "no folder.txt", "reused folder.txt"]);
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
        let (index, _) = b.finish(meta("C:\\"), &[]);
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
            for child in children.of(folder) {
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
                assert_eq!(index.entry_at(start, from), entry);
                assert_eq!(index.entry_at(index.table.name_start[entry + 1] as usize - 1, from), entry);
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
        let (index, _) = b.finish(meta("C:\\"), &[]);
        assert_eq!(index.name(1), b"a?b");
    }
}
