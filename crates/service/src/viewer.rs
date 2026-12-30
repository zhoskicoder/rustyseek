//! What one user may see.
//!
//! A search must not wait for a drive while the index is locked, because changes would have to wait
//! too. So the index is only asked which folders need a look, that look is taken without the lock, and
//! then the index is asked again.
//!
//! On an NTFS drive with a journal, the index knows the security ID of each folder, and the permissions
//! behind an ID never change. On other drives somebody has to look at each folder, which can only be found by
//! its path. But the index is always a little behind, and by now something else can be there: whoever may
//! rename a folder without being allowed to look into it could put another one in its place that is open to
//! everybody. So such an answer counts only once the index has everything that had happened until it was
//! given, and only if the folder has not been moved since the question was asked.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use rayon::prelude::*;
use rustyseek_core::{Catalog, DirId, Visible, VolumeIndex, name};
use rustyseek_indexer::security::SecurityReader;
use rustyseek_win::{Permissions, Token, open_for_permissions};

/// Everything that can be searched.
pub trait Files: Send + Sync {
    /// Changes wait until `action` returns.
    fn with(&self, action: &mut dyn FnMut(&Catalog<&VolumeIndex>));
    /// A number for this moment on a drive, given by its ID.
    fn now(&self, _volume: &str) -> u64 {
        0
    }
    /// Whether the index has everything that had happened on the drive at that moment. Waits for it, but not
    /// longer than `limit`.
    fn has_reached(&self, _volume: &str, _moment: u64, _limit: Duration) -> bool {
        true
    }
}

/// Answers whether a user may list folders. `None` means that this cannot be found out at the moment.
pub trait Permits {
    /// For each security ID of an NTFS drive, with the record numbers of some folders that have it.
    fn by_id(&self, volume: &str, ids: &HashMap<u32, Vec<u32>>) -> HashMap<u32, Option<bool>>;
    /// For single folders of an NTFS drive that have no security ID, with their record numbers.
    fn by_record(&self, volume: &str, folders: &[(DirId, u32)]) -> HashMap<DirId, Option<bool>>;
    /// For single folders, given by their paths. An empty path stands for one that is too long.
    fn by_path(&self, folders: &[(DirId, Vec<u8>)]) -> HashMap<DirId, Option<bool>>;
}

/// How many folders with the same security ID to try, in case some are gone.
const SAMPLES: usize = 4;
/// How often to ask before going on without an answer. Meanwhile there can be new folders again and
/// again.
const ATTEMPTS: usize = 4;
/// The same for a very large number of folders. The rest follows later.
const LONGEST: Duration = Duration::from_secs(2);
/// How long to wait until answers count. On a busy drive that can take longer, and then they do so the next
/// time.
const A_MOMENT: Duration = Duration::from_millis(100);
/// When to ask again about folders without a security ID. Mostly somebody tells when their permissions change,
/// but there is no guarantee.
const LOOK_AGAIN: Duration = Duration::from_secs(600);
/// How many of them to ask about at once.
const AT_ONCE: usize = 1_000;
/// When to try again what could not be found out.
const TRY_AGAIN: Duration = Duration::from_secs(30);
/// No path in Windows is longer than this many bytes: 32,767 characters of up to 3 bytes.
const LONGEST_PATH: usize = 98_301;
/// Paths are collected until they have this many bytes, or until it has taken so long.
const ENOUGH_BYTES: usize = 8 << 20;
const ENOUGH_TIME: Duration = Duration::from_millis(50);

/// The ID of a drive, and the number it was given when it was formatted. After that, security IDs have other
/// meanings.
type Key = (String, u32);

fn key(index: &VolumeIndex) -> Key {
    (index.meta.id.clone(), index.meta.serial)
}

/// What a user may see of one drive.
#[derive(Default)]
struct View {
    visible: Visible,
    /// Whether the user may list folders with a certain security ID,
    by_id: HashMap<u32, bool>,
    /// and single folders without one. They have these numbers for as long as this version stays the same.
    by_folder: HashMap<DirId, bool>,
    version: u64,
    /// How many of the folders that were moved or changed are taken into account. See [`VolumeIndex::moved`].
    moved: u64,
    doubted: u64,
    /// Answers that do not count yet.
    unconfirmed: Vec<Unconfirmed>,
    /// Folders to ask about again. Meanwhile the last answer counts.
    again: HashSet<DirId>,
    look_again: Option<Instant>,
    /// What could not be found out, and when to try again.
    failed_ids: Vec<u32>,
    failed_folders: Vec<DirId>,
    try_again: Option<Instant>,
    /// There was no time for some questions, so they have to be asked the next time.
    is_incomplete: bool,
}

/// See [`View::unconfirmed`].
struct Unconfirmed {
    answers: HashMap<DirId, Option<bool>>,
    /// How many folders had been moved when the question was asked.
    moved: u64,
    /// When the last answer was given. See [`Files::now`].
    moment: u64,
    is_confirmed: bool,
}

