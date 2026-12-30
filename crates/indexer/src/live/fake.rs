//! A made-up NTFS volume for tests. It changes at random, reuses the numbers of deleted files as
//! NTFS does, and keeps a journal.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::io::{self, Cursor};

use rustyseek_core::flag;
use rustyseek_core::synth::Random;
use rustyseek_ntfs::Error;
use rustyseek_ntfs::image::{ImageWriter, Layout, RecordWriter, file_name, list_entry, standard_information};
use rustyseek_ntfs::journal::{Change, reason};
use rustyseek_ntfs::record::{ATTRIBUTE_LIST, DATA, FILE_NAME, Reference, STANDARD_INFORMATION};
use rustyseek_ntfs::runs::Run;
use rustyseek_win::Links;

use super::Happened;
use crate::mft::{EXTEND_RECORD, ROOT_RECORD, Records};

const RECORDS: u32 = 700;
const FIRST: u32 = 24;
/// With so many further records, the list of them has no room in the record of the file.
const LONG_LIST: usize = 3;
/// 14 November 2023, 22:13:20 UTC.
const START: u64 = 116_444_736_000_000_000 + 1_700_000_000 * 10_000_000;

struct File {
    is_dir: bool,
    /// Folder and name of each link.
    names: Vec<(u32, String)>,
    /// Further records, each holding one of the names after the first.
    parts: Vec<u32>,
    size: u64,
    modified: u64,
    /// The date in the record. That of a folder is brought up to date when somebody closes it.
    recorded: u64,
    attributes: u32,
    security: u32,
}

pub struct Volume {
    random: Random,
    files: BTreeMap<u32, File>,
    /// Which file each further record belongs to.
    parts: BTreeMap<u32, u32>,
    sequences: BTreeMap<u32, u16>,
    /// Where files go that are deleted while a program still uses them.
    limbo: u32,
    pub journal: Vec<Change>,
    clock: u64,
    /// Lists of parts that have outgrown their record, as they are on the disk. Each has a cluster
    /// with the number of its file, and what used to be there stays until something is written over it.
    on_disk: BTreeMap<u32, Vec<u8>>,
    /// Whether these lists are written now and then, and not at once.
    pub is_lazy: bool,
    /// Whether Windows gives away the names of such files.
    tells_links: bool,
}

impl Volume {
    pub fn new(seed: u64) -> Self {
        let folder = |parent: u32, name: &str| File {
            is_dir: true,
            names: vec![(parent, name.into())],
            parts: Vec::new(),
            size: 0,
            modified: START,
            recorded: START,
            attributes: 0x6,
            security: 256,
        };
        let files = [(ROOT_RECORD, folder(ROOT_RECORD, ".")), (EXTEND_RECORD, folder(ROOT_RECORD, "$Extend"))];
        let mut this = Self {
            random: Random::new(seed),
            files: files.into(),
            parts: BTreeMap::new(),
            sequences: [(ROOT_RECORD, 5), (EXTEND_RECORD, 11)].into(),
            limbo: FIRST,
            journal: Vec::new(),
            clock: START,
            on_disk: BTreeMap::new(),
            is_lazy: false,
            tells_links: seed % 5 < 2,
        };
        this.files.insert(FIRST, folder(EXTEND_RECORD, "$Deleted"));
        this.sequences.insert(FIRST, 1);
        this
    }

    fn reference(&self, number: u32) -> Reference {
        Reference { number: number.into(), sequence: self.sequences[&number] }
    }

    fn note(&mut self, file: u32, parent: u32, reason: u32) {
        let (file, parent) = (self.reference(file), self.reference(parent));
        self.journal.push(Change { file, parent, usn: self.journal.len() as i64, time: self.clock, reason });
        if reason & reason::NAMES != 0 {
            // The date of a folder changes with its list of names. The journal is silent on that.
            let folder = self.files.get_mut(&(parent.number as u32)).unwrap();
            folder.modified = self.clock;
            if self.random.below(4) == 0 {
                folder.recorded = self.clock;
            }
        }
    }

    /// The lowest free number, so the numbers of deleted files soon turn up again.
    fn allocate(&mut self) -> Option<u32> {
        let number = (FIRST..RECORDS).find(|n| !self.files.contains_key(n) && !self.parts.contains_key(n))?;
        *self.sequences.entry(number).or_insert(0) += 1;
        Some(number)
    }

