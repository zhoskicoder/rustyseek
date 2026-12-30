//! Which folders a user may look into.
//!
//! A file is shown to a user only if they may list every folder on the way to it. That is worked
//! out once for each folder, so that a search needs to look at no more than one bit for each match.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::index::{DirId, EntryId, VolumeIndex};

/// A number that no index has had before.
pub(crate) fn new_version() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    LAST.fetch_add(1, Relaxed) + 1
}

/// The folders of one volume that one user may list, together with all folders above them.
#[derive(Clone, Debug, Default)]
pub struct Visible {
    /// See [`VolumeIndex::folders_version`].
    version: u64,
    /// How many folders have been looked at.
    known: usize,
    bits: Vec<u64>,
}

impl Visible {
    /// Whether [`update`](Self::update) has nothing to do.
    pub fn is_current(&self, index: &VolumeIndex) -> bool {
        self.version == index.folders_version() && self.known == index.dir_rows()
    }

    /// The folders that [`update`](Self::update) would ask about: all, or only those that are new.
    pub fn unknown(&self, index: &VolumeIndex) -> std::ops::Range<DirId> {
        let known = if self.version == index.folders_version() { self.known } else { 0 };
        known as DirId..index.dir_rows() as DirId
    }

    /// Takes in what has changed about the folders. `may_list` tells whether the user may list a
    /// folder, regardless of those above it.
    pub fn update(&mut self, index: &VolumeIndex, mut may_list: impl FnMut(DirId) -> bool) {
        let unknown = self.unknown(index);
        let end = unknown.end as usize;
        self.bits.resize(end.div_ceil(64), 0);
        let mut is_done = vec![0u64; end.div_ceil(64)];
        let first = unknown.start as usize;
        let mut chain = Vec::new();
        for start in first..end {
            let mut dir = start;
            // Usually the folder above has a smaller number, but not after it has been moved.
            let mut is_visible = loop {
                if dir < first || is_done[dir / 64] >> (dir % 64) & 1 != 0 {
                    break self.bits[dir / 64] >> (dir % 64) & 1 != 0;
                }
                chain.push(dir);
                if dir == 0 {
                    break true;
                }
                dir = index.parent_dir(index.folder(dir as DirId)) as usize;
            };
            while let Some(dir) = chain.pop() {
                is_visible = is_visible && may_list(dir as DirId);
                is_done[dir / 64] |= 1 << (dir % 64);
                self.bits[dir / 64] = self.bits[dir / 64] & !(1 << (dir % 64)) | u64::from(is_visible) << (dir % 64);
            }
        }
        (self.version, self.known) = (index.folders_version(), end);
    }

    /// Whether the user may see that an entry exists. What has not been looked at yet, they may not.
    pub fn shows(&self, index: &VolumeIndex, entry: EntryId) -> bool {
        self.lists(index.parent_dir(entry))
    }

    /// Whether the user may see what is in a folder.
    pub fn lists(&self, dir: DirId) -> bool {
        self.bits.get(dir as usize / 64).is_some_and(|bits| bits >> (dir % 64) & 1 != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::tests::{ROOT_KEY, dir, file, meta};
    use crate::index::{Builder, Skip, flag};
    use crate::synth::Random;
    use crate::{Facts, Track};

    fn may_list(index: &VolumeIndex) -> impl FnMut(DirId) -> bool {
        |dir| index.security(dir).unwrap().is_multiple_of(3)
    }

    /// Every folder on the path, asked one after another.
    fn obvious(index: &VolumeIndex, entry: EntryId) -> bool {
        let (mut may_list, mut at) = (may_list(index), entry);
        loop {
            at = index.parent(at);
            if !may_list(index.dir_of(at).unwrap()) {
                return false;
            }
            if at == 0 {
                return true;
            }
        }
    }

    #[test]
    fn a_forbidden_folder_hides_everything_inside() {
        let mut b = Builder::new(ROOT_KEY);
        let open = dir(&mut b, 40, ROOT_KEY, "open", 0);
        let closed = dir(&mut b, 41, open, "closed", 0);
        let inside = dir(&mut b, 42, closed, "open again", 0);
        for (i, folder) in [ROOT_KEY, open, closed, inside].into_iter().enumerate() {
            file(&mut b, folder, &format!("file {i}"), 1, 1, 0);
        }
        let index = b.finish(meta("C:\\"), Skip::default()).0;
        let mut visible = Visible::default();
        let shown = |visible: &Visible| -> Vec<String> {
            let names = index.entries().filter(|entry| visible.shows(&index, *entry)).map(|entry| index.name(entry));
            let mut names: Vec<_> = names.map(|name| String::from_utf8(name).unwrap()).collect();
            names.sort();
            names
        };
        assert!(shown(&visible).is_empty(), "nothing is shown before anybody has looked");
        visible.update(&index, |dir| index.name(index.folder(dir)) != b"closed");
        // The folder itself is in one that may be listed.
        assert_eq!(shown(&visible), ["closed", "file 0", "file 1", "open"]);
        visible = Visible::default();
        visible.update(&index, |dir| dir != 0);
        assert!(shown(&visible).is_empty(), "a drive that may not be listed at all");
    }

    #[test]
    fn stays_right_while_folders_come_go_move_and_change() {
        let mut random = Random::new(4);
        let mut index = Builder::new(ROOT_KEY).finish(meta("C:\\"), Skip::default()).0;
        index.track(Track::Records);
        let mut visible = Visible::default();
        let (mut updates, mut partial) = (0, 0);
        let facts = |random: &mut Random, is_dir: bool| Facts {
            flags: if is_dir { flag::DIR } else { 0 },
            security: random.below(12) as u32 / 2 * 3 + (random.below(8) == 0) as u32,
            ..Facts::default()
        };
        for step in 0..6_000u32 {
            let folders: Vec<DirId> = (0..index.dir_rows() as DirId).filter(|dir| !index.is_gone(index.folder(*dir))).take(400).collect();
            let entries: Vec<EntryId> = index.entries().take(900).collect();
            let folder = folders[random.below(folders.len())];
            let mut editor = index.edit();
            match random.below(10) {
                0..5 => {
                    let is_dir = random.below(2) == 0;
                    editor.insert(folder, format!("n{step}").as_bytes(), Some(100 + step), facts(&mut random, is_dir)).unwrap();
                }
                5 if !entries.is_empty() => editor.remove(entries[random.below(entries.len())]),
                6..8 if !entries.is_empty() => {
                    let entry = entries[random.below(entries.len())];
                    let name = if random.below(2) == 0 { editor.name(entry) } else { format!("r{step}").into_bytes() };
                    let _ = editor.relocate(entry, folder, &name);
                }
                8 => {
                    let new = facts(&mut random, true);
                    editor.set_facts(editor.folder(folder), new);
                }
                _ => {}
            }
            drop(editor);
            if step % 700 == 699 {
                index.compact();
            }
            if random.below(3) > 0 {
                updates += 1;
                partial += u32::from(visible.unknown(&index).start > 0);
                visible.update(&index, may_list(&index));
                assert!(visible.is_current(&index));
                for entry in index.entries() {
                    assert_eq!(visible.shows(&index, entry), obvious(&index, entry), "step {step}");
                }
            }
        }
        // Most of the time, only new folders need a look.
        assert!(partial * 2 > updates, "{partial} of {updates}");
    }
}