/// What has to be found out about a drive.
#[derive(Default)]
struct Questions {
    /// Security IDs and folders that have them.
    ids: HashMap<u32, Vec<u32>>,
    records: Vec<(DirId, u32)>,
    folders: Vec<(DirId, Vec<u8>)>,
    /// See [`Unconfirmed::moved`].
    moved: u64,
    /// There are more.
    is_full: bool,
}

impl Questions {
    fn is_empty(&self) -> bool {
        self.ids.is_empty() && self.records.is_empty() && self.folders.is_empty()
    }

    /// Adds a folder without a security ID.
    fn add(&mut self, index: &VolumeIndex, dir: DirId) {
        let folder = index.folder(dir);
        match index.record(folder) {
            Some(record) => self.records.push((dir, record)),
            None => self.folders.push((dir, index.path_within(folder, LONGEST_PATH).unwrap_or_default())),
        }
    }
}

impl View {
    /// Forgets what may not be true any more.
    fn expire(&mut self, now: Instant) {
        if std::mem::take(&mut self.is_incomplete) {
            self.visible = Visible::default();
        }
        if self.try_again.take_if(|at| *at <= now).is_some() {
            self.failed_ids.drain(..).for_each(|id| _ = self.by_id.remove(&id));
            self.failed_folders.drain(..).for_each(|dir| _ = self.by_folder.remove(&dir));
            self.visible = Visible::default();
        }
        if self.look_again.is_some_and(|at| at <= now) {
            self.look_again = Some(now + LOOK_AGAIN);
            self.again.extend(self.by_folder.keys());
        }
    }

    /// Takes into account what has happened to folders.
    fn follow(&mut self, index: &VolumeIndex) {
        let (moved, doubted) = (index.moved(), index.doubted());
        if self.version != index.rows_version() {
            // The folders have other numbers, but what is known about security IDs remains true.
            let Self { by_id, failed_ids, try_again, .. } = std::mem::take(self);
            let (version, moved, doubted) = (index.rows_version(), moved.count(), doubted.count());
            *self = Self { by_id, failed_ids, try_again, version, moved, doubted, ..Self::default() };
            return;
        }
        if self.moved < moved.count() {
            // Permissions stay the same when a folder is moved. But if somebody has looked at what is in it
            // now, that can have been another one.
            match moved.since(self.moved) {
                Some(folders) if !self.by_folder.is_empty() => {
                    let is_inside = index.are_inside(&folders);
                    self.by_folder.retain(|dir, _| !is_inside[*dir as usize]);
                }
                _ => self.by_folder.clear(),
            }
            self.moved = moved.count();
            self.visible = Visible::default();
        }
        if self.doubted < doubted.count() {
            match doubted.since(self.doubted) {
                Some(folders) => self.again.extend(folders.iter().filter(|dir| self.by_folder.contains_key(dir))),
                None => self.again.extend(self.by_folder.keys()),
            }
            self.doubted = doubted.count();
        }
    }

    /// Takes in answers that count by now. Returns whether the user may see more or less than before.
    fn accept(&mut self, index: &VolumeIndex) -> bool {
        let mut has_changed = false;
        for new in self.unconfirmed.extract_if(.., |new| new.is_confirmed).collect::<Vec<_>>() {
            // Whatever has been moved since is asked about once more.
            let Some(moved) = index.moved().since(new.moved) else { continue };
            let is_inside = if moved.is_empty() { Vec::new() } else { index.are_inside(&moved) };
            let stays = |dir: &DirId| !is_inside.get(*dir as usize).is_some_and(|is_inside| *is_inside);
            has_changed |= self.take_in(new.answers.into_iter().filter(|(dir, _)| stays(dir)));
        }
        has_changed
    }

    fn take_in(&mut self, answers: impl Iterator<Item = (DirId, Option<bool>)>) -> bool {
        let (mut has_changed, now) = (false, Instant::now());
        for (dir, answer) in answers {
            if answer.is_none() {
                self.failed_folders.push(dir);
                self.try_again.get_or_insert(now + TRY_AGAIN);
            }
            let answer = answer.unwrap_or(false);
            has_changed |= self.by_folder.insert(dir, answer) != Some(answer);
        }
        if has_changed {
            self.look_again.get_or_insert(now + LOOK_AGAIN);
            self.visible = Visible::default();
        }
        has_changed
    }

    /// Whether the user may list a folder, if that has been found out.
    fn may_list(&self, index: &VolumeIndex, dir: DirId) -> Option<bool> {
        match index.security(dir) {
            Some(id) if id != 0 => self.by_id.get(&id).copied(),
            _ => self.by_folder.get(&dir).copied(),
        }
    }