    fn release_part(&mut self, part: u32) {
        self.parts.remove(&part);
        *self.sequences.get_mut(&part).unwrap() += 1;
    }

    /// A random file or folder other than the internal ones.
    fn pick(&mut self, is_dir: bool) -> Option<u32> {
        let limbo = self.limbo;
        let fits = |(number, file): (&u32, &File)| {
            (*number > limbo && file.is_dir == is_dir && file.names.iter().all(|(parent, _)| *parent != limbo)).then_some(*number)
        };
        let all: Vec<u32> = self.files.iter().filter_map(fits).collect();
        (!all.is_empty()).then(|| all[self.random.below(all.len())])
    }

    fn pick_folder(&mut self) -> u32 {
        if self.random.below(6) == 0 { ROOT_RECORD } else { self.pick(true).unwrap_or(ROOT_RECORD) }
    }

    /// Few different names, but never the same one twice in a folder.
    fn free_name(&mut self, folder: u32) -> String {
        loop {
            let stem = *self.random.pick(&["a", "B", "отчёт", "Setup", "node_modules", "x"].map(|s| s as &str).each_ref());
            let name = format!("{stem}{}", self.random.below(60));
            let is_taken = |(parent, other): &(u32, String)| *parent == folder && *other == name;
            if !self.files.values().any(|file| file.names.iter().any(is_taken)) {
                return name;
            }
        }
    }

    fn is_inside(&self, mut folder: u32, other: u32) -> bool {
        while folder != other && folder != ROOT_RECORD {
            folder = self.files[&folder].names[0].0;
        }
        folder == other
    }

    fn create(&mut self, is_dir: bool) {
        let folder = self.pick_folder();
        let name = self.free_name(folder);
        let Some(number) = self.allocate() else { return self.delete_folder() };
        let attributes = if self.random.below(8) == 0 { 0x2 } else { 0x20 };
        let size = if is_dir { 0 } else { self.random.number() >> (20 + self.random.below(40)) };
        let security = 256 + self.random.below(3) as u32;
        let (modified, recorded) = (self.clock, self.clock);
        let file = File { is_dir, names: vec![(folder, name)], parts: Vec::new(), size, modified, recorded, attributes, security };
        self.files.insert(number, file);
        self.note(number, folder, reason::FILE_CREATE);
    }

    fn unlink(&mut self, number: u32, link: usize) {
        let file = self.files.get_mut(&number).unwrap();
        let (parent, _) = file.names.remove(link);
        if file.names.is_empty() {
            self.files.remove(&number);
            self.note(number, parent, reason::FILE_DELETE);
            *self.sequences.get_mut(&number).unwrap() += 1;
        } else {
            let part = file.parts.pop().unwrap();
            self.release_part(part);
            self.note(number, parent, reason::HARD_LINK_CHANGE);
        }
    }

    fn delete_folder(&mut self) {
        if let Some(top) = self.pick(true) {
            self.clear(top);
            self.unlink(top, 0);
        }
    }

    /// Empties a folder. Some of what is inside is moved to safety.
    fn clear(&mut self, top: u32) {
        while let Some((number, link)) = self.files.iter().find_map(|(number, file)| {
            let link = file.names.iter().position(|(parent, _)| *parent == top)?;
            Some((*number, link))
        }) {
            match self.random.below(3) {
                0 => self.move_to(number, link, ROOT_RECORD),
                _ if self.files[&number].is_dir => self.empty(number),
                _ => self.unlink(number, link),
            }
        }
    }

    fn empty(&mut self, folder: u32) {
        while let Some((number, link)) = self.files.iter().find_map(|(number, file)| {
            let link = file.names.iter().position(|(parent, _)| *parent == folder)?;
            Some((*number, link))
        }) {
            if self.files[&number].is_dir { self.empty(number) } else { self.unlink(number, link) }
        }
        self.unlink(folder, 0);
    }

