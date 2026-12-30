//! Changing an index in place.
//!
//! A new or renamed entry gets a new row at the end. The row of a deleted entry loses its name and
//! stays behind until [`VolumeIndex::compact`] closes the gaps. A folder keeps its directory
//! number when it is renamed or moved, so its contents need no change.
//!
//! Changes that affect everything inside a folder, such as deleting or hiding it, are noted and
//! carried out for all folders together when the [`Editor`] is dropped.

use std::ops::Deref;

use crate::index::{DirId, EntryId, Full, NONE, Place, ROOT, Table, Unreadable, VolumeIndex, flag, make_room, write_bits};
use crate::name::{self, SEPARATOR};
use crate::plain::PlainNames;
use crate::rows::RowMap;
use crate::skip::SkipMap;
use crate::visible::new_version;

/// How the source of changes refers to files, and so how rows have to be found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Track {
    /// By NTFS file record number, as the change journal does.
    Records,
    /// By folder and name, as Windows' folder watching does.
    Names,
}

#[derive(Clone)]
pub(crate) struct Tracker {
    by: Track,
    map: RowMap,
    /// How many entries are directly inside each folder.
    children: Vec<u32>,
}

impl Tracker {
    pub fn heap_bytes(&self) -> usize {
        self.map.heap_bytes() + self.children.capacity() * 4
    }

    fn add(&mut self, table: &Table, entry: EntryId) {
        if self.map.is_full() {
            // The new row is already in the table and is added with the others.
            self.map = map(table, self.by);
        } else {
            self.map.insert(hash(table, self.by, entry), entry);
        }
    }

    fn remove(&mut self, table: &Table, entry: EntryId) {
        self.map.remove(hash(table, self.by, entry), entry, |other| hash(table, self.by, other));
    }
}

fn map(table: &Table, by: Track) -> RowMap {
    let live = |entry: &usize| table.flags[*entry] & flag::GONE == 0;
    let mut map = RowMap::with_room((0..table.flags.len()).filter(live).count());
    (0..table.flags.len()).filter(live).for_each(|entry| map.insert(hash(table, by, entry as EntryId), entry as EntryId));
    map
}

fn hash(table: &Table, by: Track, entry: EntryId) -> u32 {
    match by {
        Track::Records => record_hash(table.record[entry as usize]),
        Track::Names => name_hash(table.parent[entry as usize], table.folded_name(entry)),
    }
}

fn record_hash(record: u32) -> u32 {
    record.wrapping_mul(0x9E37_79B1)
}

fn name_hash(folder: DirId, folded_name: &[u8]) -> u32 {
    let mut hasher = crc32fast::Hasher::new_with_initial(folder);
    hasher.update(folded_name);
    record_hash(hasher.finalize())
}

/// The properties of a file or folder apart from its name.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    pub size: u64,
    /// Seconds since 1970.
    pub modified: u32,
    pub flags: u8,
    /// NTFS security ID; kept for folders only.
    pub security: u32,
}

/// Why something could not be done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The index addresses at most 2^32 rows and 4 GB of names per volume.
    Full,
    /// The folder would end up inside itself.
    InsideItself,
}

impl From<Full> for Refused {
    fn from(_: Full) -> Self {
        Self::Full
    }
}

impl VolumeIndex {
    /// Prepares the index for changes: about 6 bytes of memory per entry and some room to grow.
    pub fn track(&mut self, by: Track) {
        let mut children = vec![0; self.table.dir_entry.len()];
        self.entries().for_each(|entry| children[self.parent_dir(entry) as usize] += 1);
        let t = &mut self.table;
        let (rows, dirs) = (t.flags.len() / 16, t.dir_entry.len() / 16);
        make_room(&mut t.names, rows * 32);
        make_room(&mut t.capitals, rows / 2);
        make_room(&mut t.name_start, rows);
        make_room(&mut t.parent, rows);
        make_room(&mut t.size.small, rows);
        make_room(&mut t.modified, rows);
        make_room(&mut t.flags, rows);
        if !t.record.is_empty() {
            make_room(&mut t.record, rows);
        }
        make_room(&mut t.dir_entry, dirs);
        if !t.dir_security.is_empty() {
            make_room(&mut t.dir_security, dirs);
        }
        make_room(&mut self.places, dirs);
        make_room(&mut children, dirs);
        self.skip.make_room(rows);
        self.tracker = Some(Tracker { by, map: map(&self.table, by), children });
    }

    /// Whether [`track`](Self::track) has been called, and how rows are found.
    pub fn tracked(&self) -> Option<Track> {
        self.tracker.as_ref().map(|t| t.by)
    }