    /// Folders of which nobody knows yet whether the user may list them.
    fn questions(&self, index: &VolumeIndex) -> Questions {
        let mut questions = Questions { moved: index.moved().count(), ..Questions::default() };
        let (mut last, mut bytes, started) = (None, 0, Instant::now());
        for dir in self.visible.unknown(index) {
            // Neighbours often have the same.
            let id = index.security(dir).filter(|id| *id != 0);
            if id.is_some() && id == last || index.is_gone(index.folder(dir)) {
                continue;
            }
            if self.may_list(index, dir).is_some() {
                last = id;
                continue;
            }
            if let (Some(id), Some(record)) = (id, index.record(index.folder(dir))) {
                let samples = questions.ids.entry(id).or_default();
                if samples.len() < SAMPLES {
                    samples.push(record);
                } else {
                    last = Some(id);
                }
            } else if !self.unconfirmed.iter().any(|asked| asked.answers.contains_key(&dir)) {
                questions.add(index, dir);
                bytes += questions.folders.last().map_or(0, |(_, path)| path.len() + 32);
                if bytes > ENOUGH_BYTES || started.elapsed() > ENOUGH_TIME {
                    questions.is_full = true;
                    break;
                }
            }
        }
        questions
    }

    /// Works out what the user may see. What is not known stays hidden.
    fn update(&mut self, index: &VolumeIndex) {
        let mut visible = std::mem::take(&mut self.visible);
        visible.update(index, |dir| self.may_list(index, dir).unwrap_or(false));
        self.visible = visible;
    }

    /// Asks. Must not be called while the index is locked.
    fn ask(&mut self, volume: &str, questions: Questions, permits: &impl Permits, files: &dyn Files) {
        let Questions { ids, records, folders, moved, .. } = questions;
        if !ids.is_empty() {
            let answers = permits.by_id(volume, &ids);
            for id in ids.into_keys() {
                let answer = answers.get(&id).copied().flatten();
                if answer.is_none() {
                    self.failed_ids.push(id);
                    self.try_again.get_or_insert(Instant::now() + TRY_AGAIN);
                }
                self.by_id.insert(id, answer.unwrap_or(false));
            }
        }
        if !records.is_empty() {
            self.take_in(permits.by_record(volume, &records).into_iter());
        }
        if !folders.is_empty() {
            let answers = permits.by_path(&folders);
            self.unconfirmed.push(Unconfirmed { answers, moved, moment: files.now(volume), is_confirmed: false });
        }
    }
}

/// These have no permissions: whoever can use the drive may see everything.
fn has_permissions(file_system: &str) -> bool {
    !matches!(file_system, "FAT" | "FAT32" | "exFAT" | "UDF" | "CDFS")
}

/// Whether a drive has no letter, but is in a folder of another one.
fn is_in_folder(mount: &str) -> bool {
    mount.len() > r"C:\".len()
}

pub struct Viewer<P> {
    permits: P,
    views: HashMap<Key, View>,
    /// Whether the user may see the folders that drives without a letter are in.
    mounts: HashMap<String, bool>,
    look_again: Option<Instant>,
    changes: u64,
}

impl<P: Permits> Viewer<P> {
    pub fn new(permits: P) -> Self {
        Self { permits, views: HashMap::new(), mounts: HashMap::new(), look_again: None, changes: 0 }
    }

    /// Grows whenever the user may see something else than before for another reason than a change of the
    /// index.
    pub fn changes(&self) -> u64 {
        self.changes
    }

    /// Calls `action` with everything that can be searched, and with what the user may see of it.
    pub fn with<T>(&mut self, files: &dyn Files, action: impl FnOnce(&Catalog<&VolumeIndex>, &[&Visible]) -> T) -> T {
        let now = Instant::now();
        self.views.values_mut().for_each(|view| view.expire(now));
        if self.look_again.take_if(|at| *at <= now).is_some() {
            self.mounts.clear();
        }
        let (mut action, mut result, mut attempts, mut patience) = (Some(action), None, 1, A_MOMENT);
        loop {
            self.confirm(files, &mut patience);
            let (mut questions, mut mounts) = (HashMap::new(), Vec::new());
            files.with(&mut |catalog| {
                let keys: HashSet<Key> = catalog.volumes.iter().map(|index| key(index)).collect();
                self.views.retain(|key, _| keys.contains(key));
                for index in &catalog.volumes {
                    let mount = &index.meta.mount;
                    if is_in_folder(mount) && !self.mounts.contains_key(mount) {
                        mounts.push(mount.clone());
                    }
                    let view = self.views.entry(key(index)).or_default();
                    view.follow(index);
                    self.changes += u64::from(view.accept(index));
                    if view.visible.is_current(index) {
                        continue;
                    }
                    if !has_permissions(&index.meta.file_system) {
                        view.visible.update(index, |_| true);
                        continue;
                    }
                    let open = view.questions(index);
                    if open.is_empty() || attempts >= ATTEMPTS || now.elapsed() > LONGEST {
                        view.update(index);
                        view.is_incomplete = !open.is_empty();
                    } else {
                        questions.insert(key(index), open);
                    }
                }
                if questions.is_empty()
                    && mounts.is_empty()
                    && let Some(action) = action.take()
                {
                    let nothing = Visible::default();
                    let sees = |index: &&VolumeIndex| self.mounts.get(&index.meta.mount).copied().unwrap_or(true);
                    let visible = |index| if sees(index) { &self.views[&key(index)].visible } else { &nothing };
                    let visible: Vec<&Visible> = catalog.volumes.iter().map(visible).collect();
                    result = Some(action(catalog, &visible));
                }
            });
            if let Some(result) = result.take() {
                return result;
            }
            attempts += usize::from(!questions.values().any(|questions| questions.is_full));
            mounts.iter().for_each(|mount| _ = self.sees(mount));
            for (key, questions) in questions {
                if let Some(view) = self.views.get_mut(&key) {
                    view.ask(&key.0, questions, &self.permits, files);
                }
            }
        }
    }