    fn move_to(&mut self, number: u32, link: usize, folder: u32) {
        let name = self.free_name(folder);
        let old = self.files[&number].names[link].0;
        self.note(number, old, reason::RENAME_OLD_NAME);
        let file = self.files.get_mut(&number).unwrap();
        file.names[link] = (folder, name);
        file.recorded = file.modified;
        self.note(number, folder, reason::RENAME_NEW_NAME);
    }

    fn move_something(&mut self, is_dir: bool) {
        let Some(number) = self.pick(is_dir) else { return };
        let link = self.random.below(self.files[&number].names.len());
        let folder = if self.random.below(3) == 0 { self.files[&number].names[link].0 } else { self.pick_folder() };
        if !is_dir || !self.is_inside(folder, number) {
            self.move_to(number, link, folder);
        }
    }

    fn link(&mut self) {
        let (Some(number), folder) = (self.pick(false), self.pick_folder()) else { return };
        if self.files[&number].names.len() < 6
            && let Some(part) = self.allocate()
        {
            let name = self.free_name(folder);
            self.parts.insert(part, number);
            let file = self.files.get_mut(&number).unwrap();
            file.parts.push(part);
            file.names.push((folder, name));
            self.note(number, folder, reason::HARD_LINK_CHANGE);
        }
    }

    fn write(&mut self) {
        let Some(number) = self.pick(false) else { return };
        let size = self.random.number() >> (20 + self.random.below(40));
        let file = self.files.get_mut(&number).unwrap();
        (file.size, file.modified, file.recorded) = (size, self.clock, self.clock);
        let parent = file.names[0].0;
        self.note(number, parent, reason::DATA_EXTEND);
    }

    fn set_attributes(&mut self) {
        let is_dir = self.random.below(2) == 0;
        let Some(number) = self.pick(is_dir) else { return };
        let security = 256 + self.random.below(5) as u32;
        let file = self.files.get_mut(&number).unwrap();
        file.attributes ^= 0x2;
        file.security = security;
        file.recorded = file.modified;
        let parent = file.names[0].0;
        self.note(number, parent, reason::BASIC_INFO_CHANGE | reason::SECURITY_CHANGE);
    }

    /// Deletes a file or an empty folder that is still in use, or finishes doing so.
    fn delete_while_used(&mut self) {
        let limbo = self.limbo;
        let waiting = self.files.iter().find(|(_, file)| file.names[0].0 == limbo).map(|(number, _)| *number);
        if let Some(number) = waiting {
            self.unlink(number, 0);
            return;
        }
        let is_dir = self.random.below(2) == 0;
        let Some(number) = self.pick(is_dir) else { return };
        if is_dir {
            self.clear(number);
        }
        if self.files[&number].names.len() == 1 {
            self.move_to(number, 0, limbo);
        }
    }

    /// Everybody closes everything, and all of it is written to the disk.
    pub fn settle(&mut self) {
        self.files.values_mut().for_each(|file| file.recorded = file.modified);
        self.write_lists();
    }

    /// The disk catches up with everything that has happened so far.
    pub fn write_lists(&mut self) {
        let has_list = |(number, file): (&u32, &File)| (file.parts.len() >= LONG_LIST).then_some(*number);
        for number in self.files.iter().filter_map(has_list).collect::<Vec<_>>() {
            let list = self.attribute_list(number);
            self.on_disk.entry(number).or_insert_with(|| vec![0; 4096])[..list.len()].copy_from_slice(&list);
        }
    }

    /// Lets something happen.
    pub fn change(&mut self) {
        self.clock += 10_000_000;
        let is_crowded = self.files.len() > RECORDS as usize / 2;
        match self.random.below(24) {
            0..=6 => self.create(false),
            7..=9 => self.create(true),
            10..=12 => {
                if let Some(number) = self.pick(false) {
                    let link = self.random.below(self.files[&number].names.len());
                    self.unlink(number, link);
                }
            }
            13 => self.delete_folder(),
            14..=15 => self.move_something(false),
            16..=18 => self.move_something(true),
            19..=20 => self.link(),
            21 => self.write(),
            22 => self.set_attributes(),
            _ => self.delete_while_used(),
        }
        if is_crowded {
            self.delete_folder();
        }
        if !self.is_lazy || self.random.below(20) == 0 {
            self.write_lists();
        }
    }