    /// Begins a series of changes. The index must be [tracked](Self::track).
    pub fn edit(&mut self) -> Editor<'_> {
        assert!(self.tracker.is_some(), "only a tracked index can be changed");
        Editor { index: self, emptied: Vec::new(), moved: Vec::new() }
    }

    fn candidates(&self, by: Track, hash: u32) -> impl Iterator<Item = EntryId> + '_ {
        self.tracker.iter().filter(move |t| t.by == by).flat_map(move |t| t.map.candidates(hash))
    }

    /// Every entry of a file, one for each of its names. Needs [`Track::Records`].
    pub fn find_record(&self, record: u32) -> impl Iterator<Item = EntryId> + '_ {
        self.candidates(Track::Records, record_hash(record)).filter(move |entry| self.table.record[*entry as usize] == record)
    }

    /// The folder with a certain file record number. Needs [`Track::Records`].
    pub fn find_folder(&self, record: u32) -> Option<DirId> {
        self.find_record(record).find_map(|entry| self.dir_of(entry))
    }

    /// The entry with this name in a folder, whatever its capitals. If a case-sensitive folder has
    /// several, the one spelled exactly like this. Needs [`Track::Names`].
    pub fn find_name(&self, folder: DirId, name: &[u8]) -> Option<EntryId> {
        let mut folded = name.to_vec();
        name::fold(&mut folded);
        let mut fits = self
            .candidates(Track::Names, name_hash(folder, &folded))
            .filter(|entry| *entry != ROOT && self.parent_dir(*entry) == folder && self.folded_name(*entry) == folded);
        let first = fits.next()?;
        if self.name(first) == name {
            return Some(first);
        }
        fits.find(|entry| self.name(*entry) == name).or(Some(first))
    }

    /// How many entries are directly inside a folder.
    pub fn child_count(&self, folder: DirId) -> u32 {
        self.tracker.as_ref().map_or(0, |t| t.children[folder as usize])
    }

    /// Everything in some folders, at any depth. Goes through the whole index.
    pub fn entries_inside(&self, folders: &[DirId]) -> Vec<EntryId> {
        if folders.is_empty() {
            return Vec::new();
        }
        let is_inside = self.inside(folders);
        self.entries().filter(|entry| is_inside[self.parent_dir(*entry) as usize] == Inside::Yes).collect()
    }

    /// Whether so many rows are empty that closing the gaps is worth a short interruption.
    pub fn needs_compacting(&self) -> bool {
        self.gone > self.rows() / 16 + 4096
    }

    /// Removes the rows of deleted files. Every [`EntryId`] and [`DirId`] can change.
    pub fn compact(&mut self) {
        if self.gone == 0 {
            return;
        }
        let new_dir = self.table.squeeze();
        for (old, new) in new_dir.iter().enumerate().filter(|(_, new)| **new != NONE) {
            self.places[*new as usize] = self.places[old];
        }
        self.places.truncate(self.table.dir_entry.len());
        (self.gone, self.gone_dirs) = (0, 0);
        (self.folders_version, self.rows_version) = (new_version(), new_version());
        (self.moved, self.doubted) = Default::default();
        self.skip = SkipMap::default();
        self.skip = SkipMap::new(&self.table.names, &self.table.name_start);
        self.plain = PlainNames::default();
        self.plain = PlainNames::new(&self.table.names, &self.table.name_start);
        if let Some(tracker) = self.tracker.take() {
            self.track(tracker.by);
        }
    }

    /// Tells of each folder whether it is one of these or inside one of them.
    pub fn are_inside(&self, tops: &[DirId]) -> Vec<bool> {
        self.inside(tops).into_iter().map(|inside| inside == Inside::Yes).collect()
    }

    /// Marks these folders and all folders inside them.
    fn inside(&self, tops: &[DirId]) -> Vec<Inside> {
        let mut state = vec![Inside::Unknown; self.table.dir_entry.len()];
        state[0] = Inside::No;
        tops.iter().for_each(|top| state[*top as usize] = Inside::Yes);
        let mut chain = Vec::new();
        for start in 0..state.len() {
            let mut dir = start;
            while state[dir] == Inside::Unknown {
                chain.push(dir);
                dir = self.parent_dir(self.table.dir_entry[dir]) as usize;
            }
            let known = state[dir];
            chain.drain(..).for_each(|dir| state[dir] = known);
        }
        state
    }

    /// Empties a row. A folder's directory number stays with its last row.
    fn clear(&mut self, entry: EntryId, keeps_dir: bool) {
        let at = entry as usize;
        if let Some(tracker) = &mut self.tracker {
            tracker.remove(&self.table, entry);
        }
        let t = &mut self.table;
        let is_dir = t.flags[at] & flag::DIR != 0;
        if !is_dir {
            t.size.set(at, 0);
        }
        t.names[t.name_start[at] as usize..t.name_start[at + 1] as usize].fill(SEPARATOR);
        t.flags[at] = flag::GONE | if is_dir && keeps_dir { flag::DIR } else { 0 };
        self.gone += 1;
        self.gone_dirs += usize::from(is_dir && keeps_dir);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Inside {
    Unknown,
    Yes,
    No,
}

/// Changes an index. Offers everything a [`VolumeIndex`] does for looking things up; entries inside
/// a removed folder can still be found, and moved elsewhere, until the editor is dropped.
pub struct Editor<'a> {
    index: &'a mut VolumeIndex,
    /// Removed folders that were not empty.
    emptied: Vec<DirId>,
    /// Folders whose contents have a new [`Place`].
    moved: Vec<DirId>,
}