    /// Finds out which answers count by now.
    fn confirm(&mut self, files: &dyn Files, patience: &mut Duration) {
        for ((volume, _), view) in &mut self.views {
            for answers in view.unconfirmed.iter_mut().filter(|answers| !answers.is_confirmed) {
                let started = Instant::now();
                answers.is_confirmed = files.has_reached(volume, answers.moment, *patience);
                *patience = patience.saturating_sub(started.elapsed());
            }
        }
    }

    /// Asks again about some of the folders that can have other permissions by now. That takes time, so it is
    /// not meant for when somebody waits for results.
    pub fn renew(&mut self, files: &dyn Files) {
        let mut questions = HashMap::new();
        files.with(&mut |catalog| {
            for index in &catalog.volumes {
                let Some(view) = self.views.get_mut(&key(index)) else { continue };
                view.follow(index);
                if view.again.is_empty() || !view.unconfirmed.is_empty() {
                    continue;
                }
                let mut open = Questions { moved: index.moved().count(), ..Questions::default() };
                for dir in view.again.iter().copied().take(AT_ONCE).collect::<Vec<_>>() {
                    view.again.remove(&dir);
                    if !index.is_gone(index.folder(dir)) && view.by_folder.contains_key(&dir) {
                        open.add(index, dir);
                    }
                }
                questions.insert(key(index), open);
            }
        });
        let has_asked = !questions.is_empty();
        for (key, questions) in questions {
            if let Some(view) = self.views.get_mut(&key) {
                view.ask(&key.0, questions, &self.permits, files);
            }
        }
        if has_asked {
            self.with(files, |_, _| ());
        }
    }

    /// Whether the user may know that there is a drive.
    pub fn sees(&mut self, mount: &str) -> bool {
        if !is_in_folder(mount) {
            return true;
        }
        if let Some(sees) = self.mounts.get(mount) {
            return *sees;
        }
        let sees = self.may_see(mount);
        self.mounts.insert(mount.into(), sees);
        self.look_again.get_or_insert(Instant::now() + LOOK_AGAIN);
        sees
    }

    /// Whether the user may list all folders above something, given by its path.
    pub fn may_see(&self, path: &str) -> bool {
        let ends = path.trim_end_matches('\\').match_indices('\\').map(|(at, _)| if at < 3 { at + 1 } else { at });
        let above: Vec<(DirId, Vec<u8>)> = ends.enumerate().map(|(i, end)| (i as DirId, path.as_bytes()[..end].to_vec())).collect();
        !above.is_empty() && self.permits.by_path(&above).into_values().all(|may_list| may_list == Some(true))
    }
}

/// The permissions in Windows.
pub struct RealPermits(pub Token);

impl Permits for Box<dyn Permits> {
    fn by_id(&self, volume: &str, ids: &HashMap<u32, Vec<u32>>) -> HashMap<u32, Option<bool>> {
        (**self).by_id(volume, ids)
    }
    fn by_record(&self, volume: &str, folders: &[(DirId, u32)]) -> HashMap<DirId, Option<bool>> {
        (**self).by_record(volume, folders)
    }
    fn by_path(&self, folders: &[(DirId, Vec<u8>)]) -> HashMap<DirId, Option<bool>> {
        (**self).by_path(folders)
    }
}

impl Permits for RealPermits {
    fn by_id(&self, volume: &str, ids: &HashMap<u32, Vec<u32>>) -> HashMap<u32, Option<bool>> {
        let Ok(mut reader) = SecurityReader::open(volume) else { return HashMap::new() };
        let mut answer = |(id, folders): (&u32, &Vec<u32>)| {
            let permissions = folders.iter().find_map(|record| reader.read(*record, *id));
            (*id, permissions.map(|permissions| self.0.may_list(&permissions)))
        };
        ids.iter().map(&mut answer).collect()
    }