    fn raw_record(&self, number: u32) -> Option<Vec<u8>> {
        let size = Layout::default().record_size;
        let sequence = *self.sequences.get(&number)?;
        if let Some(base) = self.parts.get(&number) {
            let file = &self.files[base];
            let (parent, name) = &file.names[1 + file.parts.iter().position(|part| *part == number).unwrap()];
            let mut record = RecordWriter::new(size, number, sequence, true, false, Some(self.reference(*base)));
            record.resident(FILE_NAME, None, &file_name(self.reference(*parent), name, 1));
            if file.parts.last() == Some(&number) && Self::has_no_room_for_contents(file) {
                write_contents(&mut record, file);
            }
            return Some(record.finish());
        }
        let file = self.files.get(&number)?;
        let mut record = RecordWriter::new(size, number, sequence, true, file.is_dir, None);
        record.resident(STANDARD_INFORMATION, None, &standard_information(file.recorded, file.attributes, file.security));
        if !file.parts.is_empty() {
            let list = self.attribute_list(number);
            if file.parts.len() < LONG_LIST {
                record.resident(ATTRIBUTE_LIST, None, &list);
            } else {
                record.non_resident(ATTRIBUTE_LIST, 0, list.len() as u64, &[Run { start: Some(number.into()), clusters: 1 }]);
            }
        }
        let (parent, name) = &file.names[0];
        record.resident(FILE_NAME, None, &file_name(self.reference(*parent), name, 3));
        if !file.is_dir && !Self::has_no_room_for_contents(file) {
            write_contents(&mut record, file);
        }
        Some(record.finish())
    }

    /// Where the contents of a file are then goes into the record of its last name.
    fn has_no_room_for_contents(file: &File) -> bool {
        file.parts.len() >= LONG_LIST && file.security.is_multiple_of(2)
    }

    fn attribute_list(&self, number: u32) -> Vec<u8> {
        let mut list = list_entry(FILE_NAME, 0, number.into(), self.sequences[&number]);
        let file = &self.files[&number];
        for part in &file.parts {
            list.extend(list_entry(FILE_NAME, 0, (*part).into(), self.sequences[part]));
        }
        let place = file.parts.last().filter(|_| Self::has_no_room_for_contents(file)).unwrap_or(&number);
        list.extend(list_entry(DATA, 0, (*place).into(), self.sequences[place]));
        list
    }

    /// Every file and folder as it should be in the index, one line for each name.
    pub fn listing(&self) -> Vec<String> {
        let path = |mut folder: u32, name: &str| {
            let mut parts = vec![name];
            while folder != ROOT_RECORD {
                if folder == EXTEND_RECORD {
                    return None;
                }
                let (parent, name) = &self.files[&folder].names[0];
                parts.push(name);
                folder = *parent;
            }
            parts.reverse();
            Some(format!("X:\\{}", parts.join("\\")))
        };
        let mut lines = Vec::new();
        for (number, file) in &self.files {
            let modified = rustyseek_core::time::filetime_to_unix(file.modified);
            if *number == ROOT_RECORD {
                lines.push(format!("X:\\ {modified} {}", file.security));
                continue;
            }
            let hidden = if file.attributes & 0x2 != 0 { flag::HIDDEN } else { 0 };
            let system = if file.attributes & 0x4 != 0 { flag::SYSTEM } else { 0 };
            let rest = if file.is_dir {
                format!("{modified} {} {}", hidden | system | flag::DIR, file.security)
            } else {
                format!("{modified} {} {} bytes", hidden | system, file.size)
            };
            let names = file.names.iter().filter(|_| *number != EXTEND_RECORD);
            lines.extend(names.filter_map(|(parent, name)| Some(format!("{} {rest}", path(*parent, name)?))));
        }
        lines.sort();
        lines
    }
}

fn write_contents(record: &mut RecordWriter, file: &File) {
    record.non_resident(DATA, 0, file.size, &[Run { start: Some(9), clusters: file.size.div_ceil(4096).max(1) }]);
}

/// Reads a volume that others keep changing.
pub struct Live<'a> {
    pub volume: &'a RefCell<Volume>,
    /// One in how many reads comes with changes, and one in how many fails. Zero for never.
    pub changes: usize,
    pub failures: usize,
    pub random: Random,
    pub reads: u32,
}