impl Deref for Editor<'_> {
    type Target = VolumeIndex;

    fn deref(&self) -> &VolumeIndex {
        self.index
    }
}

impl Editor<'_> {
    /// Adds a file or folder. `record` is its NTFS file record number, if it has one.
    pub fn insert(&mut self, folder: DirId, name: &[u8], record: Option<u32>, facts: Facts) -> Result<EntryId, Full> {
        let entry = self.append(folder, name, record.unwrap_or(NONE), facts)?;
        let index = &mut *self.index;
        if facts.flags & flag::DIR != 0 {
            let t = &mut index.table;
            let dir = t.dir_entry.len() as DirId;
            t.size.small[entry as usize] = dir;
            make_room(&mut t.dir_entry, 1);
            t.dir_entry.push(entry);
            if !t.dir_security.is_empty() {
                make_room(&mut t.dir_security, 1);
                t.dir_security.push(facts.security);
            }
            make_room(&mut index.places, 1);
            index.places.push(index.places[folder as usize].inside(facts.flags, t.folded_name(entry)));
            let children = &mut index.tracker.as_mut().expect("checked by edit").children;
            make_room(children, 1);
            children.push(0);
        }
        self.count_children(folder, 1);
        Ok(entry)
    }

    /// Adds a row, without giving a folder its directory number.
    fn append(&mut self, folder: DirId, name: &[u8], record: u32, facts: Facts) -> Result<EntryId, Full> {
        debug_assert!(!self.is_gone(self.table.dir_entry[folder as usize]), "nothing can be added to a deleted folder");
        let index = &mut *self.index;
        let t = &mut index.table;
        let entry = u32::try_from(t.flags.len()).ok().filter(|entry| *entry < NONE - 1).ok_or(Full)?;
        let start = t.names.len();
        let end = u32::try_from(start + name.len() + 1).map_err(|_| Full)?;
        make_room(&mut t.names, name.len() + 1);
        t.names.extend(name.iter().map(|byte| if *byte == SEPARATOR { b'?' } else { *byte }));
        t.names.push(SEPARATOR);
        let capitals = name::fold(&mut t.names[start..]);
        let words = t.names.len().div_ceil(64);
        let missing = words - t.capitals.len();
        make_room(&mut t.capitals, missing);
        t.capitals.resize(words, 0);
        for at in (0..name.len()).step_by(8) {
            // Eight at a time never cross a word of the source; the target may need two steps.
            let bits = capitals[at / 64] >> (at % 64) & 0xFF;
            let (position, first) = (start + at, 8.min(64 - (start + at) % 64));
            write_bits(&mut t.capitals, position, first, bits);
            if first < 8 && position / 64 + 1 < words {
                write_bits(&mut t.capitals, position + first, 8 - first, bits >> first);
            }
        }
        make_room(&mut t.name_start, 1);
        t.name_start.push(end);
        make_room(&mut t.parent, 1);
        t.parent.push(folder);
        make_room(&mut t.size.small, 1);
        t.size.push(facts.size);
        make_room(&mut t.modified, 1);
        t.modified.push(facts.modified);
        make_room(&mut t.flags, 1);
        t.flags.push(facts.flags);
        if !t.record.is_empty() {
            make_room(&mut t.record, 1);
            t.record.push(record);
        }
        index.skip.push(entry as usize, &t.names[start - 1..end as usize]);
        index.plain.push(entry, &t.names[start..end as usize - 1]);
        index.tracker.as_mut().expect("checked by edit").add(t, entry);
        Ok(entry)
    }

    /// Updates size, date and attributes. A file cannot become a folder or the reverse; remove it
    /// and insert the other.
    pub fn set_facts(&mut self, entry: EntryId, facts: Facts) {
        let at = entry as usize;
        let index = &mut *self.index;
        let t = &mut index.table;
        debug_assert_eq!(t.flags[at] & (flag::DIR | flag::GONE), facts.flags & (flag::DIR | flag::GONE));
        t.modified[at] = facts.modified;
        let before = std::mem::replace(&mut t.flags[at], facts.flags);
        if facts.flags & flag::DIR == 0 {
            t.size.set(at, facts.size);
            return;
        }
        let dir = t.size.small[at];
        if !t.dir_security.is_empty() && std::mem::replace(&mut t.dir_security[dir as usize], facts.security) != facts.security {
            index.folders_version = new_version();
        }
        if (before ^ facts.flags) & flag::HIDDEN != 0 && entry != ROOT {
            self.replace(dir);
        }
    }

    /// Changes the date only.
    pub fn set_modified(&mut self, entry: EntryId, modified: u32) {
        self.index.table.modified[entry as usize] = modified;
    }

    /// Gives an entry another name, another folder, or both. Returns its new number.
    pub fn relocate(&mut self, entry: EntryId, folder: DirId, name: &[u8]) -> Result<EntryId, Refused> {
        debug_assert!(entry != ROOT && !self.is_gone(entry));
        let old_folder = self.parent_dir(entry);
        let same_name = self.name(entry) == name;
        if same_name && old_folder == folder {
            return Ok(entry);
        }
        let dir = self.dir_of(entry);
        if dir.is_some_and(|dir| self.is_inside(folder, dir)) {
            return Err(Refused::InsideItself);
        }
        let new = if same_name {
            let VolumeIndex { table, tracker, .. } = &mut *self.index;
            let tracker = tracker.as_mut().expect("checked by edit");
            tracker.remove(table, entry);
            table.parent[entry as usize] = folder;
            tracker.add(table, entry);
            entry
        } else {
            let at = entry as usize;
            let facts = Facts { size: self.size(entry), modified: self.modified(entry), flags: self.flags(entry), security: 0 };
            let record = self.table.record.get(at).copied().unwrap_or(NONE);
            let new = self.append(folder, name, record, facts)?;
            if let Some(dir) = dir {
                self.index.table.size.small[new as usize] = dir;
                self.index.table.dir_entry[dir as usize] = new;
            }
            self.index.clear(entry, false);
            new
        };
        self.count_children(old_folder, -1);
        self.count_children(folder, 1);
        if let Some(dir) = dir {
            if old_folder != folder {
                self.index.folders_version = new_version();
            }
            self.index.moved.push(dir);
            self.replace(dir);
        }
        Ok(new)
    }

    /// Removes an entry, and with a folder everything inside it.
    pub fn remove(&mut self, entry: EntryId) {
        debug_assert!(entry != ROOT && !self.is_gone(entry));
        self.count_children(self.parent_dir(entry), -1);
        let dir = self.dir_of(entry);
        self.index.clear(entry, true);
        if let Some(dir) = dir
            && self.child_count(dir) > 0
        {
            self.emptied.push(dir);
        }
    }

    /// Notes that everything in a folder is about to be looked at again. See [`VolumeIndex::moved`].
    pub fn look_again(&mut self, folder: DirId) {
        self.index.moved.push(folder);
    }

    /// Notes that a folder may have got other permissions. See [`VolumeIndex::doubted`].
    pub fn doubt_permissions(&mut self, folder: DirId) {
        self.index.doubted.push(folder);
    }

    /// Drops items from the list of what could not be read.
    pub fn forget_unreadable(&mut self, is_outdated: impl Fn(&Unreadable) -> bool) {
        self.index.meta.unreadable.retain(|item| !is_outdated(item));
    }

    fn count_children(&mut self, folder: DirId, change: i32) {
        let children = &mut self.index.tracker.as_mut().expect("checked by edit").children[folder as usize];
        *children = children.checked_add_signed(change).expect("a folder cannot have fewer than no entries");
    }

    fn place_of(&self, dir: DirId) -> Place {
        let entry = self.table.dir_entry[dir as usize];
        self.place(entry).inside(self.flags(entry), self.folded_name(entry))
    }

    /// Works out again how a folder affects what is inside.
    fn replace(&mut self, dir: DirId) {
        let place = self.place_of(dir);
        if place != std::mem::replace(&mut self.index.places[dir as usize], place) && self.child_count(dir) > 0 {
            self.moved.push(dir);
        }
    }

    fn finish(&mut self) {
        if !self.emptied.is_empty() {
            let inside = self.index.inside(&self.emptied);
            for entry in 1..self.rows() as EntryId {
                let folder = self.parent_dir(entry);
                if inside[folder as usize] == Inside::Yes && !self.is_gone(entry) {
                    self.count_children(folder, -1);
                    self.index.clear(entry, true);
                }
            }
        }
        if !self.moved.is_empty() {
            let mut inside = self.index.inside(&self.moved);
            let mut chain = Vec::new();
            for start in 0..inside.len() {
                let mut dir = start;
                while inside[dir] == Inside::Yes {
                    // Done as soon as the chain has been followed back.
                    inside[dir] = Inside::No;
                    chain.push(dir as DirId);
                    dir = self.parent_dir(self.table.dir_entry[dir]) as usize;
                }
                while let Some(dir) = chain.pop() {
                    self.index.places[dir as usize] = self.place_of(dir);
                }
            }
        }
    }
}