    fn by_record(&self, volume: &str, folders: &[(DirId, u32)]) -> HashMap<DirId, Option<bool>> {
        let mut reader = SecurityReader::open(volume).ok();
        let mut answer = |record| reader.as_mut()?.read(record, 0).map(|permissions| self.0.may_list(&permissions));
        folders.iter().map(|(dir, record)| (*dir, answer(*record))).collect()
    }

    fn by_path(&self, folders: &[(DirId, Vec<u8>)]) -> HashMap<DirId, Option<bool>> {
        // Most folders have the same permissions as many others.
        let known: Mutex<HashMap<Vec<u8>, bool>> = Mutex::default();
        let lock = || known.lock().unwrap_or_else(PoisonError::into_inner);
        let may_list = |path: &[u8]| {
            if path.is_empty() {
                return Some(false);
            }
            let permissions = open_for_permissions(verbatim(path)).and_then(|folder| Permissions::of(&folder)).ok()?;
            if let Some(known) = lock().get(permissions.bytes()) {
                return Some(*known);
            }
            let may_list = self.0.may_list(&permissions);
            lock().insert(permissions.bytes().to_vec(), may_list);
            Some(may_list)
        };
        folders.par_iter().map(|(dir, path)| (*dir, may_list(path))).collect()
    }
}