impl<'a> Live<'a> {
    pub fn new(volume: &'a RefCell<Volume>, changes: usize, failures: usize, seed: u64) -> Self {
        Self { volume, changes, failures, random: Random::new(seed), reads: 0 }
    }

    fn disturb(&mut self) -> Result<(), Error> {
        self.reads += 1;
        if self.changes > 0 && self.random.below(self.changes) == 0 {
            (0..1 + self.random.below(3)).for_each(|_| self.volume.borrow_mut().change());
        }
        if self.failures > 0 && self.random.below(self.failures) == 0 {
            return Err(Error::Io(io::Error::from_raw_os_error(1117)));
        }
        Ok(())
    }

    /// The volume as a raw read of the disk finds it: each record at a different moment.
    pub fn image(&mut self) -> Vec<u8> {
        let mut writer = ImageWriter::new(Cursor::new(Vec::new()), RECORDS.into(), Layout::default()).unwrap();
        for number in [ROOT_RECORD].into_iter().chain(FIRST..RECORDS) {
            let _ = self.disturb();
            if let Some(record) = self.volume.borrow().raw_record(number) {
                writer.put(number.into(), &record).unwrap();
            }
        }
        writer.finish().unwrap().into_inner()
    }
}

impl Records for Live<'_> {
    fn record(&mut self, number: u32) -> Result<Option<Vec<u8>>, Error> {
        self.disturb()?;
        Ok(self.volume.borrow().raw_record(number))
    }

    fn clusters(&mut self, run: Run, most: usize) -> Result<Vec<u8>, Error> {
        self.disturb()?;
        assert!(most <= 4096);
        let number = run.start.unwrap() as u32;
        Ok(self.volume.borrow().on_disk.get(&number).cloned().unwrap_or_else(|| vec![0; 4096]))
    }

    fn folder_date(&mut self, folder: Reference) -> Result<Option<u64>, Error> {
        self.disturb()?;
        let mut volume = self.volume.borrow_mut();
        let number = folder.number as u32;
        if volume.sequences.get(&number) != Some(&folder.sequence) {
            return Ok(None);
        }
        // Asking opens and closes the folder.
        Ok(volume.files.get_mut(&number).map(|file| {
            file.recorded = file.modified;
            file.modified
        }))
    }

    fn links(&mut self, file: Reference) -> Option<Links> {
        self.disturb().ok()?;
        let volume = self.volume.borrow();
        let number = file.number as u32;
        if !volume.tells_links || volume.sequences.get(&number) != Some(&file.sequence) {
            return None;
        }
        let name = |(folder, name): &(u32, String)| (volume.reference(*folder).to_raw(), name.encode_utf16().collect());
        volume.files.get(&number).map(|file| Links { size: file.size, names: file.names.iter().map(name).collect() })
    }
}

/// Checks that a log explains every difference between two sets of paths.
pub fn check_log(lines: &[Happened], before: &HashSet<String>, after: &HashSet<String>) {
    let covers = |folder: &str, path: &str| path.strip_prefix(folder).is_some_and(|rest| rest.is_empty() || rest.starts_with('\\'));
    for path in after.difference(before) {
        let explains = |line: &Happened| matches!(line, Happened::Added(new) | Happened::Moved(_, new) if covers(new, path));
        assert!(lines.iter().any(explains), "{path} is new, which is not in the log: {lines:#?}");
    }
    for path in before.difference(after) {
        let explains = |line: &Happened| matches!(line, Happened::Removed(old) | Happened::Moved(old, _) if covers(old, path));
        assert!(lines.iter().any(explains), "{path} is gone, which is not in the log: {lines:#?}");
    }
    for (at, line) in lines.iter().enumerate() {
        if let Happened::Added(path) | Happened::Changed(path) | Happened::Moved(_, path) = line {
            // A folder around it can have been moved right after that, or its number reused.
            let is_moved = |line: &Happened| matches!(line, Happened::Moved(old, _) | Happened::Removed(old) if covers(old, path));
            let fits = after.contains(path) || lines[at..].iter().any(is_moved);
            assert!(fits, "{line:?} is in the log, but the index has no such path");
        }
    }
}