impl Drop for Editor<'_> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.finish();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};

    use super::*;
    use crate::synth::{self, Random};
    use crate::{Catalog, Options, Query, store};

    /// Checks everything that is derived from the rows against working it out from scratch.
    fn check(index: &VolumeIndex) {
        let t = &index.table;
        assert_eq!(index.gone, t.flags.iter().filter(|f| **f & flag::GONE != 0).count());
        assert_eq!(index.len(), index.entries().count() + 1);
        let live_dirs: Vec<usize> = (0..t.dir_entry.len()).filter(|dir| !index.is_gone(t.dir_entry[*dir])).collect();
        assert_eq!(index.dir_count(), live_dirs.len());
        let places = index.derive_places().unwrap();
        let mut children = vec![0; t.dir_entry.len()];
        for entry in index.entries() {
            children[index.parent_dir(entry) as usize] += 1;
            assert!(!index.is_gone(index.parent(entry)), "an entry outlived its folder");
        }
        let some: Vec<DirId> = live_dirs.iter().skip(1).step_by(5).take(3).map(|dir| *dir as DirId).collect();
        let is_in_some = |entry: &EntryId| some.iter().any(|dir| index.is_inside(index.parent_dir(*entry), *dir));
        assert_eq!(index.entries_inside(&some), index.entries().filter(is_in_some).collect::<Vec<_>>());
        let tracker = index.tracker.as_ref().unwrap();
        for dir in live_dirs {
            assert_eq!(index.dir_of(t.dir_entry[dir]), Some(dir as DirId));
            assert_eq!(index.places[dir], places[dir], "{}", name::display(&index.path(t.dir_entry[dir])));
            assert_eq!(tracker.children[dir], children[dir]);
        }
        for entry in index.entries() {
            let found = match tracker.by {
                Track::Records => index.find_record(t.record[entry as usize]).filter(|e| *e == entry).count(),
                Track::Names => usize::from(index.find_name(index.parent_dir(entry), &index.name(entry)) == Some(entry)),
            };
            assert_eq!(found, 1);
        }
        for entry in (1..index.rows() as EntryId).filter(|e| index.is_gone(*e)) {
            assert!(index.folded_name(entry).iter().all(|byte| *byte == SEPARATOR));
        }
    }

    type Listing = BTreeMap<Vec<u8>, (u64, u32, u8, u32)>;

    fn listing(index: &VolumeIndex) -> Listing {
        let security = |e| index.dir_of(e).map_or(0, |dir| index.table.dir_security.get(dir as usize).copied().unwrap_or(0));
        let all: Vec<_> =
            index.entries().map(|e| (index.path(e), (index.size(e), index.modified(e), index.flags(e), security(e)))).collect();
        let count = all.len();
        let listing: Listing = all.into_iter().collect();
        assert_eq!(listing.len(), count, "two entries have the same path");
        listing
    }

    /// What the index should contain, kept in the simplest way possible.
    struct Model {
        /// Folder and name of each entry by number; 0 is the root.
        entries: HashMap<u32, (u32, String, Facts)>,
        next: u32,
    }

    impl Model {
        fn path(&self, number: u32) -> Vec<u8> {
            let (folder, name, _) = &self.entries[&number];
            let mut path = if *folder == 0 { b"S:".to_vec() } else { self.path(*folder) };
            path.push(b'\\');
            path.extend(name.as_bytes());
            path
        }

        fn is_inside(&self, mut number: u32, folder: u32) -> bool {
            while number != 0 && number != folder {
                number = self.entries[&number].0;
            }
            number == folder
        }

        fn folder(&self, random: &mut Random) -> u32 {
            let folders: Vec<u32> = self.entries.iter().filter(|(_, e)| e.2.flags & flag::DIR != 0).map(|(n, _)| *n).collect();
            // Sorted, because the order of a hash map changes from run to run.
            let mut folders = folders;
            folders.sort_unstable();
            if folders.is_empty() || random.below(8) == 0 { 0 } else { folders[random.below(folders.len())] }
        }

        fn any(&self, random: &mut Random) -> Option<u32> {
            let mut all: Vec<u32> = self.entries.keys().copied().collect();
            all.sort_unstable();
            (!all.is_empty()).then(|| all[random.below(all.len())])
        }

        fn free_name(&self, random: &mut Random, folder: u32) -> String {
            loop {
                let mut name = synth::file_name(random);
                if random.below(3) == 0 {
                    name = format!("Ж{name}É");
                }
                let taken = |(f, n, _): &(u32, String, Facts)| *f == folder && n.to_lowercase() == name.to_lowercase();
                if !self.entries.values().any(taken) {
                    return name;
                }
            }
        }

        fn listing(&self) -> Listing {
            let row = |f: &Facts| (f.size, f.modified, f.flags, if f.flags & flag::DIR != 0 { f.security } else { 0 });
            self.entries.iter().map(|(number, (_, _, facts))| (self.path(*number), row(facts))).collect()
        }
    }

    fn facts(random: &mut Random, dir: u8) -> Facts {
        let hidden = if random.below(6) == 0 { flag::HIDDEN } else { 0 };
        let size = if dir != 0 { 0 } else { random.number() >> (25 + random.below(39)) };
        Facts { size, modified: random.below(1 << 30) as u32, flags: dir | hidden, security: random.below(500) as u32 }
    }

    fn random_changes(by: Track, seed: u64) {
        let mut random = Random::new(seed);
        let mut index = synth::volume(0, 1);
        index.track(by);
        // The model's entry numbers serve as record numbers. The index only knows rows.
        let mut model = Model { entries: HashMap::new(), next: 1000 };
        let find = |index: &VolumeIndex, model: &Model, number: u32| -> EntryId {
            match by {
                Track::Records => index.find_record(number).next().unwrap(),
                Track::Names => {
                    let mut dir = 0;
                    let path = model.path(number);
                    let mut found = ROOT;
                    for part in path[3..].split(|b| *b == b'\\') {
                        // Any capitals will do.
                        let part = if number.is_multiple_of(2) { name::display(part).to_uppercase().into_bytes() } else { part.to_vec() };
                        found = index.find_name(dir, &part).unwrap();
                        dir = index.dir_of(found).unwrap_or(0);
                    }
                    found
                }
            }
        };
        for round in 0..150 {
            let folders = |index: &VolumeIndex| -> Vec<DirId> {
                (0..index.dir_rows() as DirId).filter(|dir| !index.is_gone(index.folder(*dir))).collect()
            };
            let before: Vec<(DirId, Vec<u8>)> = folders(&index).into_iter().map(|dir| (dir, index.path(index.folder(dir)))).collect();
            let moved = index.moved().count();
            let mut editor = index.edit();
            for _ in 0..random.below(60) {
                let dir_of = |editor: &Editor, model: &Model, folder: u32| match folder {
                    0 => 0,
                    folder => editor.dir_of(find(editor, model, folder)).unwrap(),
                };
                match random.below(100) {
                    0..55 => {
                        let folder = model.folder(&mut random);
                        let name = model.free_name(&mut random, folder);
                        let dir = if random.below(4) == 0 { flag::DIR } else { 0 };
                        let facts = facts(&mut random, dir);
                        let dir = dir_of(&editor, &model, folder);
                        editor.insert(dir, name.as_bytes(), Some(model.next), facts).unwrap();
                        model.entries.insert(model.next, (folder, name, facts));
                        model.next += 1;
                    }
                    55..70 => {
                        let Some(number) = model.any(&mut random) else { continue };
                        let entry = find(&editor, &model, number);
                        let new = facts(&mut random, editor.flags(entry) & flag::DIR);
                        editor.set_facts(entry, new);
                        model.entries.get_mut(&number).unwrap().2 = new;
                    }
                    70..88 => {
                        let Some(number) = model.any(&mut random) else { continue };
                        let folder = if random.below(2) == 0 { model.entries[&number].0 } else { model.folder(&mut random) };
                        if model.is_inside(folder, number) {
                            continue;
                        }
                        let same = |(f, n, _): &(u32, String, Facts)| *f == folder && *n == model.entries[&number].1;
                        let name = match random.below(3) {
                            0 if !model.entries.values().any(same) => model.entries[&number].1.clone(),
                            _ => model.free_name(&mut random, folder),
                        };
                        let (entry, dir) = (find(&editor, &model, number), dir_of(&editor, &model, folder));
                        editor.relocate(entry, dir, name.as_bytes()).unwrap();
                        let moved = model.entries.get_mut(&number).unwrap();
                        (moved.0, moved.1) = (folder, name);
                    }
                    _ => {
                        let Some(number) = model.any(&mut random) else { continue };
                        // Big folders go rarely, or nothing would ever grow.
                        let inside: Vec<u32> = model.entries.keys().copied().filter(|n| model.is_inside(*n, number)).collect();
                        if inside.len() > 20 && random.below(8) > 0 {
                            continue;
                        }
                        editor.remove(find(&editor, &model, number));
                        inside.iter().for_each(|number| drop(model.entries.remove(number)));
                    }
                }
            }
            drop(editor);
            check(&index);
            assert_eq!(listing(&index), model.listing(), "seed {seed}, round {round}");
            // Whoever remembers something about a folder learns when it gets another path.
            let is_inside = index.are_inside(&index.moved().since(moved).unwrap());
            for (dir, path) in before {
                let entry = index.folder(dir);
                assert!(index.is_gone(entry) || is_inside[dir as usize] || index.path(entry) == path, "seed {seed}, round {round}");
            }
            if round % 40 == 39 {
                index.compact();
                assert_eq!((index.rows(), index.gone), (index.len(), 0));
                check(&index);
                assert_eq!(listing(&index), model.listing(), "seed {seed}, after compacting");
            }
        }
        assert!(model.entries.len() > 300, "{}", model.entries.len());

        // The search must see the changed index as it would see a new one.
        let path = std::env::temp_dir().join(format!("rustyseek-edit-{}-{by:?}-{seed}.rsk", std::process::id()));
        let catalog = Catalog { volumes: vec![index] };
        for _ in 0..200 {
            let number = model.any(&mut random).unwrap();
            let name: Vec<char> = model.entries[&number].1.to_lowercase().chars().collect();
            let from = random.below(name.len());
            let word: String = name[from..(from + 1 + random.below(6)).min(name.len())].iter().collect();
            if word.trim().is_empty() || word.contains([':', '"', '\\', '/']) || word.contains(char::is_whitespace) {
                continue;
            }
            let query = Query::parse(&word, 0, &crate::time::FixedZone(0));
            let hits = catalog.search(&query, &Options { limit: usize::MAX, similar: false, ..Options::default() });
            let mut found: Vec<Vec<u8>> = hits.hits.iter().map(|hit| catalog.volume(hit).path(hit.entry)).collect();
            found.sort();
            let plain = |text: &str| String::from_utf8(crate::plain::plain(&name::folded(text)).into_owned()).unwrap();
            let mut expected: Vec<Vec<u8>> =
                model.entries.iter().filter(|(_, e)| plain(&e.1).contains(&plain(&word))).map(|(n, _)| model.path(*n)).collect();
            expected.sort();
            assert_eq!(found.len() as u64, hits.total);
            assert_eq!(found, expected, "{word}");
        }
        let everything =
            catalog.search(&Query::parse("", 0, &crate::time::FixedZone(0)), &Options { limit: usize::MAX, ..Options::default() });
        assert_eq!(everything.hits.len(), model.entries.len());

        // Saved and loaded with its gaps, it stays the same and can be changed further.
        let index = &catalog.volumes[0];
        store::save(index, &path).unwrap();
        let mut loaded = store::load(&path);
        let _ = std::fs::remove_file(&path);
        let loaded = loaded.as_mut().unwrap();
        assert_eq!((loaded.gone, loaded.gone_dirs), (index.gone, index.gone_dirs));
        loaded.track(by);
        check(loaded);
        assert_eq!(listing(loaded), model.listing());
    }

    #[test]
    fn random_changes_found_by_record() {
        (0..6).for_each(|seed| random_changes(Track::Records, seed));
    }

    #[test]
    fn random_changes_found_by_name() {
        (0..6).for_each(|seed| random_changes(Track::Names, seed));
    }

    #[test]
    fn a_file_with_several_names() {
        let mut index = synth::volume(500, 2);
        index.track(Track::Records);
        let mut editor = index.edit();
        let facts = Facts { size: 7, modified: 1, flags: 0, security: 0 };
        let entries: Vec<EntryId> =
            (0..300).map(|i| editor.insert(0, format!("link {i}").as_bytes(), Some(9_999), facts).unwrap()).collect();
        assert_eq!(editor.find_record(9_999).count(), 300);
        entries.iter().step_by(2).for_each(|entry| editor.remove(*entry));
        drop(editor);
        let mut left: Vec<EntryId> = index.find_record(9_999).collect();
        left.sort_unstable();
        assert_eq!(left, entries.into_iter().skip(1).step_by(2).collect::<Vec<_>>());
        check(&index);
    }

    #[test]
    fn names_that_differ_only_in_capitals() {
        let mut index = synth::volume(0, 2);
        index.track(Track::Names);
        let mut editor = index.edit();
        let facts = Facts::default();
        let (lower, upper) = (editor.insert(0, b"makefile", None, facts).unwrap(), editor.insert(0, b"Makefile", None, facts).unwrap());
        assert_eq!((editor.find_name(0, b"makefile"), editor.find_name(0, b"Makefile")), (Some(lower), Some(upper)));
        assert!(editor.find_name(0, b"MAKEFILE").is_some());
        // Changing only the capitals of a name is a change too.
        let entry = editor.relocate(upper, 0, b"MakeFile").unwrap();
        assert_eq!(editor.name(entry), b"MakeFile");
        assert_eq!(editor.len(), 3);
    }

    #[test]
    fn rescued_from_a_deleted_folder() {
        let mut index = synth::volume(0, 2);
        index.track(Track::Records);
        let mut editor = index.edit();
        let folder = Facts { flags: flag::DIR, ..Facts::default() };
        let old = editor.insert(0, b"old", Some(50), folder).unwrap();
        let old_dir = editor.dir_of(old).unwrap();
        let inner = editor.insert(old_dir, b"inner", Some(51), folder).unwrap();
        let inner_dir = editor.dir_of(inner).unwrap();
        editor.insert(inner_dir, b"kept.txt", Some(52), Facts::default()).unwrap();
        editor.insert(old_dir, b"lost.txt", Some(53), Facts::default()).unwrap();
        // The folder disappears before the news arrives that something was moved out of it.
        editor.remove(old);
        editor.relocate(inner, 0, b"inner").unwrap();
        drop(editor);
        check(&index);
        assert_eq!(crate::index::tests::paths(&index), ["S:\\inner", "S:\\inner\\kept.txt"]);
    }

    #[test]
    fn a_folder_cannot_be_put_inside_itself() {
        let mut index = synth::volume(0, 2);
        index.track(Track::Names);
        let mut editor = index.edit();
        let folder = Facts { flags: flag::DIR, ..Facts::default() };
        let a = editor.insert(0, b"a", None, folder).unwrap();
        let a_dir = editor.dir_of(a).unwrap();
        let b = editor.insert(a_dir, b"b", None, folder).unwrap();
        let b_dir = editor.dir_of(b).unwrap();
        assert_eq!(editor.relocate(a, b_dir, b"a"), Err(Refused::InsideItself));
        assert_eq!(editor.relocate(a, a_dir, b"a"), Err(Refused::InsideItself));
        assert!(editor.relocate(b, 0, b"b").is_ok());
        assert!(editor.relocate(a, b_dir, b"a").is_ok());
        drop(editor);
        check(&index);
        assert_eq!(crate::index::tests::paths(&index), ["S:\\b", "S:\\b\\a"]);
    }

    #[test]
    fn hiding_and_moving_a_folder_reaches_its_contents() {
        let mut index = synth::volume(0, 2);
        index.track(Track::Names);
        let mut editor = index.edit();
        let folder = Facts { flags: flag::DIR, ..Facts::default() };
        let a = editor.insert(0, b"a", None, folder).unwrap();
        let b = editor.insert(editor.dir_of(a).unwrap(), b"b", None, folder).unwrap();
        let file = editor.insert(editor.dir_of(b).unwrap(), b"file", None, Facts::default()).unwrap();
        let windows = editor.insert(0, b"Windows", None, folder).unwrap();
        drop(editor);
        assert!(!index.is_hidden(file));
        assert_eq!(index.place(file), Place { hidden: false, penalty: 0, depth: 2 });
        index.edit().set_facts(a, Facts { flags: flag::DIR | flag::HIDDEN, ..Facts::default() });
        assert!(index.is_hidden(file));
        let to = index.dir_of(windows).unwrap();
        index.edit().relocate(a, to, b"a").unwrap();
        assert_eq!(index.place(file), Place { hidden: true, penalty: 120, depth: 3 });
        check(&index);
    }
}