/// A path that Windows takes as it is, however long and strange.
fn verbatim(path: &[u8]) -> std::ffi::OsString {
    use std::os::windows::ffi::OsStringExt;
    let units = name::to_utf16(path);
    let prefix = if units.get(1) == Some(&u16::from(b':')) { r"\\?\" } else { "" };
    std::ffi::OsString::from_wide(&prefix.encode_utf16().chain(units).collect::<Vec<u16>>())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustyseek_core::index::Key;
    use rustyseek_core::synth::Random;
    use rustyseek_core::{Builder, Facts, NewEntry, Options, Query, Skip, Source, Track, VolumeMeta, flag};
    use std::cell::RefCell;
    use std::sync::RwLock;

    struct Drives(RwLock<Vec<VolumeIndex>>);

    impl Files for Drives {
        fn with(&self, action: &mut dyn FnMut(&Catalog<&VolumeIndex>)) {
            action(&Catalog { volumes: self.0.read().unwrap().iter().collect() });
        }
    }

    /// Security IDs that can be divided by 3 are open, and those above 1,000 cannot be found out. Paths are
    /// open unless they contain an x.
    #[derive(Default)]
    struct Rules {
        asked: RefCell<Vec<usize>>,
    }

    impl Permits for &Rules {
        fn by_id(&self, _: &str, ids: &HashMap<u32, Vec<u32>>) -> HashMap<u32, Option<bool>> {
            self.asked.borrow_mut().push(ids.len());
            assert!(ids.values().all(|folders| !folders.is_empty() && folders.len() <= SAMPLES));
            ids.keys().map(|id| (*id, (*id <= 1_000).then_some(id.is_multiple_of(3)))).collect()
        }
        fn by_record(&self, _: &str, folders: &[(DirId, u32)]) -> HashMap<DirId, Option<bool>> {
            self.asked.borrow_mut().push(folders.len());
            folders.iter().map(|(dir, record)| (*dir, Some(record.is_multiple_of(2)))).collect()
        }
        fn by_path(&self, folders: &[(DirId, Vec<u8>)]) -> HashMap<DirId, Option<bool>> {
            self.asked.borrow_mut().push(folders.len());
            folders.iter().map(|(dir, path)| (*dir, Some(!path.contains(&b'x')))).collect()
        }
    }

    const ROOT: Key = Key { number: 5, sequence: 5 };

    fn drive(mount: &str, file_system: &str, folders: &[(&str, u32)], source: Source) -> VolumeIndex {
        let mut builder = Builder::new(ROOT);
        builder.set_root(0, 300);
        for (i, (name, security)) in folders.iter().enumerate() {
            let key = Key { number: 100 + i as u32, sequence: 1 };
            let entry = |name, parent, key, flags| NewEntry { name, parent, key, size: 1, modified: 1, flags, security: *security };
            builder.push(entry(name.as_bytes(), ROOT, key, flag::DIR)).unwrap();
            let inside = format!("in {name}.txt");
            builder.push(entry(inside.as_bytes(), key, Key { number: 200 + i as u32, sequence: 1 }, 0)).unwrap();
        }
        let mut index = builder.finish(VolumeMeta::new(mount, mount, file_system, source, 0), Skip::default()).0;
        index.track(if source == Source::Mft { Track::Records } else { Track::Names });
        index
    }

    fn shown(viewer: &mut Viewer<&Rules>, files: &Drives) -> Vec<String> {
        viewer.with(files, |catalog, visible| {
            let options = Options { limit: usize::MAX, ..Options::default() };
            let hits = catalog.search_as(&Query::default(), &options, Some(visible)).hits;
            let name = |hit| String::from_utf8(catalog.volume(hit).name(hit.entry)).unwrap();
            let mut names: Vec<String> = hits.iter().map(name).filter(|name| name.starts_with("in ")).collect();
            names.sort();
            names
        })
    }

    #[test]
    fn every_kind_of_drive_is_filtered_in_its_own_way() {
        let rules = Rules::default();
        let files = Drives(RwLock::new(vec![
            drive(r"C:\", "NTFS", &[("open", 300), ("closed", 301), ("also open", 303), ("unknown", 1_002)], Source::Mft),
            drive(r"D:\", "ReFS", &[("rbox", 0), ("rtop", 0)], Source::Folders),
            drive(r"E:\", "exFAT", &[("ebox", 0)], Source::Folders),
        ]));
        let mut viewer = Viewer::new(&rules);
        assert_eq!(shown(&mut viewer, &files), ["in also open.txt", "in ebox.txt", "in open.txt", "in rtop.txt"]);
        let mut asked = rules.asked.take();
        asked.sort();
        assert_eq!(asked, [3, 4], "3 folders by path and 4 IDs");
        // Nothing has changed, so nobody is asked again.
        assert_eq!(shown(&mut viewer, &files).len(), 4);
        assert!(rules.asked.take().is_empty());
        // After a while only what is not certain is asked about.
        for (view, expected) in [(r"C:\", 1), (r"D:\", 3)] {
            let view = viewer.views.get_mut(&(view.into(), 0)).unwrap();
            (view.look_again, view.try_again) = (view.look_again.map(|_| Instant::now()), view.try_again.map(|_| Instant::now()));
            assert_eq!(shown(&mut viewer, &files).len(), 4);
            // What may just have changed can wait until nobody does.
            let by_and_by = if expected == 3 { rules.asked.take() } else { Vec::new() };
            assert!(by_and_by.is_empty());
            viewer.renew(&files);
            assert_eq!(rules.asked.take(), [expected]);
        }
        assert_eq!((shown(&mut viewer, &files).len(), viewer.changes()), (4, 1), "only the first answers were news");
    }

    #[test]
    fn changes_are_noticed() {
        let rules = Rules::default();
        let files = Drives(RwLock::new(vec![drive(r"C:\", "NTFS", &[("open", 300), ("closed", 301)], Source::Mft)]));
        let mut viewer = Viewer::new(&rules);
        assert_eq!(shown(&mut viewer, &files), ["in open.txt"]);
        rules.asked.take();
        let change = |action: &dyn Fn(&mut rustyseek_core::Editor)| action(&mut files.0.write().unwrap()[0].edit());
        let folder = |editor: &rustyseek_core::Editor, record| editor.find_folder(record).unwrap();
        // A new folder with permissions that are known, and one with others.
        for (record, id) in [(300, 301), (301, 306)] {
            change(&|editor| {
                let facts = Facts { flags: flag::DIR, security: id, ..Facts::default() };
                editor.insert(0, format!("new {id}").as_bytes(), Some(record), facts).unwrap();
                let dir = folder(editor, record);
                editor.insert(dir, format!("in new {id}").as_bytes(), Some(record + 50), Facts::default()).unwrap();
            });
        }
        assert_eq!(shown(&mut viewer, &files), ["in new 306", "in open.txt"]);
        assert_eq!(rules.asked.take(), [1]);
        // Moved into a closed one.
        change(&|editor| {
            let (entry, target) = (editor.folder(folder(editor, 301)), folder(editor, 101));
            editor.relocate(entry, target, b"new 306").unwrap();
        });
        assert_eq!(shown(&mut viewer, &files), ["in open.txt"]);
        // Closed, and the other one opened.
        for (record, security) in [(100, 304), (101, 303)] {
            change(&|editor| {
                let entry = editor.folder(folder(editor, record));
                editor.set_facts(entry, Facts { flags: flag::DIR, security, ..Facts::default() });
            });
        }
        assert_eq!(shown(&mut viewer, &files), ["in closed.txt", "in new 306"]);
        files.0.write().unwrap()[0].compact();
        assert_eq!(shown(&mut viewer, &files).len(), 2);
        // Another drive under the same letter.
        *files.0.write().unwrap() = vec![drive(r"C:\", "NTFS", &[("closed", 301)], Source::Mft)];
        assert!(shown(&mut viewer, &files).is_empty());
    }

    /// A drive without security IDs, and an index that is always a little behind it. Somebody moves folders
    /// there all the time, also while others look at them.
    struct Restless(Mutex<State>);

    struct State {
        random: Random,
        /// Each folder with its name, the one around it, and whether the user may list it.
        folders: Vec<(String, usize, bool)>,
        /// Which folder has got which name in which other one.
        moves: Vec<(usize, String, usize)>,
        /// How many of the moves the index has.
        known: usize,
        index: VolumeIndex,
        is_at_rest: bool,
    }

    impl State {
        fn is_inside(&self, folder: usize, other: usize) -> bool {
            folder == other || folder != 0 && self.is_inside(self.folders[folder].1, other)
        }

        fn at(&self, folder: usize, name: &str) -> Option<usize> {
            (1..self.folders.len()).find(|at| self.folders[*at].1 == folder && self.folders[*at].0 == name)
        }

        fn move_one(&mut self, folder: usize, target: usize, name: &str) {
            if !self.is_inside(target, folder) && self.at(target, name).is_none() {
                (self.folders[folder].0, self.folders[folder].1) = (name.into(), target);
                self.moves.push((folder, name.into(), target));
            }
        }

        /// Mostly puts a folder in the place of another one.
        fn meddle(&mut self) {
            if self.is_at_rest {
                return;
            }
            let [one, other] = [(); 2].map(|()| 1 + self.random.below(self.folders.len() - 1));
            let ((name, target, _), aside) = (self.folders[one].clone(), format!("n{}", self.random.below(9)));
            let elsewhere = self.random.below(self.folders.len());
            self.move_one(one, elsewhere, &aside);
            self.move_one(other, target, &name);
        }

        fn learn(&mut self, count: usize) {
            for (folder, name, target) in self.moves[self.known..].iter().take(count) {
                let mut editor = self.index.edit();
                let entry = editor.folder(*folder as DirId);
                editor.relocate(entry, *target as DirId, name.as_bytes()).unwrap();
                self.known += 1;
            }
        }

        fn happen(&mut self) {
            if self.random.below(3) == 0 {
                self.meddle();
            }
            if self.random.below(4) == 0 {
                let count = self.random.below(4);
                self.learn(count);
            }
        }
    }

    impl Files for Restless {
        fn with(&self, action: &mut dyn FnMut(&Catalog<&VolumeIndex>)) {
            let mut state = self.0.lock().unwrap();
            state.happen();
            action(&Catalog { volumes: vec![&state.index] });
        }
        fn now(&self, _: &str) -> u64 {
            self.0.lock().unwrap().moves.len() as u64
        }
        fn has_reached(&self, _: &str, moment: u64, _: Duration) -> bool {
            let mut state = self.0.lock().unwrap();
            state.happen();
            if state.random.below(2) == 0 {
                state.learn(usize::MAX);
            }
            state.known as u64 >= moment
        }
    }

    impl Permits for &Restless {
        fn by_id(&self, _: &str, _: &HashMap<u32, Vec<u32>>) -> HashMap<u32, Option<bool>> {
            unreachable!()
        }
        fn by_record(&self, _: &str, _: &[(DirId, u32)]) -> HashMap<DirId, Option<bool>> {
            unreachable!()
        }
        fn by_path(&self, folders: &[(DirId, Vec<u8>)]) -> HashMap<DirId, Option<bool>> {
            let look = |path: &[u8]| {
                let mut state = self.0.lock().unwrap();
                state.happen();
                let parts = str::from_utf8(path).unwrap()[r"R:\".len()..].split('\\').filter(|part| !part.is_empty());
                parts.into_iter().try_fold(0, |folder, part| state.at(folder, part)).map(|folder| state.folders[folder].2)
            };
            folders.iter().map(|(dir, path)| (*dir, look(path))).collect()
        }
    }

    #[test]
    fn nobody_gets_to_see_a_closed_folder_by_exchanging_it() {
        const FOLDERS: usize = 14;
        let mut seen = 0;
        for seed in 0..60 {
            let names: Vec<String> = (1..FOLDERS).map(|number| format!("n{number}")).collect();
            let with_ids: Vec<(&str, u32)> = names.iter().map(|name| (&**name, 0)).collect();
            let index = drive(r"R:\", "ReFS", &with_ids, Source::Folders);
            // The folders have been added one after the other.
            assert!((1..FOLDERS).all(|dir| index.name(index.folder(dir as DirId)) == names[dir - 1].as_bytes()));
            let folders = std::iter::once((String::new(), 0, true));
            let folders = folders.chain(names.iter().enumerate().map(|(i, name)| (name.clone(), 0, i % 3 != 0))).collect();
            let state = State { random: Random::new(seed), folders, moves: Vec::new(), known: 0, index, is_at_rest: false };
            let world = Restless(Mutex::new(state));
            let mut viewer = Viewer::new(&world);
            let mut look = |world: &Restless| -> Vec<usize> {
                viewer.renew(world);
                viewer.with(world, |catalog, visible| {
                    let index = catalog.volumes[0];
                    (0..FOLDERS).filter(|dir| visible[0].lists(*dir as DirId) && !index.is_gone(index.folder(*dir as DirId))).collect()
                })
            };
            // Whether all folders on the way, as far as the index knows, are open.
            let is_open = |world: &Restless, dir: usize| {
                let state = world.0.lock().unwrap();
                let index = &state.index;
                let around = std::iter::successors(Some(dir as DirId), |dir| (*dir != 0).then(|| index.parent_dir(index.folder(*dir))));
                around.into_iter().all(|dir| state.folders[dir as usize].2)
            };
            for round in 0..80 {
                let shown = look(&world);
                assert!(shown.iter().all(|dir| is_open(&world, *dir)), "seed {seed}, round {round}: {shown:?}");
                seen += shown.len();
            }
            world.0.lock().unwrap().is_at_rest = true;
            world.0.lock().unwrap().learn(usize::MAX);
            let expected: Vec<usize> = (0..FOLDERS).filter(|dir| is_open(&world, *dir)).collect();
            assert_eq!(look(&world), expected, "seed {seed}, at the end");
        }
        assert!(seen > 10_000, "{seen}");
    }

    #[test]
    fn a_drive_in_a_closed_folder_is_not_mentioned() {
        let rules = Rules::default();
        let files = Drives(RwLock::new(vec![
            drive(r"C:\", "NTFS", &[("one", 300)], Source::Mft),
            drive(r"C:\open\data\", "NTFS", &[("two", 300)], Source::Mft),
            drive(r"C:\box\data\", "exFAT", &[("three", 300)], Source::Folders),
        ]));
        let mut viewer = Viewer::new(&rules);
        assert_eq!(shown(&mut viewer, &files), ["in one.txt", "in two.txt"]);
        assert_eq!([r"C:\", r"C:\open\data\", r"C:\box\data\"].map(|mount| viewer.sees(mount)), [true, true, false]);
        rules.asked.take();
        assert_eq!(shown(&mut viewer, &files).len(), 2);
        assert!(rules.asked.take().is_empty());
    }

    #[test]
    fn after_a_drive_was_formatted_everything_is_asked_again() {
        let rules = Rules::default();
        let new = || drive(r"C:\", "NTFS", &[("open", 300), ("closed", 301)], Source::Mft);
        let files = Drives(RwLock::new(vec![new()]));
        let mut viewer = Viewer::new(&rules);
        for (serial, asked) in [(0, vec![2]), (0, vec![]), (7, vec![2]), (7, vec![])] {
            let mut index = new();
            index.meta.serial = serial;
            *files.0.write().unwrap() = vec![index];
            assert_eq!(shown(&mut viewer, &files), ["in open.txt"]);
            assert_eq!(rules.asked.take(), asked, "serial number {serial}");
        }
    }

    /// Also without administrator rights nobody has to wait for a drive with very many folders.
    #[test]
    fn questions_about_many_folders_are_asked_little_by_little() {
        let rules = Rules::default();
        let long = "f".repeat(240);
        let names: Vec<String> = (0..40_000).map(|number| format!("{number} {long}")).collect();
        let with_ids: Vec<(&str, u32)> = names.iter().map(|name| (&**name, 0)).collect();
        let files = Drives(RwLock::new(vec![drive(r"C:\", "ReFS", &with_ids, Source::Folders)]));
        let mut viewer = Viewer::new(&rules);
        // In a slow program more than one search can be necessary.
        let started = Instant::now();
        while shown(&mut viewer, &files).len() < 40_000 {
            assert!(started.elapsed() < Duration::from_secs(60));
        }
        let asked = rules.asked.take();
        assert!(asked.len() > 1 && asked.iter().sum::<usize>() == 40_001, "{asked:?}");
    }

    #[test]
    fn paths_are_shown_only_to_those_who_can_get_there() {
        let rules = Rules::default();
        let viewer = Viewer::new(&rules);
        assert!(viewer.may_see(r"C:\a\b\extra"));
        assert!(!viewer.may_see(r"C:\a\x\file"));
        assert!(viewer.may_see(r"C:\file"));
        assert!(!viewer.may_see("file record 12"));
    }

    #[test]
    fn real_permissions_by_path() {
        let permits = RealPermits(Token::own().unwrap());
        let paths = [std::env::temp_dir().display().to_string(), r"C:\System Volume Information".into(), r"C:\no such folder".into()];
        let folders = paths.iter().enumerate().map(|(i, path)| (i as DirId, path.trim_end_matches('\\').into()));
        let answers = permits.by_path(&folders.chain([(3, Vec::new())]).collect::<Vec<_>>());
        assert_eq!([answers[&0], answers[&2], answers[&3]], [Some(true), None, Some(false)]);
        // Without administrator rights, not even its permissions can be read.
        assert_eq!(answers[&1] == Some(true), std::fs::read_dir(&paths[1]).is_ok());
    }
}
